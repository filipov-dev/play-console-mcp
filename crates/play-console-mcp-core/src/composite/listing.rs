//! Общее для инструментов страницы приложения (`listing_export`, `listing_apply`,
//! `image_sync`): формат каталога, чтение edit только на чтение, запросы листинга и
//! проверки изображений.
//!
//! Каталог — в формате fastlane `supply` (`fastlane/metadata/android`), готовый каталог
//! подхватывается как есть:
//!
//! ```text
//! <dir>/default_language.txt, contact_email.txt, contact_phone.txt, contact_website.txt
//! <dir>/<locale>/title.txt                  (до 30 символов)
//! <dir>/<locale>/short_description.txt      (до 80 символов)
//! <dir>/<locale>/full_description.txt       (до 4000 символов)
//! <dir>/<locale>/video.txt                  (адрес видео YouTube)
//! <dir>/<locale>/changelogs/<versionCode>.txt   (release notes, до 500 символов)
//! <dir>/<locale>/images/icon.png, featureGraphic.png, tvBanner.png
//! <dir>/<locale>/images/phoneScreenshots/1.png …  (и sevenInch, tenInch, tv, wear)
//! ```
//!
//! Сведения приложения (`AppDetails`) fastlane не хранит; здесь они лежат в корне
//! каталога отдельными файлами. Длины считаются в символах Unicode, текст сравнивается
//! без пробелов и переводов строк по краям (файлы обычно заканчиваются переводом строки).
//!
//! Каталог читается только через [`super::LocalFiles`]: сам каталог —
//! `resolve_read_dir`, каждый файл — `resolve_read` (символическая ссылка внутри
//! каталога не выводит за разрешённые каталоги). Символические ссылки на каталоги не
//! обходятся.

use std::collections::BTreeMap;
use std::future::Future;
use std::path::{Path, PathBuf};

use play_console_api::executor::{ApiError, ApiRequest, ResponseBody};
use serde_json::{Value, json};

use super::edits::{self, Edit};
use super::{Context, ToolError, endpoint};

/// Поля листинга: файл, поле `Listing` API, наибольшая длина.
pub(crate) const LISTING_FIELDS: &[(&str, &str, Option<usize>)] = &[
    ("title.txt", "title", Some(30)),
    ("short_description.txt", "shortDescription", Some(80)),
    ("full_description.txt", "fullDescription", Some(4000)),
    ("video.txt", "video", None),
];

/// Сведения приложения: файл в корне каталога и поле `AppDetails`.
pub(crate) const DETAILS_FIELDS: &[(&str, &str)] = &[
    ("default_language.txt", "defaultLanguage"),
    ("contact_email.txt", "contactEmail"),
    ("contact_phone.txt", "contactPhone"),
    ("contact_website.txt", "contactWebsite"),
];

/// Наибольшая длина release notes одной локали.
pub(crate) const RELEASE_NOTES_LIMIT: usize = super::bundle_upload::RELEASE_NOTES_LIMIT;

/// Типы изображений с несколькими картинками (каталог `images/<тип>/`).
pub(crate) const SCREENSHOT_TYPES: &[&str] = &[
    "phoneScreenshots",
    "sevenInchScreenshots",
    "tenInchScreenshots",
    "tvScreenshots",
    "wearScreenshots",
];

/// Типы изображений из одной картинки (файл `images/<тип>.png`).
pub(crate) const SINGLE_TYPES: &[&str] = &["icon", "featureGraphic", "tvBanner"];

/// Наибольшее число картинок одного типа скриншотов.
pub(crate) const MAX_SCREENSHOTS: usize = 8;

pub(crate) const LIST_LISTINGS: &str = "androidpublisher.edits.listings.list";
pub(crate) const GET_DETAILS: &str = "androidpublisher.edits.details.get";
pub(crate) const LIST_TRACKS: &str = "androidpublisher.edits.tracks.list";
pub(crate) const LIST_IMAGES: &str = "androidpublisher.edits.images.list";

/// Все типы изображений.
pub(crate) fn image_types() -> impl Iterator<Item = &'static str> {
    SCREENSHOT_TYPES.iter().chain(SINGLE_TYPES).copied()
}

pub(crate) fn is_single_type(image_type: &str) -> bool {
    SINGLE_TYPES.contains(&image_type)
}

