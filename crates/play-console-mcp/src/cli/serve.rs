//! `play-console-mcp serve` — запуск MCP-сервера через stdio или HTTP (`--http`,
//! [`http_server`]: ключ на стороне сервера, клиенты приходят с токенами доступа).
//!
//! stdout занят протоколом MCP, всё остальное (логи, ошибки запуска) — только в stderr.
//! Ошибка запуска (нет ключа, хранилище недоступно, неизвестный набор) возвращается до
//! начала протокола: в stdout ничего не пишется, код выхода ненулевой.
//!
//! Права (уровень доступа и каталоги `allow_path`) — из настроек профиля; флаги командной
//! строки их только сужают, на macOS права сверх чтения ещё и должны быть одобрены
//! владельцем ([`mcp_kit::approval`]). В HTTP-режиме флаги по-прежнему задают потолок прав
//! сервера для токенов доступа (настройка оператора, см. [`http_server`]). Наборы: флаги,
//! иначе профиль, иначе по умолчанию. Учётные данные — только из профиля (ключ
//! сервисного аккаунта и вход через OAuth-клиент — из системного хранилища, gcloud
//! impersonation — через gcloud);
//! access token выпускается лениво, при первом запросе к API, поэтому запуск и
//! `initialize`/`tools/list` обходятся без сети и без запуска gcloud.
//!
//! Пользовательские инструменты (`tools.toml` рядом с `profiles.toml` и `--tools-file`)
//! загружаются и проверяются до начала протокола. Фильтры `jq` выполняются в дочернем
//! процессе этого же бинарника ([`crate::cli::jq_worker`]).

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context as _, anyhow, bail};
use clap::Args;
use mcp_kit::approval::{self, ApprovalState, ApprovalStore, Resolved};
use mcp_kit::{AccessRequest, ProfileAccess};
use play_console_api::AccessLevel;
use play_console_api::auth::{KEYRING_SERVICE, KeyStore, KeyringStore, KeyringVault};
use play_console_api::executor::{ApiClient, ClientConfig};
use play_console_api::external::ExternalClient;
use play_console_api::key::mask_email;
use play_console_api::oauth::SCOPES;
use play_console_mcp_core::composite::SecretVault;
use play_console_mcp_core::server::PROCESSING_INPUT_LIMIT;
use play_console_mcp_core::{
    ALL_TOOLSETS, FilePolicy, PlayConsoleServer, ServerOptions, Services, ToolRegistry,
    access_name, normalize_toolsets,
};
use rmcp::ServiceExt;
use rmcp::transport::stdio;
use tracing_subscriber::EnvFilter;

use crate::cli::{jq_worker, tools};
use crate::clients::EXE_STEM;
use crate::credentials::{service_token_sources, token_source};
use crate::profiles::{
    DEFAULT_PROFILE, PROFILE_ENV, ProfileKind, ProfileRepo, ProfileSettings, load_profile_with,
    validate_profile_name,
};
use crate::ui::{TerminalUi, Ui};

mod access_tokens;
mod http_server;
mod key_file;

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
Access: the access level and the extra directories (allow_path) are settings of the profile; \
change them with `play-console-mcp ui`. Write access registers tools that change data \
(including changes inside an open edit); destructive access also registers tools that publish \
to users, affect money or delete data (committing an edit, rollouts, refunds, prices, users and \
permissions, replies to reviews). --allow-write, --allow-destructive and --allow-path can only \
narrow the access of the profile: asking for more than the profile allows is an error. On \
macOS, access above read-only takes effect only after the owner approved it on this Mac \
(`play-console-mcp ui` asks for Touch ID or the macOS password); without the approval the \
server runs read-only and says so in stderr. --allow-destructive implies --allow-write. In \
HTTP mode (below) the flags still set the access ceiling of the server for its access tokens.

Toolsets: --toolsets given on the command line wins; without it the toolsets saved for the \
profile are used, otherwise the default toolsets: apps, releases, reviews, vitals. Use \
--toolsets all for every toolset; `play-console-mcp toolsets` lists them with tool counts. \
Tools above the access level are not registered at all: calling them explains which access \
enables them.

