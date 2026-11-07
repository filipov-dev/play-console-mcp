//! `release_status`: что сейчас выпущено на треках приложения, за один вызов.
//!
//! Фиксированное число запросов чтения (семь), две группы параллельно:
//!
//! 1. временный edit: `edits.insert` → `edits.tracks.list` → `edits.delete` (полное
//!    состояние треков есть только в edit; edit не коммитится и удаляется всегда);
//! 2. Android vitals: `crashrate.get` и `anrrate.get` (свежесть дневных данных), затем
//!    `crashrate.query` и `anrrate.query` за последний полный день с 7-дневным
//!    user-weighted средним user-perceived crash и ANR rate.
//!
//! Нет релизов или данных vitals — нормальное состояние (`[]` или `null` с пояснением в
//! `notes`), а не ошибка. Ошибка edit (нет доступа к приложению, неверный пакет) — ошибка
//! инструмента.

use play_console_api::AccessLevel;
use serde_json::{Value, json};

use super::reporting::{self, ANR, CRASH, MetricSet};
use super::tracks::{self, READ_EDIT_NOTE};
use super::{CompositeTool, Context, ToolError, ToolFuture};

/// Имя инструмента.
pub const NAME: &str = "release_status";

/// Инструменты, на которые ссылаются подсказки `next_steps`. Тест проверяет, что они есть.
pub const REFERENCED_TOOLS: &[&str] = &[
    "release_manage",
    "vitals_summary",
    "search_error_issues",
    "upload_edit_bundle",
    "update_edit_track",
    "commit_edit",
];

const DESCRIPTION: &str = "Release status of one app on Google Play in a single call (7 read \
requests): every track (production, beta, alpha, internal, closed testing and form factor \
tracks) with its releases — status (draft, inProgress, halted, completed), version codes, \
rollout fraction, target countries, release notes languages — plus what is rolling out right \
now, what is halted, drafts, the 7-day user-perceived crash and ANR rates from Android vitals \
compared with Google's bad behavior thresholds, and `next_steps` hints naming the tools to \
call next. Use it first when asked \"what is in the release\" or before changing a rollout \
with release_manage. Tracks without releases are listed in `tracksWithoutReleases`; vitals \
are null with a note when there is not enough data. Read-only: nothing is published. ";

/// Регистрация инструмента.
pub fn tools() -> Vec<CompositeTool> {
    vec![CompositeTool {
        name: NAME,
        toolset: "releases",
        access: AccessLevel::Read,
        description: description(),
        input_schema,
        uses_local_files: false,
        run,
    }]
}

fn description() -> &'static str {
    // Описание и предупреждение о временном edit — одной строкой на всё время работы.
    static TEXT: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    TEXT.get_or_init(|| format!("{DESCRIPTION}{READ_EDIT_NOTE}"))
        .as_str()
}

fn input_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "packageName": {
                "type": "string",
                "description": "Package name of the app, for example `com.example.app`."
            },
            "includeReleaseNotes": {
                "type": "boolean",
                "default": false,
                "description": "Include the full release notes texts instead of their languages."
            }
        },
        "required": ["packageName"],
        "additionalProperties": false
    })
}

fn run<'a>(ctx: &'a Context, args: Value) -> ToolFuture<'a> {
    Box::pin(release_status(ctx, args))
}

