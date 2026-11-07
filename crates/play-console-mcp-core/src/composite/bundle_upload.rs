//! `bundle_upload`: загрузка сборки (AAB или APK) в edit одним вызовом.
//!
//! Шаги внутри одного edit (помощник [`super::edits`]):
//!
//! 1. Сборка: `edits.bundles.upload` (`.aab`, параметры `ackBundleInstallationWarning`,
//!    `deviceTierConfigId`) или `edits.apks.upload` (`.apk`); крупные файлы — resumable
//!    частями с продолжением после обрыва ([`super::media`]). Из ответа — `versionCode`
//!    и SHA-256 Google, он сверяется с локальным.
//! 2. Файлы деобфускации для полученного `versionCode`: `mapping.txt` ProGuard/R8
//!    (`deobfuscationFileType=proguard`) и native debug symbols (`nativeCode`, zip).
//! 3. Назначение на трек: `edits.tracks.update` с одним релизом (`status`, `versionCodes`,
//!    `userFraction` для `inProgress`/`halted`, имя, release notes по локалям,
//!    `inAppUpdatePriority`). `edits.tracks.update` заменяет список релизов трека
//!    целиком, поэтому сначала читается текущий трек (`edits.tracks.get`) и прежние
//!    релизы, которые должны остаться, передаются вместе с новым ([`merge_releases`]).
//!
//! Затем edit проверяется и (только при `commit` и уровне `destructive`) публикуется;
//! иначе ответ называет id edit, срок действия и `commit_edit`. Любая ошибка — edit
//! удаляется.

use std::path::PathBuf;

use play_console_api::AccessLevel;
use serde_json::{Map, Value, json};

use super::edits::{self, EditOptions};
use super::media::{
    self, Artifact, bool_arg, google_sha256, read_path, required_str, response_json, str_arg,
    upload_summary, version_code,
};
use super::{CompositeTool, Context, ToolError, ToolFuture};

const UPLOAD_BUNDLE: &str = "androidpublisher.edits.bundles.upload";
const UPLOAD_APK: &str = "androidpublisher.edits.apks.upload";
const UPLOAD_DEOBFUSCATION: &str = "androidpublisher.edits.deobfuscationfiles.upload";
const UPDATE_TRACK: &str = "androidpublisher.edits.tracks.update";
const GET_TRACK: &str = "androidpublisher.edits.tracks.get";

/// Статусы релиза, которые может задать инструмент.
const STATUSES: &[&str] = &["draft", "inProgress", "halted", "completed"];

/// Наибольшая длина release notes одной локали, символов Unicode.
pub(crate) const RELEASE_NOTES_LIMIT: usize = 500;

/// Инструменты модуля.
pub fn tools() -> Vec<CompositeTool> {
    vec![CompositeTool {
        name: "bundle_upload",
        toolset: "releases",
        access: AccessLevel::Write,
        description: concat!(
            "Upload an Android App Bundle (.aab) or APK (.apk) to Google Play in one call, ",
            "without fastlane or Gradle plugins. In one edit the tool uploads the file (large ",
            "files in resumable chunks that continue after network errors), uploads the R8/",
            "ProGuard mapping file and the native debug symbols for the new versionCode, and ",
            "optionally assigns the version to a track with a release status (draft, ",
            "inProgress with a rollout fraction, halted, completed), a release name and release ",
            "notes per language. Returns the versionCode, the SHA-256 of the file (and whether ",
            "it matches the one Google computed), the edit id and what to do next. Without ",
            "`commit` (or on a server without --allow-destructive) the validated edit is left ",
            "uncommitted, so nothing is live until `commit_edit`; `commit: true` publishes the ",
            "release and needs --allow-destructive; ask the user before committing to ",
            "production. The tool works in an edit: it opens one, applies the changes, ",
            "validates them and commits only when `commit` is true and the server allows ",
            "destructive actions; otherwise it returns the validated edit's id. Google Play ",
            "keeps one active edit per app: opening an edit discards an uncommitted edit that ",
            "another tool or a person in Play Console is working on, so do not run edit tools ",
            "for the same app in parallel."
        ),
        input_schema,
        uses_local_files: true,
        run,
    }]
}

