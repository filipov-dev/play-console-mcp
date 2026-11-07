//! `vitals_summary`: стабильность и производительность приложения по Android vitals за
//! один вызов.
//!
//! Для каждого набора метрик ([`VITALS`]): `get` (свежесть дневных данных), затем один
//! `…:query` с дневной агрегацией за последние 28 полных дней: дневная ставка,
//! 28-дневное user-weighted среднее (его Google сравнивает с порогами плохого поведения) и
//! `distinctUsers`. Из строк собирается сводка: последний день, 28 дней, худший день;
//! дневной ряд — только по просьбе (`includeTimeline`).
//!
//! Для сбоев и ANR дополнительно (по флагам): разбивка по `versionCode` (7- и 28-дневные
//! средние на последний день, сравнение последней версии с предыдущей) и по модели
//! устройства (сравнение с порогом на модель). Плюс топ кластеров ошибок
//! (`errorIssues:search`, сортировка по числу пользователей, без отчётов об ошибках) и
//! аномалии за 28 дней (`anomalies.list`).
//!
//! Нет данных (новое приложение, мало пользователей, метрика только для игр) — `available:
//! false` с пояснением, а не ошибка. Ошибка инструмента — только если у сервисного
//! аккаунта нет доступа ни к одному набору метрик.

use std::future::Future;
use std::pin::Pin;
use std::time::{SystemTime, UNIX_EPOCH};

use futures::StreamExt;
use play_console_api::AccessLevel;
use serde_json::{Map, Value, json};

use super::reporting::{
    self, ANR, CRASH, Date, EXCESSIVE_WAKEUPS, Freshness, LMK, MetricSet, SLOW_RENDERING,
    SLOW_START, STUCK_WAKELOCKS,
};
use super::tracks;
use super::{CompositeTool, Context, ToolError, ToolFuture, endpoint};

/// Имя инструмента.
pub const NAME: &str = "vitals_summary";

/// Период сводки в днях: Google оценивает пороги по 28-дневному среднему.
const PERIOD_DAYS: i64 = 28;

/// Сколько запросов Reporting API выполнять одновременно.
const CONCURRENCY: usize = 4;

const DEFAULT_TOP_ISSUES: u64 = 5;
const MAX_TOP_ISSUES: u64 = 20;
/// Сколько версий показывать в разбивке.
const VERSIONS_SHOWN: usize = 3;
/// Сколько моделей устройств показывать в разбивке.
const DEVICES_SHOWN: usize = 5;
/// Максимум строк одного запроса (лимит Reporting API — 10 000).
const PAGE_SIZE: u32 = 5000;

const ISSUES_SEARCH: &str = "playdeveloperreporting.vitals.errors.issues.search";
const ANOMALIES_LIST: &str = "playdeveloperreporting.anomalies.list";

/// Показатель сводки: набор метрик, ставки и обязательное измерение.
struct Vital {
    set: MetricSet,
    /// Ставки набора (метрики без суффиксов `7dUserWeighted`/`28dUserWeighted`).
    rates: &'static [&'static str],
    /// Измерение, без которого запрос не принимается (`startType` у slow start); сводка
    /// строится отдельно по каждому его значению.
    group_by: Option<&'static str>,
    /// Разбивка по версиям и устройствам доступна (core vitals: сбои и ANR).
    core: bool,
}

const VITALS: [Vital; 7] = [
    Vital {
        set: CRASH,
        rates: &["userPerceivedCrashRate", "crashRate"],
        group_by: None,
        core: true,
    },
    Vital {
        set: ANR,
        rates: &["userPerceivedAnrRate", "anrRate"],
        group_by: None,
        core: true,
    },
    Vital {
        set: SLOW_START,
        rates: &["slowStartRate"],
        group_by: Some("startType"),
        core: false,
    },
    Vital {
        set: SLOW_RENDERING,
        rates: &["slowRenderingRate20Fps", "slowRenderingRate30Fps"],
        group_by: None,
        core: false,
    },
    Vital {
        set: EXCESSIVE_WAKEUPS,
        rates: &["excessiveWakeupRate"],
        group_by: None,
        core: false,
    },
    Vital {
        set: STUCK_WAKELOCKS,
        rates: &["stuckBgWakelockRate"],
        group_by: None,
        core: false,
    },
    Vital {
        set: LMK,
        rates: &["userPerceivedLmkRate"],
        group_by: None,
        core: false,
    },
];

const DESCRIPTION: &str = "Android vitals summary of one app in a single call: user-perceived \
and overall crash and ANR rates, slow start (cold, warm, hot), slow rendering (games only), \
excessive wakeups, stuck background wake locks and user-perceived LMK rate — each for the last \
complete day and as the 28-day user-weighted average that Google compares with its bad \
behavior thresholds (user-perceived crash rate 1.09%, ANR rate 0.47%, 8% per phone model); \
with byVersion, the latest app versions compared with the previous one; with byDevice, the \
worst device models against the per-model threshold; the top crash and ANR clusters with \
their issue ids (no error reports); anomalies Google detected in the last 28 days; and \
`alerts` that sum up what needs attention. Only complete days are used, so a day still being \
processed does not look like a drop. Use it after a release or before widening a rollout; use \
search_error_reports with an issue id for the stack traces. Metrics without enough data are \
`available: false` with a note. Read-only.";

