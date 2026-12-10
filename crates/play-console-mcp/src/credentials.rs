//! Учётные данные профиля и источник access token по ним.
//!
//! Способ входа задаёт тип профиля (`type` в `profiles.toml`):
//! - `service-account` — JSON-ключ сервисного аккаунта в системном хранилище;
//! - `gcloud` — impersonation сервисного аккаунта через gcloud: в хранилище ничего, в
//!   профиле только адрес сервисного аккаунта и путь к gcloud;
//! - `oauth` — свой Google-аккаунт через OAuth-клиент пользователя (Desktop app): в
//!   хранилище OAuth-клиент, refresh token и выданные области.
//!
//! [`token_source`] — единственное место, где по учётным данным любого типа строится
//! источник токенов: им пользуются `serve` и проверка при входе ([`crate::verify`]).
//! Области (`scopes`) передаются явно: сервер просит [`play_console_api::oauth::SCOPES`],
//! другие клиенты (например, к другим API Google) — свои. У сервисного аккаунта и gcloud
//! области просто попадают в запрос токена. У `oauth` области зафиксированы согласием
//! пользователя при входе: если запрошена область, которой нет среди выданных, источник не
//! строится и ошибка подсказывает войти заново с `--oauth-scope`.
//!
//! Сервисы с областями вне общих ([`SERVICE_SCOPES`]: Firebase App Distribution —
//! `cloud-platform`) получают свой источник по тем же учётным данным
//! ([`service_token_sources`]), чтобы общий токен API Google Play этих областей не имел.
//! Сервисы, которые принимают только вход пользователя ([`USER_OAUTH_ONLY`]:
//! Android Developer Console), с ключом сервисного аккаунта и gcloud источника не
//! получают вовсе — Google такие токены отклоняет.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;

use play_console_api::gcloud::{GCLOUD_PROGRAM, GcloudFetcher, project_of_service_account};
use play_console_api::oauth::{
    SERVICE_SCOPES, TokenError, TokenSource, USER_OAUTH_ONLY, UnavailableTokens,
};
use play_console_api::user_oauth::{Endpoints, UserCredential, UserFetcher};
use play_console_api::{CachedTokens, ServiceAccountFetcher, ServiceAccountKey};

/// Сервисный аккаунт, токены которого выдаёт gcloud от имени пользователя.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GcloudAccount {
    /// Адрес сервисного аккаунта (`--impersonate-service-account`).
    pub service_account: String,
    /// Путь к gcloud; [`GCLOUD_PROGRAM`] — искать в `PATH` при запуске.
    pub gcloud: PathBuf,
}

impl GcloudAccount {
    /// Проект Google Cloud сервисного аккаунта (из адреса), если его видно.
    pub fn project(&self) -> Option<String> {
        project_of_service_account(&self.service_account)
    }

    /// gcloud без явного пути — из `PATH`.
    pub fn default_program() -> PathBuf {
        PathBuf::from(GCLOUD_PROGRAM)
    }
}

/// Учётные данные профиля. `Debug` не раскрывает ключ (см. [`ServiceAccountKey`]).
// Значение одно на профиль и создаётся редко: разница размеров вариантов не важна.
#[allow(clippy::large_enum_variant)]
#[derive(Debug, Clone)]
pub enum Credentials {
    /// JSON-ключ сервисного аккаунта.
    ServiceAccount(ServiceAccountKey),
    /// gcloud impersonation.
    Gcloud(GcloudAccount),
    /// Свой Google-аккаунт через OAuth-клиент пользователя.
    OAuth(UserCredential),
}

impl Credentials {
    /// Учётная запись в маске для вывода пользователю: адрес сервисного аккаунта или
    /// client id OAuth-клиента.
    pub fn masked_account(&self) -> String {
        match self {
            Self::ServiceAccount(key) => key.client_email().masked(),
            Self::Gcloud(account) => play_console_api::key::mask_email(&account.service_account),
            Self::OAuth(credential) => format!(
                "your Google account (OAuth client {})",
                credential.client().masked_client_id()
            ),
        }
    }

