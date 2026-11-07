//! `listing_export`: страница приложения в локальный каталог формата fastlane `supply`.
//!
//! Edit открывается только на чтение и удаляется в конце (и при ошибке): листинги
//! (`edits.listings.list`), сведения приложения (`edits.details.get`), release notes из
//! релизов треков (`edits.tracks.list`) и изображения (`edits.images.list` по всем локалям
//! и типам). Картинки скачиваются по `url` из ответа (общедоступные адреса изображений
//! Google) через [`super::Context::external`]; SHA-256 скачанного файла сверяется с
//! `sha256` Google, чтобы `image_sync` потом не загружал те же картинки заново.
//!
//! Каталог должен быть новым или пустым: существующие файлы не перезаписываются.

use std::io::Write;
use std::path::{Path, PathBuf};

use play_console_api::AccessLevel;
use play_console_api::executor::upload::sha256_file;
use serde_json::{Map, Value, json};

use super::edits::Edit;
use super::listing::{
    self, DETAILS_FIELDS, ImageFormat, LISTING_FIELDS, RemoteImage, image_types, is_single_type,
    read_only_edit,
};
use super::media::{bool_arg, required_str};
use super::{CompositeTool, Context, ToolError, ToolFuture};

/// Инструменты модуля.
pub fn tools() -> Vec<CompositeTool> {
    vec![CompositeTool {
        name: "listing_export",
        toolset: "listing",
        access: AccessLevel::Read,
        description: "Export the store listing of an app to a new local directory in the \
            fastlane supply format (metadata/android): <locale>/title.txt, \
            short_description.txt, full_description.txt, video.txt, changelogs/<versionCode>.txt \
            (release notes of the releases on the tracks), images/icon.png, featureGraphic.png, \
            tvBanner.png and images/phoneScreenshots/1.png and the other screenshot types, plus \
            the app details (default_language.txt, contact_email.txt, contact_phone.txt, \
            contact_website.txt) in the root. Edit the files and apply them with listing_apply \
            (texts) and image_sync (images). The tool reads through a temporary edit that it \
            deletes at the end; opening an edit discards an uncommitted edit of the same app, so \
            do not run it while someone is editing the app. The directory must be new or \
            empty: existing files are never overwritten.",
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
            "dir": {
                "type": "string",
                "description": "New or empty directory to export to (inside the allowed \
                    directories), for example fastlane/metadata/android."
            },
            "include_images": {
                "type": "boolean",
                "description": "Download the screenshots and graphics. Default: true."
            },
            "include_changelogs": {
                "type": "boolean",
                "description": "Export release notes of the releases on the tracks to \
                    changelogs/<versionCode>.txt. Default: true."
            }
        },
        "required": ["packageName", "dir"],
        "additionalProperties": false
    })
}

fn run(ctx: &Context, args: Value) -> ToolFuture<'_> {
    Box::pin(export(ctx, args))
}

/// Что записано.
#[derive(Default)]
struct Written {
    texts: usize,
    changelogs: usize,
    images: usize,
    image_bytes: u64,
    warnings: Vec<String>,
}

fn path_text(path: &Path) -> Result<&str, ToolError> {
    path.to_str()
        .ok_or_else(|| ToolError::new(format!("unsupported path `{}`", path.display())))
}

/// Новый каталог внутри каталога экспорта.
fn make_dir(ctx: &Context, path: &Path) -> Result<PathBuf, ToolError> {
    ctx.files.resolve_write_dir(path_text(path)?)
}

/// Новый текстовый файл (существующий не перезаписывается).
fn write_new(ctx: &Context, path: &Path, text: &str) -> Result<(), ToolError> {
    let target = ctx.files.resolve_write(path_text(path)?)?;
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&target)
        .map_err(|e| ToolError::new(format!("cannot create `{}`: {e}", path.display())))?;
    file.write_all(text.as_bytes())
        .and_then(|()| file.write_all(if text.ends_with('\n') { b"" } else { b"\n" }))
        .map_err(|e| ToolError::new(format!("cannot write `{}`: {e}", path.display())))
}

