//! Проверка учётных данных профиля (ключ сервисного аккаунта, gcloud impersonation, вход
//! через OAuth-клиент):
//! пробное получение access token и запрос `GET /v1beta1/apps:search` к Play Developer
//! Reporting API через общий исполнитель. Источник токенов — тот же, что у `serve`
//! ([`crate::credentials::token_source`]).
//!
//! Токен получается в памяти только на время проверки; ни он, ни ключ не попадают в
//! вывод. Из ответа берётся только число приложений, без их имён.

use std::fmt;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, anyhow};
use play_console_api::executor::{
    ApiClient, ApiError, ApiRequest, ClientConfig, PLAYDEVELOPERREPORTING, ResponseBody,
    RetryPolicy, ServiceHosts,
};
use play_console_api::oauth::{SCOPES, TokenError};
use play_console_api::{HttpMethod, ServiceAccountKey};

use crate::credentials::{Credentials, TokenEndpoints, token_source_with};

/// Метод discovery проверочного запроса.
const CHECK_OPERATION: &str = "playdeveloperreporting.apps.search";

/// Путь проверочного запроса, если таблица операций его ещё не содержит.
pub const CHECK_PATH: &str = "/v1beta1/apps:search";

/// Размер страницы проверочного запроса.
const CHECK_PAGE_SIZE: usize = 100;

/// Таймаут проверочного запроса.
const CHECK_TIMEOUT: Duration = Duration::from_secs(30);

/// Путь проверочного запроса: из таблицы операций, если она уже есть.
fn check_path() -> &'static str {
    play_console_api::spec::operations()
        .iter()
        .find(|op| op.operation_id == CHECK_OPERATION)
        .map_or(CHECK_PATH, |op| op.path)
}

/// Проверочный запрос, как его видит пользователь.
pub fn check_request() -> String {
    format!("GET {}", check_path())
}

/// Результат успешной проверки: только статус и число приложений, без данных кабинета.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CheckOutcome {
    pub status: u16,
    /// Сколько приложений видит сервисный аккаунт на первой странице.
    pub apps: usize,
    /// Есть следующая страница: приложений больше, чем `apps`.
    pub more: bool,
}

impl fmt::Display for CheckOutcome {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "access token issued; {} returned HTTP {}, ",
            check_request(),
            self.status
        )?;
        match (self.apps, self.more) {
            (count, true) => write!(f, "the account sees more than {count} apps"),
            (1, false) => write!(f, "the account sees 1 app"),
            (count, false) => write!(f, "the account sees {count} apps"),
        }
    }
}

/// Проверка учётных данных. В тестах подменяется, чтобы не ходить в сеть.
pub trait KeyVerifier {
    async fn check(&self, key: &ServiceAccountKey) -> anyhow::Result<CheckOutcome>;

    /// Проверка учётных данных любого типа; по умолчанию поддерживается только ключ.
    async fn check_credentials(&self, credentials: &Credentials) -> anyhow::Result<CheckOutcome> {
        match credentials {
            Credentials::ServiceAccount(key) => self.check(key).await,
            Credentials::Gcloud(_) | Credentials::OAuth(_) => {
                Err(anyhow!("this check supports only service account keys"))
            }
        }
    }
}

/// Проверка через настоящие сервер токенов и Reporting API (или их подмену на loopback).
#[derive(Debug, Clone)]
pub struct ApiVerifier {
    endpoints: TokenEndpoints,
    services: ServiceHosts,
}

impl ApiVerifier {
    /// Проверка через настоящий Google.
    pub fn new() -> anyhow::Result<Self> {
        Ok(Self {
            endpoints: TokenEndpoints::default(),
            services: ServiceHosts::defaults()?,
        })
    }

    /// Проверка через локальный сервер (тесты): токен — `<base>/token`, API — `<base>`.
    #[cfg(test)]
    pub fn with_base_url(base: &str) -> anyhow::Result<Self> {
        Ok(Self {
            endpoints: TokenEndpoints {
                token_url: Some(format!("{base}/token")),
                revoke_url: Some(format!("{base}/revoke")),
                auth_url: Some(format!("{base}/auth")),
            },
            services: ServiceHosts::all_at(base)?,
        })
    }
}

impl KeyVerifier for ApiVerifier {
    async fn check(&self, key: &ServiceAccountKey) -> anyhow::Result<CheckOutcome> {
        self.check_credentials(&Credentials::ServiceAccount(key.clone()))
            .await
    }