    /// Проект Google Cloud, если он известен.
    pub fn project(&self) -> Option<String> {
        match self {
            Self::ServiceAccount(key) => Some(key.project_id().as_str().to_owned()),
            Self::Gcloud(account) => account.project(),
            Self::OAuth(credential) => credential.client().project_id().map(str::to_owned),
        }
    }
}

/// Подмена адресов Google в тестах. По умолчанию — настоящие адреса.
#[derive(Debug, Clone, Default)]
pub struct TokenEndpoints {
    /// Адрес обмена на токен (только loopback, см. `with_token_url` источников).
    pub token_url: Option<String>,
    /// Адрес отзыва refresh token (только loopback).
    pub revoke_url: Option<String>,
    /// Адрес страницы согласия (только loopback).
    pub auth_url: Option<String>,
}

impl TokenEndpoints {
    /// Адреса входа через OAuth-клиент с учётом подмен.
    pub fn oauth(&self) -> Result<Endpoints, TokenError> {
        let mut endpoints = Endpoints::google()?;
        if let Some(url) = &self.token_url {
            endpoints = endpoints.with_token_url(url)?;
        }
        if let Some(url) = &self.revoke_url {
            endpoints = endpoints.with_revoke_url(url)?;
        }
        if let Some(url) = &self.auth_url {
            endpoints = endpoints.with_auth_url(url)?;
        }
        Ok(endpoints)
    }
}

/// Источник токенов с областями `scopes` по учётным данным любого типа; токен выпускается
/// лениво, при первом запросе. Для входа через OAuth-клиент все `scopes` должны быть среди
/// выданных при входе, иначе — [`TokenError::Config`] с подсказкой.
pub fn token_source(
    credentials: &Credentials,
    scopes: &[&str],
) -> Result<Arc<dyn TokenSource>, TokenError> {
    token_source_with(credentials, scopes, &TokenEndpoints::default())
}

/// [`token_source`] с подменёнными адресами Google (тесты).
pub fn token_source_with(
    credentials: &Credentials,
    scopes: &[&str],
    endpoints: &TokenEndpoints,
) -> Result<Arc<dyn TokenSource>, TokenError> {
    let tokens = match credentials {
        Credentials::ServiceAccount(key) => {
            let mut fetcher = ServiceAccountFetcher::new(key.clone(), scopes)?;
            if let Some(url) = &endpoints.token_url {
                fetcher = fetcher.with_token_url(url)?;
            }
            CachedTokens::new(fetcher)
        }
        Credentials::Gcloud(account) => CachedTokens::new(GcloudFetcher::new(
            account.gcloud.clone(),
            &account.service_account,
            scopes,
        )?),
        Credentials::OAuth(credential) => {
            check_granted(credential, scopes)?;
            CachedTokens::new(UserFetcher::new(credential.clone(), &endpoints.oauth()?)?)
        }
    };
    Ok(Arc::new(tokens))
}

/// Источники токенов сервисов со своими областями ([`SERVICE_SCOPES`]) по тем же учётным
/// данным, что и общий источник. Строятся без сети, как [`token_source`]. Если учётные
/// данные не дают области сервиса (вход через OAuth-клиент без `--oauth-scope`), сервис
/// получает [`UnavailableTokens`] с той же ошибкой: запуск сервера и остальные API не
/// страдают, а агент получит ошибку с подсказкой при вызове инструмента этого сервиса.
pub fn service_token_sources(credentials: &Credentials) -> BTreeMap<String, Arc<dyn TokenSource>> {
    service_token_sources_with(credentials, &TokenEndpoints::default())
}

