//! Вход под своим Google-аккаунтом через собственный OAuth-клиент пользователя.
//!
//! Пользователь создаёт в своём проекте Google Cloud OAuth-клиент типа «Desktop app» и
//! скачивает его JSON (`client_secret_….json`, объект `installed`). Вход — authorization code
//! flow для установленных приложений: браузер открывает [`AUTH_URL`] с PKCE (S256), Google
//! возвращает код на loopback-адрес `http://127.0.0.1:<порт>/`, код меняется на access и
//! refresh token в `POST https://oauth2.googleapis.com/token`. Дальше access token
//! выпускается по refresh token ([`UserFetcher`]).
//!
//! Секреты — client secret и refresh token — хранятся только в системном хранилище
//! ([`crate::auth`]) одной записью [`UserCredential`] и в памяти в обёртках, которые не
//! раскрываются в `Debug` и затираются при освобождении. Адреса Google фиксированы: поля
//! `auth_uri` и `token_uri` из файла клиента не используются, поэтому client secret не уходит
//! на адрес из файла.
//!
//! Области токена задаёт согласие пользователя при входе: refresh token выдаёт access token
//! только с ними. Какие области выданы, записано в [`UserCredential::scopes`].

use std::fmt;
use std::time::Duration;

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use rsa::sha2::{Digest, Sha256};
use serde::{Deserialize, Serialize};
use zeroize::{Zeroize, Zeroizing};

use crate::executor::read_limited;
use crate::key::TOKEN_URL;
use crate::oauth::{
    BoxFuture, FetchedToken, TokenError, TokenFetcher, loopback_url, post_token_form,
    token_http_client, truncate,
};

/// Страница согласия Google для установленных приложений.
pub const AUTH_URL: &str = "https://accounts.google.com/o/oauth2/v2/auth";

/// Отзыв refresh token (`POST token=…`).
pub const REVOKE_URL: &str = "https://oauth2.googleapis.com/revoke";

/// Значение `type` записи [`UserCredential`] в хранилище.
pub const AUTHORIZED_USER: &str = "authorized_user";

/// Суффикс client id OAuth-клиентов Google.
const CLIENT_ID_SUFFIX: &str = ".apps.googleusercontent.com";

/// Предел размера файла клиента и записи в хранилище.
pub const MAX_CLIENT_FILE_BYTES: usize = 16 * 1024;

/// Пределы длины полей.
const MAX_FIELD_LEN: usize = 512;

/// Предел ответа на отзыв токена.
const REVOKE_RESPONSE_LIMIT: usize = 16 * 1024;

/// Ошибки разбора файла клиента и записи хранилища. Тексты не содержат значений полей.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ClientError {
    #[error(
        "the OAuth client file is not valid: {0}. Expected the JSON of an OAuth client of type \
         Desktop app (Google Cloud console > APIs & Services > Credentials > Create credentials \
         > OAuth client ID > Desktop app > Download JSON)"
    )]
    InvalidClient(String),
    #[error("the stored OAuth sign-in is not valid: {0}")]
    InvalidCredential(String),
}

fn plain(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= MAX_FIELD_LEN
        && value
            .chars()
            .all(|c| c.is_ascii_graphic() && c != '"' && c != '\\')
}

/// Поля OAuth-клиента в JSON. Client secret затирается при освобождении.
#[derive(Deserialize, Serialize, Default)]
struct RawClient {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    client_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    client_secret: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    project_id: Option<String>,
}

impl Drop for RawClient {
    fn drop(&mut self) {
        if let Some(secret) = &mut self.client_secret {
            secret.zeroize();
        }
    }
}

/// Файл `client_secret_….json`, который скачивается из Google Cloud.
#[derive(Deserialize)]
struct RawClientFile {
    installed: Option<RawClient>,
    web: Option<serde_json::Value>,
    #[serde(rename = "type")]
    kind: Option<String>,
}

/// OAuth-клиент типа Desktop app: client id и client secret. `Debug` скрывает оба.
///
/// Client secret установленного приложения Google не считает настоящим секретом (он лежит в
/// каждой копии приложения), но вместе с refresh token он даёт доступ к аккаунту, поэтому
/// обращаемся с ним как с секретом.
#[derive(Clone, PartialEq, Eq)]
pub struct OAuthClient {
    client_id: String,
    client_secret: Zeroizing<String>,
    project_id: Option<String>,
}

