//! `release_manage`: продвижение релиза между треками и управление раскаткой через edit.
//!
//! Действия:
//!
//! - `promote` — релиз трека `fromTrack` (по умолчанию завершённый, иначе раскатываемый)
//!   копируется в трек `track`: имя, version codes, заметки к выпуску, приоритет обновления.
//!   Без `userFraction` он выходит на всех (`completed`), с `userFraction` — поэтапно
//!   (`inProgress`), а прежний завершённый релиз трека продолжает обслуживать остальных;
//! - `rollout` (синоним `set_rollout`) — новая доля поэтапного релиза; доля только растёт,
//!   `1` — это `complete`. Остановленный релиз так же продолжает раскатку, черновик
//!   начинает её;
//! - `halt` — остановить раскатку (`halted`);
//! - `resume` — продолжить остановленный релиз с прежней долей (без доли — `completed`);
//! - `complete` — выпустить релиз на всех (`completed`), прежний завершённый релиз трека
//!   заменяется им.
//!
//! Шаги: `edits.insert` → `edits.tracks.get` (трек назначения и для `promote` исходный) →
//! `edits.tracks.update` → `edits.validate` → `edits.commit` (помощник [`edits::run`]).
//! Commit меняет то, что получают пользователи, поэтому выполняется только на уровне
//! `destructive`; без него проверенный edit остаётся открытым, и агент получает его id.
//! `dryRun` показывает треки до и после, проверяет изменения в Google Play и удаляет edit.
//! Сам инструмент — уровня записи: изменения внутри edit до commit пользователи не видят.

use play_console_api::AccessLevel;
use serde_json::{Map, Value, json};

use super::edits::{self, Edit, EditOptions};
use super::tracks::{self, EDIT_TRACKS_GET, EDIT_TRACKS_UPDATE};
use super::{CompositeTool, Context, ToolError, ToolFuture};

/// Имя инструмента.
pub const NAME: &str = "release_manage";

const ACTIONS: [&str; 6] = [
    "promote",
    "rollout",
    "set_rollout",
    "halt",
    "resume",
    "complete",
];

const DESCRIPTION: &str = "Change a release on a Google Play track in one call: `promote` a \
release from `fromTrack` to `track` (to everyone, or staged with `userFraction`), `rollout` \
(change the staged rollout fraction; it can only grow), `halt` a rollout, `resume` a halted \
rollout, `complete` a rollout (release to everyone). Pick the release with `versionCodes` when \
the track has several. It opens an edit, updates the track, validates it and commits it — \
committing changes what users get, so it happens only when the server allows destructive \
actions; otherwise the validated edit is left open and its id is returned. Use `dryRun` true \
first: it shows the track before and after, lets Google Play validate the change and deletes \
the edit without publishing. Ask the user before a real run. Check the current state with \
release_status first. Google Play keeps one active edit per app: do not run edit tools for \
the same app in parallel.";

/// Регистрация инструмента.
pub fn tools() -> Vec<CompositeTool> {
    vec![CompositeTool {
        name: NAME,
        toolset: "releases",
        access: AccessLevel::Write,
        description: DESCRIPTION,
        input_schema,
        uses_local_files: false,
        run,
    }]
}

fn input_schema() -> Value {
    let mut properties = edits::schema_properties();
    // Вместо `commit` — `dryRun`: по умолчанию изменение публикуется (если сервер позволяет).
    properties.remove("commit");
    properties.insert(
        "action".into(),
        json!({
            "type": "string",
            "enum": ACTIONS,
            "description": "promote: copy a release from fromTrack to track. rollout \
                (alias set_rollout): set a larger userFraction of a staged release. halt: stop \
                a rollout. resume: continue a halted rollout. complete: release to everyone."
        }),
    );
    properties.insert(
        "track".into(),
        json!({
            "type": "string",
            "description": "Track to change: production, beta, alpha, internal, a closed \
                testing track or a form factor track such as wear:production. For promote, the \
                destination track."
        }),
    );
    properties.insert(
        "fromTrack".into(),
        json!({
            "type": "string",
            "description": "promote only: the source track (for example internal or beta)."
        }),
    );
    properties.insert(
        "versionCodes".into(),
        json!({
            "type": "array",
            "items": {"type": "string"},
            "description": "Version codes of the release to act on (for promote, in fromTrack). \
                Needed only when the track has several releases the action could apply to."
        }),
    );
    properties.insert(
        "userFraction".into(),
        json!({
            "type": "number",
            "exclusiveMinimum": 0,
            "maximum": 1,
            "description": "Share of users for a staged rollout, for example 0.1 for 10%. \
                Required for rollout (must be larger than the current fraction; 1 means \
                complete); optional for promote (without it the release goes to everyone)."
        }),
    );
    properties.insert(
        "dryRun".into(),
        json!({
            "type": "boolean",
            "default": false,
            "description": "Show the track before and after and validate the change in Google \
                Play, then delete the edit without publishing anything."
        }),
    );
    json!({
        "type": "object",
        "properties": properties,
        "required": ["packageName", "action", "track"],
        "additionalProperties": false
    })
}

