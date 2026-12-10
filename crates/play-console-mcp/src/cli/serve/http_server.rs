//! `serve --http-config`: MCP-сервер через Streamable HTTP (`POST /mcp`) с учётными данными
//! на стороне сервера.
//!
//! Все настройки — в одном файле TOML: общие поля разбирает [`HttpConfig`], остальные —
//! [`HttpService`]. Настройки stdio из профиля (права, наборы, пределы, файлы инструментов,
//! логи) и `tools.toml` пользователя в HTTP-режиме не действуют.
//!
//! Сервер обслуживает нескольких клиентов. Учётные данные остаются на сервере: их даёт
//! профиль или файл секрета `key_file` ([`super::key_file`]). Клиенты присылают только свой
//! токен доступа к MCP в `Authorization: Bearer <токен>` ([`AccessTokens`]).
//!
//! Файл настроек может изменить и агент. Поэтому с учётными данными профиля любого типа
//! права из файла ограничены правами профиля, на macOS — одобренными
//! ([`HttpConfig::limit_to_profile`]): это первый шаг, до построения чего-либо по файлу. С
//! `key_file` и с токенами Google клиентов права задаёт только файл.
//!
//! У каждого токена доступа свой уровень доступа и наборы инструментов:
//! для каждого сочетания при запуске собирается свой [`PlayConsoleServer`], общий у них
//! только источник токенов Google. Токен с `google_token = "client"` вместо ключа сервера
//! использует access token Google из заголовка `X-Google-Access-Token`: на время запроса
//! делается копия сервера с этим токеном ([`PlayConsoleServer::with_api_tokens`]), и после
//! ответа он нигде не остаётся.
//!
//! Firebase App Distribution требует область `cloud-platform`: с ключом сервера для него
//! отдельный источник токенов ([`crate::credentials::service_token_sources`]), общий для
//! всех токенов доступа. Токен Google клиента один на все API, и источники сервера ни для
//! какого сервиса к нему не подмешиваются: для Firebase он сам должен быть выпущен с
//! `cloud-platform`, иначе Google ответит 403 и агент получит ошибку инструмента.
//!
//! Обработчик `/mcp` проверяет запрос до MCP в таком порядке: `Host` и `Origin` (403, защита
//! от DNS rebinding), токен доступа (401 с `WWW-Authenticate`), заголовок токена Google (400).
//! Затем убирает `Authorization` и `X-Google-Access-Token` из запроса, чтобы их значения не
//! попали ни в какой отладочный вывод частей запроса, и передаёт запрос `rmcp`. В логи
//! пишется только имя токена из файла.
//!
//! Сервер без состояния (stateless Streamable HTTP, ответы `application/json`): сессий нет,
//! каждый POST обрабатывается независимо, поэтому динамических наборов здесь нет. `rmcp`
//! повторно проверяет `Host` и `Origin` с теми же списками и ограничивает размер тела (413).
//!
//! Локальных файлов клиента у HTTP-сервера нет: инструменты с файлами работают только с
//! каталогами сервера из `allow_path`, без них они не регистрируются.

