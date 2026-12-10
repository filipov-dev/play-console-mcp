//! Access token Google OAuth 2.0 для исполнителя запросов.
//!
//! Источник токенов — трейт [`TokenSource`]: исполнитель берёт у него токен перед каждой
//! попыткой, после ответа 401 просит сбросить отвергнутый ([`TokenSource::invalidate`]) и
//! вырезает известные токены из текстов ([`TokenSource::known_tokens`]).
//!
//! Кэш и замена заранее не зависят от способа получения токена: [`CachedTokens`] держит
//! токен в памяти и заменяет его, когда до истечения остаётся меньше [`REFRESH_MARGIN`];
//! параллельные запросы ждут одного обновления. Сам токен получает [`TokenFetcher`]:
//! - [`ServiceAccountFetcher`] — JSON-ключ сервисного аккаунта: JWT RS256 меняется на
//!   access token в `POST https://oauth2.googleapis.com/token`
//!   (`grant_type=urn:ietf:params:oauth:grant-type:jwt-bearer`);
//! - [`crate::gcloud::GcloudFetcher`] — gcloud impersonation: токен от имени сервисного
//!   аккаунта выдаёт `gcloud auth print-access-token`;
//! - [`crate::user_oauth::UserFetcher`] — свой OAuth-клиент пользователя: refresh token
//!   меняется на access token в том же `POST https://oauth2.googleapis.com/token`.
//!
//! Обмен формы на токен у сервера токенов Google — общий ([`post_token_form`]).
//!
//! [`StaticToken`] — заранее известный токен без обновления (тесты).
//!
//! Токены и подписанные JWT хранятся в [`Zeroizing`], их `Debug` и `Display` не раскрывают
//! значение, в тексты ошибок они не попадают. Время берётся из [`Clock`]: тесты подставляют
//! [`ManualClock`].

use std::fmt;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use rsa::signature::{SignatureEncoding, Signer};
use serde::{Deserialize, Serialize};
use zeroize::Zeroizing;

use crate::executor::{
    CONNECT_TIMEOUT, USER_AGENT, describe_client_error, describe_reqwest_error, is_loopback,
    read_limited,
};
use crate::key::{KeyError, ServiceAccountKey, TOKEN_URL};

/// Google Play Developer API (`androidpublisher`) и Play Games Services Configuration.
pub const SCOPE_ANDROIDPUBLISHER: &str = "https://www.googleapis.com/auth/androidpublisher";
/// Play Developer Reporting API.
pub const SCOPE_PLAYDEVELOPERREPORTING: &str =
    "https://www.googleapis.com/auth/playdeveloperreporting";
/// Play Games Services Management API.
pub const SCOPE_GAMES: &str = "https://www.googleapis.com/auth/games";
/// Чтение отчётов Play Console из облачного хранилища.
pub const SCOPE_DEVSTORAGE_READ_ONLY: &str = "https://www.googleapis.com/auth/devstorage.read_only";

/// Google Cloud целиком: Firebase App Distribution API других областей не принимает.
pub const SCOPE_CLOUD_PLATFORM: &str = "https://www.googleapis.com/auth/cloud-platform";

/// Регистрация package names и ключей подписи в Android Developer Console (проверка
/// разработчика Android для приложений вне Play).
pub const SCOPE_ANDROID_DEVELOPER_CONSOLE: &str =
    "https://www.googleapis.com/auth/androiddeveloperconsole";

/// Области, с которыми выпускается общий токен сервера: API Google Play и облачное
/// хранилище отчётов.
pub const SCOPES: &[&str] = &[
    SCOPE_ANDROIDPUBLISHER,
    SCOPE_PLAYDEVELOPERREPORTING,
    SCOPE_GAMES,
    SCOPE_DEVSTORAGE_READ_ONLY,
];

/// Сервисы, которым нужны области вне [`SCOPES`]: slug сервиса → области его токенов. Их
/// токены выпускает отдельный источник
/// ([`crate::executor::ClientConfig::service_tokens`]), поэтому токены API Google Play
/// широкой области `cloud-platform` не получают.
pub const SERVICE_SCOPES: &[(&str, &[&str])] = &[
    (
        crate::executor::FIREBASE_APP_DISTRIBUTION,
        &[SCOPE_CLOUD_PLATFORM],
    ),
    (
        crate::executor::ANDROID_DEVELOPER_CONSOLE,
        &[SCOPE_ANDROID_DEVELOPER_CONSOLE],
    ),
];

