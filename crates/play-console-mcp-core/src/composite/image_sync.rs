//! `image_sync`: картинки страницы приложения из каталога формата fastlane `supply`.
//!
//! Типы: phoneScreenshots, sevenInchScreenshots, tenInchScreenshots, tvScreenshots,
//! wearScreenshots (каталог `<locale>/images/<тип>/`, порядок — по именам файлов,
//! `2.png` раньше `10.png`) и icon, featureGraphic, tvBanner (файл
//! `<locale>/images/<тип>.png|jpg`). Тип, файла или каталога которого нет, не трогается.
//!
//! 1. До запросов: формат (PNG или JPEG по содержимому и расширению), размер файла,
//!    размеры в пикселях по правилам Google Play и число картинок (до 8 скриншотов типа,
//!    одна картинка для icon, featureGraphic и tvBanner), повторы.
//! 2. Edit только на чтение: `edits.images.list` по каждому языку и типу, сравнение
//!    по SHA-256. Картинки, которых нет в Google Play, загружаются (`edits.images.upload`,
//!    простая загрузка); лишние удаляются только с `delete_extra`. Если порядок
//!    скриншотов отличается, а `delete_extra` есть, тип пересобирается
//!    (`edits.images.deleteall` и загрузка по порядку); без флага загружаются только
//!    недостающие и ответ отмечает другой порядок. Новая картинка icon, featureGraphic и
//!    tvBanner заменяет прежнюю.
//! 3. `dry_run` — только план. Иначе один edit через помощник [`super::edits`]: состояние
//!    читается заново и применяется.

use std::path::Path;

use play_console_api::AccessLevel;
use play_console_api::executor::upload::{UploadProtocol, sha256_hex};
use serde_json::{Map, Value, json};

use super::edits::{self, Edit, EditOptions};
use super::listing::{
    self, ImageFormat, MAX_SCREENSHOTS, RemoteImage, check_image, dir_entries, image_types,
    is_locale, is_single_type, read_only_edit,
};
use super::media::{self, bool_arg, required_str};
use super::{CompositeTool, Context, ToolError, ToolFuture};

const UPLOAD_IMAGE: &str = "androidpublisher.edits.images.upload";
const DELETE_IMAGE: &str = "androidpublisher.edits.images.delete";
const DELETE_ALL_IMAGES: &str = "androidpublisher.edits.images.deleteall";

/// Инструменты модуля.
pub fn tools() -> Vec<CompositeTool> {
    vec![CompositeTool {
        name: "image_sync",
        toolset: "listing",
        access: AccessLevel::Write,
        description: concat!(
            "Synchronize store listing images from a local directory in the fastlane supply ",
            "format: <locale>/images/phoneScreenshots/ (and sevenInchScreenshots, ",
            "tenInchScreenshots, tvScreenshots, wearScreenshots; order by file name) and ",
            "<locale>/images/icon.png, featureGraphic.png, tvBanner.png. Images are compared ",
            "by SHA-256 with the ones on Google Play: missing ones are uploaded, extra ones are ",
            "deleted only with `delete_extra` (which also rebuilds a type whose order differs). ",
            "Types without a local file or directory are left alone. Format, file size, pixel ",
            "size and count are checked before any request. `dry_run` returns the plan only. ",
            "The tool works in an edit: it opens one, applies the changes, validates them and ",
            "commits only when `commit` is true and the server allows destructive actions; ",
            "otherwise it returns the validated edit's id. Google Play keeps one active edit ",
            "per app: opening an edit discards an uncommitted edit that another tool or a ",
            "person in Play Console is working on, so do not run edit tools for the same app ",
            "in parallel."
        ),
        input_schema,
        uses_local_files: true,
        run,
    }]
}

