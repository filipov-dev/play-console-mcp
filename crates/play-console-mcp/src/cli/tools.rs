//! `play-console-mcp tools` — инструменты, которые зарегистрирует `serve`, и
//! пользовательские инструменты из `tools.toml`.
//!
//! `tools list` печатает таблицу инструментов для заданных уровня доступа и наборов — те же
//! флаги, что у `serve`, но без профиля, ключа и сети: таблица операций встроена в бинарник.
//! `tools check` проверяет файлы пользовательских инструментов.
//!
//! Файл пользователя `tools.toml` лежит в каталоге конфигурации рядом с `profiles.toml`
//! (`~/.config/play-console-mcp/tools.toml`, с учётом `XDG_CONFIG_HOME` и `%APPDATA%`) и
//! читается всегда, если он есть. Другие файлы (например, из репозитория проекта) — только
//! по явному `--tools-file`: файл из клонированного репозитория — недоверенный ввод и не
//! должен молча добавлять инструменты.
//!
//! Проверку определений и имён выполняет ядро (`play_console_mcp_core::custom_tools`):
//! имена составных инструментов зарезервированы так же, как имена операций.

use std::path::{Path, PathBuf};

use anyhow::{Context, anyhow};
use clap::{Args, Subcommand};
use play_console_mcp_core::custom_tools::check_names;
use play_console_mcp_core::request::{takes_file, takes_save_to};
use play_console_mcp_core::{
    CustomTool, CustomToolsFile, FilePolicy, ServerOptions, ToolKind, ToolRegistry,
    access_from_flags, access_name, composite, normalize_toolsets,
};

use crate::profiles::ProfileRepo;

/// Имя файла пользовательских инструментов в каталоге конфигурации.
pub const TOOLS_FILE: &str = "tools.toml";

/// Набор, которым помечены пользовательские инструменты в таблице.
const CUSTOM_TOOLSET: &str = "custom";
/// Набор составного инструмента, которого нет в реестре (не бывает).
const COMPOSITE_TOOLSET: &str = "-";

#[derive(Debug, Subcommand)]
pub enum ToolsCommand {
    /// List the tools `serve` registers with the given access level, toolsets and custom
    /// tools.
    List(ListArgs),
    /// Validate custom tool files: operations, fixed arguments, `jq` filters and names.
    Check(FilesArgs),
}

#[derive(Debug, Args)]
#[command(after_help = "\
The flags mean the same as for `serve`, but profile settings are not read: without flags the \
list shows the read-only tools of the default toolsets. Tools above the access level or \
outside the toolsets are not registered by the server. Custom tools come from the user file \
tools.toml next to profiles.toml and from --tools-file files.

Composite tools (several API calls, such as bundle_upload or release_status) show \
`(composite)` instead of a path. Tools marked [file] take a local file to upload, tools \
marked [save_to] save the downloaded content to a new local file; --allow-path is checked \
as for `serve`, and the list ends with the directories the server would allow.")]
pub struct ListArgs {
    /// Include tools that create or change data.
    #[arg(long)]
    pub allow_write: bool,
    /// Include tools that publish to users, affect money or delete data (implies
    /// --allow-write).
    #[arg(long)]
    pub allow_destructive: bool,
    /// Comma-separated toolsets, or `all` [default: apps,releases,reviews,vitals].
    /// With --dynamic-toolsets: the toolsets enabled at start [default: none].
    #[arg(long, value_delimiter = ',', value_name = "TOOLSET,...")]
    pub toolsets: Vec<String>,
    /// Show the tools the server starts with when toolsets are enabled on demand.
    #[arg(long)]
    pub dynamic_toolsets: bool,
    /// Extra directory that tools may read files from or save files to, as passed to
    /// `serve --allow-path`. Repeatable.
    #[arg(long, value_name = "DIR")]
    pub allow_path: Vec<PathBuf>,
    #[command(flatten)]
    pub files: FilesArgs,
}

#[derive(Debug, Args)]
#[command(after_help = "\
The user file tools.toml next to profiles.toml (~/.config/play-console-mcp/tools.toml) is \
always read when it exists. Pass the same --tools-file options as to `serve` to include more \
files.