impl fmt::Debug for OAuthClient {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("OAuthClient(***)")
    }
}

impl OAuthClient {
    /// Разбирает JSON OAuth-клиента, скачанный из Google Cloud: нужен объект `installed`
    /// (Desktop app) с `client_id` и `client_secret`.
    pub fn parse_client_file(text: &str) -> Result<Self, ClientError> {
        let invalid = |reason: &str| ClientError::InvalidClient(reason.to_owned());
        if text.len() > MAX_CLIENT_FILE_BYTES {
            return Err(invalid("the file is too large"));
        }
        let file: RawClientFile = serde_json::from_str(text)
            .map_err(|_| invalid("the file is not a JSON object of an OAuth client"))?;
        if file.kind.as_deref() == Some("service_account") {
            return Err(invalid(
                "this is a service account key, not an OAuth client; pass it with --key-file",
            ));
        }
        if file.kind.as_deref() == Some(AUTHORIZED_USER) {
            return Err(invalid(
                "this is a saved user sign-in, not an OAuth client file",
            ));
        }
        let Some(raw) = file.installed else {
            if file.web.is_some() {
                return Err(invalid(
                    "this client is of type Web application; create a client of type Desktop app",
                ));
            }
            return Err(invalid("the `installed` object is missing"));
        };
        Self::from_raw(&raw).map_err(|reason| invalid(&reason))
    }

    /// Клиент из client id и client secret.
    pub fn new(client_id: &str, client_secret: &str) -> Result<Self, ClientError> {
        let raw = RawClient {
            client_id: Some(client_id.to_owned()),
            client_secret: Some(client_secret.to_owned()),
            project_id: None,
        };
        Self::from_raw(&raw).map_err(ClientError::InvalidClient)
    }

    fn from_raw(raw: &RawClient) -> Result<Self, String> {
        let client_id = raw
            .client_id
            .as_deref()
            .map(str::trim)
            .filter(|v| !v.is_empty())
            .ok_or("the `client_id` field is missing")?;
        if !(plain(client_id) && client_id.ends_with(CLIENT_ID_SUFFIX)) {
            return Err(format!("`client_id` does not end with {CLIENT_ID_SUFFIX}"));
        }
        let client_secret = raw
            .client_secret
            .as_deref()
            .map(str::trim)
            .filter(|v| !v.is_empty())
            .ok_or("the `client_secret` field is missing")?;
        if !plain(client_secret) {
            return Err("`client_secret` has unexpected characters".into());
        }
        let project_id = raw
            .project_id
            .as_deref()
            .map(str::trim)
            .filter(|v| plain(v))
            .map(str::to_owned);
        Ok(Self {
            client_id: client_id.to_owned(),
            client_secret: Zeroizing::new(client_secret.to_owned()),
            project_id,
        })
    }

    pub fn client_id(&self) -> &str {
        &self.client_id
    }

    /// Client id в маске для вывода пользователю: начало номера и суффикс.
    pub fn masked_client_id(&self) -> String {
        let head = self
            .client_id
            .strip_suffix(CLIENT_ID_SUFFIX)
            .unwrap_or(&self.client_id);
        let visible: String = head.chars().take(6).collect();
        format!("{visible}***{CLIENT_ID_SUFFIX}")
    }

    /// Проект Google Cloud клиента, если он указан в файле.
    pub fn project_id(&self) -> Option<&str> {
        self.project_id.as_deref()
    }

    fn secret(&self) -> &str {
        &self.client_secret
    }
}

/// Запись хранилища для входа через OAuth-клиент: клиент, refresh token и выданные области.
/// `Debug` скрыт, refresh token затирается при освобождении.
#[derive(Clone, PartialEq, Eq)]
pub struct UserCredential {
    client: OAuthClient,
    refresh_token: Zeroizing<String>,
    scopes: Vec<String>,
}