use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context as _, anyhow, bail};
use axum::Router;
use axum::body::Body;
use axum::extract::{Request, State};
use axum::http::header::{AUTHORIZATION, CONTENT_TYPE, HOST, ORIGIN, WWW_AUTHENTICATE};
use axum::http::{HeaderMap, HeaderName, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{any, get};
use mcp_kit::approval::{self, ApprovalStore};
use mcp_kit::http::{AccessTokens, HttpClient, HttpConfig, HttpSpec, MAX_TOKEN_LEN, MIN_TOKEN_LEN};
use play_console_api::auth::{KeyStore, KeyringStore};
use play_console_api::executor::ClientConfig;
use play_console_api::oauth::{SCOPES, StaticToken};
use play_console_api::{AccessLevel, TokenSource};
use play_console_mcp_core::composite::SecretVault;
use play_console_mcp_core::{
    FilePolicy, HttpMode, PlayConsoleServer, ServerOptions, ToolError, access_name,
};
use rmcp::transport::streamable_http_server::session::local::LocalSessionManager;
use rmcp::transport::streamable_http_server::{StreamableHttpServerConfig, StreamableHttpService};
use serde::Deserialize;
use tokio_util::sync::CancellationToken;

use super::{Setup, api_level, init_logging, key_file, server_options, toolsets, transfer_timeout};
use crate::clients::EXE_STEM;
use crate::credentials::{
    Credentials, service_token_sources, token_source, warn_toolset_credentials,
};
use crate::profiles::{
    DEFAULT_PROFILE, ProfileRepo, ProfileSettings, load_credentials, validate_profile_name,
};

/// Адрес по умолчанию: только локальные подключения.
pub const DEFAULT_LISTEN: &str = "127.0.0.1:8768";
/// Путь MCP-эндпоинта.
pub const MCP_PATH: &str = "/mcp";
/// Путь проверки готовности (без токена).
pub const HEALTH_PATH: &str = "/health";
/// Имена хостов, разрешённые в `Host` всегда (с любым портом).
pub const LOOPBACK_HOSTS: &[&str] = &["localhost", "127.0.0.1", "::1"];
/// Лимит тела запроса MCP по умолчанию: 1 MiB. Аргументы инструментов — JSON без файлов.
pub const DEFAULT_MAX_REQUEST_BYTES: usize = 1024 * 1024;
/// Заголовок с access token Google для токенов доступа с `google_token = "client"`.
pub const GOOGLE_TOKEN_HEADER: HeaderName = HeaderName::from_static("x-google-access-token");
/// Максимальная длина access token Google в заголовке.
const MAX_GOOGLE_TOKEN_LEN: usize = 4096;
const CHALLENGE: &str = "Bearer realm=\"play-console-mcp\"";

/// Поле токена доступа: чей токен Google используют его запросы.
const GOOGLE_TOKEN_OPTION: &str = "google_token";
/// Что есть в HTTP-режиме этого сервера.
const HTTP_SPEC: HttpSpec = HttpSpec {
    tokens: true,
    token_options: &[(GOOGLE_TOKEN_OPTION, &["server", "client"])],
    files: true,
};

/// Поля файла настроек, кроме общих: откуда сервер берёт учётные данные.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct HttpService {
    /// Профиль (по умолчанию `default`). Вместе с `key_file` — только его пакеты и бакет
    /// отчётов, если он есть.
    profile: Option<String>,
    /// Ключ сервисного аккаунта из файла секрета вместо учётных данных профиля.
    key_file: Option<PathBuf>,
}

/// Файл настроек HTTP-режима.
pub type HttpFile = HttpConfig<HttpService>;

/// Чей токен Google используют запросы с токеном доступа (`google_token`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum GoogleToken {
    /// Токен по учётным данным сервера.
    Server,
    /// Токен клиента из заголовка [`GOOGLE_TOKEN_HEADER`].
    Client,
}

impl GoogleToken {
    /// Значения уже проверены при разборе файла ([`HTTP_SPEC`]).
    fn of(client: &HttpClient) -> Self {
        match client.options.get(GOOGLE_TOKEN_OPTION) {
            Some(&"client") => Self::Client,
            _ => Self::Server,
        }
    }
}

/// Настройки HTTP-транспорта.
#[derive(Debug, Clone)]
pub struct HttpOptions {
    /// Допустимые значения `Host` (имя — с любым портом, или `имя:порт`).
    pub allowed_hosts: Vec<String>,
    /// Допустимые `Origin` браузерных клиентов; пусто — любой присланный `Origin` отклоняется.
    pub allowed_origins: Vec<String>,
    /// Лимит тела запроса MCP, байт.
    pub max_request_bytes: usize,
}

/// Всё, что нужно HTTP-режиму: адрес, транспорт, токены доступа и шаблон сервера.
pub struct HttpSetup {
    pub listen: SocketAddr,
    pub http: HttpOptions,
    pub tokens: AccessTokens,
    /// Настройки серверов токенов, в порядке токенов.
    variants: Vec<Variant>,
    /// Шаблон серверов токенов: уровень доступа сервера, наборы по умолчанию, файлы,
    /// клиент API с источником токенов Google сервера (`None`, если ключ не нужен).
    pub base: Setup,
    /// Предупреждение для stderr: права файла урезаны до одобренных прав профиля.
    pub warning: Option<String>,
}