async fn export(ctx: &Context, args: Value) -> Result<Value, ToolError> {
    let package = required_str(&args, "packageName")?.to_owned();
    let dir = required_str(&args, "dir")?;
    let include_images = bool_arg(&args, "include_images")?.unwrap_or(true);
    let include_changelogs = bool_arg(&args, "include_changelogs")?.unwrap_or(true);
    let root = ctx.files.resolve_write_dir(dir)?;
    let not_empty = std::fs::read_dir(&root)
        .map_err(|e| ToolError::new(format!("cannot read `{dir}`: {e}")))?
        .next()
        .is_some();
    if not_empty {
        return Err(ToolError::new(format!(
            "`{dir}` is not empty; export to a new directory (existing files are never \
             overwritten)"
        )));
    }

    let ((languages, details, written), mut warnings) = read_only_edit(ctx, &package, |edit| {
        let root = root.clone();
        async move {
            let mut written = Written::default();
            let details = export_details(ctx, &edit, &root, &mut written).await?;
            let listings = listing::remote_listings(ctx, &edit).await?;
            for (language, listing) in &listings {
                let dir = make_dir(ctx, &root.join(language))?;
                for (file, field, _) in LISTING_FIELDS {
                    let text = listing.get(*field).and_then(Value::as_str).unwrap_or("");
                    // Пустое видео не пишется: файл без адреса ничего не значит.
                    if *field == "video" && text.trim().is_empty() {
                        continue;
                    }
                    write_new(ctx, &dir.join(file), text)?;
                    written.texts += 1;
                }
            }
            if include_changelogs {
                export_changelogs(ctx, &edit, &root, &mut written).await?;
            }
            if include_images {
                for language in listings.keys() {
                    export_images(ctx, &edit, &root.join(language), language, &mut written).await?;
                }
            }
            let languages: Vec<String> = listings.keys().cloned().collect();
            Ok((languages, details, written))
        }
    })
    .await?;
    warnings.extend(written.warnings);

    let mut result = json!({
        "packageName": package,
        "dir": root.display().to_string(),
        "languages": languages,
        "details": details,
        "text_files": written.texts,
        "changelogs": written.changelogs,
        "images": written.images,
        "image_bytes": written.image_bytes,
        "next_step": "Edit the files, then call listing_apply with this dir (it shows the \
            differences first, dry_run is the default) and image_sync for the images.",
    });
    if !warnings.is_empty() {
        result["warnings"] = json!(warnings);
    }
    Ok(result)
}

async fn export_details(
    ctx: &Context,
    edit: &Edit,
    root: &Path,
    written: &mut Written,
) -> Result<Value, ToolError> {
    let details = listing::remote_details(ctx, edit).await?;
    let mut exported = Map::new();
    for (file, field) in DETAILS_FIELDS {
        let Some(value) = details.get(*field).and_then(Value::as_str) else {
            continue;
        };
        if value.trim().is_empty() {
            continue;
        }
        write_new(ctx, &root.join(file), value)?;
        written.texts += 1;
        exported.insert((*field).to_owned(), json!(value));
    }
    Ok(Value::Object(exported))
}

/// Release notes релизов треков: `<locale>/changelogs/<versionCode>.txt`, первый релиз
/// с этой версией и языком.
async fn export_changelogs(
    ctx: &Context,
    edit: &Edit,
    root: &Path,
    written: &mut Written,
) -> Result<(), ToolError> {
    let tracks = listing::remote_tracks(ctx, edit).await?;
    let mut done = std::collections::BTreeSet::new();
    for track in &tracks {
        for release in track
            .get("releases")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            let versions: Vec<String> = release
                .get("versionCodes")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(|v| match v {
                    Value::String(s) => Some(s.clone()),
                    Value::Number(n) => Some(n.to_string()),
                    _ => None,
                })
                .filter(|v| v.parse::<i64>().is_ok())
                .collect();
            for note in release
                .get("releaseNotes")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
            {
                let (Some(language), Some(text)) = (
                    note.get("language").and_then(Value::as_str),
                    note.get("text").and_then(Value::as_str),
                ) else {
                    continue;
                };
                if !listing::is_locale(language) {
                    continue;
                }
                for version in &versions {
                    if !done.insert((language.to_owned(), version.clone())) {
                        continue;
                    }
                    let dir = make_dir(ctx, &root.join(language).join("changelogs"))?;
                    write_new(ctx, &dir.join(format!("{version}.txt")), text)?;
                    written.changelogs += 1;
                }
            }
        }
    }
    Ok(())
}

async fn export_images(
    ctx: &Context,
    edit: &Edit,
    locale_dir: &Path,
    language: &str,
    written: &mut Written,
) -> Result<(), ToolError> {
    for image_type in image_types() {
        let images = listing::remote_images(ctx, edit, language, image_type).await?;
        if images.is_empty() {
            continue;
        }
        let images_dir = make_dir(ctx, &locale_dir.join("images"))?;
        let (dir, single) = if is_single_type(image_type) {
            (images_dir, true)
        } else {
            (make_dir(ctx, &images_dir.join(image_type))?, false)
        };
        for (index, image) in images.iter().enumerate() {
            let stem = if single {
                image_type.to_owned()
            } else {
                (index + 1).to_string()
            };
            let label = format!("{language}/{image_type}/{stem}");
            download_image(ctx, image, &dir, &stem, &label, written).await?;
            if single {
                break;
            }
        }
    }
    Ok(())
}

