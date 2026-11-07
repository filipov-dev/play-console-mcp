//! Проверка ключа сервисного аккаунта: пробное получение access token и запрос
//! `GET /v1beta1/apps:search` к Play Developer Reporting API через общий исполнитель.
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
use play_console_api::oauth::{SCOPES, TokenError, TokenSource};
use play_console_api::{CachedTokens, HttpMethod, ServiceAccountFetcher, ServiceAccountKey};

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
            (count, true) => write!(f, "the service account sees more than {count} apps"),
            (1, false) => write!(f, "the service account sees 1 app"),
            (count, false) => write!(f, "the service account sees {count} apps"),
        }
    }
}

/// Проверка ключа. В тестах подменяется, чтобы не ходить в сеть.
pub trait KeyVerifier {
    async fn check(&self, key: &ServiceAccountKey) -> anyhow::Result<CheckOutcome>;
}

/// Проверка через настоящие сервер токенов и Reporting API (или их подмену на loopback).
#[derive(Debug, Clone)]
pub struct ApiVerifier {
    token_url: Option<String>,
    services: ServiceHosts,
}

impl ApiVerifier {
    /// Проверка через настоящий Google.
    pub fn new() -> anyhow::Result<Self> {
        Ok(Self {
            token_url: None,
            services: ServiceHosts::defaults()?,
        })
    }

    /// Проверка через локальный сервер (тесты): токен — `<base>/token`, API — `<base>`.
    #[cfg(test)]
    pub fn with_base_url(base: &str) -> anyhow::Result<Self> {
        Ok(Self {
            token_url: Some(format!("{base}/token")),
            services: ServiceHosts::all_at(base)?,
        })
    }
}

impl KeyVerifier for ApiVerifier {
    async fn check(&self, key: &ServiceAccountKey) -> anyhow::Result<CheckOutcome> {
        let mut fetcher = ServiceAccountFetcher::new(key.clone(), SCOPES)?;
        if let Some(url) = &self.token_url {
            fetcher = fetcher.with_token_url(url)?;
        }
        let tokens = Arc::new(CachedTokens::new(fetcher));
        // Сначала токен отдельно: так отказ сервера токенов не путается с отказом API.
        tokens
            .token()
            .await
            .map_err(|err| describe_token_failure(&err))?;

        let config = ClientConfig {
            services: self.services.clone(),
            tokens: Some(tokens),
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
            .map_err(|err| describe_failure(&err, key))?;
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

fn describe_token_failure(err: &TokenError) -> anyhow::Error {
    match err {
        TokenError::Transport(_) => anyhow!("{err}"),
        _ => anyhow!("could not get an access token for the service account: {err}"),
    }
}

/// Понятная ошибка проверки. Тексты исполнителя уже без токена.
fn describe_failure(err: &ApiError, key: &ServiceAccountKey) -> anyhow::Error {
    let request = check_request();
    let project = key.project_id().as_str();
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
            key.client_email().masked()
        ),
        Some(http) if http.status == 401 => anyhow!(
            "Google rejected the access token of the service account ({request}: HTTP 401). \
             Check that the service account and its key are enabled. Details: {err}"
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
            if key.project_id().as_str() == self.valid_project {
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
            "access token issued; GET /v1beta1/apps:search returned HTTP 200, the service \
             account sees more than 2 apps"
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