/// Сервисы, которые принимают только токен входа через OAuth-клиент пользователя: токены
/// сервисного аккаунта и gcloud impersonation Google отклоняет, поэтому источник для них
/// не строится вовсе (см. `credentials::service_token_sources`).
pub const USER_OAUTH_ONLY: &[&str] = &[crate::executor::ANDROID_DEVELOPER_CONSOLE];

/// `grant_type` обмена JWT на токен (RFC 7523).
pub const JWT_BEARER_GRANT: &str = "urn:ietf:params:oauth:grant-type:jwt-bearer";

/// Срок жизни JWT-утверждения и наибольший срок жизни токена, который мы принимаем:
/// Google выдаёт токен сервисного аккаунта не больше чем на час.
pub const MAX_TOKEN_LIFETIME: Duration = Duration::from_secs(3600);

/// Токен заменяется новым, когда до истечения остаётся меньше этого времени.
pub const REFRESH_MARGIN: Duration = Duration::from_secs(5 * 60);

/// Сколько прежних токенов помнить для вырезания из текстов.
const REMEMBERED_TOKENS: usize = 4;

/// Таймаут запроса токена.
const TOKEN_TIMEOUT: Duration = Duration::from_secs(30);

/// Предел тела ответа сервера токенов.
const TOKEN_RESPONSE_LIMIT: usize = 64 * 1024;

/// Предел длины описания ошибки сервера токенов в тексте ошибки.
const MAX_ERROR_DESCRIPTION: usize = 300;

/// Будущее, которое возвращают методы трейтов токенов (трейты должны оставаться
/// dyn-совместимыми: исполнитель хранит `Arc<dyn TokenSource>`).
pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Источник текущего времени.
pub trait Clock: Send + Sync + fmt::Debug {
    fn now(&self) -> SystemTime;
}

/// Системные часы.
#[derive(Debug, Default, Clone, Copy)]
pub struct SystemClock;

impl Clock for SystemClock {
    fn now(&self) -> SystemTime {
        SystemTime::now()
    }
}

/// Управляемые часы для тестов: время меняется только вызовами [`ManualClock::advance`]
/// и [`ManualClock::set`].
#[derive(Debug)]
pub struct ManualClock(Mutex<SystemTime>);

impl ManualClock {
    pub fn new(start: SystemTime) -> Self {
        Self(Mutex::new(start))
    }

    pub fn set(&self, time: SystemTime) {
        *lock(&self.0) = time;
    }

    pub fn advance(&self, by: Duration) {
        let mut now = lock(&self.0);
        *now += by;
    }
}

impl Clock for ManualClock {
    fn now(&self) -> SystemTime {
        *lock(&self.0)
    }
}

/// Блокировка без паники: под блокировками этого модуля нет кода, который паникует, поэтому
/// отравление не означает испорченных данных.
fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Access token. `Debug` и `Display` не раскрывают значение, память затирается при
/// освобождении.
#[derive(Clone, PartialEq, Eq)]
pub struct AccessToken(Zeroizing<String>);

impl AccessToken {
    pub fn new(value: impl Into<String>) -> Self {
        Self(Zeroizing::new(value.into()))
    }

    /// Значение токена. Использовать только для заголовка `Authorization`.
    pub fn expose(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for AccessToken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("AccessToken(***)")
    }
}

impl fmt::Display for AccessToken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("***")
    }
}

