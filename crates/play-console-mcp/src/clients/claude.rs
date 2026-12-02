//! Claude Code: регистрация через `claude mcp add`.
//!
//! Конфигурацию Claude Code (`~/.claude.json`, `.mcp.json`) напрямую не правим — только через
//! его CLI, чтобы не задеть чужие записи. Читаем её только затем, чтобы замена записи не
//! потеряла переменные окружения ([`is_up_to_date`]).

use std::io;
use std::path::Path;
use std::process::Command;

use anyhow::{Context, bail};
use mcp_kit::registrations::ConfigPaths;
use mcp_kit::replacement::{self, ClaudeScope, NewEntry, Replacement};

use super::{
    Existing, IDENTITY, RegisterOptions, Registration, Scope, ServerSpec,
    confirm_foreign_replacement, shell_join,
};
use crate::ui::Ui;

/// Имя исполняемого файла Claude Code CLI.
pub const CLAUDE_PROGRAM: &str = "claude";

/// Результат внешней команды.
#[derive(Debug, Clone, Default)]
pub struct CommandOutput {
    pub success: bool,
    pub stdout: String,
    pub stderr: String,
}

/// Запуск внешних команд; в тестах подменяется записью вызовов или поддельным `claude`.
pub trait CommandRunner {
    fn run(&mut self, program: &str, args: &[String]) -> io::Result<CommandOutput>;
}

/// Запуск через `std::process::Command`.
#[derive(Debug, Default)]
pub struct SystemRunner;

/// Запасное имя программы, если `program` не нашлась.
///
/// На Windows `Command` ищет в PATH только `<имя>.exe`, а установка Claude Code через npm
/// кладёт обёртку `claude.cmd`. Rust экранирует аргументы для `.cmd` сам и отказывается
/// запускать, если безопасно экранировать нельзя. В других ОС и при других ошибках запасного
/// имени нет.
fn windows_cmd_fallback(program: &str, windows: bool, err: &io::Error) -> Option<String> {
    (windows && err.kind() == io::ErrorKind::NotFound && !program.contains('.'))
        .then(|| format!("{program}.cmd"))
}

impl CommandRunner for SystemRunner {
    fn run(&mut self, program: &str, args: &[String]) -> io::Result<CommandOutput> {
        let output = match Command::new(program).args(args).output() {
            Err(err) => match windows_cmd_fallback(program, cfg!(windows), &err) {
                Some(fallback) => Command::new(fallback).args(args).output()?,
                None => return Err(err),
            },
            Ok(output) => output,
        };
        Ok(CommandOutput {
            success: output.status.success(),
            stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
        })
    }
}

fn strings(args: &[&str]) -> Vec<String> {
    args.iter().map(|arg| (*arg).to_owned()).collect()
}

/// Аргументы `claude mcp add --scope <scope> <name> -- <exe> serve --profile <p>`.
pub fn add_args(scope: Scope, spec: &ServerSpec) -> Vec<String> {
    let mut args = strings(&[
        "mcp",
        "add",
        "--scope",
        scope.as_str(),
        spec.name.as_str(),
        "--",
    ]);
    args.push(spec.command.clone());
    args.extend(spec.args.iter().cloned());
    args
}

/// Аргументы `claude mcp remove --scope <scope> <name>`.
pub fn remove_args(scope: Scope, name: &str) -> Vec<String> {
    strings(&["mcp", "remove", "--scope", scope.as_str(), name])
}

/// Аргументы `claude mcp get <name>`.
pub fn get_args(name: &str) -> Vec<String> {
    strings(&["mcp", "get", name])
}

fn display(args: &[String]) -> String {
    shell_join(std::iter::once(CLAUDE_PROGRAM).chain(args.iter().map(String::as_str)))
}

/// Проверяет, что Claude Code CLI доступен, до первого вопроса пользователю.
pub fn ensure_available(runner: &mut dyn CommandRunner) -> anyhow::Result<()> {
    match runner.run(CLAUDE_PROGRAM, &["--version".to_owned()]) {
        Ok(output) if output.success => Ok(()),
        Ok(output) => bail!(
            "`{CLAUDE_PROGRAM} --version` failed: {}",
            output.stderr.trim()
        ),
        Err(err) if err.kind() == io::ErrorKind::NotFound => bail!(
            "Claude Code CLI `{CLAUDE_PROGRAM}` was not found in PATH; install Claude Code first"
        ),
        Err(err) => Err(err).context("failed to run Claude Code CLI"),
    }
}

