//! Выполнение запросов к API Google Play.
//!
//! Исполнитель не зависит от таблицы операций: он принимает сервис, метод, относительный
//! путь, query и тело ([`ApiRequest`]). Все сгенерированные инструменты и `api_request`
//! работают через [`ApiClient::execute`]. Это граница безопасности:
//! - у каждого сервиса свой хост ([`ServiceHosts`]): корни из таблицы сервисов
//!   ([`crate::spec::apis`]) и встроенные ([`BUILTIN_SERVICES`]); только `https` на
//!   `*.googleapis.com` (в тестах — `http` на loopback). Неизвестный сервис — ошибка;
//! - путь проверяется [`validate_relative_path`] и приклеивается к корню сервиса, поэтому
//!   запрос не уходит на другой хост;
//! - заголовок `Authorization: Bearer <token>` формируется только здесь из [`TokenSource`],
//!   запрос не может его переопределить; заголовок помечен как чувствительный. Источник
//!   токенов выбирается по сервису ([`ClientConfig::service_tokens`], иначе общий
//!   [`ClientConfig::tokens`]): так токены API Google Play не получают лишних областей,
//!   нужных другим API (`cloud-platform` у Firebase App Distribution);
//! - редиректы выполняются только в пределах того же origin;
//! - размер тела ответа ограничен `max_response_bytes`, ошибки — [`ERROR_BODY_LIMIT`];
//! - при 429 и исчерпании квоты запрос повторяется с учётом `Retry-After`, при
//!   500/502/503/504 — только для идемпотентных запросов; при 401 — один повтор с новым
//!   токеном;
//! - токены вырезаются из текстов ошибок и ответов ([`ApiClient::scrub_token`] и
//!   [`crate::scrub::scrub_secrets`]).
//!
//! Запросы на адреса, которые выдаёт сам Google (подписанные ссылки на отчёты, адреса
//! resumable-сессий загрузки), сюда не входят: у них нет `Authorization` из исполнителя, а
//! адрес — секрет. Для них — [`crate::external`].

use std::collections::BTreeMap;
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use percent_encoding::{AsciiSet, NON_ALPHANUMERIC, utf8_percent_encode};
use reqwest::header::{self, HeaderMap, HeaderValue};
use reqwest::{Method, StatusCode, redirect};
use serde_json::Value;
use tokio::io::AsyncWriteExt;

use crate::oauth::{AccessToken, TokenError, TokenSource, truncate};
use crate::path::shorten;

pub use crate::path::{render_path, validate_relative_path};

mod media;
/// HTTP-метод запроса: тот же тип, что и в таблице операций.
pub use crate::spec::HttpMethod;
pub use media::{
    DEFAULT_MAX_DOWNLOAD_BYTES, DownloadedFile, MEDIA_DOWNLOAD_TIMEOUT, persist_new_file,
    sha256_hex, temp_path,
};

/// Загрузка файлов в операции с `media_upload` (простая и resumable).
pub mod upload;

/// Сервис Google Play Developer API.
pub const ANDROIDPUBLISHER: &str = "androidpublisher";
/// Сервис Play Developer Reporting API.
pub const PLAYDEVELOPERREPORTING: &str = "playdeveloperreporting";
/// Сервис Play Games Services Configuration API.
pub const GAMES_CONFIGURATION: &str = "gamesConfiguration";
/// Сервис Play Games Services Management API.
pub const GAMES_MANAGEMENT: &str = "gamesManagement";
/// Сервис Play Custom App Publishing API (частные приложения для организаций).
pub const PLAYCUSTOMAPP: &str = "playcustomapp";
/// Сервис Firebase App Distribution API (тестовые сборки мимо Google Play). Его токены —
/// с областью `cloud-platform`, отдельным источником ([`ClientConfig::service_tokens`]).
pub const FIREBASE_APP_DISTRIBUTION: &str = "firebaseappdistribution";
/// Сервис Android Developer Console API (проверка разработчика Android для приложений вне
/// Play). Принимает только user-delegated OAuth ([`crate::oauth::USER_OAUTH_ONLY`] и
/// [`crate::oauth::SERVICE_SCOPES`]): токены сервисного аккаунта Google отклоняет.
pub const ANDROID_DEVELOPER_CONSOLE: &str = "androiddeveloperconsole";
/// Облачное хранилище (JSON API): отчёты Play Console в бакете `pubsite_prod_…`.
pub const STORAGE: &str = "storage";

/// Корни хостов сервисов, известные без таблицы операций. Таблица сервисов
/// ([`crate::spec::apis`]) дополняет и переопределяет их: так у исполнителя есть хосты и
/// для сервисов без discovery-снимка (облачное хранилище, частные приложения).
pub const BUILTIN_SERVICES: &[(&str, &str)] = &[
    (ANDROIDPUBLISHER, "https://androidpublisher.googleapis.com/"),
    (
        PLAYDEVELOPERREPORTING,
        "https://playdeveloperreporting.googleapis.com/",
    ),
    (
        GAMES_CONFIGURATION,
        "https://gamesconfiguration.googleapis.com/",
    ),
    (GAMES_MANAGEMENT, "https://gamesmanagement.googleapis.com/"),
    (PLAYCUSTOMAPP, "https://playcustomapp.googleapis.com/"),
    (
        FIREBASE_APP_DISTRIBUTION,
        "https://firebaseappdistribution.googleapis.com/",
    ),
    (STORAGE, "https://storage.googleapis.com/"),
];

/// Домен API Google: хосты сервисов только на нём.
pub const GOOGLE_API_DOMAIN: &str = "googleapis.com";

/// Таймаут запроса по умолчанию (одна попытка, включая чтение тела).
pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(60);

/// Таймаут установки соединения.
pub const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);

/// Лимит тела ответа по умолчанию, байт.
pub const DEFAULT_MAX_RESPONSE_BYTES: usize = 1024 * 1024;

/// Максимальный размер тела ошибки (не-2xx), который читается в [`HttpError`].
pub const ERROR_BODY_LIMIT: usize = 16 * 1024;

/// Сколько символов тела ошибки и сообщения Google попадает в текст ошибки.
pub const ERROR_TEXT_LIMIT: usize = 2000;

/// Имя параметра запроса и поля тела со страницей выдачи.
pub const PAGE_TOKEN: &str = "pageToken";

/// Поле ответа со следующей страницей выдачи.
pub const NEXT_PAGE_TOKEN: &str = "nextPageToken";

/// Максимальное число редиректов в пределах того же origin.
const MAX_REDIRECTS: usize = 5;

/// `User-Agent` всех запросов.
pub const USER_AGENT: &str = concat!("play-console-mcp/", env!("CARGO_PKG_VERSION"));

/// `Accept` запросов исполнителя.
const ACCEPT_JSON: &str = "application/json, */*;q=0.8";

/// Символы, которые кодируются в ключах и значениях query. Оставляем unreserved-символы
/// RFC 3986; `&`, `=`, `+`, `#`, `%`, `:` и пробел кодируются.
const QUERY_COMPONENT: &AsciiSet = &NON_ALPHANUMERIC
    .remove(b'-')
    .remove(b'.')
    .remove(b'_')
    .remove(b'~');

/// Причины ошибок Google, означающие, что запрос отклонён из-за частоты или квоты до
/// выполнения: его можно повторить для любого метода.
const RATE_LIMIT_REASONS: &[&str] = &[
    "rateLimitExceeded",
    "userRateLimitExceeded",
    "RATE_LIMIT_EXCEEDED",
    "backendRateLimitExceeded",
];

impl HttpMethod {
    /// Повтор запроса не меняет результат. `PATCH` и `POST` идемпотентными не считаются:
    /// повтор после 5xx мог бы применить изменение дважды.
    pub fn is_idempotent(self) -> bool {
        matches!(self, Self::Get | Self::Put | Self::Delete)
    }

