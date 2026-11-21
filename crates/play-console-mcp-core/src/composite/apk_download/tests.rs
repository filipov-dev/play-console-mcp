//! Тесты `apk_download` на `wiremock`.

use std::path::Path;
use std::sync::Arc;

use play_console_api::AccessLevel;
use serde_json::{Value, json};
use wiremock::matchers::{method, path, query_param};
use wiremock::{Mock, MockServer, ResponseTemplate};

use super::*;
use crate::composite::testing::{DirFiles, context};

const PACKAGE: &str = "com.example.app";
const BASE: &str = "/androidpublisher/v3/applications/com.example.app";

fn ctx(server: &MockServer, dir: &Path) -> Context {
    context(
        &server.uri(),
        AccessLevel::Read,
        Arc::new(DirFiles::new(dir)),
    )
    .unwrap()
}

fn tempdir() -> (tempfile::TempDir, std::path::PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let base = dir.path().canonicalize().unwrap();
    (dir, base)
}

async fn call(ctx: &Context, args: Value) -> ToolResult {
    (tools()[0].run)(ctx, args).await
}

/// Ответ generatedapks.list: универсальный APK, два standalone-варианта и два варианта
/// split-APK (base и feature).
fn generated() -> Value {
    json!({
        "generatedApks": [{
            "certificateSha256Hash": "AB:CD",
            "generatedUniversalApk": {"downloadId": "u-1"},
            "generatedStandaloneApks": [
                {"variantId": 1, "downloadId": "s-1"},
                {"variantId": 2, "downloadId": "s-2"}
            ],
            "generatedSplitApks": [
                {"variantId": 3, "moduleName": "base", "splitId": "", "downloadId": "p-base"},
                {"variantId": 3, "moduleName": "base", "splitId": "config.arm64_v8a", "downloadId": "p-arm"},
                {"variantId": 3, "moduleName": "feature", "splitId": "", "downloadId": "p-feature"},
                {"variantId": 4, "moduleName": "base", "splitId": "", "downloadId": "p4-base"}
            ],
            "targetingInfo": {
                "packageName": PACKAGE,
                "variant": [
                    {"variantNumber": 1, "targeting": {
                        "sdkVersionTargeting": {"value": [{"min": 21}]},
                        "abiTargeting": {"value": [{"alias": "ARMEABI_V7A"}]}
                    }},
                    {"variantNumber": 2, "targeting": {
                        "sdkVersionTargeting": {"value": [{"min": 21}]},
                        "abiTargeting": {"value": [{"alias": "ARM64_V8A"}]},
                        "screenDensityTargeting": {"value": [{"densityAlias": "XXHDPI"}]}
                    }},
                    {"variantNumber": 3, "targeting": {"sdkVersionTargeting": {"value": [{"min": 21}]}}},
                    {"variantNumber": 4, "targeting": {"sdkVersionTargeting": {"value": [{"min": 31}]}}}
                ]
            }
        }]
    })
}

async fn mount_list(server: &MockServer, version: &str, body: Value) {
    Mock::given(method("GET"))
        .and(path(format!("{BASE}/generatedApks/{version}")))
        .respond_with(ResponseTemplate::new(200).set_body_json(body))
        .mount(server)
        .await;
}

async fn mount_apk(server: &MockServer, version: &str, id: &str, bytes: &[u8]) {
    Mock::given(method("GET"))
        .and(path(format!(
            "{BASE}/generatedApks/{version}/downloads/{id}:download"
        )))
        .and(query_param("alt", "media"))
        .respond_with(ResponseTemplate::new(200).set_body_bytes(bytes.to_vec()))
        .mount(server)
        .await;
}

#[test]
fn spec_has_the_apk_operations() {
    for id in [
        GENERATED_LIST,
        GENERATED_DOWNLOAD,
        SYSTEM_LIST,
        SYSTEM_DOWNLOAD,
    ] {
        let endpoint = endpoint(id).unwrap();
        assert_eq!(endpoint.access, AccessLevel::Read, "{id}");
    }
    assert!(endpoint(SYSTEM_CREATE).unwrap().access >= AccessLevel::Write);
    assert!(
        spec::operations()
            .iter()
            .any(|op| op.operation_id == SYSTEM_CREATE),
        "the create tool named in the hints must be registered"
    );
}