/// Сообщение Claude Code о том, что сервер с таким именем уже есть.
fn already_exists(output: &CommandOutput) -> bool {
    let text = format!("{}\n{}", output.stdout, output.stderr).to_ascii_lowercase();
    text.contains("already exists")
}

/// Проверяет по конфигурации Claude Code запись `spec.name` в области `scope`. `true` — она
/// уже запускает эту команду, менять нечего.
///
/// `claude mcp` не меняет готовую запись: её удаляют и добавляют новую, а значений её
/// переменных окружения программа не знает. Поэтому замена, которая потеряла бы переменные, —
/// ошибка. Без нужного файла (он есть, но не читается) этого не узнать, и это тоже ошибка.
/// Проверять нужно до первого вызова `claude`.
pub fn is_up_to_date(paths: &ConfigPaths, scope: Scope, spec: &ServerSpec) -> anyhow::Result<bool> {
    let new = NewEntry {
        scope: match scope {
            Scope::User => ClaudeScope::User,
            Scope::Project => ClaudeScope::Project,
            Scope::Local => ClaudeScope::Local,
        },
        name: &spec.name,
        command: Path::new(&spec.command),
        args: &spec.args,
    };
    match replacement::check(paths, &IDENTITY, new) {
        Err(problem) => bail!(
            "cannot check whether Claude Code already has MCP server `{}`: {problem}. Nothing \
             was changed",
            spec.name
        ),
        Ok(Replacement::Allowed) => Ok(false),
        Ok(Replacement::UpToDate) => Ok(true),
        Ok(Replacement::LosesEnv(names)) => bail!(
            "MCP server `{}` in Claude Code ({} scope) has environment variables ({}) that the \
             new entry would lose: Claude Code can only replace the whole entry, and \
             {} does not read their values. Nothing was changed. To keep the \
             variables, change the command of the entry by hand to `{}`. If you do not need \
             them, remove the entry yourself with `{}` and run connect again",
            spec.name,
            scope.as_str(),
            names.join(", "),
            IDENTITY.exe_stem,
            spec.display(),
            display(&remove_args(scope, &spec.name)),
        ),
    }
}

/// Запись сервера по выводу `claude mcp get` (строки `Command:`, `Args:`).
#[derive(Debug, Clone, PartialEq, Eq)]
struct Entry {
    command: Option<String>,
    /// Аргументы по пробелам: Claude Code склеивает их без кавычек. Нужны только для
    /// профиля, а в его имени пробелов нет.
    args: Vec<String>,
}

impl Entry {
    /// Разбирает вывод `claude mcp get`; `None` — записи нет (команда не удалась).
    fn parse(output: &CommandOutput) -> Option<Self> {
        if !output.success {
            return None;
        }
        let field = |name: &str| {
            output
                .stdout
                .lines()
                .find_map(|line| line.trim().strip_prefix(name).map(str::trim))
        };
        Some(Self {
            command: field("Command:").map(str::to_owned),
            args: field("Args:")
                .unwrap_or_default()
                .split_whitespace()
                .map(str::to_owned)
                .collect(),
        })
    }

    fn existing(&self, profile: &str) -> Existing {
        Existing::classify(
            self.command.as_deref(),
            self.args.iter().map(String::as_str),
            profile,
        )
    }
}

fn run_checked(runner: &mut dyn CommandRunner, args: &[String]) -> anyhow::Result<CommandOutput> {
    runner
        .run(CLAUDE_PROGRAM, args)
        .with_context(|| format!("failed to run `{}`", display(args)))
}

fn run_ok(runner: &mut dyn CommandRunner, args: &[String]) -> anyhow::Result<()> {
    let output = run_checked(runner, args)?;
    if !output.success {
        bail!("`{}` failed: {}", display(args), output.stderr.trim());
    }
    Ok(())
}