    pub(crate) fn to_reqwest(self) -> Method {
        match self {
            Self::Get => Method::GET,
            Self::Post => Method::POST,
            Self::Put => Method::PUT,
            Self::Patch => Method::PATCH,
            Self::Delete => Method::DELETE,
        }
    }
}

/// Политика повторов при 429, исчерпании квоты и 5xx.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RetryPolicy {
    /// Сколько раз повторять запрос после первой попытки. `0` — без повторов. Повтор после
    /// 401 с новым токеном сюда не входит.
    pub max_retries: u32,
    /// Пауза, если в ответе нет `Retry-After` (удваивается с каждой попыткой).
    pub default_delay: Duration,
    /// Максимальная пауза. Если `Retry-After` больше, запрос не повторяется, а ошибка
    /// возвращается сразу с [`HttpError::retry_after`].
    pub max_delay: Duration,
}

impl Default for RetryPolicy {
    fn default() -> Self {
        Self {
            max_retries: 3,
            default_delay: Duration::from_secs(1),
            max_delay: Duration::from_secs(30),
        }
    }
}

/// Корни хостов сервисов: slug сервиса ([`crate::ApiDef::slug`]) → базовый адрес.
///
/// Адрес может содержать префикс пути, он сохраняется. Допустимы `https://` на
/// `*.googleapis.com` и `http(s)://` на loopback (тесты с `wiremock`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ServiceHosts(BTreeMap<String, url::Url>);

impl ServiceHosts {
    /// Пустая таблица: любой запрос — [`ApiError::UnknownService`].
    pub fn empty() -> Self {
        Self::default()
    }

    /// Хосты по умолчанию: [`BUILTIN_SERVICES`], дополненные и переопределённые таблицей
    /// сервисов из снимков discovery ([`crate::spec::apis`]).
    pub fn defaults() -> Result<Self, ApiError> {
        let mut hosts = Self::empty();
        for (slug, root) in BUILTIN_SERVICES {
            hosts.insert(slug, root)?;
        }
        for api in crate::spec::apis() {
            hosts.insert(api.slug, api.root_url)?;
        }
        Ok(hosts)
    }

    /// Все известные сервисы ([`Self::defaults`]) на одном адресе: тесты с одним
    /// `wiremock` на все сервисы.
    pub fn all_at(base: &str) -> Result<Self, ApiError> {
        let slugs: Vec<String> = Self::defaults()?.0.into_keys().collect();
        let mut hosts = Self::empty();
        for slug in slugs {
            hosts.insert(&slug, base)?;
        }
        Ok(hosts)
    }

    /// Задаёт адрес сервиса (заменяет прежний).
    pub fn insert(&mut self, slug: &str, base: &str) -> Result<(), ApiError> {
        if slug.is_empty() {
            return Err(ApiError::InvalidConfig("empty service name".into()));
        }
        let url = url::Url::parse(base)
            .map_err(|e| ApiError::InvalidConfig(format!("address of service `{slug}`: {e}")))?;
        check_base_url(&url).map_err(|err| match err {
            ApiError::InvalidConfig(text) => {
                ApiError::InvalidConfig(format!("service `{slug}`: {text}"))
            }
            other => other,
        })?;
        self.0.insert(slug.to_owned(), url);
        Ok(())
    }

    /// То же, что [`Self::insert`], для цепочки вызовов.
    pub fn with(mut self, slug: &str, base: &str) -> Result<Self, ApiError> {
        self.insert(slug, base)?;
        Ok(self)
    }

    pub fn get(&self, slug: &str) -> Option<&url::Url> {
        self.0.get(slug)
    }

    /// Имена сервисов в алфавитном порядке.
    pub fn services(&self) -> impl Iterator<Item = &str> {
        self.0.keys().map(String::as_str)
    }
}

/// Настройки клиента. `Debug` безопасен: [`TokenSource`] не раскрывает ключ и токены.
#[derive(Debug, Clone)]
pub struct ClientConfig {
    pub services: ServiceHosts,
    /// Общий источник токенов. `None` — учётных данных нет: [`ApiClient::execute`]
    /// возвращает [`ApiError::MissingCredentials`] и ничего не отправляет.
    pub tokens: Option<Arc<dyn TokenSource>>,
    /// Источники токенов отдельных сервисов (slug сервиса → источник), важнее общего:
    /// у сервиса с другими областями OAuth (Firebase App Distribution — `cloud-platform`)
    /// свой источник, чтобы токены остальных API этих областей не получали. Сервис без
    /// записи пользуется [`Self::tokens`].
    pub service_tokens: BTreeMap<String, Arc<dyn TokenSource>>,
    /// Таймаут одной попытки, включая чтение тела (и запись в `save_to`).
    pub timeout: Duration,
    /// Максимальный размер тела ответа в байтах. Больший ответ — [`ApiError::ResponseTooLarge`].
    /// На `save_to` не распространяется.
    pub max_response_bytes: usize,
    pub retry: RetryPolicy,
}

impl ClientConfig {
    /// Настройки с хостами по умолчанию ([`ServiceHosts::defaults`]).
    pub fn new(tokens: Option<Arc<dyn TokenSource>>) -> Result<Self, ApiError> {
        Ok(Self {
            services: ServiceHosts::defaults()?,
            tokens,
            service_tokens: BTreeMap::new(),
            timeout: DEFAULT_TIMEOUT,
            max_response_bytes: DEFAULT_MAX_RESPONSE_BYTES,
            retry: RetryPolicy::default(),
        })
    }

    /// Источник токенов сервиса `service`: свой ([`Self::service_tokens`]) или общий.
    pub fn tokens_for(&self, service: &str) -> Option<&Arc<dyn TokenSource>> {
        self.service_tokens.get(service).or(self.tokens.as_ref())
    }

    /// Убирает все источники токенов (общий и сервисов): запросы завершаются
    /// [`ApiError::MissingCredentials`], ничего не отправляя.
    pub fn clear_tokens(&mut self) {
        self.tokens = None;
        self.service_tokens.clear();
    }
}

/// Тело запроса.
#[derive(Debug, Clone, Default)]
pub enum RequestBody {
    #[default]
    Empty,
    /// JSON-тело, отправляется как `application/json`.
    ///
    /// Если значение — строка с JSON-объектом или массивом, она разбирается и отправляется
    /// как объект: MCP-клиенты иногда передают тело строкой, а API ждёт объект.
    Json(Value),
    /// Содержимое файла (простая загрузка медиа, `uploadType=media`).
    Bytes {
        bytes: Vec<u8>,
        content_type: String,
    },
}

/// Запрос к API. `path` — путь от корня хоста сервиса с уже подставленными параметрами
/// (см. [`render_path`]); query передаётся отдельно в `query` парами, повторяющиеся
/// параметры — повтором пары (`?a=1&a=2`).
#[derive(Debug, Clone)]
pub struct ApiRequest {
    /// Сервис ([`crate::ApiDef::slug`]): от него зависит хост.
    pub service: String,
    pub method: HttpMethod,
    pub path: String,
    pub query: Vec<(String, String)>,
    pub body: RequestBody,
    /// Можно ли повторить запрос после 5xx. По умолчанию — по методу
    /// ([`HttpMethod::is_idempotent`]); операции чтения через `POST` (например, `…:query`
    /// Reporting API) включают его явно ([`Self::idempotent`]).
    pub idempotent: bool,
    /// Если задан, тело успешного ответа сохраняется в файл, а не возвращается.
    ///
    /// Путь должен быть абсолютным, каталог — существовать и быть указан каноническим путём,
    /// а файла с таким именем быть не должно: существующие файлы не перезаписываются. После
    /// создания файла проверяется, что каталог не подменили ([`ApiError::LocalFileChanged`]).
    /// При ошибке частично записанный файл удаляется. Лимит `max_response_bytes` к файлу не
    /// применяется.
    pub save_to: Option<PathBuf>,
}