fn run<'a>(ctx: &'a Context, args: Value) -> ToolFuture<'a> {
    Box::pin(release_manage(ctx, args))
}

/// Действие над релизом.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Action {
    Promote,
    Rollout,
    Halt,
    Resume,
    Complete,
}

impl Action {
    fn as_str(self) -> &'static str {
        match self {
            Self::Promote => "promote",
            Self::Rollout => "rollout",
            Self::Halt => "halt",
            Self::Resume => "resume",
            Self::Complete => "complete",
        }
    }
}

/// Аргументы после проверки.
#[derive(Debug, Clone)]
struct Args {
    action: Action,
    track: String,
    from_track: Option<String>,
    version_codes: Option<Vec<String>>,
    user_fraction: Option<f64>,
    dry_run: bool,
}

fn parse_args(args: &Value) -> Result<Args, ToolError> {
    let text = |name: &str| -> Option<String> {
        args.get(name)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_owned)
    };
    let action = match text("action").as_deref() {
        Some("promote") => Action::Promote,
        Some("rollout" | "set_rollout") => Action::Rollout,
        Some("halt") => Action::Halt,
        Some("resume") => Action::Resume,
        Some("complete") => Action::Complete,
        _ => {
            return Err(ToolError::new(format!(
                "`action` must be one of {}",
                ACTIONS.join(", ")
            )));
        }
    };
    let track = text("track").ok_or_else(|| ToolError::new("`track` is required"))?;
    tracks::check_track(&track)?;
    let from_track = text("fromTrack");
    if let Some(from) = &from_track {
        tracks::check_track(from)?;
    }
    let version_codes = match args.get("versionCodes") {
        None | Some(Value::Null) => None,
        Some(Value::Array(items)) => {
            let codes: Vec<String> = items
                .iter()
                .map(|item| match item {
                    Value::String(s) if s.trim().parse::<i64>().is_ok() => Ok(s.trim().to_owned()),
                    Value::Number(n) if n.is_i64() => Ok(n.to_string()),
                    _ => Err(ToolError::new(
                        "`versionCodes` must be a list of version codes, for example [\"42\"]",
                    )),
                })
                .collect::<Result<_, _>>()?;
            (!codes.is_empty()).then_some(codes)
        }
        Some(_) => {
            return Err(ToolError::new(
                "`versionCodes` must be a list of version codes",
            ));
        }
    };
    let user_fraction = match args.get("userFraction") {
        None | Some(Value::Null) => None,
        Some(value) => Some(
            value
                .as_f64()
                .filter(|f| *f > 0.0 && *f <= 1.0)
                .ok_or_else(|| {
                    ToolError::new("`userFraction` must be a number above 0 and at most 1")
                })?,
        ),
    };
    let dry_run = match args.get("dryRun") {
        None | Some(Value::Null) => false,
        Some(Value::Bool(value)) => *value,
        Some(_) => return Err(ToolError::new("`dryRun` must be a boolean")),
    };

    match action {
        Action::Promote => {
            let from = from_track.as_deref().ok_or_else(|| {
                ToolError::new("`fromTrack` is required for promote: the track to copy from")
            })?;
            if from == track {
                return Err(ToolError::new(
                    "`fromTrack` and `track` are the same: promote copies a release to another \
                     track",
                ));
            }
        }
        Action::Rollout => {
            if user_fraction.is_none() {
                return Err(ToolError::new(
                    "`userFraction` is required for rollout, for example 0.2 for 20% of users",
                ));
            }
        }
        _ => {
            if user_fraction.is_some() {
                return Err(ToolError::new(format!(
                    "`userFraction` is not used by {}; use action rollout to change the share",
                    action.as_str()
                )));
            }
        }
    }
    if action != Action::Promote && from_track.is_some() {
        return Err(ToolError::new("`fromTrack` is used only by promote"));
    }
    Ok(Args {
        action,
        track,
        from_track,
        version_codes,
        user_fraction,
        dry_run,
    })
}