async fn release_status(ctx: &Context, args: Value) -> Result<Value, ToolError> {
    let package = tracks::package_name(&args)?;
    let notes = match args.get("includeReleaseNotes") {
        None | Some(Value::Null) => false,
        Some(Value::Bool(value)) => *value,
        Some(_) => return Err(ToolError::new("`includeReleaseNotes` must be a boolean")),
    };

    let (edit, crash, anr) = futures::join!(
        tracks::with_read_edit(ctx, &package, |edit| async move {
            tracks::list_tracks(ctx, &edit).await
        }),
        seven_day_rate(ctx, &package, &CRASH, "userPerceivedCrashRate"),
        seven_day_rate(ctx, &package, &ANR, "userPerceivedAnrRate"),
    );
    let edit = edit?;

    let mut all = edit.output;
    all.sort_by_key(|track| {
        tracks::track_rank(
            track
                .get("track")
                .and_then(Value::as_str)
                .unwrap_or_default(),
        )
    });
    let mut with_releases = Vec::new();
    let mut without_releases = Vec::new();
    for track in &all {
        let name = track
            .get("track")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let has_releases = track
            .get("releases")
            .and_then(Value::as_array)
            .is_some_and(|releases| !releases.is_empty());
        if has_releases {
            with_releases.push(track);
        } else {
            without_releases.push(name);
        }
    }

    let by_status = |wanted: &str| -> Vec<Value> {
        with_releases
            .iter()
            .flat_map(|track| {
                let name = track
                    .get("track")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                track
                    .get("releases")
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten()
                    .filter(move |release| tracks::status(release) == wanted)
                    .map(move |release| {
                        let mut entry = tracks::summarize_release(release, false);
                        if let Value::Object(map) = &mut entry {
                            map.remove("releaseNotesLanguages");
                            map.remove("status");
                            map.insert("track".into(), json!(name));
                        }
                        entry
                    })
            })
            .collect()
    };
    let rolling_out = by_status("inProgress");
    let halted = by_status("halted");
    let drafts = by_status("draft");

    let mut vitals_notes = Vec::new();
    let crash = crash.into_value(&mut vitals_notes);
    let anr = anr.into_value(&mut vitals_notes);
    let next_steps = next_steps(&with_releases, &rolling_out, &halted, &drafts, &crash, &anr);

    let mut result = json!({
        "packageName": package,
        "tracks": with_releases
            .iter()
            .map(|track| tracks::summarize_track(track, notes))
            .collect::<Vec<_>>(),
        "tracksWithoutReleases": without_releases,
        "rollingOut": rolling_out,
        "halted": halted,
        "drafts": drafts,
        "vitals": {
            "userPerceivedCrashRate7d": crash,
            "userPerceivedAnrRate7d": anr,
            "notes": vitals_notes,
        },
        "next_steps": next_steps,
    });
    if let (Some(warning), Value::Object(map)) = (edit.warning, &mut result) {
        map.insert("warning".into(), json!(warning));
    }
    Ok(result)
}

/// 7-дневная ставка или причина, почему её нет.
enum Rate {
    Value(Value),
    Missing(String),
}

impl Rate {
    fn into_value(self, notes: &mut Vec<String>) -> Value {
        match self {
            Self::Value(value) => value,
            Self::Missing(note) => {
                notes.push(note);
                Value::Null
            }
        }
    }
}

/// `{metric}7dUserWeighted` за последний полный день: свежесть, затем один запрос.
async fn seven_day_rate(ctx: &Context, package: &str, set: &MetricSet, metric: &str) -> Rate {
    let freshness = match reporting::daily_freshness(ctx, package, set).await {
        Ok(Some(freshness)) => freshness,
        Ok(None) => {
            return Rate::Missing(format!(
                "{metric}: Android vitals has no daily data for this app yet (new app or too \
                 few users)."
            ));
        }
        Err(err) => {
            return Rate::Missing(format!(
                "{metric}: not available ({})",
                reporting::error_note(err)
            ));
        }
    };
    let last_day = freshness.last_day();
    let weighted = format!("{metric}7dUserWeighted");
    let body = reporting::daily_query(&freshness, last_day, &[&weighted, "distinctUsers"], &[], 10);
    let rows = match reporting::query_rows(ctx, package, set, body).await {
        Ok(rows) => rows,
        Err(err) => {
            return Rate::Missing(format!(
                "{metric}: not available ({})",
                reporting::error_note(err)
            ));
        }
    };
    let Some(value) = rows
        .iter()
        .find_map(|row| reporting::metric_value(row, &weighted))
    else {
        return Rate::Missing(format!(
            "{metric}: no data for {} (too few users).",
            last_day.iso()
        ));
    };
    let threshold = reporting::threshold(metric).map(|t| t.overall_percent);
    let mut entry = reporting::rate_json(value, threshold);
    if let Value::Object(map) = &mut entry {
        map.insert(
            "period".into(),
            json!(format!(
                "7 days to {} ({}), complete days only",
                last_day.iso(),
                freshness.time_zone
            )),
        );
        if let Some(users) = rows
            .iter()
            .find_map(|row| reporting::metric_value(row, "distinctUsers"))
        {
            map.insert("distinctUsersLastDay".into(), json!(users));
        }
    }
    Rate::Value(entry)
}

fn field<'v>(value: &'v Value, key: &str) -> Option<&'v str> {
    value.get(key).and_then(Value::as_str)
}

fn codes(entry: &Value) -> String {
    let codes: Vec<String> = entry
        .get("versionCodes")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|code| code.as_str().map(str::to_owned))
        .collect();
    if codes.is_empty() {
        "(no version codes)".to_owned()
    } else {
        codes.join(", ")
    }
}