impl ApiRequest {
    /// Запрос без query, тела и `save_to`.
    pub fn new(service: impl Into<String>, method: HttpMethod, path: impl Into<String>) -> Self {
        Self {
            service: service.into(),
            method,
            path: path.into(),
            query: Vec::new(),
            body: RequestBody::Empty,
            idempotent: method.is_idempotent(),
            save_to: None,
        }
    }

    /// Добавляет параметр query (повторный вызов с тем же именем — повтор параметра).
    pub fn with_query(mut self, key: impl Into<String>, value: impl Into<String>) -> Self {
        self.query.push((key.into(), value.into()));
        self
    }

    /// Добавляет параметр query из значения аргумента (JSON): массив — повтором имени
    /// (см. [`query_values`]), `null` — ничего.
    pub fn with_query_value(mut self, key: &str, value: &Value) -> Result<Self, ApiError> {
        for item in query_values(key, value)? {
            self.query.push((key.to_owned(), item));
        }
        Ok(self)
    }

    /// Задаёт JSON-тело.
    pub fn with_json(mut self, body: Value) -> Self {
        self.body = RequestBody::Json(body);
        self
    }

    /// Разрешает или запрещает повтор после 5xx.
    pub fn idempotent(mut self, idempotent: bool) -> Self {
        self.idempotent = idempotent;
        self
    }

    /// Запрос следующей страницы выдачи с `pageToken` из [`ApiResponse::next_page_token`].
    ///
    /// Если тело запроса — JSON-объект (`POST …:query` Reporting API), `pageToken` ставится
    /// в тело, иначе — в query. Прежнее значение заменяется.
    pub fn next_page(&self, page_token: &str) -> Self {
        let mut next = self.clone();
        if let RequestBody::Json(Value::Object(body)) = &mut next.body {
            body.insert(PAGE_TOKEN.to_owned(), Value::String(page_token.to_owned()));
        } else {
            next.query.retain(|(key, _)| key != PAGE_TOKEN);
            next.query
                .push((PAGE_TOKEN.to_owned(), page_token.to_owned()));
        }
        next
    }
}

/// Значения параметра query из аргумента инструмента (JSON).
///
/// Строки передаются как есть, числа и логические значения — текстом, массивы — отдельными
/// значениями (повторяющиеся параметры discovery, `repeated: true`). `null` — параметра нет.
/// Объекты и вложенные массивы — ошибка.
pub fn query_values(name: &str, value: &Value) -> Result<Vec<String>, ApiError> {
    let scalar = |item: &Value| match item {
        Value::String(s) => Some(s.clone()),
        Value::Number(n) => Some(n.to_string()),
        Value::Bool(b) => Some(b.to_string()),
        _ => None,
    };
    match value {
        Value::Null => Ok(Vec::new()),
        Value::Array(items) => items
            .iter()
            .map(|item| {
                scalar(item).ok_or_else(|| {
                    ApiError::InvalidRequest(format!(
                        "query parameter `{name}`: array items must be strings, numbers or booleans"
                    ))
                })
            })
            .collect(),
        other => scalar(other).map(|v| vec![v]).ok_or_else(|| {
            ApiError::InvalidRequest(format!(
                "query parameter `{name}` must be a string, number, boolean or array"
            ))
        }),
    }
}

/// Тело ответа.
#[derive(Debug, Clone, PartialEq)]
pub enum ResponseBody {
    Empty,
    Json(Value),
    /// Текстовый ответ, который не разобрался как JSON (секреты по виду вырезаны).
    Text(String),
    /// Двоичное содержимое без `save_to`: вызывающий сам решает, сохранить его или описать
    /// агенту. Не больше лимита размера ответа.
    Binary {
        bytes: Vec<u8>,
        content_type: Option<String>,
    },
    SavedToFile {
        path: PathBuf,
        bytes: u64,
        content_type: Option<String>,
    },
}

/// Успешный ответ API (статус 2xx).
#[derive(Debug, Clone, PartialEq)]
pub struct ApiResponse {
    pub status: u16,
    pub body: ResponseBody,
    /// `nextPageToken` из JSON-ответа: следующая страница — [`ApiRequest::next_page`].
    pub next_page_token: Option<String>,
}

/// Ответ API Google со статусом не 2xx.
///
/// Ошибка Google `{"error": {"code", "message", "status", "errors", "details"}}` разобрана в
/// поля, исходный текст (обрезанный до [`ERROR_TEXT_LIMIT`]) — в `body`. Токены и секреты
/// по виду из текстов вырезаны.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct HttpError {
    pub status: u16,
    /// `error.message`.
    pub message: Option<String>,
    /// `error.status` (канонический код gRPC): `PERMISSION_DENIED`, `NOT_FOUND`, ...
    pub error_status: Option<String>,
    /// Машинные причины: `error.errors[].reason` и `reason` из `ErrorInfo` в `details`
    /// (`SERVICE_DISABLED`, `rateLimitExceeded`, ...).
    pub reasons: Vec<String>,
    /// Подробности из `details` в виде текста: нарушения полей (`BadRequest`), квот
    /// (`QuotaFailure`), условий (`PreconditionFailure`), ссылки помощи (`Help`).
    pub details: Vec<String>,
    /// Начало тела ответа, если разобрать ошибку Google не удалось.
    pub body: String,
    /// Через сколько секунд можно повторить запрос (`Retry-After`), если сервер сообщил.
    pub retry_after: Option<u64>,
}

impl HttpError {
    /// Запрос отклонён из-за частоты запросов или квоты: 429, `RESOURCE_EXHAUSTED` или
    /// причина вида `rateLimitExceeded`.
    pub fn is_rate_limited(&self) -> bool {
        self.status == 429
            || self.error_status.as_deref() == Some("RESOURCE_EXHAUSTED")
            || self
                .reasons
                .iter()
                .any(|reason| RATE_LIMIT_REASONS.contains(&reason.as_str()))
    }

    /// Есть ли причина `reason` (`SERVICE_DISABLED`, `insufficientPermissions`, ...).
    pub fn has_reason(&self, reason: &str) -> bool {
        self.reasons.iter().any(|r| r == reason)
    }
}

impl fmt::Display for HttpError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Google API returned HTTP {}", self.status)?;
        if let Some(reason) = StatusCode::from_u16(self.status)
            .ok()
            .and_then(|s| s.canonical_reason())
        {
            write!(f, " {reason}")?;
        }
        let mut parts: Vec<String> = Vec::new();
        if let Some(status) = &self.error_status {
            parts.push(status.clone());
        }
        if let Some(message) = &self.message {
            parts.push(message.clone());
        }
        if !parts.is_empty() {
            write!(f, ": {}", parts.join(": "))?;
        } else if !self.body.trim().is_empty() {
            write!(f, ": {}", self.body.trim())?;
        }
        let reasons: Vec<&str> = self
            .reasons
            .iter()
            .map(String::as_str)
            .filter(|reason| self.error_status.as_deref() != Some(*reason))
            .collect();
        if !reasons.is_empty() {
            write!(f, " (reason: {})", reasons.join(", "))?;
        }
        if !self.details.is_empty() {
            write!(f, ". {}", self.details.join("; "))?;
        }
        if let Some(secs) = self.retry_after {
            write!(f, " (retry after {secs} s)")?;
        }
        Ok(())
    }
}