/// [`service_token_sources`] с подменёнными адресами Google (тесты).
pub fn service_token_sources_with(
    credentials: &Credentials,
    endpoints: &TokenEndpoints,
) -> BTreeMap<String, Arc<dyn TokenSource>> {
    SERVICE_SCOPES
        .iter()
        .map(|(service, scopes)| {
            let source =
                if user_oauth_only(service) && !matches!(credentials, Credentials::OAuth(_)) {
                    // Сервис принимает только вход через OAuth-клиент пользователя: токены
                    // сервисного аккаунта и gcloud impersonation Google отклоняет, так что
                    // источник не строится — агент получит подсказку при вызове инструмента.
                    tracing::debug!(
                        service,
                        "сервис принимает только вход через OAuth-клиент пользователя"
                    );
                    Arc::new(UnavailableTokens::new(TokenError::Config(
                        oauth_only_error(service, scopes),
                    ))) as Arc<dyn TokenSource>
                } else {
                    token_source_with(credentials, scopes, endpoints).unwrap_or_else(
                        |err| -> Arc<dyn TokenSource> {
                            tracing::debug!(
                                service,
                                "токены сервиса недоступны с учётными данными профиля"
                            );
                            Arc::new(UnavailableTokens::new(err))
                        },
                    )
                };
            ((*service).to_owned(), source)
        })
        .collect()
}

/// Принимает ли сервис только вход через OAuth-клиент пользователя.
fn user_oauth_only(service: &str) -> bool {
    USER_OAUTH_ONLY.contains(&service)
}

/// Подсказка для сервиса, который работает только с OAuth-входом пользователя.
fn oauth_only_error(service: &str, scopes: &[&str]) -> String {
    let flags: String = scopes
        .iter()
        .map(|scope| format!(" --oauth-scope {scope}"))
        .collect();
    format!(
        "this service (`{service}`) accepts only the sign-in of your Google account through an \
         OAuth client: Google rejects service account and gcloud tokens here. Sign in: \
         play-console-mcp auth login --profile <profile> --oauth-client <client_secret.json>{flags}"
    )
}

/// Предупреждение при запуске: включён набор, который работает только со входом через
/// OAuth-клиент пользователя (`dev-verification`), а учётные данные профиля — ключ
/// сервисного аккаунта или gcloud. Сервер запускается, остальные API работают,
/// инструменты набора вернут подсказку при вызове.
pub fn warn_toolset_credentials(toolsets: Option<&[String]>, credentials: &Credentials) {
    let selected = play_console_mcp_core::toolsets::effective_toolsets(toolsets);
    if !selected
        .iter()
        .any(|slug| slug == play_console_mcp_core::toolsets::DEV_VERIFICATION_TOOLSET)
        || matches!(credentials, Credentials::OAuth(_))
    {
        return;
    }
    tracing::warn!(
        "toolset `dev-verification` is enabled, but it works only with the sign-in of your \
         Google account through an OAuth client: Google rejects service account and gcloud \
         tokens there. The server starts and the other APIs work; the tools of this toolset \
         return the sign-in hint. Sign in: play-console-mcp auth login --profile <profile> \
         --oauth-client <client_secret.json> --oauth-scope {}",
        play_console_api::oauth::SCOPE_ANDROID_DEVELOPER_CONSOLE
    );
}

/// Все ли запрошенные области выданы при входе через OAuth-клиент.
fn check_granted(credential: &UserCredential, scopes: &[&str]) -> Result<(), TokenError> {
    if scopes.is_empty() {
        return Err(TokenError::Config("no OAuth scopes requested".into()));
    }
    let missing = credential.missing_scopes(scopes);
    if missing.is_empty() {
        return Ok(());
    }
    let flags: String = missing
        .iter()
        .map(|scope| format!(" --oauth-scope {scope}"))
        .collect();
    Err(TokenError::Config(format!(
        "the Google sign-in of this profile does not include the scope {}: scopes of an OAuth \
         sign-in are fixed when you sign in. Sign in again and allow access: play-console-mcp \
         auth login --profile <profile> --oauth-client <client_secret.json>{flags}",
        missing.join(", ")
    )))
}

#[cfg(test)]
mod tests {
    use play_console_api::oauth::SCOPES;

    use super::*;
    use crate::testing::generated_key;