Format:

  [[tools]]
  name = \"latest_reviews\"
  description = \"Latest reviews of the main app\"
  operation = \"list_reviews\"
  jq = \"[.reviews[] | {reviewId, authorName}]\"

  [tools.args]
  packageName = \"com.example.app\"
  maxResults = 10

`operation` is a tool name of a Google Play API operation (see `api_search` or \
`play-console-mcp tools list --toolsets all --allow-destructive`); `args` are fixed arguments \
of that tool, which the agent cannot override; `jq` is an optional filter for the response. \
Operations that upload or download files cannot be custom tools, and names of operations, \
composite tools and other built-in tools cannot be reused.")]
pub struct FilesArgs {
    /// Additional custom tools file, as passed to `serve --tools-file`. Repeatable.
    #[arg(long, value_name = "PATH")]
    pub tools_file: Vec<PathBuf>,
}

pub fn run(command: ToolsCommand) -> anyhow::Result<()> {
    let repo = ProfileRepo::open_default()?;
    let default = user_tools_file(&repo);
    match command {
        ToolsCommand::List(args) => {
            let custom = load(Some(&default), &args.files.tools_file)?;
            let options = options(&args, custom)?;
            let files = FilePolicy::with_defaults(&args.allow_path).map_err(|err| anyhow!(err))?;
            let registry = ToolRegistry::new(&options).map_err(|err| anyhow!(err))?;
            print!("{}", render(&registry, &options.custom_tools));
            println!("Local files: {}", files.describe_roots());
        }
        ToolsCommand::Check(args) => {
            let tools = load(Some(&default), &args.tools_file)?;
            print!("{}", check_report(&tools, &default, &args.tools_file));
        }
    }
    Ok(())
}

/// Файл пользователя: `tools.toml` в каталоге файла профилей.
pub fn user_tools_file(repo: &ProfileRepo) -> PathBuf {
    repo.path()
        .parent()
        .map_or_else(|| PathBuf::from(TOOLS_FILE), |dir| dir.join(TOOLS_FILE))
}

/// Загружает инструменты из файла пользователя `default` (если он есть) и из `extra`
/// (обязательны). Один и тот же файл, переданный дважды, читается один раз.
pub fn load(default: Option<&Path>, extra: &[PathBuf]) -> anyhow::Result<Vec<CustomTool>> {
    let default = default.filter(|path| path.exists());
    let mut tools = Vec::new();
    let mut seen = Vec::new();
    for path in default
        .into_iter()
        .chain(extra.iter().map(PathBuf::as_path))
    {
        let key = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
        if seen.contains(&key) {
            continue;
        }
        seen.push(key);
        tools.extend(load_file(path)?);
    }
    let composite: Vec<&str> = composite::all().iter().map(|tool| tool.name).collect();
    check_names(&tools, &composite).map_err(|err| anyhow!(err))?;
    Ok(tools)
}

fn load_file(path: &Path) -> anyhow::Result<Vec<CustomTool>> {
    let source = path.display().to_string();
    let text = std::fs::read_to_string(path)
        .with_context(|| format!("cannot read the custom tools file {source}"))?;
    let file: CustomToolsFile =
        toml::from_str(&text).map_err(|err| anyhow!("{source}: invalid tools file: {err}"))?;
    file.tools
        .into_iter()
        .map(|def| CustomTool::compile(def, &source).map_err(|err| anyhow!(err)))
        .collect()
}

fn options(args: &ListArgs, custom_tools: Vec<CustomTool>) -> anyhow::Result<ServerOptions> {
    let toolsets = normalize_toolsets(&args.toolsets).map_err(|err| anyhow!(err))?;
    Ok(ServerOptions {
        max_access: access_from_flags(args.allow_write, args.allow_destructive),
        toolsets: (!toolsets.is_empty()).then_some(toolsets),
        dynamic_toolsets: args.dynamic_toolsets,
        custom_tools,
        ..ServerOptions::default()
    })
}

