//! Тесты исполнителя запросов и OAuth сервисного аккаунта на `wiremock`, без реальной сети.
//!
//! Ключ RSA генерируется в тесте; адрес сервисного аккаунта и проект — фиктивные.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant, UNIX_EPOCH};

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use play_console_api::executor::{
    ANDROIDPUBLISHER, ApiClient, ApiError, ApiRequest, ClientConfig, FIREBASE_APP_DISTRIBUTION,
    HttpError, PLAYDEVELOPERREPORTING, RequestBody, ResponseBody, RetryPolicy, ServiceHosts,
};
use play_console_api::external::{ExternalClient, ExternalRequest};
use play_console_api::oauth::{
    CachedTokens, JWT_BEARER_GRANT, ManualClock, SCOPES, ServiceAccountFetcher, StaticToken,
    TokenError, TokenSource, UnavailableTokens,
};
use play_console_api::{HttpMethod, ServiceAccountKey};
use rsa::pkcs1v15::{Signature, VerifyingKey};
use rsa::pkcs8::{EncodePrivateKey, LineEnding};
use rsa::sha2::Sha256;
use rsa::signature::Verifier;
use serde_json::{Value, json};
use wiremock::matchers::{body_string_contains, header, method, path, query_param};
use wiremock::{Mock, MockServer, Request, Respond, ResponseTemplate};

const EMAIL: &str = "publisher@test-project.iam.gserviceaccount.com";
const KEY_ID: &str = "0123456789abcdef0123456789abcdef01234567";
/// Начало отсчёта управляемых часов.
const START: u64 = 1_800_000_000;

/// Один ключ RSA 2048 на процесс тестов: генерация занимает заметное время.
fn rsa_key() -> &'static rsa::PrivateKey {
    static KEY: OnceLock<rsa::PrivateKey> = OnceLock::new();
    KEY.get_or_init(<rsa::PrivateKey as rsa::Generate>::generate)
}

fn key_json() -> Value {
    json!({
        "type": "service_account",
        "project_id": "test-project",
        "private_key_id": KEY_ID,
        "private_key": rsa_key().to_pkcs8_pem(LineEnding::LF).unwrap().to_string(),
        "client_email": EMAIL,
        "client_id": "100000000000000000000",
        "token_uri": "https://oauth2.googleapis.com/token"
    })
}

fn service_account() -> ServiceAccountKey {
    ServiceAccountKey::parse(&key_json().to_string()).unwrap()
}

fn clock() -> Arc<ManualClock> {
    Arc::new(ManualClock::new(UNIX_EPOCH + Duration::from_secs(START)))
}

fn retry() -> RetryPolicy {
    RetryPolicy {
        max_retries: 2,
        default_delay: Duration::from_millis(10),
        max_delay: Duration::from_secs(5),
    }
}

fn config(server: &MockServer, tokens: Arc<dyn TokenSource>) -> ClientConfig {
    ClientConfig {
        services: ServiceHosts::all_at(&server.uri()).unwrap(),
        tokens: Some(tokens),
        service_tokens: Default::default(),
        timeout: Duration::from_secs(5),
        max_response_bytes: 64 * 1024,
        retry: retry(),
    }
}

/// Сервер токенов на `wiremock`: выдаёт `ya29.test-<n>` с номером запроса.
struct TokenEndpoint {
    calls: Arc<AtomicUsize>,
    expires_in: u64,
    delay: Duration,
}

impl Respond for TokenEndpoint {
    fn respond(&self, _request: &Request) -> ResponseTemplate {
        let n = self.calls.fetch_add(1, Ordering::SeqCst) + 1;
        ResponseTemplate::new(200)
            .set_body_json(json!({
                "access_token": format!("ya29.test-token-{n}"),
                "expires_in": self.expires_in,
                "token_type": "Bearer"
            }))
            .set_delay(self.delay)
    }
}

async fn mount_token_endpoint(server: &MockServer, delay: Duration) -> Arc<AtomicUsize> {
    let calls = Arc::new(AtomicUsize::new(0));
    Mock::given(method("POST"))
        .and(path("/token"))
        .respond_with(TokenEndpoint {
            calls: calls.clone(),
            expires_in: 3599,
            delay,
        })
        .mount(server)
        .await;
    calls
}

/// Клиент с ключом, сгенерированным в тесте, сервером токенов на `wiremock` и
/// управляемыми часами.
struct Setup {
    clock: Arc<ManualClock>,
    tokens: Arc<CachedTokens>,
    token_calls: Arc<AtomicUsize>,
    client: ApiClient,
}