fn input_schema() -> Value {
    let mut properties = edits::schema_properties();
    let own = json!({
        "file": {
            "type": "string",
            "description": "Path of the local .aab or .apk (inside the allowed directories)."
        },
        "mapping_file": {
            "type": "string",
            "description": "Path of the R8/ProGuard mapping file (mapping.txt) for the uploaded \
                version, so crashes in Play Console are deobfuscated."
        },
        "native_debug_symbols": {
            "type": "string",
            "description": "Path of the native debug symbols zip (for example \
                native-debug-symbols.zip from the Android Gradle plugin)."
        },
        "ack_bundle_installation_warning": {
            "type": "boolean",
            "description": "AAB only: acknowledge the warning that the bundle is larger than \
                the size Google recommends for installation. Set it only when the upload \
                failed with that warning and the user agrees."
        },
        "device_tier_config_id": {
            "type": "string",
            "description": "AAB only: device tier config id for the bundle (see \
                device tier config tools)."
        },
        "track": {
            "type": "string",
            "description": "Track to assign the uploaded version to: internal, alpha, beta, \
                production or a custom closed testing track. Omit to only upload the file."
        },
        "release_status": {
            "type": "string",
            "enum": STATUSES,
            "description": "Status of the release on the track; required with `track`. \
                draft: not rolled out; inProgress: staged rollout to `user_fraction` of users; \
                halted: staged rollout stopped; completed: rolled out to everyone in the track."
        },
        "user_fraction": {
            "type": "number",
            "exclusiveMinimum": 0,
            "exclusiveMaximum": 1,
            "description": "Rollout fraction for inProgress and halted releases, for example \
                0.1 for 10% of users."
        },
        "release_name": {
            "type": "string",
            "description": "Release name shown in Play Console (default: Google's name from \
                the version)."
        },
        "release_notes": {
            "type": "object",
            "additionalProperties": {"type": "string"},
            "description": "Release notes by BCP-47 language code, for example \
                {\"en-US\": \"Bug fixes\", \"de-DE\": \"Fehlerbehebungen\"}. At most 500 \
                characters per language."
        },
        "in_app_update_priority": {
            "type": "integer",
            "minimum": 0,
            "maximum": 5,
            "description": "In-app update priority of the release (0 to 5)."
        }
    });
    if let Value::Object(own) = own {
        properties.extend(own);
    }
    json!({
        "type": "object",
        "properties": properties,
        "required": ["packageName", "file"],
        "additionalProperties": false
    })
}

fn run(ctx: &Context, args: Value) -> ToolFuture<'_> {
    Box::pin(upload_bundle(ctx, args))
}

/// Назначение на трек.
#[derive(Debug, Clone)]
struct TrackPlan {
    track: String,
    status: String,
    user_fraction: Option<f64>,
    name: Option<String>,
    notes: Vec<(String, String)>,
    priority: Option<i64>,
}

impl TrackPlan {
    fn from_args(args: &Value) -> Result<Option<Self>, ToolError> {
        let track = str_arg(args, "track")?;
        let status = str_arg(args, "release_status")?;
        let fraction = match args.get("user_fraction") {
            None | Some(Value::Null) => None,
            Some(value) => Some(
                value
                    .as_f64()
                    .ok_or_else(|| ToolError::new("`user_fraction` must be a number"))?,
            ),
        };
        let name = str_arg(args, "release_name")?;
        let notes = release_notes(args)?;
        let priority = match args.get("in_app_update_priority") {
            None | Some(Value::Null) => None,
            Some(value) => Some(value.as_i64().filter(|p| (0..=5).contains(p)).ok_or_else(
                || ToolError::new("`in_app_update_priority` must be an integer from 0 to 5"),
            )?),
        };
        let Some(track) = track else {
            let release_args = status.is_some()
                || fraction.is_some()
                || name.is_some()
                || !notes.is_empty()
                || priority.is_some();
            if release_args {
                return Err(ToolError::new(
                    "release_status, user_fraction, release_name, release_notes and \
                     in_app_update_priority describe a release on a track: pass `track` too",
                ));
            }
            return Ok(None);
        };
        let status = status.ok_or_else(|| {
            ToolError::new(
                "`release_status` is required with `track`: draft, inProgress (with \
                 user_fraction), halted or completed",
            )
        })?;
        if !STATUSES.contains(&status) {
            return Err(ToolError::new(format!(
                "`release_status` must be one of {}",
                STATUSES.join(", ")
            )));
        }
        let staged = matches!(status, "inProgress" | "halted");
        match fraction {
            Some(f) if !(f > 0.0 && f < 1.0) => {
                return Err(ToolError::new(
                    "`user_fraction` must be greater than 0 and less than 1",
                ));
            }
            Some(_) if !staged => {
                return Err(ToolError::new(
                    "`user_fraction` applies only to inProgress and halted releases",
                ));
            }
            None if staged => {
                return Err(ToolError::new(format!(
                    "`user_fraction` is required for a {status} release"
                )));
            }
            _ => {}
        }
        Ok(Some(Self {
            track: track.to_owned(),
            status: status.to_owned(),
            user_fraction: fraction,
            name: name.map(str::to_owned),
            notes,
            priority,
        }))
    }

