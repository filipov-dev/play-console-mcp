//! `listing_apply`: тексты страницы приложения из каталога формата fastlane `supply`.
//!
//! 1. Каталог читается и проверяется до любых запросов: длины title (30), short
//!    description (80), full description (4000), release notes (500) в символах Unicode.
//! 2. Edit только на чтение: текущие листинги, сведения и треки, разница с каталогом.
//!    `dry_run` (по умолчанию) возвращает разницу и удаляет edit; пустая разница — тоже
//!    без записи.
//! 3. Иначе — один edit через помощник [`super::edits`]: разница считается заново (вдруг
//!    что-то изменилось) и применяются только изменения: `edits.listings.patch` с
//!    изменёнными полями, `edits.listings.update` для новых языков, `edits.details.patch`,
//!    `edits.tracks.update` со всеми релизами трека (Google заменяет их целиком), у
//!    изменённых — новые release notes. Языки, которых
//!    нет в каталоге, удаляются (`edits.listings.delete`) только с флагом.
//!
//! Изображения не трогаются: это `image_sync`.

use std::collections::BTreeMap;

use play_console_api::AccessLevel;
use serde_json::{Map, Value, json};

use super::edits::{self, Edit, EditOptions};
use super::listing::{self, DETAILS_FIELDS, LocalMetadata, normalized, read_only_edit, text_diff};
use super::media::{bool_arg, required_str};
use super::{CompositeTool, Context, ToolError, ToolFuture};
use crate::registry::access_hint;

const PATCH_LISTING: &str = "androidpublisher.edits.listings.patch";
const UPDATE_LISTING: &str = "androidpublisher.edits.listings.update";
const DELETE_LISTING: &str = "androidpublisher.edits.listings.delete";
const PATCH_DETAILS: &str = "androidpublisher.edits.details.patch";
const UPDATE_TRACK: &str = "androidpublisher.edits.tracks.update";

/// Инструменты модуля.
pub fn tools() -> Vec<CompositeTool> {
    vec![CompositeTool {
        name: "listing_apply",
        toolset: "listing",
        access: AccessLevel::Write,
        description: concat!(
            "Apply store listing texts from a local directory in the fastlane supply format ",
            "(as written by listing_export or fastlane supply init): titles, short and full ",
            "descriptions, video URLs per language, release notes from ",
            "changelogs/<versionCode>.txt for the releases on the tracks, and the app details ",
            "(default_language.txt, contact_email.txt, contact_phone.txt, contact_website.txt). ",
            "Lengths are checked before any request (title 30, short description 80, full ",
            "description 4000, release notes 500 characters). By default (`dry_run` true) it ",
            "only returns the differences; with `dry_run` false it sends only the changed ",
            "fields in one edit. Languages missing from the directory are kept unless ",
            "`delete_missing_languages` is true. Images are not changed: use image_sync. Show ",
            "the differences to the user before applying. The tool works in an edit: it opens ",
            "one, applies the changes, validates them and commits only when `commit` is true ",
            "and the server allows destructive actions; otherwise it returns the validated ",
            "edit's id. Google Play keeps one active edit per app: opening an edit discards an ",
            "uncommitted edit that another tool or a person in Play Console is working on, so ",
            "do not run edit tools for the same app in parallel."
        ),
        input_schema,
        uses_local_files: true,
        run,
    }]
}

