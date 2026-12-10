//! `play-console-mcp serve` — запуск MCP-сервера через stdio или HTTP (`--http-config`,
//! [`http_server`]: ключ на стороне сервера, клиенты приходят с токенами доступа).
//!
//! stdout занят протоколом MCP, всё остальное (логи, ошибки запуска) — только в stderr.
//! Ошибка запуска (нет ключа, хранилище недоступно, неизвестный набор) возвращается до
//! начала протокола: в stdout ничего не пишется, код выхода ненулевой.
//!
//! Все настройки сервера через stdio — из профиля ([`ServeSettings`]): права (на macOS — в
//! пределах одобренных владельцем, [`mcp_kit::approval`]), наборы, файлы пользовательских
//! инструментов, таймаут, предел ответа и логи. Меняет их только `play-console-mcp ui`.
//! HTTP-режим настраивается своим файлом (см. [`http_server`]). Учётные данные — только из
//! профиля (ключ сервисного аккаунта и вход через OAuth-клиент — из системного хранилища,
//! gcloud impersonation — через gcloud);
//! access token выпускается лениво, при первом запросе к API, поэтому запуск и
//! `initialize`/`tools/list` обходятся без сети и без запуска gcloud.
//!
//! Пользовательские инструменты (`tools.toml` рядом с `profiles.toml` и файлы
//! `tools_file`) загружаются и проверяются до начала протокола. Фильтры `jq` выполняются в
//! дочернем процессе этого же бинарника ([`crate::cli::jq_worker`]).

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context as _, anyhow, bail};
use clap::Args;
use mcp_kit::approval::{self, ApprovalState, ApprovalStore};
use mcp_kit::settings::ProfileConfig;
use play_console_api::AccessLevel;
use play_console_api::auth::{KeyStore, KeyringStore, KeyringVault};
use play_console_api::executor::{ApiClient, ClientConfig};
use play_console_api::external::ExternalClient;
use play_console_api::oauth::SCOPES;
use play_console_mcp_core::composite::SecretVault;
use play_console_mcp_core::server::PROCESSING_INPUT_LIMIT;
use play_console_mcp_core::{
    FilePolicy, PlayConsoleServer, ServerOptions, Services, ToolRegistry, normalize_toolsets,
};
use rmcp::ServiceExt;
use rmcp::transport::stdio;
use tracing_subscriber::EnvFilter;

use crate::cli::{jq_worker, tools};
use crate::clients::EXE_STEM;
use crate::credentials::{service_token_sources, token_source, warn_toolset_credentials};
use crate::profiles::{
    DEFAULT_PROFILE, PROFILE_ENV, ProfileRepo, ProfileSettings, load_credentials,
};

mod http_server;
mod key_file;

/// Нижняя граница таймаута передачи файлов (загрузка сборок, скачивание отчётов), секунды:
/// большие файлы не укладываются в таймаут обычного запроса.
pub const MIN_TRANSFER_TIMEOUT_SECS: u64 = 300;
/// Уровень логов в stderr, если не задан ни в настройках (`log_level`), ни в `RUST_LOG`.
const DEFAULT_LOG_LEVEL: &str = "warn";

#[derive(Debug, Clone, Args)]
#[command(after_help = "\
Settings: the access level, the extra directories (allow_path), toolsets, custom tools files, \
the request timeout, the response limit and the log level are settings of the profile; change \
them with `play-console-mcp ui` (tab 2, Settings) and restart the MCP client. \
`play-console-mcp auth status` shows the settings in effect.

Access: read-only by default. Write access registers tools that change data (including \
changes inside an open edit); destructive access also registers tools that publish to users, \
affect money or delete data (committing an edit, rollouts, refunds, prices, users and \
permissions, replies to reviews). On macOS, access above read-only takes effect only after the \
owner approved it on this Mac (`play-console-mcp ui` asks for Touch ID or the macOS password); \
without the approval the server runs read-only and says so in stderr. Tools above the access \
level are not registered at all: calling them explains which access they need.

