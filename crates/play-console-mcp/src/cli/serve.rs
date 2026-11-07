//! `play-console-mcp serve` — запуск MCP-сервера через stdio.
//!
//! stdout занят протоколом MCP, всё остальное (логи, ошибки запуска) — только в stderr.
//! Ошибка запуска (нет ключа, хранилище недоступно, неизвестный набор) возвращается до
//! начала протокола: в stdout ничего не пишется, код выхода ненулевой.
//!
//! Уровень доступа и наборы: флаги командной строки, если заданы, иначе настройки профиля,
//! иначе только чтение и наборы по умолчанию. Ключ сервисного аккаунта — только из
//! системного хранилища по профилю; access token выпускается лениво, при первом запросе к
//! API, поэтому запуск и `initialize`/`tools/list` обходятся без сети.
//!
//! Пользовательские инструменты (`tools.toml` рядом с `profiles.toml` и `--tools-file`)
//! загружаются и проверяются до начала протокола. Фильтры `jq` выполняются в дочернем
//! процессе этого же бинарника ([`crate::cli::jq_worker`]).

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context as _, anyhow, bail};
use clap::Args;
use play_console_api::auth::{KEYRING_SERVICE, KeyStore, KeyringStore, KeyringVault};
use play_console_api::executor::{ApiClient, ClientConfig};
use play_console_api::external::ExternalClient;
use play_console_api::key::mask_email;
use play_console_api::{AccessLevel, CachedTokens};
use play_console_mcp_core::composite::SecretVault;
use play_console_mcp_core::server::PROCESSING_INPUT_LIMIT;
use play_console_mcp_core::{
    ALL_TOOLSETS, FilePolicy, PlayConsoleServer, ServerOptions, Services, ToolRegistry,
    access_from_flags, access_name, normalize_toolsets,
};
use rmcp::ServiceExt;
use rmcp::transport::stdio;
use tracing_subscriber::EnvFilter;

use crate::cli::{jq_worker, tools};
use crate::profiles::{
    DEFAULT_PROFILE, PROFILE_ENV, ProfileRepo, ProfileSettings, load_profile_with,
    validate_profile_name,
};
use crate::ui::{TerminalUi, Ui};

/// Таймаут запроса к API по умолчанию, секунды.
pub const DEFAULT_TIMEOUT_SECS: u64 = 60;
/// Лимит ответа, возвращаемого агенту, по умолчанию: 256 KiB.
pub const DEFAULT_MAX_RESPONSE_BYTES: usize = 256 * 1024;
/// Нижняя граница таймаута передачи файлов (загрузка сборок, скачивание отчётов), секунды:
/// большие файлы не укладываются в таймаут обычного запроса.
pub const MIN_TRANSFER_TIMEOUT_SECS: u64 = 300;
/// Уровень логов в stderr, если не задан ни `--log-level`, ни `RUST_LOG`.
const DEFAULT_LOG_LEVEL: &str = "warn";

#[derive(Debug, Clone, Args)]
#[command(after_help = "\
Access level and toolsets: flags given on the command line win; without them the settings \
saved for the profile are used. Without any, the server is read-only and exposes the default \
toolsets: apps, releases, reviews, vitals. --allow-write registers tools that change data \
(including changes inside an open edit); --allow-destructive also registers tools that publish \
to users, affect money or delete data (committing an edit, rollouts, refunds, prices, users and \
permissions, replies to reviews) and implies --allow-write. Use --toolsets all for every \
toolset; `play-console-mcp toolsets` lists them with tool counts. Tools above the access level \
are not registered at all: calling them explains which flag enables them.

Dynamic toolsets: with --dynamic-toolsets (or `dynamic_toolsets = true` in the profile) the \
server starts with only `api_search`, `api_request`, `list_toolsets`, `enable_toolset` and \
`disable_toolset` (plus the toolsets of --toolsets and custom tools); the agent enables the \
toolsets it needs, and the client is notified that the tool list changed. The access level \
does not change: enabled toolsets get only the tools the flags allow.