async fn setup(server: &MockServer) -> Setup {
    let token_calls = mount_token_endpoint(server, Duration::ZERO).await;
    let clock = clock();
    let fetcher = ServiceAccountFetcher::new(service_account(), SCOPES)
        .unwrap()
        .with_token_url(&format!("{}/token", server.uri()))
        .unwrap()
        .with_clock(clock.clone());
    let tokens = Arc::new(CachedTokens::with_clock(fetcher, clock.clone()));
    let client = ApiClient::new(config(server, tokens.clone())).unwrap();
    Setup {
        clock,
        tokens,
        token_calls,
        client,
    }
}

fn get(path: &str) -> ApiRequest {
    ApiRequest::new(ANDROIDPUBLISHER, HttpMethod::Get, path)
}

fn http_error(err: ApiError) -> HttpError {
    match err {
        ApiError::Http(e) => *e,
        other => panic!("expected Http, got {other:?}"),
    }
}

fn bearer(request: &Request) -> String {
    let value = request
        .headers
        .get("authorization")
        .unwrap()
        .to_str()
        .unwrap();
    value.strip_prefix("Bearer ").unwrap().to_owned()
}

/// Значение поля формы `application/x-www-form-urlencoded`.
fn form_field(request: &Request, name: &str) -> String {
    url::form_urlencoded::parse(&request.body)
        .find(|(key, _)| key == name)
        .map(|(_, value)| value.into_owned())
        .unwrap()
}

/// Проверяет подпись JWT открытым ключом тестового ключа и возвращает (header, claims).
fn verify_jwt(token: &str) -> (Value, Value) {
    let parts: Vec<&str> = token.split('.').collect();
    assert_eq!(parts.len(), 3, "{token}");
    let decode = |part: &str| URL_SAFE_NO_PAD.decode(part).unwrap();
    let signature = Signature::try_from(decode(parts[2]).as_slice()).unwrap();
    let verifying = VerifyingKey::<Sha256>::new(rsa_key().to_public_key());
    let signed = format!("{}.{}", parts[0], parts[1]);
    verifying
        .verify(signed.as_bytes(), &signature)
        .expect("JWT signature must verify with the public key");
    // Подпись не подходит к другому тексту.
    assert!(verifying.verify(b"other", &signature).is_err());
    (
        serde_json::from_slice(&decode(parts[0])).unwrap(),
        serde_json::from_slice(&decode(parts[1])).unwrap(),
    )
}

#[tokio::test]
async fn exchanges_signed_rs256_jwt_and_sends_bearer_token() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path(
            "/androidpublisher/v3/applications/com.example.app/edits/1",
        ))
        .and(header(
            "user-agent",
            concat!("play-console-mcp/", env!("CARGO_PKG_VERSION")),
        ))
        .and(header("authorization", "Bearer ya29.test-token-1"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"id": "1"})))
        .expect(1)
        .mount(&server)
        .await;
    let s = setup(&server).await;

    let response = s
        .client
        .execute(get(
            "/androidpublisher/v3/applications/com.example.app/edits/1",
        ))
        .await
        .unwrap();
    assert_eq!(response.status, 200);
    assert_eq!(response.body, ResponseBody::Json(json!({"id": "1"})));
    assert_eq!(response.next_page_token, None);

    let requests = server.received_requests().await.unwrap();
    let token_request = requests.iter().find(|r| r.url.path() == "/token").unwrap();
    assert_eq!(
        token_request.headers.get("content-type").unwrap(),
        "application/x-www-form-urlencoded"
    );
    assert_eq!(form_field(token_request, "grant_type"), JWT_BEARER_GRANT);
    let (header, claims) = verify_jwt(&form_field(token_request, "assertion"));
    assert_eq!(header, json!({"alg": "RS256", "typ": "JWT", "kid": KEY_ID}));
    assert_eq!(
        claims,
        json!({
            "iss": EMAIL,
            "scope": "https://www.googleapis.com/auth/androidpublisher \
                      https://www.googleapis.com/auth/playdeveloperreporting \
                      https://www.googleapis.com/auth/games \
                      https://www.googleapis.com/auth/devstorage.read_only",
            "aud": "https://oauth2.googleapis.com/token",
            "iat": START,
            "exp": START + 3600
        })
    );
}