/// Ошибки запроса. Тексты на английском (их видит агент) и не содержат ни ключа, ни токена.
#[derive(Debug, thiserror::Error)]
pub enum ApiError {
    #[error("invalid API path: {0}")]
    InvalidPath(String),
    #[error("missing path parameter `{0}`")]
    MissingPathParam(String),
    /// Сервиса нет в [`ServiceHosts`] клиента.
    #[error("unknown Google API service `{0}`")]
    UnknownService(String),
    /// Некорректные аргументы запроса, не связанные с путём (query, `save_to`).
    #[error("invalid request: {0}")]
    InvalidRequest(String),
    /// Некорректная конфигурация клиента (хосты сервисов, таймауты).
    #[error("invalid Google API client configuration: {0}")]
    InvalidConfig(String),
    /// У клиента нет учётных данных (см. [`ClientConfig::tokens`]); запрос не отправлялся.
    #[error("no Google service account credentials are configured for this request")]
    MissingCredentials,
    /// Не удалось получить access token; запрос не отправлялся.
    #[error("{0}")]
    Token(#[from] TokenError),
    /// API ответил статусом не 2xx.
    #[error("{0}")]
    Http(Box<HttpError>),
    /// Тело ответа больше лимита; ответ не возвращается.
    #[error(
        "the Google API response is larger than {limit} bytes; narrow the request (fields, \
         pageSize, filters) or save the response to a file (save_to)"
    )]
    ResponseTooLarge { limit: usize },
    /// Сеть, TLS, таймаут.
    #[error("could not reach the Google API: {0}")]
    Transport(String),
    #[error("local file error: {0}")]
    Io(String),
    /// Локальный файл для `save_to` подменили после проверки пути: путь перестал быть
    /// каноническим или указывает на другой файл. Ответ в него не записан.
    #[error("local file `{0}` was replaced after its path was checked")]
    LocalFileChanged(String),
}

impl ApiError {
    /// HTTP-статус ответа API, если ошибка пришла от API.
    pub fn status(&self) -> Option<u16> {
        match self {
            Self::Http(e) => Some(e.status),
            _ => None,
        }
    }

    /// Ошибка API, если она пришла от API.
    pub fn http(&self) -> Option<&HttpError> {
        match self {
            Self::Http(e) => Some(e),
            _ => None,
        }
    }
}

/// Клиент API Google Play.
#[derive(Clone)]
pub struct ApiClient {
    config: ClientConfig,
    http: reqwest::Client,
}

impl fmt::Debug for ApiClient {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ApiClient")
            .field("config", &self.config)
            .finish_non_exhaustive()
    }
}

impl ApiClient {
    pub fn new(config: ClientConfig) -> Result<Self, ApiError> {
        // Редиректы разрешены только в пределах origin исходного запроса. Внешние редиректы
        // не выполняются: так токен и тело запроса не уходят на чужой хост, а клиент не
        // превращается в прокси. reqwest и сам убирает `Authorization` при смене хоста, но
        // мы не полагаемся только на это. Остановленный редирект возвращается как ответ 3xx
        // и превращается в `ApiError::Http`.
        let policy = redirect::Policy::custom(|attempt| {
            let same_origin = attempt
                .previous()
                .first()
                .is_some_and(|first| first.origin() == attempt.url().origin());
            if attempt.previous().len() >= MAX_REDIRECTS {
                attempt.error("too many redirects")
            } else if same_origin {
                attempt.follow()
            } else {
                attempt.stop()
            }
        });

        let http = reqwest::Client::builder()
            .user_agent(USER_AGENT)
            .timeout(config.timeout)
            .connect_timeout(CONNECT_TIMEOUT.min(config.timeout))
            .redirect(policy)
            .build()
            .map_err(|e| ApiError::InvalidConfig(describe_client_error(&e)))?;

        Ok(Self { config, http })
    }

    pub fn config(&self) -> &ClientConfig {
        &self.config
    }

    /// Копия клиента с другим источником токенов для всех сервисов: HTTP-клиент (пул
    /// соединений, таймауты, политика редиректов) общий. HTTP-режим сервера так подставляет
    /// access token, который прислал клиент MCP, на время одного запроса. Источники
    /// отдельных сервисов ([`ClientConfig::service_tokens`]) убираются: запрос клиента не
    /// должен уйти с учётными данными сервера ни в один сервис.
    pub fn with_tokens(&self, tokens: Arc<dyn TokenSource>) -> Self {
        let mut config = self.config.clone();
        config.service_tokens.clear();
        config.tokens = Some(tokens);
        Self {
            config,
            http: self.http.clone(),
        }
    }

    /// Заменяет токены клиента (текущий и недавние) и секреты по виду в тексте на `***`.
    /// Защита в глубину для текстов, которые уходят агенту: токен не должен попасть в
    /// ответ, даже если API его отразил.
    pub fn scrub_token(&self, text: String) -> String {
        self.redact(text)
    }

    /// Выполняет запрос. Не-2xx ответы возвращаются как [`ApiError::Http`].
    pub async fn execute(&self, request: ApiRequest) -> Result<ApiResponse, ApiError> {
        self.execute_with_limit(request, self.config.max_response_bytes)
            .await
    }

    /// Как [`Self::execute`], но тело ответа читается до `max_response_bytes` вместо лимита
    /// из конфигурации (ответ обрабатывается перед возвратом агенту, например фильтром).
    pub async fn execute_with_limit(
        &self,
        request: ApiRequest,
        max_response_bytes: usize,
    ) -> Result<ApiResponse, ApiError> {
        let Some(tokens) = self.config.tokens_for(&request.service) else {
            return Err(ApiError::MissingCredentials);
        };
        let url = self.build_url(&request.service, &request.path, &request.query)?;
        if let Some(save_to) = &request.save_to {
            check_save_to(save_to).await?;
        }
        let accept = HeaderValue::from_static(ACCEPT_JSON);
        let body = match &request.body {
            RequestBody::Json(value) => Some(normalize_json_body(value.clone())),
            _ => None,
        };
        let media_type = match &request.body {
            RequestBody::Bytes { content_type, .. } => {
                Some(HeaderValue::from_str(content_type).map_err(|_| {
                    ApiError::InvalidRequest("invalid content type of the upload".into())
                })?)
            }
            _ => None,
        };

        tracing::debug!(
            service = %request.service,
            method = request.method.as_str(),
            path = %request.path,
            "Google API request"
        );

        let retry = self.config.retry;
        let mut attempt: u32 = 0;
        let mut token_renewed = false;
        let response = loop {
            // Токен берётся перед каждой попыткой: после долгой паузы на повтор он мог
            // подойти к концу срока, тогда источник получит новый.
            let token = tokens.token().await?;
            let mut builder = self
                .http
                .request(request.method.to_reqwest(), url.clone())
                .header(header::AUTHORIZATION, authorization(&token)?)
                .header(header::ACCEPT, accept.clone());
            match &request.body {
                RequestBody::Empty => {}
                RequestBody::Json(_) => {
                    if let Some(body) = &body {
                        builder = builder.json(body);
                    }
                }
                RequestBody::Bytes { bytes, .. } => {
                    if let Some(media_type) = &media_type {
                        builder = builder.header(header::CONTENT_TYPE, media_type.clone());
                    }
                    builder = builder.body(bytes.clone());
                }
            }
            let response = builder
                .send()
                .await
                .map_err(|e| ApiError::Transport(describe_reqwest_error(&e)))?;
            let status = response.status();
            if status.is_success() {
                break response;
            }

            // 401: токен истёк раньше срока или отозван. Запрос отклонён до выполнения,
            // поэтому один повтор с новым токеном безопасен для любого метода.
            if status == StatusCode::UNAUTHORIZED && !token_renewed {
                token_renewed = true;
                drop(response);
                tokens.invalidate(&token).await;
                tracing::debug!("Google API returned 401, retrying with a new access token");
                continue;
            }

            let retry_after = parse_retry_after(response.headers());
            let error = self.http_error(status, retry_after, response).await;
            if should_retry(&error, request.idempotent) && attempt < retry.max_retries {
                let delay = retry_after.unwrap_or_else(|| backoff(retry.default_delay, attempt));
                if delay <= retry.max_delay {
                    attempt += 1;
                    tracing::debug!(
                        status = status.as_u16(),
                        attempt,
                        delay_ms = delay.as_millis() as u64,
                        "retrying Google API request"
                    );
                    tokio::time::sleep(delay).await;
                    continue;
                }
            }
            return Err(ApiError::Http(Box::new(error)));
        };

        let status = response.status();
        let body = match &request.save_to {
            Some(path) => {
                let content_type = content_type(&response);
                let bytes = save_to_file(response, path).await?;
                ResponseBody::SavedToFile {
                    path: path.clone(),
                    bytes,
                    content_type,
                }
            }
            None => self.read_body(response, max_response_bytes).await?,
        };
        let next_page_token = match &body {
            ResponseBody::Json(value) => next_page_token(value),
            _ => None,
        };
        Ok(ApiResponse {
            status: status.as_u16(),
            body,
            next_page_token,
        })
    }