impl HttpSetup {
    /// Собирает настройки из файла. `repo` — каталог профилей; с `key_file` его может не
    /// быть (контейнер). `approvals` — одобренные права (`None` на платформах без
    /// одобрения).
    pub fn load(
        mut file: HttpFile,
        store: &dyn KeyStore,
        repo: Option<&ProfileRepo>,
        approvals: Option<&dyn ApprovalStore>,
    ) -> anyhow::Result<Self> {
        let profile = file
            .service
            .profile
            .take()
            .unwrap_or_else(|| DEFAULT_PROFILE.to_owned());
        validate_profile_name(&profile)?;
        let settings = match repo {
            Some(repo) => repo.settings(&profile)?,
            None => ProfileSettings::default(),
        };
        let needs_key = file
            .tokens
            .clients()
            .any(|client| GoogleToken::of(client) == GoogleToken::Server);
        let mut warning = None;
        // Учётные данные сервера: файл секрета (только ключ сервисного аккаунта) или
        // профиль любого типа (ключ, gcloud impersonation, свой OAuth-клиент).
        let credentials = match (needs_key, file.service.key_file.as_deref()) {
            (true, Some(path)) => Some(Credentials::ServiceAccount(key_file::load(path)?)),
            (true, None) => {
                if repo.is_none() {
                    bail!(
                        "cannot read the profiles: set `key_file` in the file to the service \
                         account key"
                    );
                }
                // Учётные данные профиля — только с его правами. Ниже этого места права и
                // токены файла уже ограничены, до него по ним ничего не строится.
                warning = file.limit_to_profile(
                    approvals,
                    EXE_STEM,
                    &profile,
                    &settings.config().access,
                )?;
                Some(
                    load_credentials(&settings, store, &profile)
                        .with_context(|| format!("cannot load profile `{profile}`"))?,
                )
            }
            (false, Some(_)) => bail!(
                "`key_file` is not used: every access token has google_token = \"client\", so \
                 the clients send their own Google access tokens"
            ),
            (false, None) => None,
        };

        // Файлы — только каталоги сервера из `allow_path`: рабочий и временный каталоги
        // сервера к клиенту отношения не имеют. Относительные пути — от первого каталога.
        let allow_path = &file.config.access.allow_path;
        let files = match allow_path.first() {
            None => FilePolicy::disabled(),
            Some(_) => {
                let policy = FilePolicy::new(allow_path).map_err(|err| anyhow!(err))?;
                match policy.roots().first().cloned() {
                    Some(dir) => policy.with_base_dir(dir),
                    None => policy,
                }
            }
        };
        let options = ServerOptions {
            profile: Some(profile),
            packages: settings.packages,
            reports_bucket: settings.reports_bucket,
            local_files: !allow_path.is_empty(),
            http: Some(HttpMode::default()),
            // Каталог конфигурации пользователя к HTTP-серверу не относится: только файлы
            // инструментов из `tools_file`.
            ..server_options(&file.config, None)?
        };
        let variants = file
            .tokens
            .clients()
            .map(|client| Variant::new(client, &options))
            .collect::<anyhow::Result<Vec<_>>>()?;

        // Учётные данные уходят в источник токенов; токен выпускается при первом запросе.
        let google_tokens: Option<Arc<dyn TokenSource>> = match &credentials {
            Some(credentials) => Some(
                token_source(credentials, SCOPES)
                    .map_err(|err| anyhow!("cannot use the credentials of the server: {err}"))?,
            ),
            None => None,
        };
        let mut config = ClientConfig::new(google_tokens)
            .map_err(|err| anyhow!("cannot configure the Google Play API client: {err}"))?;
        // Сервисы со своими областями (Firebase App Distribution — cloud-platform): свой
        // источник по учётным данным сервера.
        if let Some(credentials) = &credentials {
            let selected = toolsets(&file.config.toolsets).ok().flatten();
            warn_toolset_credentials(selected.as_deref(), credentials);
            config.service_tokens = service_token_sources(credentials);
        }
        config.timeout = Duration::from_secs(file.config.limits.timeout_secs());
        config.max_response_bytes = file.config.limits.response_bytes();

        let listen = match file.listen {
            Some(listen) => listen,
            None => DEFAULT_LISTEN
                .parse()
                .context("invalid default listen address")?,
        };
        Ok(Self {
            listen,
            http: HttpOptions {
                allowed_hosts: allowed_hosts(listen, &file.allowed_hosts),
                allowed_origins: file.allowed_origins,
                max_request_bytes: file.max_request_bytes.unwrap_or(DEFAULT_MAX_REQUEST_BYTES),
            },
            tokens: file.tokens,
            variants,
            base: Setup {
                options,
                files,
                config,
                transfer_timeout: transfer_timeout(&file.config),
                vault: Arc::new(NoVault),
            },
            warning,
        })
    }