impl fmt::Debug for UserCredential {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("UserCredential")
            .field("scopes", &self.scopes)
            .finish_non_exhaustive()
    }
}

/// Запись в хранилище (JSON).
#[derive(Deserialize, Serialize)]
struct RawCredential {
    #[serde(rename = "type")]
    kind: String,
    #[serde(flatten)]
    client: RawClient,
    refresh_token: Option<String>,
    #[serde(default)]
    scopes: Vec<String>,
}

impl Drop for RawCredential {
    fn drop(&mut self) {
        if let Some(token) = &mut self.refresh_token {
            token.zeroize();
        }
    }
}

impl UserCredential {
    pub fn new(
        client: OAuthClient,
        refresh_token: &str,
        scopes: Vec<String>,
    ) -> Result<Self, ClientError> {
        if !plain(refresh_token) {
            return Err(ClientError::InvalidCredential(
                "the refresh token is empty or has unexpected characters".into(),
            ));
        }
        if scopes.is_empty() || !scopes.iter().all(|s| plain(s)) {
            return Err(ClientError::InvalidCredential(
                "the list of granted scopes is empty or not valid".into(),
            ));
        }
        Ok(Self {
            client,
            refresh_token: Zeroizing::new(refresh_token.to_owned()),
            scopes,
        })
    }

    /// Является ли JSON записью входа через OAuth-клиент (`type = authorized_user`).
    pub fn is_user_credential(text: &str) -> bool {
        #[derive(Deserialize)]
        struct Kind {
            #[serde(rename = "type")]
            kind: Option<String>,
        }
        serde_json::from_str::<Kind>(text)
            .ok()
            .and_then(|k| k.kind)
            .is_some_and(|k| k == AUTHORIZED_USER)
    }

    /// Разбирает запись хранилища.
    pub fn parse(text: &str) -> Result<Self, ClientError> {
        let invalid = |reason: &str| ClientError::InvalidCredential(reason.to_owned());
        if text.len() > MAX_CLIENT_FILE_BYTES {
            return Err(invalid("the value is too large"));
        }
        let raw: RawCredential =
            serde_json::from_str(text).map_err(|_| invalid("the value is not a JSON object"))?;
        if raw.kind != AUTHORIZED_USER {
            return Err(invalid("the `type` is not authorized_user"));
        }
        let client = OAuthClient::from_raw(&raw.client).map_err(|reason| invalid(&reason))?;
        let refresh_token = raw
            .refresh_token
            .as_deref()
            .ok_or_else(|| invalid("the refresh token is missing"))?;
        Self::new(client, refresh_token, raw.scopes.clone())
    }

    /// JSON записи для хранилища. Значение — секрет: только в системное хранилище.
    pub fn to_json(&self) -> Result<Zeroizing<String>, ClientError> {
        let raw = RawCredential {
            kind: AUTHORIZED_USER.to_owned(),
            client: RawClient {
                client_id: Some(self.client.client_id.clone()),
                client_secret: Some(self.client.secret().to_owned()),
                project_id: self.client.project_id.clone(),
            },
            refresh_token: Some(self.refresh_token.as_str().to_owned()),
            scopes: self.scopes.clone(),
        };
        serde_json::to_string(&raw)
            .map(Zeroizing::new)
            .map_err(|_| ClientError::InvalidCredential("could not serialize".into()))
    }

    pub fn client(&self) -> &OAuthClient {
        &self.client
    }

    /// Области, на которые пользователь дал согласие при входе.
    pub fn scopes(&self) -> &[String] {
        &self.scopes
    }

    /// Области из `requested`, которых нет среди выданных.
    pub fn missing_scopes<'a>(&self, requested: &[&'a str]) -> Vec<&'a str> {
        requested
            .iter()
            .filter(|scope| !self.scopes.iter().any(|granted| granted == *scope))
            .copied()
            .collect()
    }
}

/// Адреса Google для входа. В тестах подменяются на loopback-адрес `wiremock`.
#[derive(Debug, Clone)]
pub struct Endpoints {
    auth_url: url::Url,
    token_url: url::Url,
    revoke_url: url::Url,
}