    /// Новый релиз с загруженной версией.
    fn release(&self, version_code: i64) -> Value {
        let mut release = Map::new();
        release.insert("status".into(), json!(self.status));
        // int64 в JSON API Google передаётся строкой.
        release.insert("versionCodes".into(), json!([version_code.to_string()]));
        if let Some(fraction) = self.user_fraction {
            release.insert("userFraction".into(), json!(fraction));
        }
        if let Some(name) = &self.name {
            release.insert("name".into(), json!(name));
        }
        if !self.notes.is_empty() {
            let notes: Vec<Value> = self
                .notes
                .iter()
                .map(|(language, text)| json!({"language": language, "text": text}))
                .collect();
            release.insert("releaseNotes".into(), Value::Array(notes));
        }
        if let Some(priority) = self.priority {
            release.insert("inAppUpdatePriority".into(), json!(priority));
        }
        Value::Object(release)
    }
}

/// Релизы трека после назначения новой версии и список изменений для агента.
///
/// Google заменяет релизы трека целиком, поэтому прежние релизы, которые должны остаться,
/// передаются явно: завершённый релиз остаётся для остальных пользователей при поэтапной
/// раскатке, черновики сохраняются. Тот же набор версий и остановленные релизы заменяются
/// новым, новый черновик заменяет прежние черновики, новый завершённый релиз — прежний
/// завершённый. Второй поэтапный релиз на треке — ошибка: прежний нужно завершить или
/// остановить (`release_manage`).
fn merge_releases(
    existing: Vec<Value>,
    new: Value,
    track: &str,
) -> Result<(Vec<Value>, Vec<String>), ToolError> {
    let new_codes = super::tracks::version_codes(&new);
    let new_status = super::tracks::status(&new).to_owned();
    let label = |release: &Value| super::tracks::version_codes(release).join(",");
    let mut kept = Vec::new();
    let mut changes = Vec::new();
    for release in existing {
        let status = super::tracks::status(&release);
        let codes = super::tracks::version_codes(&release);
        if codes == new_codes {
            changes.push(format!(
                "{track}: release {} ({status}) is replaced",
                label(&release)
            ));
            continue;
        }
        if new_status != "draft" && status == "inProgress" {
            return Err(ToolError::new(format!(
                "track {track} already rolls out release {} ({:.0}% of users): complete or halt \
                 it with release_manage before assigning another release, or upload with \
                 release_status draft",
                label(&release),
                super::tracks::user_fraction(&release).unwrap_or(0.0) * 100.0
            )));
        }
        let replaced = match (new_status.as_str(), status) {
            ("draft", "draft") => true,
            (_, "halted") if new_status != "draft" => true,
            ("completed", "completed") => true,
            _ => false,
        };
        if replaced {
            changes.push(format!(
                "{track}: {status} release {} is replaced by the new release",
                label(&release)
            ));
        } else {
            if status == "completed" && new_status != "completed" {
                changes.push(format!(
                    "{track}: release {} stays completed for the remaining users",
                    label(&release)
                ));
            } else {
                changes.push(format!(
                    "{track}: {status} release {} is kept",
                    label(&release)
                ));
            }
            kept.push(release);
        }
    }
    changes.insert(
        0,
        format!(
            "{track}: release {} added as {new_status}",
            new_codes.join(",")
        ),
    );
    kept.insert(0, new);
    Ok((kept, changes))
}

/// Release notes по локалям из объекта `{язык: текст}`; длина проверяется до запросов.
fn release_notes(args: &Value) -> Result<Vec<(String, String)>, ToolError> {
    let map = match args.get("release_notes") {
        None | Some(Value::Null) => return Ok(Vec::new()),
        Some(Value::Object(map)) => map,
        Some(_) => {
            return Err(ToolError::new(
                "`release_notes` must be an object of language code to text",
            ));
        }
    };
    let mut notes = Vec::new();
    for (language, text) in map {
        let text = text.as_str().ok_or_else(|| {
            ToolError::new(format!("release notes for `{language}` must be a string"))
        })?;
        let count = text.chars().count();
        if count > RELEASE_NOTES_LIMIT {
            return Err(ToolError::new(format!(
                "release notes for `{language}` are {count} characters long; Google Play \
                 allows at most {RELEASE_NOTES_LIMIT}"
            )));
        }
        notes.push((language.trim().to_owned(), text.to_owned()));
    }
    Ok(notes)
}