/// Что получилось в edit: треки до и после и список изменений.
struct Applied {
    before: Value,
    after: Value,
    changes: Vec<String>,
}

async fn release_manage(ctx: &Context, raw: Value) -> Result<Value, ToolError> {
    let package = tracks::package_name(&raw)?;
    let args = parse_args(&raw)?;
    let mut options = EditOptions::from_args(&raw)?;
    options.package_name = package.clone();
    options.commit = !args.dry_run;

    let plan_args = args.clone();
    let outcome = edits::run(ctx, &options, |edit| async move {
        apply(ctx, &edit, &plan_args).await
    })
    .await?;

    let mut result = Map::new();
    result.insert("packageName".into(), json!(package));
    result.insert("action".into(), json!(args.action.as_str()));
    result.insert("track".into(), json!(args.track));
    if let Some(from) = &args.from_track {
        result.insert("fromTrack".into(), json!(from));
    }
    result.insert("dryRun".into(), json!(args.dry_run));
    result.insert("changes".into(), json!(outcome.output.changes));
    result.insert(
        "before".into(),
        tracks::summarize_track(&outcome.output.before, false),
    );
    result.insert(
        "after".into(),
        tracks::summarize_track(&outcome.output.after, false),
    );
    if args.dry_run {
        let warning = tracks::delete_edit(ctx, &outcome.edit).await;
        result.insert("committed".into(), json!(false));
        result.insert(
            "next_step".into(),
            json!(match warning {
                None =>
                    "Dry run: Google Play validated the change, and the edit was deleted, so \
                         nothing changed. To apply it, ask the user and call release_manage \
                         again with the same arguments and dryRun false.",
                Some(_) =>
                    "Dry run: Google Play validated the change; nothing was committed. \
                            To apply it, ask the user and call release_manage again with \
                            dryRun false.",
            }),
        );
        if let Some(warning) = warning {
            result.insert("warning".into(), json!(warning));
        }
    } else {
        result.extend(outcome.summary());
    }
    Ok(Value::Object(result))
}

/// Шаги внутри edit: прочитать треки, построить новые релизы, обновить трек.
async fn apply(ctx: &Context, edit: &Edit, args: &Args) -> Result<Applied, ToolError> {
    let target = get_track(ctx, edit, &args.track).await?;
    let source = match &args.from_track {
        Some(from) => Some(get_track(ctx, edit, from).await?),
        None => None,
    };
    let (releases, changes) = plan(args, &target, source.as_ref())?;
    let body = json!({"track": args.track, "releases": releases});
    let request = edit
        .request(EDIT_TRACKS_UPDATE, &[("track", args.track.as_str())])?
        .with_json(body.clone());
    let response = ctx.api.execute(request).await.map_err(edits::api_error)?;
    let after = match tracks::json_body(response.body, "the updated track") {
        Ok(value) if value.get("releases").is_some() => value,
        _ => body,
    };
    Ok(Applied {
        before: target,
        after,
        changes,
    })
}

async fn get_track(ctx: &Context, edit: &Edit, track: &str) -> Result<Value, ToolError> {
    let request = edit.request(EDIT_TRACKS_GET, &[("track", track)])?;
    let response = ctx.api.execute(request).await.map_err(|err| {
        let not_found = err.status() == Some(404);
        let err = edits::api_error(err);
        if not_found {
            ToolError::new(format!(
                "track `{track}` was not found: {err}\n\nCall release_status to see the \
                 app's tracks."
            ))
        } else {
            ToolError::new(format!("could not read track `{track}`: {err}"))
        }
    })?;
    tracks::json_body(response.body, "the track")
}

fn releases(track: &Value) -> Vec<Value> {
    track
        .get("releases")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default()
}

/// Короткое имя релиза для текстов: `1.2 (12, 13)`.
fn label(release: &Value) -> String {
    let codes = tracks::version_codes(release).join(", ");
    match release.get("name").and_then(Value::as_str) {
        Some(name) if !name.is_empty() => format!("{name} ({codes})"),
        _ => format!("({codes})"),
    }
}

