//! Тесты `report_download` на `wiremock` вместо облачного хранилища: zip и UTF-16 CSV
//! собираются в тесте.

use std::io::Write;
use std::path::Path;
use std::sync::Arc;

use play_console_api::AccessLevel;
use play_console_api::executor::{BUILTIN_SERVICES, STORAGE};
use serde_json::{Value, json};
use wiremock::matchers::{method, path, query_param};
use wiremock::{Mock, MockServer, ResponseTemplate};

use super::*;
use crate::composite::testing::{DirFiles, context};

const BUCKET: &str = "pubsite_prod_rev_0123456789";
const PACKAGE: &str = "com.example.app";

fn ctx(server: &MockServer, dir: &Path) -> Context {
    let mut ctx = context(
        &server.uri(),
        AccessLevel::Read,
        Arc::new(DirFiles::new(dir)),
    )
    .unwrap();
    ctx.profile.reports_bucket = Some(BUCKET.into());
    ctx
}

fn tempdir() -> (tempfile::TempDir, std::path::PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let base = dir.path().canonicalize().unwrap();
    (dir, base)
}

fn utf16le(text: &str) -> Vec<u8> {
    let mut out = vec![0xFF, 0xFE];
    for unit in text.encode_utf16() {
        out.extend_from_slice(&unit.to_le_bytes());
    }
    out
}

fn zip_of(files: &[(&str, &[u8])]) -> Vec<u8> {
    let mut writer = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
    for (name, content) in files {
        writer
            .start_file(
                *name,
                zip::write::SimpleFileOptions::default()
                    .compression_method(zip::CompressionMethod::Deflated),
            )
            .unwrap();
        writer.write_all(content).unwrap();
    }
    writer.finish().unwrap().into_inner()
}

fn encoded(object: &str) -> String {
    object.replace('/', "%2F")
}

/// Список объектов с подписанной ссылкой в `mediaLink`: в ответ она попасть не должна.
async fn mount_list(server: &MockServer, prefix: &str, names: &[(&str, u64)]) {
    let items: Vec<Value> = names
        .iter()
        .map(|(name, size)| {
            json!({
                "name": name,
                "size": size.to_string(),
                "updated": "2026-11-03T10:00:00.000Z",
                "contentType": "text/csv",
                "mediaLink": format!(
                    "https://storage.googleapis.com/download/{name}?X-Goog-Signature=deadbeef"
                ),
            })
        })
        .collect();
    Mock::given(method("GET"))
        .and(path(format!("/storage/v1/b/{BUCKET}/o")))
        .and(query_param("prefix", prefix))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"items": items})))
        .mount(server)
        .await;
}

async fn mount_media(server: &MockServer, object: &str, body: Vec<u8>) {
    Mock::given(method("GET"))
        .and(path(format!(
            "/storage/v1/b/{BUCKET}/o/{}",
            encoded(object)
        )))
        .and(query_param("alt", "media"))
        .respond_with(ResponseTemplate::new(200).set_body_bytes(body.clone()))
        .mount(server)
        .await;
    // Метаданные (без alt=media); монтируются вторыми, поэтому скачивание идёт в первый мок.
    Mock::given(method("GET"))
        .and(path(format!(
            "/storage/v1/b/{BUCKET}/o/{}",
            encoded(object)
        )))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "name": object,
            "size": body.len().to_string(),
            "updated": "2026-11-03T10:00:00.000Z",
            "selfLink": format!("https://www.googleapis.com/storage/v1/b/{BUCKET}/o/x"),
        })))
        .mount(server)
        .await;
}

async fn call(ctx: &Context, args: Value) -> ToolResult {
    let tools = tools();
    (tools[0].run)(ctx, args).await
}

fn no_links(value: &Value) {
    let text = value.to_string();
    for needle in ["X-Goog-Signature", "mediaLink", "selfLink", "https://"] {
        assert!(!text.contains(needle), "{needle} in {text}");
    }
}

