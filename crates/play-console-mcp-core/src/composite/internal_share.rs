//! `internal_share`: загрузка AAB или APK во внутренний доступ к приложениям (internal app
//! sharing) и ссылка для тестировщиков.
//!
//! `internalappsharingartifacts.uploadbundle` или `uploadapk` (без edit): крупные файлы —
//! resumable частями ([`super::media`]). В ответе `downloadUrl` (ссылка для тестировщиков,
//! открывается только у тех, кому разрешён внутренний доступ в Play Console; это не
//! подписанная ссылка и не учётные данные), `certificateFingerprint` и SHA-256 от Google
//! и локальный SHA-256.

use play_console_api::AccessLevel;
use serde_json::{Value, json};

use super::media::{self, Artifact, read_path, required_str, response_json, upload_summary};
use super::{CompositeTool, Context, ToolError, ToolFuture};

const UPLOAD_BUNDLE: &str = "androidpublisher.internalappsharingartifacts.uploadbundle";
const UPLOAD_APK: &str = "androidpublisher.internalappsharingartifacts.uploadapk";

/// Инструменты модуля.
pub fn tools() -> Vec<CompositeTool> {
    vec![CompositeTool {
        name: "internal_share",
        toolset: "distribution",
        access: AccessLevel::Write,
        description: "Upload an Android App Bundle (.aab) or APK (.apk) to internal app \
            sharing and get a download link for testers, without creating a release or an \
            edit. Large files are uploaded in resumable chunks that continue after network \
            errors. Returns downloadUrl (opens only for testers allowed to use internal app \
            sharing in Play Console), certificateFingerprint (the certificate the artifact is \
            signed with), the SHA-256 Google computed and the local SHA-256 of the file. Use it \
            to hand a test build to testers quickly; use bundle_upload to release a build on a \
            track.",
        input_schema,
        uses_local_files: true,
        run,
    }]
}

fn input_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "packageName": {
                "type": "string",
                "description": "Package name of the app, for example `com.example.app`."
            },
            "file": {
                "type": "string",
                "description": "Path of the local .aab or .apk (inside the allowed directories)."
            }
        },
        "required": ["packageName", "file"],
        "additionalProperties": false
    })
}

fn run(ctx: &Context, args: Value) -> ToolFuture<'_> {
    Box::pin(share(ctx, args))
}