impl Endpoints {
    /// Настоящие адреса Google.
    pub fn google() -> Result<Self, TokenError> {
        let parse = |url: &str| {
            url::Url::parse(url).map_err(|e| TokenError::Config(format!("OAuth URL: {e}")))
        };
        Ok(Self {
            auth_url: parse(AUTH_URL)?,
            token_url: parse(TOKEN_URL)?,
            revoke_url: parse(REVOKE_URL)?,
        })
    }

    /// Другой адрес страницы согласия (тесты): только loopback.
    pub fn with_auth_url(mut self, url: &str) -> Result<Self, TokenError> {
        self.auth_url = loopback_url(url)?;
        Ok(self)
    }

    /// Другой адрес обмена (тесты): только loopback.
    pub fn with_token_url(mut self, url: &str) -> Result<Self, TokenError> {
        self.token_url = loopback_url(url)?;
        Ok(self)
    }

    /// Другой адрес отзыва (тесты): только loopback.
    pub fn with_revoke_url(mut self, url: &str) -> Result<Self, TokenError> {
        self.revoke_url = loopback_url(url)?;
        Ok(self)
    }
}

/// Случайные байты в base64url.
fn random_string(bytes: usize) -> Result<Zeroizing<String>, TokenError> {
    let mut buf = Zeroizing::new(vec![0u8; bytes]);
    getrandom::fill(&mut buf)
        .map_err(|e| TokenError::Config(format!("no system random number generator: {e}")))?;
    Ok(Zeroizing::new(URL_SAFE_NO_PAD.encode(buf.as_slice())))
}

/// Параметр `state` запроса согласия: защита loopback-адреса от чужих перенаправлений.
pub fn random_state() -> Result<String, TokenError> {
    random_string(24).map(|s| s.as_str().to_owned())
}

/// PKCE (RFC 7636, метод S256): `code_verifier` остаётся в процессе, в браузер уходит только
/// `code_challenge`.
pub struct Pkce {
    verifier: Zeroizing<String>,
    challenge: String,
}

impl fmt::Debug for Pkce {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Pkce(***)")
    }
}

impl Pkce {
    pub fn generate() -> Result<Self, TokenError> {
        // 32 байта — 43 символа base64url: минимум, который допускает RFC 7636.
        let verifier = random_string(32)?;
        let challenge = URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()));
        Ok(Self {
            verifier,
            challenge,
        })
    }

    pub fn challenge(&self) -> &str {
        &self.challenge
    }
}

/// Адрес страницы согласия: `access_type=offline` и `prompt=consent`, чтобы Google выдал
/// refresh token и при повторном входе.
pub fn authorization_url(
    client: &OAuthClient,
    endpoints: &Endpoints,
    redirect_uri: &str,
    scopes: &[&str],
    pkce: &Pkce,
    state: &str,
) -> url::Url {
    let mut url = endpoints.auth_url.clone();
    url.query_pairs_mut()
        .append_pair("response_type", "code")
        .append_pair("client_id", client.client_id())
        .append_pair("redirect_uri", redirect_uri)
        .append_pair("scope", &scopes.join(" "))
        .append_pair("code_challenge", pkce.challenge())
        .append_pair("code_challenge_method", "S256")
        .append_pair("state", state)
        .append_pair("access_type", "offline")
        .append_pair("prompt", "consent");
    url
}

/// Перевод отказа Google в понятную ошибку входа под своим аккаунтом.
fn user_rejection(err: TokenError, during: &str) -> TokenError {
    let TokenError::Rejected {
        status,
        error,
        description,
    } = err
    else {
        return err;
    };
    let mut text = format!("Google rejected {during} (HTTP {status}");
    if !error.is_empty() {
        text.push_str(", ");
        text.push_str(&error);
    }
    text.push(')');
    if !description.is_empty() {
        text.push_str(": ");
        text.push_str(&description);
    }
    let hint = match error.as_str() {
        "invalid_grant" if during.contains("sign-in") => {
            " The saved sign-in has expired or was revoked. Refresh tokens of an OAuth app whose \
             consent screen is in Testing mode expire after 7 days. Sign in again with \
             `play-console-mcp auth login --oauth-client <client_secret.json>` (and the \
             profile), or publish the app on the OAuth consent screen."
        }
        "invalid_grant" => " The authorization code is invalid or expired. Sign in again.",
        "invalid_client" | "unauthorized_client" => {
            " The OAuth client was deleted, disabled or its secret was reset in Google Cloud. \
             Download the client JSON again and sign in again with --oauth-client."
        }
        _ => "",
    };
    text.push_str(hint);
    TokenError::Provider(text)
}