/// Проверенные аргументы.
struct Plan {
    options: EditOptions,
    file: PathBuf,
    artifact: Artifact,
    mapping: Option<PathBuf>,
    symbols: Option<PathBuf>,
    ack_warning: Option<bool>,
    device_tier_config_id: Option<String>,
    track: Option<TrackPlan>,
}

fn plan(ctx: &Context, args: &Value) -> Result<Plan, ToolError> {
    let options = EditOptions::from_args(args)?;
    let file = read_path(ctx, "file", required_str(args, "file")?)?;
    let artifact = Artifact::from_path(&file)?;
    let mapping = str_arg(args, "mapping_file")?
        .map(|path| read_path(ctx, "mapping_file", path))
        .transpose()?;
    let symbols = str_arg(args, "native_debug_symbols")?
        .map(|path| read_path(ctx, "native_debug_symbols", path))
        .transpose()?;
    if let Some(symbols) = &symbols {
        let zip = symbols
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| e.eq_ignore_ascii_case("zip"));
        if !zip {
            return Err(ToolError::new(
                "`native_debug_symbols` must be a .zip with the .so files of each ABI",
            ));
        }
    }
    let ack_warning = bool_arg(args, "ack_bundle_installation_warning")?;
    let device_tier_config_id = str_arg(args, "device_tier_config_id")?.map(str::to_owned);
    if artifact == Artifact::Apk && (ack_warning.is_some() || device_tier_config_id.is_some()) {
        return Err(ToolError::new(
            "ack_bundle_installation_warning and device_tier_config_id apply only to .aab files",
        ));
    }
    Ok(Plan {
        options,
        file,
        artifact,
        mapping,
        symbols,
        ack_warning,
        device_tier_config_id,
        track: TrackPlan::from_args(args)?,
    })
}

async fn upload_bundle(ctx: &Context, args: Value) -> Result<Value, ToolError> {
    // Все проверки — до открытия edit.
    let plan = plan(ctx, &args)?;
    let options = plan.options.clone();
    let outcome = edits::run(ctx, &options, |edit| async move {
        let package = edit.package_name.clone();
        let edit_id = edit.id.clone();
        let params = [
            ("packageName", package.as_str()),
            ("editId", edit_id.as_str()),
        ];

        let (operation, mut query) = match plan.artifact {
            Artifact::Bundle => (UPLOAD_BUNDLE, Vec::new()),
            Artifact::Apk => (UPLOAD_APK, Vec::new()),
        };
        if let Some(ack) = plan.ack_warning {
            query.push(("ackBundleInstallationWarning", ack.to_string()));
        }
        if let Some(id) = &plan.device_tier_config_id {
            query.push(("deviceTierConfigId", id.clone()));
        }
        let uploaded = media::upload(
            ctx,
            operation,
            &params,
            &query,
            &plan.file,
            plan.artifact.content_type(),
            None,
        )
        .await
        .map_err(|err| step_error(&format!("uploading the {}", plan.artifact.as_str()), err))?;
        let response = response_json(&uploaded);
        let version = version_code(&response).ok_or_else(|| {
            ToolError::new("Google Play did not return the versionCode of the uploaded file")
        })?;
        let mut result = json!({
            "artifact": plan.artifact.as_str(),
            "versionCode": version,
            "sha256": uploaded.sha256,
            "upload": upload_summary(&uploaded),
        });
        if let Some(google) = google_sha256(&response) {
            result["sha256_matches_google"] = json!(google.eq_ignore_ascii_case(&uploaded.sha256));
        }

        let version_text = version.to_string();
        let mut deobfuscation = Vec::new();
        for (path, kind) in [(&plan.mapping, "proguard"), (&plan.symbols, "nativeCode")] {
            let Some(path) = path else { continue };
            let params = [
                ("packageName", package.as_str()),
                ("editId", edit_id.as_str()),
                ("apkVersionCode", version_text.as_str()),
                ("deobfuscationFileType", kind),
            ];
            let outcome = media::upload(
                ctx,
                UPLOAD_DEOBFUSCATION,
                &params,
                &[],
                path,
                play_console_api::executor::upload::OCTET_STREAM,
                None,
            )
            .await
            .map_err(|err| step_error(&format!("uploading the {kind} deobfuscation file"), err))?;
            deobfuscation.push(json!({
                "type": kind,
                "versionCode": version,
                "bytes": outcome.bytes,
                "sha256": outcome.sha256,
            }));
        }
        if !deobfuscation.is_empty() {
            result["deobfuscation_files"] = Value::Array(deobfuscation);
        }

        if let Some(track) = &plan.track {
            let current = edit.request(GET_TRACK, &[("track", track.track.as_str())])?;
            let existing = match ctx.api.execute(current).await {
                Ok(response) => match response.body {
                    play_console_api::executor::ResponseBody::Json(value) => value
                        .get("releases")
                        .and_then(Value::as_array)
                        .cloned()
                        .unwrap_or_default(),
                    _ => Vec::new(),
                },
                // Трека ещё нет (своё закрытое тестирование без релизов).
                Err(err) if err.status() == Some(404) => Vec::new(),
                Err(err) => {
                    return Err(ToolError::new(format!(
                        "reading track `{}` failed: {}",
                        track.track,
                        edits::api_error(err)
                    )));
                }
            };
            let (releases, changes) =
                merge_releases(existing, track.release(version), &track.track)?;
            let body = json!({"track": track.track, "releases": releases});
            let request = edit
                .request(UPDATE_TRACK, &[("track", track.track.as_str())])?
                .with_json(body.clone());
            let response = ctx.api.execute(request).await.map_err(|err| {
                ToolError::new(format!(
                    "assigning version {version} to track `{}` failed: {}",
                    track.track,
                    edits::api_error(err)
                ))
            })?;
            let track_json = match response.body {
                play_console_api::executor::ResponseBody::Json(value) => value,
                _ => body,
            };
            result["track"] = track_json;
            result["track_changes"] = json!(changes);
        }
        Ok(result)
    })
    .await?;

    let mut response = outcome.summary();
    let committed = outcome.committed();
    if let Value::Object(result) = outcome.output {
        for (key, value) in result {
            response.insert(key, value);
        }
    }
    if committed {
        response.insert(
            "next_step".into(),
            json!(
                "The edit is committed. Check the release with `release_status` or the track \
                 tools; processing on Google Play can take a few minutes."
            ),
        );
    }
    Ok(Value::Object(response))
}