async fn share(ctx: &Context, args: Value) -> Result<Value, ToolError> {
    let package = required_str(&args, "packageName")?;
    let file = read_path(ctx, "file", required_str(&args, "file")?)?;
    let artifact = Artifact::from_path(&file)?;
    let operation = match artifact {
        Artifact::Bundle => UPLOAD_BUNDLE,
        Artifact::Apk => UPLOAD_APK,
    };
    let outcome = media::upload(
        ctx,
        operation,
        &[("packageName", package)],
        &[],
        &file,
        artifact.content_type(),
        None,
    )
    .await
    .map_err(|err| {
        ToolError::new(format!(
            "uploading the {} to internal app sharing failed: {}",
            artifact.as_str(),
            ToolError::from(err)
        ))
    })?;
    let response = response_json(&outcome);
    let google_sha256 = response.get("sha256").and_then(Value::as_str);
    let mut result = json!({
        "packageName": package,
        "artifact": artifact.as_str(),
        "downloadUrl": response.get("downloadUrl"),
        "certificateFingerprint": response.get("certificateFingerprint"),
        "sha256": google_sha256,
        "local_sha256": outcome.sha256,
        "upload": upload_summary(&outcome),
    });
    if let Some(google) = google_sha256 {
        result["sha256_matches_local"] = json!(google.eq_ignore_ascii_case(&outcome.sha256));
    }
    result["next_step"] = json!(
        "Send downloadUrl to the testers. They must be allowed to use internal app sharing \
         (Play Console, Internal app sharing) and have it enabled on the device in the Play \
         Store settings."
    );
    Ok(result)
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use play_console_api::executor::upload::sha256_file;
    use serde_json::json;
    use wiremock::matchers::{header, method, path, query_param};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use super::*;
    use crate::composite::testing::{self, DirFiles};

    const BASE: &str = "/androidpublisher/v3/applications/internalappsharing/com.example.app";

    #[tokio::test]
    async fn shares_apk_and_returns_the_link() {
        let server = MockServer::start().await;
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("app.apk"), vec![7u8; 2000]).unwrap();
        let sha = sha256_file(&dir.path().join("app.apk")).await.unwrap().0;
        Mock::given(method("POST"))
            .and(path(format!("/upload{BASE}/artifacts/apk")))
            .and(query_param("uploadType", "media"))
            .and(header(
                "content-type",
                "application/vnd.android.package-archive",
            ))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "downloadUrl": "https://play.google.com/apps/test/com.example.app/42",
                "certificateFingerprint": "AB:CD",
                "sha256": sha,
            })))
            .expect(1)
            .mount(&server)
            .await;
        let ctx = testing::context(
            &server.uri(),
            AccessLevel::Write,
            Arc::new(DirFiles::new(dir.path())),
        )
        .unwrap();
        let result = share(
            &ctx,
            json!({"packageName": "com.example.app", "file": "app.apk"}),
        )
        .await
        .unwrap();
        assert_eq!(
            result["downloadUrl"],
            "https://play.google.com/apps/test/com.example.app/42"
        );
        assert_eq!(result["certificateFingerprint"], "AB:CD");
        assert_eq!(result["sha256_matches_local"], true);
        assert_eq!(result["artifact"], "apk");
    }

    #[tokio::test]
    async fn shares_large_bundle_with_resumable_upload() {
        let server = MockServer::start().await;
        let dir = tempfile::tempdir().unwrap();
        let total = 100 * 1024;
        std::fs::write(dir.path().join("app.aab"), vec![1u8; total]).unwrap();
        let session = format!("{}/session?upload_id=SECRETSESSION", server.uri());
        Mock::given(method("POST"))
            .and(path(format!("/resumable/upload{BASE}/artifacts/bundle")))
            .and(query_param("uploadType", "resumable"))
            .respond_with(ResponseTemplate::new(200).insert_header("location", session.as_str()))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("PUT"))
            .and(path("/session"))
            .and(header(
                "content-range",
                format!("bytes 0-{}/{total}", total - 1).as_str(),
            ))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "downloadUrl": "https://play.google.com/apps/test/x/1",
                "certificateFingerprint": "00:11",
            })))
            .expect(1)
            .mount(&server)
            .await;
        let ctx = testing::context(
            &server.uri(),
            AccessLevel::Write,
            Arc::new(DirFiles::new(dir.path())),
        )
        .unwrap();
        let result = share(
            &ctx,
            json!({"packageName": "com.example.app", "file": "app.aab"}),
        )
        .await
        .unwrap();
        assert_eq!(result["upload"]["protocol"], "resumable");
        assert_eq!(result["upload"]["chunks"], 1);
        assert!(!result.to_string().contains("SECRETSESSION"));
    }

    #[tokio::test]
    async fn api_error_is_reported() {
        let server = MockServer::start().await;
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("app.apk"), vec![7u8; 10]).unwrap();
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(403).set_body_json(json!({
                "error": {"code": 403, "status": "PERMISSION_DENIED",
                          "message": "Internal app sharing is not enabled."}
            })))
            .mount(&server)
            .await;
        let ctx = testing::context(
            &server.uri(),
            AccessLevel::Write,
            Arc::new(DirFiles::new(dir.path())),
        )
        .unwrap();
        let err = share(
            &ctx,
            json!({"packageName": "com.example.app", "file": "app.apk"}),
        )
        .await
        .unwrap_err();
        assert!(err.message().contains("not enabled"), "{err}");
        assert!(err.message().starts_with("uploading the apk"), "{err}");
    }
}