    /// Серверы токенов; одинаковым настройкам достаётся один сервер. Ошибка — например,
    /// неизвестный инструмент в файле из `tools_file`.
    pub fn clients(self) -> anyhow::Result<Clients> {
        let mut built: Vec<(&Variant, PlayConsoleServer)> = Vec::new();
        let mut servers = Vec::new();
        for (client, variant) in self.tokens.clients().zip(&self.variants) {
            let known = built.iter().find(|(known, _)| *known == variant);
            let server = match known {
                Some((_, server)) => server.clone(),
                None => {
                    let server = variant
                        .server(&self.base)
                        .with_context(|| format!("access token `{}`", client.name))?;
                    built.push((variant, server.clone()));
                    server
                }
            };
            servers.push(ClientServer {
                name: client.name.clone(),
                google_token: variant.google_token,
                server,
            });
        }
        Ok(Clients {
            tokens: self.tokens,
            servers,
        })
    }
}

/// Настройки, для которых собирается отдельный сервер.
#[derive(Debug, PartialEq, Eq)]
struct Variant {
    access: AccessLevel,
    toolsets: Option<Vec<String>>,
    google_token: GoogleToken,
}

impl Variant {
    /// Настройки токена; без своих наборов — наборы сервера. Неизвестный набор — ошибка.
    fn new(client: &HttpClient, base: &ServerOptions) -> anyhow::Result<Self> {
        let toolsets = match &client.toolsets {
            None => base.toolsets.clone(),
            Some(names) => Some(
                toolsets(names)
                    .and_then(|names| names.ok_or_else(|| anyhow!("`toolsets` has no names")))
                    .with_context(|| format!("token `{}`", client.name))?,
            ),
        };
        Ok(Self {
            access: api_level(client.access),
            toolsets,
            google_token: GoogleToken::of(client),
        })
    }

    fn server(&self, base: &Setup) -> anyhow::Result<PlayConsoleServer> {
        let client_google_token = self.google_token == GoogleToken::Client;
        let mut config = base.config.clone();
        if client_google_token {
            // Токены сервера такому клиенту недоступны ни для одного сервиса (и для
            // Firebase App Distribution): без токена из запроса вызов API завершается
            // ошибкой «нет учётных данных», а не уходит с ключом сервера. Токен клиента
            // один на все API: для Firebase он должен включать область cloud-platform.
            config.clear_tokens();
        }
        Setup {
            options: ServerOptions {
                max_access: self.access,
                toolsets: self.toolsets.clone(),
                http: Some(HttpMode {
                    client_google_token,
                }),
                ..base.options.clone()
            },
            files: base.files.clone(),
            config,
            transfer_timeout: base.transfer_timeout,
            vault: Arc::clone(&base.vault),
        }
        .server()
    }
}

/// Токены доступа и серверы клиентов (индекс сервера — номер токена).
pub struct Clients {
    tokens: AccessTokens,
    servers: Vec<ClientServer>,
}

/// Сервер одного токена доступа.
struct ClientServer {
    /// Имя токена из файла, для логов.
    name: String,
    google_token: GoogleToken,
    server: PlayConsoleServer,
}

/// Секреты составных инструментов в HTTP-режиме не сохраняются: системного хранилища в
/// контейнере нет, а писать их в файлы нельзя.
struct NoVault;

impl SecretVault for NoVault {
    fn store(&self, _account: &str, _value: &str) -> Result<(), ToolError> {
        Err(ToolError::new(
            "storing secrets is not available on a server in HTTP mode",
        ))
    }