    async fn check_credentials(&self, credentials: &Credentials) -> anyhow::Result<CheckOutcome> {
        let tokens = token_source_with(credentials, SCOPES, &self.endpoints)
            .map_err(|err| describe_token_failure(&err, credentials))?;
        // Сначала токен отдельно: так отказ сервера токенов не путается с отказом API.
        tokens
            .token()
            .await
            .map_err(|err| describe_token_failure(&err, credentials))?;

        let config = ClientConfig {
            services: self.services.clone(),
            tokens: Some(Arc::clone(&tokens)),
            service_tokens: Default::default(),
            timeout: CHECK_TIMEOUT,
            max_response_bytes: 1024 * 1024,
            retry: RetryPolicy {
                max_retries: 1,
                ..RetryPolicy::default()
            },
        };
        let client = ApiClient::new(config).context("cannot create the API client")?;
        let request = ApiRequest::new(PLAYDEVELOPERREPORTING, HttpMethod::Get, check_path())
            .with_query("pageSize", CHECK_PAGE_SIZE.to_string());
        let response = client
            .execute(request)
            .await
            .map_err(|err| describe_failure(&err, credentials))?;
        let apps = match &response.body {
            ResponseBody::Json(body) => body
                .get("apps")
                .and_then(serde_json::Value::as_array)
                .map_or(0, Vec::len),
            _ => 0,
        };
        Ok(CheckOutcome {
            status: response.status,
            apps,
            more: response.next_page_token.is_some(),
        })
    }
}

fn describe_token_failure(err: &TokenError, credentials: &Credentials) -> anyhow::Error {
    match (err, credentials) {
        (TokenError::Transport(_), _) => anyhow!("{err}"),
        (_, Credentials::ServiceAccount(_)) => {
            anyhow!("could not get an access token for the service account: {err}")
        }
        (_, Credentials::Gcloud(_)) => {
            anyhow!("could not get an access token through gcloud impersonation: {err}")
        }
        (_, Credentials::OAuth(_)) => {
            anyhow!("could not get an access token for your Google account: {err}")
        }
    }
}

/// Понятная ошибка проверки. Тексты исполнителя уже без токена.
fn describe_failure(err: &ApiError, credentials: &Credentials) -> anyhow::Error {
    let request = check_request();
    let project = credentials
        .project()
        .unwrap_or_else(|| "of the service account".to_owned());
    if let Credentials::OAuth(credential) = credentials {
        return describe_oauth_failure(err, credential.client().project_id());
    }
    match err.http() {
        Some(http)
            if http.has_reason("SERVICE_DISABLED") || http.has_reason("accessNotConfigured") =>
        {
            anyhow!(
                "the Google Play Developer Reporting API is not enabled in Google Cloud project \
                 `{project}` ({request}: HTTP {}). Enable the Google Play Android Developer API \
                 and the Google Play Developer Reporting API in the project (APIs & Services > \
                 Library), wait a few minutes and try again. Details: {err}",
                http.status
            )
        }
        Some(http) if http.status == 403 => anyhow!(
            "the service account has no access to Play Console ({request}: HTTP 403). Invite \
             {} in Play Console (Users and permissions > Invite new users) and grant it access \
             to the apps; also enable the Google Play Android Developer API and the Google Play \
             Developer Reporting API in Google Cloud project `{project}`. Details: {err}",
            credentials.masked_account()
        ),
        Some(http) if http.status == 401 => anyhow!(
            "Google rejected the access token of the service account ({request}: HTTP 401). \
             Check that the service account and its key are enabled. Details: {err}"
        ),
        _ => anyhow!("{request} failed: {err}"),
    }
}

/// Понятная ошибка проверки входа через OAuth-клиент: доступ даёт приглашение вашего
/// Google-аккаунта в Play Console, а API включаются в проекте OAuth-клиента.
fn describe_oauth_failure(err: &ApiError, project: Option<&str>) -> anyhow::Error {
    let request = check_request();
    let project = project.map_or_else(
        || "of the OAuth client".to_owned(),
        |project| format!("`{project}`"),
    );
    match err.http() {
        Some(http)
            if http.has_reason("SERVICE_DISABLED") || http.has_reason("accessNotConfigured") =>
        {
            anyhow!(
                "the Google Play Developer Reporting API is not enabled in Google Cloud project \
                 {project} of the OAuth client ({request}: HTTP {}). Enable the Google Play \
                 Android Developer API and the Google Play Developer Reporting API in that \
                 project (APIs & Services > Library), wait a few minutes and try again. \
                 Details: {err}",
                http.status
            )
        }
        Some(http) if http.status == 403 => anyhow!(
            "your Google account has no access to Play Console through this OAuth client \
             ({request}: HTTP 403). Sign in with a Google account that is a user of the Play \
             Console developer account, and enable the Google Play Android Developer API and \
             the Google Play Developer Reporting API in Google Cloud project {project}. \
             Details: {err}"
        ),
        Some(http) if http.status == 401 => anyhow!(
            "Google rejected the access token of your Google account ({request}: HTTP 401). \
             Sign in again. Details: {err}"
        ),
        _ => anyhow!("{request} failed: {err}"),
    }
}

