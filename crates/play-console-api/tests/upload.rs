//! Загрузка медиа на `wiremock`: простая загрузка, resumable частями, продолжение после
//! обрыва, истёкшая сессия, проверки до запросов. Адрес сессии не попадает в ошибки.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use play_console_api::executor::upload::{
    OCTET_STREAM, UploadOptions, UploadProtocol, UploadRequest, sha256_file,
};
use play_console_api::executor::{
    ApiClient, ApiError, ClientConfig, ResponseBody, RetryPolicy, ServiceHosts,
};
use play_console_api::oauth::StaticToken;
use play_console_api::spec::{self, OperationDef};
use serde_json::json;
use wiremock::matchers::{body_bytes, header, method, path, query_param};
use wiremock::{Mock, MockServer, Request, Respond, ResponseTemplate};

const PACKAGE: &str = "com.example.app";
const SIMPLE: &str = "/upload/androidpublisher/v3/applications/com.example.app/edits/e1/bundles";
const RESUMABLE: &str =
    "/resumable/upload/androidpublisher/v3/applications/com.example.app/edits/e1/bundles";
const SESSION_PATH: &str = "/upload-session/bundles";
const SESSION_ID: &str = "ADPycdSESSIONsecret0123456789";
const KIB: usize = 1024;

fn client(server: &MockServer) -> ApiClient {
    ApiClient::new(ClientConfig {
        services: ServiceHosts::all_at(&server.uri()).unwrap(),
        tokens: Some(Arc::new(StaticToken::new("ya29.test-upload-token"))),
        service_tokens: Default::default(),
        timeout: Duration::from_secs(5),
        max_response_bytes: 64 * 1024,
        retry: RetryPolicy {
            max_retries: 1,
            default_delay: Duration::from_millis(1),
            max_delay: Duration::from_millis(20),
        },
    })
    .unwrap()
}

fn operation(id: &str) -> &'static OperationDef {
    spec::operations()
        .iter()
        .find(|op| op.operation_id == id)
        .unwrap()
}

fn bundle_upload(file: &std::path::Path) -> UploadRequest {
    UploadRequest::for_operation(
        operation("androidpublisher.edits.bundles.upload"),
        |name| match name {
            "packageName" => Some(PACKAGE.into()),
            "editId" => Some("e1".into()),
            _ => None,
        },
        file,
        OCTET_STREAM,
    )
    .unwrap()
}

fn options(chunk_kib: u64) -> UploadOptions {
    UploadOptions {
        protocol: UploadProtocol::Resumable,
        chunk_size: chunk_kib * 1024,
        timeout: Duration::from_millis(500),
        ..UploadOptions::default()
    }
}

/// Файл с предсказуемым содержимым.
fn file_of(dir: &tempfile::TempDir, name: &str, len: usize) -> std::path::PathBuf {
    let data: Vec<u8> = (0..len).map(|i| (i % 251) as u8).collect();
    let path = dir.path().join(name);
    std::fs::write(&path, data).unwrap();
    path
}

fn session_url(server: &MockServer) -> String {
    format!(
        "{}{SESSION_PATH}?uploadType=resumable&upload_id={SESSION_ID}",
        server.uri()
    )
}

async fn mount_start(server: &MockServer, total: usize, location: String) {
    Mock::given(method("POST"))
        .and(path(RESUMABLE))
        .and(query_param("uploadType", "resumable"))
        .and(header("x-upload-content-type", OCTET_STREAM))
        .and(header(
            "x-upload-content-length",
            total.to_string().as_str(),
        ))
        .and(header("authorization", "Bearer ya29.test-upload-token"))
        .respond_with(ResponseTemplate::new(200).insert_header("location", location.as_str()))
        .expect(1)
        .named("start session")
        .mount(server)
        .await;
}

/// Как сессия ведёт себя на одной из частей.
#[derive(Clone, Copy)]
enum Fault {
    /// Сохранить `keep` байт части и ответить 503.
    Unavailable { chunk: usize, keep: usize },
    /// Сохранить `keep` байт части и не отвечать дольше таймаута клиента (обрыв).
    Hang { chunk: usize, keep: usize },
    /// Принять только `keep` байт части и честно ответить 308 с меньшим `Range`.
    Partial { chunk: usize, keep: usize },
}

#[derive(Default)]
struct SessionState {
    received: Vec<u8>,
    /// `Content-Range` всех запросов по порядку.
    ranges: Vec<String>,
    chunk_requests: usize,
    authorized: bool,
}