#[tokio::test]
async fn token_is_cached_and_refreshed_before_expiry() {
    let server = MockServer::start().await;
    Mock::given(path("/androidpublisher/v3/x"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({})))
        .mount(&server)
        .await;
    let s = setup(&server).await;

    s.client
        .execute(get("/androidpublisher/v3/x"))
        .await
        .unwrap();
    // Через 50 минут до истечения (3599 с) больше 5 минут: тот же токен.
    s.clock.advance(Duration::from_secs(50 * 60));
    s.client
        .execute(get("/androidpublisher/v3/x"))
        .await
        .unwrap();
    assert_eq!(s.token_calls.load(Ordering::SeqCst), 1);
    // Ещё 5 минут: до истечения меньше 5 минут — новый токен.
    s.clock.advance(Duration::from_secs(5 * 60));
    s.client
        .execute(get("/androidpublisher/v3/x"))
        .await
        .unwrap();
    assert_eq!(s.token_calls.load(Ordering::SeqCst), 2);
    // Часы отвели назад раньше получения токена — тоже новый.
    s.clock.set(UNIX_EPOCH + Duration::from_secs(START));
    s.client
        .execute(get("/androidpublisher/v3/x"))
        .await
        .unwrap();
    assert_eq!(s.token_calls.load(Ordering::SeqCst), 3);

    let bearers: Vec<String> = server
        .received_requests()
        .await
        .unwrap()
        .iter()
        .filter(|r| r.url.path() != "/token")
        .map(bearer)
        .collect();
    assert_eq!(
        bearers,
        [
            "ya29.test-token-1",
            "ya29.test-token-1",
            "ya29.test-token-2",
            "ya29.test-token-3"
        ]
    );
    // Известные токены — для вырезания из текстов.
    assert_eq!(s.tokens.known_tokens().len(), 3);
}