/// Ошибки получения токена. Тексты на английском и не содержат ни ключа, ни JWT, ни токена.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum TokenError {
    #[error("{0}")]
    Key(#[from] KeyError),
    /// Сервер токенов отказал: ключ отозван, удалён, сервисный аккаунт выключен, часы
    /// расходятся с Google и т. п.
    #[error("{}", describe_rejection(.status, .error, .description))]
    Rejected {
        status: u16,
        /// Код ошибки OAuth (`invalid_grant`, `unauthorized_client`, ...).
        error: String,
        /// `error_description`, обрезанное и без секретов.
        description: String,
    },
    /// Ответ сервера токенов не похож на ответ OAuth.
    #[error("the Google token endpoint returned an unexpected response: {0}")]
    InvalidResponse(String),
    /// Сеть, TLS, таймаут.
    #[error("could not reach the Google token endpoint: {0}")]
    Transport(String),
    /// Некорректная настройка источника токенов.
    #[error("invalid token source configuration: {0}")]
    Config(String),
    /// Внешний поставщик (например, CLI) не выдал токен.
    #[error("could not obtain an access token: {0}")]
    Provider(String),
}

fn describe_rejection(status: &u16, error: &str, description: &str) -> String {
    let mut text = format!("Google rejected the service account credentials (HTTP {status}");
    if !error.is_empty() {
        text.push_str(", ");
        text.push_str(error);
    }
    text.push(')');
    if !description.is_empty() {
        text.push_str(": ");
        text.push_str(description);
    }
    let hint = match error {
        "invalid_grant" => {
            " Check that the key has not been deleted in Google Cloud (IAM & Admin > Service \
             accounts > Keys), that the service account is enabled and that the system clock \
             is correct."
        }
        "unauthorized_client" | "access_denied" => {
            " Check that the service account is enabled and allowed to request these scopes."
        }
        _ => "",
    };
    text.push_str(hint);
    text
}

/// Новый токен от поставщика и его срок жизни.
#[derive(Debug, Clone)]
pub struct FetchedToken {
    pub token: AccessToken,
    pub expires_in: Duration,
}

/// Получение нового токена без кэша. Реализация — способ входа: ключ сервисного аккаунта,
/// gcloud impersonation, свой OAuth-клиент.
pub trait TokenFetcher: Send + Sync + fmt::Debug {
    fn fetch(&self) -> BoxFuture<'_, Result<FetchedToken, TokenError>>;
}

/// Источник токенов для исполнителя.
pub trait TokenSource: Send + Sync + fmt::Debug {
    /// Действующий токен: из памяти или новый.
    fn token(&self) -> BoxFuture<'_, Result<AccessToken, TokenError>>;

    /// API отверг токен (401): следующий [`Self::token`] должен получить новый. Если токен
    /// уже заменён (параллельный запрос успел обновить), ничего не делает.
    fn invalidate<'a>(&'a self, rejected: &'a AccessToken) -> BoxFuture<'a, ()>;

    /// Текущий и недавние прежние токены: исполнитель вырезает их из текстов ошибок и
    /// ответов на случай, если сервер отразил заголовок авторизации.
    fn known_tokens(&self) -> Vec<AccessToken>;
}

#[derive(Clone)]
struct Cached {
    token: AccessToken,
    obtained_at: SystemTime,
    expires_at: SystemTime,
}

/// Кэш токена в памяти поверх любого [`TokenFetcher`].
///
/// Токен заменяется, когда до истечения остаётся меньше [`REFRESH_MARGIN`] или часы отвели
/// назад раньше времени получения. Обновление идёт под асинхронной блокировкой: параллельные
/// запросы ждут его и получают тот же новый токен.
pub struct CachedTokens {
    fetcher: Box<dyn TokenFetcher>,
    clock: Arc<dyn Clock>,
    refresh_margin: Duration,
    cache: tokio::sync::Mutex<Option<Cached>>,
    /// Недавние токены (новые в конце), для [`TokenSource::known_tokens`] без асинхронной
    /// блокировки.
    remembered: Mutex<Vec<AccessToken>>,
}

impl fmt::Debug for CachedTokens {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CachedTokens")
            .field("fetcher", &self.fetcher)
            .field("refresh_margin", &self.refresh_margin)
            .finish_non_exhaustive()
    }
}

impl CachedTokens {
    /// Кэш с системными часами.
    pub fn new(fetcher: impl TokenFetcher + 'static) -> Self {
        Self::with_clock(fetcher, Arc::new(SystemClock))
    }