fn input_schema() -> Value {
    let types: Vec<&str> = image_types().collect();
    let mut properties = edits::schema_properties();
    let own = json!({
        "dir": {
            "type": "string",
            "description": "Listing directory in the fastlane supply format (inside the allowed \
                directories), for example fastlane/metadata/android."
        },
        "languages": {
            "type": "array",
            "items": {"type": "string"},
            "description": "Only these languages (directory names such as en-US). Default: \
                every language directory."
        },
        "image_types": {
            "type": "array",
            "items": {"type": "string", "enum": types},
            "description": "Only these image types. Default: all."
        },
        "delete_extra": {
            "type": "boolean",
            "description": "Delete images on Google Play that are not in the directory, and \
                rebuild screenshot types whose order differs. Default: false."
        },
        "dry_run": {
            "type": "boolean",
            "description": "Only return the plan, change nothing. Default: false."
        }
    });
    if let Value::Object(own) = own {
        properties.extend(own);
    }
    json!({
        "type": "object",
        "properties": properties,
        "required": ["packageName", "dir"],
        "additionalProperties": false
    })
}

fn run(ctx: &Context, args: Value) -> ToolFuture<'_> {
    Box::pin(sync(ctx, args))
}

/// Локальная картинка.
#[derive(Debug, Clone)]
struct LocalImage {
    /// Путь в каталоге для ответа (`en-US/images/icon.png`).
    label: String,
    /// Канонический путь.
    path: std::path::PathBuf,
    sha256: String,
    format: ImageFormat,
}

/// Картинки одного языка и типа.
#[derive(Debug, Clone)]
struct Slot {
    language: String,
    image_type: &'static str,
    local: Vec<LocalImage>,
}

/// Что сделать с одним языком и типом.
#[derive(Debug, Clone, Default)]
struct SlotPlan {
    delete_all: bool,
    delete: Vec<RemoteImage>,
    upload: Vec<usize>,
    kept_extra: usize,
    order_differs: bool,
    remote: usize,
}

impl SlotPlan {
    fn is_empty(&self) -> bool {
        !self.delete_all && self.delete.is_empty() && self.upload.is_empty()
    }

    fn describe(&self, slot: &Slot) -> Value {
        let mut entry = json!({
            "language": slot.language,
            "image_type": slot.image_type,
            "local": slot.local.len(),
            "remote": self.remote,
            "upload": self.upload.iter().map(|i| slot.local[*i].label.clone()).collect::<Vec<_>>(),
        });
        if self.delete_all {
            entry["delete_all"] = json!(true);
        }
        if !self.delete.is_empty() {
            entry["delete"] = json!(self.delete.iter().map(|i| i.id.clone()).collect::<Vec<_>>());
        }
        if self.kept_extra > 0 {
            entry["kept_extra"] = json!(self.kept_extra);
        }
        if self.order_differs {
            entry["order_differs"] = json!(true);
        }
        entry
    }
}

/// План для одного типа: сравнение по SHA-256 (см. модуль).
fn plan_slot(slot: &Slot, remote: &[RemoteImage], delete_extra: bool) -> Result<SlotPlan, String> {
    let local: Vec<&str> = slot.local.iter().map(|i| i.sha256.as_str()).collect();
    let remote_shas: Vec<&str> = remote.iter().map(|i| i.sha256.as_str()).collect();
    let mut plan = SlotPlan {
        remote: remote.len(),
        ..SlotPlan::default()
    };
    if local == remote_shas {
        return Ok(plan);
    }
    if is_single_type(slot.image_type) {
        // Новая картинка заменяет прежнюю.
        if remote_shas.first() != local.first() || remote.len() > 1 {
            plan.upload = vec![0];
        }
        return Ok(plan);
    }
    let missing: Vec<usize> = (0..local.len())
        .filter(|i| !remote_shas.contains(&local[*i]))
        .collect();
    let extra: Vec<RemoteImage> = remote
        .iter()
        .filter(|i| !local.contains(&i.sha256.as_str()))
        .cloned()
        .collect();
    let kept: Vec<&str> = remote_shas
        .iter()
        .copied()
        .filter(|sha| local.contains(sha))
        .collect();
    let expected: Vec<&str> = kept
        .iter()
        .copied()
        .chain(missing.iter().map(|i| local[*i]))
        .collect();
    let in_order = expected == local;
    if !in_order && delete_extra {
        plan.delete_all = true;
        plan.upload = (0..local.len()).collect();
        return Ok(plan);
    }
    plan.order_differs = !in_order;
    plan.upload = missing;
    if delete_extra {
        plan.delete = extra;
    } else {
        plan.kept_extra = extra.len();
    }
    let total = kept.len() + plan.upload.len() + plan.kept_extra;
    if total > MAX_SCREENSHOTS {
        return Err(format!(
            "{}/{}: {total} images after the upload, Google Play allows at most \
             {MAX_SCREENSHOTS}; pass delete_extra to delete the images that are not in the \
             directory",
            slot.language, slot.image_type
        ));
    }
    Ok(plan)
}