    /// Собирает URL: корень сервиса + проверенный относительный путь + query.
    fn build_url(
        &self,
        service: &str,
        path: &str,
        query: &[(String, String)],
    ) -> Result<url::Url, ApiError> {
        let Some(base) = self.config.services.get(service) else {
            return Err(ApiError::UnknownService(service.to_owned()));
        };
        validate_relative_path(path)?;
        for (key, _) in query {
            if key.is_empty() {
                return Err(ApiError::InvalidRequest(
                    "empty query parameter name".into(),
                ));
            }
        }

        let mut url = base.clone();
        let prefix = url.path().trim_end_matches('/').to_string();
        // Путь уже состоит только из pchar и `%XX`, поэтому set_path его не меняет.
        url.set_path(&format!("{prefix}{path}"));
        url.set_fragment(None);
        if query.is_empty() {
            url.set_query(None);
        } else {
            let encoded: Vec<String> = query
                .iter()
                .map(|(key, value)| {
                    format!(
                        "{}={}",
                        utf8_percent_encode(key, QUERY_COMPONENT),
                        utf8_percent_encode(value, QUERY_COMPONENT)
                    )
                })
                .collect();
            url.set_query(Some(&encoded.join("&")));
        }

        // Повторная проверка: итоговый адрес обязан остаться в origin сервиса.
        if url.origin() != base.origin() {
            return Err(ApiError::InvalidPath(format!(
                "the path leads outside the Google API host: `{}`",
                shorten(path)
            )));
        }
        Ok(url)
    }

    async fn http_error(
        &self,
        status: StatusCode,
        retry_after: Option<Duration>,
        mut response: reqwest::Response,
    ) -> HttpError {
        let mut error = HttpError {
            status: status.as_u16(),
            retry_after: retry_after.map(|d| d.as_secs()),
            ..HttpError::default()
        };
        if status.is_redirection() {
            // Location не возвращаем: там может быть подписанная ссылка на внешнее хранилище.
            error.body = "a redirect to another host was not followed".to_string();
            return error;
        }
        match read_limited(&mut response, ERROR_BODY_LIMIT).await {
            Ok((bytes, truncated)) => {
                if !truncated && let Ok(value) = serde_json::from_slice::<Value>(&bytes) {
                    parse_google_error(&value, &mut error);
                    error.message = error.message.map(|m| self.redact_text(m));
                    error.details = error
                        .details
                        .into_iter()
                        .map(|d| self.redact_text(d))
                        .collect();
                    error.reasons = error
                        .reasons
                        .into_iter()
                        .map(|r| self.redact_text(r))
                        .collect();
                }
                if error.message.is_none() {
                    let mut text = lossy_prefix(&bytes).trim().to_string();
                    if truncated {
                        text.push_str(" …(truncated)");
                    }
                    if text.is_empty() {
                        text = status
                            .canonical_reason()
                            .unwrap_or("empty response")
                            .to_string();
                    }
                    error.body = self.redact_text(text);
                }
            }
            Err(e) => error.body = format!("could not read the error body: {e}"),
        }
        error
    }

    async fn read_body(
        &self,
        mut response: reqwest::Response,
        limit: usize,
    ) -> Result<ResponseBody, ApiError> {
        let content_type = content_type(&response);
        if response
            .content_length()
            .is_some_and(|len| len > limit as u64)
        {
            return Err(ApiError::ResponseTooLarge { limit });
        }

        let (bytes, truncated) = read_limited(&mut response, limit).await?;
        if truncated {
            return Err(ApiError::ResponseTooLarge { limit });
        }
        if bytes.is_empty() {
            return Ok(ResponseBody::Empty);
        }
        let declared_binary = content_type.as_deref().is_some_and(is_binary_content_type);
        if declared_binary || looks_binary(&bytes) {
            return Ok(ResponseBody::Binary {
                bytes,
                content_type,
            });
        }

        let json_allowed = content_type
            .as_deref()
            .is_none_or(|ct| is_json_content_type(ct) || ct.starts_with("text/plain"));
        if json_allowed && let Ok(value) = serde_json::from_slice::<Value>(&bytes) {
            return Ok(ResponseBody::Json(value));
        }
        Ok(ResponseBody::Text(self.redact(lossy_prefix(&bytes))))
    }

    /// Текст ошибки: без секретов и не длиннее [`ERROR_TEXT_LIMIT`].
    fn redact_text(&self, text: String) -> String {
        truncate(&self.redact(text), ERROR_TEXT_LIMIT)
    }

    /// Защита в глубину: если сервер вдруг отразил токен в тексте, вырезаем его. Токены
    /// всех источников (общего и сервисов): текст одного сервиса мог отразить любой.
    fn redact(&self, mut text: String) -> String {
        let sources = self
            .config
            .tokens
            .iter()
            .chain(self.config.service_tokens.values());
        for tokens in sources {
            for token in tokens.known_tokens() {
                let token = token.expose();
                if !token.is_empty() && text.contains(token) {
                    text = text.replace(token, "***");
                }
            }
        }
        crate::scrub::scrub_secrets(&text)
    }
}

/// `nextPageToken` из JSON-ответа (непустая строка).
pub fn next_page_token(body: &Value) -> Option<String> {
    body.get(NEXT_PAGE_TOKEN)
        .and_then(Value::as_str)
        .filter(|token| !token.is_empty())
        .map(str::to_owned)
}

/// Повторять ли запрос после ошибки.
///
/// Частота и квота (429, `RESOURCE_EXHAUSTED`, `rateLimitExceeded`) означают, что запрос
/// отклонён до выполнения, поэтому повторяются для любого метода. 5xx — ошибка сервера,
/// после которой изменение могло и примениться: повторяются только идемпотентные запросы.
fn should_retry(error: &HttpError, idempotent: bool) -> bool {
    error.is_rate_limited() || (matches!(error.status, 500 | 502 | 503 | 504) && idempotent)
}

/// Заголовок `Authorization: Bearer <token>`, помеченный как sensitive.
fn authorization(token: &AccessToken) -> Result<HeaderValue, ApiError> {
    let mut value = HeaderValue::from_str(&format!("Bearer {}", token.expose())).map_err(|_| {
        ApiError::Token(TokenError::InvalidResponse(
            "the access token is not a valid header value".into(),
        ))
    })?;
    value.set_sensitive(true);
    Ok(value)
}