/// Состояние релиза для текстов: `inProgress 20%`.
fn state(release: &Value) -> String {
    match tracks::user_fraction(release) {
        Some(fraction) => format!("{} {}", tracks::status(release), tracks::percent(fraction)),
        None => tracks::status(release).to_owned(),
    }
}

fn describe_track(track: &str, releases: &[Value]) -> String {
    if releases.is_empty() {
        return format!("track {track} has no releases");
    }
    let list: Vec<String> = releases
        .iter()
        .map(|release| format!("{} {}", label(release), state(release)))
        .collect();
    format!("track {track} has: {}", list.join("; "))
}

fn same_codes(release: &Value, codes: &[String]) -> bool {
    let mut have = tracks::version_codes(release);
    let mut want = codes.to_vec();
    have.sort();
    want.sort();
    have == want
}

/// Индекс релиза, к которому применяется действие.
///
/// С `versionCodes` — релиз ровно с этими кодами, и его статус должен подходить. Без них —
/// единственный релиз первого подходящего статуса по порядку `wanted`.
fn select(
    track: &str,
    releases: &[Value],
    wanted: &[&str],
    codes: Option<&[String]>,
    action: &str,
) -> Result<usize, ToolError> {
    if let Some(codes) = codes {
        let index = releases
            .iter()
            .position(|release| same_codes(release, codes))
            .ok_or_else(|| {
                ToolError::new(format!(
                    "no release with version codes {} on track {track}; {}",
                    codes.join(", "),
                    describe_track(track, releases)
                ))
            })?;
        let status = tracks::status(&releases[index]);
        if !wanted.contains(&status) {
            return Err(ToolError::new(format!(
                "cannot {action} release {} on track {track}: it is {status}, and {action} \
                 applies to {} releases",
                label(&releases[index]),
                wanted.join(" or ")
            )));
        }
        return Ok(index);
    }
    for status in wanted {
        let found: Vec<usize> = releases
            .iter()
            .enumerate()
            .filter(|(_, release)| tracks::status(release) == *status)
            .map(|(index, _)| index)
            .collect();
        match found.as_slice() {
            [] => continue,
            [index] => return Ok(*index),
            _ => {
                return Err(ToolError::new(format!(
                    "track {track} has several {status} releases; pass versionCodes to choose \
                     one ({})",
                    describe_track(track, releases)
                )));
            }
        }
    }
    Err(ToolError::new(format!(
        "nothing to {action} on track {track}: {action} needs a {} release, and {}",
        wanted.join(" or "),
        describe_track(track, releases)
    )))
}