#[tokio::test]
async fn lists_generated_apks_with_targeting() {
    let server = MockServer::start().await;
    let (_dir, base) = tempdir();
    let ctx = ctx(&server, &base);
    mount_list(&server, "42", generated()).await;
    let out = call(&ctx, json!({"package_name": PACKAGE, "version_code": 42}))
        .await
        .unwrap();
    let key = &out["signing_keys"][0];
    assert_eq!(key["certificate_sha256"], "AB:CD");
    assert_eq!(key["universal"], true);
    assert_eq!(key["standalone"][1]["variant_id"], 2);
    assert_eq!(
        key["standalone"][1]["targeting"]["abis"],
        json!(["ARM64_V8A"])
    );
    assert_eq!(key["split_variants"][0]["variant_id"], 3);
    assert_eq!(
        key["split_variants"][0]["modules"][0],
        json!({"module": "base", "splits": ["master", "config.arm64_v8a"]})
    );
    assert!(!out.to_string().contains("https://"));
}

#[tokio::test]
async fn downloads_the_universal_apk_without_overwriting() {
    let server = MockServer::start().await;
    let (_dir, base) = tempdir();
    let ctx = ctx(&server, &base);
    mount_list(&server, "42", generated()).await;
    mount_apk(&server, "42", "u-1", b"universal-apk").await;
    let out = call(
        &ctx,
        json!({"package_name": PACKAGE, "version_code": "42", "save_to": "app.apk"}),
    )
    .await
    .unwrap();
    let file = &out["files"][0];
    assert_eq!(file["bytes"], 13, "{out}");
    assert_eq!(file["sha256"].as_str().unwrap().len(), 64);
    assert_eq!(
        std::fs::read(base.join("app.apk")).unwrap(),
        b"universal-apk"
    );

    std::fs::write(base.join("old.apk"), b"keep").unwrap();
    let err = call(
        &ctx,
        json!({"package_name": PACKAGE, "version_code": 42, "save_to": "old.apk"}),
    )
    .await
    .unwrap_err();
    assert!(err.message().contains("already exists"), "{err}");
    assert_eq!(std::fs::read(base.join("old.apk")).unwrap(), b"keep");
}

#[tokio::test]
async fn chooses_standalone_and_split_variants_for_a_device() {
    let server = MockServer::start().await;
    let (_dir, base) = tempdir();
    let ctx = ctx(&server, &base);
    mount_list(&server, "42", generated()).await;
    mount_apk(&server, "42", "s-2", b"arm64").await;
    mount_apk(&server, "42", "p4-base", b"p4").await;
    for (id, body) in [("p-base", "b"), ("p-arm", "a"), ("p-feature", "f")] {
        mount_apk(&server, "42", id, body.as_bytes()).await;
    }

    let out = call(
        &ctx,
        json!({
            "package_name": PACKAGE, "version_code": 42, "kind": "standalone",
            "device": {"sdk_version": 34, "abis": ["arm64-v8a", "armeabi-v7a"], "screen_density": 420},
            "save_to": "standalone.apk"
        }),
    )
    .await
    .unwrap();
    assert_eq!(out["variant_id"], 2, "{out}");
    assert_eq!(
        std::fs::read(base.join("standalone.apk")).unwrap(),
        b"arm64"
    );

    // Без устройства и variant_id при нескольких вариантах — ошибка со списком.
    let err = call(
        &ctx,
        json!({"package_name": PACKAGE, "version_code": 42, "kind": "standalone", "save_to": "x.apk"}),
    )
    .await
    .unwrap_err();
    assert!(err.message().contains("pass variant_id or device"), "{err}");

    // Устройство на Android 12+ получает вариант с minSdk 31.
    let out = call(
        &ctx,
        json!({
            "package_name": PACKAGE, "version_code": 42, "kind": "split",
            "device": {"sdk_version": 33}, "save_to": "splits-new"
        }),
    )
    .await
    .unwrap();
    assert_eq!(out["variant_id"], 4, "{out}");

    let out = call(
        &ctx,
        json!({
            "package_name": PACKAGE, "version_code": 42, "kind": "split", "variant_id": 3,
            "modules": ["base"], "save_to": "splits"
        }),
    )
    .await
    .unwrap();
    let files = out["files"].as_array().unwrap();
    assert_eq!(files.len(), 2, "{out}");
    assert_eq!(
        std::fs::read(base.join("splits/base-master.apk")).unwrap(),
        b"b"
    );
    assert_eq!(
        std::fs::read(base.join("splits/base-config.arm64_v8a.apk")).unwrap(),
        b"a"
    );
    assert!(!base.join("splits/feature-master.apk").exists());

    // Повтор в тот же каталог не перезаписывает файлы.
    let err = call(
        &ctx,
        json!({"package_name": PACKAGE, "version_code": 42, "kind": "split", "variant_id": 3, "save_to": "splits"}),
    )
    .await
    .unwrap_err();
    assert!(err.message().contains("already exists"), "{err}");
    assert!(!base.join("splits/feature-master.apk").exists());
}