/// Разбирает ошибку Google: `error.code`, `message`, `status`, `errors[].reason` и
/// `details` (`ErrorInfo`, `BadRequest`, `QuotaFailure`, `PreconditionFailure`, `Help`).
fn parse_google_error(value: &Value, error: &mut HttpError) {
    let text = |item: &Value, key: &str| {
        item.get(key)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
    };
    let Some(body) = value.get("error") else {
        return;
    };
    // OAuth-ошибки (`{"error": "invalid_token", "error_description": ...}`) — строкой.
    if let Some(code) = body.as_str() {
        error.reasons.push(code.to_owned());
        error.message = text(value, "error_description").or_else(|| Some(code.to_owned()));
        return;
    }
    error.message = text(body, "message");
    error.error_status = text(body, "status");
    let mut push_reason = |reason: String| {
        if !error.reasons.contains(&reason) {
            error.reasons.push(reason);
        }
    };
    for item in body
        .get("errors")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        if let Some(reason) = text(item, "reason") {
            push_reason(reason);
        }
    }
    let mut details = Vec::new();
    for detail in body
        .get("details")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        let kind = detail
            .get("@type")
            .and_then(Value::as_str)
            .and_then(|t| t.rsplit('.').next())
            .unwrap_or("");
        match kind {
            "ErrorInfo" => {
                if let Some(reason) = text(detail, "reason") {
                    push_reason(reason);
                }
            }
            "BadRequest" => {
                for violation in array(detail, "fieldViolations") {
                    match (text(violation, "field"), text(violation, "description")) {
                        (Some(field), Some(description)) => {
                            details.push(format!("field `{field}`: {description}"));
                        }
                        (Some(field), None) => details.push(format!("field `{field}` is invalid")),
                        (None, Some(description)) => details.push(description),
                        (None, None) => {}
                    }
                }
            }
            "QuotaFailure" | "PreconditionFailure" => {
                for violation in array(detail, "violations") {
                    let subject = text(violation, "subject").or_else(|| text(violation, "type"));
                    match (subject, text(violation, "description")) {
                        (Some(subject), Some(description)) => {
                            details.push(format!("{subject}: {description}"));
                        }
                        (None, Some(description)) => details.push(description),
                        (Some(subject), None) => details.push(subject),
                        (None, None) => {}
                    }
                }
            }
            "Help" => {
                for link in array(detail, "links") {
                    if let Some(url) = text(link, "url") {
                        match text(link, "description") {
                            Some(description) => details.push(format!("{description}: {url}")),
                            None => details.push(format!("see {url}")),
                        }
                    }
                }
            }
            "LocalizedMessage" => {
                if let Some(message) = text(detail, "message")
                    && error.message.as_deref() != Some(message.as_str())
                {
                    details.push(message);
                }
            }
            _ => {}
        }
    }
    error.details = details;
}

fn array<'a>(value: &'a Value, key: &str) -> impl Iterator<Item = &'a Value> {
    value
        .get(key)
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
}

fn check_base_url(base: &url::Url) -> Result<(), ApiError> {
    if base.cannot_be_a_base() || base.host().is_none() {
        return Err(ApiError::InvalidConfig(format!(
            "`{base}` is not an HTTP API address"
        )));
    }
    if !base.username().is_empty() || base.password().is_some() {
        return Err(ApiError::InvalidConfig(
            "the address must not contain a user name or password".into(),
        ));
    }
    if base.query().is_some() || base.fragment().is_some() {
        return Err(ApiError::InvalidConfig(
            "the address must not contain a query or fragment".into(),
        ));
    }
    if is_loopback(base) && matches!(base.scheme(), "http" | "https") {
        return Ok(());
    }
    let google = base.host_str().is_some_and(|host| {
        let host = host.to_ascii_lowercase();
        host == GOOGLE_API_DOMAIN || host.ends_with(&format!(".{GOOGLE_API_DOMAIN}"))
    });
    match base.scheme() {
        // Без TLS токен ушёл бы открытым текстом, поэтому http — только для локальных адресов.
        "https" if google => Ok(()),
        "https" => Err(ApiError::InvalidConfig(format!(
            "only {GOOGLE_API_DOMAIN} hosts are allowed"
        ))),
        "http" => Err(ApiError::InvalidConfig(
            "http is allowed only for localhost; use https".into(),
        )),
        other => Err(ApiError::InvalidConfig(format!(
            "scheme `{other}` is not supported"
        ))),
    }
}

pub(crate) fn is_loopback(url: &url::Url) -> bool {
    match url.host() {
        Some(url::Host::Domain(domain)) => domain.eq_ignore_ascii_case("localhost"),
        Some(url::Host::Ipv4(ip)) => ip.is_loopback(),
        Some(url::Host::Ipv6(ip)) => ip.is_loopback(),
        None => false,
    }
}

/// Пауза без `Retry-After`: `default_delay * 2^attempt`.
fn backoff(default_delay: Duration, attempt: u32) -> Duration {
    default_delay.saturating_mul(1u32 << attempt.min(16))
}

/// `Retry-After` в секундах. Формат HTTP-date не поддерживается: тогда пауза по умолчанию.
fn parse_retry_after(headers: &HeaderMap) -> Option<Duration> {
    headers
        .get("retry-after")
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .and_then(|v| v.parse::<u64>().ok())
        .map(Duration::from_secs)
}

pub(crate) fn content_type(response: &reqwest::Response) -> Option<String> {
    response
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .map(|v| v.trim().to_ascii_lowercase())
}

/// Регрессия: строка с JSON-объектом или массивом отправляется как объект,
/// а не как JSON-строка с экранированным JSON внутри.
fn normalize_json_body(value: Value) -> Value {
    if let Value::String(text) = &value {
        let trimmed = text.trim_start();
        if trimmed.starts_with('{') || trimmed.starts_with('[') {
            match serde_json::from_str::<Value>(text) {
                Ok(parsed) if parsed.is_object() || parsed.is_array() => return parsed,
                _ => {}
            }
        }
    }
    value
}

/// Проверяет `save_to` до отправки запроса, чтобы не выполнять запрос впустую.
pub(crate) async fn check_save_to(path: &Path) -> Result<(), ApiError> {
    if !path.is_absolute() {
        return Err(ApiError::InvalidRequest(format!(
            "save_to must be an absolute path: `{}`",
            path.display()
        )));
    }
    let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) else {
        return Err(ApiError::InvalidRequest(format!(
            "save_to must point to a file: `{}`",
            path.display()
        )));
    };
    match tokio::fs::metadata(parent).await {
        Ok(meta) if meta.is_dir() => {}
        _ => {
            return Err(ApiError::InvalidRequest(format!(
                "the directory for save_to does not exist: `{}`",
                parent.display()
            )));
        }
    }
    // Каталог — канонический путь (так его передаёт ядро после проверки разрешённых
    // каталогов): после создания файла это сверяется ещё раз (см. `save_to_file`).
    if tokio::fs::canonicalize(parent).await.ok().as_deref() != Some(parent) {
        return Err(ApiError::InvalidRequest(format!(
            "the save_to directory must be a canonical path without symbolic links and `..`: `{}`",
            parent.display()
        )));
    }
    if tokio::fs::symlink_metadata(path).await.is_ok() {
        return Err(ApiError::InvalidRequest(format!(
            "the file already exists and is not overwritten: `{}`",
            path.display()
        )));
    }
    Ok(())
}

/// Путь `path` канонический и сейчас указывает на тот же файл, что `opened` (метаданные
/// открытого дескриптора).
async fn ensure_same_file(path: &Path, opened: &std::fs::Metadata) -> Result<(), ApiError> {
    let changed = || ApiError::LocalFileChanged(path.display().to_string());
    let canonical = tokio::fs::canonicalize(path).await.map_err(|_| changed())?;
    if canonical != path {
        return Err(changed());
    }
    let current = tokio::fs::symlink_metadata(path)
        .await
        .map_err(|_| changed())?;
    if current.file_type().is_symlink() || !same_file(&current, opened) {
        return Err(changed());
    }
    Ok(())
}