#[tokio::test]
async fn parallel_requests_wait_for_one_refresh() {
    let server = MockServer::start().await;
    let calls = mount_token_endpoint(&server, Duration::from_millis(200)).await;
    let fetcher = ServiceAccountFetcher::new(service_account(), SCOPES)
        .unwrap()
        .with_token_url(&format!("{}/token", server.uri()))
        .unwrap();
    let tokens = Arc::new(CachedTokens::new(fetcher));
    let tasks: Vec<_> = (0..8)
        .map(|_| {
            let tokens = tokens.clone();
            tokio::spawn(async move { tokens.token().await.unwrap().expose().to_owned() })
        })
        .collect();
    for task in tasks {
        assert_eq!(task.await.unwrap(), "ya29.test-token-1");
    }
    assert_eq!(calls.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn unauthorized_is_retried_once_with_a_new_token() {
    let server = MockServer::start().await;
    Mock::given(path("/androidpublisher/v3/x"))
        .and(header("authorization", "Bearer ya29.test-token-1"))
        .respond_with(ResponseTemplate::new(401).set_body_json(json!({"error": {
            "code": 401, "message": "Request had invalid authentication credentials.",
            "status": "UNAUTHENTICATED"
        }})))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(path("/androidpublisher/v3/x"))
        .and(header("authorization", "Bearer ya29.test-token-2"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"ok": true})))
        .expect(1)
        .mount(&server)
        .await;
    let s = setup(&server).await;
    // POST тоже повторяется: при 401 запрос не выполнялся.
    let request = ApiRequest::new(ANDROIDPUBLISHER, HttpMethod::Post, "/androidpublisher/v3/x");
    let response = s.client.execute(request).await.unwrap();
    assert_eq!(response.body, ResponseBody::Json(json!({"ok": true})));
    assert_eq!(s.token_calls.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn repeated_unauthorized_is_reported() {
    let server = MockServer::start().await;
    Mock::given(path("/androidpublisher/v3/x"))
        .respond_with(ResponseTemplate::new(401).set_body_json(json!({"error": {
            "code": 401, "message": "Request had invalid authentication credentials.",
            "status": "UNAUTHENTICATED"
        }})))
        .expect(2)
        .mount(&server)
        .await;
    let s = setup(&server).await;
    let err = http_error(
        s.client
            .execute(get("/androidpublisher/v3/x"))
            .await
            .unwrap_err(),
    );
    assert_eq!(err.status, 401);
    assert_eq!(err.error_status.as_deref(), Some("UNAUTHENTICATED"));
    assert_eq!(s.token_calls.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn retries_429_and_503_then_succeeds() {
    let server = MockServer::start().await;
    Mock::given(path("/androidpublisher/v3/x"))
        .respond_with(ResponseTemplate::new(429).insert_header("retry-after", "0"))
        .up_to_n_times(1)
        .mount(&server)
        .await;
    Mock::given(path("/androidpublisher/v3/x"))
        .respond_with(ResponseTemplate::new(503))
        .up_to_n_times(1)
        .mount(&server)
        .await;
    Mock::given(path("/androidpublisher/v3/x"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"ok": 1})))
        .mount(&server)
        .await;
    let s = setup(&server).await;
    let response = s
        .client
        .execute(get("/androidpublisher/v3/x"))
        .await
        .unwrap();
    assert_eq!(response.body, ResponseBody::Json(json!({"ok": 1})));
    assert_eq!(s.token_calls.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn quota_errors_are_retried_for_any_method() {
    let server = MockServer::start().await;
    Mock::given(path("/androidpublisher/v3/x"))
        .respond_with(ResponseTemplate::new(403).set_body_json(json!({"error": {
            "code": 403, "message": "Rate limit exceeded.",
            "errors": [{"reason": "userRateLimitExceeded", "domain": "usageLimits"}]
        }})))
        .up_to_n_times(1)
        .mount(&server)
        .await;
    Mock::given(path("/androidpublisher/v3/x"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({})))
        .mount(&server)
        .await;
    let s = setup(&server).await;
    let request = ApiRequest::new(ANDROIDPUBLISHER, HttpMethod::Post, "/androidpublisher/v3/x");
    s.client.execute(request).await.unwrap();
}

#[tokio::test]
async fn retries_are_bounded_and_report_retry_after() {
    let server = MockServer::start().await;
    Mock::given(path("/androidpublisher/v3/limited"))
        .respond_with(ResponseTemplate::new(503))
        .expect(3)
        .mount(&server)
        .await;
    Mock::given(path("/androidpublisher/v3/later"))
        .respond_with(ResponseTemplate::new(429).insert_header("retry-after", "3600"))
        .expect(1)
        .mount(&server)
        .await;
    let s = setup(&server).await;
    let err = http_error(
        s.client
            .execute(get("/androidpublisher/v3/limited"))
            .await
            .unwrap_err(),
    );
    assert_eq!(err.status, 503);

    // Пауза больше max_delay: повтора нет, ошибка сразу и с Retry-After.
    let started = Instant::now();
    let err = http_error(
        s.client
            .execute(get("/androidpublisher/v3/later"))
            .await
            .unwrap_err(),
    );
    assert!(started.elapsed() < Duration::from_secs(2));
    assert_eq!(err.retry_after, Some(3600));
    assert!(err.to_string().contains("retry after 3600 s"), "{err}");
}

#[tokio::test]
async fn server_errors_are_not_retried_for_post_unless_idempotent() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/androidpublisher/v3/edits"))
        .respond_with(ResponseTemplate::new(500))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/v1beta1/apps/com.example/crashRateMetricSet:query"))
        .respond_with(ResponseTemplate::new(503))
        .expect(3)
        .mount(&server)
        .await;
    let s = setup(&server).await;
    let post = ApiRequest::new(
        ANDROIDPUBLISHER,
        HttpMethod::Post,
        "/androidpublisher/v3/edits",
    );
    assert_eq!(
        s.client.execute(post).await.unwrap_err().status(),
        Some(500)
    );
    // Чтение через POST (`:query`) помечено идемпотентным и повторяется.
    let query = ApiRequest::new(
        PLAYDEVELOPERREPORTING,
        HttpMethod::Post,
        "/v1beta1/apps/com.example/crashRateMetricSet:query",
    )
    .with_json(json!({"timelineSpec": {}}))
    .idempotent(true);
    assert_eq!(
        s.client.execute(query).await.unwrap_err().status(),
        Some(503)
    );
}

#[tokio::test]
async fn formats_google_errors() {
    let server = MockServer::start().await;
    Mock::given(path("/v1beta1/apps:search"))
        .respond_with(ResponseTemplate::new(403).set_body_json(json!({"error": {
            "code": 403,
            "message": "Google Play Developer Reporting API has not been used in project 1 before or it is disabled.",
            "status": "PERMISSION_DENIED",
            "details": [
                {"@type": "type.googleapis.com/google.rpc.ErrorInfo", "reason": "SERVICE_DISABLED",
                 "domain": "googleapis.com"},
                {"@type": "type.googleapis.com/google.rpc.Help",
                 "links": [{"description": "Google developers console API activation",
                            "url": "https://console.developers.google.com/apis/api/playdeveloperreporting.googleapis.com/overview"}]}
            ]
        }})))
        .mount(&server)
        .await;
    Mock::given(path("/androidpublisher/v3/plain"))
        .respond_with(ResponseTemplate::new(502).set_body_string("<html>Bad Gateway</html>"))
        .mount(&server)
        .await;
    let s = setup(&server).await;
    let request = ApiRequest::new(
        PLAYDEVELOPERREPORTING,
        HttpMethod::Get,
        "/v1beta1/apps:search",
    );
    let err = http_error(s.client.execute(request).await.unwrap_err());
    assert!(err.has_reason("SERVICE_DISABLED"));
    let text = err.to_string();
    assert!(
        text.starts_with("Google API returned HTTP 403 Forbidden: PERMISSION_DENIED: Google Play"),
        "{text}"
    );
    assert!(text.contains("(reason: SERVICE_DISABLED)"), "{text}");
    assert!(
        text.contains("API activation: https://console.developers.google.com"),
        "{text}"
    );

    let request = ApiRequest::new(
        ANDROIDPUBLISHER,
        HttpMethod::Post,
        "/androidpublisher/v3/plain",
    );
    let err = http_error(s.client.execute(request).await.unwrap_err());
    assert_eq!(err.body, "<html>Bad Gateway</html>");
    assert!(
        err.to_string()
            .ends_with("Bad Gateway: <html>Bad Gateway</html>"),
        "{err}"
    );
}

#[tokio::test]
async fn pagination_and_repeated_query_parameters() {
    let server = MockServer::start().await;
    Mock::given(path(
        "/androidpublisher/v3/applications/com.example/reviews",
    ))
    .and(query_param("pageToken", "P2"))
    .respond_with(ResponseTemplate::new(200).set_body_json(json!({"reviews": [3]})))
    .mount(&server)
    .await;
    Mock::given(path(
        "/androidpublisher/v3/applications/com.example/reviews",
    ))
    .respond_with(ResponseTemplate::new(200).set_body_json(json!({
        "reviews": [1, 2],
        "tokenPagination": {"nextPageToken": "ignored"},
        "nextPageToken": "P2"
    })))
    .mount(&server)
    .await;
    let s = setup(&server).await;
    let request = get("/androidpublisher/v3/applications/com.example/reviews")
        .with_query_value("translationLanguage", &json!("de"))
        .unwrap()
        .with_query_value("track", &json!(["alpha", "beta & more"]))
        .unwrap()
        .with_query("maxResults", "2");
    let first = s.client.execute(request.clone()).await.unwrap();
    assert_eq!(first.next_page_token.as_deref(), Some("P2"));
    let second = s
        .client
        .execute(request.next_page(first.next_page_token.as_deref().unwrap()))
        .await
        .unwrap();
    assert_eq!(second.body, ResponseBody::Json(json!({"reviews": [3]})));
    assert_eq!(second.next_page_token, None);

    let requests = server.received_requests().await.unwrap();
    let api: Vec<&Request> = requests
        .iter()
        .filter(|r| r.url.path() != "/token")
        .collect();
    assert_eq!(
        api[0].url.query(),
        Some("translationLanguage=de&track=alpha&track=beta%20%26%20more&maxResults=2")
    );
    assert_eq!(
        api[1].url.query(),
        Some(
            "translationLanguage=de&track=alpha&track=beta%20%26%20more&maxResults=2&pageToken=P2"
        )
    );
}

#[tokio::test]
async fn sends_json_and_media_bodies() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1beta1/apps/com.example/crashRateMetricSet:query"))
        .and(header("content-type", "application/json"))
        .and(body_string_contains("\"pageSize\":10"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"rows": []})))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path(
            "/upload/androidpublisher/v3/applications/com.example/edits/1/listings/en-US/icon",
        ))
        .and(query_param("uploadType", "media"))
        .and(header("content-type", "image/png"))
        .respond_with(|req: &Request| {
            assert_eq!(req.body, b"\x89PNG");
            ResponseTemplate::new(200).set_body_json(json!({"image": {}}))
        })
        .expect(1)
        .mount(&server)
        .await;
    let s = setup(&server).await;
    // Тело строкой с JSON-объектом отправляется объектом.
    let query = ApiRequest::new(
        PLAYDEVELOPERREPORTING,
        HttpMethod::Post,
        "/v1beta1/apps/com.example/crashRateMetricSet:query",
    )
    .with_json(Value::String(r#"{"pageSize":10}"#.into()));
    s.client.execute(query).await.unwrap();
    let mut upload = ApiRequest::new(
        ANDROIDPUBLISHER,
        HttpMethod::Post,
        "/upload/androidpublisher/v3/applications/com.example/edits/1/listings/en-US/icon",
    )
    .with_query("uploadType", "media");
    upload.body = RequestBody::Bytes {
        bytes: b"\x89PNG".to_vec(),
        content_type: "image/png".into(),
    };
    s.client.execute(upload).await.unwrap();
}

#[tokio::test]
async fn rejects_absolute_paths_and_unknown_services_without_sending() {
    let server = MockServer::start().await;
    let s = setup(&server).await;
    for bad in [
        "https://evil.example/androidpublisher/v3/x",
        "//evil.example/x",
        "androidpublisher/v3/x",
        "/androidpublisher/v3/../x",
        "/androidpublisher/v3/%2e%2e/x",
        "/androidpublisher/v3/x?alt=media",
    ] {
        let err = s.client.execute(get(bad)).await.unwrap_err();
        assert!(matches!(err, ApiError::InvalidPath(_)), "{bad}: {err:?}");
    }
    let err = s
        .client
        .execute(ApiRequest::new("evil", HttpMethod::Get, "/x"))
        .await
        .unwrap_err();
    assert!(
        matches!(err, ApiError::UnknownService(ref name) if name == "evil"),
        "{err:?}"
    );
    assert!(server.received_requests().await.unwrap().is_empty());

    // Без учётных данных ничего не отправляется.
    let mut config = config(&server, Arc::new(StaticToken::new("ya29.unused-token")));
    config.tokens = None;
    let client = ApiClient::new(config).unwrap();
    let err = client
        .execute(get("/androidpublisher/v3/x"))
        .await
        .unwrap_err();
    assert!(matches!(err, ApiError::MissingCredentials), "{err:?}");
    assert!(server.received_requests().await.unwrap().is_empty());

    // Корни сервисов — только googleapis.com или loopback.
    assert!(
        ServiceHosts::empty()
            .with("x", "https://example.com/")
            .is_err()
    );
    assert!(
        ServiceHosts::empty()
            .with("x", "http://googleapis.com/")
            .is_err()
    );
}

#[tokio::test]
async fn foreign_token_uri_is_rejected() {
    for uri in [
        "https://evil.example/token",
        "https://oauth2.googleapis.com.evil.example/token",
        "http://oauth2.googleapis.com/token",
    ] {
        let mut json = key_json();
        json["token_uri"] = uri.into();
        let err = ServiceAccountKey::parse(&json.to_string())
            .unwrap_err()
            .to_string();
        assert!(err.contains("token_uri"), "{err}");
        assert!(!err.contains("evil"), "{err}");
    }
    // Подменить адрес обмена можно только на loopback (тесты).
    let fetcher = ServiceAccountFetcher::new(service_account(), SCOPES).unwrap();
    assert!(matches!(
        fetcher.with_token_url("https://evil.example/token"),
        Err(TokenError::Config(_))
    ));
}

#[tokio::test]
async fn token_endpoint_rejection_sends_no_api_request() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/token"))
        .respond_with(|req: &Request| {
            // Сервер отражает утверждение в описании: оно не должно попасть в ошибку.
            let assertion = form_field(req, "assertion");
            ResponseTemplate::new(400).set_body_json(json!({
                "error": "invalid_grant",
                "error_description": format!("Invalid JWT Signature. {assertion}")
            }))
        })
        .mount(&server)
        .await;
    let fetcher = ServiceAccountFetcher::new(service_account(), SCOPES)
        .unwrap()
        .with_token_url(&format!("{}/token", server.uri()))
        .unwrap();
    let client = ApiClient::new(config(&server, Arc::new(CachedTokens::new(fetcher)))).unwrap();
    let err = client
        .execute(get("/androidpublisher/v3/x"))
        .await
        .unwrap_err();
    let ApiError::Token(TokenError::Rejected { status, error, .. }) = &err else {
        panic!("expected a token rejection, got {err:?}");
    };
    assert_eq!((*status, error.as_str()), (400, "invalid_grant"));
    let text = err.to_string();
    assert!(text.contains("Invalid JWT Signature. ***"), "{text}");
    assert!(!text.contains("eyJ"), "{text}");
    assert!(text.contains("has not been deleted"), "{text}");
    let requests = server.received_requests().await.unwrap();
    assert!(requests.iter().all(|r| r.url.path() == "/token"));
}