    fn contains(&self, _account: &str) -> Result<bool, ToolError> {
        Ok(false)
    }
}

/// Разрешённые `Host`: loopback-имена, конкретный адрес из `listen` и `allowed_hosts` файла.
pub fn allowed_hosts(listen: SocketAddr, extra: &[String]) -> Vec<String> {
    let mut hosts: Vec<String> = LOOPBACK_HOSTS.iter().map(|h| (*h).to_owned()).collect();
    let ip = listen.ip();
    if !ip.is_unspecified() && !ip.is_loopback() {
        hosts.push(ip.to_string());
    }
    for host in extra {
        let host = host.trim().to_owned();
        if !host.is_empty() && !hosts.contains(&host) {
            hosts.push(host);
        }
    }
    hosts
}

/// Состояние обработчика `/mcp`.
struct App {
    clients: Clients,
    config: StreamableHttpServerConfig,
    sessions: Arc<LocalSessionManager>,
    allowed_hosts: Vec<String>,
    allowed_origins: Vec<String>,
}

/// Маршруты сервера: `/mcp` (с токеном доступа) и `/health` (без токена).
pub fn router(clients: Clients, options: &HttpOptions, cancel: CancellationToken) -> Router {
    let config = StreamableHttpServerConfig::default()
        .with_allowed_hosts(options.allowed_hosts.clone())
        .with_allowed_origins(options.allowed_origins.clone())
        // Пустой список `Origin` — отклонять любой присланный `Origin`, а не пропускать все.
        .enforce_origin_validation()
        // Без сессий: каждый запрос самостоятельный, сервер ничего не хранит между запросами.
        .with_legacy_session_mode(false)
        .with_json_response(true)
        .with_max_request_body_bytes(options.max_request_bytes)
        .with_cancellation_token(cancel);
    let app = Arc::new(App {
        clients,
        config,
        sessions: Arc::new(LocalSessionManager::default()),
        allowed_hosts: options.allowed_hosts.clone(),
        allowed_origins: options.allowed_origins.clone(),
    });
    Router::new()
        .route(HEALTH_PATH, get(health))
        .route(MCP_PATH, any(mcp).with_state(app))
}

/// Запуск из `serve --http-config`: настройки, серверы токенов, ожидание SIGINT/SIGTERM.
pub async fn run_from_file(path: &Path) -> anyhow::Result<()> {
    let file = HttpFile::load(path, &HTTP_SPEC)?;
    let start = || format!("cannot start with the HTTP config {}", path.display());
    init_logging(file.config.limits.log_level.as_deref()).with_context(start)?;
    // Каталог профилей нужен для учётных данных профиля; в контейнере его может не быть.
    let repo = ProfileRepo::open_default()
        .inspect_err(|err| tracing::debug!(error = %err, "каталог профилей недоступен"))
        .ok();
    let approvals = approval::platform_store(EXE_STEM);
    let setup = HttpSetup::load(file, &KeyringStore, repo.as_ref(), approvals.as_deref())
        .with_context(start)?;
    if let Some(warning) = &setup.warning {
        eprintln!("play-console-mcp: {warning}");
    }
    tracing::info!(
        tokens = ?setup.tokens,
        access = access_name(setup.base.options.max_access),
        local_files = setup.base.options.local_files,
        "настройки MCP-сервера Google Play Console (HTTP)"
    );
    let listen = setup.listen;
    let http = setup.http.clone();
    let clients = setup.clients().with_context(start)?;
    run(clients, listen, http).await
}