fn input_schema() -> Value {
    let mut properties = edits::schema_properties();
    let own = json!({
        "dir": {
            "type": "string",
            "description": "Listing directory in the fastlane supply format (inside the allowed \
                directories), for example fastlane/metadata/android."
        },
        "dry_run": {
            "type": "boolean",
            "description": "Only return the differences, change nothing. Default: true."
        },
        "delete_missing_languages": {
            "type": "boolean",
            "description": "Delete the listings of languages that have no directory. Default: \
                false (they are kept and reported)."
        },
        "apply_details": {
            "type": "boolean",
            "description": "Apply the app details files from the directory root. Default: true."
        },
        "apply_changelogs": {
            "type": "boolean",
            "description": "Apply changelogs/<versionCode>.txt as release notes of the \
                releases on the tracks that contain that version. Default: true."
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
    Box::pin(apply(ctx, args))
}

/// Что сравнивать.
#[derive(Debug, Clone, Copy)]
struct Flags {
    delete_missing: bool,
    details: bool,
    changelogs: bool,
}

/// Изменение и запрос, который его применяет.
#[derive(Debug, Clone)]
enum Change {
    /// Изменённые поля существующего листинга.
    Patch {
        language: String,
        body: Map<String, Value>,
        diff: Vec<Value>,
    },
    /// Новый язык.
    Add { language: String, body: Value },
    /// Язык, которого нет в каталоге.
    Delete { language: String },
    /// Изменённые сведения приложения.
    Details {
        body: Map<String, Value>,
        diff: Vec<Value>,
    },
    /// Новые release notes релизов трека. `edits.tracks.update` заменяет релизы трека
    /// целиком, поэтому `releases` — все релизы трека, а не только изменённые.
    ReleaseNotes {
        track: String,
        releases: Vec<Value>,
        diff: Vec<Value>,
    },
}

impl Change {
    fn describe(&self) -> Value {
        match self {
            Self::Patch { language, diff, .. } => {
                json!({"action": "update_listing", "language": language, "fields": diff})
            }
            Self::Add { language, body } => {
                json!({"action": "add_listing", "language": language, "listing": body})
            }
            Self::Delete { language } => json!({"action": "delete_listing", "language": language}),
            Self::Details { diff, .. } => json!({"action": "update_details", "fields": diff}),
            Self::ReleaseNotes { track, diff, .. } => json!({
                "action": "update_release_notes",
                "track": track,
                "notes": diff,
            }),
        }
    }

    async fn apply(&self, ctx: &Context, edit: &Edit) -> Result<(), ToolError> {
        let (request, what) = match self {
            Self::Patch { language, body, .. } => (
                edit.request(PATCH_LISTING, &[("language", language)])?
                    .with_json(Value::Object(body.clone())),
                format!("updating the `{language}` listing"),
            ),
            Self::Add { language, body } => (
                edit.request(UPDATE_LISTING, &[("language", language)])?
                    .with_json(body.clone()),
                format!("adding the `{language}` listing"),
            ),
            Self::Delete { language } => (
                edit.request(DELETE_LISTING, &[("language", language)])?,
                format!("deleting the `{language}` listing"),
            ),
            Self::Details { body, .. } => (
                edit.request(PATCH_DETAILS, &[])?
                    .with_json(Value::Object(body.clone())),
                "updating the app details".to_owned(),
            ),
            Self::ReleaseNotes {
                track, releases, ..
            } => (
                edit.request(UPDATE_TRACK, &[("track", track)])?
                    .with_json(json!({"track": track, "releases": releases})),
                format!("updating release notes on track `{track}`"),
            ),
        };
        ctx.api
            .execute(request)
            .await
            .map_err(|err| ToolError::new(format!("{what} failed: {}", edits::api_error(err))))?;
        Ok(())
    }
}

/// Текущее состояние в Google Play.
struct Remote {
    listings: BTreeMap<String, Value>,
    details: Value,
    tracks: Vec<Value>,
}

async fn fetch(ctx: &Context, edit: &Edit, flags: Flags) -> Result<Remote, ToolError> {
    Ok(Remote {
        listings: listing::remote_listings(ctx, edit).await?,
        details: listing::remote_details(ctx, edit).await?,
        tracks: if flags.changelogs {
            listing::remote_tracks(ctx, edit).await?
        } else {
            Vec::new()
        },
    })
}

fn text_of<'a>(value: &'a Value, field: &str) -> &'a str {
    normalized(value.get(field).and_then(Value::as_str).unwrap_or(""))
}

/// Разница каталога и Google Play; заметки — что не применяется.
fn plan(
    local: &LocalMetadata,
    remote: &Remote,
    flags: Flags,
) -> Result<(Vec<Change>, Vec<String>), ToolError> {
    let mut changes = Vec::new();
    let mut notes = Vec::new();

    for listing in &local.listings {
        match remote.listings.get(&listing.language) {
            Some(current) => {
                let mut body = Map::new();
                let mut diff = Vec::new();
                for (field, text) in &listing.fields {
                    let old = text_of(current, field);
                    if old != text {
                        body.insert((*field).to_owned(), json!(text));
                        let mut entry = text_diff(field, old, text);
                        entry["field"] = json!(field);
                        diff.push(entry);
                    }
                }
                if !body.is_empty() {
                    changes.push(Change::Patch {
                        language: listing.language.clone(),
                        body,
                        diff,
                    });
                }
            }
            None if listing.fields.is_empty() => {}
            None => {
                let mut body = Map::new();
                body.insert("language".into(), json!(listing.language));
                for (field, text) in &listing.fields {
                    body.insert((*field).to_owned(), json!(text));
                }
                if !listing.fields.contains_key("title") {
                    notes.push(format!(
                        "{}: a new listing without title.txt; Google Play may reject it",
                        listing.language
                    ));
                }
                changes.push(Change::Add {
                    language: listing.language.clone(),
                    body: Value::Object(body),
                });
            }
        }
    }

    let default_language = local
        .details
        .get("defaultLanguage")
        .map(String::as_str)
        .unwrap_or_else(|| text_of(&remote.details, "defaultLanguage"));
    for language in remote.listings.keys() {
        if local.listing(language).is_some() {
            continue;
        }
        if !flags.delete_missing {
            notes.push(format!(
                "{language}: not in the directory, kept (pass delete_missing_languages to \
                 delete it)"
            ));
            continue;
        }
        if language == default_language {
            return Err(ToolError::new(format!(
                "`{language}` is the default language of the app and has no directory; its \
                 listing cannot be deleted. Add the directory or change default_language.txt"
            )));
        }
        changes.push(Change::Delete {
            language: language.clone(),
        });
    }

    if flags.details {
        let mut body = Map::new();
        let mut diff = Vec::new();
        for (_, field) in DETAILS_FIELDS {
            let Some(value) = local.details.get(field) else {
                continue;
            };
            let old = text_of(&remote.details, field);
            if old != value {
                body.insert((*field).to_owned(), json!(value));
                diff.push(json!({"field": field, "old": old, "new": value}));
            }
        }
        if !body.is_empty() {
            changes.push(Change::Details { body, diff });
        }
    }

    if flags.changelogs {
        release_note_changes(local, remote, &mut changes, &mut notes);
    }
    Ok((changes, notes))
}

/// versionCode релиза: строки и числа.
fn release_versions(release: &Value) -> Vec<i64> {
    release
        .get("versionCodes")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|v| match v {
            Value::String(s) => s.parse().ok(),
            Value::Number(n) => n.as_i64(),
            _ => None,
        })
        .collect()
}