/// Таблица `TOOL ACCESS TOOLSET API METHOD PATH`, отсортированная по набору и имени.
/// `custom` — пользовательские инструменты, по которым построен реестр.
fn render(registry: &ToolRegistry, custom: &[CustomTool]) -> String {
    let mut rows: Vec<[String; 5]> = registry
        .iter()
        .map(|tool| {
            let (toolset, api, path) = match tool.kind {
                ToolKind::Operation(op) => {
                    let marker = if takes_file(op) {
                        " [file]"
                    } else if takes_save_to(op) {
                        " [save_to]"
                    } else {
                        ""
                    };
                    (
                        op.toolset,
                        op.api.to_owned(),
                        format!("{} {}{marker}", op.method.as_str(), op.path),
                    )
                }
                ToolKind::Composite(index) => (
                    registry
                        .composite_tools()
                        .get(index)
                        .map_or(COMPOSITE_TOOLSET, |tool| tool.toolset),
                    "-".to_owned(),
                    "(composite)".to_owned(),
                ),
                ToolKind::Custom(index) => match custom.get(index) {
                    Some(def) => {
                        let op = def.operation;
                        (
                            CUSTOM_TOOLSET,
                            op.api.to_owned(),
                            format!("{} {} ({})", op.method.as_str(), op.path, op.tool_name),
                        )
                    }
                    None => (CUSTOM_TOOLSET, "-".to_owned(), "-".to_owned()),
                },
                ToolKind::ApiSearch => ("-", "-".to_owned(), "(search, no API call)".to_owned()),
                ToolKind::ApiRequest => {
                    ("-", "any".to_owned(), "(any relative API path)".to_owned())
                }
                ToolKind::ListToolsets | ToolKind::EnableToolset | ToolKind::DisableToolset => (
                    "-",
                    "-".to_owned(),
                    "(toolsets of this session, no API call)".to_owned(),
                ),
            };
            [
                tool.tool.name.to_string(),
                access_name(tool.access).to_owned(),
                toolset.to_owned(),
                api,
                path,
            ]
        })
        .collect();
    rows.sort_by(|a, b| (&a[2], &a[0]).cmp(&(&b[2], &b[0])));
    let header = ["TOOL", "ACCESS", "TOOLSET", "API", "METHOD PATH"];
    let mut widths = header.map(str::len);
    for row in &rows {
        for (width, cell) in widths.iter_mut().zip(row.iter()) {
            *width = (*width).max(cell.len());
        }
    }
    let line = |cells: [&str; 5]| {
        let [tool, access, toolset, api, path] = cells;
        format!(
            "{tool:<w0$}  {access:<w1$}  {toolset:<w2$}  {api:<w3$}  {path}\n",
            w0 = widths[0],
            w1 = widths[1],
            w2 = widths[2],
            w3 = widths[3],
        )
    };
    let mut out = line(header);
    for row in &rows {
        out.push_str(&line([&row[0], &row[1], &row[2], &row[3], &row[4]]));
    }
    let enabled = registry.enabled_toolsets();
    let toolsets = if enabled.is_empty() {
        "none".to_owned()
    } else {
        enabled.join(",")
    };
    out.push_str(&format!(
        "{} tools; access: {}; toolsets: {}{}\n",
        rows.len(),
        access_name(registry.max_access()),
        toolsets,
        if registry.is_dynamic() {
            " (more with `enable_toolset`)"
        } else {
            ""
        }
    ));
    let skipped = custom
        .iter()
        .filter(|tool| registry.get(&tool.name).is_none())
        .count();
    if skipped > 0 {
        out.push_str(&format!(
            "{skipped} custom tool(s) above the access level are not registered.\n"
        ));
    }
    out
}

/// Таблица пользовательских инструментов для `tools check`.
fn render_custom(tools: &[CustomTool]) -> String {
    let width = tools
        .iter()
        .map(|t| t.name.len())
        .max()
        .unwrap_or(0)
        .max("TOOL".len());
    let mut out = format!("{:<width$}  {:<11}  OPERATION\n", "TOOL", "ACCESS");
    for tool in tools {
        let mut details = Vec::new();
        if !tool.fixed_args().is_empty() {
            let names: Vec<&str> = tool.fixed_args().keys().map(String::as_str).collect();
            details.push(format!("fixed: {}", names.join(", ")));
        }
        if tool.jq().is_some() {
            details.push("jq".to_owned());
        }
        details.push(tool.source.clone());
        out.push_str(&format!(
            "{:<width$}  {:<11}  {}  ({})\n",
            tool.name,
            access_name(tool.access()),
            tool.operation.tool_name,
            details.join("; ")
        ));
    }
    out.push_str(
        "\nTools above the server's access level (--allow-write, --allow-destructive) are not \
         registered.\n",
    );
    out
}