/// Сервер resumable-сессии: хранит принятые байты, отвечает 308 с `Range`, на последней
/// части — 200 с `Bundle`.
struct FakeSession {
    total: usize,
    fault: Option<Fault>,
    state: Arc<Mutex<SessionState>>,
}

impl FakeSession {
    fn incomplete(received: usize) -> ResponseTemplate {
        let mut response = ResponseTemplate::new(308);
        if received > 0 {
            response = response.insert_header("range", format!("bytes=0-{}", received - 1));
        }
        response
    }
}

impl Respond for FakeSession {
    fn respond(&self, request: &Request) -> ResponseTemplate {
        let mut state = self.state.lock().unwrap();
        let range = request
            .headers
            .get("content-range")
            .and_then(|v| v.to_str().ok())
            .unwrap_or_default()
            .to_owned();
        state.ranges.push(range.clone());
        state.authorized = request
            .headers
            .get("authorization")
            .is_some_and(|v| v.to_str().ok() == Some("Bearer ya29.test-upload-token"));
        if range.starts_with("bytes */") {
            let received = state.received.len();
            return if received == self.total {
                ResponseTemplate::new(200).set_body_json(json!({"versionCode": 42}))
            } else {
                Self::incomplete(received)
            };
        }
        let spec = range.trim_start_matches("bytes ");
        let (span, _) = spec.split_once('/').unwrap();
        let (start, _) = span.split_once('-').unwrap();
        let start: usize = start.parse().unwrap();
        let index = state.chunk_requests;
        state.chunk_requests += 1;
        // Сессия принимает только продолжение уже сохранённого.
        assert_eq!(
            start,
            state.received.len(),
            "chunk must continue the session"
        );
        let body = &request.body;
        let fault = self.fault.filter(|fault| match fault {
            Fault::Unavailable { chunk, .. }
            | Fault::Hang { chunk, .. }
            | Fault::Partial { chunk, .. } => *chunk == index,
        });
        match fault {
            Some(Fault::Unavailable { keep, .. }) => {
                state.received.extend_from_slice(&body[..keep]);
                ResponseTemplate::new(503).set_body_string(format!(
                    "backend error for session {SESSION_PATH}?upload_id={SESSION_ID}"
                ))
            }
            Some(Fault::Hang { keep, .. }) => {
                state.received.extend_from_slice(&body[..keep]);
                Self::incomplete(state.received.len()).set_delay(Duration::from_secs(3))
            }
            Some(Fault::Partial { keep, .. }) => {
                state.received.extend_from_slice(&body[..keep]);
                Self::incomplete(state.received.len())
            }
            None => {
                state.received.extend_from_slice(body);
                if state.received.len() == self.total {
                    ResponseTemplate::new(200)
                        .set_body_json(json!({"versionCode": 42, "sha256": "from-google"}))
                } else {
                    Self::incomplete(state.received.len())
                }
            }
        }
    }
}

async fn mount_session(
    server: &MockServer,
    total: usize,
    fault: Option<Fault>,
) -> Arc<Mutex<SessionState>> {
    let state = Arc::new(Mutex::new(SessionState::default()));
    Mock::given(method("PUT"))
        .and(path(SESSION_PATH))
        .and(query_param("upload_id", SESSION_ID))
        .respond_with(FakeSession {
            total,
            fault,
            state: state.clone(),
        })
        .named("session")
        .mount(server)
        .await;
    state
}

#[tokio::test]
async fn simple_upload_sends_the_file() {
    let server = MockServer::start().await;
    let dir = tempfile::tempdir().unwrap();
    let file = file_of(&dir, "small.aab", 1000);
    let data = std::fs::read(&file).unwrap();
    Mock::given(method("POST"))
        .and(path(SIMPLE))
        .and(query_param("uploadType", "media"))
        .and(query_param("ackBundleInstallationWarning", "true"))
        .and(header("content-type", OCTET_STREAM))
        .and(header("authorization", "Bearer ya29.test-upload-token"))
        .and(body_bytes(data.clone()))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"versionCode": 7})))
        .expect(1)
        .mount(&server)
        .await;

    let request = bundle_upload(&file).with_query("ackBundleInstallationWarning", "true");
    let outcome = client(&server)
        .upload(request, &UploadOptions::default())
        .await
        .unwrap();
    assert_eq!(outcome.protocol, UploadProtocol::Simple);
    assert_eq!(outcome.bytes, 1000);
    assert_eq!(outcome.chunks, 1);
    assert_eq!(
        outcome.response.body,
        ResponseBody::Json(json!({"versionCode": 7}))
    );
    assert_eq!(outcome.sha256, sha256_file(&file).await.unwrap().0);
}