/// Один и тот же файл: устройство и inode.
#[cfg(unix)]
fn same_file(a: &std::fs::Metadata, b: &std::fs::Metadata) -> bool {
    use std::os::unix::fs::MetadataExt;
    a.dev() == b.dev() && a.ino() == b.ino()
}

/// Без inode (Windows) сравниваются тип, размер и время изменения: подмену на другой файл
/// это обнаруживает в большинстве случаев, а символическую ссылку отсекает проверка
/// канонического пути.
#[cfg(not(unix))]
fn same_file(a: &std::fs::Metadata, b: &std::fs::Metadata) -> bool {
    a.is_file() == b.is_file() && a.len() == b.len() && a.modified().ok() == b.modified().ok()
}

pub(crate) async fn save_to_file(
    mut response: reqwest::Response,
    path: &Path,
) -> Result<u64, ApiError> {
    // create_new: не перезаписываем существующий файл и не идём по симлинку,
    // даже если он появился после check_save_to.
    let mut file = tokio::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
        .await
        .map_err(|e| io_error("could not create the file", path, &e))?;
    // Каталог могли подменить символической ссылкой между проверкой и созданием файла:
    // тогда файл создан не там, где проверяли. Ничего в него не пишем и не удаляем по пути
    // (путь теперь ведёт в другое место); пустой файл остаётся, данные — нет.
    let created = file
        .metadata()
        .await
        .map_err(|e| io_error("could not read the file metadata", path, &e))?;
    ensure_same_file(path, &created).await?;

    let result = async {
        let mut written: u64 = 0;
        while let Some(chunk) = response
            .chunk()
            .await
            .map_err(|e| ApiError::Transport(describe_reqwest_error(&e)))?
        {
            file.write_all(&chunk)
                .await
                .map_err(|e| io_error("could not write the file", path, &e))?;
            written += chunk.len() as u64;
        }
        file.flush()
            .await
            .map_err(|e| io_error("could not write the file", path, &e))?;
        Ok(written)
    }
    .await;

    if result.is_err() {
        drop(file);
        // Частично записанный файл бесполезен и вводит в заблуждение — удаляем.
        let _ = tokio::fs::remove_file(path).await;
    }
    result
}

/// Читает тело не больше `limit` байт. Возвращает прочитанное и признак обрезки.
pub(crate) async fn read_limited(
    response: &mut reqwest::Response,
    limit: usize,
) -> Result<(Vec<u8>, bool), ApiError> {
    let mut buf = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|e| ApiError::Transport(describe_reqwest_error(&e)))?
    {
        let room = limit.saturating_sub(buf.len());
        if chunk.len() > room {
            buf.extend_from_slice(&chunk[..room]);
            // Остаток не дочитываем: соединение закроется при drop ответа.
            return Ok((buf, true));
        }
        buf.extend_from_slice(&chunk);
    }
    Ok((buf, false))
}

/// UTF-8 текст из байтов; незавершённый символ в конце (после обрезки) отбрасывается.
pub(crate) fn lossy_prefix(bytes: &[u8]) -> String {
    let end = match std::str::from_utf8(bytes) {
        Ok(_) => bytes.len(),
        Err(e) if e.error_len().is_none() => e.valid_up_to(),
        Err(_) => bytes.len(),
    };
    String::from_utf8_lossy(&bytes[..end]).into_owned()
}

fn is_json_content_type(ct: &str) -> bool {
    let essence = ct.split(';').next().unwrap_or("").trim();
    essence == "application/json" || essence.ends_with("+json")
}

fn is_text_content_type(ct: &str) -> bool {
    let essence = ct.split(';').next().unwrap_or("").trim();
    essence.starts_with("text/")
        || is_json_content_type(essence)
        || essence.ends_with("+xml")
        || matches!(
            essence,
            "application/xml"
                | "application/javascript"
                | "application/x-www-form-urlencoded"
                | "application/yaml"
                | "application/x-yaml"
                | "application/toml"
                | "application/x-ndjson"
        )
}

fn is_binary_content_type(ct: &str) -> bool {
    !ct.is_empty() && !is_text_content_type(ct)
}

/// Эвристика для ответов без явного двоичного типа: NUL или невалидный UTF-8.
fn looks_binary(bytes: &[u8]) -> bool {
    bytes.contains(&0) || std::str::from_utf8(bytes).is_err()
}

fn io_error(action: &str, path: &Path, err: &std::io::Error) -> ApiError {
    ApiError::Io(format!("{action} `{}`: {err}", path.display()))
}

/// Описание ошибки создания HTTPS-клиента. Без корневых сертификатов системы (чистые
/// образы Debian slim) rustls-native-certs не создаёт клиент: подсказываем, что поставить.
pub(crate) fn describe_client_error(err: &reqwest::Error) -> String {
    let mut text = format!(
        "cannot create the HTTPS client: {}",
        describe_reqwest_error(err)
    );
    if text.contains("CA certificates") {
        text.push_str(
            ". Install the system root certificates (the ca-certificates package) and try again",
        );
    }
    text
}

