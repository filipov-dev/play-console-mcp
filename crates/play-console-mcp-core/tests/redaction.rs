//! Секреты в ответах не доходят до агента: MCP-сессия с сервером ядра против `wiremock`.
//!
//! Ответы операций, `api_request`, загрузки файла и ошибки Google содержат приватный ключ
//! PEM, access token, подписанную ссылку и адрес сессии загрузки; агент получает
//! `"[redacted]"` и пометку `note`, фильтр `jq` видит уже скрытые значения. Скачивание
//! файла сохраняет содержимое на диск и возвращает только сведения о файле.
//!
//! Ключ собирается из частей, чтобы сканеры секретов не принимали тест за утечку.

mod common;

use common::{TOKEN, call, connect, json_of, server_with_files, text};
use play_console_api::AccessLevel;
use play_console_api::executor::ServiceHosts;
use play_console_mcp_core::{FilePolicy, ServerOptions};
use serde_json::{Value, json};
use wiremock::matchers::{method, path, path_regex, query_param};
use wiremock::{Mock, MockServer, ResponseTemplate};

const PACKAGE: &str = "com.example.app";

fn pem() -> String {
    let body = "MIIEvQIBADANBgkqhkiG9w0BAQEFAASCBKcwggSjAgEAAoIBAQC7".repeat(4);
    format!(
        "-----BEGIN {kind}-----\n{body}\n-----END {kind}-----\n",
        kind = ["PRIVATE", "KEY"].join(" ")
    )
}

fn signed_url() -> String {
    format!(
        "https://storage.googleapis.com/pubsite_prod_rev_123/stats/installs/report.csv?\
         X-Goog-Algorithm=GOOG4-RSA-SHA256&X-Goog-Credential=svc%40p.iam&X-Goog-Expires=600&\
         X-Goog-Signature={}",
        "ab12".repeat(16)
    )
}

fn upload_session() -> String {
    format!(
        "https://androidpublisher.googleapis.com/resumable/upload/androidpublisher/v3/\
         applications/{PACKAGE}/edits/e1/bundles?uploadType=resumable&upload_id={}",
        "ADPycdu".repeat(6)
    )
}

/// Ответ со всеми видами секретов; `authorName` — обычные данные, их видно.
fn secret_body() -> Value {
    json!({
        "authorName": "Ann",
        "privateKey": pem(),
        "comment": format!("token {TOKEN} inside the text"),
        "downloadUrl": signed_url(),
        "sessionUri": upload_session(),
    })
}

/// Ни одного секрета в тексте результата, есть замена и пометка.
fn assert_redacted(out: &str) {
    for secret in [
        "BEGIN PRIVATE",
        "MIIEvQIBADAN",
        TOKEN,
        "X-Goog-Signature",
        "upload_id",
        "ADPycdu",
    ] {
        assert!(!out.contains(secret), "`{secret}` leaked: {out}");
    }
    assert!(out.contains("[redacted]"), "{out}");
}

fn options(max_access: AccessLevel) -> ServerOptions {
    ServerOptions {
        max_access,
        toolsets: Some(vec!["all".into()]),
        profile: Some("work".into()),
        ..ServerOptions::default()
    }
}

#[tokio::test]
async fn operation_and_api_request_responses() {
    let api = MockServer::start().await;
    let review = format!("/androidpublisher/v3/applications/{PACKAGE}/reviews/r1");
    Mock::given(method("GET"))
        .and(path(review.as_str()))
        .respond_with(ResponseTemplate::new(200).set_body_json(secret_body()))
        .mount(&api)
        .await;
    let dir = tempfile::tempdir().unwrap();
    let files = FilePolicy::new(&[dir.path().to_path_buf()]).unwrap();
    let client = connect(server_with_files(
        ServiceHosts::all_at(&api.uri()).unwrap(),
        options(AccessLevel::Read),
        files,
    ))
    .await;

    let args = json!({"packageName": PACKAGE, "reviewId": "r1"});
    let result = call(&client, "get_review", args.clone()).await;
    assert_eq!(result.is_error, Some(false), "{}", text(&result));
    let out = text(&result);
    assert_redacted(&out);
    let value = json_of(&result);
    assert_eq!(value["result"]["authorName"], "Ann", "{out}");
    assert!(
        value["note"].as_str().unwrap().contains("redacted"),
        "{out}"
    );

    // Фильтр получает уже скрытые значения; пометка остаётся рядом с результатом.
    let mut filtered = args.clone();
    filtered["jq"] = json!("[.privateKey, .downloadUrl, .sessionUri]");
    let result = call(&client, "get_review", filtered).await;
    assert_eq!(result.is_error, Some(false), "{}", text(&result));
    let out = text(&result);
    assert_redacted(&out);
    let value = json_of(&result);
    let picked = value["result"].as_array().unwrap();
    assert!(
        picked
            .iter()
            .all(|v| v.as_str().unwrap().contains("[redacted]")),
        "{out}"
    );
    assert!(value["note"].is_string(), "{out}");

    let result = call(&client, "api_request", json!({"path": review})).await;
    assert_eq!(result.is_error, Some(false), "{}", text(&result));
    assert_redacted(&text(&result));

    // `api_request` с `save_to`: в файл попадает тот же скрытый ответ.
    let saved = dir.path().join("review.json");
    let result = call(
        &client,
        "api_request",
        json!({"path": review, "save_to": saved.to_str().unwrap()}),
    )
    .await;
    assert_eq!(result.is_error, Some(false), "{}", text(&result));
    assert_redacted(&std::fs::read_to_string(&saved).unwrap());
    assert!(json_of(&result)["note"].is_string(), "{}", text(&result));
    client.cancel().await.unwrap();
}