Toolsets: without a choice in the profile the default toolsets are enabled: apps, releases, \
reviews, vitals; `play-console-mcp toolsets` lists all of them with tool counts. With toolsets \
on demand the server starts with only `api_search`, `api_request`, `list_toolsets`, \
`enable_toolset` and `disable_toolset` (plus the toolsets chosen in the profile and custom \
tools); the agent enables the toolsets it needs, and the client is notified that the tool list \
changed. The access level does not change: enabled toolsets get only the tools the access \
allows.

Custom tools: the file tools.toml next to profiles.toml (~/.config/play-console-mcp/tools.toml) \
is always read when it exists; the profile can add more files. Each custom tool calls one \
operation with fixed arguments and an optional `jq` filter; see `play-console-mcp tools check \
--help` for the format.

Credentials: read only from the profile: the JSON key of a service account in the system \
keychain, gcloud impersonation of a service account (`auth login --impersonate`), where \
gcloud prints short-lived tokens and no key exists, or your own Google account through your \
OAuth client (`auth login --oauth-client`), whose refresh token is in the system keychain; \
set them up with `play-console-mcp auth login`. Credentials are never read from environment \
variables, GOOGLE_APPLICATION_CREDENTIALS, gcloud files or command-line arguments (the only \
exception is `key_file` of HTTP mode, below). Access tokens are requested on the first API \
call and kept in memory only, so starting the server needs no network.

Responses: tools return the JSON response of the Google API. When there is a next page, the \
response is wrapped as {\"result\", \"pagination\": {\"next_page_token\", \"pass_as\"}}. \
Tools with a JSON response and `api_request` take an optional `jq` filter (jaq dialect), run \
in a separate process with an empty environment and a timeout. The response limit applies to \
the text returned to the agent (after the filter). Values that look like credentials \
(private keys, tokens, signed URLs, upload session URLs) are replaced with \"[redacted]\" in \
every response and error, and a note says so.

Local files: file arguments of tools (`file` of upload tools such as upload_edit_bundle, \
`save_to` of download tools and of api_request, files of composite tools such as \
bundle_upload) must be inside the server's working directory (unless it is the filesystem \
root or the home directory), the system temp directory, or an extra directory of the profile. \
The temp directory is allowed for scratch files and downloads; other programs share it, so \
keep nothing private there. Paths are checked after resolving `..` and symbolic links: a link \
that leads outside these directories is rejected, and existing files are never overwritten.

Logs go to stderr only (stdout carries the MCP protocol). The level comes from the log level \
of the settings, otherwise from RUST_LOG, otherwise `warn`.

HTTP mode (--http-config): all settings come from the TOML file, and settings of a profile \
(access, toolsets, limits, custom tools, logs) are not used. The server listens on `listen` \
(default 127.0.0.1:8768) and serves MCP at /mcp (Streamable HTTP, stateless, JSON responses) \
and a health check at /health. Fields of the file: listen, allowed_hosts, allowed_origins, \
max_request_bytes (default 1048576), access (read, write or destructive; default read), \
toolsets, tools_file, allow_path, timeout, max_response_bytes, log_level, profile, key_file \
and [[tokens]]. The credentials stay on the server: they come from `profile` (default \
`default`) or, in a container, from `key_file` (a service account key, for example a Docker or \
Kubernetes secret, readable only by its owner, mode 0600 or 0400). With the credentials of a \
profile, the access and directories of the file must also be allowed for the profile and, on \
macOS, approved. Clients send an access token in `Authorization: Bearer <token>`; every \
[[tokens]] entry has name, sha256 (the SHA-256 of the token), access (not above the access of \
the file; default read), toolsets (default: those of the file) and google_token = server or \
client. With google_token = \"client\" the client sends its own Google access token in \
X-Google-Access-Token, and the server uses it for that request only. Requests without a known \
token get HTTP 401. File tools work only with the server directories of allow_path and are not \
registered without them. Requests must use a loopback Host, the `listen` address or one of \
allowed_hosts (a name for any port, or name:port); browser requests are rejected unless their \
Origin is in allowed_origins. Outside loopback, put the server behind a TLS reverse proxy.")]
pub struct ServeArgs {
    /// Profile with the credentials and the settings [default: default].
    #[arg(long, env = PROFILE_ENV)]
    pub profile: Option<String>,
    /// Serve MCP over HTTP instead of stdio, with the settings from this TOML file. The
    /// profile is a field of the file: do not combine with a profile.
    #[arg(long, value_name = "FILE")]
    pub http_config: Option<PathBuf>,
}