fn string_list(args: &Value, name: &str) -> Result<Option<Vec<String>>, ToolError> {
    match args.get(name) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Array(items)) => items
            .iter()
            .map(|item| {
                item.as_str()
                    .map(str::to_owned)
                    .ok_or_else(|| ToolError::new(format!("`{name}` must be a list of strings")))
            })
            .collect::<Result<Vec<_>, _>>()
            .map(Some),
        Some(_) => Err(ToolError::new(format!(
            "`{name}` must be a list of strings"
        ))),
    }
}

fn is_image_file(name: &str) -> bool {
    Path::new(name)
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase)
        .is_some_and(|e| matches!(e.as_str(), "png" | "jpg" | "jpeg"))
}

/// Читает и проверяет картинку каталога.
fn load_image(
    ctx: &Context,
    path: &Path,
    label: String,
    image_type: &str,
    errors: &mut Vec<String>,
) -> Result<Option<LocalImage>, ToolError> {
    let text = path
        .to_str()
        .ok_or_else(|| ToolError::new(format!("unsupported file name `{}`", path.display())))?;
    let canonical = ctx.files.resolve_read(text)?;
    let bytes = std::fs::read(&canonical)
        .map_err(|e| ToolError::new(format!("cannot read `{label}`: {e}")))?;
    match check_image(image_type, &label, &bytes) {
        Ok(format) => Ok(Some(LocalImage {
            label,
            path: canonical,
            sha256: sha256_hex(&bytes),
            format,
        })),
        Err(err) => {
            errors.push(err);
            Ok(None)
        }
    }
}