    /// Кэш с заданными часами (тесты).
    pub fn with_clock(fetcher: impl TokenFetcher + 'static, clock: Arc<dyn Clock>) -> Self {
        Self {
            fetcher: Box::new(fetcher),
            clock,
            refresh_margin: REFRESH_MARGIN,
            cache: tokio::sync::Mutex::new(None),
            remembered: Mutex::new(Vec::new()),
        }
    }

    /// Кэш токенов сервисного аккаунта со всеми областями сервера ([`SCOPES`]).
    pub fn service_account(key: ServiceAccountKey) -> Result<Self, TokenError> {
        Ok(Self::new(ServiceAccountFetcher::new(key, SCOPES)?))
    }

    fn fresh(&self, cached: &Cached, now: SystemTime) -> bool {
        now >= cached.obtained_at
            && now
                .checked_add(self.refresh_margin)
                .is_some_and(|deadline| deadline < cached.expires_at)
    }

    async fn current(&self) -> Result<AccessToken, TokenError> {
        let mut cache = self.cache.lock().await;
        let now = self.clock.now();
        if let Some(cached) = cache.as_ref()
            && self.fresh(cached, now)
        {
            return Ok(cached.token.clone());
        }
        let fetched = self.fetcher.fetch().await?;
        let lifetime = fetched.expires_in.min(MAX_TOKEN_LIFETIME);
        let token = fetched.token;
        {
            let mut remembered = lock(&self.remembered);
            remembered.push(token.clone());
            if remembered.len() > REMEMBERED_TOKENS {
                remembered.remove(0);
            }
        }
        *cache = Some(Cached {
            token: token.clone(),
            obtained_at: now,
            expires_at: now + lifetime,
        });
        Ok(token)
    }
}

impl TokenSource for CachedTokens {
    fn token(&self) -> BoxFuture<'_, Result<AccessToken, TokenError>> {
        Box::pin(self.current())
    }

    fn invalidate<'a>(&'a self, rejected: &'a AccessToken) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            let mut cache = self.cache.lock().await;
            if cache
                .as_ref()
                .is_some_and(|cached| &cached.token == rejected)
            {
                *cache = None;
            }
        })
    }

    fn known_tokens(&self) -> Vec<AccessToken> {
        lock(&self.remembered).clone()
    }
}

/// Заранее известный токен без обновления (тесты и отладка с внешним токеном).
#[derive(Debug, Clone)]
pub struct StaticToken(AccessToken);

impl StaticToken {
    pub fn new(token: impl Into<String>) -> Self {
        Self(AccessToken::new(token))
    }
}

impl TokenSource for StaticToken {
    fn token(&self) -> BoxFuture<'_, Result<AccessToken, TokenError>> {
        let token = self.0.clone();
        Box::pin(async move { Ok(token) })
    }

    fn invalidate<'a>(&'a self, _rejected: &'a AccessToken) -> BoxFuture<'a, ()> {
        Box::pin(async {})
    }

    fn known_tokens(&self) -> Vec<AccessToken> {
        vec![self.0.clone()]
    }
}

/// Источник, который заранее знает, что токена не будет: например, при входе через
/// OAuth-клиент не выдана область, нужная сервису. Запрос к такому сервису завершается этой
/// ошибкой без сети, а остальные сервисы работают как обычно.
#[derive(Debug, Clone)]
pub struct UnavailableTokens(TokenError);

impl UnavailableTokens {
    pub fn new(error: TokenError) -> Self {
        Self(error)
    }
}

impl TokenSource for UnavailableTokens {
    fn token(&self) -> BoxFuture<'_, Result<AccessToken, TokenError>> {
        let error = self.0.clone();
        Box::pin(async move { Err(error) })
    }

    fn invalidate<'a>(&'a self, _rejected: &'a AccessToken) -> BoxFuture<'a, ()> {
        Box::pin(async {})
    }

    fn known_tokens(&self) -> Vec<AccessToken> {
        Vec::new()
    }
}

#[derive(Serialize)]
struct Header<'a> {
    alg: &'static str,
    typ: &'static str,
    kid: &'a str,
}