#[tokio::test]
async fn token_and_key_never_appear_in_errors_or_debug() {
    let server = MockServer::start().await;
    Mock::given(path("/androidpublisher/v3/echo"))
        .respond_with(|req: &Request| {
            let auth = req.headers.get("authorization").unwrap().to_str().unwrap();
            ResponseTemplate::new(400).set_body_json(json!({"error": {
                "code": 400,
                "message": format!("bad header {auth}"),
                "status": "INVALID_ARGUMENT"
            }}))
        })
        .mount(&server)
        .await;
    Mock::given(path("/androidpublisher/v3/text"))
        .respond_with(|req: &Request| {
            let auth = req.headers.get("authorization").unwrap().to_str().unwrap();
            ResponseTemplate::new(200)
                .insert_header("content-type", "text/plain")
                .set_body_string(format!("not json: {auth} ya29.other-token-value"))
        })
        .mount(&server)
        .await;
    let s = setup(&server).await;
    let err = s
        .client
        .execute(get("/androidpublisher/v3/echo"))
        .await
        .unwrap_err();
    let text = err.to_string();
    assert!(text.contains("bad header Bearer ***"), "{text}");
    assert!(!text.contains("test-token"), "{text}");
    assert!(!format!("{err:?}").contains("test-token"));

    let response = s
        .client
        .execute(get("/androidpublisher/v3/text"))
        .await
        .unwrap();
    let ResponseBody::Text(body) = response.body else {
        panic!("expected text, got {:?}", response.body);
    };
    assert_eq!(body, "not json: Bearer *** ***");

    let pem_line = key_json()["private_key"]
        .as_str()
        .unwrap()
        .lines()
        .nth(1)
        .unwrap()
        .to_owned();
    for debug in [
        format!("{:?}", s.client),
        format!("{:?}", s.tokens),
        format!("{:?}", service_account()),
        format!("{:?}", s.tokens.known_tokens()),
    ] {
        assert!(!debug.contains("test-token"), "{debug}");
        assert!(!debug.contains(&pem_line), "{debug}");
        assert!(!debug.contains("publisher@"), "{debug}");
        assert!(!debug.contains("test-project"), "{debug}");
    }
}