/// Картинки каталога по языкам и типам; все ошибки проверки — одной ошибкой.
fn scan(
    ctx: &Context,
    dir: &str,
    languages: Option<&[String]>,
    types: &[&'static str],
) -> Result<Vec<Slot>, ToolError> {
    let root = ctx.files.resolve_read_dir(dir)?;
    let mut slots = Vec::new();
    let mut errors = Vec::new();
    let mut found_languages = Vec::new();
    for (language, locale_dir, is_dir) in dir_entries(&root)? {
        if !is_dir || !is_locale(&language) {
            continue;
        }
        if languages.is_some_and(|wanted| !wanted.contains(&language)) {
            continue;
        }
        found_languages.push(language.clone());
        let images = locale_dir.join("images");
        if !images.is_dir() {
            continue;
        }
        let entries = dir_entries(&images)?;
        for image_type in types {
            let mut local = Vec::new();
            if is_single_type(image_type) {
                let files: Vec<_> = entries
                    .iter()
                    .filter(|(name, _, is_dir)| {
                        !is_dir
                            && is_image_file(name)
                            && Path::new(name).file_stem().and_then(|s| s.to_str())
                                == Some(*image_type)
                    })
                    .collect();
                if files.len() > 1 {
                    errors.push(format!(
                        "{language}/images: more than one {image_type} file; keep one"
                    ));
                    continue;
                }
                for (name, path, _) in files {
                    let label = format!("{language}/images/{name}");
                    local.extend(load_image(ctx, path, label, image_type, &mut errors)?);
                }
                if local.is_empty() {
                    continue;
                }
            } else {
                let type_dir = images.join(image_type);
                if !type_dir.is_dir() {
                    continue;
                }
                for (name, path, is_dir) in dir_entries(&type_dir)? {
                    let label = format!("{language}/images/{image_type}/{name}");
                    if is_dir || !is_image_file(&name) {
                        errors.push(format!("{label}: not a .png, .jpg or .jpeg file"));
                        continue;
                    }
                    local.extend(load_image(ctx, &path, label, image_type, &mut errors)?);
                }
                if local.len() > MAX_SCREENSHOTS {
                    errors.push(format!(
                        "{language}/images/{image_type}: {} images, Google Play allows at most \
                         {MAX_SCREENSHOTS}",
                        local.len()
                    ));
                }
                for (i, image) in local.iter().enumerate() {
                    if let Some(first) = local[..i].iter().find(|o| o.sha256 == image.sha256) {
                        errors.push(format!(
                            "{} is the same image as {}",
                            image.label, first.label
                        ));
                    }
                }
            }
            slots.push(Slot {
                language: language.clone(),
                image_type,
                local,
            });
        }
    }
    if let Some(wanted) = languages {
        for language in wanted {
            if !found_languages.contains(language) {
                errors.push(format!("{language}: no such language directory in `{dir}`"));
            }
        }
    }
    if !errors.is_empty() {
        return Err(ToolError::new(format!(
            "the images do not pass the Google Play checks; nothing was sent:\n- {}",
            errors.join("\n- ")
        )));
    }
    if slots.is_empty() {
        return Err(ToolError::new(format!(
            "`{dir}` has no images (<locale>/images/phoneScreenshots/, \
             <locale>/images/icon.png, ...)"
        )));
    }
    Ok(slots)
}

/// Планы по всем слотам в edit.
async fn plan_all(
    ctx: &Context,
    edit: &Edit,
    slots: &[Slot],
    delete_extra: bool,
) -> Result<Vec<SlotPlan>, ToolError> {
    let mut plans = Vec::new();
    let mut errors = Vec::new();
    for slot in slots {
        let remote = listing::remote_images(ctx, edit, &slot.language, slot.image_type).await?;
        match plan_slot(slot, &remote, delete_extra) {
            Ok(plan) => plans.push(plan),
            Err(err) => {
                errors.push(err);
                plans.push(SlotPlan::default());
            }
        }
    }
    if !errors.is_empty() {
        return Err(ToolError::new(format!(
            "nothing was changed:\n- {}",
            errors.join("\n- ")
        )));
    }
    Ok(plans)
}

async fn apply_slot(
    ctx: &Context,
    edit: &Edit,
    slot: &Slot,
    plan: &SlotPlan,
) -> Result<Vec<Value>, ToolError> {
    let what = format!("{}/{}", slot.language, slot.image_type);
    let params = [
        ("language", slot.language.as_str()),
        ("imageType", slot.image_type),
    ];
    if plan.delete_all {
        let request = edit.request(DELETE_ALL_IMAGES, &params)?;
        ctx.api.execute(request).await.map_err(|err| {
            ToolError::new(format!(
                "deleting the {what} images failed: {}",
                edits::api_error(err)
            ))
        })?;
    }
    for image in &plan.delete {
        let mut with_id = params.to_vec();
        with_id.push(("imageId", image.id.as_str()));
        let request = edit.request(DELETE_IMAGE, &with_id)?;
        ctx.api.execute(request).await.map_err(|err| {
            ToolError::new(format!(
                "deleting image `{}` of {what} failed: {}",
                image.id,
                edits::api_error(err)
            ))
        })?;
    }
    let mut uploaded = Vec::new();
    for index in &plan.upload {
        let image = &slot.local[*index];
        let mut all = vec![
            ("packageName", edit.package_name.as_str()),
            ("editId", edit.id.as_str()),
        ];
        all.extend_from_slice(&params);
        let outcome = media::upload(
            ctx,
            UPLOAD_IMAGE,
            &all,
            &[],
            &image.path,
            image.format.content_type(),
            Some(UploadProtocol::Simple),
        )
        .await
        .map_err(|err| {
            ToolError::new(format!(
                "uploading {} failed: {}",
                image.label,
                edits::api_error(err)
            ))
        })?;
        let response = media::response_json(&outcome);
        uploaded.push(json!({
            "file": image.label,
            "id": response.pointer("/image/id"),
            "sha256": outcome.sha256,
        }));
    }
    Ok(uploaded)
}

async fn sync(ctx: &Context, args: Value) -> Result<Value, ToolError> {
    let options = EditOptions::from_args(&args)?;
    let dir = required_str(&args, "dir")?;
    let languages = string_list(&args, "languages")?;
    let types: Vec<&'static str> = match string_list(&args, "image_types")? {
        None => image_types().collect(),
        Some(wanted) => {
            let mut types = Vec::new();
            for name in &wanted {
                let Some(known) = image_types().find(|t| *t == name.as_str()) else {
                    return Err(ToolError::new(format!(
                        "unknown image type `{name}`; use {}",
                        image_types().collect::<Vec<_>>().join(", ")
                    )));
                };
                types.push(known);
            }
            types
        }
    };
    let delete_extra = bool_arg(&args, "delete_extra")?.unwrap_or(false);
    let dry_run = bool_arg(&args, "dry_run")?.unwrap_or(false);
    // Проверки картинок — до любых запросов.
    let slots = scan(ctx, dir, languages.as_deref(), &types)?;

    let package = options.package_name.clone();
    let (plans, warnings) = read_only_edit(ctx, &package, |edit| {
        let slots = &slots;
        async move { plan_all(ctx, &edit, slots, delete_extra).await }
    })
    .await?;

    let changed: Vec<Slot> = slots
        .iter()
        .zip(&plans)
        .filter(|(_, plan)| !plan.is_empty())
        .map(|(slot, _)| slot.clone())
        .collect();
    let mut result = Map::new();
    result.insert("packageName".into(), json!(package));
    result.insert("dry_run".into(), json!(dry_run));
    result.insert(
        "changes".into(),
        Value::Array(
            slots
                .iter()
                .zip(&plans)
                .filter(|(_, plan)| !plan.is_empty() || plan.kept_extra > 0 || plan.order_differs)
                .map(|(slot, plan)| plan.describe(slot))
                .collect(),
        ),
    );
    result.insert(
        "unchanged".into(),
        json!(plans.iter().filter(|plan| plan.is_empty()).count()),
    );
    if !warnings.is_empty() {
        result.insert("warnings".into(), json!(warnings));
    }
    if changed.is_empty() {
        result.insert(
            "next_step".into(),
            json!("The images on Google Play already match the directory; nothing to upload."),
        );
        return Ok(Value::Object(result));
    }
    if dry_run {
        result.insert(
            "next_step".into(),
            json!("Call image_sync again with dry_run false to apply this plan."),
        );
        return Ok(Value::Object(result));
    }

    let outcome = edits::run(ctx, &options, |edit| {
        let changed = &changed;
        async move {
            // Состояние заново: оно могло измениться после проверки.
            let plans = plan_all(ctx, &edit, changed, delete_extra).await?;
            let mut done = Vec::new();
            for (slot, plan) in changed.iter().zip(&plans) {
                if plan.is_empty() {
                    continue;
                }
                let uploaded = apply_slot(ctx, &edit, slot, plan).await?;
                let mut entry = plan.describe(slot);
                entry["uploaded"] = Value::Array(uploaded);
                done.push(entry);
            }
            Ok(done)
        }
    })
    .await?;
    result.insert("changes".into(), Value::Array(outcome.output.clone()));
    for (key, value) in outcome.summary() {
        result.insert(key, value);
    }
    Ok(Value::Object(result))
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use serde_json::json;
    use wiremock::matchers::{method, path, query_param};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use super::*;
    use crate::composite::listing::fixtures::{jpeg, png};
    use crate::composite::listing_export::tests::{EDIT, context, mount_app};

    fn args(extra: Value) -> Value {
        let mut args = json!({"packageName": "com.example.app", "dir": "metadata"});
        if let (Value::Object(args), Value::Object(extra)) = (&mut args, extra) {
            args.extend(extra);
        }
        args
    }

    fn slot(image_type: &'static str, shas: &[&str]) -> Slot {
        Slot {
            language: "en-US".into(),
            image_type,
            local: shas
                .iter()
                .map(|sha| LocalImage {
                    label: format!("{sha}.png"),
                    path: std::path::PathBuf::from(format!("{sha}.png")),
                    sha256: (*sha).into(),
                    format: ImageFormat::Png,
                })
                .collect(),
        }
    }

    fn remote(shas: &[&str]) -> Vec<RemoteImage> {
        shas.iter()
            .map(|sha| RemoteImage {
                id: format!("id-{sha}"),
                sha256: (*sha).into(),
                url: None,
            })
            .collect()
    }

    #[test]
    fn plans() {
        let s = slot("phoneScreenshots", &["a", "b", "c"]);
        assert!(
            plan_slot(&s, &remote(&["a", "b", "c"]), false)
                .unwrap()
                .is_empty()
        );
        // Не хватает в конце: только загрузка.
        let plan = plan_slot(&s, &remote(&["a", "b"]), false).unwrap();
        assert_eq!(plan.upload, vec![2]);
        assert!(!plan.order_differs);
        // Лишняя без флага остаётся, с флагом удаляется.
        let plan = plan_slot(&s, &remote(&["a", "x", "b", "c"]), false).unwrap();
        assert!(plan.is_empty() && plan.kept_extra == 1);
        let plan = plan_slot(&s, &remote(&["a", "x", "b", "c"]), true).unwrap();
        assert_eq!(plan.delete[0].id, "id-x");
        assert!(plan.upload.is_empty());
        // Другой порядок: с флагом — пересборка, без — отметка.
        let plan = plan_slot(&s, &remote(&["b", "a", "c"]), true).unwrap();
        assert!(plan.delete_all && plan.upload == vec![0, 1, 2]);
        let plan = plan_slot(&s, &remote(&["b", "a"]), false).unwrap();
        assert!(plan.order_differs && plan.upload == vec![2]);
        // Больше восьми.
        let err = plan_slot(
            &s,
            &remote(&["1", "2", "3", "4", "5", "6", "7", "a"]),
            false,
        )
        .unwrap_err();
        assert!(err.contains("at most 8"), "{err}");
        // Одна картинка заменяется.
        let icon = slot("icon", &["n"]);
        assert_eq!(
            plan_slot(&icon, &remote(&["o"]), false).unwrap().upload,
            vec![0]
        );
        assert!(plan_slot(&icon, &remote(&["n"]), false).unwrap().is_empty());
    }

    #[tokio::test]
    async fn exported_images_are_in_sync() {
        let server = MockServer::start().await;
        mount_app(&server).await;
        let dir = tempfile::tempdir().unwrap();
        let ctx = context(&server, dir.path(), AccessLevel::Write);
        let export = crate::composite::listing_export::tools()[0].run;
        export(
            &ctx,
            json!({"packageName": "com.example.app", "dir": "metadata"}),
        )
        .await
        .unwrap();
        let result = sync(&ctx, args(json!({"delete_extra": true})))
            .await
            .unwrap();
        assert_eq!(result["changes"], json!([]), "{result}");
        assert_eq!(result["unchanged"], 2);
        let writes = server
            .received_requests()
            .await
            .unwrap()
            .iter()
            .filter(|r| r.method.as_str() != "GET")
            .count();
        // Открытие и удаление edit экспорта и сверки, без загрузок.
        assert_eq!(writes, 4);
    }

    #[tokio::test]
    async fn uploads_missing_and_deletes_extra() {
        let server = MockServer::start().await;
        mount_app(&server).await;
        let dir = tempfile::tempdir().unwrap();
        let ctx = context(&server, dir.path(), AccessLevel::Write);
        let export = crate::composite::listing_export::tools()[0].run;
        export(
            &ctx,
            json!({"packageName": "com.example.app", "dir": "metadata"}),
        )
        .await
        .unwrap();
        let shots = dir.path().join("metadata/en-US/images/phoneScreenshots");
        // Второй скриншот убран, добавлен третий; иконка заменена.
        std::fs::remove_file(shots.join("2.jpg")).unwrap();
        std::fs::write(shots.join("3.png"), png(1080, 1920, 9)).unwrap();
        let icon = dir.path().join("metadata/en-US/images/icon.png");
        std::fs::remove_file(&icon).unwrap();
        std::fs::write(&icon, png(512, 512, 7)).unwrap();

        let uploads = Arc::new(Mutex::new(Vec::new()));
        let seen = uploads.clone();
        Mock::given(method("POST"))
            .and(path(format!(
                "/upload{EDIT}/listings/en-US/phoneScreenshots"
            )))
            .and(query_param("uploadType", "media"))
            .respond_with(move |request: &wiremock::Request| {
                seen.lock().unwrap().push(request.body.clone());
                ResponseTemplate::new(200).set_body_json(json!({"image": {"id": "new"}}))
            })
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path(format!("/upload{EDIT}/listings/en-US/icon")))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(json!({"image": {"id": "icon2"}})),
            )
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("DELETE"))
            .and(path(format!("{EDIT}/listings/en-US/phoneScreenshots/s2")))
            .respond_with(ResponseTemplate::new(204))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path(format!("{EDIT}:validate")))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"id": "e1"})))
            .expect(1)
            .mount(&server)
            .await;

        // Сначала план.
        let plan = sync(&ctx, args(json!({"delete_extra": true, "dry_run": true})))
            .await
            .unwrap();
        assert_eq!(plan["changes"].as_array().unwrap().len(), 2, "{plan}");

        let result = sync(&ctx, args(json!({"delete_extra": true})))
            .await
            .unwrap();
        assert_eq!(result["committed"], false, "{result}");
        let changes = result["changes"].as_array().unwrap();
        assert_eq!(changes[0]["image_type"], "phoneScreenshots");
        assert_eq!(changes[0]["delete"], json!(["s2"]));
        assert_eq!(
            changes[0]["upload"],
            json!(["en-US/images/phoneScreenshots/3.png"])
        );
        assert_eq!(changes[1]["image_type"], "icon");
        assert_eq!(uploads.lock().unwrap()[0], png(1080, 1920, 9));
    }

    #[tokio::test]
    async fn invalid_images_fail_before_requests() {
        let server = MockServer::start().await;
        let dir = tempfile::tempdir().unwrap();
        let images = dir.path().join("metadata/en-US/images");
        std::fs::create_dir_all(images.join("phoneScreenshots")).unwrap();
        std::fs::write(images.join("icon.png"), jpeg(512, 512, 1)).unwrap();
        std::fs::write(images.join("featureGraphic.png"), png(1000, 500, 1)).unwrap();
        for i in 1..=9 {
            std::fs::write(
                images.join(format!("phoneScreenshots/{i}.png")),
                png(1080, 1920, i),
            )
            .unwrap();
        }
        std::fs::write(images.join("phoneScreenshots/notes.txt"), "x").unwrap();
        let ctx = context(&server, dir.path(), AccessLevel::Write);
        let err = sync(&ctx, args(json!({}))).await.unwrap_err();
        let message = err.message();
        assert!(
            message.contains("icon.png: the file is a jpg image"),
            "{message}"
        );
        assert!(
            message.contains("featureGraphic.png: 1000 x 500"),
            "{message}"
        );
        assert!(message.contains("9 images"), "{message}");
        assert!(message.contains("notes.txt"), "{message}");
        assert!(server.received_requests().await.unwrap().is_empty());

        let err = sync(&ctx, args(json!({"image_types": ["banner"]})))
            .await
            .unwrap_err();
        assert!(err.message().contains("unknown image type"), "{err}");
        let err = sync(&ctx, args(json!({"languages": ["fr-FR"]})))
            .await
            .unwrap_err();
        assert!(err.message().contains("fr-FR"), "{err}");
    }
}