#[derive(Serialize)]
struct Claims<'a> {
    iss: &'a str,
    scope: &'a str,
    aud: &'static str,
    iat: u64,
    exp: u64,
}

/// Подписывает JWT-утверждение сервисного аккаунта (RS256): `iss` = `client_email`,
/// `scope` — области через пробел, `aud` = [`TOKEN_URL`], `iat` и `exp` в секундах Unix.
pub fn sign_assertion(
    key: &ServiceAccountKey,
    scopes: &[&str],
    issued_at: u64,
    expires_at: u64,
) -> Result<Zeroizing<String>, KeyError> {
    let header = Header {
        alg: "RS256",
        typ: "JWT",
        kid: key.private_key_id().as_str(),
    };
    let scope = scopes.join(" ");
    let claims = Claims {
        iss: key.client_email().as_str(),
        scope: &scope,
        aud: TOKEN_URL,
        iat: issued_at,
        exp: expires_at,
    };
    // Сериализация структур из строк и чисел не может завершиться ошибкой.
    let header = serde_json::to_vec(&header).unwrap_or_default();
    let claims = serde_json::to_vec(&claims).unwrap_or_default();
    let mut token = Zeroizing::new(format!(
        "{}.{}",
        URL_SAFE_NO_PAD.encode(header),
        URL_SAFE_NO_PAD.encode(claims)
    ));
    let signature = key
        .signing_key()
        .try_sign(token.as_bytes())
        .map_err(|err| KeyError::Sign(err.to_string()))?;
    token.push('.');
    token.push_str(&URL_SAFE_NO_PAD.encode(signature.to_bytes()));
    Ok(token)
}

/// Успешный ответ сервера токенов.
#[derive(Deserialize)]
struct TokenResponse {
    access_token: Option<String>,
    expires_in: Option<u64>,
    token_type: Option<String>,
    /// Только у пользовательского OAuth (обмен кода авторизации).
    refresh_token: Option<String>,
    /// Выданные области через пробел (пользовательский OAuth).
    scope: Option<String>,
}

impl Drop for TokenResponse {
    fn drop(&mut self) {
        if let Some(token) = &mut self.access_token {
            zeroize::Zeroize::zeroize(token);
        }
        if let Some(token) = &mut self.refresh_token {
            zeroize::Zeroize::zeroize(token);
        }
    }
}

/// Разобранный успешный ответ сервера токенов.
pub(crate) struct TokenGrant {
    pub token: AccessToken,
    pub expires_in: Duration,
    pub refresh_token: Option<Zeroizing<String>>,
    pub scope: Option<String>,
}

/// HTTP-клиент для сервера токенов: таймауты, без редиректов.
pub(crate) fn token_http_client() -> Result<reqwest::Client, TokenError> {
    reqwest::Client::builder()
        .user_agent(USER_AGENT)
        .timeout(TOKEN_TIMEOUT)
        .connect_timeout(CONNECT_TIMEOUT)
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(|e| TokenError::Config(describe_client_error(&e)))
}

/// Адрес, которым тесты подменяют адрес Google: допустим только `http(s)://` на loopback.
pub(crate) fn loopback_url(url: &str) -> Result<url::Url, TokenError> {
    let parsed = url::Url::parse(url).map_err(|e| TokenError::Config(format!("token URL: {e}")))?;
    if !(matches!(parsed.scheme(), "http" | "https") && is_loopback(&parsed)) {
        return Err(TokenError::Config(
            "only a loopback URL can replace a Google OAuth endpoint".into(),
        ));
    }
    Ok(parsed)
}