/// Регистрирует сервер в Claude Code.
///
/// Своя запись с тем же именем и профилем заменяется после подтверждения (или сразу с
/// `yes`). Чужая запись или запись другого профиля заменяется только после явного ответа в
/// терминале или с `force`: `yes` её не перезаписывает. С `dry_run` выполняется только
/// `claude mcp get`. Запись заменяется целиком: что она уже такая или потеряет переменные,
/// проверяют до вызова ([`is_up_to_date`] в `connect`, свои проверки в `ui`).
pub fn register(
    runner: &mut dyn CommandRunner,
    ui: &mut dyn Ui,
    scope: Scope,
    spec: &ServerSpec,
    options: RegisterOptions,
) -> anyhow::Result<Registration> {
    let name = spec.name.as_str();
    let add = add_args(scope, spec);
    ui.say(&format!(
        "Claude Code ({} scope) will get MCP server `{name}`:\n  {}",
        scope.as_str(),
        display(&add)
    ));

    if options.dry_run {
        return dry_run(runner, ui, spec, options);
    }
    if !options.yes && !ui.confirm("Register the server in Claude Code?", false)? {
        return Ok(Registration::Declined);
    }

    let output = run_checked(runner, &add)?;
    if output.success {
        return Ok(Registration::Changed);
    }
    if !already_exists(&output) {
        bail!("`{}` failed: {}", display(&add), output.stderr.trim());
    }

    let existing = Entry::parse(&run_checked(runner, &get_args(name))?)
        .map_or(Existing::Foreign, |entry| entry.existing(&spec.profile));
    let remove = remove_args(scope, name);
    ui.say(&format!(
        "Claude Code already has MCP server `{name}` ({}). It will be replaced:\n  {}\n  {}",
        existing.describe(),
        display(&remove),
        display(&add)
    ));
    let replace = if existing == Existing::SameProfile {
        options.yes || ui.confirm("Replace the existing entry?", false)?
    } else {
        confirm_foreign_replacement(ui, "Claude Code", name, &existing, options)?
    };
    if !replace {
        return Ok(Registration::Declined);
    }
    run_ok(runner, &remove)?;
    run_ok(runner, &add)?;
    Ok(Registration::Changed)
}

/// `--dry-run`: по `claude mcp get` показывает, добавится запись или заменит прежнюю.
fn dry_run(
    runner: &mut dyn CommandRunner,
    ui: &mut dyn Ui,
    spec: &ServerSpec,
    options: RegisterOptions,
) -> anyhow::Result<Registration> {
    let name = spec.name.as_str();
    let Some(entry) = Entry::parse(&run_checked(runner, &get_args(name))?) else {
        ui.say(&format!(
            "Claude Code has no MCP server `{name}` yet: it would be added."
        ));
        return Ok(Registration::DryRun);
    };
    let existing = entry.existing(&spec.profile);
    let condition = match existing {
        Existing::SameProfile => "after confirmation",
        _ if options.force => "because of --force",
        _ => "only after an explicit answer in the terminal or with --force",
    };
    ui.say(&format!(
        "Claude Code already has MCP server `{name}` ({}): it would be replaced {condition}.",
        existing.describe()
    ));
    Ok(Registration::DryRun)
}

#[cfg(test)]
pub mod testing {
    use std::collections::VecDeque;

    use super::*;

    /// Записывает вызовы и возвращает заранее заданные результаты; `claude` не запускается.
    #[derive(Debug, Default)]
    pub struct FakeRunner {
        pub calls: Vec<Vec<String>>,
        pub results: VecDeque<CommandOutput>,
    }

    impl CommandRunner for FakeRunner {
        fn run(&mut self, program: &str, args: &[String]) -> io::Result<CommandOutput> {
            assert_eq!(program, CLAUDE_PROGRAM);
            self.calls.push(args.to_vec());
            Ok(self.results.pop_front().unwrap_or(CommandOutput {
                success: true,
                ..Default::default()
            }))
        }
    }

    /// Конфигурация Claude Code во временном каталоге `dir`, который считается текущим.
    pub fn config_paths(dir: &Path) -> ConfigPaths {
        ConfigPaths {
            claude_json: Some(dir.join("claude.json")),
            project_mcp_json: Some(dir.join(".mcp.json")),
            codex_config: None,
        }
    }

    /// Ответ `claude mcp add`, когда сервер с таким именем уже есть.
    pub fn exists() -> CommandOutput {
        CommandOutput {
            success: false,
            stderr: "MCP server play-console already exists in user config".into(),
            ..Default::default()
        }
    }