#[tokio::test]
async fn explains_missing_bundles_and_versions() {
    let server = MockServer::start().await;
    let (_dir, base) = tempdir();
    let ctx = ctx(&server, &base);
    mount_list(&server, "7", json!({})).await;
    let err = call(&ctx, json!({"package_name": PACKAGE, "version_code": 7}))
        .await
        .unwrap_err();
    assert!(err.message().contains("uploaded as an APK"), "{err}");

    Mock::given(method("GET"))
        .and(path(format!("{BASE}/generatedApks/8")))
        .respond_with(ResponseTemplate::new(404).set_body_json(json!({
            "error": {"code": 404, "message": "Version code not found.", "status": "NOT_FOUND"}
        })))
        .mount(&server)
        .await;
    let err = call(&ctx, json!({"package_name": PACKAGE, "version_code": 8}))
        .await
        .unwrap_err();
    assert!(err.message().contains("versionCode 8"), "{err}");

    Mock::given(method("GET"))
        .and(path(format!("{BASE}/generatedApks/9")))
        .respond_with(ResponseTemplate::new(400).set_body_json(json!({
            "error": {"code": 400, "message": "The app is not enrolled in Play App Signing.", "status": "FAILED_PRECONDITION"}
        })))
        .mount(&server)
        .await;
    let err = call(
        &ctx,
        json!({"package_name": PACKAGE, "version_code": 9, "save_to": "x.apk"}),
    )
    .await
    .unwrap_err();
    assert!(err.message().contains("App signing"), "{err}");
    assert!(!base.join("x.apk").exists());

    for bad in [
        json!({"package_name": "nope", "version_code": 1}),
        json!({"package_name": PACKAGE, "version_code": "1a"}),
        json!({"package_name": PACKAGE, "version_code": 1, "kind": "universal", "variant_id": 2}),
        json!({"package_name": PACKAGE, "version_code": 1, "mode": "download"}),
        json!({"package_name": PACKAGE, "version_code": 1, "device": {"ram": 4}}),
    ] {
        assert!(call(&ctx, bad.clone()).await.is_err(), "{bad}");
    }
}

#[tokio::test]
async fn system_variants_are_listed_and_downloaded() {
    let server = MockServer::start().await;
    let (_dir, base) = tempdir();
    let ctx = ctx(&server, &base);
    Mock::given(method("GET"))
        .and(path(format!("{BASE}/systemApks/42/variants")))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "variants": [{"variantId": 5, "deviceSpec": {"supportedAbis": ["arm64-v8a"], "screenDensity": 480}}]
        })))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path(format!("{BASE}/systemApks/42/variants/5:download")))
        .and(query_param("alt", "media"))
        .respond_with(ResponseTemplate::new(200).set_body_bytes(b"system".to_vec()))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path(format!("{BASE}/systemApks/43/variants")))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({})))
        .mount(&server)
        .await;

    let out = call(
        &ctx,
        json!({"package_name": PACKAGE, "version_code": 42, "kind": "system"}),
    )
    .await
    .unwrap();
    assert_eq!(out["variants"][0]["variant_id"], 5, "{out}");

    let out = call(
        &ctx,
        json!({"package_name": PACKAGE, "version_code": 42, "kind": "system", "save_to": "system.apk"}),
    )
    .await
    .unwrap();
    assert_eq!(out["variant_id"], 5);
    assert_eq!(out["files"][0]["bytes"], 6);
    assert_eq!(std::fs::read(base.join("system.apk")).unwrap(), b"system");

    let err = call(
        &ctx,
        json!({"package_name": PACKAGE, "version_code": 43, "kind": "system", "save_to": "s.apk"}),
    )
    .await
    .unwrap_err();
    assert!(err.message().contains("`write` access"), "{err}");
    let create = spec::operations()
        .iter()
        .find(|op| op.operation_id == SYSTEM_CREATE)
        .unwrap();
    assert!(err.message().contains(create.tool_name), "{err}");
}