fn step_error(stage: &str, err: play_console_api::ApiError) -> ToolError {
    ToolError::new(format!("{stage} failed: {}", edits::api_error(err)))
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use play_console_api::AccessLevel;
    use serde_json::json;
    use wiremock::matchers::{body_json, method, path, query_param};
    use wiremock::{Mock, MockServer, Request, Respond, ResponseTemplate};

    use super::*;
    use crate::composite::testing::{self, DirFiles};

    const EDITS: &str = "/androidpublisher/v3/applications/com.example.app/edits";
    const EDIT: &str = "/androidpublisher/v3/applications/com.example.app/edits/e1";
    const SESSION: &str = "/upload/session/bundles";
    const SESSION_ID: &str = "ADPycdSESSIONsecret42";

    struct Env {
        server: MockServer,
        dir: tempfile::TempDir,
    }

    impl Env {
        async fn new() -> Self {
            Self {
                server: MockServer::start().await,
                dir: tempfile::tempdir().unwrap(),
            }
        }

        fn ctx(&self, access: AccessLevel) -> Context {
            let files = Arc::new(DirFiles::new(self.dir.path()));
            testing::context(&self.server.uri(), access, files).unwrap()
        }

        fn file(&self, name: &str, len: usize) -> Vec<u8> {
            let data: Vec<u8> = (0..len).map(|i| (i % 253) as u8).collect();
            std::fs::write(self.dir.path().join(name), &data).unwrap();
            data
        }

        async fn mount(&self, verb: &str, route: &str, response: ResponseTemplate, times: u64) {
            Mock::given(method(verb))
                .and(path(route))
                .respond_with(response)
                .expect(times)
                .named(format!("{verb} {route}"))
                .mount(&self.server)
                .await;
        }

        async fn mount_edit(&self, validate: u64, commit: u64, delete: u64) {
            self.mount(
                "POST",
                EDITS,
                ResponseTemplate::new(200)
                    .set_body_json(json!({"id": "e1", "expiryTimeSeconds": "4102444800"})),
                1,
            )
            .await;
            let ok = || ResponseTemplate::new(200).set_body_json(json!({"id": "e1"}));
            self.mount("POST", &format!("{EDIT}:validate"), ok(), validate)
                .await;
            self.mount("POST", &format!("{EDIT}:commit"), ok(), commit)
                .await;
            self.mount("DELETE", EDIT, ResponseTemplate::new(204), delete)
                .await;
        }
    }

    /// Resumable-сессия: первая часть обрывается 503 после сохранения части байт.
    struct FlakySession {
        total: usize,
        state: Arc<Mutex<(Vec<u8>, usize)>>,
        result: Value,
    }

    impl Respond for FlakySession {
        fn respond(&self, request: &Request) -> ResponseTemplate {
            let mut state = self.state.lock().unwrap();
            let range = request
                .headers
                .get("content-range")
                .and_then(|v| v.to_str().ok())
                .unwrap_or_default()
                .to_owned();
            let incomplete = |received: usize| {
                ResponseTemplate::new(308)
                    .insert_header("range", format!("bytes=0-{}", received - 1))
            };
            if range.starts_with("bytes */") {
                return incomplete(state.0.len());
            }
            state.1 += 1;
            if state.1 == 1 {
                let keep = request.body.len() / 2;
                state.0.extend_from_slice(&request.body[..keep]);
                return ResponseTemplate::new(503);
            }
            state.0.extend_from_slice(&request.body);
            if state.0.len() == self.total {
                ResponseTemplate::new(200).set_body_json(self.result.clone())
            } else {
                incomplete(state.0.len())
            }
        }
    }

    fn args(extra: Value) -> Value {
        let mut args = json!({"packageName": "com.example.app", "file": "app.aab"});
        if let (Value::Object(args), Value::Object(extra)) = (&mut args, extra) {
            args.extend(extra);
        }
        args
    }

    #[tokio::test]
    async fn uploads_bundle_mapping_symbols_and_assigns_track() {
        let env = Env::new().await;
        let total = 300 * 1024;
        let data = env.file("app.aab", total);
        env.file("mapping.txt", 100);
        env.file("symbols.zip", 50);
        env.mount_edit(1, 0, 0).await;

        // Сборка — resumable (больше порога простой загрузки в тестах).
        let session = format!(
            "{}{SESSION}?uploadType=resumable&upload_id={SESSION_ID}",
            env.server.uri()
        );
        Mock::given(method("POST"))
            .and(path(format!("/resumable/upload{EDIT}/bundles")))
            .and(query_param("uploadType", "resumable"))
            .and(query_param("ackBundleInstallationWarning", "true"))
            .respond_with(ResponseTemplate::new(200).insert_header("location", session.as_str()))
            .expect(1)
            .mount(&env.server)
            .await;
        let state = Arc::new(Mutex::new((Vec::new(), 0)));
        let sha = {
            use play_console_api::executor::upload::sha256_file;
            sha256_file(&env.dir.path().join("app.aab"))
                .await
                .unwrap()
                .0
        };
        Mock::given(method("PUT"))
            .and(path(SESSION))
            .respond_with(FlakySession {
                total,
                state: state.clone(),
                result: json!({"versionCode": 42, "sha256": sha}),
            })
            .mount(&env.server)
            .await;
        // mapping и symbols — простой загрузкой и к versionCode 42.
        for kind in ["proguard", "nativeCode"] {
            Mock::given(method("POST"))
                .and(path(format!(
                    "/upload{EDIT}/apks/42/deobfuscationFiles/{kind}"
                )))
                .and(query_param("uploadType", "media"))
                .respond_with(
                    ResponseTemplate::new(200)
                        .set_body_json(json!({"deobfuscationFile": {"symbolType": kind}})),
                )
                .expect(1)
                .mount(&env.server)
                .await;
        }
        // Текущий трек: завершённый релиз 41 должен остаться для остальных пользователей,
        // остановленный 40 — замениться новым.
        Mock::given(method("GET"))
            .and(path(format!("{EDIT}/tracks/beta")))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "track": "beta",
                "releases": [
                    {"status": "completed", "versionCodes": ["41"]},
                    {"status": "halted", "versionCodes": ["40"], "userFraction": 0.1}
                ]
            })))
            .expect(1)
            .mount(&env.server)
            .await;
        let track_body = json!({
            "track": "beta",
            "releases": [{
                "status": "inProgress",
                "versionCodes": ["42"],
                "userFraction": 0.2,
                "name": "1.2.0",
                "releaseNotes": [{"language": "en-US", "text": "Bug fixes"}],
            }, {"status": "completed", "versionCodes": ["41"]}]
        });
        Mock::given(method("PUT"))
            .and(path(format!("{EDIT}/tracks/beta")))
            .and(body_json(track_body.clone()))
            .respond_with(ResponseTemplate::new(200).set_body_json(track_body.clone()))
            .expect(1)
            .mount(&env.server)
            .await;

        let ctx = env.ctx(AccessLevel::Write);
        let result = upload_bundle(
            &ctx,
            args(json!({
                "mapping_file": "mapping.txt",
                "native_debug_symbols": "symbols.zip",
                "ack_bundle_installation_warning": true,
                "track": "beta",
                "release_status": "inProgress",
                "user_fraction": 0.2,
                "release_name": "1.2.0",
                "release_notes": {"en-US": "Bug fixes"},
                "commit": true
            })),
        )
        .await
        .unwrap();
        assert_eq!(state.lock().unwrap().0, data);
        assert_eq!(result["versionCode"], 42);
        assert_eq!(result["sha256"], sha);
        assert_eq!(result["sha256_matches_google"], true);
        assert_eq!(result["upload"]["protocol"], "resumable");
        assert_eq!(result["upload"]["resumed_after_errors"], 1);
        assert_eq!(result["editId"], "e1");
        assert_eq!(result["committed"], false);
        assert_eq!(result["deobfuscation_files"][0]["type"], "proguard");
        assert_eq!(result["deobfuscation_files"][1]["versionCode"], 42);
        assert_eq!(result["track"], track_body);
        let next = result["next_step"].as_str().unwrap();
        assert!(next.contains("--allow-destructive"), "{next}");
        // Адрес сессии не попадает в ответ.
        let text = result.to_string();
        assert!(!text.contains(SESSION_ID), "{text}");
        assert!(!text.contains("upload_id"), "{text}");
    }

    #[tokio::test]
    async fn apk_upload_commits_at_destructive_level() {
        let env = Env::new().await;
        env.file("app.apk", 1000);
        env.mount_edit(1, 1, 0).await;
        Mock::given(method("POST"))
            .and(path(format!("/upload{EDIT}/apks")))
            .and(query_param("uploadType", "media"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "versionCode": 7,
                "binary": {"sha256": "0000"}
            })))
            .expect(1)
            .mount(&env.server)
            .await;
        let ctx = env.ctx(AccessLevel::Destructive);
        let result = upload_bundle(
            &ctx,
            json!({"packageName": "com.example.app", "file": "app.apk", "commit": true}),
        )
        .await
        .unwrap();
        assert_eq!(result["committed"], true);
        assert_eq!(result["artifact"], "apk");
        assert_eq!(result["versionCode"], 7);
        assert_eq!(result["sha256_matches_google"], false);
        assert_eq!(result["upload"]["protocol"], "simple");
        assert!(result.get("track").is_none());
    }

    #[tokio::test]
    async fn failed_mapping_upload_deletes_the_edit() {
        let env = Env::new().await;
        env.file("app.aab", 1000);
        env.file("mapping.txt", 10);
        env.mount_edit(0, 0, 1).await;
        Mock::given(method("POST"))
            .and(path(format!("/upload{EDIT}/bundles")))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"versionCode": 5})))
            .expect(1)
            .mount(&env.server)
            .await;
        Mock::given(method("POST"))
            .and(path(format!(
                "/upload{EDIT}/apks/5/deobfuscationFiles/proguard"
            )))
            .respond_with(ResponseTemplate::new(400).set_body_json(json!({
                "error": {"code": 400, "status": "INVALID_ARGUMENT", "message": "Bad mapping file."}
            })))
            .expect(1)
            .mount(&env.server)
            .await;
        let ctx = env.ctx(AccessLevel::Write);
        let err = upload_bundle(&ctx, args(json!({"mapping_file": "mapping.txt"})))
            .await
            .unwrap_err();
        let message = err.message();
        assert!(message.contains("proguard deobfuscation file"), "{message}");
        assert!(message.contains("Bad mapping file."), "{message}");
        assert!(message.contains("was deleted"), "{message}");
    }

    #[tokio::test]
    async fn expired_session_error_hides_the_session_and_deletes_the_edit() {
        let env = Env::new().await;
        env.file("app.aab", 200 * 1024);
        env.mount_edit(0, 0, 1).await;
        let session = format!(
            "{}{SESSION}?uploadType=resumable&upload_id={SESSION_ID}",
            env.server.uri()
        );
        Mock::given(method("POST"))
            .and(path(format!("/resumable/upload{EDIT}/bundles")))
            .respond_with(ResponseTemplate::new(200).insert_header("location", session.as_str()))
            .mount(&env.server)
            .await;
        Mock::given(method("PUT"))
            .and(path(SESSION))
            .respond_with(ResponseTemplate::new(410).set_body_string(format!("gone: {session}")))
            .mount(&env.server)
            .await;
        let ctx = env.ctx(AccessLevel::Write);
        let err = upload_bundle(&ctx, args(json!({}))).await.unwrap_err();
        let message = err.message();
        assert!(message.contains("expired"), "{message}");
        assert!(message.contains("was deleted"), "{message}");
        assert!(!message.contains(SESSION_ID), "{message}");
        // Защита ответа ядра тоже вырезает адрес сессии.
        let (text, found) = crate::redact::redact_text(&format!("retry at {session}"));
        assert!(
            !text.contains(SESSION_ID) && found.upload_sessions == 1,
            "{text}"
        );
    }

    #[tokio::test]
    async fn arguments_are_checked_before_the_edit_is_opened() {
        let env = Env::new().await;
        env.file("app.aab", 10);
        env.file("app.zip", 10);
        env.file("symbols.txt", 10);
        let ctx = env.ctx(AccessLevel::Write);
        let cases = [
            (args(json!({"track": "beta"})), "release_status"),
            (
                args(json!({"track": "beta", "release_status": "inProgress"})),
                "user_fraction",
            ),
            (
                args(json!({"track": "beta", "release_status": "completed", "user_fraction": 0.5})),
                "only to inProgress",
            ),
            (args(json!({"release_status": "draft"})), "pass `track`"),
            (
                args(json!({"track": "beta", "release_status": "draft",
                    "release_notes": {"en-US": "x".repeat(501)}})),
                "at most 500",
            ),
            (args(json!({"file": "app.zip"})), ".aab"),
            (args(json!({"file": "missing.aab"})), "`file`"),
            (args(json!({"native_debug_symbols": "symbols.txt"})), ".zip"),
            (
                json!({"packageName": "com.example.app", "file": "app.aab",
                    "track": "beta", "release_status": "live"}),
                "must be one of",
            ),
        ];
        for (args, expected) in cases {
            let err = upload_bundle(&ctx, args.clone()).await.unwrap_err();
            assert!(err.message().contains(expected), "{args}: {err}");
        }
        assert!(env.server.received_requests().await.unwrap().is_empty());
    }

    #[test]
    fn schema_is_closed_and_requires_file() {
        let schema = input_schema();
        assert_eq!(schema["additionalProperties"], false);
        assert_eq!(schema["required"], json!(["packageName", "file"]));
        assert!(schema["properties"]["commit"].is_object());
        let tool = &tools()[0];
        assert_eq!(tool.access, AccessLevel::Write);
        assert!(tool.description.contains(edits::TOOL_DESCRIPTION_NOTE));
    }
}