#[cfg(test)]
pub mod testing {
    use super::*;

    /// Проверка без сети: принимает только ключ проекта `valid_project`.
    #[derive(Debug)]
    pub struct FakeVerifier {
        pub valid_project: String,
    }

    impl KeyVerifier for FakeVerifier {
        async fn check(&self, key: &ServiceAccountKey) -> anyhow::Result<CheckOutcome> {
            self.check_credentials(&Credentials::ServiceAccount(key.clone()))
                .await
        }

        async fn check_credentials(
            &self,
            credentials: &Credentials,
        ) -> anyhow::Result<CheckOutcome> {
            if credentials.project().as_deref() == Some(self.valid_project.as_str()) {
                Ok(CheckOutcome {
                    status: 200,
                    apps: 2,
                    more: false,
                })
            } else {
                Err(anyhow!(
                    "the service account has no access to Play Console ({}: HTTP 403)",
                    check_request()
                ))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;
    use wiremock::matchers::{method, path, query_param};
    use wiremock::{Mock, MockServer, Request, ResponseTemplate};

    use super::*;
    use crate::testing::generated_key;

    async fn mount_token(server: &MockServer) {
        Mock::given(method("POST"))
            .and(path("/token"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "access_token": "ya29.verify-token-value",
                "expires_in": 3599,
                "token_type": "Bearer"
            })))
            .mount(server)
            .await;
    }

    #[tokio::test]
    async fn checks_with_a_token_and_counts_apps() {
        let server = MockServer::start().await;
        mount_token(&server).await;
        Mock::given(method("GET"))
            .and(path(CHECK_PATH))
            .and(query_param("pageSize", "100"))
            .respond_with(|req: &Request| {
                let auth = req.headers.get("authorization").unwrap().to_str().unwrap();
                assert_eq!(auth, "Bearer ya29.verify-token-value");
                ResponseTemplate::new(200).set_body_json(json!({
                    "apps": [{"name": "apps/a", "packageName": "a"}, {"name": "apps/b"}],
                    "nextPageToken": "next"
                }))
            })
            .expect(1)
            .mount(&server)
            .await;
        let outcome = ApiVerifier::with_base_url(&server.uri())
            .unwrap()
            .check(&generated_key("test-project"))
            .await
            .unwrap();
        assert_eq!(
            outcome,
            CheckOutcome {
                status: 200,
                apps: 2,
                more: true
            }
        );
        assert_eq!(
            outcome.to_string(),
            "access token issued; GET /v1beta1/apps:search returned HTTP 200, the account \
             sees more than 2 apps"
        );
    }

    #[tokio::test]
    async fn explains_missing_access_and_disabled_api() {
        let server = MockServer::start().await;
        mount_token(&server).await;
        Mock::given(path(CHECK_PATH))
            .respond_with(ResponseTemplate::new(403).set_body_json(json!({"error": {
                "code": 403, "message": "The caller does not have permission",
                "status": "PERMISSION_DENIED"
            }})))
            .up_to_n_times(1)
            .mount(&server)
            .await;
        Mock::given(path(CHECK_PATH))
            .respond_with(ResponseTemplate::new(403).set_body_json(json!({"error": {
                "code": 403, "message": "API has not been used in project 1 before or it is disabled.",
                "status": "PERMISSION_DENIED",
                "details": [{"@type": "type.googleapis.com/google.rpc.ErrorInfo",
                             "reason": "SERVICE_DISABLED"}]
            }})))
            .mount(&server)
            .await;
        let verifier = ApiVerifier::with_base_url(&server.uri()).unwrap();
        let key = generated_key("test-project");
        let err = verifier.check(&key).await.unwrap_err().to_string();
        assert!(err.contains("Invite pu***@test-project.iam"), "{err}");
        assert!(err.contains("Users and permissions"), "{err}");
        assert!(!err.contains("ya29"), "{err}");
        let err = verifier.check(&key).await.unwrap_err().to_string();
        assert!(
            err.contains("is not enabled in Google Cloud project `test-project`"),
            "{err}"
        );
    }