fn release_note_changes(
    local: &LocalMetadata,
    remote: &Remote,
    changes: &mut Vec<Change>,
    notes: &mut Vec<String>,
) {
    let mut used = std::collections::BTreeSet::new();
    for track in &remote.tracks {
        let Some(name) = track.get("track").and_then(Value::as_str) else {
            continue;
        };
        let mut releases_out = Vec::new();
        let mut track_diff = Vec::new();
        for release in track
            .get("releases")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            let versions = release_versions(release);
            let mut current: Vec<(String, String)> = release
                .get("releaseNotes")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(|note| {
                    Some((
                        note.get("language")?.as_str()?.to_owned(),
                        note.get("text")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_owned(),
                    ))
                })
                .collect();
            let mut diff = Vec::new();
            for listing in &local.listings {
                let Some((version, text)) = versions
                    .iter()
                    .find_map(|v| listing.changelogs.get(v).map(|text| (*v, text)))
                else {
                    continue;
                };
                used.insert((listing.language.clone(), version));
                let position = current.iter().position(|(l, _)| *l == listing.language);
                let old = position
                    .map_or("", |i| normalized(&current[i].1))
                    .to_owned();
                if old == *text {
                    continue;
                }
                match position {
                    Some(i) => current[i].1 = text.clone(),
                    None => current.push((listing.language.clone(), text.clone())),
                }
                diff.push(json!({
                    "language": listing.language,
                    "versionCode": version,
                    "old": old,
                    "new": text,
                }));
            }
            if diff.is_empty() {
                releases_out.push(release.clone());
                continue;
            }
            let mut release = release.clone();
            release["releaseNotes"] = Value::Array(
                current
                    .into_iter()
                    .map(|(language, text)| json!({"language": language, "text": text}))
                    .collect(),
            );
            releases_out.push(release);
            track_diff.extend(diff);
        }
        if !track_diff.is_empty() {
            changes.push(Change::ReleaseNotes {
                track: name.to_owned(),
                releases: releases_out,
                diff: track_diff,
            });
        }
    }
    for listing in &local.listings {
        for version in listing.changelogs.keys() {
            if !used.contains(&(listing.language.clone(), *version)) {
                notes.push(format!(
                    "{}/changelogs/{version}.txt: version {version} is not in any release on \
                     the tracks, skipped",
                    listing.language
                ));
            }
        }
    }
}