fn rollout(entry: &Value) -> String {
    entry
        .get("userFraction")
        .and_then(Value::as_f64)
        .map(tracks::percent)
        .unwrap_or_else(|| "an unknown share".to_owned())
}

/// Подсказки агенту. Ссылаться только на инструменты из [`REFERENCED_TOOLS`].
fn next_steps(
    tracks_with_releases: &[&Value],
    rolling_out: &[Value],
    halted: &[Value],
    drafts: &[Value],
    crash: &Value,
    anr: &Value,
) -> Vec<String> {
    let mut steps = Vec::new();
    let confirm = "it changes what users get, so preview it with dryRun first; committing \
                   needs --allow-destructive and the user's confirmation";

    if tracks_with_releases.is_empty() {
        steps.push(
            "No track has a release yet: upload a build with upload_edit_bundle inside an edit, \
             add it to a track with update_edit_track and publish with commit_edit."
                .to_owned(),
        );
        return steps;
    }

    let above = |rate: &Value| rate.get("aboveThreshold").and_then(Value::as_bool) == Some(true);
    for (rate, name) in [(crash, "crash"), (anr, "ANR")] {
        if above(rate) {
            let advice = if rolling_out.is_empty() {
                "find the top clusters with search_error_issues and ship a fix"
            } else {
                "consider halting the rollout (release_manage, action halt) and find the top \
                 clusters with search_error_issues"
            };
            steps.push(format!(
                "The 7-day user-perceived {name} rate is {}%, above Google's bad behavior \
                 threshold of {}% (Google applies it to the 28-day average): {advice}.",
                display(rate.get("percent")),
                display(rate.get("thresholdPercent")),
            ));
        }
    }

    for entry in rolling_out {
        let track = field(entry, "track").unwrap_or_default();
        steps.push(format!(
            "Track {track}: version codes {} are rolling out to {}. Check stability with \
             vitals_summary and search_error_issues, then widen it with release_manage \
             (action rollout, a larger userFraction), finish it (action complete) or stop it \
             (action halt); {confirm}.",
            codes(entry),
            rollout(entry),
        ));
    }
    for entry in halted {
        let track = field(entry, "track").unwrap_or_default();
        steps.push(format!(
            "Track {track}: version codes {} are halted. Ship a fixed build, or resume the \
             rollout with release_manage (action resume); {confirm}.",
            codes(entry),
        ));
    }
    for entry in drafts {
        let track = field(entry, "track").unwrap_or_default();
        steps.push(format!(
            "Track {track}: a draft release with version codes {} is not served to users. \
             Start a staged rollout with release_manage (action rollout with userFraction) or \
             release it to everyone (action complete); {confirm}.",
            codes(entry),
        ));
    }

    // Сборка на тестовом треке новее, чем в production: кандидат на продвижение.
    let max_code = |track: &Value, statuses: &[&str]| {
        track
            .get("releases")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter(|release| statuses.contains(&tracks::status(release)))
            .filter_map(tracks::max_version_code)
            .max()
    };
    let production = tracks_with_releases
        .iter()
        .find(|track| field(track, "track") == Some("production"))
        .and_then(|track| max_code(track, &["completed", "inProgress", "halted"]));
    let candidate = tracks_with_releases
        .iter()
        .filter(|track| {
            field(track, "track").is_some_and(|name| name != "production" && !name.contains(':'))
        })
        .filter_map(|track| Some((max_code(track, &["completed"])?, track)))
        .filter(|(code, _)| production.is_none_or(|prod| *code > prod))
        .max_by_key(|(code, _)| *code);
    if let Some((code, track)) = candidate {
        let from = field(track, "track").unwrap_or_default();
        steps.push(format!(
            "Version code {code} on {from} is newer than production: when testing is done, \
             promote it with release_manage (action promote, fromTrack {from}, track \
             production, optionally a userFraction for a staged rollout); {confirm}."
        ));
    }
    steps
}