#[tokio::test]
async fn large_responses_and_foreign_redirects_are_rejected() {
    let server = MockServer::start().await;
    Mock::given(path("/androidpublisher/v3/big"))
        .respond_with(ResponseTemplate::new(200).set_body_string("x".repeat(70 * 1024)))
        .mount(&server)
        .await;
    Mock::given(path("/androidpublisher/v3/moved"))
        .respond_with(
            ResponseTemplate::new(302)
                .insert_header("location", "https://evil.example/collect?sig=secret"),
        )
        .mount(&server)
        .await;
    let s = setup(&server).await;
    let err = s
        .client
        .execute(get("/androidpublisher/v3/big"))
        .await
        .unwrap_err();
    assert!(
        matches!(err, ApiError::ResponseTooLarge { limit } if limit == 64 * 1024),
        "{err:?}"
    );
    let err = http_error(
        s.client
            .execute(get("/androidpublisher/v3/moved"))
            .await
            .unwrap_err(),
    );
    assert_eq!(err.status, 302);
    assert!(!err.to_string().contains("secret"), "{err}");
}

#[tokio::test]
async fn saves_media_downloads_to_a_file() {
    let server = MockServer::start().await;
    Mock::given(path(
        "/androidpublisher/v3/applications/com.example/generatedApks/1/downloads/x:download",
    ))
    .and(query_param("alt", "media"))
    .respond_with(
        ResponseTemplate::new(200)
            .insert_header("content-type", "application/octet-stream")
            .set_body_bytes(vec![0u8, 1, 2, 3]),
    )
    .mount(&server)
    .await;
    let s = setup(&server).await;
    let dir = tempfile::tempdir().unwrap();
    let target = dir.path().canonicalize().unwrap().join("app.apk");
    let mut request =
        get("/androidpublisher/v3/applications/com.example/generatedApks/1/downloads/x:download")
            .with_query("alt", "media");
    request.save_to = Some(target.clone());
    let response = s.client.execute(request).await.unwrap();
    assert!(matches!(
        response.body,
        ResponseBody::SavedToFile { bytes: 4, .. }
    ));
    assert_eq!(std::fs::read(&target).unwrap(), [0, 1, 2, 3]);
}