Dynamic toolsets: with --dynamic-toolsets (or `dynamic_toolsets = true` in the profile) the \
server starts with only `api_search`, `api_request`, `list_toolsets`, `enable_toolset` and \
`disable_toolset` (plus the toolsets of --toolsets and custom tools); the agent enables the \
toolsets it needs, and the client is notified that the tool list changed. The access level \
does not change: enabled toolsets get only the tools the access allows.

Custom tools: the file tools.toml next to profiles.toml (~/.config/play-console-mcp/tools.toml) \
is always read when it exists; --tools-file adds more files. Each custom tool calls one \
operation with fixed arguments and an optional `jq` filter; see `play-console-mcp tools check \
--help` for the format.

Credentials: read only from the profile: the JSON key of a service account in the system \
keychain, gcloud impersonation of a service account (`auth login --impersonate`), where \
gcloud prints short-lived tokens and no key exists, or your own Google account through your \
OAuth client (`auth login --oauth-client`), whose refresh token is in the system keychain; \
set them up with `play-console-mcp auth login`. Credentials are never read from environment \
variables, GOOGLE_APPLICATION_CREDENTIALS, gcloud files or command-line arguments (the only \
exception is --key-file of HTTP mode, below). Access tokens are requested on the first API \
call and kept in memory only, so starting the server needs no network.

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
root or the home directory), the system temp directory, or an extra directory of the profile \
(allow_path; --allow-path narrows them). The temp directory is allowed for scratch files and downloads; other programs \
share it, so keep nothing private there. Paths are checked after resolving `..` and symbolic \
links: a link that leads outside these directories is rejected, and existing files are never \
overwritten.

Logs go to stderr only (stdout carries the MCP protocol). The level comes from --log-level, \
otherwise from RUST_LOG, otherwise `warn`.