    #[test]
    fn describes_credentials_without_secrets() {
        let key = Credentials::ServiceAccount(generated_key("test-project"));
        assert_eq!(
            key.masked_account(),
            "pu***@test-project.iam.gserviceaccount.com"
        );
        assert_eq!(key.project().as_deref(), Some("test-project"));
        let gcloud = Credentials::Gcloud(GcloudAccount {
            service_account: "publisher@other-project.iam.gserviceaccount.com".into(),
            gcloud: GcloudAccount::default_program(),
        });
        assert_eq!(gcloud.project().as_deref(), Some("other-project"));
        assert!(gcloud.masked_account().starts_with("pu***@"));
        // Источники строятся без сети и без запуска gcloud.
        token_source(&key, SCOPES).unwrap();
        token_source(&gcloud, SCOPES).unwrap();
        assert!(token_source(&key, &[]).is_err());
        let bad = Credentials::Gcloud(GcloudAccount {
            service_account: "user@example.com".into(),
            gcloud: GcloudAccount::default_program(),
        });
        assert!(token_source(&bad, SCOPES).is_err());
    }

    #[test]
    fn oauth_sources_need_granted_scopes() {
        let credential = crate::testing::user_credential(SCOPES);
        let oauth = Credentials::OAuth(credential);
        assert!(oauth.masked_account().contains("OAuth client"));
        assert!(!oauth.masked_account().contains("testclient"));
        assert_eq!(oauth.project().as_deref(), Some("test-project"));
        token_source(&oauth, SCOPES).unwrap();
        token_source(&oauth, &SCOPES[..1]).unwrap();
        let cloud = "https://www.googleapis.com/auth/cloud-platform";
        let err = token_source(&oauth, &[SCOPES[0], cloud]).unwrap_err();
        let text = err.to_string();
        assert!(text.contains(cloud), "{text}");
        assert!(text.contains(&format!("--oauth-scope {cloud}")), "{text}");
        assert!(token_source(&oauth, &[]).is_err());
    }

    #[tokio::test]
    async fn service_sources_have_their_own_scopes() {
        use play_console_api::executor::{ANDROID_DEVELOPER_CONSOLE, FIREBASE_APP_DISTRIBUTION};
        use play_console_api::oauth::{SCOPE_ANDROID_DEVELOPER_CONSOLE, SCOPE_CLOUD_PLATFORM};

        // Ключ сервисного аккаунта: источник Firebase есть, Android Developer Console —
        // нет (Google принимает там только вход пользователя).
        let key = Credentials::ServiceAccount(generated_key("test-project"));
        let sources = service_token_sources(&key);
        assert_eq!(
            sources.keys().map(String::as_str).collect::<Vec<_>>(),
            [ANDROID_DEVELOPER_CONSOLE, FIREBASE_APP_DISTRIBUTION]
        );
        let err = sources[ANDROID_DEVELOPER_CONSOLE]
            .token()
            .await
            .unwrap_err();
        let text = err.to_string();
        assert!(
            text.contains("only the sign-in of your Google account"),
            "{text}"
        );
        assert!(
            text.contains(&format!("--oauth-scope {SCOPE_ANDROID_DEVELOPER_CONSOLE}")),
            "{text}"
        );

        // Вход через OAuth-клиент без области cloud-platform: источник Firebase есть, но
        // выдаёт понятную ошибку без сети.
        let oauth = Credentials::OAuth(crate::testing::user_credential(SCOPES));
        let sources = service_token_sources(&oauth);
        let err = sources[FIREBASE_APP_DISTRIBUTION]
            .token()
            .await
            .unwrap_err();
        let text = err.to_string();
        assert!(
            text.contains(&format!("--oauth-scope {SCOPE_CLOUD_PLATFORM}")),
            "{text}"
        );

        // Вход с областями обоих отдельных сервисов: оба источника строятся.
        let mut granted = SCOPES.to_vec();
        granted.push(SCOPE_CLOUD_PLATFORM);
        granted.push(SCOPE_ANDROID_DEVELOPER_CONSOLE);
        let oauth = Credentials::OAuth(crate::testing::user_credential(&granted));
        let sources = service_token_sources(&oauth);
        assert!(sources[FIREBASE_APP_DISTRIBUTION].known_tokens().is_empty());
        assert!(sources[ANDROID_DEVELOPER_CONSOLE].known_tokens().is_empty());
        // Общий источник по-прежнему просит только области Google Play.
        token_source(&oauth, SCOPES).unwrap();
    }
}