/// Запускает сервер и ждёт SIGINT/SIGTERM.
pub async fn run(clients: Clients, listen: SocketAddr, options: HttpOptions) -> anyhow::Result<()> {
    let listener = tokio::net::TcpListener::bind(listen)
        .await
        .with_context(|| format!("cannot listen on {listen}"))?;
    let addr = listener
        .local_addr()
        .context("cannot read the listen address")?;
    if !addr.ip().is_loopback() {
        // Предупреждение для человека, поэтому в stderr напрямую, независимо от уровня логов:
        // токены доступа идут открытым текстом, снаружи сервер должен быть доступен только
        // через TLS.
        eprintln!(
            "warning: listening on {addr}, not only on loopback. Access tokens travel in plain \
             HTTP: expose the server only through a TLS reverse proxy or a private network."
        );
    }
    tracing::info!(
        %addr,
        allowed_hosts = ?options.allowed_hosts,
        allowed_origins = ?options.allowed_origins,
        max_request_bytes = options.max_request_bytes,
        "запуск MCP-сервера Google Play Console по HTTP"
    );
    eprintln!("play-console-mcp: MCP endpoint http://{addr}{MCP_PATH}");

    let cancel = CancellationToken::new();
    let app = router(clients, &options, cancel.clone());
    axum::serve(listener, app)
        .with_graceful_shutdown(async move {
            shutdown_signal().await;
            tracing::info!("получен сигнал завершения, останавливаю сервер");
            cancel.cancel();
        })
        .await
        .context("HTTP server failed")?;
    Ok(())
}

/// Ждёт SIGINT (Ctrl+C) или SIGTERM (`docker stop`, systemd).
async fn shutdown_signal() {
    let ctrl_c = async {
        if let Err(err) = tokio::signal::ctrl_c().await {
            tracing::warn!(%err, "не удалось подписаться на SIGINT");
            std::future::pending::<()>().await;
        }
    };
    #[cfg(unix)]
    let terminate = async {
        match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            Ok(mut signal) => {
                signal.recv().await;
            }
            Err(err) => {
                tracing::warn!(%err, "не удалось подписаться на SIGTERM");
                std::future::pending::<()>().await;
            }
        }
    };
    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();
    tokio::select! {
        () = ctrl_c => {}
        () = terminate => {}
    }
}

async fn health() -> Response {
    json_response(
        StatusCode::OK,
        serde_json::json!({
            "status": "ok",
            "service": "play-console-mcp",
            "version": env!("CARGO_PKG_VERSION"),
            "mcp_endpoint": MCP_PATH,
        }),
    )
}

/// `/mcp`: проверки до MCP, затем запрос уходит серверу токена.
async fn mcp(State(app): State<Arc<App>>, mut request: Request) -> Response {
    let (client, google) = match check_request(&app, request.headers()) {
        Ok(checked) => checked,
        Err(rejection) => {
            tracing::debug!(?rejection, "запрос к MCP отклонён до обработки");
            return reject(rejection);
        }
    };
    let headers = request.headers_mut();
    headers.remove(AUTHORIZATION);
    headers.remove(GOOGLE_TOKEN_HEADER);
    tracing::debug!(client = %client.name, method = %request.method(), "запрос MCP");
    let server = match google {
        Some(token) => client.server.with_api_tokens(Arc::new(token)),
        None => client.server.clone(),
    };
    let service = StreamableHttpService::new(
        move || Ok(server.clone()),
        Arc::clone(&app.sessions),
        app.config.clone(),
    );
    service.handle(request).await.map(Body::new)
}

/// Почему запрос отклонён до MCP. Значения заголовков в ответ и в логи не попадают.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Rejection {
    HostMissing,
    HostNotAllowed,
    OriginNotAllowed,
    TokenMissing,
    TokenMalformed,
    TokenUnknown,
    GoogleTokenMissing,
    GoogleTokenMalformed,
    GoogleTokenUnexpected,
}

/// Сервер токена доступа и, для `google_token = "client"`, access token Google запроса.
fn check_request<'a>(
    app: &'a App,
    headers: &HeaderMap,
) -> Result<(&'a ClientServer, Option<StaticToken>), Rejection> {
    check_host(headers, &app.allowed_hosts)?;
    check_origin(headers, &app.allowed_origins)?;
    let token = bearer_token(headers)?;
    let client = app
        .clients
        .tokens
        .find(token)
        .and_then(|index| app.clients.servers.get(index))
        .ok_or(Rejection::TokenUnknown)?;
    let google = single_header(headers, &GOOGLE_TOKEN_HEADER)
        .map_err(|()| Rejection::GoogleTokenMalformed)?;
    let google = match (client.google_token, google) {
        (GoogleToken::Server, None) => None,
        (GoogleToken::Server, Some(_)) => return Err(Rejection::GoogleTokenUnexpected),
        (GoogleToken::Client, None) => return Err(Rejection::GoogleTokenMissing),
        (GoogleToken::Client, Some(value)) => {
            let value = value.trim();
            let value = value
                .strip_prefix("Bearer ")
                .or_else(|| value.strip_prefix("bearer "))
                .unwrap_or(value)
                .trim();
            if value.is_empty()
                || value.len() > MAX_GOOGLE_TOKEN_LEN
                || !value.bytes().all(|b| b.is_ascii_graphic())
            {
                return Err(Rejection::GoogleTokenMalformed);
            }
            Some(StaticToken::new(value))
        }
    };
    Ok((client, google))
}