    #[tokio::test]
    async fn token_rejection_is_reported_before_the_api_call() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/token"))
            .respond_with(ResponseTemplate::new(400).set_body_json(json!({
                "error": "invalid_grant", "error_description": "Invalid JWT Signature."
            })))
            .mount(&server)
            .await;
        let err = ApiVerifier::with_base_url(&server.uri())
            .unwrap()
            .check(&generated_key("test-project"))
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("could not get an access token"), "{err}");
        assert!(err.contains("invalid_grant"), "{err}");
        let requests = server.received_requests().await.unwrap();
        assert!(requests.iter().all(|r| r.url.path() == "/token"));
    }

    /// gcloud impersonation: токен печатает поддельный gcloud, ключа нет.
    #[cfg(unix)]
    #[tokio::test]
    async fn checks_gcloud_impersonation() {
        use crate::credentials::GcloudAccount;
        use crate::testing::{fake_gcloud, service_account};

        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path(CHECK_PATH))
            .respond_with(|req: &Request| {
                let auth = req.headers.get("authorization").unwrap().to_str().unwrap();
                assert_eq!(auth, "Bearer ya29.gcloud-verify-token");
                ResponseTemplate::new(200).set_body_json(json!({"apps": [{"name": "apps/a"}]}))
            })
            .expect(1)
            .mount(&server)
            .await;
        let dir = tempfile::tempdir().unwrap();
        let credentials = Credentials::Gcloud(GcloudAccount {
            service_account: service_account("test-project"),
            gcloud: fake_gcloud(dir.path(), "ya29.gcloud-verify-token"),
        });
        let verifier = ApiVerifier::with_base_url(&server.uri()).unwrap();
        let outcome = verifier.check_credentials(&credentials).await.unwrap();
        assert_eq!(outcome.apps, 1);
        // gcloud получил все области сервера одним аргументом.
        let args = std::fs::read_to_string(dir.path().join("args.txt")).unwrap();
        assert!(
            args.contains(&format!("--scopes={}", SCOPES.join(","))),
            "{args}"
        );
        // Токена в сервере токенов не просили.
        let requests = server.received_requests().await.unwrap();
        assert!(requests.iter().all(|r| r.url.path() == CHECK_PATH));

        // Нет gcloud — понятная ошибка до запроса к API.
        let missing = Credentials::Gcloud(GcloudAccount {
            service_account: service_account("test-project"),
            gcloud: dir.path().join("missing"),
        });
        let err = verifier.check_credentials(&missing).await.unwrap_err();
        let text = format!("{err:#}");
        assert!(text.contains("through gcloud impersonation"), "{text}");
        assert!(text.contains("was not found"), "{text}");
    }

    /// Вход через OAuth-клиент: токен по refresh token, подсказки про Google-аккаунт.
    #[tokio::test]
    async fn checks_oauth_sign_ins() {
        use wiremock::matchers::body_string_contains;

        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/token"))
            .and(body_string_contains("grant_type=refresh_token"))
            .and(body_string_contains("refresh_token=test-refresh-token"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "access_token": "ya29.user-verify-token",
                "expires_in": 3599,
                "token_type": "Bearer"
            })))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path(CHECK_PATH))
            .respond_with(|req: &Request| {
                let auth = req.headers.get("authorization").unwrap().to_str().unwrap();
                assert_eq!(auth, "Bearer ya29.user-verify-token");
                ResponseTemplate::new(200).set_body_json(json!({"apps": [{"name": "apps/a"}]}))
            })
            .up_to_n_times(1)
            .mount(&server)
            .await;
        Mock::given(path(CHECK_PATH))
            .respond_with(ResponseTemplate::new(403).set_body_json(json!({"error": {
                "code": 403, "message": "The caller does not have permission",
                "status": "PERMISSION_DENIED"
            }})))
            .mount(&server)
            .await;
        let verifier = ApiVerifier::with_base_url(&server.uri()).unwrap();
        let credentials = Credentials::OAuth(crate::testing::user_credential(SCOPES));
        let outcome = verifier.check_credentials(&credentials).await.unwrap();
        assert_eq!(outcome.apps, 1);
        let err = verifier
            .check_credentials(&credentials)
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("your Google account has no access"), "{err}");
        assert!(!err.contains("ya29"), "{err}");

        // Вход без нужных областей — ошибка до сети.
        let narrow = Credentials::OAuth(crate::testing::user_credential(&SCOPES[..1]));
        let err = format!(
            "{:#}",
            verifier.check_credentials(&narrow).await.unwrap_err()
        );
        assert!(err.contains("--oauth-scope"), "{err}");
    }

    #[tokio::test]
    async fn transport_errors_are_reported() {
        // Порт 9 (discard) на localhost закрыт: соединение не устанавливается.
        let err = ApiVerifier::with_base_url("http://127.0.0.1:9")
            .unwrap()
            .check(&generated_key("test-project"))
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("could not reach"), "{err}");
    }
}