HTTP mode (--http): the server listens on --listen (default 127.0.0.1:8768) and serves MCP at \
/mcp (Streamable HTTP, stateless, JSON responses) and a health check at /health. The service \
account key stays on the server: it comes from the system keychain of --profile or, in a \
container, from --key-file (a Docker or Kubernetes secret readable only by its owner, mode \
0600 or 0400). Clients send an access token in `Authorization: Bearer <token>`; \
--access-tokens names a TOML file with the SHA-256 of every token and its access level and \
toolsets ([[tokens]] with name, sha256, access = read|write|destructive, toolsets, \
google_token = server|client). A token's access cannot exceed --allow-write or \
--allow-destructive of the server; tokens without toolsets get --toolsets. With google_token = \
\"client\" the client sends its own Google access token in X-Google-Access-Token, and the \
server uses it for that request only. Requests without a known token get HTTP 401. File tools \
work only with server directories given with --allow-path and are not registered without \
it; custom tools come only from --tools-file. Requests must use a loopback Host, the \
--listen address or an --allowed-host; browser requests are rejected unless their Origin is \
allowed with --allowed-origin. Outside loopback, put the server behind a TLS reverse proxy.")]
pub struct ServeArgs {
    /// Profile with the service account key [default: default].
    #[arg(long, env = PROFILE_ENV)]
    pub profile: Option<String>,
    /// Limit the access to write: tools that create or change data, including changes
    /// inside an open edit (the profile must allow it). With --http: the access ceiling of
    /// the server.
    #[arg(long)]
    pub allow_write: bool,
    /// Limit the access to destructive: also tools that publish to users, affect money or
    /// delete data (the profile must allow it; implies --allow-write). With --http: the
    /// access ceiling of the server.
    #[arg(long)]
    pub allow_destructive: bool,
    /// Comma-separated toolsets to enable, or `all` [default: apps,releases,reviews,vitals].
    /// With --dynamic-toolsets: the toolsets enabled at start [default: none].
    #[arg(long, value_delimiter = ',', value_name = "TOOLSET,...")]
    pub toolsets: Vec<String>,
    /// Load toolsets on demand: start with only the search, request and toolset tools, and
    /// let the agent enable toolsets with `enable_toolset`. Not available with --http.
    #[arg(long, conflicts_with = "http")]
    pub dynamic_toolsets: bool,
    /// Additional custom tools file (same format as ~/.config/play-console-mcp/tools.toml).
    /// Repeatable.
    #[arg(long, value_name = "PATH")]
    pub tools_file: Vec<PathBuf>,
    /// Limit the extra directories of the profile to this one (it must be inside a
    /// directory of the profile). Repeatable. With --http: a server directory for file tools.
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
    /// the server (no network). Not available with --http.
    #[arg(long, conflicts_with = "http")]
    pub status: bool,
    /// Serve MCP over HTTP instead of stdio; clients authenticate with access tokens and the
    /// service account key stays on the server.
    #[arg(long)]
    pub http: bool,
    /// Address and port to listen on in HTTP mode [default: 127.0.0.1:8768].
    #[arg(long, value_name = "IP:PORT", requires = "http")]
    pub listen: Option<SocketAddr>,
    /// HTTP mode: TOML file with the SHA-256 hashes, access levels and toolsets of the
    /// clients' access tokens. Required with --http.
    #[arg(long, value_name = "PATH", requires = "http")]
    pub access_tokens: Option<PathBuf>,
    /// HTTP mode: read the service account key from this file (a Docker or Kubernetes
    /// secret, mode 0600 or 0400) instead of the system keychain of the profile.
    #[arg(long, value_name = "PATH", requires = "http")]
    pub key_file: Option<PathBuf>,
    /// Extra allowed Host header value in HTTP mode: a name (any port) or name:port.
    /// Repeatable. Loopback names and the --listen address are always allowed.
    #[arg(long, value_name = "HOST", requires = "http")]
    pub allowed_host: Vec<String>,
    /// Browser Origin allowed in HTTP mode, e.g. http://localhost:6274 (`:*` for any port).
    /// Repeatable. Requests without an Origin header are always allowed.
    #[arg(long, value_name = "ORIGIN", requires = "http")]
    pub allowed_origin: Vec<String>,
    /// Maximum size of an MCP request body in HTTP mode; larger requests get HTTP 413
    /// [default: 1048576].
    #[arg(long, value_name = "BYTES", requires = "http")]
    pub max_request_bytes: Option<usize>,
}

impl ServeArgs {
    /// Аргументы `serve` через stdio без флагов: с ними `call` и `ui` собирают сервер так
    /// же, как его запускает клиент.
    pub fn stdio(profile: Option<String>) -> Self {
        Self {
            profile,
            allow_write: false,
            allow_destructive: false,
            toolsets: Vec::new(),
            dynamic_toolsets: false,
            tools_file: Vec::new(),
            allow_path: Vec::new(),
            timeout: DEFAULT_TIMEOUT_SECS,
            max_response_bytes: DEFAULT_MAX_RESPONSE_BYTES,
            log_level: None,
            status: false,
            http: false,
            listen: None,
            access_tokens: None,
            key_file: None,
            allowed_host: Vec::new(),
            allowed_origin: Vec::new(),
            max_request_bytes: None,
        }
    }

    fn profile(&self) -> &str {
        self.profile.as_deref().unwrap_or(DEFAULT_PROFILE)
    }

    /// Что просят флаги доступа.
    fn access_request(&self) -> AccessRequest {
        AccessRequest::from_flags(
            self.allow_write,
            self.allow_destructive,
            self.allow_path.clone(),
        )
    }

    /// Проверка аргументов до обращения к хранилищу.
    fn validate(&self) -> anyhow::Result<()> {
        if self.timeout == 0 {
            bail!("--timeout must be greater than 0");
        }
        if self.max_response_bytes == 0 {
            bail!("--max-response-bytes must be greater than 0");
        }
        if self.max_request_bytes == Some(0) {
            bail!("--max-request-bytes must be greater than 0");
        }
        // Неизвестный набор в флагах — ошибка до обращения к профилю и хранилищу ключей.
        normalize_toolsets(&self.toolsets).map_err(|err| anyhow!(err))?;
        validate_profile_name(self.profile())
    }
}