    /// Ответ `claude mcp get` для записи пользовательской области с командой `command` и
    /// аргументами `args`.
    pub fn get_output(command: &str, args: &[&str]) -> CommandOutput {
        CommandOutput {
            success: true,
            stdout: format!(
                "play-console:\n  Scope: User config (available in all your projects)\n  \
                 Status: ✓ Connected\n  Type: stdio\n  Command: {command}\n  \
                 Args: {}\n  Environment:\n",
                args.join(" ")
            ),
            ..Default::default()
        }
    }

    /// Ответ `claude mcp get`, когда записи нет.
    pub fn not_found() -> CommandOutput {
        CommandOutput {
            success: false,
            stderr: "No MCP server found with name: play-console".into(),
            ..Default::default()
        }
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::PathBuf;

    use serde_json::{Value, json};

    use super::testing::{FakeRunner, config_paths, exists, get_output, not_found};
    use super::*;
    use crate::clients::TEST_EXE;
    use crate::profiles::PROFILE_ENV;
    use crate::ui::testing::ScriptedUi;

    const OWN: &str = "/opt/homebrew/bin/play-console-mcp";

    fn spec() -> ServerSpec {
        ServerSpec {
            name: "play-console".into(),
            profile: "default".into(),
            command: TEST_EXE.into(),
            args: vec!["serve".into(), "--profile".into(), "default".into()],
        }
    }

    fn yes() -> RegisterOptions {
        RegisterOptions {
            yes: true,
            ..Default::default()
        }
    }

    fn runner(results: Vec<CommandOutput>) -> FakeRunner {
        FakeRunner {
            results: results.into(),
            ..Default::default()
        }
    }

    #[test]
    fn windows_falls_back_to_cmd_wrapper() {
        let not_found = io::Error::from(io::ErrorKind::NotFound);
        assert_eq!(
            windows_cmd_fallback(CLAUDE_PROGRAM, true, &not_found).as_deref(),
            Some("claude.cmd")
        );
        assert_eq!(
            windows_cmd_fallback(CLAUDE_PROGRAM, false, &not_found),
            None
        );
        let denied = io::Error::from(io::ErrorKind::PermissionDenied);
        assert_eq!(windows_cmd_fallback(CLAUDE_PROGRAM, true, &denied), None);
        assert_eq!(windows_cmd_fallback("claude.cmd", true, &not_found), None);
    }

    #[test]
    fn builds_argv() {
        assert_eq!(
            add_args(Scope::Local, &spec()),
            [
                "mcp",
                "add",
                "--scope",
                "local",
                "play-console",
                "--",
                TEST_EXE,
                "serve",
                "--profile",
                "default"
            ]
        );
        assert_eq!(
            remove_args(Scope::Project, "gplay-x"),
            ["mcp", "remove", "--scope", "project", "gplay-x"]
        );
        assert_eq!(get_args("gplay-x"), ["mcp", "get", "gplay-x"]);
    }

    #[test]
    fn parses_existing_entries() {
        let entry = |output: CommandOutput| Entry::parse(&output).unwrap();
        let own = entry(get_output(OWN, &["serve", "--profile", "default"]));
        assert_eq!(own.existing("default"), Existing::SameProfile);
        assert_eq!(
            entry(get_output(OWN, &["serve", "--profile", "work"])).existing("default"),
            Existing::OtherProfile("work".into())
        );
        assert_eq!(
            entry(get_output("npx", &["serve"])).existing("default"),
            Existing::Foreign
        );
        assert_eq!(Entry::parse(&not_found()), None);
    }

    #[test]
    fn entry_with_old_flags_is_the_same_profile() {
        let dir = r"C:\Users\Jane Doe\My Projects\app";
        let args = ["serve", "--profile", "default", "--allow-path", dir];
        let entry = Entry::parse(&get_output(TEST_EXE, &args)).unwrap();
        assert_eq!(entry.existing("default"), Existing::SameProfile);
    }

    #[test]
    fn register_with_confirmation() {
        let mut runner = FakeRunner::default();
        let mut ui = ScriptedUi::answering(&["y"]);
        let outcome = register(
            &mut runner,
            &mut ui,
            Scope::User,
            &spec(),
            Default::default(),
        )
        .unwrap();
        assert_eq!(outcome, Registration::Changed);
        assert_eq!(runner.calls, [add_args(Scope::User, &spec())]);
        assert!(
            ui.text()
                .contains("claude mcp add --scope user play-console --")
        );
    }

    #[test]
    fn declined_or_unanswered_registration_runs_nothing() {
        for answer in ["n", ""] {
            let mut ui = ScriptedUi::answering(&[answer]);
            let mut runner = FakeRunner::default();
            let outcome = register(
                &mut runner,
                &mut ui,
                Scope::User,
                &spec(),
                Default::default(),
            )
            .unwrap();
            assert_eq!(outcome, Registration::Declined);
            assert!(runner.calls.is_empty());
        }
        // Нет ответа (EOF) — ошибка ввода, конфигурация не меняется.
        let mut runner = FakeRunner::default();
        let mut ui = ScriptedUi::default();
        assert!(
            register(
                &mut runner,
                &mut ui,
                Scope::User,
                &spec(),
                Default::default()
            )
            .is_err()
        );
        assert!(runner.calls.is_empty());
    }

    /// `mcpServers` с одной записью `play-console`: команда, `serve --profile default` и
    /// переменные окружения `env`.
    fn servers(command: &str, env: Value) -> Value {
        json!({"play-console": {
            "command": command, "args": ["serve", "--profile", "default"], "env": env,
        }})
    }

    fn write_json(path: Option<&PathBuf>, value: &Value) {
        fs::write(path.unwrap(), value.to_string()).unwrap();
    }

    #[test]
    fn replacement_that_loses_variables_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let paths = config_paths(dir.path());
        // Файлов нет: добавится новая запись.
        for scope in [Scope::User, Scope::Project, Scope::Local] {
            assert!(!is_up_to_date(&paths, scope, &spec()).unwrap());
        }

        let env = json!({"HTTPS_PROXY": "s3cr3t", "RUST_LOG": "s3cr3t", PROFILE_ENV: "default"});
        let old = servers(OWN, env.clone());
        let user = json!({"mcpServers": old});
        let local = json!({"projects": {dir.path().to_str().unwrap(): {"mcpServers": old}}});
        for (scope, path, config) in [
            (Scope::User, &paths.claude_json, &user),
            (Scope::Project, &paths.project_mcp_json, &user),
            (Scope::Local, &paths.claude_json, &local),
        ] {
            write_json(path.as_ref(), config);
            let err = is_up_to_date(&paths, scope, &spec())
                .unwrap_err()
                .to_string();
            for text in [
                "`play-console`",
                "(HTTPS_PROXY, RUST_LOG)",
                &format!("by hand to `{}`", spec().display()),
                &format!(
                    "`claude mcp remove --scope {} play-console`",
                    scope.as_str()
                ),
            ] {
                assert!(err.contains(text), "{text}: {err}");
            }
            assert!(!err.contains("s3cr3t"), "{err}");
            // Запись другой области не мешает.
            for other in [Scope::User, Scope::Project, Scope::Local] {
                assert_eq!(
                    is_up_to_date(&paths, other, &spec()).is_err(),
                    other == scope
                );
            }

            // Та же команда: менять нечего, переменные останутся.
            let same = config
                .to_string()
                .replace(OWN, &TEST_EXE.replace('\\', r"\\"));
            fs::write(path.as_ref().unwrap(), same).unwrap();
            assert!(is_up_to_date(&paths, scope, &spec()).unwrap());
            fs::remove_file(path.as_ref().unwrap()).unwrap();
        }

        // Без переменных и с одной переменной профиля запись можно заменить.
        for env in [json!({}), json!({PROFILE_ENV: "default"})] {
            let config = json!({"mcpServers": servers(OWN, env)});
            write_json(paths.claude_json.as_ref(), &config);
            assert!(!is_up_to_date(&paths, Scope::User, &spec()).unwrap());
        }
        // Чужую запись заменяют только после явного ответа, её переменные не нужны.
        let config = json!({"mcpServers": servers("npx", env)});
        write_json(paths.claude_json.as_ref(), &config);
        assert!(!is_up_to_date(&paths, Scope::User, &spec()).unwrap());
    }