/// Похоже ли имя каталога на код языка Play (`en-US`, `fil`, `es-419`, `zh-Hant-TW`).
pub(crate) fn is_locale(name: &str) -> bool {
    let mut parts = name.split('-');
    let Some(first) = parts.next() else {
        return false;
    };
    (2..=3).contains(&first.len())
        && first.chars().all(|c| c.is_ascii_alphabetic())
        && parts.all(|part| {
            (2..=8).contains(&part.len()) && part.chars().all(|c| c.is_ascii_alphanumeric())
        })
}

/// Ключ естественной сортировки имён файлов: `2.png` раньше `10.png`.
pub(crate) fn natural_key(name: &str) -> (u64, String) {
    let digits: String = name.chars().take_while(char::is_ascii_digit).collect();
    let number = digits.parse::<u64>().unwrap_or(u64::MAX);
    (number, name.to_owned())
}

/// Текст для сравнения: без пробелов и переводов строк по краям.
pub(crate) fn normalized(text: &str) -> &str {
    text.trim()
}

/// Листинг одной локали из каталога: только поля, файлы которых есть.
#[derive(Debug, Clone, Default)]
pub(crate) struct LocalListing {
    pub language: String,
    /// Поле API → текст (без краевых пробелов).
    pub fields: BTreeMap<&'static str, String>,
    /// versionCode → release notes.
    pub changelogs: BTreeMap<i64, String>,
}

/// Каталог листинга.
#[derive(Debug, Clone, Default)]
pub(crate) struct LocalMetadata {
    pub root: PathBuf,
    /// Поле `AppDetails` → значение.
    pub details: BTreeMap<&'static str, String>,
    pub listings: Vec<LocalListing>,
    /// Что пропущено (не каталог локали, `changelogs/default.txt` и т. п.).
    pub skipped: Vec<String>,
}

impl LocalMetadata {
    pub(crate) fn listing(&self, language: &str) -> Option<&LocalListing> {
        self.listings.iter().find(|l| l.language == language)
    }
}

/// Записи каталога по имени: (имя, путь, это каталог). Символические ссылки на каталоги и
/// прочие особые файлы пропускаются; файлы-ссылки проверяются при чтении.
pub(crate) fn dir_entries(dir: &Path) -> Result<Vec<(String, PathBuf, bool)>, ToolError> {
    let read = std::fs::read_dir(dir)
        .map_err(|e| ToolError::new(format!("cannot read `{}`: {e}", dir.display())))?;
    let mut entries = Vec::new();
    for entry in read {
        let entry =
            entry.map_err(|e| ToolError::new(format!("cannot read `{}`: {e}", dir.display())))?;
        let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
            continue;
        };
        if name.starts_with('.') {
            continue;
        }
        let Ok(kind) = entry.file_type() else {
            continue;
        };
        let path = entry.path();
        if kind.is_dir() {
            entries.push((name, path, true));
        } else if kind.is_file() || kind.is_symlink() && path.is_file() {
            entries.push((name, path, false));
        }
    }
    entries.sort_by_key(|entry| natural_key(&entry.0));
    Ok(entries)
}

/// Читает текстовый файл каталога (проверка пути — [`super::LocalFiles::resolve_read`]).
pub(crate) fn read_text(ctx: &Context, path: &Path) -> Result<String, ToolError> {
    let text = path
        .to_str()
        .ok_or_else(|| ToolError::new(format!("unsupported file name `{}`", path.display())))?;
    let canonical = ctx.files.resolve_read(text)?;
    let bytes = std::fs::read(&canonical)
        .map_err(|e| ToolError::new(format!("cannot read `{}`: {e}", path.display())))?;
    let text = String::from_utf8(bytes)
        .map_err(|_| ToolError::new(format!("`{}` is not UTF-8 text", path.display())))?;
    // BOM редакторов Windows в начале файла.
    Ok(text.trim_start_matches('\u{feff}').to_owned())
}