pub async fn run(args: ServeArgs) -> anyhow::Result<()> {
    if let Some(path) = &args.http_config {
        if args.profile.is_some() {
            bail!(
                "--http-config cannot be used with --profile or {PROFILE_ENV}: name the \
                 profile in the file (`profile = \"<name>\"`)"
            );
        }
        return http_server::run_from_file(path).await;
    }
    let repo = ProfileRepo::open_default()?;
    let approvals = approval::platform_store(EXE_STEM);
    let settings = ServeSettings::load(args.profile.as_deref(), &repo, approvals.as_deref())?;
    settings.init_logging()?;
    let setup = Setup::load(&settings, &KeyringStore, &repo)?;
    settings.print_warning();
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

/// Фильтр логов: из настроек (`log_level`), иначе `RUST_LOG`, иначе [`DEFAULT_LOG_LEVEL`].
fn log_filter(level: Option<&str>) -> anyhow::Result<EnvFilter> {
    match level {
        Some(level) => {
            EnvFilter::try_new(level).map_err(|err| anyhow!("invalid `log_level` `{level}`: {err}"))
        }
        None => {
            Ok(EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| EnvFilter::new(DEFAULT_LOG_LEVEL)))
        }
    }
}

/// Логи — только в stderr: stdout занят протоколом MCP.
fn init_logging(level: Option<&str>) -> anyhow::Result<()> {
    // Повторная инициализация (тесты) не ошибка: остаётся первый подписчик.
    let _ = tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .with_ansi(false)
        .with_env_filter(log_filter(level)?)
        .try_init();
    Ok(())
}

/// Настройки профиля, с которыми работает сервер через stdio (`serve`, `call`, `ui`).
pub struct ServeSettings {
    pub name: String,
    /// Профиль, как он записан в `profiles.toml`.
    pub profile: ProfileSettings,
    /// Настройки сервера; права — действующие: записанные в профиле и одобренные (macOS).
    pub config: ProfileConfig,
    pub approval: ApprovalState,
    /// Предупреждение для stderr: права профиля урезаны до одобренных.
    pub warning: Option<String>,
}

impl ServeSettings {
    /// Читает настройки профиля; одобренные права — из `approvals` (`None` на платформах
    /// без одобрения). Ключ не читается.
    pub fn load(
        profile: Option<&str>,
        repo: &ProfileRepo,
        approvals: Option<&dyn ApprovalStore>,
    ) -> anyhow::Result<Self> {
        let name = profile.unwrap_or(DEFAULT_PROFILE);
        let profile = repo.settings(name)?;
        let mut config = profile.config();
        let verified = approval::verify(approvals, name, &config.access)
            .with_context(|| settings_error(name))?;
        let warning = verified.warning(EXE_STEM, name);
        config.access = verified.effective;
        Ok(Self {
            name: name.to_owned(),
            profile,
            config,
            approval: verified.state,
            warning,
        })
    }

    /// Настройки для `call` и `ui`: включать наборы по запросу там некому.
    pub fn for_console(mut self) -> anyhow::Result<Self> {
        // Наборы профиля проверяются, даже если их заменяют все наборы.
        toolsets(&self.config.toolsets).with_context(|| settings_error(&self.name))?;
        self.config.toolsets = self.config.console_toolsets();
        self.config.dynamic_toolsets = false;
        Ok(self)
    }

    /// Что `serve` соберёт из этих настроек; ошибка — почему он не запустится.
    pub fn preview(&self, repo: &ProfileRepo) -> anyhow::Result<Preview> {
        Preview::new(&self.config, repo).with_context(|| settings_error(&self.name))
    }

    /// Настраивает логи процесса.
    pub fn init_logging(&self) -> anyhow::Result<()> {
        init_logging(self.config.limits.log_level.as_deref())
            .with_context(|| settings_error(&self.name))
    }