/// Токен доступа из единственного заголовка `Authorization: Bearer <токен>`.
fn bearer_token(headers: &HeaderMap) -> Result<&str, Rejection> {
    let value = single_header(headers, &AUTHORIZATION)
        .map_err(|()| Rejection::TokenMalformed)?
        .ok_or(Rejection::TokenMissing)?;
    let (scheme, token) = value
        .trim()
        .split_once(' ')
        .ok_or(Rejection::TokenMalformed)?;
    let token = token.trim();
    if !scheme.eq_ignore_ascii_case("bearer")
        || token.len() < MIN_TOKEN_LEN
        || token.len() > MAX_TOKEN_LEN
        || !token.bytes().all(|b| b.is_ascii_graphic())
    {
        return Err(Rejection::TokenMalformed);
    }
    Ok(token)
}

/// Значение заголовка, если он есть ровно один раз и это ASCII; `Err` — повтор или не ASCII.
fn single_header<'a>(headers: &'a HeaderMap, name: &HeaderName) -> Result<Option<&'a str>, ()> {
    let mut values = headers.get_all(name).iter();
    let Some(value) = values.next() else {
        return Ok(None);
    };
    if values.next().is_some() {
        return Err(());
    }
    value.to_str().map(Some).map_err(|_| ())
}

/// Хост и порт без скобок IPv6 и в нижнем регистре.
#[derive(Debug, PartialEq, Eq)]
struct Authority {
    host: String,
    port: Option<u16>,
}

fn normalize_host(host: &str) -> String {
    host.trim_start_matches('[')
        .trim_end_matches(']')
        .to_ascii_lowercase()
}

fn parse_authority(value: &str) -> Option<Authority> {
    let authority = axum::http::uri::Authority::try_from(value.trim()).ok()?;
    Some(Authority {
        host: normalize_host(authority.host()),
        port: authority.port_u16(),
    })
}

/// Защита от DNS rebinding: имя в `Host` должно быть в списке. Запись без порта разрешает
/// любой порт, запись `имя:порт` — только этот порт. Те же правила у `rmcp`.
fn check_host(headers: &HeaderMap, allowed: &[String]) -> Result<(), Rejection> {
    let host = single_header(headers, &HOST)
        .ok()
        .flatten()
        .and_then(parse_authority)
        .ok_or(Rejection::HostMissing)?;
    let allowed = allowed.iter().any(|entry| {
        // `::1` без скобок не разбирается как authority: такие записи — имя без порта.
        let entry = parse_authority(entry).unwrap_or_else(|| Authority {
            host: normalize_host(entry.trim()),
            port: None,
        });
        entry.host == host.host && entry.port.is_none_or(|port| host.port == Some(port))
    });
    if allowed {
        Ok(())
    } else {
        Err(Rejection::HostNotAllowed)
    }
}

/// `Origin` браузера: (схема, хост, порт).
#[derive(Debug, PartialEq, Eq)]
struct Origin {
    scheme: String,
    host: String,
    port: Option<u16>,
}

fn default_port(scheme: &str) -> Option<u16> {
    match scheme {
        "http" => Some(80),
        "https" => Some(443),
        _ => None,
    }
}

fn parse_origin(value: &str) -> Option<Origin> {
    let uri = axum::http::Uri::try_from(value.trim()).ok()?;
    let scheme = uri.scheme_str()?.to_ascii_lowercase();
    let authority = uri.authority()?;
    let port = authority.port_u16().or_else(|| default_port(&scheme));
    Some(Origin {
        host: normalize_host(authority.host()),
        scheme,
        port,
    })
}