Custom tools: the file tools.toml next to profiles.toml (~/.config/play-console-mcp/tools.toml) \
is always read when it exists; --tools-file adds more files. Each custom tool calls one \
operation with fixed arguments and an optional `jq` filter; see `play-console-mcp tools check \
--help` for the format.

Service account key: read only from the profile (the JSON key in the system keychain); store \
it with `play-console-mcp auth login`. The key is never read from environment variables, \
GOOGLE_APPLICATION_CREDENTIALS, gcloud files or command-line arguments. Access tokens are \
requested on the first API call and kept in memory only, so starting the server needs no \
network.

Responses: tools return the JSON response of the Google API. When there is a next page, the \
response is wrapped as {\"result\", \"pagination\": {\"next_page_token\", \"pass_as\"}}. \
Tools with a JSON response and `api_request` take an optional `jq` filter (jaq dialect), run \
in a separate process with an empty environment and a timeout. --max-response-bytes limits \
the text returned to the agent (after the filter). Values that look like credentials \
(private keys, tokens, signed URLs, upload session URLs) are replaced with \"[redacted]\" in \
every response and error, and a note says so.

Local files: file arguments of tools (`file` of upload tools such as upload_edit_bundle, \
`save_to` of download tools and of api_request, files of composite tools such as \
bundle_upload) must be inside the server's working directory (unless it is the filesystem \
root or the home directory), the system temp directory, or a directory given with \
--allow-path. The temp directory is allowed for scratch files and downloads; other programs \
share it, so keep nothing private there. Paths are checked after resolving `..` and symbolic \
links: a link that leads outside these directories is rejected, and existing files are never \
overwritten.

Logs go to stderr only (stdout carries the MCP protocol). The level comes from --log-level, \
otherwise from RUST_LOG, otherwise `warn`.")]
pub struct ServeArgs {
    /// Profile with the service account key [default: default].
    #[arg(long, env = PROFILE_ENV)]
    pub profile: Option<String>,
    /// Register tools that create or change data (including changes inside an open edit).
    #[arg(long)]
    pub allow_write: bool,
    /// Register tools that publish to users, affect money or delete data (implies
    /// --allow-write).
    #[arg(long)]
    pub allow_destructive: bool,
    /// Comma-separated toolsets to enable, or `all` [default: apps,releases,reviews,vitals].
    /// With --dynamic-toolsets: the toolsets enabled at start [default: none].
    #[arg(long, value_delimiter = ',', value_name = "TOOLSET,...")]
    pub toolsets: Vec<String>,
    /// Load toolsets on demand: start with only the search, request and toolset tools, and
    /// let the agent enable toolsets with `enable_toolset`.
    #[arg(long)]
    pub dynamic_toolsets: bool,
    /// Additional custom tools file (same format as ~/.config/play-console-mcp/tools.toml).
    /// Repeatable.
    #[arg(long, value_name = "PATH")]
    pub tools_file: Vec<PathBuf>,
    /// Extra directory that tools may read files from or save files to. Repeatable.
    #[arg(long, value_name = "DIR")]
    pub allow_path: Vec<PathBuf>,
    /// Timeout of one API request, in seconds (file transfers get at least 300).
    #[arg(long, value_name = "SECONDS", default_value_t = DEFAULT_TIMEOUT_SECS)]
    pub timeout: u64,
    /// Maximum size of a tool result returned to the agent; larger results are an error.
    #[arg(long, value_name = "BYTES", default_value_t = DEFAULT_MAX_RESPONSE_BYTES)]
    pub max_response_bytes: usize,
    /// Log level or filter for stderr, e.g. `info` or `play_console_mcp_core=debug`.
    #[arg(long, value_name = "LEVEL")]
    pub log_level: Option<String>,
    /// Print the effective profile, access level and toolsets, then exit without starting
    /// the server (no network).
    #[arg(long)]
    pub status: bool,
}

impl ServeArgs {
    fn profile(&self) -> &str {
        self.profile.as_deref().unwrap_or(DEFAULT_PROFILE)
    }

    /// Проверка аргументов до обращения к хранилищу.
    fn validate(&self) -> anyhow::Result<()> {
        if self.timeout == 0 {
            bail!("--timeout must be greater than 0");
        }
        if self.max_response_bytes == 0 {
            bail!("--max-response-bytes must be greater than 0");
        }
        // Неизвестный набор в флагах — ошибка до обращения к профилю и хранилищу ключей.
        normalize_toolsets(&self.toolsets).map_err(|err| anyhow!(err))?;
        validate_profile_name(self.profile())
    }
}

pub async fn run(args: ServeArgs) -> anyhow::Result<()> {
    init_logging(args.log_level.as_deref())?;
    args.validate()?;
    let repo = ProfileRepo::open_default()?;
    if args.status {
        return status(&KeyringStore, &repo, &args, &mut TerminalUi);
    }
    let setup = Setup::load(&args, &KeyringStore, &repo)?;
    tracing::info!(
        profile = %setup.options.profile.as_deref().unwrap_or_default(),
        access = ?setup.options.max_access,
        toolsets = ?setup.options.toolsets,
        dynamic_toolsets = setup.options.dynamic_toolsets,
        custom_tools = setup.options.custom_tools.len(),
        "запуск MCP-сервера Google Play Console"
    );
    let server = setup.server()?;
    let running = server
        .serve(stdio())
        .await
        .context("MCP initialization over stdio failed")?;
    running.waiting().await.context("MCP server task failed")?;
    Ok(())
}

/// Логи — только в stderr: stdout занят протоколом MCP.
fn init_logging(level: Option<&str>) -> anyhow::Result<()> {
    let filter = match level {
        Some(level) => EnvFilter::try_new(level)
            .map_err(|err| anyhow!("invalid --log-level `{level}`: {err}"))?,
        None => {
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new(DEFAULT_LOG_LEVEL))
        }
    };
    // Повторная инициализация (тесты) не ошибка: остаётся первый подписчик.
    let _ = tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .with_ansi(false)
        .with_env_filter(filter)
        .try_init();
    Ok(())
}