#[tokio::test]
async fn resumable_upload_in_chunks() {
    let server = MockServer::start().await;
    let dir = tempfile::tempdir().unwrap();
    let total = 600 * KIB;
    let file = file_of(&dir, "app.aab", total);
    mount_start(&server, total, session_url(&server)).await;
    let state = mount_session(&server, total, None).await;

    let outcome = client(&server)
        .upload(bundle_upload(&file), &options(256))
        .await
        .unwrap();
    assert_eq!(outcome.protocol, UploadProtocol::Resumable);
    assert_eq!(outcome.chunks, 3);
    assert_eq!(outcome.resumed, 0);
    assert_eq!(
        outcome.response.body,
        ResponseBody::Json(json!({"versionCode": 42, "sha256": "from-google"}))
    );
    assert_eq!(outcome.sha256, sha256_file(&file).await.unwrap().0);
    let state = state.lock().unwrap();
    assert_eq!(state.received, std::fs::read(&file).unwrap());
    assert!(state.authorized);
    assert_eq!(
        state.ranges,
        vec![
            format!("bytes 0-262143/{total}"),
            format!("bytes 262144-524287/{total}"),
            format!("bytes 524288-{}/{total}", total - 1),
        ]
    );
}

#[tokio::test]
async fn auto_protocol_picks_resumable_for_large_files() {
    let server = MockServer::start().await;
    let dir = tempfile::tempdir().unwrap();
    let total = 300 * KIB;
    let file = file_of(&dir, "app.aab", total);
    mount_start(&server, total, session_url(&server)).await;
    let state = mount_session(&server, total, None).await;
    let options = UploadOptions {
        simple_limit: 100 * 1024,
        chunk_size: 256 * 1024,
        ..UploadOptions::default()
    };
    let outcome = client(&server)
        .upload(bundle_upload(&file), &options)
        .await
        .unwrap();
    assert_eq!(outcome.protocol, UploadProtocol::Resumable);
    assert_eq!(state.lock().unwrap().received.len(), total);
}

#[tokio::test]
async fn resumes_after_server_error_from_the_last_accepted_byte() {
    let server = MockServer::start().await;
    let dir = tempfile::tempdir().unwrap();
    let total = 700 * KIB;
    let file = file_of(&dir, "app.aab", total);
    mount_start(&server, total, session_url(&server)).await;
    let state = mount_session(
        &server,
        total,
        Some(Fault::Unavailable {
            chunk: 1,
            keep: 100 * KIB,
        }),
    )
    .await;

    let outcome = client(&server)
        .upload(bundle_upload(&file), &options(256))
        .await
        .unwrap();
    assert_eq!(outcome.resumed, 1);
    assert_eq!(outcome.sha256, sha256_file(&file).await.unwrap().0);
    let state = state.lock().unwrap();
    assert_eq!(state.received, std::fs::read(&file).unwrap());
    let resumed_at = 256 * KIB + 100 * KIB;
    assert_eq!(state.ranges[2], format!("bytes */{total}"));
    assert_eq!(
        state.ranges[3],
        format!("bytes {resumed_at}-{}/{total}", resumed_at + 256 * KIB - 1)
    );
}

#[tokio::test]
async fn resumes_after_a_dropped_connection() {
    let server = MockServer::start().await;
    let dir = tempfile::tempdir().unwrap();
    let total = 520 * KIB;
    let file = file_of(&dir, "app.apk", total);
    mount_start(&server, total, session_url(&server)).await;
    let state = mount_session(
        &server,
        total,
        Some(Fault::Hang {
            chunk: 0,
            keep: 10 * KIB,
        }),
    )
    .await;

    let outcome = client(&server)
        .upload(bundle_upload(&file), &options(256))
        .await
        .unwrap();
    assert_eq!(outcome.resumed, 1);
    let state = state.lock().unwrap();
    assert_eq!(state.received, std::fs::read(&file).unwrap());
    assert_eq!(state.ranges[1], format!("bytes */{total}"));
    assert!(state.ranges[2].starts_with(&format!("bytes {}-", 10 * KIB)));
}

