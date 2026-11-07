//! Общее для инструментов треков и релизов (`app_overview`, `release_status`,
//! `release_manage`): временный edit для чтения, сводка треков и релизов, проверка имён
//! пакетов и треков.
//!
//! В Google Play Developer API полное состояние треков (статус релиза, доля развёртывания,
//! страны, заметки к выпуску, свои закрытые треки) есть только внутри edit
//! (`edits.tracks.list`). Без edit доступен `applications.tracks.releases.list`: он требует
//! имя трека и отдаёт только этап жизненного цикла и version codes, поэтому годится для
//! короткой сводки по многим приложениям.
//!
//! Временный edit ([`with_read_edit`]) открывается только для чтения и удаляется в любом
//! случае, ничего не публикуя. Он не требует уровня записи: изменений в приложении он не
//! делает. Но Google Play держит один действующий edit на приложение, поэтому описания
//! инструментов предупреждают, что их нельзя запускать параллельно с правкой того же
//! приложения ([`READ_EDIT_NOTE`]).

use std::future::Future;

use play_console_api::executor::{ApiError, ApiRequest, ResponseBody};
use serde_json::{Map, Value, json};

use super::edits::{self, Edit};
use super::{Context, ToolError, endpoint};

/// `operationId` списка треков внутри edit.
pub const EDIT_TRACKS_LIST: &str = "androidpublisher.edits.tracks.list";
/// `operationId` одного трека внутри edit.
pub const EDIT_TRACKS_GET: &str = "androidpublisher.edits.tracks.get";
/// `operationId` замены релизов трека внутри edit.
pub const EDIT_TRACKS_UPDATE: &str = "androidpublisher.edits.tracks.update";
/// `operationId` релизов трека без edit.
pub const RELEASES_LIST: &str = "androidpublisher.applications.tracks.releases.list";

/// Стандартные треки Google Play в порядке «от пользователей к тестировщикам». Свои
/// закрытые треки и треки форм-факторов (`wear:production`) видны только через edit.
pub const STANDARD_TRACKS: [&str; 4] = ["production", "beta", "alpha", "internal"];

/// Лимит тела ответа: ответы не уходят агенту целиком, из них собирается сводка.
pub const RESPONSE_LIMIT: usize = 4 * 1024 * 1024;

/// Предупреждение для описаний инструментов чтения с временным edit (английский).
pub const READ_EDIT_NOTE: &str = "It reads the tracks in a temporary edit that is deleted \
right away and never committed. Google Play keeps one active edit per app, so do not call it \
while an edit tool is changing the same app.";

/// Статусы релиза (`TrackRelease.status`).
pub const STATUSES: [&str; 4] = ["draft", "inProgress", "halted", "completed"];

/// Проверка имени пакета: оно подставляется в путь и в имена ресурсов Reporting API
/// (`apps/{package}/…`, `{+name}` допускает `/`), поэтому разрешены только символы имени
/// пакета Android.
pub fn package_name(args: &Value) -> Result<String, ToolError> {
    let name = args
        .get("packageName")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .ok_or_else(|| {
            ToolError::new("`packageName` is required, for example `com.example.app`")
        })?;
    check_package(name)?;
    Ok(name.to_owned())
}

/// Имя пакета Android: буквы, цифры, `_` и `.`.
pub fn check_package(name: &str) -> Result<(), ToolError> {
    let valid = !name.is_empty()
        && name.len() <= 255
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '.');
    if valid {
        Ok(())
    } else {
        Err(ToolError::new(format!(
            "`{name}` is not a valid package name: use the app's package name, for example \
             `com.example.app`"
        )))
    }
}

/// Имя трека: стандартный, свой закрытый или трек форм-фактора (`wear:production`).
pub fn check_track(name: &str) -> Result<(), ToolError> {
    let valid = !name.is_empty()
        && name.len() <= 100
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.' | ':'));
    if valid {
        Ok(())
    } else {
        Err(ToolError::new(format!(
            "`{name}` is not a valid track name: use `production`, `beta`, `alpha`, \
             `internal`, the name of a closed testing track or a form factor track such as \
             `wear:production`"
        )))
    }
}

/// Результат чтения во временном edit.
pub struct ReadEdit<T> {
    pub output: T,
    /// Предупреждение агенту, если edit не удалось удалить (английский).
    pub warning: Option<String>,
}

/// Открывает edit, выполняет `steps` (только чтение) и удаляет edit, чем бы шаги ни
/// закончились. Edit никогда не коммитится.
pub async fn with_read_edit<T, F, Fut>(
    ctx: &Context,
    package: &str,
    steps: F,
) -> Result<ReadEdit<T>, ToolError>
where
    F: FnOnce(Edit) -> Fut,
    Fut: Future<Output = Result<T, ToolError>>,
{
    let request = endpoint(edits::INSERT)?
        .request(&[("packageName", package)])?
        .with_json(json!({}));
    let response = ctx.api.execute(request).await.map_err(|err| {
        ToolError::new(format!(
            "could not open a temporary edit to read `{package}`: {}",
            edits::api_error(err)
        ))
    })?;
    let id = match &response.body {
        ResponseBody::Json(value) => value.get("id").and_then(Value::as_str),
        _ => None,
    }
    .filter(|id| !id.is_empty())
    .ok_or_else(|| ToolError::new("Google Play did not return the id of the temporary edit"))?;
    let edit = Edit {
        package_name: package.to_owned(),
        id: id.to_owned(),
        expiry_time_seconds: None,
    };

    let result = steps(edit.clone()).await;
    let warning = delete_edit(ctx, &edit).await;
    result.map(|output| ReadEdit { output, warning })
}