/// Результат обмена кода: запись для хранилища и первый access token.
#[derive(Debug)]
pub struct UserGrant {
    pub credential: UserCredential,
    pub token: FetchedToken,
}

/// Меняет код авторизации на токены. Области записи — выданные Google (поле `scope` ответа),
/// а без него — запрошенные.
pub async fn exchange_code(
    client: &OAuthClient,
    endpoints: &Endpoints,
    code: &str,
    pkce: &Pkce,
    redirect_uri: &str,
    requested_scopes: &[&str],
) -> Result<UserGrant, TokenError> {
    let http = token_http_client()?;
    let form = [
        ("grant_type", "authorization_code"),
        ("code", code),
        ("code_verifier", pkce.verifier.as_str()),
        ("client_id", client.client_id()),
        ("client_secret", client.secret()),
        ("redirect_uri", redirect_uri),
    ];
    tracing::debug!("exchanging the Google authorization code");
    let grant = post_token_form(
        &http,
        &endpoints.token_url,
        &form,
        &[code, pkce.verifier.as_str(), client.secret()],
    )
    .await
    .map_err(|e| user_rejection(e, "the authorization code"))?;
    let Some(refresh_token) = grant.refresh_token else {
        return Err(TokenError::InvalidResponse(
            "Google did not return a refresh token. Remove the app's access at \
             https://myaccount.google.com/connections and sign in again"
                .into(),
        ));
    };
    let scopes: Vec<String> = match grant.scope.as_deref() {
        Some(granted) if !granted.trim().is_empty() => {
            granted.split_whitespace().map(str::to_owned).collect()
        }
        _ => requested_scopes.iter().map(|s| (*s).to_owned()).collect(),
    };
    let credential = UserCredential::new(client.clone(), &refresh_token, scopes)
        .map_err(|e| TokenError::InvalidResponse(e.to_string()))?;
    Ok(UserGrant {
        credential,
        token: FetchedToken {
            token: grant.token,
            expires_in: grant.expires_in,
        },
    })
}

/// Отзывает refresh token (и выданные по нему access token). Уже недействительный токен
/// (`invalid_token`) считается отозванным.
pub async fn revoke(credential: &UserCredential, endpoints: &Endpoints) -> Result<(), TokenError> {
    let http = token_http_client()?;
    let refresh = credential.refresh_token.as_str();
    let mut response = http
        .post(endpoints.revoke_url.clone())
        .form(&[("token", refresh)])
        .send()
        .await
        .map_err(|e| {
            TokenError::Transport(crate::executor::describe_reqwest_error(&e.without_url()))
        })?;
    let status = response.status();
    if status.is_success() {
        return Ok(());
    }
    let (bytes, _) = read_limited(&mut response, REVOKE_RESPONSE_LIMIT)
        .await
        .map_err(|e| TokenError::Transport(e.to_string()))?;
    #[derive(Deserialize)]
    struct RevokeError {
        error: Option<String>,
        error_description: Option<String>,
    }
    let parsed = serde_json::from_slice::<RevokeError>(&bytes).ok();
    let error = parsed
        .as_ref()
        .and_then(|p| p.error.clone())
        .unwrap_or_default();
    if error == "invalid_token" {
        return Ok(());
    }
    let description = parsed
        .and_then(|p| p.error_description)
        .unwrap_or_default()
        .replace(refresh, "***");
    Err(TokenError::Provider(format!(
        "Google did not revoke the sign-in (HTTP {}{}{}). Remove the access manually at \
         https://myaccount.google.com/connections",
        status.as_u16(),
        if error.is_empty() { "" } else { ", " },
        truncate(
            &crate::scrub::scrub_secrets(&format!("{error} {description}")),
            200
        )
        .trim()
    )))
}