/// Читает каталог листинга и проверяет длины до любых запросов. Все ошибки длины
/// собираются в одну.
pub(crate) fn read_metadata(ctx: &Context, dir: &str) -> Result<LocalMetadata, ToolError> {
    let root = ctx.files.resolve_read_dir(dir)?;
    let mut metadata = LocalMetadata {
        root: root.clone(),
        ..LocalMetadata::default()
    };
    let mut errors = Vec::new();
    for (name, path, is_dir) in dir_entries(&root)? {
        if !is_dir {
            if let Some((_, field)) = DETAILS_FIELDS.iter().find(|(file, _)| *file == name) {
                let value = normalized(&read_text(ctx, &path)?).to_owned();
                if !value.is_empty() {
                    metadata.details.insert(field, value);
                }
            } else {
                metadata.skipped.push(name);
            }
            continue;
        }
        if !is_locale(&name) {
            metadata.skipped.push(format!("{name}/"));
            continue;
        }
        let mut listing = LocalListing {
            language: name.clone(),
            ..LocalListing::default()
        };
        for (file, field, limit) in LISTING_FIELDS {
            let file_path = path.join(file);
            if !file_path.exists() {
                continue;
            }
            let text = normalized(&read_text(ctx, &file_path)?).to_owned();
            let count = text.chars().count();
            if let Some(limit) = limit
                && count > *limit
            {
                errors.push(format!(
                    "{name}/{file}: {count} characters, Google Play allows at most {limit}"
                ));
            }
            listing.fields.insert(field, text);
        }
        let changelogs = path.join("changelogs");
        if changelogs.is_dir() {
            for (file, file_path, is_dir) in dir_entries(&changelogs)? {
                let version = file
                    .strip_suffix(".txt")
                    .and_then(|stem| stem.parse::<i64>().ok());
                let (false, Some(version)) = (is_dir, version) else {
                    metadata.skipped.push(format!("{name}/changelogs/{file}"));
                    continue;
                };
                let text = normalized(&read_text(ctx, &file_path)?).to_owned();
                let count = text.chars().count();
                if count > RELEASE_NOTES_LIMIT {
                    errors.push(format!(
                        "{name}/changelogs/{file}: {count} characters, Google Play allows at \
                         most {RELEASE_NOTES_LIMIT}"
                    ));
                }
                listing.changelogs.insert(version, text);
            }
        }
        metadata.listings.push(listing);
    }
    if !errors.is_empty() {
        return Err(ToolError::new(format!(
            "the listing directory has texts that are too long; nothing was sent to Google \
             Play:\n- {}",
            errors.join("\n- ")
        )));
    }
    if metadata.listings.is_empty() && metadata.details.is_empty() {
        return Err(ToolError::new(format!(
            "`{dir}` has no locale directories (en-US/, de-DE/, ...) and no app details \
             files; export one with listing_export or point to fastlane/metadata/android"
        )));
    }
    Ok(metadata)
}

/// JSON ответа запроса внутри edit.
pub(crate) async fn get_json(ctx: &Context, request: ApiRequest) -> Result<Value, ToolError> {
    let response = ctx.api.execute(request).await.map_err(edits::api_error)?;
    Ok(match response.body {
        ResponseBody::Json(value) => value,
        _ => json!({}),
    })
}

/// Листинги edit по языку.
pub(crate) async fn remote_listings(
    ctx: &Context,
    edit: &Edit,
) -> Result<BTreeMap<String, Value>, ToolError> {
    let value = get_json(ctx, edit.request(LIST_LISTINGS, &[])?).await?;
    let mut listings = BTreeMap::new();
    for listing in value
        .get("listings")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        if let Some(language) = listing.get("language").and_then(Value::as_str) {
            listings.insert(language.to_owned(), listing.clone());
        }
    }
    Ok(listings)
}

/// Сведения приложения.
pub(crate) async fn remote_details(ctx: &Context, edit: &Edit) -> Result<Value, ToolError> {
    get_json(ctx, edit.request(GET_DETAILS, &[])?).await
}

/// Треки edit (`tracks[]`).
pub(crate) async fn remote_tracks(ctx: &Context, edit: &Edit) -> Result<Vec<Value>, ToolError> {
    let value = get_json(ctx, edit.request(LIST_TRACKS, &[])?).await?;
    Ok(value
        .get("tracks")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default())
}

/// Изображение в Google Play.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RemoteImage {
    pub id: String,
    pub sha256: String,
    pub url: Option<String>,
}