fn display(value: Option<&Value>) -> String {
    match value {
        Some(Value::Number(n)) => n.to_string(),
        Some(Value::String(s)) => s.clone(),
        _ => "?".to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use play_console_api::spec;
    use serde_json::json;
    use wiremock::matchers::{body_partial_json, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use super::*;
    use crate::composite::testing::{self, DirFiles};

    const EDITS: &str = "/androidpublisher/v3/applications/com.example.app/edits";
    const EDIT: &str = "/androidpublisher/v3/applications/com.example.app/edits/e1";

    fn context(server: &MockServer) -> Context {
        let files = Arc::new(DirFiles::new(&std::env::temp_dir()));
        testing::context(&server.uri(), AccessLevel::Read, files).unwrap()
    }

    async fn mount(server: &MockServer, verb: &str, route: &str, body: Value, times: u64) {
        Mock::given(method(verb))
            .and(path(route))
            .respond_with(ResponseTemplate::new(200).set_body_json(body))
            .expect(times)
            .named(route.to_owned())
            .mount(server)
            .await;
    }

    async fn mount_edit(server: &MockServer, tracks: Value) {
        mount(server, "POST", EDITS, json!({"id": "e1"}), 1).await;
        mount(server, "GET", &format!("{EDIT}/tracks"), tracks, 1).await;
        Mock::given(method("DELETE"))
            .and(path(EDIT))
            .respond_with(ResponseTemplate::new(204))
            .expect(1)
            .named("edits.delete")
            .mount(server)
            .await;
        // Edit только читается: ни validate, ни commit.
        Mock::given(method("POST"))
            .and(path(format!("{EDIT}:commit")))
            .respond_with(ResponseTemplate::new(200))
            .expect(0)
            .mount(server)
            .await;
    }

    fn freshness() -> Value {
        json!({"freshnessInfo": {"freshnesses": [{
            "aggregationPeriod": "DAILY",
            "latestEndTime": {"year": 2026, "month": 11, "day": 6,
                "timeZone": {"id": "America/Los_Angeles"}}
        }]}})
    }

    async fn mount_vitals(server: &MockServer, crash: &str, anr: &str) {
        for (set, metric, value) in [
            (
                "crashRateMetricSet",
                "userPerceivedCrashRate7dUserWeighted",
                crash,
            ),
            (
                "anrRateMetricSet",
                "userPerceivedAnrRate7dUserWeighted",
                anr,
            ),
        ] {
            let route = format!("/v1beta1/apps/com.example.app/{set}");
            mount(server, "GET", &route, freshness(), 1).await;
            Mock::given(method("POST"))
                .and(path(format!("{route}:query")))
                .and(body_partial_json(json!({
                    "timelineSpec": {
                        "aggregationPeriod": "DAILY",
                        "startTime": {"year": 2026, "month": 11, "day": 5},
                        "endTime": {"year": 2026, "month": 11, "day": 6}
                    },
                    "metrics": [metric, "distinctUsers"]
                })))
                .respond_with(ResponseTemplate::new(200).set_body_json(json!({"rows": [{
                    "startTime": {"year": 2026, "month": 11, "day": 5},
                    "metrics": [
                        {"metric": metric, "decimalValue": {"value": value}},
                        {"metric": "distinctUsers", "decimalValue": {"value": "12000"}}
                    ]
                }]})))
                .expect(1)
                .named(format!("{set} query"))
                .mount(server)
                .await;
        }
    }

    fn sample_tracks() -> Value {
        json!({"tracks": [
            {"track": "internal", "releases": [
                {"name": "1.3", "status": "completed", "versionCodes": ["13"]}
            ]},
            {"track": "production", "releases": [
                {"name": "1.2", "status": "inProgress", "versionCodes": ["12"], "userFraction": 0.2,
                 "releaseNotes": [{"language": "en-US", "text": "Fixes"}]},
                {"name": "1.1", "status": "completed", "versionCodes": ["11"],
                 "countryTargeting": {"countries": ["DE", "FR"], "includeRestOfWorld": false}}
            ]},
            {"track": "alpha", "releases": []},
            {"track": "beta", "releases": [
                {"status": "halted", "versionCodes": ["10"], "userFraction": 0.5}
            ]}
        ]})
    }

    #[tokio::test]
    async fn summarizes_tracks_and_vitals_with_fixed_requests() {
        let server = MockServer::start().await;
        mount_edit(&server, sample_tracks()).await;
        mount_vitals(&server, "0.0150", "0.0020").await;
        let ctx = context(&server);

        let out = release_status(&ctx, json!({"packageName": "com.example.app"}))
            .await
            .unwrap();
        assert_eq!(server.received_requests().await.unwrap().len(), 7);

        let names: Vec<&str> = out["tracks"]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| t["track"].as_str().unwrap())
            .collect();
        assert_eq!(names, ["production", "beta", "internal"]);
        assert_eq!(out["tracksWithoutReleases"], json!(["alpha"]));
        assert_eq!(out["rollingOut"][0]["track"], "production");
        assert_eq!(out["rollingOut"][0]["rolloutPercent"], json!(20.0));
        assert_eq!(out["halted"][0]["track"], "beta");
        assert_eq!(out["drafts"], json!([]));
        let production = &out["tracks"][0]["releases"];
        assert_eq!(production[0]["releaseNotesLanguages"], json!(["en-US"]));
        assert_eq!(production[1]["countries"], json!(["DE", "FR"]));

        let crash = &out["vitals"]["userPerceivedCrashRate7d"];
        assert_eq!(crash["percent"], json!(1.5));
        assert_eq!(crash["thresholdPercent"], json!(1.09));
        assert_eq!(crash["aboveThreshold"], true);
        assert_eq!(
            out["vitals"]["userPerceivedAnrRate7d"]["aboveThreshold"],
            false
        );
        let steps = out["next_steps"].as_array().unwrap();
        let text = steps
            .iter()
            .map(|s| s.as_str().unwrap())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            text.contains("above Google's bad behavior threshold"),
            "{text}"
        );
        assert!(text.contains("action halt"), "{text}");
        assert!(text.contains("action resume"), "{text}");
        assert!(text.contains("fromTrack internal"), "{text}");
        assert_only_known_tools(&text);
    }

    #[tokio::test]
    async fn missing_releases_and_vitals_are_not_errors() {
        let server = MockServer::start().await;
        mount_edit(&server, json!({"tracks": [{"track": "production"}]})).await;
        for set in ["crashRateMetricSet", "anrRateMetricSet"] {
            mount(
                &server,
                "GET",
                &format!("/v1beta1/apps/com.example.app/{set}"),
                json!({"name": "x"}),
                1,
            )
            .await;
        }
        let ctx = context(&server);
        let out = release_status(&ctx, json!({"packageName": "com.example.app"}))
            .await
            .unwrap();
        assert_eq!(out["tracks"], json!([]));
        assert_eq!(out["tracksWithoutReleases"], json!(["production"]));
        assert!(out["vitals"]["userPerceivedCrashRate7d"].is_null());
        assert_eq!(out["vitals"]["notes"].as_array().unwrap().len(), 2);
        let text = out["next_steps"][0].as_str().unwrap();
        assert!(text.contains("upload_edit_bundle"), "{text}");
        assert_only_known_tools(text);
    }

    #[tokio::test]
    async fn vitals_errors_become_notes() {
        let server = MockServer::start().await;
        mount_edit(&server, sample_tracks()).await;
        Mock::given(method("GET"))
            .and(path("/v1beta1/apps/com.example.app/crashRateMetricSet"))
            .respond_with(ResponseTemplate::new(403).set_body_json(json!({
                "error": {"code": 403, "status": "PERMISSION_DENIED", "message": "no access"}
            })))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/v1beta1/apps/com.example.app/anrRateMetricSet"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({})))
            .mount(&server)
            .await;
        let ctx = context(&server);
        let out = release_status(&ctx, json!({"packageName": "com.example.app"}))
            .await
            .unwrap();
        assert!(out["vitals"]["userPerceivedCrashRate7d"].is_null());
        let note = out["vitals"]["notes"][0].as_str().unwrap();
        assert!(note.contains("no access"), "{note}");
    }

    #[tokio::test]
    async fn edit_errors_are_tool_errors() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path(EDITS))
            .respond_with(ResponseTemplate::new(404).set_body_json(json!({
                "error": {"code": 404, "status": "NOT_FOUND", "message": "Package not found"}
            })))
            .mount(&server)
            .await;
        let ctx = context(&server);
        let err = release_status(&ctx, json!({"packageName": "com.example.app"}))
            .await
            .unwrap_err();
        assert!(err.message().contains("Package not found"), "{err}");
        assert!(
            release_status(&ctx, json!({"packageName": "a/b"}))
                .await
                .is_err()
        );
    }

    /// Имена инструментов в подсказках: слова snake_case — только из `REFERENCED_TOOLS`.
    fn assert_only_known_tools(text: &str) {
        for word in text.split(|c: char| !(c.is_ascii_alphanumeric() || c == '_')) {
            if word.contains('_') && word.chars().all(|c| c.is_ascii_lowercase() || c == '_') {
                assert!(REFERENCED_TOOLS.contains(&word), "unknown tool `{word}`");
            }
        }
    }

    #[test]
    fn referenced_tools_exist() {
        let composite: Vec<&str> = crate::composite::all().iter().map(|t| t.name).collect();
        for name in REFERENCED_TOOLS {
            assert!(
                spec::find(name).is_some() || composite.contains(name),
                "{name} is not a tool"
            );
        }
    }
}