#[test]
fn storage_host_is_builtin_and_names_parse() {
    assert!(
        BUILTIN_SERVICES
            .iter()
            .any(|(slug, root)| *slug == STORAGE && *root == "https://storage.googleapis.com/")
    );
    let name = parse_name(
        "stats/installs/installs_com.example.app_202610_app_version.csv",
        None,
    )
    .unwrap();
    assert_eq!(name.kind.name, "installs");
    assert_eq!(name.package.as_deref(), Some(PACKAGE));
    assert_eq!(name.month, Month::parse("2026-10"));
    assert_eq!(name.dimension.as_deref(), Some("app_version"));

    let name = parse_name("earnings/earnings_202609_1234567890-0.zip", None).unwrap();
    assert_eq!(name.kind.name, "earnings");
    assert_eq!(name.month, Month::parse("202609"));

    let name = parse_name(
        "financial-stats/subscriptions/subscriptions_com.example.app_premium.monthly_202610_country.csv",
        Some(PACKAGE),
    )
    .unwrap();
    assert_eq!(name.product.as_deref(), Some("premium.monthly"));
    assert_eq!(name.package.as_deref(), Some(PACKAGE));

    assert_eq!(
        parse_name(
            "subscriptions/cancellations/freeform_com.example.app.csv",
            None
        )
        .unwrap()
        .package
        .as_deref(),
        Some(PACKAGE)
    );
    assert!(parse_name("secrets/key.json", None).is_none());
    assert!(object_arg("stats/installs/../../x.csv").is_err());
    assert!(object_arg("other/file.csv").is_err());
    for bad in ["2026-13", "26-10", "2026/10", "202610x"] {
        assert!(Month::parse(bad).is_none(), "{bad}");
    }
    let (month, day) = today();
    assert!(month.year >= 2026 && (1..=31).contains(&day));
}

#[tokio::test]
async fn bucket_comes_from_the_profile_and_others_are_rejected() {
    let server = MockServer::start().await;
    let (_dir, base) = tempdir();
    let mut ctx = ctx(&server, &base);

    let err = call(&ctx, json!({"bucket": "pubsite_prod_rev_999"}))
        .await
        .unwrap_err();
    assert!(
        err.message().contains("only with the reports bucket"),
        "{err}"
    );

    ctx.profile.reports_bucket = None;
    let err = call(&ctx, json!({"kind": "sales"})).await.unwrap_err();
    assert!(err.message().contains("--reports-bucket"), "{err}");
    let err = call(&ctx, json!({"bucket": "my-private-bucket"}))
        .await
        .unwrap_err();
    assert!(err.message().contains("invalid reports bucket"), "{err}");

    // Бакет из аргумента (с gs://), если в профиле его нет.
    mount_list(
        &server,
        "sales/salesreport_",
        &[("sales/salesreport_202609.zip", 10)],
    )
    .await;
    let out = call(
        &ctx,
        json!({"bucket": format!("gs://{BUCKET}/"), "kind": "sales"}),
    )
    .await
    .unwrap();
    assert_eq!(out["bucket"], BUCKET);
    assert_eq!(out["count"], 1);
}

#[tokio::test]
async fn list_shows_matching_files_without_links() {
    let server = MockServer::start().await;
    let (_dir, base) = tempdir();
    let ctx = ctx(&server, &base);
    mount_list(
        &server,
        "stats/installs/installs_com.example.app_202610",
        &[
            (
                "stats/installs/installs_com.example.app_202610_overview.csv",
                120,
            ),
            (
                "stats/installs/installs_com.example.app_202610_country.csv",
                340,
            ),
            // Другой пакет с тем же началом имени не входит в выдачу.
            (
                "stats/installs/installs_com.example.app_202610x_overview.csv",
                1,
            ),
        ],
    )
    .await;
    let out = call(
        &ctx,
        json!({"kind": "installs", "package_name": PACKAGE, "month": "2026-10"}),
    )
    .await
    .unwrap();
    no_links(&out);
    assert_eq!(out["count"], 2, "{out}");
    let first = &out["objects"][0];
    assert_eq!(first["kind"], "installs");
    assert_eq!(first["dimension"], "overview");
    assert_eq!(first["month"], "2026-10");
    assert_eq!(first["bytes"], 120);

    let out = call(
        &ctx,
        json!({"kind": "installs", "package_name": PACKAGE, "month": "2026-10", "dimension": "country", "max_results": 5}),
    )
    .await
    .unwrap();
    assert_eq!(out["count"], 1);

    let err = call(&ctx, json!({"mode": "list", "save_to": "x.csv"}))
        .await
        .unwrap_err();
    assert!(err.message().contains("mode=download"), "{err}");
}