/// Итог `tools check`: какие файлы проверены и сколько в них инструментов.
fn check_report(tools: &[CustomTool], default: &Path, extra: &[PathBuf]) -> String {
    let mut out = String::new();
    let mut files: Vec<String> = Vec::new();
    if default.exists() {
        files.push(default.display().to_string());
    } else {
        out.push_str(&format!(
            "User file {} does not exist.\n",
            default.display()
        ));
    }
    for path in extra {
        let file = path.display().to_string();
        if !files.contains(&file) {
            files.push(file);
        }
    }
    for file in &files {
        let count = tools.iter().filter(|tool| &tool.source == file).count();
        out.push_str(&format!("{file}: OK, {count} tool(s)\n"));
    }
    if tools.is_empty() {
        out.push_str("No custom tools defined.\n");
    } else {
        out.push('\n');
        out.push_str(&render_custom(tools));
    }
    out
}

#[cfg(test)]
pub(crate) mod tests {
    use play_console_api::AccessLevel;

    use super::*;

    pub(crate) const SAMPLE: &str = r#"
[[tools]]
name = "latest_reviews"
description = "Latest reviews of the main app"
operation = "list_reviews"
jq = "[.reviews[] | {reviewId, authorName}]"

[tools.args]
packageName = "com.example.app"
maxResults = 10

[[tools]]
name = "open_edit"
description = "Open an edit of the main app"
operation = "create_edit"

[tools.args]
packageName = "com.example.app"
"#;

    fn write(dir: &Path, name: &str, text: &str) -> PathBuf {
        let path = dir.join(name);
        std::fs::write(&path, text).unwrap();
        path
    }

    fn list_with(args: &[&str], custom: Vec<CustomTool>) -> String {
        #[derive(Debug, clap::Parser)]
        struct Wrapper {
            #[command(subcommand)]
            command: ToolsCommand,
        }
        use clap::Parser;
        let mut argv = vec!["tools", "list"];
        argv.extend_from_slice(args);
        let ToolsCommand::List(args) = Wrapper::try_parse_from(argv).unwrap().command else {
            panic!("expected tools list");
        };
        let options = options(&args, custom).unwrap();
        render(&ToolRegistry::new(&options).unwrap(), &options.custom_tools)
    }

    fn list(args: &[&str]) -> String {
        list_with(args, Vec::new())
    }

    #[test]
    fn lists_registered_tools() {
        let text = list(&[]);
        assert!(text.starts_with("TOOL "), "{text}");
        assert!(text.contains("search_apps"), "{text}");
        assert!(!text.contains("create_edit"), "{text}");
        assert!(text.contains("access: read-only; toolsets: apps,releases,reviews,vitals"));

        let text = list(&["--allow-write", "--toolsets", "releases"]);
        let line = text
            .lines()
            .find(|line| line.starts_with("create_edit "))
            .unwrap();
        assert!(line.contains("write") && line.contains("POST "), "{line}");
        assert!(!text.contains("commit_edit"), "{text}");
        assert!(!text.contains("search_apps"), "{text}");

        let text = list(&["--allow-destructive", "--toolsets", "all"]);
        assert!(text.contains("commit_edit"), "{text}");
        // Операции с файлами помечены, составные инструменты — без пути.
        let row = |name: &str| {
            text.lines()
                .find(|line| line.starts_with(&format!("{name} ")))
                .unwrap_or_else(|| panic!("{name}: {text}"))
                .to_owned()
        };
        assert!(row("upload_edit_bundle").ends_with("[file]"));
        assert!(row("create_account_custom_app").ends_with("[file]"));
        assert!(row("download_generated_apk").ends_with("[save_to]"));
        let bundle = row("bundle_upload");
        assert!(
            bundle.contains("releases") && bundle.ends_with("(composite)"),
            "{bundle}"
        );
        assert!(row("release_manage").contains(" write "));

        let text = list(&["--dynamic-toolsets"]);
        assert!(text.contains("enable_toolset"), "{text}");
        assert!(!text.contains("search_apps"), "{text}");
        assert!(text.contains("toolsets: none (more with"), "{text}");
    }