/// Регистрация инструмента.
pub fn tools() -> Vec<CompositeTool> {
    vec![CompositeTool {
        name: NAME,
        toolset: "vitals",
        access: AccessLevel::Read,
        description: DESCRIPTION,
        input_schema,
        uses_local_files: false,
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
            "byVersion": {
                "type": "boolean",
                "default": true,
                "description": "Crash and ANR rates of the latest app versions (version codes), \
                    with the latest compared to the previous one."
            },
            "byDevice": {
                "type": "boolean",
                "default": false,
                "description": "Crash and ANR rates of the worst device models, compared with \
                    Google's per-model bad behavior threshold."
            },
            "topIssues": {
                "type": "integer",
                "minimum": 0,
                "maximum": MAX_TOP_ISSUES,
                "default": DEFAULT_TOP_ISSUES,
                "description": "How many crash and ANR clusters (error issues) to list, by \
                    affected users; 0 skips them."
            },
            "includeTimeline": {
                "type": "boolean",
                "default": false,
                "description": "Add the daily values of the main rate of each metric for the \
                    28 days. Leave it off unless the user asks for the daily numbers."
            }
        },
        "required": ["packageName"],
        "additionalProperties": false
    })
}

fn run<'a>(ctx: &'a Context, args: Value) -> ToolFuture<'a> {
    Box::pin(vitals_summary(ctx, args))
}

/// Аргументы после проверки.
#[derive(Debug, Clone, Copy)]
struct Options {
    by_version: bool,
    by_device: bool,
    top_issues: u64,
    timeline: bool,
}

fn parse_options(args: &Value) -> Result<Options, ToolError> {
    let flag = |name: &str, default: bool| -> Result<bool, ToolError> {
        match args.get(name) {
            None | Some(Value::Null) => Ok(default),
            Some(Value::Bool(value)) => Ok(*value),
            Some(_) => Err(ToolError::new(format!("`{name}` must be a boolean"))),
        }
    };
    let top_issues = match args.get("topIssues") {
        None | Some(Value::Null) => DEFAULT_TOP_ISSUES,
        Some(value) => value
            .as_u64()
            .filter(|n| *n <= MAX_TOP_ISSUES)
            .ok_or_else(|| {
                ToolError::new(format!(
                    "`topIssues` must be an integer from 0 to {MAX_TOP_ISSUES}"
                ))
            })?,
    };
    Ok(Options {
        by_version: flag("byVersion", true)?,
        by_device: flag("byDevice", false)?,
        top_issues,
        timeline: flag("includeTimeline", false)?,
    })
}

/// Сводка одного показателя.
struct VitalOutcome {
    key: &'static str,
    value: Value,
    /// Нет доступа к набору (401/403): текст ошибки.
    denied: Option<String>,
    alerts: Vec<String>,
}

type VitalFuture<'a> = Pin<Box<dyn Future<Output = VitalOutcome> + Send + 'a>>;