/// `POST` формы на сервер токенов и разбор ответа. Значения `secrets` (утверждение JWT,
/// refresh token, client secret, код авторизации) вырезаются из текстов ошибок точным
/// совпадением, остальное — по виду.
pub(crate) async fn post_token_form(
    http: &reqwest::Client,
    url: &url::Url,
    form: &[(&str, &str)],
    secrets: &[&str],
) -> Result<TokenGrant, TokenError> {
    let mut response = http
        .post(url.clone())
        .header(reqwest::header::ACCEPT, "application/json")
        .form(form)
        .send()
        .await
        .map_err(|e| TokenError::Transport(describe_reqwest_error(&e.without_url())))?;
    let status = response.status();
    let (bytes, truncated) = read_limited(&mut response, TOKEN_RESPONSE_LIMIT)
        .await
        .map_err(|e| TokenError::Transport(e.to_string()))?;
    let bytes = Zeroizing::new(bytes);
    let scrub = |text: &str| {
        let mut text = text.to_owned();
        for secret in secrets.iter().filter(|s| !s.is_empty()) {
            text = text.replace(secret, "***");
        }
        crate::scrub::scrub_secrets(&text)
    };

    if !status.is_success() {
        let parsed = serde_json::from_slice::<TokenErrorResponse>(&bytes).ok();
        let (error, description) = match parsed {
            Some(parsed) => (
                parsed.error.unwrap_or_default(),
                parsed.error_description.unwrap_or_default(),
            ),
            None => (String::new(), String::from_utf8_lossy(&bytes).into_owned()),
        };
        // Код ошибки OAuth — короткий идентификатор; всё прочее — в описание.
        let error = if error.len() <= 64
            && error
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '.')
        {
            error
        } else {
            String::new()
        };
        return Err(TokenError::Rejected {
            status: status.as_u16(),
            error,
            description: truncate(&scrub(description.trim()), MAX_ERROR_DESCRIPTION),
        });
    }
    if truncated {
        return Err(TokenError::InvalidResponse(format!(
            "the response is larger than {TOKEN_RESPONSE_LIMIT} bytes"
        )));
    }
    let mut parsed: TokenResponse = serde_json::from_slice(&bytes)
        .map_err(|_| TokenError::InvalidResponse("not a JSON token response".into()))?;
    if let Some(kind) = &parsed.token_type
        && !kind.eq_ignore_ascii_case("bearer")
    {
        return Err(TokenError::InvalidResponse(format!(
            "token type `{}` is not Bearer",
            truncate(&scrub(kind), 32)
        )));
    }
    let token = Zeroizing::new(parsed.access_token.take().unwrap_or_default());
    // Токен уходит в заголовок: только видимые ASCII-символы без пробелов.
    if token.is_empty() || !token.bytes().all(|b| b.is_ascii_graphic()) {
        return Err(TokenError::InvalidResponse(
            "the response has no usable access_token".into(),
        ));
    }
    let expires_in = Duration::from_secs(parsed.expires_in.unwrap_or(3600));
    Ok(TokenGrant {
        token: AccessToken(token),
        expires_in,
        refresh_token: parsed.refresh_token.take().map(Zeroizing::new),
        scope: parsed.scope.take(),
    })
}

/// Ответ сервера токенов с ошибкой.
#[derive(Deserialize)]
struct TokenErrorResponse {
    error: Option<String>,
    error_description: Option<String>,
}

/// Токены по JSON-ключу сервисного аккаунта.
pub struct ServiceAccountFetcher {
    key: ServiceAccountKey,
    scope_list: Vec<String>,
    token_url: url::Url,
    http: reqwest::Client,
    clock: Arc<dyn Clock>,
}

impl fmt::Debug for ServiceAccountFetcher {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ServiceAccountFetcher")
            .field("key", &self.key)
            .field("scopes", &self.scope_list)
            .finish_non_exhaustive()
    }
}

impl ServiceAccountFetcher {
    /// Токены с областями `scopes` от [`TOKEN_URL`].
    pub fn new(key: ServiceAccountKey, scopes: &[&str]) -> Result<Self, TokenError> {
        if scopes.is_empty() {
            return Err(TokenError::Config("no OAuth scopes requested".into()));
        }
        let http = token_http_client()?;
        let token_url = url::Url::parse(TOKEN_URL)
            .map_err(|e| TokenError::Config(format!("token URL: {e}")))?;
        Ok(Self {
            key,
            scope_list: scopes.iter().map(|s| (*s).to_owned()).collect(),
            token_url,
            http,
            clock: Arc::new(SystemClock),
        })
    }

    /// Другой адрес обмена (тесты с `wiremock`): допустим только `http://` на loopback.
    /// Claim `aud` остаётся [`TOKEN_URL`].
    pub fn with_token_url(mut self, url: &str) -> Result<Self, TokenError> {
        self.token_url = loopback_url(url)?;
        Ok(self)
    }