#[cfg(test)]
mod merge_tests {
    use super::merge_releases;
    use serde_json::json;

    #[test]
    fn second_rollout_is_rejected() {
        let existing =
            vec![json!({"status": "inProgress", "versionCodes": ["41"], "userFraction": 0.1})];
        let new = json!({"status": "inProgress", "versionCodes": ["42"], "userFraction": 0.2});
        let err = merge_releases(existing, new, "production").unwrap_err();
        assert!(err.to_string().contains("release_manage"), "{err}");
    }

    #[test]
    fn completed_replaces_completed_and_keeps_draft() {
        let existing = vec![
            json!({"status": "completed", "versionCodes": ["41"]}),
            json!({"status": "draft", "versionCodes": ["39"]}),
        ];
        let new = json!({"status": "completed", "versionCodes": ["42"]});
        let (list, changes) = merge_releases(existing, new, "production").unwrap();
        let codes: Vec<_> = list.iter().map(|r| r["versionCodes"][0].clone()).collect();
        assert_eq!(codes, [json!("42"), json!("39")]);
        assert_eq!(changes.len(), 3);
    }

    #[test]
    fn draft_next_to_rollout_keeps_both() {
        let existing = vec![
            json!({"status": "inProgress", "versionCodes": ["41"], "userFraction": 0.5}),
            json!({"status": "completed", "versionCodes": ["40"]}),
        ];
        let new = json!({"status": "draft", "versionCodes": ["42"]});
        let (list, _) = merge_releases(existing, new, "production").unwrap();
        assert_eq!(list.len(), 3);
    }
}