/// Новые релизы трека `args.track` и описание изменений.
fn plan(
    args: &Args,
    target: &Value,
    source: Option<&Value>,
) -> Result<(Vec<Value>, Vec<String>), ToolError> {
    let track = args.track.as_str();
    let mut list = releases(target);
    let codes = args.version_codes.as_deref();
    let mut changes = Vec::new();
    let action = args.action.as_str();

    match args.action {
        Action::Rollout => {
            let fraction = args.user_fraction.unwrap_or_default();
            if fraction >= 1.0 {
                return Err(ToolError::new(
                    "userFraction 1 means a full rollout: use action complete instead",
                ));
            }
            let index = select(
                track,
                &list,
                &["inProgress", "halted", "draft"],
                codes,
                action,
            )?;
            let release = &list[index];
            let status = tracks::status(release).to_owned();
            if let Some(current) = tracks::user_fraction(release)
                && fraction <= current
            {
                return Err(ToolError::new(format!(
                    "userFraction can only grow during a staged rollout: release {} on \
                         track {track} is at {}, and {} is not larger. To stop serving it to \
                         more users, use action halt.",
                    label(release),
                    tracks::percent(current),
                    tracks::percent(fraction),
                )));
            }
            if status == "draft"
                && let Some(other) = list
                    .iter()
                    .enumerate()
                    .find(|(i, r)| *i != index && tracks::status(r) == "inProgress")
            {
                return Err(ToolError::new(format!(
                    "track {track} already rolls out release {}: complete or halt it \
                         before starting another staged rollout",
                    label(other.1)
                )));
            }
            let before = state(&list[index]);
            set_status(&mut list[index], "inProgress", Some(fraction));
            changes.push(format!(
                "{track}: release {} {before} -> {}",
                label(&list[index]),
                state(&list[index])
            ));
        }
        Action::Halt => {
            let index = select(track, &list, &["inProgress", "completed"], codes, action)?;
            let before = state(&list[index]);
            let fraction = tracks::user_fraction(&list[index]);
            set_status(&mut list[index], "halted", fraction);
            changes.push(format!(
                "{track}: release {} {before} -> {} (no longer served to new users)",
                label(&list[index]),
                state(&list[index])
            ));
        }
        Action::Resume => {
            let index = select(track, &list, &["halted"], codes, action)?;
            let before = state(&list[index]);
            let fraction = tracks::user_fraction(&list[index]);
            let status = if fraction.is_some() {
                "inProgress"
            } else {
                "completed"
            };
            set_status(&mut list[index], status, fraction);
            changes.push(format!(
                "{track}: release {} {before} -> {}",
                label(&list[index]),
                state(&list[index])
            ));
        }
        Action::Complete => {
            let index = select(
                track,
                &list,
                &["inProgress", "halted", "draft"],
                codes,
                action,
            )?;
            if let Some((_, other)) = list
                .iter()
                .enumerate()
                .find(|(i, r)| *i != index && matches!(tracks::status(r), "inProgress" | "halted"))
            {
                return Err(ToolError::new(format!(
                    "track {track} also has release {} ({}); complete or remove it first, or \
                     pass versionCodes to choose the release to complete",
                    label(other),
                    state(other)
                )));
            }
            let before = state(&list[index]);
            set_status(&mut list[index], "completed", None);
            changes.push(format!(
                "{track}: release {} {before} -> completed (all users)",
                label(&list[index])
            ));
            let kept = list[index].clone();
            supersede(&mut list, &kept, track, &mut changes);
        }
        Action::Promote => {
            let from = args.from_track.as_deref().unwrap_or_default();
            let source_list = source.map(releases).unwrap_or_default();
            let index = select(
                from,
                &source_list,
                &["completed", "inProgress"],
                codes,
                action,
            )?;
            let mut release = Map::new();
            for key in [
                "name",
                "versionCodes",
                "releaseNotes",
                "inAppUpdatePriority",
            ] {
                if let Some(value) = source_list[index].get(key) {
                    release.insert(key.into(), value.clone());
                }
            }
            let mut release = Value::Object(release);
            let fraction = args.user_fraction.filter(|f| *f < 1.0);
            let status = if fraction.is_some() {
                "inProgress"
            } else {
                "completed"
            };
            set_status(&mut release, status, fraction);

            if let Some(other) = list.iter().find(|r| {
                tracks::status(r) == "inProgress"
                    && !same_codes(r, &tracks::version_codes(&release))
            }) {
                return Err(ToolError::new(format!(
                    "track {track} already rolls out release {} ({}): complete or halt it \
                     before promoting another release",
                    label(other),
                    state(other)
                )));
            }
            let new_codes = tracks::version_codes(&release);
            // Тот же релиз (черновик или остановленный) заменяется продвигаемым.
            list.retain(|r| {
                let same = same_codes(r, &new_codes);
                if same {
                    changes.push(format!(
                        "{track}: release {} {} is replaced",
                        label(r),
                        state(r)
                    ));
                }
                !same
            });
            // Остановленные релизы трека заменяются новым.
            list.retain(|r| {
                let halted = tracks::status(r) == "halted";
                if halted {
                    changes.push(format!(
                        "{track}: halted release {} is replaced by the promoted release",
                        label(r)
                    ));
                }
                !halted
            });
            changes.push(format!(
                "{track}: release {} from {from} added as {}",
                label(&release),
                state(&release)
            ));
            if status == "completed" {
                supersede(&mut list, &release, track, &mut changes);
            } else if let Some(previous) = list.iter().find(|r| tracks::status(r) == "completed") {
                changes.push(format!(
                    "{track}: release {} stays completed for the remaining users",
                    label(previous)
                ));
            }
            if source_list[index].get("countryTargeting").is_some() {
                changes.push(format!(
                    "{track}: the country targeting of the {from} release is not copied"
                ));
            }
            list.insert(0, release);
        }
    }
    Ok((list, changes))
}