    /// Часы для `iat`/`exp` (тесты).
    pub fn with_clock(mut self, clock: Arc<dyn Clock>) -> Self {
        self.clock = clock;
        self
    }

    pub fn key(&self) -> &ServiceAccountKey {
        &self.key
    }

    async fn exchange(&self) -> Result<FetchedToken, TokenError> {
        let now = self
            .clock
            .now()
            .duration_since(UNIX_EPOCH)
            .map_err(|_| KeyError::Clock)?
            .as_secs();
        let scopes: Vec<&str> = self.scope_list.iter().map(String::as_str).collect();
        let assertion = sign_assertion(
            &self.key,
            &scopes,
            now,
            now.saturating_add(MAX_TOKEN_LIFETIME.as_secs()),
        )?;
        let form = [
            ("grant_type", JWT_BEARER_GRANT),
            ("assertion", assertion.as_str()),
        ];
        tracing::debug!("requesting a Google access token for the service account");
        let grant =
            post_token_form(&self.http, &self.token_url, &form, &[assertion.as_str()]).await?;
        Ok(FetchedToken {
            token: grant.token,
            expires_in: grant.expires_in,
        })
    }
}

impl TokenFetcher for ServiceAccountFetcher {
    fn fetch(&self) -> BoxFuture<'_, Result<FetchedToken, TokenError>> {
        Box::pin(self.exchange())
    }
}

/// Обрезает текст до `max` символов с многоточием.
pub(crate) fn truncate(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_owned();
    }
    let mut out: String = text.chars().take(max).collect();
    out.push('…');
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn manual_clock_moves_only_on_demand() {
        let start = UNIX_EPOCH + Duration::from_secs(10);
        let clock = ManualClock::new(start);
        assert_eq!(clock.now(), start);
        clock.advance(Duration::from_secs(5));
        assert_eq!(clock.now(), start + Duration::from_secs(5));
        clock.set(start);
        assert_eq!(clock.now(), start);
    }

    #[test]
    fn token_debug_hides_value() {
        let token = AccessToken::new("ya29.secret");
        assert_eq!(format!("{token:?}"), "AccessToken(***)");
        assert_eq!(token.to_string(), "***");
        assert_eq!(token.expose(), "ya29.secret");
        let source = StaticToken::new("ya29.secret");
        assert!(!format!("{source:?}").contains("secret"));
    }

    #[test]
    fn scopes_and_limits() {
        assert_eq!(SCOPES.len(), 4);
        assert!(
            SCOPES
                .iter()
                .all(|s| s.starts_with("https://www.googleapis.com/auth/"))
        );
        assert!(REFRESH_MARGIN < MAX_TOKEN_LIFETIME);
        // Широкая область Google Cloud — только у сервисов со своим источником токенов.
        assert!(!SCOPES.contains(&SCOPE_CLOUD_PLATFORM));
        for (service, scopes) in SERVICE_SCOPES {
            assert!(crate::spec::find_api(service).is_some(), "{service}");
            assert!(!scopes.is_empty(), "{service}");
        }
    }

    #[tokio::test]
    async fn unavailable_tokens_return_the_error() {
        let source = UnavailableTokens::new(TokenError::Config("no scope".into()));
        assert_eq!(
            source.token().await.unwrap_err(),
            TokenError::Config("no scope".into())
        );
        assert!(source.known_tokens().is_empty());
    }

    #[test]
    fn rejection_texts_have_hints() {
        let err = TokenError::Rejected {
            status: 400,
            error: "invalid_grant".into(),
            description: "Invalid JWT Signature.".into(),
        };
        let text = err.to_string();
        assert!(
            text.contains("HTTP 400, invalid_grant): Invalid JWT Signature."),
            "{text}"
        );
        assert!(text.contains("has not been deleted"), "{text}");
    }

    #[test]
    fn truncates_by_chars() {
        assert_eq!(truncate("абв", 5), "абв");
        assert_eq!(truncate("абвгд", 2), "аб…");
    }
}