/// Изображения типа `image_type` локали `language`.
pub(crate) async fn remote_images(
    ctx: &Context,
    edit: &Edit,
    language: &str,
    image_type: &str,
) -> Result<Vec<RemoteImage>, ToolError> {
    let request = edit.request(
        LIST_IMAGES,
        &[("language", language), ("imageType", image_type)],
    )?;
    let value = get_json(ctx, request).await?;
    Ok(value
        .get("images")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|image| {
            Some(RemoteImage {
                id: image.get("id")?.as_str()?.to_owned(),
                sha256: image
                    .get("sha256")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_ascii_lowercase(),
                url: image.get("url").and_then(Value::as_str).map(str::to_owned),
            })
        })
        .collect())
}

/// Открывает edit только для чтения, выполняет `read` и удаляет edit в любом случае.
/// Возвращает результат и предупреждения (edit не удалился).
pub(crate) async fn read_only_edit<T, F, Fut>(
    ctx: &Context,
    package: &str,
    read: F,
) -> Result<(T, Vec<String>), ToolError>
where
    F: FnOnce(Edit) -> Fut,
    Fut: Future<Output = Result<T, ToolError>>,
{
    let request = endpoint(edits::INSERT)?
        .request(&[("packageName", package)])?
        .with_json(json!({}));
    let response = ctx.api.execute(request).await.map_err(|err| {
        ToolError::new(format!(
            "opening a read-only edit for `{package}` failed: {}",
            edits::api_error(err)
        ))
    })?;
    let ResponseBody::Json(value) = response.body else {
        return Err(ToolError::new("Google Play did not return the new edit"));
    };
    let id = value
        .get("id")
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())
        .ok_or_else(|| ToolError::new("Google Play did not return the id of the new edit"))?;
    let edit = Edit {
        package_name: package.to_owned(),
        id: id.to_owned(),
        expiry_time_seconds: None,
    };
    let result = read(edit.clone()).await;
    let deleted = match edit.request(edits::DELETE, &[]) {
        Ok(request) => match ctx.api.execute(request).await {
            Ok(_) => Ok(()),
            Err(ApiError::Http(http)) if http.status == 404 => Ok(()),
            Err(err) => Err(ToolError::from(err)),
        },
        Err(err) => Err(err),
    };
    match (result, deleted) {
        (Ok(value), Ok(())) => Ok((value, Vec::new())),
        (Ok(value), Err(err)) => Ok((
            value,
            vec![format!(
                "the read-only edit `{}` could not be deleted ({err}); it expires on its own \
                 and holds no changes",
                edit.id
            )],
        )),
        (Err(err), Ok(())) => Err(err),
        (Err(err), Err(delete)) => Err(ToolError::new(format!(
            "{err}\n\nThe read-only edit `{}` could not be deleted either: {delete}",
            edit.id
        ))),
    }
}

/// Формат изображения.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ImageFormat {
    Png,
    Jpeg,
}

impl ImageFormat {
    pub(crate) fn content_type(self) -> &'static str {
        match self {
            Self::Png => "image/png",
            Self::Jpeg => "image/jpeg",
        }
    }

    pub(crate) fn extension(self) -> &'static str {
        match self {
            Self::Png => "png",
            Self::Jpeg => "jpg",
        }
    }

    /// Формат по первым байтам файла.
    pub(crate) fn sniff(bytes: &[u8]) -> Option<Self> {
        if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
            Some(Self::Png)
        } else if bytes.starts_with(&[0xFF, 0xD8, 0xFF]) {
            Some(Self::Jpeg)
        } else {
            None
        }
    }
}

/// Размеры картинки в пикселях из заголовка PNG (`IHDR`) или JPEG (маркер `SOFn`).
pub(crate) fn image_size(format: ImageFormat, bytes: &[u8]) -> Option<(u32, u32)> {
    match format {
        ImageFormat::Png => {
            let ihdr = bytes.get(12..24)?;
            if &ihdr[..4] != b"IHDR" {
                return None;
            }
            let width = u32::from_be_bytes(ihdr[4..8].try_into().ok()?);
            let height = u32::from_be_bytes(ihdr[8..12].try_into().ok()?);
            Some((width, height))
        }
        ImageFormat::Jpeg => {
            let mut pos = 2;
            while pos + 4 <= bytes.len() {
                if bytes[pos] != 0xFF {
                    return None;
                }
                let marker = bytes[pos + 1];
                if marker == 0xFF {
                    pos += 1;
                    continue;
                }
                // Маркеры без длины.
                if marker == 0x01 || (0xD0..=0xD9).contains(&marker) {
                    pos += 2;
                    continue;
                }
                let len = usize::from(u16::from_be_bytes([bytes[pos + 2], bytes[pos + 3]]));
                let is_sof = matches!(marker, 0xC0..=0xCF) && !matches!(marker, 0xC4 | 0xC8 | 0xCC);
                if is_sof {
                    let segment = bytes.get(pos + 4..pos + 9)?;
                    let height = u32::from(u16::from_be_bytes([segment[1], segment[2]]));
                    let width = u32::from(u16::from_be_bytes([segment[3], segment[4]]));
                    return Some((width, height));
                }
                pos += 2 + len;
            }
            None
        }
    }
}