/// Удаляет edit; `Some` — текст предупреждения, если не получилось. Edit, которого уже нет
/// (заменён другим или истёк), удалять не нужно.
pub async fn delete_edit(ctx: &Context, edit: &Edit) -> Option<String> {
    let request = match edit.request(edits::DELETE, &[]) {
        Ok(request) => request,
        Err(err) => return Some(err.message),
    };
    match ctx.api.execute(request).await {
        Ok(_) => None,
        Err(ApiError::Http(http)) if http.status == 404 => None,
        Err(err) => {
            tracing::warn!(package = %edit.package_name, edit = %edit.id, "не удалось удалить edit");
            Some(format!(
                "The temporary edit `{}` could not be deleted ({}); nothing in it was \
                 committed, and it expires on its own.",
                edit.id,
                ToolError::from(err)
            ))
        }
    }
}

/// JSON-тело ответа или ошибка «не удалось прочитать …».
pub async fn fetch_json(
    ctx: &Context,
    request: ApiRequest,
    what: &str,
) -> Result<Value, ToolError> {
    let response = ctx
        .api
        .execute_with_limit(request, RESPONSE_LIMIT)
        .await
        .map_err(|err| {
            ToolError::new(format!("could not read {what}: {}", edits::api_error(err)))
        })?;
    json_body(response.body, what)
}

/// JSON из тела ответа; пустое тело — пустой объект.
pub fn json_body(body: ResponseBody, what: &str) -> Result<Value, ToolError> {
    match body {
        ResponseBody::Json(value) => Ok(value),
        ResponseBody::Empty => Ok(json!({})),
        _ => Err(ToolError::new(format!(
            "could not read {what}: Google Play returned no JSON"
        ))),
    }
}

/// Все треки приложения во временном edit (`edits.tracks.list`).
pub async fn list_tracks(ctx: &Context, edit: &Edit) -> Result<Vec<Value>, ToolError> {
    let request = edit.request(EDIT_TRACKS_LIST, &[])?;
    let body = fetch_json(ctx, request, "the tracks").await?;
    Ok(body
        .get("tracks")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default())
}

/// Порядок треков в сводке: стандартные (production → internal), затем остальные по имени.
pub fn track_rank(name: &str) -> (usize, String) {
    let rank = STANDARD_TRACKS
        .iter()
        .position(|track| *track == name)
        .unwrap_or(STANDARD_TRACKS.len());
    (rank, name.to_owned())
}

/// Version codes релиза (строки int64).
pub fn version_codes(release: &Value) -> Vec<String> {
    release
        .get("versionCodes")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|code| match code {
            Value::String(s) => Some(s.clone()),
            Value::Number(n) => Some(n.to_string()),
            _ => None,
        })
        .collect()
}

/// Наибольший version code релиза.
pub fn max_version_code(release: &Value) -> Option<i64> {
    version_codes(release)
        .iter()
        .filter_map(|code| code.parse::<i64>().ok())
        .max()
}

pub fn status(release: &Value) -> &str {
    release
        .get("status")
        .and_then(Value::as_str)
        .unwrap_or("statusUnspecified")
}

pub fn user_fraction(release: &Value) -> Option<f64> {
    release.get("userFraction").and_then(Value::as_f64)
}

/// Доля в процентах для текста: `0.1` → `10%`.
pub fn percent(fraction: f64) -> String {
    let value = (fraction * 10_000.0).round() / 100.0;
    format!("{value}%")
}

/// Короткая сводка релиза трека (`TrackRelease`): только заполненные поля. Заметки к
/// выпуску — списком языков или, если `notes`, целиком.
pub fn summarize_release(release: &Value, notes: bool) -> Value {
    let mut map = Map::new();
    if let Some(name) = release.get("name").and_then(Value::as_str) {
        map.insert("name".into(), json!(name));
    }
    map.insert("status".into(), json!(status(release)));
    map.insert("versionCodes".into(), json!(version_codes(release)));
    if let Some(fraction) = user_fraction(release) {
        map.insert("userFraction".into(), json!(fraction));
        map.insert(
            "rolloutPercent".into(),
            json!((fraction * 10_000.0).round() / 100.0),
        );
    }
    if let Some(targeting) = release.get("countryTargeting").filter(|t| t.is_object()) {
        map.insert(
            "countries".into(),
            targeting.get("countries").cloned().unwrap_or(json!([])),
        );
        if let Some(rest) = targeting.get("includeRestOfWorld") {
            map.insert("includeRestOfWorld".into(), rest.clone());
        }
    }
    if let Some(priority) = release.get("inAppUpdatePriority") {
        map.insert("inAppUpdatePriority".into(), priority.clone());
    }
    let release_notes = release
        .get("releaseNotes")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or_default();
    if !release_notes.is_empty() {
        if notes {
            map.insert("releaseNotes".into(), json!(release_notes));
        } else {
            let languages: Vec<&str> = release_notes
                .iter()
                .filter_map(|note| note.get("language").and_then(Value::as_str))
                .collect();
            map.insert("releaseNotesLanguages".into(), json!(languages));
        }
    }
    Value::Object(map)
}