/// Скачивает картинку в `<dir>/<stem>.png` (или `.jpg` по содержимому).
async fn download_image(
    ctx: &Context,
    image: &RemoteImage,
    dir: &Path,
    stem: &str,
    label: &str,
    written: &mut Written,
) -> Result<(), ToolError> {
    let Some(url) = &image.url else {
        written
            .warnings
            .push(format!("{label}: Google Play returned no URL, skipped"));
        return Ok(());
    };
    let partial = ctx
        .files
        .resolve_write(path_text(&dir.join(format!("{stem}.download")))?)?;
    let bytes = ctx
        .external
        .download_to(url, &partial)
        .await
        .map_err(|err| {
            ToolError::new(format!(
                "downloading {label} failed: {}",
                ToolError::from(err)
            ))
        })?;
    let head = {
        use std::io::Read;
        let mut head = [0u8; 8];
        let read = std::fs::File::open(&partial)
            .and_then(|mut file| file.read(&mut head))
            .unwrap_or(0);
        head[..read].to_vec()
    };
    let format = ImageFormat::sniff(&head).unwrap_or(ImageFormat::Png);
    let target = ctx.files.resolve_write(path_text(
        &dir.join(format!("{stem}.{}", format.extension())),
    )?)?;
    std::fs::rename(&partial, &target)
        .map_err(|e| ToolError::new(format!("cannot save {label}: {e}")))?;
    written.images += 1;
    written.image_bytes += bytes;
    if !image.sha256.is_empty() {
        let (sha, _) = sha256_file(&target).await.map_err(ToolError::from)?;
        if sha != image.sha256 {
            written.warnings.push(format!(
                "{label}: the downloaded file differs from the image in Google Play (SHA-256 \
                 mismatch: Google served a preview); image_sync will treat it as a new image"
            ));
        }
    }
    Ok(())
}

#[cfg(test)]
pub(crate) mod tests {
    use std::sync::Arc;

    use play_console_api::executor::upload::sha256_hex;
    use serde_json::json;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use super::*;
    use crate::composite::listing::fixtures::{jpeg, png};
    use crate::composite::testing::{self, DirFiles};

    pub(crate) const EDIT: &str = "/androidpublisher/v3/applications/com.example.app/edits/e1";