/// Проверка картинки для типа: формат, размер файла, размеры в пикселях (правила Google
/// Play для графики страницы приложения). Возвращает формат.
pub(crate) fn check_image(
    image_type: &str,
    name: &str,
    bytes: &[u8],
) -> Result<ImageFormat, String> {
    const MIB: usize = 1024 * 1024;
    let format =
        ImageFormat::sniff(bytes).ok_or_else(|| format!("{name}: not a PNG or JPEG image"))?;
    let ext = Path::new(name)
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase);
    let ext_ok = match format {
        ImageFormat::Png => ext.as_deref() == Some("png"),
        ImageFormat::Jpeg => matches!(ext.as_deref(), Some("jpg" | "jpeg")),
    };
    if !ext_ok {
        return Err(format!(
            "{name}: the file is a {} image, but its extension says otherwise",
            format.extension()
        ));
    }
    let (max_bytes, rule): (usize, &str) = match image_type {
        "icon" => (MIB, "icon: PNG, 512 x 512 px, up to 1 MB"),
        "featureGraphic" => (15 * MIB, "feature graphic: PNG or JPEG, 1024 x 500 px"),
        "tvBanner" => (15 * MIB, "TV banner: PNG or JPEG, 1280 x 720 px"),
        _ => (
            8 * MIB,
            "screenshots: PNG or JPEG up to 8 MB, sides from 320 to 3840 px, the long side \
             at most twice the short one",
        ),
    };
    if image_type == "icon" && format != ImageFormat::Png {
        return Err(format!("{name}: the app icon must be a PNG ({rule})"));
    }
    if bytes.len() > max_bytes {
        return Err(format!(
            "{name}: {} bytes is too large ({rule})",
            bytes.len()
        ));
    }
    let Some((width, height)) = image_size(format, bytes) else {
        return Err(format!("{name}: cannot read the image size"));
    };
    let exact = match image_type {
        "icon" => Some((512, 512)),
        "featureGraphic" => Some((1024, 500)),
        "tvBanner" => Some((1280, 720)),
        _ => None,
    };
    let fits = match exact {
        Some(size) => (width, height) == size,
        None => {
            let (short, long) = (width.min(height), width.max(height));
            short >= 320 && long <= 3840 && long <= short * 2
        }
    };
    if !fits {
        return Err(format!(
            "{name}: {width} x {height} px does not fit ({rule})"
        ));
    }
    Ok(format)
}

/// Короткое представление текста для разницы.
pub(crate) fn text_diff(field: &str, old: &str, new: &str) -> Value {
    if field != "fullDescription" {
        return json!({"old": old, "new": new});
    }
    json!({
        "old_characters": old.chars().count(),
        "new_characters": new.chars().count(),
        "lines": line_diff(old, new),
    })
}

/// Изменённые строки: `- старая`, `+ новая` (по наибольшей общей подпоследовательности).
pub(crate) fn line_diff(old: &str, new: &str) -> Vec<String> {
    let a: Vec<&str> = old.lines().collect();
    let b: Vec<&str> = new.lines().collect();
    // Описания короткие (до 4000 символов), квадратичная таблица допустима.
    let mut lcs = vec![vec![0usize; b.len() + 1]; a.len() + 1];
    for i in (0..a.len()).rev() {
        for j in (0..b.len()).rev() {
            lcs[i][j] = if a[i] == b[j] {
                lcs[i + 1][j + 1] + 1
            } else {
                lcs[i + 1][j].max(lcs[i][j + 1])
            };
        }
    }
    let (mut i, mut j) = (0, 0);
    let mut out = Vec::new();
    while i < a.len() || j < b.len() {
        if i < a.len() && j < b.len() && a[i] == b[j] {
            i += 1;
            j += 1;
        } else if j < b.len() && (i == a.len() || lcs[i][j + 1] >= lcs[i + 1][j]) {
            out.push(format!("+ {}", b[j]));
            j += 1;
        } else {
            out.push(format!("- {}", a[i]));
            i += 1;
        }
    }
    out
}