#[tokio::test]
async fn downloads_utf16_statistics_as_utf8_with_summary() {
    let server = MockServer::start().await;
    let (_dir, base) = tempdir();
    let ctx = ctx(&server, &base);
    let object = "stats/installs/installs_com.example.app_202610_country.csv";
    mount_list(
        &server,
        "stats/installs/installs_com.example.app_202610",
        &[(object, 100)],
    )
    .await;
    let csv = "Date,Package Name,Country,Daily Device Installs,Daily User Installs,Total User Installs\n\
               2026-10-01,com.example.app,US,10,8,1000\n\
               2026-10-01,com.example.app,DE,5,4,500\n\
               2026-10-31,com.example.app,US,7,6,1010\n";
    mount_media(&server, object, utf16le(csv)).await;

    let out = call(
        &ctx,
        json!({
            "kind": "installs",
            "package_name": PACKAGE,
            "month": "2026-10",
            "dimension": "country",
            "save_to": "installs.csv"
        }),
    )
    .await
    .unwrap();
    no_links(&out);
    assert_eq!(out["rows"], 3, "{out}");
    assert_eq!(out["source_encoding"], "utf-16le");
    assert_eq!(out["converted_to_utf8"], true);
    assert_eq!(out["summary"]["date_range"]["from"], "2026-10-01");
    assert_eq!(out["summary"]["date_range"]["to"], "2026-10-31");
    assert_eq!(out["summary"]["totals"]["Daily Device Installs"], 22);
    assert!(
        out["summary"]["totals"]
            .get("Total User Installs")
            .is_none()
    );
    assert_eq!(out["summary"]["distinct"]["countries"], 2);
    let saved = std::fs::read_to_string(base.join("installs.csv")).unwrap();
    assert_eq!(saved, csv);
    // Временных файлов не осталось.
    let names: Vec<_> = std::fs::read_dir(&base).unwrap().collect();
    assert_eq!(names.len(), 1);

    // Существующий файл не перезаписывается.
    let err = call(&ctx, json!({"object": object, "save_to": "installs.csv"}))
        .await
        .unwrap_err();
    assert!(err.message().contains("already exists"), "{err}");
    assert_eq!(
        std::fs::read_to_string(base.join("installs.csv")).unwrap(),
        csv
    );
}

#[tokio::test]
async fn unzips_sales_and_sums_by_currency() {
    let server = MockServer::start().await;
    let (_dir, base) = tempdir();
    let ctx = ctx(&server, &base);
    let object = "sales/salesreport_202609.zip";
    mount_list(&server, "sales/salesreport_202609", &[(object, 300)]).await;
    let header = "Order Number,Order Charged Date,Product ID,Currency of Sale,Charged Amount,Country of Buyer";
    let part1 = format!(
        "{header}\nGPA.1,2026-09-01,com.example.app,USD,4.99,US\nGPA.2,2026-09-02,com.example.app,EUR,\"1,000.50\",DE\n"
    );
    let part2 = format!("{header}\nGPA.3,2026-09-30,com.example.other,USD,5.01,US\n");
    mount_media(
        &server,
        object,
        zip_of(&[
            ("salesreport_202609_1.csv", part1.as_bytes()),
            ("salesreport_202609_2.csv", part2.as_bytes()),
        ]),
    )
    .await;

    let out = call(
        &ctx,
        json!({"kind": "sales", "month": "2026-09", "save_to": "sales.csv"}),
    )
    .await
    .unwrap();
    assert_eq!(out["rows"], 3, "{out}");
    assert_eq!(out["unzipped_files"].as_array().unwrap().len(), 2);
    assert_eq!(
        out["summary"]["totals_by_currency"]["Charged Amount"]["USD"],
        10
    );
    assert_eq!(
        out["summary"]["totals_by_currency"]["Charged Amount"]["EUR"],
        1000.5
    );
    assert_eq!(out["summary"]["distinct"]["products"], 2);
    let saved = std::fs::read_to_string(base.join("sales.csv")).unwrap();
    assert_eq!(saved.matches("Order Number").count(), 1);
    assert_eq!(saved.lines().count(), 4);

    // unzip: false — архив как есть, с SHA-256.
    let out = call(
        &ctx,
        json!({"object": object, "save_to": "sales.zip", "unzip": false}),
    )
    .await
    .unwrap();
    assert_eq!(out["sha256"].as_str().unwrap().len(), 64);
    assert!(
        std::fs::read(base.join("sales.zip"))
            .unwrap()
            .starts_with(b"PK")
    );
}