pub async fn run(args: ServeArgs) -> anyhow::Result<()> {
    init_logging(args.log_level.as_deref())?;
    args.validate()?;
    if args.http {
        return http_server::run_from_args(&args).await;
    }
    let repo = ProfileRepo::open_default()?;
    let approvals = approval::platform_store(EXE_STEM);
    if args.status {
        return status(
            &KeyringStore,
            &repo,
            approvals.as_deref(),
            &args,
            &mut TerminalUi,
        );
    }
    let setup = Setup::load(&args, &KeyringStore, &repo, approvals.as_deref())?;
    if let Some(warning) = &setup.warning {
        eprintln!("play-console-mcp: {warning}");
    }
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
pub(crate) fn init_logging(level: Option<&str>) -> anyhow::Result<()> {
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
    /// Предупреждение для stderr: права профиля урезаны до одобренных (macOS).
    pub warning: Option<String>,
}

impl Setup {
    /// Читает профиль (ключ — из `store`, одобренные права — из `approvals`) и собирает
    /// настройки сервера.
    pub fn load(
        args: &ServeArgs,
        store: &dyn KeyStore,
        repo: &ProfileRepo,
        approvals: Option<&dyn ApprovalStore>,
    ) -> anyhow::Result<Self> {
        args.validate()?;
        let profile_name = args.profile();
        let profile = load_profile_with(repo, store, profile_name)
            .with_context(|| format!("cannot load profile `{profile_name}`"))?;
        let resolved = resolve_access(args, &profile.settings, approvals)?;
        let files =
            FilePolicy::with_defaults(&resolved.access.allow_path).map_err(|err| anyhow!(err))?;
        let mut options = effective_options(args, &profile.settings, &resolved.access)?;
        options.custom_tools = tools::load(Some(&tools::user_tools_file(repo)), &args.tools_file)?;
        options.jq = jq_worker::current_runner();
        // Учётные данные уходят в источник токенов; токен выпускается при первом запросе.
        let tokens = token_source(&profile.credentials, SCOPES)
            .map_err(|err| anyhow!("cannot use the credentials of the profile: {err}"))?;
        let mut config = ClientConfig::new(Some(tokens))
            .map_err(|err| anyhow!("cannot configure the Google Play API client: {err}"))?;
        // Сервисы со своими областями (Firebase App Distribution — cloud-platform): свой
        // источник по тем же учётным данным, тоже ленивый.
        config.service_tokens = service_token_sources(&profile.credentials);
        config.timeout = Duration::from_secs(args.timeout);
        config.max_response_bytes = args.max_response_bytes;
        Ok(Self {
            options,
            files,
            config,
            transfer_timeout: Duration::from_secs(args.timeout.max(MIN_TRANSFER_TIMEOUT_SECS)),
            vault: Arc::new(KeyringVault::new(profile_name)),
            warning: resolved.verified.warning(EXE_STEM, profile_name),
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

/// Права сервера: права профиля, урезанные до одобренных (macOS), затем суженные флагами.
/// Флаг сверх прав профиля — ошибка с подсказкой, где меняются права.
fn resolve_access(
    args: &ServeArgs,
    settings: &ProfileSettings,
    approvals: Option<&dyn ApprovalStore>,
) -> anyhow::Result<Resolved> {
    let profile = args.profile();
    approval::resolve_with(
        approvals,
        profile,
        &settings.access(),
        &args.access_request(),
    )
    .map_err(|err| {
        anyhow!(
            "{err}. The access of a profile is changed with `play-console-mcp ui` \
             (profile `{profile}`); registrations made by older versions with access flags are updated by \
             `play-console-mcp connect`"
        )
    })
}

/// Уровень доступа ядра по уровню из mcp-kit.
pub fn api_level(level: mcp_kit::AccessLevel) -> AccessLevel {
    match level {
        mcp_kit::AccessLevel::Read => AccessLevel::Read,
        mcp_kit::AccessLevel::Write => AccessLevel::Write,
        mcp_kit::AccessLevel::Destructive => AccessLevel::Destructive,
    }
}

/// Откуда взяты права: из флагов (сужены), из профиля или по умолчанию (только чтение).
fn access_source(args: &ServeArgs, settings: &ProfileSettings) -> Source {
    let request = args.access_request();
    if request.level.is_some() || !request.allow_path.is_empty() {
        Source::Flags
    } else if settings.access().is_read_only() {
        Source::Default
    } else {
        Source::Profile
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
    access: &ProfileAccess,
) -> anyhow::Result<ServerOptions> {
    let (toolsets, _) = effective_toolsets(args, settings)?;
    Ok(ServerOptions {
        max_access: api_level(access.level),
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
    approvals: Option<&dyn ApprovalStore>,
    args: &ServeArgs,
    ui: &mut dyn Ui,
) -> anyhow::Result<()> {
    args.validate()?;
    let profile = args.profile();
    let settings = repo.get(profile)?.unwrap_or_default();
    // У профиля gcloud в хранилище ничего нет: к нему не обращаемся.
    let has_key = match settings.kind {
        ProfileKind::ServiceAccount | ProfileKind::Oauth => store.contains(profile)?,
        ProfileKind::Gcloud => settings.client_email.is_some(),
    };
    let resolved = resolve_access(args, &settings, approvals)?;
    let access = api_level(resolved.access.level);
    let access_source = access_source(args, &settings);
    let (_, toolsets_source) = effective_toolsets(args, &settings)?;
    let tools_file = tools::user_tools_file(repo);
    let options = ServerOptions {
        custom_tools: tools::load(Some(&tools_file), &args.tools_file)?,
        ..effective_options(args, &settings, &resolved.access)?
    };
    let registry = ToolRegistry::new(&options).map_err(|err| anyhow!(err))?;
    let files =
        FilePolicy::with_defaults(&resolved.access.allow_path).map_err(|err| anyhow!(err))?;

    ui.say(&format!("Profile:   {profile}"));
    let key_line = match (settings.kind, has_key) {
        (ProfileKind::ServiceAccount, true) => {
            format!("stored in the system keychain (service `{KEYRING_SERVICE}`)")
        }
        (ProfileKind::ServiceAccount, false) => format!(
            "not found; store it with `play-console-mcp auth login --profile {profile} \
             --key-file <service-account.json>`"
        ),
        (ProfileKind::Gcloud, true) => format!(
            "none needed: gcloud impersonation ({})",
            settings.gcloud.as_deref().map_or_else(
                || "gcloud from PATH".to_owned(),
                |p| p.display().to_string()
            )
        ),
        (ProfileKind::Gcloud, false) => format!(
            "gcloud impersonation without a service account; run `play-console-mcp auth login \
             --profile {profile} --impersonate <SERVICE_ACCOUNT_EMAIL>`"
        ),
        (ProfileKind::Oauth, true) => format!(
            "none needed: Google sign-in through your OAuth client, stored in the system \
             keychain (service `{KEYRING_SERVICE}`)"
        ),
        (ProfileKind::Oauth, false) => format!(
            "no Google sign-in found; sign in with `play-console-mcp auth login --profile \
             {profile} --oauth-client <client_secret.json>`"
        ),
    };
    ui.say(&format!("Key:       {key_line}"));
    let account = match settings.kind {
        ProfileKind::Oauth => "your Google account".to_owned(),
        _ => settings
            .client_email
            .as_deref()
            .map_or_else(|| "unknown".to_owned(), mask_email),
    };
    ui.say(&format!("Account:   {account}"));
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
    ui.say(&format!(
        "Approval:  {}",
        approval_text(&resolved.verified.state)
    ));
    if let Some(warning) = resolved.verified.warning(EXE_STEM, profile) {
        ui.say(&format!("Warning:   {warning}"));
    }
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
        ui.say("The server cannot start until the profile has credentials.");
    }
    Ok(())
}

/// Состояние одобрения для `serve --status`.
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
        try_options(args, saved).unwrap()
    }

    fn try_options(args: &[&str], saved: &ProfileSettings) -> anyhow::Result<ServerOptions> {
        let args = parse(args);
        let resolved = resolve_access(&args, saved, None)?;
        effective_options(&args, saved, &resolved.access)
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
        status(store, repo, None, &parse(args), &mut ui).unwrap();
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
    fn flags_narrow_access_and_win_for_toolsets() {
        let saved = settings(true, true, &["listing"]);
        let from_profile = options(&[], &saved);
        assert_eq!(from_profile.max_access, AccessLevel::Destructive);
        assert_eq!(from_profile.toolsets, Some(vec!["listing".to_owned()]));
        assert_eq!(from_profile.packages, ["com.example.app"]);

        let flags = options(&["--allow-write", "--toolsets", "apps, reviews"], &saved);
        assert_eq!(flags.max_access, AccessLevel::Write);
        assert_eq!(
            flags.toolsets,
            Some(vec!["apps".to_owned(), "reviews".to_owned()])
        );

        let all = options(&["--toolsets", "all"], &saved);
        assert_eq!(
            all.toolsets.unwrap().len(),
            play_console_api::spec::toolsets().len()
        );
        let err = try_options(&["--toolsets", "nope"], &saved).unwrap_err();
        assert!(err.to_string().contains("unknown toolset `nope`"), "{err}");
        let broken = settings(false, false, &["nope"]);
        let err = try_options(&[], &broken).unwrap_err();
        assert!(err.to_string().contains("profile settings"), "{err}");

        // Флаги не расширяют права профиля.
        let read_only = settings(false, false, &[]);
        let err = try_options(&["--allow-write"], &read_only).unwrap_err();
        let text = err.to_string();
        assert!(text.contains("profile allows only `read`"), "{text}");
        assert!(
            text.contains("`play-console-mcp ui` (profile `default`)"),
            "{text}"
        );
        let write = settings(true, false, &[]);
        assert!(try_options(&["--allow-destructive"], &write).is_err());
    }

    #[test]
    fn allow_path_comes_from_profile_and_flags_narrow_it() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let inner = root.join("inner");
        std::fs::create_dir(&inner).unwrap();
        let saved = ProfileSettings {
            allow_path: vec![root.clone()],
            ..settings(false, false, &[])
        };
        let args = parse(&[]);
        let resolved = resolve_access(&args, &saved, None).unwrap();
        assert_eq!(resolved.access.allow_path, vec![root.clone()]);
        let args = parse(&["--allow-path", inner.to_str().unwrap()]);
        let resolved = resolve_access(&args, &saved, None).unwrap();
        assert_eq!(resolved.access.allow_path, vec![inner]);
        let other = tempfile::tempdir().unwrap();
        let args = parse(&["--allow-path", other.path().to_str().unwrap()]);
        let err = resolve_access(&args, &saved, None).unwrap_err();
        assert!(
            err.to_string().contains("not inside a directory allowed"),
            "{err}"
        );
    }

    #[test]
    fn unapproved_access_runs_read_only_with_a_warning() {
        use mcp_kit::approval::testing::MemoryStore;

        let (_dir, repo, store) = fixture(Some(settings(true, true, &[])), true);
        let approvals = MemoryStore::default();
        let setup = Setup::load(
            &parse(&["--profile", "ci"]),
            &store,
            &repo,
            Some(&approvals),
        )
        .unwrap();
        assert_eq!(setup.options.max_access, AccessLevel::Read);
        let warning = setup.warning.unwrap();
        assert!(warning.contains("not approved on this Mac"), "{warning}");
        assert!(warning.contains("play-console-mcp ui"), "{warning}");
        // Старая регистрация с флагами в пределах профиля запускается, но на чтение.
        let setup = Setup::load(
            &parse(&["--profile", "ci", "--allow-destructive"]),
            &store,
            &repo,
            Some(&approvals),
        )
        .unwrap();
        assert_eq!(setup.options.max_access, AccessLevel::Read);

        approvals
            .save(
                "ci",
                &ProfileAccess::new(mcp_kit::AccessLevel::Write, vec![]),
            )
            .unwrap();
        let setup = Setup::load(
            &parse(&["--profile", "ci"]),
            &store,
            &repo,
            Some(&approvals),
        )
        .unwrap();
        assert_eq!(setup.options.max_access, AccessLevel::Write);
        assert!(setup.warning.unwrap().contains("only `write` is approved"));

        let mut ui = ScriptedUi::answering(&[]);
        status(
            &store,
            &repo,
            Some(&approvals),
            &parse(&["--profile", "ci"]),
            &mut ui,
        )
        .unwrap();
        let text = ui.text();
        assert!(text.contains("Access:    write"), "{text}");
        assert!(
            text.contains("Approval:  only `write` is approved on this Mac"),
            "{text}"
        );
        assert!(text.contains("Warning:   profile `ci`"), "{text}");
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
        // Инструмент записи определён, но без права записи в профиле не зарегистрирован.
        assert!(
            text.contains("Custom:    2 defined, 1 registered"),
            "{text}"
        );
        repo.upsert("ci", settings(true, false, &[])).unwrap();
        let text = status_text(&["--profile", "ci"], &repo, &store);
        assert!(
            text.contains("Custom:    2 defined, 2 registered"),
            "{text}"
        );

        // `--tools-file` добавляет файл; ошибка в нём — ошибка запуска.
        let extra = dir.path().join("project.toml");
        std::fs::write(&extra, "[[tools]]\nname = \"x\"\n").unwrap();
        let mut ui = ScriptedUi::answering(&[]);
        let args = parse(&["--profile", "ci", "--tools-file", extra.to_str().unwrap()]);
        let err = status(&store, &repo, None, &args, &mut ui).unwrap_err();
        assert!(err.to_string().contains("project.toml"), "{err}");
        let err = Setup::load(&args, &store, &repo, None).err().unwrap();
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
            text.contains("Approval:  not used on this platform"),
            "{text}"
        );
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

        let dir = tempfile::tempdir().unwrap();
        let extra = dir.path().join("builds");
        std::fs::create_dir(&extra).unwrap();
        let (_profiles, repo, store) = fixture(
            Some(ProfileSettings {
                allow_path: vec![extra.clone()],
                ..saved
            }),
            true,
        );
        let extra_arg = extra.to_str().unwrap();
        let args = ["--profile", "ci", "--allow-path", extra_arg];
        assert_eq!(parse(&args).allow_path, std::slice::from_ref(&extra));
        // Каталог профиля без флагов — тоже в списке.
        let text = status_text(&["--profile", "ci"], &repo, &store);
        assert!(
            text.contains("Reports:   pubsite_prod_rev_0123456789"),
            "{text}"
        );
        // На Windows canonicalize даёт verbatim-путь, а статус показывает его без префикса.
        let canonical = extra.canonicalize().unwrap().display().to_string();
        let shown = canonical.strip_prefix(r"\\?\").unwrap_or(&canonical);
        assert!(text.contains(shown), "{text}");

        let text = status_text(&args, &repo, &store);
        assert!(text.contains("from command-line flags"), "{text}");
        assert!(text.contains(shown), "{text}");

        // Несуществующий каталог — ошибка запуска, а не молча пустой список.
        let missing = dir.path().join("missing");
        let args = parse(&["--profile", "ci", "--allow-path", missing.to_str().unwrap()]);
        assert!(Setup::load(&args, &store, &repo, None).is_err());

        let setup = Setup::load(
            &parse(&["--profile", "ci", "--timeout", "5"]),
            &store,
            &repo,
            None,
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
        let err = Setup::load(&parse(&["--profile", "ci"]), &store, &repo, None)
            .err()
            .unwrap();
        let text = format!("{err:#}");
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
        let text = status_text(&["--profile", "ci"], &repo, &store);
        assert!(text.contains("Key:       none needed: gcloud"), "{text}");
        assert!(!text.contains("cannot start"), "{text}");

        let mut setup = Setup::load(&parse(&["--profile", "ci"]), &store, &repo, None).unwrap();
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
        let mut setup = Setup::load(&parse(&["--profile", "ci"]), &store, &repo, None).unwrap();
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