    /// Печатает предупреждение об урезанных правах в stderr.
    pub fn print_warning(&self) {
        if let Some(warning) = &self.warning {
            eprintln!("play-console-mcp: {warning}");
        }
    }
}

/// Начало сообщения об ошибке в настройках профиля.
fn settings_error(profile: &str) -> String {
    format!("invalid settings of profile `{profile}` (change them with `play-console-mcp ui`)")
}

/// Наборы из настроек; пусто — наборы по умолчанию (`None`).
fn toolsets(names: &[String]) -> anyhow::Result<Option<Vec<String>>> {
    let toolsets = normalize_toolsets(names).map_err(|err| anyhow!(err))?;
    Ok((!toolsets.is_empty()).then_some(toolsets))
}

/// Настройки ядра из общих настроек профиля или файла HTTP-режима. Неверная настройка —
/// ошибка: файл могли изменить руками. `user_tools` — `tools.toml` пользователя.
fn server_options(
    config: &ProfileConfig,
    user_tools: Option<&Path>,
) -> anyhow::Result<ServerOptions> {
    config.validate().map_err(|err| anyhow!(err))?;
    Ok(ServerOptions {
        max_access: api_level(config.access.level),
        toolsets: toolsets(&config.toolsets)?,
        dynamic_toolsets: config.dynamic_toolsets,
        custom_tools: tools::load(user_tools, &config.tools_file)?,
        jq: jq_worker::current_runner(),
        ..ServerOptions::default()
    })
}

/// Что сервер соберёт из настроек профиля.
pub struct Preview {
    pub options: ServerOptions,
    pub registry: ToolRegistry,
    pub files: FilePolicy,
}