async fn vitals_summary(ctx: &Context, args: Value) -> Result<Value, ToolError> {
    let package = tracks::package_name(&args)?;
    let options = parse_options(&args)?;

    let futures: Vec<VitalFuture<'_>> = VITALS
        .iter()
        .map(|vital| Box::pin(vital_summary(ctx, &package, vital, options)) as VitalFuture<'_>)
        .collect();
    let (outcomes, issues, anomalies) = futures::join!(
        futures::stream::iter(futures)
            .buffered(CONCURRENCY)
            .collect::<Vec<_>>(),
        top_issues(ctx, &package, options.top_issues),
        anomalies(ctx, &package),
    );

    if let Some(denied) = outcomes
        .iter()
        .map(|o| o.denied.as_deref())
        .collect::<Option<Vec<_>>>()
        .and_then(|all| all.first().map(|first| (*first).to_owned()))
    {
        return Err(ToolError::new(format!(
            "Android vitals of `{package}` are not available to this service account: \
             {denied}\n\nThe service account needs the \"View app information\" permission \
             for the app in Play Console (Users and permissions)."
        )));
    }

    let mut metrics = Map::new();
    let mut alerts = Vec::new();
    for outcome in outcomes {
        alerts.extend(outcome.alerts);
        metrics.insert(outcome.key.into(), outcome.value);
    }
    let mut result = Map::new();
    result.insert("packageName".into(), json!(package));
    result.insert("alerts".into(), json!(alerts));
    result.insert("metrics".into(), Value::Object(metrics));
    match issues {
        Some(Ok(list)) => {
            result.insert("topIssues".into(), json!(list));
        }
        Some(Err(note)) => {
            result.insert("topIssues".into(), Value::Null);
            result.insert("topIssuesNote".into(), json!(note));
        }
        None => {}
    }
    match anomalies {
        Ok(list) => {
            result.insert("anomalies".into(), json!(list));
        }
        Err(note) => {
            result.insert("anomalies".into(), Value::Null);
            result.insert("anomaliesNote".into(), json!(note));
        }
    }
    result.insert(
        "thresholdsSource".into(),
        json!(
            "Google's bad behavior thresholds for Android vitals (developer.android.com, \
             topic/performance/vitals): user-perceived crash rate 1.09% overall, 8% per phone \
             model, 4% per watch model; user-perceived ANR rate 0.47%, 8%, 5%; evaluated on \
             the 28-day average. Other metrics here have no bad behavior threshold."
        ),
    );
    Ok(Value::Object(result))
}

/// Сводка показателя: свежесть, дневной запрос за 28 дней, для core vitals — разбивки.
async fn vital_summary(
    ctx: &Context,
    package: &str,
    vital: &Vital,
    options: Options,
) -> VitalOutcome {
    let key = vital.set.key;
    let unavailable = |note: String, denied: Option<String>| VitalOutcome {
        key,
        value: json!({"available": false, "note": note}),
        denied,
        alerts: Vec::new(),
    };
    let freshness = match reporting::daily_freshness(ctx, package, &vital.set).await {
        Ok(Some(freshness)) => freshness,
        Ok(None) => {
            return unavailable(no_data_note(vital), None);
        }
        Err(err) => {
            let denied = reporting::is_permission_error(&err);
            let note = reporting::error_note(err);
            return unavailable(note.clone(), denied.then_some(note));
        }
    };
    let start = freshness.end.add_days(-PERIOD_DAYS);
    let mut metrics: Vec<String> = Vec::new();
    for rate in vital.rates {
        metrics.push((*rate).to_owned());
        metrics.push(format!("{rate}28dUserWeighted"));
    }
    metrics.push("distinctUsers".to_owned());
    let metric_refs: Vec<&str> = metrics.iter().map(String::as_str).collect();
    let dimensions: Vec<&str> = vital.group_by.into_iter().collect();
    let body = reporting::daily_query(&freshness, start, &metric_refs, &dimensions, PAGE_SIZE);
    let rows = match reporting::query_rows(ctx, package, &vital.set, body).await {
        Ok(rows) => rows,
        Err(err) => {
            let denied = reporting::is_permission_error(&err);
            let note = reporting::error_note(err);
            return unavailable(note.clone(), denied.then_some(note));
        }
    };
    if rows.is_empty() {
        return unavailable(no_data_note(vital), None);
    }

    let mut alerts = Vec::new();
    let mut value = Map::new();
    value.insert("available".into(), json!(true));
    value.insert(
        "period".into(),
        json!(format!(
            "{} to {} ({}), complete days only",
            start.iso(),
            freshness.last_day().iso(),
            freshness.time_zone
        )),
    );
    match vital.group_by {
        None => {
            fill_rates(&mut value, vital, &rows, options.timeline, &mut alerts);
        }
        Some(dimension) => {
            let mut groups: Vec<String> = rows
                .iter()
                .filter_map(|row| reporting::dimension_value(row, dimension))
                .collect();
            groups.sort();
            groups.dedup();
            let mut by_group = Map::new();
            for group in groups {
                let group_rows: Vec<Value> = rows
                    .iter()
                    .filter(|row| {
                        reporting::dimension_value(row, dimension).as_deref() == Some(&group)
                    })
                    .cloned()
                    .collect();
                let mut entry = Map::new();
                fill_rates(
                    &mut entry,
                    vital,
                    &group_rows,
                    options.timeline,
                    &mut alerts,
                );
                by_group.insert(group, Value::Object(entry));
            }
            value.insert(by_key(dimension), Value::Object(by_group));
        }
    }

    if vital.core {
        let rate = vital.rates[0];
        if options.by_version {
            let versions = by_version(ctx, package, vital, &freshness, rate, &mut alerts).await;
            value.insert("byVersion".into(), versions);
        }
        if options.by_device {
            let devices = by_device(ctx, package, vital, &freshness, rate, &mut alerts).await;
            value.insert("byDevice".into(), devices);
        }
    }
    VitalOutcome {
        key,
        value: Value::Object(value),
        denied: None,
        alerts,
    }
}

/// Ключ разбивки по измерению: `startType` → `byStartType`.
fn by_key(dimension: &str) -> String {
    let mut chars = dimension.chars();
    match chars.next() {
        Some(first) => format!("by{}{}", first.to_ascii_uppercase(), chars.as_str()),
        None => "by".to_owned(),
    }
}

fn no_data_note(vital: &Vital) -> String {
    if vital.set.key == SLOW_RENDERING.key {
        "No data: slow rendering is reported for games only, and only with enough users.".to_owned()
    } else {
        "No daily data yet: the app is new or has too few users for this metric.".to_owned()
    }
}

/// Сводка ставок по дневным строкам одной группы: последний день, 28 дней, худший день.
fn fill_rates(
    out: &mut Map<String, Value>,
    vital: &Vital,
    rows: &[Value],
    timeline: bool,
    alerts: &mut Vec<String>,
) {
    let mut rows: Vec<&Value> = rows.iter().collect();
    rows.sort_by_key(|row| reporting::row_date(row));
    let Some(last) = rows.last() else {
        return;
    };
    if let Some(date) = reporting::row_date(last) {
        out.insert("lastDay".into(), json!(date.iso()));
    }
    if let Some(users) = reporting::metric_value(last, "distinctUsers") {
        out.insert("distinctUsersLastDay".into(), json!(users));
    }
    for rate in vital.rates {
        let weighted = format!("{rate}28dUserWeighted");
        let average =
            reporting::metric_value(last, &weighted).or_else(|| weighted_mean(&rows, rate));
        let threshold = reporting::threshold(rate).map(|t| t.overall_percent);
        let mut entry = Map::new();
        if let Some(value) = reporting::metric_value(last, rate) {
            entry.insert("lastDayPercent".into(), json!(reporting::to_percent(value)));
        }
        if let Some(value) = average {
            entry.insert(
                "last28DaysPercent".into(),
                json!(reporting::to_percent(value)),
            );
        }
        let worst = rows
            .iter()
            .filter_map(|row| {
                Some((
                    reporting::metric_value(row, rate)?,
                    reporting::row_date(row)?,
                ))
            })
            .max_by(|a, b| a.0.total_cmp(&b.0));
        if let Some((value, date)) = worst {
            entry.insert(
                "worstDay".into(),
                json!({"date": date.iso(), "percent": reporting::to_percent(value)}),
            );
        }
        if let Some(limit) = threshold {
            entry.insert("thresholdPercent".into(), json!(limit));
            if let Some(value) = average {
                let percent = reporting::to_percent(value);
                let above = percent > limit;
                entry.insert("aboveThreshold".into(), json!(above));
                if above {
                    alerts.push(format!(
                        "{rate}: the 28-day average {percent}% is above Google's bad behavior \
                         threshold of {limit}%; Google Play may lower the app's visibility."
                    ));
                } else if percent > limit * 0.8 {
                    alerts.push(format!(
                        "{rate}: the 28-day average {percent}% is close to Google's bad \
                         behavior threshold of {limit}%."
                    ));
                }
            }
        }
        if timeline && Some(*rate) == vital.rates.first().copied() {
            let series: Vec<Value> = rows
                .iter()
                .filter_map(|row| {
                    Some(json!({
                        "date": reporting::row_date(row)?.iso(),
                        "percent": reporting::to_percent(reporting::metric_value(row, rate)?),
                        "distinctUsers": reporting::metric_value(row, "distinctUsers"),
                    }))
                })
                .collect();
            entry.insert("timeline".into(), json!(series));
        }
        if entry.is_empty() {
            continue;
        }
        out.insert(rate.to_string(), Value::Object(entry));
    }
}

/// Среднее дневных ставок, взвешенное по `distinctUsers` (если 28-дневной метрики нет).
fn weighted_mean(rows: &[&Value], rate: &str) -> Option<f64> {
    let (sum, users) = rows.iter().fold((0.0, 0.0), |(sum, users), row| {
        match (
            reporting::metric_value(row, rate),
            reporting::metric_value(row, "distinctUsers"),
        ) {
            (Some(value), Some(count)) if count > 0.0 => (sum + value * count, users + count),
            _ => (sum, users),
        }
    });
    (users > 0.0).then(|| sum / users)
}

/// Ставки последних версий на последний день (7- и 28-дневные средние) и сравнение
/// последней версии с предыдущей.
async fn by_version(
    ctx: &Context,
    package: &str,
    vital: &Vital,
    freshness: &Freshness,
    rate: &str,
    alerts: &mut Vec<String>,
) -> Value {
    let week = format!("{rate}7dUserWeighted");
    let month = format!("{rate}28dUserWeighted");
    let body = reporting::daily_query(
        freshness,
        freshness.last_day(),
        &[&week, &month, "distinctUsers"],
        &["versionCode"],
        PAGE_SIZE,
    );
    let rows = match reporting::query_rows(ctx, package, &vital.set, body).await {
        Ok(rows) => rows,
        Err(err) => return json!({"note": reporting::error_note(err)}),
    };
    let mut versions: Vec<(i64, &Value)> = rows
        .iter()
        .filter_map(|row| {
            let code = reporting::dimension_value(row, "versionCode")?
                .parse::<i64>()
                .ok()?;
            Some((code, row))
        })
        .collect();
    versions.sort_by_key(|(code, _)| std::cmp::Reverse(*code));
    let list: Vec<Value> = versions
        .iter()
        .take(VERSIONS_SHOWN)
        .map(|(code, row)| {
            json!({
                "versionCode": code.to_string(),
                "last7DaysPercent": reporting::metric_value(row, &week).map(reporting::to_percent),
                "last28DaysPercent": reporting::metric_value(row, &month).map(reporting::to_percent),
                "distinctUsersLastDay": reporting::metric_value(row, "distinctUsers"),
            })
        })
        .collect();
    let mut out = json!({"versions": list});
    if let [(latest, latest_row), (previous, previous_row), ..] = versions.as_slice()
        && let (Some(now), Some(before)) = (
            reporting::metric_value(latest_row, &week),
            reporting::metric_value(previous_row, &week),
        )
    {
        let delta = ((now - before) * 100_000.0).round() / 1000.0;
        if let Value::Object(map) = &mut out {
            map.insert(
                "latestVsPrevious".into(),
                json!({
                    "latest": latest.to_string(),
                    "previous": previous.to_string(),
                    "deltaPercentPoints7d": delta,
                }),
            );
        }
        // Заметный рост: в полтора раза и больше чем на 0.1 п. п.
        if now > before * 1.5 && delta > 0.1 {
            alerts.push(format!(
                "{rate}: version {latest} has {}% over 7 days against {}% for version \
                 {previous}.",
                reporting::to_percent(now),
                reporting::to_percent(before)
            ));
        }
    }
    out
}

/// Худшие модели устройств по 28-дневной ставке и сравнение с порогом на модель.
async fn by_device(
    ctx: &Context,
    package: &str,
    vital: &Vital,
    freshness: &Freshness,
    rate: &str,
    alerts: &mut Vec<String>,
) -> Value {
    let month = format!("{rate}28dUserWeighted");
    let body = reporting::daily_query(
        freshness,
        freshness.last_day(),
        &[&month, "distinctUsers"],
        &["deviceModel", "deviceType"],
        PAGE_SIZE,
    );
    let rows = match reporting::query_rows(ctx, package, &vital.set, body).await {
        Ok(rows) => rows,
        Err(err) => return json!({"note": reporting::error_note(err)}),
    };
    let threshold = reporting::threshold(rate);
    let mut devices: Vec<(f64, Value)> = rows
        .iter()
        .filter_map(|row| {
            let value = reporting::metric_value(row, &month)?;
            let model = reporting::dimension_value(row, "deviceModel")?;
            let device_type = reporting::dimension_value(row, "deviceType");
            // Порог на модель часов ниже, чем на модель телефона.
            let limit = threshold.map(|t| {
                if device_type
                    .as_deref()
                    .is_some_and(|d| d.contains("WATCH") || d.contains("WEAR"))
                {
                    t.per_watch_model_percent
                } else {
                    t.per_phone_model_percent
                }
            });
            let percent = reporting::to_percent(value);
            let mut entry = json!({
                "deviceModel": model,
                "label": reporting::dimension_label(row, "deviceModel"),
                "deviceType": device_type,
                "last28DaysPercent": percent,
                "distinctUsersLastDay": reporting::metric_value(row, "distinctUsers"),
            });
            if let (Some(limit), Value::Object(map)) = (limit, &mut entry) {
                map.insert("thresholdPercent".into(), json!(limit));
                map.insert("aboveThreshold".into(), json!(percent > limit));
            }
            Some((percent, entry))
        })
        .collect();
    let checked = devices.len();
    devices.sort_by(|a, b| b.0.total_cmp(&a.0));
    let above = devices
        .iter()
        .filter(|(_, d)| d.get("aboveThreshold").and_then(Value::as_bool) == Some(true))
        .count();
    if above > 0 {
        alerts.push(format!(
            "{rate}: {above} device model(s) are above Google's per-model bad behavior \
             threshold; Google Play may lower the app's visibility on them."
        ));
    }
    json!({
        "devicesChecked": checked,
        "devicesAboveThreshold": above,
        "worst": devices
            .into_iter()
            .take(DEVICES_SHOWN)
            .map(|(_, d)| d)
            .collect::<Vec<_>>(),
    })
}

/// Топ кластеров сбоев и ANR по числу пользователей. `None` — не запрашивали.
async fn top_issues(
    ctx: &Context,
    package: &str,
    limit: u64,
) -> Option<Result<Vec<Value>, String>> {
    if limit == 0 {
        return None;
    }
    let parent = format!("apps/{package}");
    let request =
        match endpoint(ISSUES_SEARCH).and_then(|e| e.request(&[("parent", parent.as_str())])) {
            Ok(request) => request
                .with_query("pageSize", limit.to_string())
                .with_query("orderBy", "distinctUsers desc")
                .with_query("filter", "errorIssueType = CRASH OR errorIssueType = ANR"),
            Err(err) => return Some(Err(err.message)),
        };
    let response = match ctx
        .api
        .execute_with_limit(request, tracks::RESPONSE_LIMIT)
        .await
    {
        Ok(response) => response,
        Err(err) => return Some(Err(reporting::error_note(err))),
    };
    let body = match tracks::json_body(response.body, "the error issues") {
        Ok(body) => body,
        Err(err) => return Some(Err(err.message)),
    };
    let issues = body
        .get("errorIssues")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .take(usize::try_from(limit).unwrap_or(usize::MAX))
        .map(|issue| {
            let name = issue
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let mut entry = Map::new();
            entry.insert(
                "issueId".into(),
                json!(name.rsplit('/').next().unwrap_or(name)),
            );
            entry.insert("name".into(), json!(name));
            for key in [
                "type",
                "cause",
                "location",
                "distinctUsers",
                "errorReportCount",
                "lastErrorReportTime",
            ] {
                if let Some(value) = issue.get(key).filter(|v| !v.is_null()) {
                    entry.insert(key.into(), value.clone());
                }
            }
            if let Some(percent) = issue.pointer("/distinctUsersPercent/value") {
                entry.insert("distinctUsersPercent".into(), percent.clone());
            }
            for (key, pointer) in [
                ("firstVersionCode", "/firstAppVersion/versionCode"),
                ("lastVersionCode", "/lastAppVersion/versionCode"),
            ] {
                if let Some(value) = issue.pointer(pointer) {
                    entry.insert(key.into(), value.clone());
                }
            }
            Value::Object(entry)
        })
        .collect();
    Some(Ok(issues))
}

/// Аномалии, активные в последние 28 дней.
async fn anomalies(ctx: &Context, package: &str) -> Result<Vec<Value>, String> {
    let today = Date::from_days(
        i64::try_from(
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |elapsed| elapsed.as_secs())
                / 86_400,
        )
        .unwrap_or_default(),
    );
    let since = today.add_days(-PERIOD_DAYS);
    let parent = format!("apps/{package}");
    let request = endpoint(ANOMALIES_LIST)
        .and_then(|e| e.request(&[("parent", parent.as_str())]))
        .map_err(|err| err.message)?
        .with_query("pageSize", "20")
        .with_query(
            "filter",
            format!("activeBetween(\"{}T00:00:00Z\", UNBOUNDED)", since.iso()),
        );
    let response = ctx
        .api
        .execute_with_limit(request, tracks::RESPONSE_LIMIT)
        .await
        .map_err(reporting::error_note)?;
    let body = tracks::json_body(response.body, "the anomalies").map_err(|e| e.message)?;
    Ok(body
        .get("anomalies")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .map(|anomaly| {
            let dimensions: Map<String, Value> = anomaly
                .get("dimensions")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(|d| {
                    let name = d.get("dimension")?.as_str()?;
                    let value = d
                        .get("valueLabel")
                        .or_else(|| d.get("stringValue"))
                        .or_else(|| d.get("int64Value"))?;
                    Some((name.to_owned(), value.clone()))
                })
                .collect();
            let date = |pointer: &str| {
                anomaly
                    .pointer(pointer)
                    .and_then(Date::from_datetime)
                    .map(Date::iso)
            };
            json!({
                "metricSet": anomaly
                    .get("metricSet")
                    .and_then(Value::as_str)
                    .and_then(|s| s.rsplit('/').next()),
                "metric": anomaly.pointer("/metric/metric"),
                "value": anomaly.pointer("/metric/decimalValue/value"),
                "dimensions": dimensions,
                "start": date("/timelineSpec/startTime"),
                "end": date("/timelineSpec/endTime"),
            })
        })
        .collect())
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use serde_json::json;
    use wiremock::matchers::{body_partial_json, method, path, query_param};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use super::*;
    use crate::composite::testing::{self, DirFiles};

    const APP: &str = "/v1beta1/apps/com.example.app";

    fn context(server: &MockServer) -> Context {
        let files = Arc::new(DirFiles::new(&std::env::temp_dir()));
        testing::context(&server.uri(), AccessLevel::Read, files).unwrap()
    }

    fn freshness() -> Value {
        json!({"freshnessInfo": {"freshnesses": [
            {"aggregationPeriod": "HOURLY", "latestEndTime": {"year": 2026, "month": 11, "day": 7, "hours": 3}},
            {"aggregationPeriod": "DAILY", "latestEndTime": {"year": 2026, "month": 11, "day": 6,
                "timeZone": {"id": "America/Los_Angeles"}}}
        ]}})
    }

    fn row(day: u32, metrics: &[(&str, &str)], dims: &[(&str, &str)]) -> Value {
        json!({
            "startTime": {"year": 2026, "month": 11, "day": day,
                "timeZone": {"id": "America/Los_Angeles"}},
            "metrics": metrics.iter().map(|(m, v)| json!({"metric": m, "decimalValue": {"value": v}})).collect::<Vec<_>>(),
            "dimensions": dims.iter().map(|(d, v)| json!({"dimension": d, "stringValue": v})).collect::<Vec<_>>(),
        })
    }

    async fn mount_get(server: &MockServer, set: &str, body: Value) {
        Mock::given(method("GET"))
            .and(path(format!("{APP}/{set}")))
            .respond_with(ResponseTemplate::new(200).set_body_json(body))
            .expect(1)
            .named(format!("{set} get"))
            .mount(server)
            .await;
    }

    async fn mount_query(server: &MockServer, set: &str, matcher: Value, rows: Vec<Value>) {
        Mock::given(method("POST"))
            .and(path(format!("{APP}/{set}:query")))
            .and(body_partial_json(matcher))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"rows": rows})))
            .expect(1)
            .named(format!("{set} query"))
            .mount(server)
            .await;
    }

    #[tokio::test]
    async fn summarizes_vitals_with_thresholds_versions_devices_and_issues() {
        let server = MockServer::start().await;
        // Сбои: 28-дневное среднее выше порога 1.09 %.
        mount_get(&server, "crashRateMetricSet", freshness()).await;
        mount_query(
            &server,
            "crashRateMetricSet",
            json!({
                "timelineSpec": {"aggregationPeriod": "DAILY",
                    "startTime": {"year": 2026, "month": 10, "day": 9},
                    "endTime": {"year": 2026, "month": 11, "day": 6}},
                "metrics": ["userPerceivedCrashRate", "userPerceivedCrashRate28dUserWeighted"],
                "dimensions": []
            }),
            vec![
                row(
                    4,
                    &[
                        ("userPerceivedCrashRate", "0.0300"),
                        ("userPerceivedCrashRate28dUserWeighted", "0.0110"),
                        ("crashRate", "0.04"),
                        ("distinctUsers", "900"),
                    ],
                    &[],
                ),
                row(
                    5,
                    &[
                        ("userPerceivedCrashRate", "0.0120"),
                        ("userPerceivedCrashRate28dUserWeighted", "0.0115"),
                        ("crashRate", "0.02"),
                        ("crashRate28dUserWeighted", "0.018"),
                        ("distinctUsers", "1000"),
                    ],
                    &[],
                ),
            ],
        )
        .await;
        mount_query(
            &server,
            "crashRateMetricSet",
            json!({"dimensions": ["versionCode"]}),
            vec![
                row(
                    5,
                    &[
                        ("userPerceivedCrashRate7dUserWeighted", "0.0200"),
                        ("distinctUsers", "600"),
                    ],
                    &[("versionCode", "12")],
                ),
                row(
                    5,
                    &[
                        ("userPerceivedCrashRate7dUserWeighted", "0.0050"),
                        ("distinctUsers", "400"),
                    ],
                    &[("versionCode", "11")],
                ),
                row(
                    5,
                    &[("userPerceivedCrashRate7dUserWeighted", "0.0040")],
                    &[("versionCode", "9")],
                ),
                row(
                    5,
                    &[("userPerceivedCrashRate7dUserWeighted", "0.0030")],
                    &[("versionCode", "10")],
                ),
            ],
        )
        .await;
        mount_query(
            &server,
            "crashRateMetricSet",
            json!({"dimensions": ["deviceModel", "deviceType"]}),
            vec![
                row(
                    5,
                    &[("userPerceivedCrashRate28dUserWeighted", "0.0900")],
                    &[("deviceModel", "acme/one"), ("deviceType", "PHONE")],
                ),
                row(
                    5,
                    &[("userPerceivedCrashRate28dUserWeighted", "0.0450")],
                    &[("deviceModel", "acme/watch"), ("deviceType", "WATCH")],
                ),
                row(
                    5,
                    &[("userPerceivedCrashRate28dUserWeighted", "0.0010")],
                    &[("deviceModel", "acme/two"), ("deviceType", "PHONE")],
                ),
            ],
        )
        .await;
        // ANR: ниже порога; разбивки пустые.
        mount_get(&server, "anrRateMetricSet", freshness()).await;
        mount_query(
            &server,
            "anrRateMetricSet",
            json!({"metrics": ["userPerceivedAnrRate"], "dimensions": []}),
            vec![row(
                5,
                &[
                    ("userPerceivedAnrRate", "0.0010"),
                    ("userPerceivedAnrRate28dUserWeighted", "0.0012"),
                    ("distinctUsers", "1000"),
                ],
                &[],
            )],
        )
        .await;
        mount_query(
            &server,
            "anrRateMetricSet",
            json!({"dimensions": ["versionCode"]}),
            vec![],
        )
        .await;
        mount_query(
            &server,
            "anrRateMetricSet",
            json!({"dimensions": ["deviceModel", "deviceType"]}),
            vec![],
        )
        .await;
        // Slow start — по типам запуска.
        mount_get(&server, "slowStartRateMetricSet", freshness()).await;
        mount_query(
            &server,
            "slowStartRateMetricSet",
            json!({"dimensions": ["startType"]}),
            vec![
                row(
                    5,
                    &[
                        ("slowStartRate", "0.05"),
                        ("slowStartRate28dUserWeighted", "0.04"),
                    ],
                    &[("startType", "COLD")],
                ),
                row(5, &[("slowStartRate", "0.01")], &[("startType", "WARM")]),
            ],
        )
        .await;
        // Slow rendering — нет дневных данных (не игра).
        mount_get(
            &server,
            "slowRenderingRateMetricSet",
            json!({"freshnessInfo": {"freshnesses": []}}),
        )
        .await;
        // Wakeups — пустой ответ запроса.
        mount_get(&server, "excessiveWakeupRateMetricSet", freshness()).await;
        mount_query(&server, "excessiveWakeupRateMetricSet", json!({}), vec![]).await;
        // Wake locks — ошибка сервера в запросе.
        mount_get(&server, "stuckBackgroundWakelockRateMetricSet", freshness()).await;
        Mock::given(method("POST"))
            .and(path(format!(
                "{APP}/stuckBackgroundWakelockRateMetricSet:query"
            )))
            .respond_with(ResponseTemplate::new(400).set_body_json(json!({
                "error": {"code": 400, "status": "INVALID_ARGUMENT", "message": "bad metric"}
            })))
            .mount(&server)
            .await;
        mount_get(&server, "lmkRateMetricSet", freshness()).await;
        mount_query(
            &server,
            "lmkRateMetricSet",
            json!({}),
            vec![row(
                5,
                &[("userPerceivedLmkRate", "0.002"), ("distinctUsers", "10")],
                &[],
            )],
        )
        .await;
        Mock::given(method("GET"))
            .and(path(format!("{APP}/errorIssues:search")))
            .and(query_param("orderBy", "distinctUsers desc"))
            .and(query_param("pageSize", "2"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(json!({"errorIssues": [{
                    "name": "apps/com.example.app/errorIssues/abc123",
                    "type": "CRASH",
                    "cause": "java.lang.NullPointerException",
                    "location": "com.example.Main.onCreate",
                    "distinctUsers": "42",
                    "distinctUsersPercent": {"value": "0.5"},
                    "errorReportCount": "100",
                    "issueUri": "https://play.google.com/console/x",
                    "sampleErrorReports": ["apps/com.example.app/errorReports/r1"],
                    "lastAppVersion": {"versionCode": "12"}
                }]})),
            )
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path(format!("{APP}/anomalies")))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(json!({"anomalies": [{
                    "name": "apps/com.example.app/anomalies/a1",
                    "metricSet": "apps/com.example.app/crashRateMetricSet",
                    "metric": {"metric": "crashRate", "decimalValue": {"value": "0.03"}},
                    "dimensions": [{"dimension": "versionCode", "int64Value": "12"}],
                    "timelineSpec": {"startTime": {"year": 2026, "month": 11, "day": 1},
                        "endTime": {"year": 2026, "month": 11, "day": 3}}
                }]})),
            )
            .expect(1)
            .mount(&server)
            .await;

        let ctx = context(&server);
        let out = vitals_summary(
            &ctx,
            json!({"packageName": "com.example.app", "byDevice": true, "topIssues": 2}),
        )
        .await
        .unwrap();

        let crash = &out["metrics"]["crash"];
        let up = &crash["userPerceivedCrashRate"];
        assert_eq!(up["last28DaysPercent"], json!(1.15));
        assert_eq!(up["lastDayPercent"], json!(1.2));
        assert_eq!(
            up["worstDay"],
            json!({"date": "2026-11-04", "percent": 3.0})
        );
        assert_eq!(up["thresholdPercent"], json!(1.09));
        assert_eq!(up["aboveThreshold"], true);
        assert!(up.get("timeline").is_none());
        assert_eq!(crash["crashRate"]["last28DaysPercent"], json!(1.8));
        assert!(crash["crashRate"].get("thresholdPercent").is_none());
        assert_eq!(crash["lastDay"], "2026-11-05");
        assert_eq!(crash["byVersion"]["versions"][0]["versionCode"], "12");
        assert_eq!(crash["byVersion"]["versions"].as_array().unwrap().len(), 3);
        assert_eq!(crash["byVersion"]["latestVsPrevious"]["previous"], "11");
        assert_eq!(
            crash["byVersion"]["latestVsPrevious"]["deltaPercentPoints7d"],
            json!(1.5)
        );
        assert_eq!(crash["byDevice"]["devicesAboveThreshold"], 2);
        assert_eq!(crash["byDevice"]["worst"][0]["deviceModel"], "acme/one");
        assert_eq!(
            crash["byDevice"]["worst"][1]["thresholdPercent"],
            json!(4.0)
        );

        let anr = &out["metrics"]["anr"]["userPerceivedAnrRate"];
        assert_eq!(anr["aboveThreshold"], false);
        assert_eq!(out["metrics"]["anr"]["byVersion"]["versions"], json!([]));

        let cold = &out["metrics"]["slowStart"]["byStartType"]["COLD"]["slowStartRate"];
        assert_eq!(cold["last28DaysPercent"], json!(4.0));
        assert!(out["metrics"]["slowStart"]["byStartType"]["WARM"].is_object());
        assert_eq!(out["metrics"]["slowRendering"]["available"], false);
        assert!(
            out["metrics"]["slowRendering"]["note"]
                .as_str()
                .unwrap()
                .contains("games")
        );
        assert_eq!(out["metrics"]["excessiveWakeups"]["available"], false);
        let wakelocks = &out["metrics"]["stuckBackgroundWakelocks"];
        assert_eq!(wakelocks["available"], false);
        assert!(wakelocks["note"].as_str().unwrap().contains("bad metric"));
        // Без 28-дневной метрики — среднее по дням, взвешенное по пользователям.
        assert_eq!(
            out["metrics"]["lmk"]["userPerceivedLmkRate"]["last28DaysPercent"],
            json!(0.2)
        );

        let issue = &out["topIssues"][0];
        assert_eq!(issue["issueId"], "abc123");
        assert_eq!(issue["distinctUsersPercent"], "0.5");
        assert_eq!(issue["lastVersionCode"], "12");
        assert!(issue.get("issueUri").is_none());
        assert!(issue.get("sampleErrorReports").is_none());
        assert_eq!(out["anomalies"][0]["metricSet"], "crashRateMetricSet");
        assert_eq!(out["anomalies"][0]["dimensions"]["versionCode"], "12");
        assert_eq!(out["anomalies"][0]["start"], "2026-11-01");

        let alerts = out["alerts"].to_string();
        assert!(
            alerts.contains("above Google's bad behavior threshold"),
            "{alerts}"
        );
        assert!(alerts.contains("version 12"), "{alerts}");
        assert!(alerts.contains("2 device model(s)"), "{alerts}");
    }

    #[tokio::test]
    async fn timeline_is_returned_only_on_request() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(200).set_body_json(freshness()))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"rows": [
                row(4, &[("userPerceivedCrashRate", "0.01"), ("distinctUsers", "10")], &[]),
                row(5, &[("userPerceivedCrashRate", "0.02"), ("distinctUsers", "30")], &[]),
            ]})))
            .mount(&server)
            .await;
        let ctx = context(&server);
        let out = vitals_summary(
            &ctx,
            json!({"packageName": "com.example.app", "includeTimeline": true, "byVersion": false,
                "topIssues": 0}),
        )
        .await
        .unwrap();
        let up = &out["metrics"]["crash"]["userPerceivedCrashRate"];
        assert_eq!(up["timeline"].as_array().unwrap().len(), 2);
        assert_eq!(up["last28DaysPercent"], json!(1.75));
        assert!(out.get("topIssues").is_none());
        assert!(out["metrics"]["crash"].get("byVersion").is_none());
        // 7 get + 7 query + anomalies.
        assert_eq!(server.received_requests().await.unwrap().len(), 15);
    }

    #[tokio::test]
    async fn no_access_is_a_tool_error() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(403).set_body_json(json!({
                "error": {"code": 403, "status": "PERMISSION_DENIED", "message": "caller lacks access"}
            })))
            .mount(&server)
            .await;
        let ctx = context(&server);
        let err = vitals_summary(&ctx, json!({"packageName": "com.example.app"}))
            .await
            .unwrap_err();
        assert!(err.message().contains("caller lacks access"), "{err}");
        assert!(err.message().contains("View app information"), "{err}");
    }

    #[tokio::test]
    async fn no_data_is_not_an_error() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({})))
            .mount(&server)
            .await;
        let ctx = context(&server);
        let out = vitals_summary(&ctx, json!({"packageName": "com.example.app"}))
            .await
            .unwrap();
        assert_eq!(out["metrics"]["crash"]["available"], false);
        assert_eq!(out["alerts"], json!([]));
        assert_eq!(out["topIssues"], json!([]));
    }

    #[test]
    fn options_are_checked() {
        assert!(parse_options(&json!({"topIssues": 21})).is_err());
        assert!(parse_options(&json!({"byDevice": "yes"})).is_err());
        let options = parse_options(&json!({})).unwrap();
        assert!(options.by_version && !options.by_device && !options.timeline);
        assert_eq!(options.top_issues, DEFAULT_TOP_ISSUES);
    }
}