/// Всё, что нужно для запуска сервера: настройки ядра, политика файлов, клиенты и хранилище
/// секретов профиля.
pub struct Setup {
    pub options: ServerOptions,
    pub files: FilePolicy,
    pub config: ClientConfig,
    pub transfer_timeout: Duration,
    pub vault: Arc<dyn SecretVault>,
}

impl Setup {
    /// Читает профиль (ключ — из `store`) и собирает настройки сервера.
    pub fn load(
        args: &ServeArgs,
        store: &dyn KeyStore,
        repo: &ProfileRepo,
    ) -> anyhow::Result<Self> {
        args.validate()?;
        let files = FilePolicy::with_defaults(&args.allow_path).map_err(|err| anyhow!(err))?;
        let profile_name = args.profile();
        let profile = load_profile_with(repo, store, profile_name)
            .with_context(|| format!("cannot load profile `{profile_name}`"))?;
        let mut options = effective_options(args, &profile.settings)?;
        options.custom_tools = tools::load(Some(&tools::user_tools_file(repo)), &args.tools_file)?;
        options.jq = jq_worker::current_runner();
        // Ключ уходит в источник токенов; токен выпускается при первом запросе.
        let tokens = CachedTokens::service_account(profile.key)
            .map_err(|err| anyhow!("cannot use the service account key: {err}"))?;
        let mut config = ClientConfig::new(Some(Arc::new(tokens)))
            .map_err(|err| anyhow!("cannot configure the Google Play API client: {err}"))?;
        config.timeout = Duration::from_secs(args.timeout);
        config.max_response_bytes = args.max_response_bytes;
        Ok(Self {
            options,
            files,
            config,
            transfer_timeout: Duration::from_secs(args.timeout.max(MIN_TRANSFER_TIMEOUT_SECS)),
            vault: Arc::new(KeyringVault::new(profile_name)),
        })
    }