    #[test]
    fn unreadable_config_of_the_scope_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let paths = config_paths(dir.path());
        fs::write(paths.claude_json.as_ref().unwrap(), "{").unwrap();
        for scope in [Scope::User, Scope::Local] {
            let err = is_up_to_date(&paths, scope, &spec())
                .unwrap_err()
                .to_string();
            assert!(err.contains("claude.json"), "{err}");
        }
        assert!(!is_up_to_date(&paths, Scope::Project, &spec()).unwrap());
    }

    #[test]
    fn replaces_own_entry_of_the_same_profile() {
        let mut runner = runner(vec![
            exists(),
            get_output(OWN, &["serve", "--profile", "default"]),
        ]);
        let mut ui = ScriptedUi::default();
        let outcome = register(&mut runner, &mut ui, Scope::User, &spec(), yes()).unwrap();
        assert_eq!(outcome, Registration::Changed);
        assert_eq!(
            runner.calls,
            [
                add_args(Scope::User, &spec()),
                get_args("play-console"),
                remove_args(Scope::User, "play-console"),
                add_args(Scope::User, &spec())
            ]
        );
        assert!(ui.questions.is_empty());
    }

    #[test]
    fn foreign_or_other_profile_entry_needs_an_answer_or_force() {
        for existing in [
            get_output("node", &["server.js"]),
            get_output(OWN, &["serve", "--profile", "work"]),
        ] {
            // `--yes` такую запись не перезаписывает.
            let mut runner = runner(vec![exists(), existing.clone()]);
            let mut ui = ScriptedUi::default();
            let err = register(&mut runner, &mut ui, Scope::User, &spec(), yes()).unwrap_err();
            assert!(err.to_string().contains("--force"), "{err}");
            assert_eq!(
                runner.calls,
                [add_args(Scope::User, &spec()), get_args("play-console")]
            );

            // Интерактивно — только после явного «да»; отказ ничего не удаляет.
            let mut runner = self::runner(vec![exists(), existing.clone()]);
            let mut ui = ScriptedUi::answering(&["y", "n"]);
            let outcome = register(
                &mut runner,
                &mut ui,
                Scope::User,
                &spec(),
                Default::default(),
            )
            .unwrap();
            assert_eq!(outcome, Registration::Declined);
            assert_eq!(runner.calls.len(), 2);

            let mut runner = self::runner(vec![exists(), existing.clone()]);
            let mut ui = ScriptedUi::answering(&["y", "y"]);
            let outcome = register(
                &mut runner,
                &mut ui,
                Scope::User,
                &spec(),
                Default::default(),
            )
            .unwrap();
            assert_eq!(outcome, Registration::Changed);
            assert_eq!(runner.calls.len(), 4);

            // `--yes --force` — без вопросов.
            let mut runner = self::runner(vec![exists(), existing]);
            let mut ui = ScriptedUi::default();
            let options = RegisterOptions {
                force: true,
                ..yes()
            };
            let outcome = register(&mut runner, &mut ui, Scope::User, &spec(), options).unwrap();
            assert_eq!(outcome, Registration::Changed);
            assert_eq!(runner.calls.len(), 4);
            assert!(ui.text().contains("because of --force"), "{}", ui.text());
        }
    }

    #[test]
    fn other_profile_is_named() {
        let mut runner = runner(vec![
            exists(),
            get_output(OWN, &["serve", "--profile", "work"]),
        ]);
        let mut ui = ScriptedUi::answering(&["y", "n"]);
        register(
            &mut runner,
            &mut ui,
            Scope::User,
            &spec(),
            Default::default(),
        )
        .unwrap();
        assert!(
            ui.text().contains("another profile, `work`"),
            "{}",
            ui.text()
        );
    }

    #[test]
    fn dry_run_only_reads() {
        let options = RegisterOptions {
            dry_run: true,
            ..Default::default()
        };
        let cases = [
            (not_found(), "would be added"),
            (
                get_output(OWN, &["serve", "--profile", "default"]),
                "replaced after confirmation",
            ),
            (
                get_output("npx", &["other"]),
                "only after an explicit answer",
            ),
        ];
        for (output, text) in cases {
            let mut runner = runner(vec![output]);
            let mut ui = ScriptedUi::default();
            let outcome = register(&mut runner, &mut ui, Scope::User, &spec(), options).unwrap();
            assert_eq!(outcome, Registration::DryRun);
            assert_eq!(runner.calls, [get_args("play-console")]);
            assert!(ui.questions.is_empty());
            assert!(ui.text().contains(text), "{text}: {}", ui.text());
        }
    }

    #[test]
    fn other_failures_are_errors() {
        let mut runner = runner(vec![CommandOutput {
            success: false,
            stderr: "boom".into(),
            ..Default::default()
        }]);
        let mut ui = ScriptedUi::default();
        let err = register(&mut runner, &mut ui, Scope::User, &spec(), yes()).unwrap_err();
        assert!(err.to_string().contains("boom"));
        assert_eq!(runner.calls.len(), 1);
    }

    /// Поддельный `claude`: shell-скрипт во временном каталоге хранит одну запись в файле и
    /// понимает `--version`, `mcp add`, `mcp get`, `mcp remove`. Запускается через `sh`,
    /// чтобы не зависеть от прав на исполнение и PATH.
    #[cfg(unix)]
    mod fake_cli {
        use super::*;

        const SCRIPT: &str = r#"#!/bin/sh
dir=$(dirname "$0")
echo "$*" >> "$dir/calls"
case "$1 $2" in
  "--version ") echo "2.0.0 (Claude Code)" ;;
  "mcp add")
    if [ -f "$dir/entry" ]; then
      echo "MCP server $5 already exists in $4 config" >&2
      exit 1
    fi
    shift 6
    echo "$*" > "$dir/entry" ;;
  "mcp get")
    if [ ! -f "$dir/entry" ]; then
      echo "No MCP server found with name: $3" >&2
      exit 1
    fi
    read -r cmd args < "$dir/entry"
    printf '%s:\n  Scope: User config (available in all your projects)\n  Type: stdio\n  Command: %s\n  Args: %s\n' "$3" "$cmd" "$args" ;;
  "mcp remove") rm -f "$dir/entry" ;;
  *) echo "unexpected: $*" >&2; exit 2 ;;