#[cfg(test)]
pub(crate) mod fixtures {
    //! Картинки для тестов: минимальные заголовки PNG и JPEG нужного размера.

    /// PNG с заголовком `IHDR` размера `width` x `height` и меткой `tag` в хвосте (разные
    /// метки — разные SHA-256).
    pub(crate) fn png(width: u32, height: u32, tag: u8) -> Vec<u8> {
        let mut bytes = b"\x89PNG\r\n\x1a\n".to_vec();
        bytes.extend_from_slice(&13u32.to_be_bytes());
        bytes.extend_from_slice(b"IHDR");
        bytes.extend_from_slice(&width.to_be_bytes());
        bytes.extend_from_slice(&height.to_be_bytes());
        bytes.extend_from_slice(&[8, 6, 0, 0, 0, 0, 0, 0, 0, tag]);
        bytes
    }

    /// JPEG с маркером `SOF0` размера `width` x `height`.
    pub(crate) fn jpeg(width: u16, height: u16, tag: u8) -> Vec<u8> {
        let mut bytes = vec![0xFF, 0xD8, 0xFF, 0xE0, 0x00, 0x04, 0x00, tag];
        bytes.extend_from_slice(&[0xFF, 0xC0, 0x00, 0x11, 0x08]);
        bytes.extend_from_slice(&height.to_be_bytes());
        bytes.extend_from_slice(&width.to_be_bytes());
        bytes.extend_from_slice(&[0x03, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0xFF, 0xD9]);
        bytes
    }
}

#[cfg(test)]
mod tests {
    use super::fixtures::{jpeg, png};
    use super::*;

    #[test]
    fn locales_and_sorting() {
        for name in ["en-US", "fil", "es-419", "zh-Hant-TW", "de-DE"] {
            assert!(is_locale(name), "{name}");
        }
        for name in ["images", "metadata", "e", "en_US", "en-", "1234"] {
            assert!(!is_locale(name), "{name}");
        }
        let mut names = vec!["10.png", "2.png", "1_en-US.png", "a.png"];
        names.sort_by_key(|n| natural_key(n));
        assert_eq!(names, ["1_en-US.png", "2.png", "10.png", "a.png"]);
    }

    #[test]
    fn image_checks() {
        assert_eq!(
            check_image("icon", "icon.png", &png(512, 512, 1)),
            Ok(ImageFormat::Png)
        );
        assert!(check_image("icon", "icon.png", &png(500, 512, 1)).is_err());
        assert!(check_image("icon", "icon.jpg", &jpeg(512, 512, 1)).is_err());
        assert_eq!(
            check_image("featureGraphic", "f.jpg", &jpeg(1024, 500, 1)),
            Ok(ImageFormat::Jpeg)
        );
        assert!(check_image("phoneScreenshots", "1.png", &png(1080, 1920, 1)).is_ok());
        let err = check_image("phoneScreenshots", "1.png", &png(1000, 2100, 1)).unwrap_err();
        assert!(err.contains("twice"), "{err}");
        assert!(check_image("phoneScreenshots", "1.png", &png(200, 300, 1)).is_err());
        assert!(check_image("phoneScreenshots", "1.jpg", &png(1080, 1920, 1)).is_err());
        assert!(check_image("phoneScreenshots", "1.png", b"GIF89a").is_err());
        assert_eq!(
            image_size(ImageFormat::Jpeg, &jpeg(1280, 720, 3)),
            Some((1280, 720))
        );
    }

    #[test]
    fn diffs() {
        assert_eq!(
            line_diff("a\nb\nc", "a\nB\nc\nd"),
            vec!["+ B", "- b", "+ d"]
        );
        assert!(line_diff("same", "same").is_empty());
        assert_eq!(
            text_diff("title", "A", "B"),
            json!({"old": "A", "new": "B"})
        );
        assert_eq!(text_diff("fullDescription", "x", "y")["new_characters"], 1);
    }
}