/// Новый завершённый релиз заменяет прежние завершённые релизы трека.
fn supersede(list: &mut Vec<Value>, kept: &Value, track: &str, changes: &mut Vec<String>) {
    let kept_codes = tracks::version_codes(kept);
    list.retain(|r| {
        let old = tracks::status(r) == "completed" && !same_codes(r, &kept_codes);
        if old {
            changes.push(format!(
                "{track}: previous completed release {} is replaced",
                label(r)
            ));
        }
        !old
    });
}

/// Статус и доля релиза: доля бывает только у `inProgress` и `halted`.
fn set_status(release: &mut Value, status: &str, fraction: Option<f64>) {
    if let Value::Object(map) = release {
        map.insert("status".into(), json!(status));
        match fraction {
            Some(fraction) if matches!(status, "inProgress" | "halted") => {
                map.insert("userFraction".into(), json!(fraction));
            }
            _ => {
                map.remove("userFraction");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use serde_json::json;
    use wiremock::matchers::{body_json, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use super::*;
    use crate::composite::testing::{self, DirFiles};

    const EDITS: &str = "/androidpublisher/v3/applications/com.example.app/edits";
    const EDIT: &str = "/androidpublisher/v3/applications/com.example.app/edits/e1";

    fn args(value: Value) -> Args {
        parse_args(&value).unwrap()
    }

    fn production() -> Value {
        json!({"track": "production", "releases": [
            {"name": "1.2", "status": "inProgress", "versionCodes": ["12"], "userFraction": 0.1,
             "releaseNotes": [{"language": "en-US", "text": "New"}]},
            {"name": "1.1", "status": "completed", "versionCodes": ["11"]}
        ]})
    }

    fn statuses(list: &[Value]) -> Vec<(String, String, Option<f64>)> {
        list.iter()
            .map(|r| {
                (
                    tracks::version_codes(r).join(","),
                    tracks::status(r).to_owned(),
                    tracks::user_fraction(r),
                )
            })
            .collect()
    }

    fn row(codes: &str, status: &str, fraction: Option<f64>) -> (String, String, Option<f64>) {
        (codes.into(), status.into(), fraction)
    }

    #[test]
    fn rollout_only_grows() {
        let a = args(json!({"action": "rollout", "track": "production", "userFraction": 0.5}));
        let (list, changes) = plan(&a, &production(), None).unwrap();
        assert_eq!(
            statuses(&list),
            [
                row("12", "inProgress", Some(0.5)),
                row("11", "completed", None)
            ]
        );
        assert!(
            changes[0].contains("inProgress 10% -> inProgress 50%"),
            "{changes:?}"
        );

        let a = args(json!({"action": "set_rollout", "track": "production", "userFraction": 0.05}));
        let err = plan(&a, &production(), None).unwrap_err();
        assert!(err.message().contains("can only grow"), "{err}");

        let a = args(json!({"action": "rollout", "track": "production", "userFraction": 1}));
        let err = plan(&a, &production(), None).unwrap_err();
        assert!(err.message().contains("action complete"), "{err}");

        let err = parse_args(&json!({"action": "rollout", "track": "production"})).unwrap_err();
        assert!(err.message().contains("userFraction"), "{err}");
    }

    #[test]
    fn halt_resume_and_complete() {
        let halt = args(json!({"action": "halt", "track": "production"}));
        let (halted, _) = plan(&halt, &production(), None).unwrap();
        assert_eq!(
            statuses(&halted),
            [row("12", "halted", Some(0.1)), row("11", "completed", None)]
        );

        let halted_track = json!({"track": "production", "releases": halted});
        let resume = args(json!({"action": "resume", "track": "production"}));
        let (resumed, _) = plan(&resume, &halted_track, None).unwrap();
        assert_eq!(statuses(&resumed)[0], row("12", "inProgress", Some(0.1)));

        let complete = args(json!({"action": "complete", "track": "production"}));
        let (completed, changes) = plan(&complete, &production(), None).unwrap();
        assert_eq!(statuses(&completed), [row("12", "completed", None)]);
        assert!(
            changes.iter().any(|c| c.contains("1.1 (11) is replaced")),
            "{changes:?}"
        );

        let err = plan(&resume, &production(), None).unwrap_err();
        assert!(err.message().contains("nothing to resume"), "{err}");
    }

    #[test]
    fn version_codes_choose_the_release() {
        let track = json!({"track": "beta", "releases": [
            {"status": "draft", "versionCodes": ["20"]},
            {"status": "draft", "versionCodes": ["21"]}
        ]});
        let a = args(json!({"action": "complete", "track": "beta"}));
        let err = plan(&a, &track, None).unwrap_err();
        assert!(err.message().contains("pass versionCodes"), "{err}");
        let a = args(json!({"action": "complete", "track": "beta", "versionCodes": ["21"]}));
        let (list, _) = plan(&a, &track, None).unwrap();
        assert_eq!(
            statuses(&list),
            [row("20", "draft", None), row("21", "completed", None)]
        );
        let a = args(json!({"action": "halt", "track": "beta", "versionCodes": ["20"]}));
        let err = plan(&a, &track, None).unwrap_err();
        assert!(err.message().contains("it is draft"), "{err}");
    }

    #[test]
    fn promote_copies_the_release() {
        let internal = json!({"track": "internal", "releases": [
            {"name": "1.3", "status": "completed", "versionCodes": ["13"],
             "releaseNotes": [{"language": "en-US", "text": "Shiny"}],
             "countryTargeting": {"countries": ["DE"]}}
        ]});
        let beta = json!({"track": "beta", "releases": [
            {"name": "1.1", "status": "completed", "versionCodes": ["11"]}
        ]});
        let a = args(json!({"action": "promote", "fromTrack": "internal", "track": "beta"}));
        let (list, changes) = plan(&a, &beta, Some(&internal)).unwrap();
        assert_eq!(statuses(&list), [row("13", "completed", None)]);
        assert_eq!(list[0]["releaseNotes"][0]["text"], "Shiny");
        assert!(list[0].get("countryTargeting").is_none());
        assert!(
            changes.iter().any(|c| c.contains("not copied")),
            "{changes:?}"
        );

        let staged = args(json!({
            "action": "promote", "fromTrack": "internal", "track": "beta", "userFraction": 0.2
        }));
        let (list, _) = plan(&staged, &beta, Some(&internal)).unwrap();
        assert_eq!(
            statuses(&list),
            [
                row("13", "inProgress", Some(0.2)),
                row("11", "completed", None)
            ]
        );

        let err = plan(&a, &production(), Some(&internal)).unwrap_err();
        assert!(err.message().contains("already rolls out"), "{err}");
        let err = parse_args(&json!({"action": "promote", "track": "beta"})).unwrap_err();
        assert!(err.message().contains("fromTrack"), "{err}");
        let err = parse_args(&json!({"action": "promote", "track": "beta", "fromTrack": "beta"}))
            .unwrap_err();
        assert!(err.message().contains("the same"), "{err}");
    }

    fn context(server: &MockServer, access: AccessLevel) -> Context {
        let files = Arc::new(DirFiles::new(&std::env::temp_dir()));
        testing::context(&server.uri(), access, files).unwrap()
    }

    async fn mount_ok(server: &MockServer, verb: &str, route: String, body: Value, times: u64) {
        Mock::given(method(verb))
            .and(path(route.clone()))
            .respond_with(ResponseTemplate::new(200).set_body_json(body))
            .expect(times)
            .named(route)
            .mount(server)
            .await;
    }

    /// Edit, трек production и его обновление с ожидаемым телом.
    async fn mount_flow(server: &MockServer, expected: Value, commits: u64, deletes: u64) {
        mount_ok(
            server,
            "POST",
            EDITS.into(),
            json!({"id": "e1", "expiryTimeSeconds": "4102444800"}),
            1,
        )
        .await;
        mount_ok(
            server,
            "GET",
            format!("{EDIT}/tracks/production"),
            production(),
            1,
        )
        .await;
        Mock::given(method("PUT"))
            .and(path(format!("{EDIT}/tracks/production")))
            .and(body_json(expected.clone()))
            .respond_with(ResponseTemplate::new(200).set_body_json(expected))
            .expect(1)
            .named("tracks.update")
            .mount(server)
            .await;
        mount_ok(
            server,
            "POST",
            format!("{EDIT}:validate"),
            json!({"id": "e1"}),
            1,
        )
        .await;
        mount_ok(
            server,
            "POST",
            format!("{EDIT}:commit"),
            json!({"id": "e1"}),
            commits,
        )
        .await;
        Mock::given(method("DELETE"))
            .and(path(EDIT))
            .respond_with(ResponseTemplate::new(204))
            .expect(deletes)
            .named("edits.delete")
            .mount(server)
            .await;
    }

    fn halted_body() -> Value {
        json!({"track": "production", "releases": [
            {"name": "1.2", "status": "halted", "versionCodes": ["12"], "userFraction": 0.1,
             "releaseNotes": [{"language": "en-US", "text": "New"}]},
            {"name": "1.1", "status": "completed", "versionCodes": ["11"]}
        ]})
    }

    #[tokio::test]
    async fn halt_commits_at_destructive_level() {
        let server = MockServer::start().await;
        mount_flow(&server, halted_body(), 1, 0).await;
        let ctx = context(&server, AccessLevel::Destructive);
        let out = release_manage(
            &ctx,
            json!({"packageName": "com.example.app", "action": "halt", "track": "production"}),
        )
        .await
        .unwrap();
        assert_eq!(out["committed"], true);
        assert_eq!(out["after"]["releases"][0]["status"], "halted");
        assert_eq!(out["before"]["releases"][0]["status"], "inProgress");
        assert_eq!(server.received_requests().await.unwrap().len(), 5);
    }

    #[tokio::test]
    async fn dry_run_validates_and_deletes_without_commit() {
        let server = MockServer::start().await;
        mount_flow(&server, halted_body(), 0, 1).await;
        let ctx = context(&server, AccessLevel::Destructive);
        let out = release_manage(
            &ctx,
            json!({
                "packageName": "com.example.app", "action": "halt", "track": "production",
                "dryRun": true
            }),
        )
        .await
        .unwrap();
        assert_eq!(out["dryRun"], true);
        assert_eq!(out["committed"], false);
        assert!(
            out["next_step"]
                .as_str()
                .unwrap()
                .contains("nothing changed")
        );
        assert_eq!(server.received_requests().await.unwrap().len(), 5);
    }

    #[tokio::test]
    async fn without_destructive_the_edit_stays_open() {
        let server = MockServer::start().await;
        let expected = json!({"track": "production", "releases": [
            {"name": "1.2", "status": "inProgress", "versionCodes": ["12"], "userFraction": 0.5,
             "releaseNotes": [{"language": "en-US", "text": "New"}]},
            {"name": "1.1", "status": "completed", "versionCodes": ["11"]}
        ]});
        mount_flow(&server, expected, 0, 0).await;
        let ctx = context(&server, AccessLevel::Write);
        let out = release_manage(
            &ctx,
            json!({
                "packageName": "com.example.app", "action": "rollout", "track": "production",
                "userFraction": 0.5
            }),
        )
        .await
        .unwrap();
        assert_eq!(out["committed"], false);
        assert_eq!(out["editId"], "e1");
        assert!(out["next_step"].as_str().unwrap().contains("commit_edit"));
    }

    #[tokio::test]
    async fn invalid_rollout_deletes_the_edit() {
        let server = MockServer::start().await;
        mount_ok(&server, "POST", EDITS.into(), json!({"id": "e1"}), 1).await;
        mount_ok(
            &server,
            "GET",
            format!("{EDIT}/tracks/production"),
            production(),
            1,
        )
        .await;
        Mock::given(method("DELETE"))
            .and(path(EDIT))
            .respond_with(ResponseTemplate::new(204))
            .expect(1)
            .mount(&server)
            .await;
        let ctx = context(&server, AccessLevel::Destructive);
        let err = release_manage(
            &ctx,
            json!({
                "packageName": "com.example.app", "action": "rollout", "track": "production",
                "userFraction": 0.05
            }),
        )
        .await
        .unwrap_err();
        assert!(err.message().contains("can only grow"), "{err}");
        assert!(err.message().contains("was deleted"), "{err}");
    }

    #[tokio::test]
    async fn read_only_server_is_refused() {
        let server = MockServer::start().await;
        let ctx = context(&server, AccessLevel::Read);
        let err = release_manage(
            &ctx,
            json!({"packageName": "com.example.app", "action": "halt", "track": "production"}),
        )
        .await
        .unwrap_err();
        assert!(err.message().contains("`write` access"), "{err}");
        assert!(server.received_requests().await.unwrap().is_empty());
    }
}