/// Безопасное описание ошибки reqwest: без URL (там может быть query) и с причинами.
pub(crate) fn describe_reqwest_error(err: &reqwest::Error) -> String {
    let kind = if err.is_timeout() {
        "timed out"
    } else if err.is_connect() {
        "could not connect"
    } else if err.is_redirect() {
        "redirect error"
    } else if err.is_body() || err.is_decode() {
        "could not read the response body"
    } else if err.is_builder() {
        "invalid request"
    } else {
        "request failed"
    };
    let mut text = kind.to_string();
    let mut source = std::error::Error::source(err);
    while let Some(cause) = source {
        text.push_str(": ");
        text.push_str(&cause.to_string());
        source = cause.source();
    }
    text
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[cfg(unix)]
    #[tokio::test]
    async fn save_to_rejects_symlinked_directories_and_existing_files() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().canonicalize().unwrap();
        let outside = base.join("outside");
        std::fs::create_dir(&outside).unwrap();
        let inside = base.join("inside");
        std::fs::create_dir(&inside).unwrap();

        let dir_link = inside.join("out");
        std::os::unix::fs::symlink(&outside, &dir_link).unwrap();
        let err = check_save_to(&dir_link.join("new.bin")).await.unwrap_err();
        assert!(matches!(err, ApiError::InvalidRequest(_)), "{err:?}");

        std::fs::write(inside.join("exists.bin"), "x").unwrap();
        let err = check_save_to(&inside.join("exists.bin")).await.unwrap_err();
        assert!(err.to_string().contains("already exists"), "{err}");
        let err = check_save_to(Path::new("relative.bin")).await.unwrap_err();
        assert!(err.to_string().contains("absolute"), "{err}");
        check_save_to(&inside.join("new.bin")).await.unwrap();

        // Каталог подменили ссылкой после проверки: файл создаётся по ссылке, но это
        // обнаруживается до записи данных.
        let target_dir = inside.join("target");
        std::fs::create_dir(&target_dir).unwrap();
        let target = target_dir.join("new.bin");
        check_save_to(&target).await.unwrap();
        std::fs::remove_dir(&target_dir).unwrap();
        std::os::unix::fs::symlink(&outside, &target_dir).unwrap();
        let file = tokio::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&target)
            .await
            .unwrap();
        let created = file.metadata().await.unwrap();
        let err = ensure_same_file(&target, &created).await.unwrap_err();
        assert!(matches!(err, ApiError::LocalFileChanged(_)), "{err:?}");
    }

    #[test]
    fn normalize_parses_json_strings() {
        assert_eq!(
            normalize_json_body(Value::String(r#"{"a":1}"#.into())),
            json!({"a": 1})
        );
        assert_eq!(
            normalize_json_body(Value::String(" [1,2]".into())),
            json!([1, 2])
        );
        assert_eq!(
            normalize_json_body(Value::String("plain".into())),
            Value::String("plain".into())
        );
    }

    #[test]
    fn query_value_rules() {
        assert_eq!(
            query_values("track", &json!(["alpha", "beta"])).unwrap(),
            ["alpha", "beta"]
        );
        assert_eq!(query_values("pageSize", &json!(10)).unwrap(), ["10"]);
        assert_eq!(query_values("x", &json!(true)).unwrap(), ["true"]);
        assert!(query_values("x", &Value::Null).unwrap().is_empty());
        assert!(query_values("x", &json!({"a": 1})).is_err());
        assert!(query_values("x", &json!([[1]])).is_err());
    }

    #[test]
    fn next_page_goes_to_query_or_body() {
        let get = ApiRequest::new(ANDROIDPUBLISHER, HttpMethod::Get, "/x")
            .with_query("pageToken", "old")
            .with_query("maxResults", "10");
        let next = get.next_page("NEXT");
        assert_eq!(
            next.query,
            [
                ("maxResults".to_owned(), "10".to_owned()),
                ("pageToken".to_owned(), "NEXT".to_owned())
            ]
        );
        let post = ApiRequest::new(PLAYDEVELOPERREPORTING, HttpMethod::Post, "/v1beta1/x:query")
            .with_json(json!({"pageSize": 10}));
        let next = post.next_page("NEXT");
        assert!(next.query.is_empty());
        let RequestBody::Json(body) = next.body else {
            panic!("expected JSON body");
        };
        assert_eq!(body, json!({"pageSize": 10, "pageToken": "NEXT"}));
        assert_eq!(
            next_page_token(&json!({"nextPageToken": "A"})),
            Some("A".into())
        );
        assert_eq!(next_page_token(&json!({"nextPageToken": ""})), None);
    }

    #[test]
    fn lossy_prefix_drops_cut_char() {
        let text = "ab\u{0436}";
        let bytes = text.as_bytes();
        assert_eq!(lossy_prefix(&bytes[..bytes.len() - 1]), "ab");
        assert_eq!(lossy_prefix(bytes), text);
    }

    #[test]
    fn content_type_classification() {
        assert!(is_json_content_type("application/json; charset=utf-8"));
        assert!(is_text_content_type("text/plain"));
        assert!(is_binary_content_type("application/octet-stream"));
        assert!(!is_binary_content_type("application/xml"));
    }

    #[test]
    fn base_url_rules() {
        let ok = |s: &str| check_base_url(&url::Url::parse(s).unwrap()).is_ok();
        for (_, root) in BUILTIN_SERVICES {
            assert!(ok(root), "{root}");
        }
        assert!(ok("https://androidpublisher.googleapis.com/prefix/"));
        assert!(ok("http://127.0.0.1:8080"));
        assert!(ok("http://localhost:8080/api"));
        assert!(ok("http://[::1]:8080"));
        assert!(!ok("http://androidpublisher.googleapis.com"));
        assert!(!ok("https://evil.example"));
        assert!(!ok("https://googleapis.com.evil.example"));
        assert!(!ok("https://evilgoogleapis.com"));
        assert!(!ok("https://user:pass@androidpublisher.googleapis.com"));
        assert!(!ok("https://androidpublisher.googleapis.com/?x=1"));
        assert!(!ok("ftp://androidpublisher.googleapis.com"));
        assert!(!ok("mailto:a@b"));
    }

    #[test]
    fn default_hosts_cover_builtin_services() {
        let hosts = ServiceHosts::defaults().unwrap();
        for (slug, root) in BUILTIN_SERVICES {
            assert_eq!(hosts.get(slug).unwrap().as_str(), *root);
        }
        assert!(hosts.get("unknown").is_none());
        let all = ServiceHosts::all_at("http://127.0.0.1:1").unwrap();
        assert_eq!(all.services().count(), hosts.services().count());
        assert!(
            ServiceHosts::empty()
                .with("x", "https://evil.example")
                .is_err()
        );
    }

    #[test]
    fn retry_rules() {
        let error = |status: u16| HttpError {
            status,
            ..HttpError::default()
        };
        assert!(should_retry(&error(429), false));
        assert!(should_retry(&error(503), true));
        assert!(should_retry(&error(502), true));
        assert!(!should_retry(&error(503), false));
        assert!(!should_retry(&error(501), true));
        assert!(!should_retry(&error(409), true));
        let quota = HttpError {
            status: 403,
            reasons: vec!["userRateLimitExceeded".into()],
            ..HttpError::default()
        };
        assert!(should_retry(&quota, false));
        let exhausted = HttpError {
            status: 403,
            error_status: Some("RESOURCE_EXHAUSTED".into()),
            ..HttpError::default()
        };
        assert!(should_retry(&exhausted, false));
        let denied = HttpError {
            status: 403,
            error_status: Some("PERMISSION_DENIED".into()),
            ..HttpError::default()
        };
        assert!(!should_retry(&denied, true));
    }

    #[test]
    fn google_error_parsing_and_text() {
        let mut error = HttpError {
            status: 403,
            ..HttpError::default()
        };
        parse_google_error(
            &json!({"error": {
                "code": 403,
                "message": "Google Play Developer Reporting API has not been used in project 1.",
                "status": "PERMISSION_DENIED",
                "errors": [{"message": "x", "domain": "usageLimits", "reason": "accessNotConfigured"}],
                "details": [
                    {"@type": "type.googleapis.com/google.rpc.ErrorInfo", "reason": "SERVICE_DISABLED",
                     "domain": "googleapis.com", "metadata": {"service": "playdeveloperreporting.googleapis.com"}},
                    {"@type": "type.googleapis.com/google.rpc.Help", "links": [
                        {"description": "Enable the API", "url": "https://console.developers.google.com/apis"}
                    ]},
                    {"@type": "type.googleapis.com/google.rpc.BadRequest", "fieldViolations": [
                        {"field": "pageSize", "description": "must be positive"}
                    ]}
                ]
            }}),
            &mut error,
        );
        assert_eq!(error.error_status.as_deref(), Some("PERMISSION_DENIED"));
        assert_eq!(error.reasons, ["accessNotConfigured", "SERVICE_DISABLED"]);
        assert!(error.has_reason("SERVICE_DISABLED"));
        let text = error.to_string();
        assert!(
            text.starts_with(
                "Google API returned HTTP 403 Forbidden: PERMISSION_DENIED: Google Play \
                 Developer Reporting API has not been used"
            ),
            "{text}"
        );
        assert!(
            text.contains("(reason: accessNotConfigured, SERVICE_DISABLED)"),
            "{text}"
        );
        assert!(
            text.contains("Enable the API: https://console.developers.google.com/apis"),
            "{text}"
        );
        assert!(
            text.contains("field `pageSize`: must be positive"),
            "{text}"
        );

        let mut oauth = HttpError {
            status: 401,
            ..HttpError::default()
        };
        parse_google_error(
            &json!({"error": "invalid_token", "error_description": "Invalid Credentials"}),
            &mut oauth,
        );
        assert_eq!(oauth.message.as_deref(), Some("Invalid Credentials"));
        assert_eq!(oauth.reasons, ["invalid_token"]);
    }

    #[test]
    fn backoff_doubles() {
        let base = Duration::from_millis(100);
        assert_eq!(backoff(base, 0), base);
        assert_eq!(backoff(base, 2), Duration::from_millis(400));
    }
}