#[tokio::test]
async fn continues_when_the_session_accepts_part_of_a_chunk() {
    let server = MockServer::start().await;
    let dir = tempfile::tempdir().unwrap();
    let total = 512 * KIB;
    let file = file_of(&dir, "app.aab", total);
    mount_start(&server, total, session_url(&server)).await;
    let state = mount_session(
        &server,
        total,
        Some(Fault::Partial {
            chunk: 0,
            keep: 200 * KIB,
        }),
    )
    .await;

    let outcome = client(&server)
        .upload(bundle_upload(&file), &options(256))
        .await
        .unwrap();
    assert_eq!(outcome.resumed, 0);
    assert_eq!(outcome.chunks, 3);
    let state = state.lock().unwrap();
    assert_eq!(state.received, std::fs::read(&file).unwrap());
    assert!(state.ranges[1].starts_with(&format!("bytes {}-", 200 * KIB)));
}

#[tokio::test]
async fn expired_session_is_an_error_without_the_session_url() {
    let server = MockServer::start().await;
    let dir = tempfile::tempdir().unwrap();
    let total = 300 * KIB;
    let file = file_of(&dir, "app.aab", total);
    mount_start(&server, total, session_url(&server)).await;
    Mock::given(method("PUT"))
        .and(path(SESSION_PATH))
        .respond_with(
            ResponseTemplate::new(404)
                .set_body_string(format!("No such upload: {}", session_url(&server))),
        )
        .expect(1)
        .mount(&server)
        .await;

    let err = client(&server)
        .upload(bundle_upload(&file), &options(256))
        .await
        .unwrap_err();
    let text = format!("{err} {err:?}");
    assert!(text.contains("expired"), "{text}");
    assert!(!text.contains(SESSION_ID), "{text}");
    assert!(!text.contains("upload_id"), "{text}");
}

#[tokio::test]
async fn retries_run_out_without_leaking_the_session() {
    let server = MockServer::start().await;
    let dir = tempfile::tempdir().unwrap();
    let total = 300 * KIB;
    let file = file_of(&dir, "app.aab", total);
    mount_start(&server, total, session_url(&server)).await;
    Mock::given(method("PUT"))
        .and(path(SESSION_PATH))
        .respond_with(
            ResponseTemplate::new(503)
                .set_body_string(format!("unavailable, retry {}", session_url(&server))),
        )
        .mount(&server)
        .await;

    let options = UploadOptions {
        max_retries: 2,
        ..options(256)
    };
    let err = client(&server)
        .upload(bundle_upload(&file), &options)
        .await
        .unwrap_err();
    let text = format!("{err} {err:?}");
    assert!(text.contains("503"), "{text}");
    assert!(!text.contains(SESSION_ID), "{text}");
    // Первая часть и два запроса состояния.
    assert_eq!(server.received_requests().await.unwrap().len(), 1 + 3);
}

#[tokio::test]
async fn session_on_another_host_is_refused() {
    let server = MockServer::start().await;
    let dir = tempfile::tempdir().unwrap();
    let total = 300 * KIB;
    let file = file_of(&dir, "app.aab", total);
    mount_start(
        &server,
        total,
        format!("https://uploads.example.com{SESSION_PATH}?upload_id={SESSION_ID}"),
    )
    .await;
    let err = client(&server)
        .upload(bundle_upload(&file), &options(256))
        .await
        .unwrap_err();
    let text = err.to_string();
    assert!(text.contains("another host"), "{text}");
    assert!(!text.contains(SESSION_ID), "{text}");
}