#[tokio::test]
async fn reviews_keep_quoted_newlines_and_raw_mode_keeps_utf16() {
    let server = MockServer::start().await;
    let (_dir, base) = tempdir();
    let ctx = ctx(&server, &base);
    let object = "reviews/reviews_com.example.app_202610.csv";
    mount_list(
        &server,
        "reviews/reviews_com.example.app_202610",
        &[(object, 50)],
    )
    .await;
    let csv = "Package Name,Review Submit Date and Time,Star Rating,Review Text\n\
               com.example.app,2026-10-02T10:00:00Z,5,\"Great\nreally\"\n\
               com.example.app,2026-10-03T10:00:00Z,2,\"Слабо\"\n";
    mount_media(&server, object, utf16le(csv)).await;

    let out = call(
        &ctx,
        json!({"kind": "reviews", "package_name": PACKAGE, "month": "202610", "save_to": "reviews.csv"}),
    )
    .await
    .unwrap();
    assert_eq!(out["rows"], 2, "{out}");
    assert_eq!(out["summary"]["averages"]["Star Rating"], 3.5);
    assert_eq!(
        std::fs::read_to_string(base.join("reviews.csv")).unwrap(),
        csv
    );

    let out = call(
        &ctx,
        json!({"object": object, "save_to": "raw.csv", "to_utf8": false}),
    )
    .await
    .unwrap();
    assert!(out.get("rows").is_none(), "{out}");
    assert_eq!(std::fs::read(base.join("raw.csv")).unwrap(), utf16le(csv));
}

#[tokio::test]
async fn missing_files_and_denied_access_are_explained() {
    let server = MockServer::start().await;
    let (_dir, base) = tempdir();
    let ctx = ctx(&server, &base);
    mount_list(&server, "earnings/earnings_202001", &[]).await;
    let err = call(
        &ctx,
        json!({"kind": "earnings", "month": "2020-01", "save_to": "e.csv"}),
    )
    .await
    .unwrap_err();
    assert!(err.message().contains("no report file"), "{err}");
    assert!(err.message().contains("no data"), "{err}");
    assert!(!base.join("e.csv").exists());

    let (current, _) = today();
    mount_list(
        &server,
        &format!("earnings/earnings_{}", current.compact()),
        &[],
    )
    .await;
    let err = call(
        &ctx,
        json!({"kind": "earnings", "month": current.to_string(), "save_to": "e.csv"}),
    )
    .await
    .unwrap_err();
    assert!(err.message().contains("not generated yet"), "{err}");

    Mock::given(method("GET"))
        .and(path(format!("/storage/v1/b/{BUCKET}/o")))
        .and(query_param("prefix", "sales/salesreport_202608"))
        .respond_with(ResponseTemplate::new(403).set_body_json(json!({
            "error": {"code": 403, "message": "publisher@test-project.iam.gserviceaccount.com does not have storage.objects.list access"}
        })))
        .mount(&server)
        .await;
    let err = call(
        &ctx,
        json!({"kind": "sales", "month": "2026-08", "save_to": "s.csv"}),
    )
    .await
    .unwrap_err();
    assert!(err.message().contains("View financial data"), "{err}");

    let err = call(
        &ctx,
        json!({"kind": "installs", "month": "2026-08", "save_to": "i.csv"}),
    )
    .await
    .unwrap_err();
    assert!(err.message().contains("package_name"), "{err}");
    let err = call(
        &ctx,
        json!({"kind": "installs", "package_name": PACKAGE, "month": "2026-08", "dimension": "planet", "save_to": "i.csv"}),
    )
    .await
    .unwrap_err();
    assert!(err.message().contains("no dimension"), "{err}");
}

#[tokio::test]
async fn several_subscription_files_need_a_product_id() {
    let server = MockServer::start().await;
    let (_dir, base) = tempdir();
    let ctx = ctx(&server, &base);
    let monthly =
        "financial-stats/subscriptions/subscriptions_com.example.app_monthly_202610_country.csv";
    let yearly =
        "financial-stats/subscriptions/subscriptions_com.example.app_yearly_202610_country.csv";
    mount_list(
        &server,
        "financial-stats/subscriptions/subscriptions_com.example.app_",
        &[(monthly, 10), (yearly, 10)],
    )
    .await;
    let args = json!({"kind": "subscriptions", "package_name": PACKAGE, "month": "2026-10", "save_to": "s.csv"});
    let err = call(&ctx, args.clone()).await.unwrap_err();
    assert!(err.message().contains("2 files match"), "{err}");
    assert!(err.message().contains("product_id"), "{err}");

    mount_media(
        &server,
        yearly,
        b"Date,Package Name,Product ID,Country,New Subscriptions\n2026-10-01,com.example.app,yearly,US,3\n".to_vec(),
    )
    .await;
    let mut args = args;
    args["product_id"] = json!("yearly");
    let out = call(&ctx, args).await.unwrap();
    assert_eq!(out["product_id"], "yearly", "{out}");
    assert_eq!(out["summary"]["totals"]["New Subscriptions"], 3);
    assert_eq!(out["source_encoding"], "utf-8");
}