async fn apply(ctx: &Context, args: Value) -> Result<Value, ToolError> {
    let options = EditOptions::from_args(&args)?;
    let dir = required_str(&args, "dir")?;
    let dry_run = bool_arg(&args, "dry_run")?.unwrap_or(true);
    let flags = Flags {
        delete_missing: bool_arg(&args, "delete_missing_languages")?.unwrap_or(false),
        details: bool_arg(&args, "apply_details")?.unwrap_or(true),
        changelogs: bool_arg(&args, "apply_changelogs")?.unwrap_or(true),
    };
    // Каталог и длины — до любых запросов.
    let local = listing::read_metadata(ctx, dir)?;
    if !dry_run && !ctx.access.allows(AccessLevel::Write) {
        return Err(ToolError::new(format!(
            "applying the listing needs a server with `write` access: ask the user to {}, or \
             call with dry_run true",
            access_hint(AccessLevel::Write)
        )));
    }

    let package = options.package_name.clone();
    let ((changes, notes), warnings) = read_only_edit(ctx, &package, |edit| {
        let local = &local;
        async move {
            let remote = fetch(ctx, &edit, flags).await?;
            plan(local, &remote, flags)
        }
    })
    .await?;

    let mut result = Map::new();
    result.insert("packageName".into(), json!(package));
    result.insert("dry_run".into(), json!(dry_run));
    result.insert("dir".into(), json!(local.root.display().to_string()));
    result.insert(
        "changes".into(),
        Value::Array(changes.iter().map(Change::describe).collect()),
    );
    if !notes.is_empty() {
        result.insert("notes".into(), json!(notes));
    }
    if !local.skipped.is_empty() {
        result.insert("skipped_files".into(), json!(local.skipped));
    }
    if !warnings.is_empty() {
        result.insert("warnings".into(), json!(warnings));
    }
    if changes.is_empty() {
        result.insert(
            "next_step".into(),
            json!("The store listing already matches the directory; nothing to apply."),
        );
        return Ok(Value::Object(result));
    }
    if dry_run {
        result.insert(
            "next_step".into(),
            json!(
                "Show these changes to the user. To apply them, call listing_apply again with \
                 dry_run false (and commit true to publish, which needs destructive access)."
            ),
        );
        return Ok(Value::Object(result));
    }

    let outcome = edits::run(ctx, &options, |edit| {
        let local = &local;
        async move {
            // Разница заново: состояние могло измениться после проверки.
            let remote = fetch(ctx, &edit, flags).await?;
            let (changes, _) = plan(local, &remote, flags)?;
            for change in &changes {
                change.apply(ctx, &edit).await?;
            }
            Ok(changes)
        }
    })
    .await?;
    result.insert(
        "changes".into(),
        Value::Array(outcome.output.iter().map(Change::describe).collect()),
    );
    result.insert("applied".into(), json!(outcome.output.len()));
    for (key, value) in outcome.summary() {
        result.insert(key, value);
    }
    Ok(Value::Object(result))
}