#[tokio::test]
async fn error_bodies() {
    let api = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path(format!(
            "/androidpublisher/v3/applications/{PACKAGE}/reviews/bad"
        )))
        .respond_with(ResponseTemplate::new(400).set_body_json(json!({
            "error": {
                "code": 400,
                "status": "INVALID_ARGUMENT",
                "message": format!(
                    "bad key {} for {} at {}",
                    pem(),
                    TOKEN,
                    upload_session()
                ),
                "details": [{"privateKey": pem(), "url": signed_url()}],
            }
        })))
        .mount(&api)
        .await;
    let client = connect(server_with_files(
        ServiceHosts::all_at(&api.uri()).unwrap(),
        options(AccessLevel::Read),
        FilePolicy::disabled(),
    ))
    .await;
    for (tool, args) in [
        (
            "get_review",
            json!({"packageName": PACKAGE, "reviewId": "bad"}),
        ),
        (
            "api_request",
            json!({"path": format!("/androidpublisher/v3/applications/{PACKAGE}/reviews/bad")}),
        ),
    ] {
        let result = call(&client, tool, args).await;
        assert_eq!(result.is_error, Some(true), "{tool}");
        // Сообщение Google маскирует ещё клиент API (`***`), остальное скрывает сервер.
        let out = text(&result).replace("***", "[redacted]");
        assert_redacted(&out);
        assert!(out.contains("400"), "{tool}: {out}");
    }
    client.cancel().await.unwrap();
}

#[tokio::test]
async fn uploads_and_downloads_go_through_files() {
    let api = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path_regex(format!(
            "^/upload/androidpublisher/v3/applications/{PACKAGE}/edits/e1/listings/en-US/icon$"
        )))
        .and(query_param("uploadType", "media"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "image": {"id": "img1", "url": signed_url(), "sha256": "x"},
            "debug": format!("Authorization: Bearer {TOKEN}"),
        })))
        .expect(1)
        .mount(&api)
        .await;
    Mock::given(method("GET"))
        .and(path(format!(
            "/androidpublisher/v3/applications/{PACKAGE}/generatedApks/42/downloads/d1:download"
        )))
        .and(query_param("alt", "media"))
        .respond_with(ResponseTemplate::new(200).set_body_bytes(b"APK-BYTES".to_vec()))
        .expect(1)
        .mount(&api)
        .await;
    let dir = tempfile::tempdir().unwrap();
    let image = dir.path().join("icon.png");
    std::fs::write(&image, b"\x89PNG-test").unwrap();
    let files = FilePolicy::new(&[dir.path().to_path_buf()]).unwrap();
    let client = connect(server_with_files(
        ServiceHosts::all_at(&api.uri()).unwrap(),
        options(AccessLevel::Write),
        files,
    ))
    .await;

    let result = call(
        &client,
        "upload_edit_image",
        json!({
            "packageName": PACKAGE,
            "editId": "e1",
            "language": "en-US",
            "imageType": "icon",
            "file": image.to_str().unwrap(),
        }),
    )
    .await;
    assert_eq!(result.is_error, Some(false), "{}", text(&result));
    let out = text(&result);
    assert_redacted(&out);
    let value = json_of(&result);
    assert_eq!(value["result"]["image"]["id"], "img1", "{out}");
    assert_eq!(value["upload"]["bytes"], 9, "{out}");
    assert!(value["upload"]["sha256"].is_string(), "{out}");
    assert!(value["note"].is_string(), "{out}");

    let target = dir.path().join("app.apk");
    let args = json!({
        "packageName": PACKAGE,
        "versionCode": 42,
        "downloadId": "d1",
        "save_to": target.to_str().unwrap(),
    });
    let result = call(&client, "download_generated_apk", args.clone()).await;
    assert_eq!(result.is_error, Some(false), "{}", text(&result));
    let value = json_of(&result);
    assert_eq!(value["bytes"], 9, "{value}");
    assert!(value["saved_to"].as_str().unwrap().ends_with("app.apk"));
    assert_eq!(std::fs::read(&target).unwrap(), b"APK-BYTES");

    // Существующий файл не перезаписывается, запрос не отправляется.
    let result = call(&client, "download_generated_apk", args).await;
    assert_eq!(result.is_error, Some(true));
    assert!(text(&result).contains("save_to"), "{}", text(&result));

    // Файл вне разрешённых каталогов отклоняется до запроса.
    let result = call(
        &client,
        "upload_edit_image",
        json!({
            "packageName": PACKAGE,
            "editId": "e1",
            "language": "en-US",
            "imageType": "icon",
            "file": "/definitely/not/allowed/icon.png",
        }),
    )
    .await;
    assert_eq!(result.is_error, Some(true));
    assert!(text(&result).contains("file"), "{}", text(&result));
    client.cancel().await.unwrap();
}
