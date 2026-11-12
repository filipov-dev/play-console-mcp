//! Скачивание `alt=media` в файл ([`ApiClient::download_to_file`]) на `wiremock`.

use std::sync::Arc;
use std::time::Duration;

use play_console_api::executor::{
    ANDROIDPUBLISHER, ApiClient, ApiRequest, ClientConfig, RetryPolicy, STORAGE, ServiceHosts,
};
use play_console_api::oauth::StaticToken;
use play_console_api::{ApiError, HttpMethod};
use wiremock::matchers::{header, method, path, query_param};
use wiremock::{Mock, MockServer, ResponseTemplate};

fn client(server: &MockServer) -> ApiClient {
    ApiClient::new(ClientConfig {
        services: ServiceHosts::all_at(&server.uri()).unwrap(),
        tokens: Some(Arc::new(StaticToken::new("test-access-token"))),
        service_tokens: Default::default(),
        timeout: Duration::from_secs(5),
        max_response_bytes: 16,
        retry: RetryPolicy {
            max_retries: 1,
            default_delay: Duration::from_millis(1),
            max_delay: Duration::from_millis(10),
        },
    })
    .unwrap()
}

fn files_in(dir: &std::path::Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    names
}

#[tokio::test]
async fn downloads_media_with_hash_and_without_overwriting() {
    let server = MockServer::start().await;
    let body = vec![7u8; 100];
    Mock::given(method("GET"))
        .and(path(
            "/androidpublisher/v3/applications/com.example.app/generatedApks/5/downloads/d1:download",
        ))
        .and(query_param("alt", "media"))
        .and(header("authorization", "Bearer test-access-token"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("content-type", "application/vnd.android.package-archive")
                .set_body_bytes(body.clone()),
        )
        .mount(&server)
        .await;
    let dir = tempfile::tempdir().unwrap();
    let base = dir.path().canonicalize().unwrap();
    let target = base.join("app.apk");
    let request = ApiRequest::new(
        ANDROIDPUBLISHER,
        HttpMethod::Get,
        "/androidpublisher/v3/applications/com.example.app/generatedApks/5/downloads/d1:download",
    );

    // Лимит клиента (16 байт) к скачиванию в файл не относится.
    let saved = client(&server)
        .download_to_file(request.clone(), &target, 1024)
        .await
        .unwrap();
    assert_eq!(saved.bytes, 100);
    assert_eq!(saved.path, target);
    assert_eq!(saved.sha256.len(), 64);
    assert_eq!(
        saved.content_type.as_deref(),
        Some("application/vnd.android.package-archive")
    );
    assert_eq!(std::fs::read(&target).unwrap(), body);
    assert_eq!(files_in(&base), ["app.apk"]);

    let err = client(&server)
        .download_to_file(request.clone(), &target, 1024)
        .await
        .unwrap_err();
    assert!(err.to_string().contains("already exists"), "{err}");
    assert_eq!(std::fs::read(&target).unwrap(), body);

    // Больше лимита: ничего не сохраняется.
    let small = base.join("small.apk");
    let err = client(&server)
        .download_to_file(request, &small, 50)
        .await
        .unwrap_err();
    assert!(err.to_string().contains("download limit"), "{err}");
    assert_eq!(files_in(&base), ["app.apk"]);
}

#[tokio::test]
async fn rejects_post_and_reports_api_errors() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/storage/v1/b/pubsite_prod_1/o/missing"))
        .respond_with(ResponseTemplate::new(404).set_body_json(serde_json::json!({
            "error": {"code": 404, "message": "No such object: pubsite_prod_1/missing"}
        })))
        .mount(&server)
        .await;
    let dir = tempfile::tempdir().unwrap();
    let base = dir.path().canonicalize().unwrap();
    let request = ApiRequest::new(
        STORAGE,
        HttpMethod::Get,
        "/storage/v1/b/pubsite_prod_1/o/missing",
    );
    let err = client(&server)
        .download_to_file(request, &base.join("x.csv"), 1024)
        .await
        .unwrap_err();
    assert_eq!(err.status(), Some(404), "{err:?}");
    assert!(files_in(&base).is_empty());

    let post = ApiRequest::new(
        STORAGE,
        HttpMethod::Post,
        "/storage/v1/b/pubsite_prod_1/o/x",
    );
    let err = client(&server)
        .download_to_file(post, &base.join("x.csv"), 1024)
        .await
        .unwrap_err();
    assert!(matches!(err, ApiError::InvalidRequest(_)), "{err:?}");
}