    pub fn server(self) -> anyhow::Result<PlayConsoleServer> {
        let api = ApiClient::new(self.config)
            .map_err(|err| anyhow!("cannot create the Google Play API client: {err}"))?;
        let external = ExternalClient::new(self.transfer_timeout, PROCESSING_INPUT_LIMIT)
            .map_err(|err| anyhow!("cannot create the HTTP client for file transfers: {err}"))?;
        PlayConsoleServer::new(
            Services {
                api,
                external,
                vault: self.vault,
            },
            self.options,
            self.files,
        )
        .map_err(|err| anyhow!(err))
    }
}

/// Откуда взята настройка.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Source {
    Flags,
    Profile,
    Default,
}

impl Source {
    fn label(self) -> &'static str {
        match self {
            Self::Flags => "from command-line flags",
            Self::Profile => "from profile settings",
            Self::Default => "default",
        }
    }
}

/// Уровень доступа: флаги командной строки, если заданы, иначе настройки профиля.
/// В обоих случаях `allow_destructive` подразумевает запись.
fn effective_access(args: &ServeArgs, settings: &ProfileSettings) -> (AccessLevel, Source) {
    if args.allow_write || args.allow_destructive {
        (
            access_from_flags(args.allow_write, args.allow_destructive),
            Source::Flags,
        )
    } else {
        let level = access_from_flags(settings.allow_write, settings.allow_destructive);
        let source = if level == AccessLevel::Read {
            Source::Default
        } else {
            Source::Profile
        };
        (level, source)
    }
}

/// Наборы: `--toolsets`, если задан, иначе из профиля; пусто — наборы по умолчанию (`None`).
fn effective_toolsets(
    args: &ServeArgs,
    settings: &ProfileSettings,
) -> anyhow::Result<(Option<Vec<String>>, Source)> {
    let cli = normalize_toolsets(&args.toolsets).map_err(|err| anyhow!(err))?;
    if !cli.is_empty() {
        return Ok((Some(cli), Source::Flags));
    }
    let saved =
        normalize_toolsets(&settings.toolsets).map_err(|err| anyhow!("profile settings: {err}"))?;
    Ok(if saved.is_empty() {
        (None, Source::Default)
    } else {
        (Some(saved), Source::Profile)
    })
}

fn effective_options(
    args: &ServeArgs,
    settings: &ProfileSettings,
) -> anyhow::Result<ServerOptions> {
    let (max_access, _) = effective_access(args, settings);
    let (toolsets, _) = effective_toolsets(args, settings)?;
    Ok(ServerOptions {
        max_access,
        toolsets,
        dynamic_toolsets: args.dynamic_toolsets || settings.dynamic_toolsets,
        profile: Some(args.profile().to_owned()),
        packages: settings.packages.clone(),
        reports_bucket: settings.reports_bucket.clone(),
        ..ServerOptions::default()
    })
}