/// Access token по refresh token пользователя.
pub struct UserFetcher {
    credential: UserCredential,
    token_url: url::Url,
    http: reqwest::Client,
}

impl fmt::Debug for UserFetcher {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("UserFetcher")
            .field("credential", &self.credential)
            .finish_non_exhaustive()
    }
}

impl UserFetcher {
    pub fn new(credential: UserCredential, endpoints: &Endpoints) -> Result<Self, TokenError> {
        Ok(Self {
            credential,
            token_url: endpoints.token_url.clone(),
            http: token_http_client()?,
        })
    }

    async fn refresh(&self) -> Result<FetchedToken, TokenError> {
        let client = self.credential.client();
        let refresh = self.credential.refresh_token.as_str();
        let form = [
            ("grant_type", "refresh_token"),
            ("refresh_token", refresh),
            ("client_id", client.client_id()),
            ("client_secret", client.secret()),
        ];
        tracing::debug!("refreshing the Google access token of the user sign-in");
        let grant = post_token_form(
            &self.http,
            &self.token_url,
            &form,
            &[refresh, client.secret()],
        )
        .await
        .map_err(|e| user_rejection(e, "the saved sign-in"))?;
        Ok(FetchedToken {
            token: grant.token,
            expires_in: grant.expires_in.min(Duration::from_secs(3600)),
        })
    }
}

impl TokenFetcher for UserFetcher {
    fn fetch(&self) -> BoxFuture<'_, Result<FetchedToken, TokenError>> {
        Box::pin(self.refresh())
    }
}

/// Тестовые данные: выдуманный клиент без связи с настоящими проектами.
#[cfg(test)]
pub(crate) mod testing {
    /// Client id тестового клиента.
    pub const CLIENT_ID: &str = "1234567890-testclient.apps.googleusercontent.com";
    /// Client secret тестового клиента (собран из частей, чтобы сканер секретов молчал).
    pub fn client_secret() -> String {
        ["test", "client", "secret"].join("-")
    }