/// Сводка трека: имя и релизы (как в [`summarize_release`]).
pub fn summarize_track(track: &Value, notes: bool) -> Value {
    let releases: Vec<Value> = track
        .get("releases")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .map(|release| summarize_release(release, notes))
        .collect();
    json!({
        "track": track.get("track").and_then(Value::as_str).unwrap_or_default(),
        "releases": releases,
    })
}

/// Этап жизненного цикла из `applications.tracks.releases.list` без префикса:
/// `RELEASE_LIFECYCLE_STATE_PUBLISHED` → `published`.
pub fn lifecycle_state(summary: &Value) -> String {
    summary
        .get("releaseLifecycleState")
        .and_then(Value::as_str)
        .map(|state| {
            state
                .strip_prefix("RELEASE_LIFECYCLE_STATE_")
                .unwrap_or(state)
                .to_ascii_lowercase()
        })
        .unwrap_or_else(|| "unspecified".to_owned())
}

/// Сводка релизов одного трека без edit (`ReleaseSummary`).
pub fn summarize_release_summaries(body: &Value) -> Vec<Value> {
    body.get("releases")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .map(|release| {
            let codes: Vec<Value> = release
                .get("activeArtifacts")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(|artifact| artifact.get("versionCode").cloned())
                .map(|code| match code {
                    Value::Number(n) => json!(n.to_string()),
                    other => other,
                })
                .collect();
            let mut map = Map::new();
            if let Some(name) = release.get("releaseName").and_then(Value::as_str) {
                map.insert("name".into(), json!(name));
            }
            map.insert("state".into(), json!(lifecycle_state(release)));
            map.insert("versionCodes".into(), json!(codes));
            Value::Object(map)
        })
        .collect()
}

/// Запрос `applications.tracks.releases.list` для трека (`parent` с `/` внутри).
pub fn releases_request(package: &str, track: &str) -> Result<ApiRequest, ToolError> {
    check_package(package)?;
    check_track(track)?;
    let parent = format!("applications/{package}/tracks/{track}");
    endpoint(RELEASES_LIST)?.request(&[("parent", parent.as_str())])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn package_and_track_names_are_checked() {
        assert!(check_package("com.example.app_1").is_ok());
        assert!(check_package("com.example/../x").is_err());
        assert!(check_package("").is_err());
        assert!(check_track("wear:production").is_ok());
        assert!(check_track("closed-qa_1").is_ok());
        assert!(check_track("a/b").is_err());
        assert!(package_name(&json!({"packageName": " com.example.app "})).is_ok());
        assert!(package_name(&json!({})).is_err());
    }

    #[test]
    fn releases_request_uses_the_spec_path() {
        let request = releases_request("com.example.app", "beta").unwrap();
        assert_eq!(
            request.path,
            "/androidpublisher/v3/applications/com.example.app/tracks/beta/releases"
        );
    }

    #[test]
    fn release_summary_is_compact() {
        let release = json!({
            "name": "1.2",
            "status": "inProgress",
            "versionCodes": ["12", 13],
            "userFraction": 0.123,
            "countryTargeting": {"countries": ["DE"], "includeRestOfWorld": false},
            "releaseNotes": [{"language": "en-US", "text": "Fixes"}]
        });
        let summary = summarize_release(&release, false);
        assert_eq!(summary["versionCodes"], json!(["12", "13"]));
        assert_eq!(summary["rolloutPercent"], json!(12.3));
        assert_eq!(summary["countries"], json!(["DE"]));
        assert_eq!(summary["releaseNotesLanguages"], json!(["en-US"]));
        assert!(summary.get("releaseNotes").is_none());
        let full = summarize_release(&release, true);
        assert_eq!(full["releaseNotes"][0]["text"], "Fixes");
        assert_eq!(max_version_code(&release), Some(13));
        assert_eq!(percent(0.05), "5%");
    }

    #[test]
    fn lifecycle_states_are_short() {
        let body = json!({"releases": [{
            "releaseName": "7",
            "releaseLifecycleState": "RELEASE_LIFECYCLE_STATE_IN_REVIEW",
            "activeArtifacts": [{"versionCode": 7}]
        }]});
        let summary = summarize_release_summaries(&body);
        assert_eq!(summary[0]["state"], "in_review");
        assert_eq!(summary[0]["versionCodes"], json!(["7"]));
    }
}