/// Запрос без `Origin` (обычный MCP-клиент, не браузер) проходит. С `Origin` — только если
/// он в списке: `схема://хост[:порт]` (без порта — порт схемы по умолчанию), `схема://хост:*`
/// (любой порт) или `null`.
fn check_origin(headers: &HeaderMap, allowed: &[String]) -> Result<(), Rejection> {
    let value = match single_header(headers, &ORIGIN) {
        Ok(None) => return Ok(()),
        Ok(Some(value)) => value.trim(),
        Err(()) => return Err(Rejection::OriginNotAllowed),
    };
    let matches = |entry: &String| {
        let entry = entry.trim();
        if entry.eq_ignore_ascii_case("null") || value.eq_ignore_ascii_case("null") {
            return entry.eq_ignore_ascii_case("null") && value.eq_ignore_ascii_case("null");
        }
        let Some(origin) = parse_origin(value) else {
            return false;
        };
        match entry.strip_suffix(":*") {
            Some(base) => parse_origin(base)
                .is_some_and(|base| base.scheme == origin.scheme && base.host == origin.host),
            None => parse_origin(entry) == Some(origin),
        }
    };
    if allowed.iter().any(matches) {
        Ok(())
    } else {
        Err(Rejection::OriginNotAllowed)
    }
}

fn reject(rejection: Rejection) -> Response {
    let (status, error, message) = match rejection {
        Rejection::HostMissing => (
            StatusCode::BAD_REQUEST,
            "bad_request",
            "missing or malformed Host header",
        ),
        Rejection::HostNotAllowed => (
            StatusCode::FORBIDDEN,
            "forbidden",
            "Host header is not allowed: the server operator can add this name to \
             `allowed_hosts` in the HTTP config file",
        ),
        Rejection::OriginNotAllowed => (
            StatusCode::FORBIDDEN,
            "forbidden",
            "Origin header is not allowed: the server operator can add it to \
             `allowed_origins` in the HTTP config file for this browser client",
        ),
        Rejection::TokenMissing => (
            StatusCode::UNAUTHORIZED,
            "unauthorized",
            "missing access token: send `Authorization: Bearer <access token>` with a token \
             from the server operator",
        ),
        Rejection::TokenMalformed => (
            StatusCode::UNAUTHORIZED,
            "unauthorized",
            "malformed Authorization header: expected exactly one `Authorization: Bearer \
             <access token>`",
        ),
        Rejection::TokenUnknown => (
            StatusCode::UNAUTHORIZED,
            "unauthorized",
            "unknown access token: ask the server operator for a valid one",
        ),
        Rejection::GoogleTokenMissing => (
            StatusCode::BAD_REQUEST,
            "missing_google_token",
            "this access token needs your own Google access token: send it in the \
             X-Google-Access-Token header",
        ),
        Rejection::GoogleTokenMalformed => (
            StatusCode::BAD_REQUEST,
            "invalid_google_token",
            "malformed X-Google-Access-Token header: expected exactly one Google access token",
        ),
        Rejection::GoogleTokenUnexpected => (
            StatusCode::BAD_REQUEST,
            "unexpected_google_token",
            "this access token uses the server's service account: do not send \
             X-Google-Access-Token",
        ),
    };
    let mut response = json_response(
        status,
        serde_json::json!({ "error": error, "message": message }),
    );
    if status == StatusCode::UNAUTHORIZED {
        let suffix = match rejection {
            Rejection::TokenMalformed => ", error=\"invalid_request\"",
            Rejection::TokenUnknown => ", error=\"invalid_token\"",
            _ => "",
        };
        if let Ok(value) = HeaderValue::from_str(&format!("{CHALLENGE}{suffix}")) {
            response.headers_mut().insert(WWW_AUTHENTICATE, value);
        }
    }
    response
}

fn json_response(status: StatusCode, body: serde_json::Value) -> Response {
    (
        status,
        [(CONTENT_TYPE, HeaderValue::from_static("application/json"))],
        body.to_string(),
    )
        .into_response()
}

// Тесты читают ключ из файла с правами Unix.
#[cfg(all(test, unix))]
mod tests;