#[tokio::test]
async fn checks_before_any_request() {
    let server = MockServer::start().await;
    let dir = tempfile::tempdir().unwrap();
    let client = client(&server);

    // Пустой файл.
    let empty = file_of(&dir, "empty.aab", 0);
    let err = client
        .upload(bundle_upload(&empty), &UploadOptions::default())
        .await
        .unwrap_err();
    assert!(err.to_string().contains("empty"), "{err}");

    // Тип содержимого не из `accept`.
    let image = file_of(&dir, "shot.png", 100);
    let images = UploadRequest::for_operation(
        operation("androidpublisher.edits.images.upload"),
        |name| match name {
            "packageName" => Some(PACKAGE.into()),
            "editId" => Some("e1".into()),
            "language" => Some("en-US".into()),
            "imageType" => Some("icon".into()),
            _ => None,
        },
        &image,
        "application/pdf",
    )
    .unwrap();
    let err = client
        .upload(images.clone(), &UploadOptions::default())
        .await
        .unwrap_err();
    assert!(err.to_string().contains("not accepted"), "{err}");

    // Больше maxSize.
    let mut small_limit = images;
    small_limit.content_type = "image/png".into();
    small_limit.max_size = Some(10);
    let err = client
        .upload(small_limit, &UploadOptions::default())
        .await
        .unwrap_err();
    assert!(err.to_string().contains("larger than"), "{err}");

    // Часть не кратна 256 КиБ.
    let file = file_of(&dir, "app.aab", 100);
    let err = client
        .upload(
            bundle_upload(&file),
            &UploadOptions {
                chunk_size: 1000,
                ..UploadOptions::default()
            },
        )
        .await
        .unwrap_err();
    assert!(matches!(err, ApiError::InvalidRequest(_)), "{err}");

    // Операция без загрузки файлов.
    let err = UploadRequest::for_operation(
        operation("androidpublisher.edits.insert"),
        |_| None,
        &file,
        OCTET_STREAM,
    )
    .unwrap_err();
    assert!(err.to_string().contains("does not accept"), "{err}");

    assert!(server.received_requests().await.unwrap().is_empty());
}

/// Ответ 401 на первую попытку, затем операция загрузки: проверяет, что после повтора
/// файл отправляется заново целиком.
struct UnauthorizedOnce {
    calls: Arc<Mutex<Vec<Vec<u8>>>>,
}

impl Respond for UnauthorizedOnce {
    fn respond(&self, request: &Request) -> ResponseTemplate {
        let mut calls = self.calls.lock().unwrap();
        calls.push(request.body.clone());
        if calls.len() == 1 {
            ResponseTemplate::new(401)
        } else {
            ResponseTemplate::new(200).set_body_json(json!({"name": "operations/op1"}))
        }
    }
}

#[tokio::test]
async fn raw_upload_streams_the_file_with_its_name() {
    let server = MockServer::start().await;
    let dir = tempfile::tempdir().unwrap();
    let file = file_of(&dir, "app release.apk", 700 * KIB);
    let calls = Arc::new(Mutex::new(Vec::new()));
    let route = "/upload/v1/projects/1/apps/1%3A1%3Aandroid%3Aabc/releases:upload";
    Mock::given(method("POST"))
        .and(path(route))
        .and(header("x-goog-upload-protocol", "raw"))
        .and(header("x-goog-upload-file-name", "app%20release.apk"))
        .and(header("content-type", OCTET_STREAM))
        .and(header("content-length", (700 * KIB).to_string().as_str()))
        .and(|request: &Request| request.url.query().is_none())
        .respond_with(UnauthorizedOnce {
            calls: calls.clone(),
        })
        .expect(2)
        .mount(&server)
        .await;
    let def = spec::find_excluded("firebaseappdistribution.media.upload")
        .and_then(|op| op.media_upload)
        .unwrap();
    let request = UploadRequest::new(
        "firebaseappdistribution",
        &def,
        |name| (name == "app").then(|| "projects/1/apps/1:1:android:abc".to_owned()),
        &file,
        OCTET_STREAM,
    )
    .unwrap();
    let options = UploadOptions {
        protocol: UploadProtocol::Raw,
        ..options(256)
    };
    let outcome = client(&server).upload(request, &options).await.unwrap();
    assert_eq!(outcome.protocol, UploadProtocol::Raw);
    assert_eq!(outcome.bytes, 700 * KIB as u64);
    assert_eq!(outcome.sha256, sha256_file(&file).await.unwrap().0);
    assert_eq!(
        outcome.response.body,
        ResponseBody::Json(json!({"name": "operations/op1"}))
    );
    let data = std::fs::read(&file).unwrap();
    let calls = calls.lock().unwrap();
    assert_eq!(calls.len(), 2);
    assert!(calls.iter().all(|body| *body == data));
}

#[tokio::test]
async fn raw_upload_takes_no_metadata() {
    let server = MockServer::start().await;
    let dir = tempfile::tempdir().unwrap();
    let file = file_of(&dir, "app.aab", 10);
    let request = bundle_upload(&file).with_metadata(json!({"a": 1}));
    let options = UploadOptions {
        protocol: UploadProtocol::Raw,
        ..UploadOptions::default()
    };
    let err = client(&server).upload(request, &options).await.unwrap_err();
    assert!(matches!(err, ApiError::InvalidRequest(_)), "{err}");
    assert!(server.received_requests().await.unwrap().is_empty());
}