/// `serve --status`: действующие настройки сервера без запуска и без запросов к API.
/// Ключ не выводится: печатается только, сохранён ли он, и адрес сервисного аккаунта в маске.
pub fn status(
    store: &dyn KeyStore,
    repo: &ProfileRepo,
    args: &ServeArgs,
    ui: &mut dyn Ui,
) -> anyhow::Result<()> {
    args.validate()?;
    let profile = args.profile();
    let settings = repo.get(profile)?.unwrap_or_default();
    let has_key = store.contains(profile)?;
    let (access, access_source) = effective_access(args, &settings);
    let (_, toolsets_source) = effective_toolsets(args, &settings)?;
    let tools_file = tools::user_tools_file(repo);
    let options = ServerOptions {
        custom_tools: tools::load(Some(&tools_file), &args.tools_file)?,
        ..effective_options(args, &settings)?
    };
    let registry = ToolRegistry::new(&options).map_err(|err| anyhow!(err))?;
    let files = FilePolicy::with_defaults(&args.allow_path).map_err(|err| anyhow!(err))?;

    ui.say(&format!("Profile:   {profile}"));
    ui.say(&format!(
        "Key:       {}",
        if has_key {
            format!("stored in the system keychain (service `{KEYRING_SERVICE}`)")
        } else {
            format!(
                "not found; store it with `play-console-mcp auth login --profile {profile} \
                 --key-file <service-account.json>`"
            )
        }
    ));
    ui.say(&format!(
        "Account:   {}",
        settings
            .client_email
            .as_deref()
            .map_or_else(|| "unknown".to_owned(), mask_email)
    ));
    ui.say(&format!(
        "Project:   {}",
        settings.project_id.as_deref().unwrap_or("unknown")
    ));
    ui.say(&format!(
        "Access:    {} ({}; {})",
        access_name(access),
        access_description(access),
        access_source.label()
    ));
    let enabled = registry.enabled_toolsets();
    let toolsets_text = if enabled.len() == play_console_api::spec::toolsets().len() {
        ALL_TOOLSETS.to_owned()
    } else if enabled.is_empty() {
        "none".to_owned()
    } else {
        enabled.join(",")
    };
    ui.say(&format!(
        "Toolsets:  {toolsets_text} ({})",
        toolsets_source.label()
    ));
    // В динамическом режиме это наборы при запуске (без выбора — ни одного), остальные
    // агент включает сам.
    let dynamic = match (args.dynamic_toolsets, settings.dynamic_toolsets) {
        (true, _) => format!("on ({})", Source::Flags.label()),
        (false, true) => format!("on ({})", Source::Profile.label()),
        (false, false) => "off".to_owned(),
    };
    ui.say(&format!("Dynamic:   {dynamic}"));
    ui.say(&format!("Tools:     {}", registry.len()));
    let custom_registered = options
        .custom_tools
        .iter()
        .filter(|tool| registry.get(&tool.name).is_some())
        .count();
    ui.say(&format!(
        "Custom:    {} defined, {custom_registered} registered (user file: {}{})",
        options.custom_tools.len(),
        tools_file.display(),
        if tools_file.exists() {
            ""
        } else {
            ", not found"
        }
    ));
    ui.say(&format!(
        "Packages:  {}",
        if settings.packages.is_empty() {
            "none".to_owned()
        } else {
            settings.packages.join(", ")
        }
    ));
    ui.say(&format!(
        "Reports:   {}",
        settings
            .reports_bucket
            .as_deref()
            .unwrap_or("bucket not set (report_download needs it)")
    ));
    ui.say(&format!("Files:     {}", files.describe_roots()));
    ui.say(&format!("Profiles:  {}", repo.path().display()));
    if !has_key {
        ui.say("The server cannot start until the profile has a service account key.");
    }
    Ok(())
}

fn access_description(access: AccessLevel) -> &'static str {
    match access {
        AccessLevel::Read => "read tools only",
        AccessLevel::Write => "read and write tools, no publishing, money or delete",
        AccessLevel::Destructive => "read, write, publish and delete tools",
    }
}