#[tokio::test]
async fn external_requests_carry_no_authorization() {
    let server = MockServer::start().await;
    Mock::given(method("PUT"))
        .and(path("/upload/session"))
        .respond_with(|req: &Request| {
            assert!(req.headers.get("authorization").is_none());
            assert_eq!(req.headers.get("content-range").unwrap(), "bytes 0-3/8");
            ResponseTemplate::new(308).insert_header("range", "bytes=0-3")
        })
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/signed"))
        .respond_with(ResponseTemplate::new(403).set_body_string("SignatureDoesNotMatch"))
        .mount(&server)
        .await;
    let client = ExternalClient::new(Duration::from_secs(5), 1024)
        .unwrap()
        .allow_loopback_http();
    let request = ExternalRequest {
        method: HttpMethod::Put,
        url: format!("{}/upload/session?upload_id=secret-session", server.uri()),
        headers: vec![("Content-Range".into(), "bytes 0-3/8".into())],
        body: b"abcd".to_vec(),
    };
    assert!(!format!("{request:?}").contains("secret-session"));
    let response = client.send(request).await.unwrap();
    assert_eq!(response.status, 308);
    assert_eq!(response.range.as_deref(), Some("bytes=0-3"));

    let forbidden = ExternalRequest {
        method: HttpMethod::Get,
        url: format!("{}/signed", server.uri()),
        headers: vec![("Authorization".into(), "Bearer x".into())],
        body: Vec::new(),
    };
    assert!(matches!(
        client.send(forbidden).await,
        Err(ApiError::InvalidRequest(_))
    ));
    let dir = tempfile::tempdir().unwrap();
    let target = dir.path().canonicalize().unwrap().join("report.csv");
    let err = client
        .download_to(
            &format!("{}/signed?X-Goog-Signature=abc", server.uri()),
            &target,
        )
        .await
        .unwrap_err();
    assert_eq!(err.status(), Some(403));
    assert!(!err.to_string().contains("X-Goog-Signature"), "{err}");
    // Без явного разрешения http на loopback не принимается.
    let strict = ExternalClient::new(Duration::from_secs(5), 1024).unwrap();
    assert!(
        strict
            .download_to(&format!("{}/signed", server.uri()), &target)
            .await
            .is_err()
    );
}