esac
"#;

        /// Запускает скрипт `claude` из каталога вместо настоящего CLI.
        struct ScriptRunner {
            script: PathBuf,
        }

        impl CommandRunner for ScriptRunner {
            fn run(&mut self, program: &str, args: &[String]) -> io::Result<CommandOutput> {
                assert_eq!(program, CLAUDE_PROGRAM);
                let mut argv = vec![self.script.display().to_string()];
                argv.extend(args.iter().cloned());
                SystemRunner.run("sh", &argv)
            }
        }

        fn read_calls(dir: &Path) -> Vec<String> {
            fs::read_to_string(dir.join("calls"))
                .unwrap_or_default()
                .lines()
                .map(str::to_owned)
                .collect()
        }

        #[test]
        fn registers_and_replaces_with_a_fake_claude() {
            let dir = tempfile::tempdir().unwrap();
            let script = dir.path().join(CLAUDE_PROGRAM);
            fs::write(&script, SCRIPT).unwrap();
            let mut runner = ScriptRunner { script };
            let mut ui = ScriptedUi::default();

            ensure_available(&mut runner).unwrap();
            let outcome = register(&mut runner, &mut ui, Scope::User, &spec(), yes()).unwrap();
            assert_eq!(outcome, Registration::Changed);
            let entry = fs::read_to_string(dir.path().join("entry")).unwrap();
            assert_eq!(entry.trim(), format!("{TEST_EXE} serve --profile default"));

            assert_eq!(read_calls(dir.path()).len(), 2);

            // Чужая запись: с --yes — отказ, с --force — замена.
            fs::write(dir.path().join("entry"), "npx some-other-server\n").unwrap();
            let err = register(&mut runner, &mut ui, Scope::User, &spec(), yes()).unwrap_err();
            assert!(err.to_string().contains("another server"), "{err}");
            let entry = fs::read_to_string(dir.path().join("entry")).unwrap();
            assert_eq!(entry.trim(), "npx some-other-server");

            let options = RegisterOptions {
                force: true,
                ..yes()
            };
            let outcome = register(&mut runner, &mut ui, Scope::User, &spec(), options).unwrap();
            assert_eq!(outcome, Registration::Changed);
            let entry = fs::read_to_string(dir.path().join("entry")).unwrap();
            assert_eq!(entry.trim(), format!("{TEST_EXE} serve --profile default"));
            assert!(
                read_calls(dir.path())
                    .iter()
                    .any(|call| call.contains("mcp remove"))
            );
        }
    }
}