#[cfg(test)]
mod tests {
    use serde_json::json;
    use wiremock::matchers::{body_json, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use super::*;
    use crate::composite::listing_export::tests::{EDIT, context, mount_app};

    fn args(extra: Value) -> Value {
        let mut args = json!({"packageName": "com.example.app", "dir": "metadata"});
        if let (Value::Object(args), Value::Object(extra)) = (&mut args, extra) {
            args.extend(extra);
        }
        args
    }

    /// Запросы, кроме чтения и служебных edit (открытие и удаление).
    async fn writes(server: &MockServer) -> Vec<String> {
        server
            .received_requests()
            .await
            .unwrap()
            .iter()
            .filter(|r| r.method.as_str() != "GET")
            .map(|r| format!("{} {}", r.method, r.url.path()))
            .filter(|r| {
                r != "POST /androidpublisher/v3/applications/com.example.app/edits"
                    && *r != format!("DELETE {EDIT}")
            })
            .collect()
    }

    async fn export_to(server: &MockServer, dir: &std::path::Path) {
        let ctx = context(server, dir, AccessLevel::Write);
        let export = crate::composite::listing_export::tools()[0].run;
        export(
            &ctx,
            json!({"packageName": "com.example.app", "dir": "metadata"}),
        )
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn export_then_apply_sends_no_writes() {
        let server = MockServer::start().await;
        mount_app(&server).await;
        let dir = tempfile::tempdir().unwrap();
        export_to(&server, dir.path()).await;
        let ctx = context(&server, dir.path(), AccessLevel::Destructive);
        let result = apply(
            &ctx,
            args(json!({"dry_run": false, "delete_missing_languages": true, "commit": true})),
        )
        .await
        .unwrap();
        assert_eq!(result["changes"], json!([]), "{result}");
        assert!(result["next_step"].as_str().unwrap().contains("matches"));
        assert!(
            writes(&server).await.is_empty(),
            "{:?}",
            writes(&server).await
        );
    }

    #[tokio::test]
    async fn dry_run_shows_differences_and_apply_sends_only_changes() {
        let server = MockServer::start().await;
        mount_app(&server).await;
        let dir = tempfile::tempdir().unwrap();
        export_to(&server, dir.path()).await;
        let root = dir.path().join("metadata");
        std::fs::write(root.join("en-US/title.txt"), "New title\n").unwrap();
        std::fs::write(
            root.join("en-US/full_description.txt"),
            "Line one\nLine 2\n",
        )
        .unwrap();
        std::fs::write(root.join("en-US/changelogs/42.txt"), "More fixes").unwrap();
        std::fs::write(root.join("contact_email.txt"), "support@example.com").unwrap();
        std::fs::create_dir_all(root.join("fr-FR")).unwrap();
        std::fs::write(root.join("fr-FR/title.txt"), "Exemple").unwrap();

        let ctx = context(&server, dir.path(), AccessLevel::Write);
        let result = apply(&ctx, args(json!({}))).await.unwrap();
        assert_eq!(result["dry_run"], true);
        let changes = result["changes"].as_array().unwrap();
        assert_eq!(changes.len(), 4, "{result}");
        assert_eq!(changes[0]["action"], "update_listing");
        assert_eq!(changes[0]["fields"][0]["field"], "fullDescription");
        assert_eq!(
            changes[0]["fields"][0]["lines"],
            json!(["+ Line 2", "- Line two"])
        );
        assert_eq!(changes[0]["fields"][1]["new"], "New title");
        assert_eq!(changes[1]["action"], "add_listing");
        assert_eq!(changes[2]["action"], "update_details");
        assert_eq!(changes[3]["action"], "update_release_notes");
        assert!(writes(&server).await.is_empty());

        // Применение: только изменённое.
        Mock::given(method("PATCH"))
            .and(path(format!("{EDIT}/listings/en-US")))
            .and(body_json(json!({
                "title": "New title",
                "fullDescription": "Line one\nLine 2"
            })))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({})))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("PUT"))
            .and(path(format!("{EDIT}/listings/fr-FR")))
            .and(body_json(json!({"language": "fr-FR", "title": "Exemple"})))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({})))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("PATCH"))
            .and(path(format!("{EDIT}/details")))
            .and(body_json(json!({"contactEmail": "support@example.com"})))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({})))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("PUT"))
            .and(path(format!("{EDIT}/tracks/production")))
            // Все релизы трека: Google заменяет их целиком, раскатка 43 не должна пропасть.
            .and(body_json(json!({"track": "production", "releases": [{
                "status": "completed", "versionCodes": ["42"],
                "releaseNotes": [{"language": "en-US", "text": "More fixes"}]
            }, {
                "status": "inProgress", "versionCodes": ["43"], "userFraction": 0.1
            }]})))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({})))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path(format!("{EDIT}:validate")))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"id": "e1"})))
            .expect(1)
            .mount(&server)
            .await;
        let result = apply(&ctx, args(json!({"dry_run": false}))).await.unwrap();
        assert_eq!(result["applied"], 4, "{result}");
        assert_eq!(result["committed"], false);
        assert_eq!(result["editId"], "e1");
    }

    #[tokio::test]
    async fn too_long_texts_fail_before_requests() {
        let server = MockServer::start().await;
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("metadata/en-US");
        std::fs::create_dir_all(root.join("changelogs")).unwrap();
        std::fs::write(root.join("title.txt"), "Ж".repeat(31)).unwrap();
        std::fs::write(root.join("short_description.txt"), "x".repeat(80)).unwrap();
        std::fs::write(root.join("changelogs/5.txt"), "y".repeat(501)).unwrap();
        let ctx = context(&server, dir.path(), AccessLevel::Write);
        let err = apply(&ctx, args(json!({}))).await.unwrap_err();
        let message = err.message();
        assert!(
            message.contains("en-US/title.txt: 31 characters"),
            "{message}"
        );
        assert!(message.contains("changelogs/5.txt: 501"), "{message}");
        assert!(!message.contains("short_description"), "{message}");
        assert!(server.received_requests().await.unwrap().is_empty());
    }

    /// Каталог `fastlane supply init` (без реальных данных) читается как есть.
    #[tokio::test]
    async fn reads_a_fastlane_supply_directory() {
        let server = MockServer::start().await;
        mount_app(&server).await;
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("fastlane/metadata/android");
        let en = root.join("en-US");
        std::fs::create_dir_all(en.join("changelogs")).unwrap();
        std::fs::create_dir_all(en.join("images/phoneScreenshots")).unwrap();
        std::fs::write(en.join("title.txt"), "Example").unwrap();
        std::fs::write(en.join("short_description.txt"), "Short").unwrap();
        std::fs::write(en.join("full_description.txt"), "Line one\nLine two").unwrap();
        std::fs::write(en.join("video.txt"), "").unwrap();
        std::fs::write(en.join("changelogs/42.txt"), "Fixes").unwrap();
        std::fs::write(en.join("changelogs/default.txt"), "Default notes").unwrap();
        std::fs::write(en.join("images/icon.png"), b"\x89PNG").unwrap();
        std::fs::write(en.join("images/phoneScreenshots/1_en-US.png"), b"\x89PNG").unwrap();
        let de = root.join("de-DE");
        std::fs::create_dir_all(&de).unwrap();
        std::fs::write(de.join("title.txt"), "Beispiel\n").unwrap();
        std::fs::write(de.join("short_description.txt"), "Kurz\n").unwrap();
        std::fs::write(de.join("full_description.txt"), "Zeile\n").unwrap();

        let ctx = context(&server, dir.path(), AccessLevel::Write);
        let local = listing::read_metadata(&ctx, "fastlane/metadata/android").unwrap();
        assert_eq!(local.listings.len(), 2);
        assert!(local.skipped.iter().any(|s| s.ends_with("default.txt")));
        let result = apply(
            &ctx,
            json!({"packageName": "com.example.app", "dir": "fastlane/metadata/android",
                   "apply_details": false}),
        )
        .await
        .unwrap();
        assert_eq!(result["changes"], json!([]), "{result}");
    }

    #[tokio::test]
    async fn default_language_cannot_be_deleted() {
        let server = MockServer::start().await;
        mount_app(&server).await;
        let dir = tempfile::tempdir().unwrap();
        let de = dir.path().join("metadata/de-DE");
        std::fs::create_dir_all(&de).unwrap();
        std::fs::write(de.join("title.txt"), "Beispiel").unwrap();
        let ctx = context(&server, dir.path(), AccessLevel::Write);
        let err = apply(&ctx, args(json!({"delete_missing_languages": true})))
            .await
            .unwrap_err();
        assert!(err.message().contains("default language"), "{err}");
    }
}