#[tokio::test]
async fn services_with_own_tokens_use_their_source() {
    let server = MockServer::start().await;
    for (route, token) in [
        (
            "/androidpublisher/v3/applications/com.example.app/reviews",
            "ya29.play-token",
        ),
        ("/v1/projects/1/groups", "ya29.firebase-token"),
    ] {
        Mock::given(method("GET"))
            .and(path(route))
            .and(header("authorization", format!("Bearer {token}").as_str()))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"ok": true})))
            .expect(1)
            .mount(&server)
            .await;
    }
    let mut config = config(&server, Arc::new(StaticToken::new("ya29.play-token")));
    config.service_tokens.insert(
        FIREBASE_APP_DISTRIBUTION.to_owned(),
        Arc::new(StaticToken::new("ya29.firebase-token")),
    );
    assert!(config.tokens_for(ANDROIDPUBLISHER).is_some());
    let client = ApiClient::new(config).unwrap();
    client
        .execute(get(
            "/androidpublisher/v3/applications/com.example.app/reviews",
        ))
        .await
        .unwrap();
    client
        .execute(ApiRequest::new(
            FIREBASE_APP_DISTRIBUTION,
            HttpMethod::Get,
            "/v1/projects/1/groups",
        ))
        .await
        .unwrap();
    // Токены всех источников вырезаются из текстов.
    assert_eq!(
        client.scrub_token("a ya29.firebase-token b".into()),
        "a *** b"
    );

    // Токен клиента (HTTP-режим) заменяет все источники, в том числе сервисов.
    let foreign = client.with_tokens(Arc::new(StaticToken::new("ya29.client-token")));
    assert!(foreign.config().service_tokens.is_empty());
    Mock::given(method("GET"))
        .and(path("/v1/projects/2/groups"))
        .and(header("authorization", "Bearer ya29.client-token"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({})))
        .expect(1)
        .mount(&server)
        .await;
    foreign
        .execute(ApiRequest::new(
            FIREBASE_APP_DISTRIBUTION,
            HttpMethod::Get,
            "/v1/projects/2/groups",
        ))
        .await
        .unwrap();

    let mut cleared = client.config().clone();
    cleared.clear_tokens();
    assert!(cleared.tokens_for(FIREBASE_APP_DISTRIBUTION).is_none());
}

#[tokio::test]
async fn unavailable_service_tokens_fail_without_requests() {
    let server = MockServer::start().await;
    let mut config = config(&server, Arc::new(StaticToken::new("ya29.play-token")));
    config.service_tokens.insert(
        FIREBASE_APP_DISTRIBUTION.to_owned(),
        Arc::new(UnavailableTokens::new(TokenError::Config(
            "sign in again with --oauth-scope".into(),
        ))),
    );
    let client = ApiClient::new(config).unwrap();
    let err = client
        .execute(ApiRequest::new(
            FIREBASE_APP_DISTRIBUTION,
            HttpMethod::Get,
            "/v1/projects/1/groups",
        ))
        .await
        .unwrap_err();
    assert!(
        matches!(err, ApiError::Token(TokenError::Config(_))),
        "{err}"
    );
    assert!(server.received_requests().await.unwrap().is_empty());
}