impl Preview {
    /// Проверяет настройки профиля так же, как запуск `serve`, но без сети, ключа и
    /// одобрения. Права — из `config`, как есть.
    pub fn new(config: &ProfileConfig, repo: &ProfileRepo) -> anyhow::Result<Self> {
        log_filter(config.limits.log_level.as_deref())?;
        let options = server_options(config, Some(&tools::user_tools_file(repo)))?;
        let registry = ToolRegistry::new(&options).map_err(|err| anyhow!(err))?;
        let files =
            FilePolicy::with_defaults(&config.access.allow_path).map_err(|err| anyhow!(err))?;
        Ok(Self {
            options,
            registry,
            files,
        })
    }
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
    /// Собирает сервер из настроек профиля и его учётных данных (ключ — из `store`).
    pub fn load(
        settings: &ServeSettings,
        store: &dyn KeyStore,
        repo: &ProfileRepo,
    ) -> anyhow::Result<Self> {
        let ServeSettings {
            name,
            profile,
            config: saved,
            ..
        } = settings;
        // Настройки проверяются до обращения к хранилищу ключей.
        let options = server_options(saved, Some(&tools::user_tools_file(repo)))
            .with_context(|| settings_error(name))?;
        let files = FilePolicy::with_defaults(&saved.access.allow_path)
            .map_err(|err| anyhow!(err))
            .with_context(|| settings_error(name))?;
        let credentials = load_credentials(profile, store, name)
            .with_context(|| format!("cannot load profile `{name}`"))?;
        let selected = toolsets(&saved.toolsets).ok().flatten();
        warn_toolset_credentials(selected.as_deref(), &credentials);
        // Учётные данные уходят в источник токенов; токен выпускается при первом запросе.
        let tokens = token_source(&credentials, SCOPES)
            .map_err(|err| anyhow!("cannot use the credentials of the profile: {err}"))?;
        let mut config = ClientConfig::new(Some(tokens))
            .map_err(|err| anyhow!("cannot configure the Google Play API client: {err}"))?;
        // Сервисы со своими областями (Firebase App Distribution — cloud-platform): свой
        // источник по тем же учётным данным, тоже ленивый.
        config.service_tokens = service_token_sources(&credentials);
        config.timeout = Duration::from_secs(saved.limits.timeout_secs());
        config.max_response_bytes = saved.limits.response_bytes();
        Ok(Self {
            options: ServerOptions {
                profile: Some(name.clone()),
                packages: profile.packages.clone(),
                reports_bucket: profile.reports_bucket.clone(),
                ..options
            },
            files,
            config,
            transfer_timeout: transfer_timeout(saved),
            vault: Arc::new(KeyringVault::new(name)),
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

/// Таймаут передачи файлов: не меньше [`MIN_TRANSFER_TIMEOUT_SECS`].
fn transfer_timeout(config: &ProfileConfig) -> Duration {
    Duration::from_secs(config.limits.timeout_secs().max(MIN_TRANSFER_TIMEOUT_SECS))
}

/// Уровень доступа ядра по уровню из mcp-kit.
pub fn api_level(level: mcp_kit::AccessLevel) -> AccessLevel {
    match level {
        mcp_kit::AccessLevel::Read => AccessLevel::Read,
        mcp_kit::AccessLevel::Write => AccessLevel::Write,
        mcp_kit::AccessLevel::Destructive => AccessLevel::Destructive,
    }
}

/// Откуда берётся уровень логов, для `auth status`.
pub fn log_level_text(level: Option<&str>) -> String {
    level.map_or_else(
        || format!("RUST_LOG, otherwise {DEFAULT_LOG_LEVEL}"),
        str::to_owned,
    )
}

/// Состояние одобрения для `auth status`.
pub fn approval_text(state: &ApprovalState) -> String {
    match state {
        ApprovalState::NotRequired => "not used on this platform (the permissions of the \
                                       account in Play Console limit the access)"
            .to_owned(),
        ApprovalState::ReadOnly => "not needed (read-only)".to_owned(),
        ApprovalState::Approved => "approved on this Mac".to_owned(),
        ApprovalState::Missing => "not approved on this Mac".to_owned(),
        ApprovalState::Exceeds { approved } => {
            format!("only `{}` is approved on this Mac", approved.summary())
        }
        ApprovalState::Unavailable(reason) => format!("cannot read the keychain: {reason}"),
    }
}

#[cfg(test)]
mod tests {
    use mcp_kit::AccessLevel as Level;
    use mcp_kit::ProfileAccess;
    use mcp_kit::approval::testing::MemoryStore as Approvals;
    use play_console_api::auth::MemoryStore;
    use play_console_api::executor::ServiceHosts;
    use play_console_api::{CachedTokens, ServiceAccountFetcher};
    use play_console_mcp_core::composite::testing::MemoryVault;
    use rmcp::model::CallToolRequestParams;
    use serde_json::json;
    use wiremock::matchers::{header, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use super::*;
    use crate::testing::generated_key;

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

    fn load(repo: &ProfileRepo, approvals: Option<&dyn ApprovalStore>) -> ServeSettings {
        ServeSettings::load(Some("ci"), repo, approvals).unwrap()
    }

    /// Сервер из настроек профиля `ci`, как при запуске `serve`.
    fn try_setup(repo: &ProfileRepo, store: &MemoryStore) -> anyhow::Result<Setup> {
        Setup::load(&load(repo, None), store, repo)
    }

    fn setup_error(repo: &ProfileRepo, store: &MemoryStore) -> String {
        format!("{:#}", try_setup(repo, store).err().unwrap())
    }

    #[test]
    fn defaults() {
        let (_dir, repo, store) = fixture(None, true);
        let setup = try_setup(&repo, &store).unwrap();
        assert_eq!(setup.options.profile.as_deref(), Some("ci"));
        assert_eq!(setup.options.max_access, AccessLevel::Read);
        assert_eq!(setup.options.toolsets, None);
        assert!(!setup.options.dynamic_toolsets);
        assert_eq!(setup.config.timeout, Duration::from_secs(60));
        assert_eq!(setup.config.max_response_bytes, 262_144);

        let settings = ServeSettings::load(None, &repo, None).unwrap();
        assert_eq!(settings.name, DEFAULT_PROFILE);
        assert!(ServeSettings::load(Some("bad name"), &repo, None).is_err());
    }

    #[test]
    fn settings_come_from_the_profile() {
        let (_dir, repo, store) = fixture(Some(settings(true, true, &["listing"])), true);
        let options = try_setup(&repo, &store).unwrap().options;
        assert_eq!(options.max_access, AccessLevel::Destructive);
        assert_eq!(options.toolsets, Some(vec!["listing".to_owned()]));
        assert_eq!(options.packages, ["com.example.app"]);
        assert!(!options.dynamic_toolsets);

        repo.upsert("ci", settings(true, false, &["apps", " reviews"]))
            .unwrap();
        let options = try_setup(&repo, &store).unwrap().options;
        assert_eq!(options.max_access, AccessLevel::Write);
        assert_eq!(
            options.toolsets,
            Some(vec!["apps".to_owned(), "reviews".to_owned()])
        );

        repo.upsert("ci", settings(false, false, &["all"])).unwrap();
        assert_eq!(
            try_setup(&repo, &store)
                .unwrap()
                .options
                .toolsets
                .unwrap()
                .len(),
            play_console_api::spec::toolsets().len()
        );

        repo.upsert(
            "ci",
            ProfileSettings {
                timeout: Some(600),
                max_response_bytes: Some(1024),
                dynamic_toolsets: true,
                reports_bucket: Some("pubsite_prod_rev_0123456789".into()),
                ..settings(false, false, &[])
            },
        )
        .unwrap();
        let setup = try_setup(&repo, &store).unwrap();
        assert_eq!(setup.config.timeout, Duration::from_secs(600));
        assert_eq!(setup.transfer_timeout, Duration::from_secs(600));
        assert_eq!(setup.config.max_response_bytes, 1024);
        assert!(setup.options.dynamic_toolsets);
        assert_eq!(setup.options.toolsets, None);
        assert_eq!(
            setup.options.reports_bucket.as_deref(),
            Some("pubsite_prod_rev_0123456789")
        );
    }

    #[test]
    fn wrong_settings_stop_the_start_and_the_preview() {
        let (dir, repo, store) = fixture(None, true);
        let broken = dir.path().join("broken.toml");
        std::fs::write(&broken, "[[tools]]\nname = \"x\"\n").unwrap();
        let base = || settings(false, false, &[]);
        for (saved, expected) in [
            (settings(false, false, &["nope"]), "unknown toolset `nope`"),
            (
                ProfileSettings {
                    timeout: Some(0),
                    ..base()
                },
                "timeout",
            ),
            (
                ProfileSettings {
                    max_response_bytes: Some(0),
                    ..base()
                },
                "max_response_bytes",
            ),
            (
                ProfileSettings {
                    tools_file: vec![broken.clone()],
                    ..base()
                },
                "broken.toml",
            ),
        ] {
            repo.upsert("ci", saved).unwrap();
            for err in [
                setup_error(&repo, &store),
                // Настройки проверяются до чтения ключа.
                setup_error(&repo, &MemoryStore::new()),
                format!("{:#}", load(&repo, None).preview(&repo).err().unwrap()),
            ] {
                assert!(err.contains(expected), "{err}");
                assert!(err.contains("settings of profile `ci`"), "{err}");
                assert!(err.contains("play-console-mcp ui"), "{err}");
            }
        }

        repo.upsert(
            "ci",
            ProfileSettings {
                log_level: Some("no such=filter=".into()),
                ..base()
            },
        )
        .unwrap();
        let settings = load(&repo, None);
        for err in [
            settings.init_logging().unwrap_err(),
            settings.preview(&repo).err().unwrap(),
        ] {
            assert!(format!("{err:#}").contains("`log_level`"), "{err:#}");
        }
    }

    #[test]
    fn log_level_of_the_settings_wins() {
        assert_eq!(log_filter(Some("debug")).unwrap().to_string(), "debug");
        assert!(log_filter(None).is_ok());
    }

    #[test]
    fn unapproved_access_runs_read_only_with_a_warning() {
        let (dir, repo, store) = fixture(None, true);
        let extra = dir.path().canonicalize().unwrap();
        let saved = ProfileSettings {
            allow_path: vec![extra.clone()],
            ..settings(true, true, &[])
        };
        repo.upsert("ci", saved).unwrap();
        let approvals = Approvals::default();
        let loaded = load(&repo, Some(&approvals));
        let warning = loaded.warning.as_deref().unwrap();
        assert!(warning.contains("not approved on this Mac"), "{warning}");
        assert!(warning.contains("play-console-mcp ui"), "{warning}");
        assert_eq!(loaded.approval, ApprovalState::Missing);
        assert_eq!(approval_text(&loaded.approval), "not approved on this Mac");
        let setup = Setup::load(&loaded, &store, &repo).unwrap();
        assert_eq!(setup.options.max_access, AccessLevel::Read);
        assert!(!setup.files.roots().contains(&extra));
        // `call` и `ui` получают те же права.
        let console = load(&repo, Some(&approvals)).for_console().unwrap();
        assert_eq!(console.config.access, ProfileAccess::read_only());

        approvals
            .save("ci", &ProfileAccess::new(Level::Write, vec![]))
            .unwrap();
        let loaded = load(&repo, Some(&approvals));
        assert!(
            approval_text(&loaded.approval).contains("only `write` is approved"),
            "{:?}",
            loaded.approval
        );
        assert!(loaded.warning.is_some());
        let setup = Setup::load(&loaded, &store, &repo).unwrap();
        assert_eq!(setup.options.max_access, AccessLevel::Write);
        assert!(!setup.files.roots().contains(&extra));

        approvals
            .save(
                "ci",
                &ProfileAccess::new(Level::Destructive, vec![extra.clone()]),
            )
            .unwrap();
        let loaded = load(&repo, Some(&approvals));
        assert_eq!(loaded.warning, None);
        let setup = Setup::load(&loaded, &store, &repo).unwrap();
        assert_eq!(setup.options.max_access, AccessLevel::Destructive);
        assert!(setup.files.roots().contains(&extra));
    }

    #[test]
    fn console_gets_all_toolsets_of_a_profile_with_toolsets_on_demand() {
        let load_console = |dynamic, toolsets: &[&str]| {
            let (_dir, repo, _store) = fixture(
                Some(ProfileSettings {
                    dynamic_toolsets: dynamic,
                    ..settings(false, false, toolsets)
                }),
                false,
            );
            load(&repo, None)
                .for_console()
                .map(|settings| settings.config)
        };
        let config = load_console(true, &["apps"]).unwrap();
        assert!(!config.dynamic_toolsets);
        assert_eq!(config.toolsets, ["all"]);
        let config = load_console(false, &["apps"]).unwrap();
        assert_eq!(config.toolsets, ["apps"]);
        // Неизвестный набор — ошибка, даже если включены все.
        let err = load_console(true, &["nope"]).unwrap_err();
        assert!(format!("{err:#}").contains("unknown toolset `nope`"));
    }

    #[test]
    fn directories_of_the_profile_are_allowed() {
        let dir = tempfile::tempdir().unwrap();
        let extra = dir.path().join("builds");
        std::fs::create_dir(&extra).unwrap();
        let saved = |path: PathBuf| ProfileSettings {
            allow_path: vec![path],
            timeout: Some(5),
            ..settings(false, false, &[])
        };
        let (_profiles, repo, store) = fixture(Some(saved(extra.clone())), true);
        let setup = try_setup(&repo, &store).unwrap();
        assert!(setup.files.roots().contains(&extra.canonicalize().unwrap()));
        assert_eq!(
            setup.transfer_timeout,
            Duration::from_secs(MIN_TRANSFER_TIMEOUT_SECS)
        );

        // Несуществующий каталог — ошибка запуска, а не молча пустой список.
        repo.upsert("ci", saved(dir.path().join("missing")))
            .unwrap();
        let err = ServeSettings::load(Some("ci"), &repo, None)
            .and_then(|settings| Setup::load(&settings, &store, &repo))
            .err()
            .unwrap();
        let err = format!("{err:#}");
        assert!(err.contains("settings of profile `ci`"), "{err}");
        assert!(err.contains("missing"), "{err}");
    }

    #[test]
    fn custom_tools_are_loaded_from_the_profile() {
        let (dir, repo, store) = fixture(Some(settings(false, false, &[])), true);
        let count =
            |repo: &ProfileRepo| try_setup(repo, &store).unwrap().options.custom_tools.len();
        assert_eq!(count(&repo), 0);
        let user = dir.path().join("config").join("tools.toml");
        std::fs::write(&user, crate::cli::tools::tests::SAMPLE).unwrap();
        assert_eq!(count(&repo), 2);

        std::fs::remove_file(&user).unwrap();
        let mine = dir.path().join("mine.toml");
        std::fs::write(&mine, crate::cli::tools::tests::SAMPLE).unwrap();
        repo.upsert(
            "ci",
            ProfileSettings {
                tools_file: vec![mine],
                ..settings(false, false, &[])
            },
        )
        .unwrap();
        assert_eq!(count(&repo), 2);
    }

    #[tokio::test]
    async fn http_config_cannot_be_used_with_a_profile() {
        let err = run(ServeArgs {
            profile: Some("ci".into()),
            http_config: Some("/no/http.toml".into()),
        })
        .await
        .unwrap_err();
        let err = format!("{err:#}");
        assert!(
            err.contains("--profile or PLAY_CONSOLE_MCP_PROFILE"),
            "{err}"
        );
        let err = run(ServeArgs {
            profile: None,
            http_config: Some("/no/http.toml".into()),
        })
        .await
        .unwrap_err();
        assert!(format!("{err:#}").contains("/no/http.toml"), "{err:#}");
    }

    #[test]
    fn setup_requires_a_key() {
        let (_dir, repo, store) = fixture(Some(settings(false, false, &[])), false);
        let text = setup_error(&repo, &store);
        assert!(text.contains("auth login --profile ci"), "{text}");
    }

    /// Профиль gcloud: ни ключа, ни хранилища; токен печатает поддельный gcloud.
    #[cfg(unix)]
    #[tokio::test]
    async fn serves_tools_with_gcloud_impersonation() {
        use crate::credentials::GcloudAccount;
        use crate::testing::{fake_gcloud, service_account};

        let api = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/v1beta1/apps:search"))
            .and(header("authorization", "Bearer ya29.gcloud-served-token"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "apps": [{"name": "apps/com.example.app", "packageName": "com.example.app"}]
            })))
            .expect(1)
            .mount(&api)
            .await;
        let dir = tempfile::tempdir().unwrap();
        let repo = ProfileRepo::in_dir(dir.path().join("config"));
        let mut saved = ProfileSettings::default();
        saved.remember_gcloud(&GcloudAccount {
            service_account: service_account("test-project"),
            gcloud: fake_gcloud(dir.path(), "ya29.gcloud-served-token"),
        });
        repo.upsert("ci", saved).unwrap();
        // Хранилище пустое: профилю gcloud оно не нужно.
        let store = MemoryStore::new();
        let mut setup = try_setup(&repo, &store).unwrap();
        // gcloud при запуске не вызывается.
        assert!(!dir.path().join("args.txt").exists());
        setup.config.services = ServiceHosts::all_at(&api.uri()).unwrap();
        setup.vault = Arc::new(MemoryVault::default());
        let server = setup.server().unwrap();
        let (server_io, client_io) = tokio::io::duplex(1024 * 1024);
        let handle = tokio::spawn(async move {
            let running = server.serve(server_io).await.unwrap();
            let _ = running.waiting().await;
        });
        let client = ().serve(client_io).await.unwrap();
        let result = client
            .call_tool(CallToolRequestParams::new("search_apps"))
            .await
            .unwrap();
        assert_eq!(result.is_error, Some(false), "{result:?}");
        let text = serde_json::to_string(&result.content).unwrap();
        assert!(text.contains("com.example.app"), "{text}");
        assert!(!text.contains("gcloud-served-token"), "{text}");
        let args = std::fs::read_to_string(dir.path().join("args.txt")).unwrap();
        assert!(
            args.contains("--impersonate-service-account=publisher@test-project"),
            "{args}"
        );
        client.cancel().await.unwrap();
        handle.await.unwrap();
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
        let mut setup = try_setup(&repo, &store).unwrap();
        // Запуск не обращается к сети: токен ещё не запрошен.
        assert_eq!(api.received_requests().await.unwrap().len(), 0);
        // Firebase App Distribution — свой источник токенов (область cloud-platform).
        assert!(
            setup
                .config
                .service_tokens
                .contains_key(play_console_api::executor::FIREBASE_APP_DISTRIBUTION)
        );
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