    /// JSON файла клиента Desktop app.
    pub fn client_file() -> String {
        serde_json::json!({
            "installed": {
                "client_id": CLIENT_ID,
                "project_id": "test-project",
                "auth_uri": "https://accounts.google.com/o/oauth2/auth",
                "token_uri": "https://oauth2.googleapis.com/token",
                "client_secret": client_secret(),
                "redirect_uris": ["http://localhost"]
            }
        })
        .to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::testing::*;
    use super::*;
    use crate::oauth::{CachedTokens, SCOPES, TokenSource};
    use wiremock::matchers::{body_string_contains, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    fn client() -> OAuthClient {
        OAuthClient::parse_client_file(&client_file()).unwrap()
    }

    fn credential(scopes: &[&str]) -> UserCredential {
        UserCredential::new(
            client(),
            "test-refresh-token",
            scopes.iter().map(|s| (*s).to_owned()).collect(),
        )
        .unwrap()
    }

    fn endpoints(server: &MockServer) -> Endpoints {
        Endpoints::google()
            .unwrap()
            .with_token_url(&format!("{}/token", server.uri()))
            .unwrap()
            .with_revoke_url(&format!("{}/revoke", server.uri()))
            .unwrap()
    }

    #[test]
    fn parses_desktop_client_files() {
        let client = client();
        assert_eq!(client.client_id(), CLIENT_ID);
        assert_eq!(client.project_id(), Some("test-project"));
        assert_eq!(
            client.masked_client_id(),
            "123456***.apps.googleusercontent.com"
        );
        assert_eq!(format!("{client:?}"), "OAuthClient(***)");

        let web = serde_json::json!({"web": {"client_id": CLIENT_ID, "client_secret": "x"}});
        let err = OAuthClient::parse_client_file(&web.to_string()).unwrap_err();
        assert!(err.to_string().contains("Desktop app"), "{err}");

        let sa = serde_json::json!({"type": "service_account"});
        let err = OAuthClient::parse_client_file(&sa.to_string()).unwrap_err();
        assert!(err.to_string().contains("--key-file"), "{err}");

        let no_secret = serde_json::json!({"installed": {"client_id": CLIENT_ID}});
        let err = OAuthClient::parse_client_file(&no_secret.to_string()).unwrap_err();
        assert!(err.to_string().contains("client_secret"), "{err}");

        let bad_id = serde_json::json!({"installed": {"client_id": "x", "client_secret": "y"}});
        assert!(OAuthClient::parse_client_file(&bad_id.to_string()).is_err());
        assert!(OAuthClient::parse_client_file("not json").is_err());
    }

    #[test]
    fn credential_round_trips_without_leaking_in_debug() {
        let credential = credential(SCOPES);
        let json = credential.to_json().unwrap();
        assert!(UserCredential::is_user_credential(&json));
        assert!(!UserCredential::is_user_credential(&client_file()));
        let parsed = UserCredential::parse(&json).unwrap();
        assert_eq!(parsed, credential);
        let debug = format!("{credential:?}");
        assert!(!debug.contains("test-refresh-token"), "{debug}");
        assert!(!debug.contains(&client_secret()), "{debug}");
        assert!(UserCredential::parse(&client_file()).is_err());
        assert_eq!(
            credential.missing_scopes(&[SCOPES[0], "https://www.googleapis.com/auth/other"]),
            vec!["https://www.googleapis.com/auth/other"]
        );
    }

    #[test]
    fn authorization_url_uses_pkce_and_offline_access() {
        let pkce = Pkce::generate().unwrap();
        assert_eq!(pkce.verifier.len(), 43);
        assert_eq!(
            pkce.challenge(),
            URL_SAFE_NO_PAD.encode(Sha256::digest(pkce.verifier.as_bytes()))
        );
        let url = authorization_url(
            &client(),
            &Endpoints::google().unwrap(),
            "http://127.0.0.1:5555/",
            SCOPES,
            &pkce,
            "state-1",
        );
        assert!(url.as_str().starts_with(AUTH_URL), "{url}");
        let pairs: std::collections::HashMap<_, _> = url.query_pairs().into_owned().collect();
        assert_eq!(pairs["client_id"], CLIENT_ID);
        assert_eq!(pairs["redirect_uri"], "http://127.0.0.1:5555/");
        assert_eq!(pairs["scope"], SCOPES.join(" "));
        assert_eq!(pairs["code_challenge_method"], "S256");
        assert_eq!(pairs["code_challenge"], pkce.challenge());
        assert_eq!(pairs["access_type"], "offline");
        assert_eq!(pairs["prompt"], "consent");
        assert_eq!(pairs["state"], "state-1");
        // Ни client secret, ни verifier в адрес не попадают.
        assert!(!url.as_str().contains(&client_secret()));
        assert!(!url.as_str().contains(pkce.verifier.as_str()));
        assert_ne!(random_state().unwrap(), random_state().unwrap());
    }

    #[test]
    fn endpoints_accept_only_loopback_overrides() {
        let google = Endpoints::google().unwrap();
        assert!(
            google
                .clone()
                .with_token_url("https://example.com/token")
                .is_err()
        );
        assert!(google.with_revoke_url("http://127.0.0.1:1/revoke").is_ok());
    }

    #[tokio::test]
    async fn exchanges_the_code_with_pkce() {
        let server = MockServer::start().await;
        let pkce = Pkce::generate().unwrap();
        Mock::given(method("POST"))
            .and(path("/token"))
            .and(body_string_contains("grant_type=authorization_code"))
            .and(body_string_contains("code=test-code"))
            .and(body_string_contains(format!(
                "code_verifier={}",
                pkce.verifier.as_str()
            )))
            .and(body_string_contains("client_secret=test-client-secret"))
            .and(body_string_contains(
                "redirect_uri=http%3A%2F%2F127.0.0.1%3A5555%2F",
            ))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "access_token": "ya29.user-token",
                "expires_in": 3599,
                "refresh_token": "1//refresh-from-code",
                "scope": SCOPES.join(" "),
                "token_type": "Bearer"
            })))
            .expect(1)
            .mount(&server)
            .await;
        let grant = exchange_code(
            &client(),
            &endpoints(&server),
            "test-code",
            &pkce,
            "http://127.0.0.1:5555/",
            SCOPES,
        )
        .await
        .unwrap();
        assert_eq!(grant.token.token.expose(), "ya29.user-token");
        assert_eq!(grant.credential.scopes(), SCOPES);
        assert_eq!(
            grant.credential.refresh_token.as_str(),
            "1//refresh-from-code"
        );
    }

    #[tokio::test]
    async fn code_exchange_needs_a_refresh_token_and_scrubs_errors() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/token"))
            .and(body_string_contains("code=no-refresh"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "access_token": "ya29.user-token",
                "expires_in": 3599
            })))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/token"))
            .and(body_string_contains("code=bad-code"))
            .respond_with(ResponseTemplate::new(400).set_body_json(serde_json::json!({
                "error": "invalid_grant",
                "error_description": "Malformed auth code bad-code test-client-secret"
            })))
            .mount(&server)
            .await;
        let pkce = Pkce::generate().unwrap();
        let ep = endpoints(&server);
        let err = exchange_code(&client(), &ep, "no-refresh", &pkce, "http://x/", SCOPES)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("refresh token"), "{err}");

        let err = exchange_code(&client(), &ep, "bad-code", &pkce, "http://x/", SCOPES)
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("invalid_grant"), "{err}");
        assert!(err.contains("authorization code is invalid"), "{err}");
        assert!(!err.contains("bad-code"), "{err}");
        assert!(!err.contains(&client_secret()), "{err}");
    }

    #[tokio::test]
    async fn refreshes_tokens_with_the_refresh_token() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/token"))
            .and(body_string_contains("grant_type=refresh_token"))
            .and(body_string_contains("refresh_token=test-refresh-token"))
            .and(body_string_contains("client_id=1234567890-testclient"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "access_token": "ya29.refreshed",
                "expires_in": 3599,
                "token_type": "Bearer"
            })))
            .expect(1)
            .mount(&server)
            .await;
        let fetcher = UserFetcher::new(credential(SCOPES), &endpoints(&server)).unwrap();
        assert!(!format!("{fetcher:?}").contains("refresh-token"));
        let tokens = CachedTokens::new(fetcher);
        assert_eq!(tokens.token().await.unwrap().expose(), "ya29.refreshed");
        // Второй запрос — из кэша.
        assert_eq!(tokens.token().await.unwrap().expose(), "ya29.refreshed");
    }

    #[tokio::test]
    async fn expired_sign_in_explains_testing_mode() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/token"))
            .respond_with(ResponseTemplate::new(400).set_body_json(serde_json::json!({
                "error": "invalid_grant",
                "error_description": "Token has been expired or revoked."
            })))
            .mount(&server)
            .await;
        let fetcher = UserFetcher::new(credential(SCOPES), &endpoints(&server)).unwrap();
        let err = fetcher.fetch().await.unwrap_err().to_string();
        assert!(err.contains("expired or was revoked"), "{err}");
        assert!(err.contains("7 days"), "{err}");
        assert!(err.contains("--oauth-client"), "{err}");
        assert!(!err.contains("test-refresh-token"), "{err}");
    }

    #[tokio::test]
    async fn revokes_and_tolerates_already_revoked_tokens() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/revoke"))
            .and(body_string_contains("token=test-refresh-token"))
            .respond_with(ResponseTemplate::new(200))
            .expect(1)
            .mount(&server)
            .await;
        revoke(&credential(SCOPES), &endpoints(&server))
            .await
            .unwrap();

        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/revoke"))
            .respond_with(
                ResponseTemplate::new(400)
                    .set_body_json(serde_json::json!({"error": "invalid_token"})),
            )
            .mount(&server)
            .await;
        revoke(&credential(SCOPES), &endpoints(&server))
            .await
            .unwrap();

        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/revoke"))
            .respond_with(ResponseTemplate::new(503).set_body_string("unavailable"))
            .mount(&server)
            .await;
        let err = revoke(&credential(SCOPES), &endpoints(&server))
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("HTTP 503"), "{err}");
        assert!(err.contains("myaccount.google.com"), "{err}");
    }
}