    /// Состояние приложения в Google Play для тестов листинга: edit `e1`, два языка,
    /// сведения, трек с release notes и картинки.
    pub(crate) async fn mount_app(server: &MockServer) -> Vec<(String, Vec<u8>)> {
        Mock::given(method("POST"))
            .and(path(
                "/androidpublisher/v3/applications/com.example.app/edits",
            ))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"id": "e1"})))
            .named("edits.insert")
            .mount(server)
            .await;
        Mock::given(method("DELETE"))
            .and(path(EDIT))
            .respond_with(ResponseTemplate::new(204))
            .named("edits.delete")
            .mount(server)
            .await;
        let get = |route: String, body: Value| {
            Mock::given(method("GET"))
                .and(path(route))
                .respond_with(ResponseTemplate::new(200).set_body_json(body))
        };
        get(
            format!("{EDIT}/details"),
            json!({"defaultLanguage": "en-US", "contactEmail": "dev@example.com"}),
        )
        .mount(server)
        .await;
        get(
            format!("{EDIT}/listings"),
            json!({"listings": [
                {"language": "en-US", "title": "Example", "shortDescription": "Short",
                 "fullDescription": "Line one\nLine two", "video": ""},
                {"language": "de-DE", "title": "Beispiel", "shortDescription": "Kurz",
                 "fullDescription": "Zeile"}
            ]}),
        )
        .mount(server)
        .await;
        get(
            format!("{EDIT}/tracks"),
            json!({"tracks": [{"track": "production", "releases": [{
                "status": "completed", "versionCodes": ["42"],
                "releaseNotes": [{"language": "en-US", "text": "Fixes"}]
            }, {
                "status": "inProgress", "versionCodes": ["43"], "userFraction": 0.1
            }]}]}),
        )
        .mount(server)
        .await;
        let icon = png(512, 512, 1);
        let shot1 = png(1080, 1920, 2);
        let shot2 = jpeg(1080, 1920, 3);
        let mut images = Vec::new();
        for (language, image_type, files) in [
            ("en-US", "icon", vec![("icon", icon.clone())]),
            (
                "en-US",
                "phoneScreenshots",
                vec![("s1", shot1.clone()), ("s2", shot2.clone())],
            ),
        ] {
            let list: Vec<Value> = files
                .iter()
                .map(|(id, bytes)| {
                    json!({"id": id, "sha256": sha256_hex(bytes),
                           "url": format!("{}/img/{id}", server.uri())})
                })
                .collect();
            get(
                format!("{EDIT}/listings/{language}/{image_type}"),
                json!({"images": list}),
            )
            .mount(server)
            .await;
            for (id, bytes) in files {
                Mock::given(method("GET"))
                    .and(path(format!("/img/{id}")))
                    .respond_with(ResponseTemplate::new(200).set_body_bytes(bytes.clone()))
                    .mount(server)
                    .await;
                images.push((format!("{language}/{image_type}/{id}"), bytes));
            }
        }
        // Остальные типы и языки — без картинок.
        Mock::given(method("GET"))
            .and(wiremock::matchers::path_regex(format!(
                "^{EDIT}/listings/[^/]+/[A-Za-z]+$"
            )))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({})))
            .with_priority(10)
            .mount(server)
            .await;
        images
    }

    pub(crate) fn context(server: &MockServer, dir: &Path, access: AccessLevel) -> Context {
        // Канонический корень: во временном каталоге macOS `/var` — ссылка на `/private/var`.
        let root = dir.canonicalize().unwrap();
        testing::context(&server.uri(), access, Arc::new(DirFiles::new(&root))).unwrap()
    }

    #[tokio::test]
    async fn exports_texts_details_changelogs_and_images() {
        let server = MockServer::start().await;
        let images = mount_app(&server).await;
        let dir = tempfile::tempdir().unwrap();
        let ctx = context(&server, dir.path(), AccessLevel::Read);
        let result = export(
            &ctx,
            json!({"packageName": "com.example.app", "dir": "metadata"}),
        )
        .await
        .unwrap();
        let root = dir.path().join("metadata");
        let read = |p: &str| std::fs::read_to_string(root.join(p)).unwrap();
        assert_eq!(read("en-US/title.txt"), "Example\n");
        assert_eq!(read("en-US/full_description.txt"), "Line one\nLine two\n");
        assert!(!root.join("en-US/video.txt").exists());
        assert_eq!(read("de-DE/short_description.txt"), "Kurz\n");
        assert_eq!(read("default_language.txt"), "en-US\n");
        assert_eq!(read("contact_email.txt"), "dev@example.com\n");
        assert_eq!(read("en-US/changelogs/42.txt"), "Fixes\n");
        assert_eq!(
            std::fs::read(root.join("en-US/images/icon.png")).unwrap(),
            images[0].1
        );
        assert_eq!(
            std::fs::read(root.join("en-US/images/phoneScreenshots/1.png")).unwrap(),
            images[1].1
        );
        assert_eq!(
            std::fs::read(root.join("en-US/images/phoneScreenshots/2.jpg")).unwrap(),
            images[2].1
        );
        assert_eq!(result["languages"], json!(["de-DE", "en-US"]));
        assert_eq!(result["images"], 3);
        assert_eq!(result["changelogs"], 1);
        assert!(result.get("warnings").is_none(), "{result}");

        // Edit удалён, записи нет.
        let requests = server.received_requests().await.unwrap();
        let writes: Vec<String> = requests
            .iter()
            .filter(|r| r.method.as_str() != "GET")
            .map(|r| format!("{} {}", r.method, r.url.path()))
            .collect();
        assert_eq!(
            writes,
            vec![
                "POST /androidpublisher/v3/applications/com.example.app/edits".to_owned(),
                format!("DELETE {EDIT}"),
            ]
        );
    }

    #[tokio::test]
    async fn refuses_a_directory_with_files() {
        let server = MockServer::start().await;
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("metadata")).unwrap();
        std::fs::write(dir.path().join("metadata/keep.txt"), "x").unwrap();
        let ctx = context(&server, dir.path(), AccessLevel::Read);
        let err = export(
            &ctx,
            json!({"packageName": "com.example.app", "dir": "metadata"}),
        )
        .await
        .unwrap_err();
        assert!(err.message().contains("not empty"), "{err}");
        assert!(server.received_requests().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn read_errors_delete_the_edit() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"id": "e1"})))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(403).set_body_json(json!({
                "error": {"code": 403, "status": "PERMISSION_DENIED", "message": "No access."}
            })))
            .mount(&server)
            .await;
        Mock::given(method("DELETE"))
            .and(path(EDIT))
            .respond_with(ResponseTemplate::new(204))
            .expect(1)
            .mount(&server)
            .await;
        let dir = tempfile::tempdir().unwrap();
        let ctx = context(&server, dir.path(), AccessLevel::Read);
        let err = export(
            &ctx,
            json!({"packageName": "com.example.app", "dir": "out", "include_images": false}),
        )
        .await
        .unwrap_err();
        assert!(err.message().contains("No access."), "{err}");
    }
}