    #[test]
    fn lists_custom_tools() {
        let dir = tempfile::tempdir().unwrap();
        let path = write(dir.path(), "tools.toml", SAMPLE);
        let custom = load(Some(&path), &[]).unwrap();
        let text = list_with(&[], custom.clone());
        let line = text
            .lines()
            .find(|line| line.starts_with("latest_reviews "))
            .unwrap();
        assert!(
            line.contains("custom") && line.contains("(list_reviews)"),
            "{line}"
        );
        assert!(!text.contains("open_edit"), "{text}");
        assert!(
            text.contains("1 custom tool(s) above the access level"),
            "{text}"
        );

        let text = list_with(&["--allow-write"], custom);
        assert!(text.contains("open_edit"), "{text}");
        assert!(!text.contains("above the access level"), "{text}");
    }

    #[test]
    fn user_file_is_next_to_profiles() {
        let dir = tempfile::tempdir().unwrap();
        let repo = ProfileRepo::in_dir(dir.path());
        assert_eq!(user_tools_file(&repo), dir.path().join("tools.toml"));
    }

    #[test]
    fn loads_and_checks() {
        let dir = tempfile::tempdir().unwrap();
        let path = write(dir.path(), "tools.toml", SAMPLE);
        let tools = load(Some(&path), &[]).unwrap();
        assert_eq!(tools.len(), 2);
        assert_eq!(tools[0].access(), AccessLevel::Read);
        assert_eq!(tools[1].access(), AccessLevel::Write);

        let report = check_report(&tools, &path, &[]);
        assert!(report.contains("OK, 2 tool(s)"), "{report}");
        assert!(report.contains("latest_reviews"), "{report}");
        assert!(
            report.contains("fixed: maxResults, packageName; jq"),
            "{report}"
        );
        assert!(report.contains("write"), "{report}");

        let missing = dir.path().join("none.toml");
        assert!(load(Some(&missing), &[]).unwrap().is_empty());
        let report = check_report(&[], &missing, &[]);
        assert!(report.contains("does not exist"), "{report}");
        assert!(report.contains("No custom tools"), "{report}");
    }

    #[test]
    fn reports_errors_with_file_name() {
        let dir = tempfile::tempdir().unwrap();
        let bad_toml = write(dir.path(), "a.toml", "[[tools]\nname = 1");
        let err = load(None, &[bad_toml]).unwrap_err().to_string();
        assert!(err.contains("a.toml: invalid tools file"), "{err}");

        let unknown = write(
            dir.path(),
            "b.toml",
            "[[tools]]\nname = \"x\"\ndescription = \"d\"\noperation = \"list_reviews\"\n\
             headers = { Authorization = \"x\" }\n",
        );
        let err = load(None, &[unknown]).unwrap_err().to_string();
        assert!(err.contains("unknown field `headers`"), "{err}");

        let bad_op = write(
            dir.path(),
            "c.toml",
            "[[tools]]\nname = \"x\"\ndescription = \"d\"\noperation = \"get_everything\"\n",
        );
        let err = load(None, &[bad_op]).unwrap_err().to_string();
        assert!(err.contains("c.toml: tool `x`: unknown operation"), "{err}");

        let missing = dir.path().join("missing.toml");
        let err = load(None, &[missing]).unwrap_err().to_string();
        assert!(err.contains("cannot read"), "{err}");

        // Файл пользователя, переданный ещё и через `--tools-file`, читается один раз.
        let user = write(dir.path(), "tools.toml", SAMPLE);
        assert_eq!(
            load(Some(&user), std::slice::from_ref(&user))
                .unwrap()
                .len(),
            2
        );
        let project = write(dir.path(), "project.toml", SAMPLE);
        let err = load(Some(&user), &[project]).unwrap_err().to_string();
        assert!(err.contains("defined more than once"), "{err}");

        for name in [
            "list_reviews",
            "api_request",
            "enable_toolset",
            "bundle_upload",
            "app_overview",
        ] {
            let builtin = write(
                dir.path(),
                "d.toml",
                &format!(
                    "[[tools]]\nname = \"{name}\"\ndescription = \"d\"\noperation = \"list_reviews\"\n"
                ),
            );
            let err = load(None, &[builtin]).unwrap_err().to_string();
            assert!(
                err.contains("same name as a built-in tool"),
                "{name}: {err}"
            );
        }
    }
}