#[cfg(test)]
mod tests {
    use play_console_api::auth::MemoryStore;
    use play_console_api::executor::ServiceHosts;
    use play_console_api::oauth::SCOPES;
    use play_console_api::{CachedTokens, ServiceAccountFetcher};
    use play_console_mcp_core::composite::testing::MemoryVault;
    use rmcp::model::CallToolRequestParams;
    use serde_json::json;
    use wiremock::matchers::{header, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use super::*;
    use crate::testing::generated_key;
    use crate::ui::testing::ScriptedUi;

    #[derive(Debug, clap::Parser)]
    struct Wrapper {
        #[command(flatten)]
        serve: ServeArgs,
    }

    fn try_parse(args: &[&str]) -> Result<ServeArgs, clap::Error> {
        use clap::Parser;
        let mut argv = vec!["serve"];
        argv.extend_from_slice(args);
        Wrapper::try_parse_from(argv).map(|w| w.serve)
    }

    fn parse(args: &[&str]) -> ServeArgs {
        try_parse(args).unwrap()
    }

    fn settings(write: bool, destructive: bool, toolsets: &[&str]) -> ProfileSettings {
        ProfileSettings {
            client_email: Some("publisher@test-project.iam.gserviceaccount.com".into()),
            project_id: Some("test-project".into()),
            packages: vec!["com.example.app".into()],
            allow_write: write,
            allow_destructive: destructive,
            toolsets: toolsets.iter().map(|s| s.to_string()).collect(),
            ..ProfileSettings::default()
        }
    }

    fn options(args: &[&str], saved: &ProfileSettings) -> ServerOptions {
        effective_options(&parse(args), saved).unwrap()
    }

    /// Временный каталог профилей и хранилище в памяти: настоящий keychain не трогаем.
    fn fixture(
        settings: Option<ProfileSettings>,
        with_key: bool,
    ) -> (tempfile::TempDir, ProfileRepo, MemoryStore) {
        let dir = tempfile::tempdir().unwrap();
        let repo = ProfileRepo::in_dir(dir.path().join("config"));
        if let Some(settings) = settings {
            repo.upsert("ci", settings).unwrap();
        }
        let store = MemoryStore::new();
        if with_key {
            store.set("ci", &generated_key("test-project")).unwrap();
        }
        (dir, repo, store)
    }

    fn status_text(args: &[&str], repo: &ProfileRepo, store: &MemoryStore) -> String {
        let mut ui = ScriptedUi::answering(&[]);
        status(store, repo, &parse(args), &mut ui).unwrap();
        ui.text()
    }

    #[test]
    fn defaults() {
        let args = parse(&[]);
        assert_eq!(args.timeout, DEFAULT_TIMEOUT_SECS);
        assert_eq!(args.max_response_bytes, DEFAULT_MAX_RESPONSE_BYTES);
        let options = options(&[], &ProfileSettings::default());
        assert_eq!(options.max_access, AccessLevel::Read);
        assert_eq!(options.toolsets, None);
        assert!(try_parse(&["--timeout", "0"]).unwrap().validate().is_err());
        assert!(
            try_parse(&["--max-response-bytes", "0"])
                .unwrap()
                .validate()
                .is_err()
        );
        assert!(parse(&["--profile", "bad name"]).validate().is_err());
    }

    #[test]
    fn cli_flags_win_over_profile() {
        let saved = settings(true, false, &["listing"]);
        let from_profile = options(&[], &saved);
        assert_eq!(from_profile.max_access, AccessLevel::Write);
        assert_eq!(from_profile.toolsets, Some(vec!["listing".to_owned()]));
        assert_eq!(from_profile.packages, ["com.example.app"]);

        let flags = options(
            &["--allow-destructive", "--toolsets", "apps, reviews"],
            &saved,
        );
        assert_eq!(flags.max_access, AccessLevel::Destructive);
        assert_eq!(
            flags.toolsets,
            Some(vec!["apps".to_owned(), "reviews".to_owned()])
        );

        let all = options(&["--toolsets", "all"], &saved);
        assert_eq!(
            all.toolsets.unwrap().len(),
            play_console_api::spec::toolsets().len()
        );
        let err = effective_options(&parse(&["--toolsets", "nope"]), &saved).unwrap_err();
        assert!(err.to_string().contains("unknown toolset `nope`"), "{err}");
        let broken = settings(false, false, &["nope"]);
        let err = effective_options(&parse(&[]), &broken).unwrap_err();
        assert!(err.to_string().contains("profile settings"), "{err}");
    }

    #[test]
    fn dynamic_toolsets_from_flag_or_profile() {
        assert!(!options(&[], &ProfileSettings::default()).dynamic_toolsets);
        assert!(options(&["--dynamic-toolsets"], &ProfileSettings::default()).dynamic_toolsets);
        let saved = ProfileSettings {
            dynamic_toolsets: true,
            ..ProfileSettings::default()
        };
        let opts = options(&[], &saved);
        assert!(opts.dynamic_toolsets);
        assert_eq!(opts.toolsets, None);

        let (_dir, repo, store) = fixture(Some(saved), true);
        let text = status_text(&["--profile", "ci"], &repo, &store);
        assert!(
            text.contains("Dynamic:   on (from profile settings)"),
            "{text}"
        );
        assert!(text.contains("Toolsets:  none"), "{text}");
        assert!(text.contains("Tools:     5"), "{text}");
    }

    #[test]
    fn status_counts_custom_tools() {
        let (dir, repo, store) = fixture(Some(settings(false, false, &[])), true);
        let text = status_text(&["--profile", "ci"], &repo, &store);
        assert!(text.contains("Dynamic:   off"), "{text}");
        assert!(
            text.contains("Custom:    0 defined, 0 registered (user file: "),
            "{text}"
        );
        assert!(text.contains("tools.toml, not found)"), "{text}");

        std::fs::write(
            dir.path().join("config").join("tools.toml"),
            crate::cli::tools::tests::SAMPLE,
        )
        .unwrap();
        let text = status_text(&["--profile", "ci"], &repo, &store);
        // Инструмент записи определён, но без --allow-write не зарегистрирован.
        assert!(
            text.contains("Custom:    2 defined, 1 registered"),
            "{text}"
        );
        let text = status_text(&["--profile", "ci", "--allow-write"], &repo, &store);
        assert!(
            text.contains("Custom:    2 defined, 2 registered"),
            "{text}"
        );

        // `--tools-file` добавляет файл; ошибка в нём — ошибка запуска.
        let extra = dir.path().join("project.toml");
        std::fs::write(&extra, "[[tools]]\nname = \"x\"\n").unwrap();
        let mut ui = ScriptedUi::answering(&[]);
        let args = parse(&["--profile", "ci", "--tools-file", extra.to_str().unwrap()]);
        let err = status(&store, &repo, &args, &mut ui).unwrap_err();
        assert!(err.to_string().contains("project.toml"), "{err}");
        let err = Setup::load(&args, &store, &repo).err().unwrap();
        assert!(format!("{err:#}").contains("project.toml"), "{err:#}");
    }

    #[test]
    fn status_shows_settings_without_key_values() {
        let (_dir, repo, store) = fixture(Some(settings(false, true, &[])), true);
        let text = status_text(&["--profile", "ci"], &repo, &store);
        assert!(text.contains("Profile:   ci"), "{text}");
        assert!(text.contains("stored in the system keychain"), "{text}");
        assert!(text.contains("Account:   pu***@"), "{text}");
        assert!(!text.contains("publisher@"), "{text}");
        assert!(text.contains("Project:   test-project"), "{text}");
        assert!(text.contains("Access:    destructive"), "{text}");
        assert!(text.contains("from profile settings"), "{text}");
        assert!(
            text.contains("Toolsets:  apps,releases,reviews,vitals (default)"),
            "{text}"
        );
        assert!(text.contains("Packages:  com.example.app"), "{text}");
        assert!(!text.contains("cannot start"), "{text}");
        assert!(!text.contains("PRIVATE KEY"), "{text}");

        let (_dir, repo, store) = fixture(None, false);
        let text = status_text(&["--profile", "ci", "--toolsets", "all"], &repo, &store);
        assert!(text.contains("Key:       not found"), "{text}");
        assert!(text.contains("Toolsets:  all"), "{text}");
        assert!(text.contains("cannot start"), "{text}");
    }

    #[test]
    fn allowed_paths_and_reports_bucket() {
        let saved = ProfileSettings {
            reports_bucket: Some("pubsite_prod_rev_0123456789".into()),
            ..settings(false, false, &[])
        };
        assert_eq!(
            options(&[], &saved).reports_bucket.as_deref(),
            Some("pubsite_prod_rev_0123456789")
        );

        let (dir, repo, store) = fixture(Some(saved), true);
        let extra = dir.path().join("builds");
        std::fs::create_dir(&extra).unwrap();
        let extra_arg = extra.to_str().unwrap();
        let args = ["--profile", "ci", "--allow-path", extra_arg];
        assert_eq!(parse(&args).allow_path, std::slice::from_ref(&extra));
        let text = status_text(&args, &repo, &store);
        assert!(
            text.contains("Reports:   pubsite_prod_rev_0123456789"),
            "{text}"
        );
        let canonical = extra.canonicalize().unwrap();
        assert!(text.contains(&canonical.display().to_string()), "{text}");

        // Несуществующий каталог — ошибка запуска, а не молча пустой список.
        let missing = dir.path().join("missing");
        let args = parse(&["--profile", "ci", "--allow-path", missing.to_str().unwrap()]);
        assert!(Setup::load(&args, &store, &repo).is_err());

        let setup = Setup::load(
            &parse(&["--profile", "ci", "--timeout", "5"]),
            &store,
            &repo,
        )
        .unwrap();
        assert_eq!(
            setup.transfer_timeout,
            Duration::from_secs(MIN_TRANSFER_TIMEOUT_SECS)
        );
        assert!(!setup.files.is_disabled());
        assert_eq!(
            setup.options.reports_bucket.as_deref(),
            Some("pubsite_prod_rev_0123456789")
        );
    }

    #[test]
    fn setup_requires_a_key() {
        let (_dir, repo, store) = fixture(Some(settings(false, false, &[])), false);
        let err = Setup::load(&parse(&["--profile", "ci"]), &store, &repo)
            .err()
            .unwrap();
        let text = format!("{err:#}");
        assert!(text.contains("auth login --profile ci"), "{text}");
    }

    #[tokio::test]
    async fn serves_tools_from_profile() {
        let api = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/token"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "access_token": "ya29.served-token-0123456789",
                "expires_in": 3600,
                "token_type": "Bearer"
            })))
            .expect(1)
            .mount(&api)
            .await;
        Mock::given(method("GET"))
            .and(path("/v1beta1/apps:search"))
            .and(header(
                "authorization",
                "Bearer ya29.served-token-0123456789",
            ))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "apps": [{"name": "apps/com.example.app", "packageName": "com.example.app"}]
            })))
            .expect(1)
            .mount(&api)
            .await;

        let (_dir, repo, store) = fixture(Some(settings(false, false, &[])), true);
        let mut setup = Setup::load(&parse(&["--profile", "ci"]), &store, &repo).unwrap();
        // Запуск не обращается к сети: токен ещё не запрошен.
        assert_eq!(api.received_requests().await.unwrap().len(), 0);
        setup.config.services = ServiceHosts::all_at(&api.uri()).unwrap();
        let fetcher = ServiceAccountFetcher::new(generated_key("test-project"), SCOPES)
            .unwrap()
            .with_token_url(&format!("{}/token", api.uri()))
            .unwrap();
        setup.config.tokens = Some(Arc::new(CachedTokens::new(fetcher)));
        // Настоящий keychain в тестах не трогаем.
        setup.vault = Arc::new(MemoryVault::default());
        let server = setup.server().unwrap();

        let (server_io, client_io) = tokio::io::duplex(1024 * 1024);
        let handle = tokio::spawn(async move {
            let running = server.serve(server_io).await.unwrap();
            let _ = running.waiting().await;
        });
        let client = ().serve(client_io).await.unwrap();

        let info = client.peer_info().unwrap();
        let instructions = info.instructions.as_deref().unwrap();
        assert!(
            instructions.contains("auth login --profile ci"),
            "{instructions}"
        );
        assert!(instructions.contains("`com.example.app`"), "{instructions}");
        let tools = client.list_all_tools().await.unwrap();
        assert!(tools.iter().any(|t| t.name == "search_apps"));
        assert!(
            tools
                .iter()
                .all(|t| t.annotations.as_ref().and_then(|a| a.read_only_hint) == Some(true))
        );

        let result = client
            .call_tool(CallToolRequestParams::new("search_apps"))
            .await
            .unwrap();
        assert_eq!(result.is_error, Some(false), "{result:?}");
        let text = serde_json::to_string(&result.content).unwrap();
        assert!(text.contains("com.example.app"), "{text}");
        assert!(!text.contains("served-token"), "{text}");

        client.cancel().await.unwrap();
        handle.await.unwrap();
    }
}
