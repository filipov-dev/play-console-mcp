//! Общее для сводок Android vitals (Play Developer Reporting API): наборы метрик, свежесть
//! данных, даты, запросы `…:query`, пороги плохого поведения Google.
//!
//! Свежесть. У каждого набора метрик `get` отдаёт `freshnessInfo.freshnesses[]`: для
//! периода агрегации `DAILY` поле `latestEndTime` — конец (исключительно) последнего
//! полностью посчитанного дня в часовом поясе набора (`America/Los_Angeles`). Запросы
//! строятся только до этой даты, поэтому незавершённый день не попадает в сводку и не
//! выглядит как падение метрики.
//!
//! Значения метрик (`google.type.Decimal`) API отдаёт строкой. Ставки сбоев и ANR — доли
//! пользователей (`0.0109` — это 1,09 %), хотя в описании discovery они названы
//! «percentage»; сводка отдаёт агенту и исходное значение, и проценты.

use play_console_api::executor::{ApiError, ApiRequest};
use serde_json::{Value, json};

use super::tracks::{RESPONSE_LIMIT, json_body};
use super::{Context, ToolError, endpoint};

/// Часовой пояс дневной агрегации Android vitals (единственный, который поддерживает
/// `DAILY`).
pub const DAILY_TIME_ZONE: &str = "America/Los_Angeles";

/// Набор метрик Reporting API.
#[derive(Debug, Clone, Copy)]
pub struct MetricSet {
    /// Ключ в ответе инструмента.
    pub key: &'static str,
    /// Имя ресурса после `apps/{package}/`.
    pub resource: &'static str,
    /// `operationId` получения набора (свежесть).
    pub get: &'static str,
    /// `operationId` запроса метрик.
    pub query: &'static str,
}

pub const CRASH: MetricSet = MetricSet {
    key: "crash",
    resource: "crashRateMetricSet",
    get: "playdeveloperreporting.vitals.crashrate.get",
    query: "playdeveloperreporting.vitals.crashrate.query",
};

pub const ANR: MetricSet = MetricSet {
    key: "anr",
    resource: "anrRateMetricSet",
    get: "playdeveloperreporting.vitals.anrrate.get",
    query: "playdeveloperreporting.vitals.anrrate.query",
};

pub const SLOW_START: MetricSet = MetricSet {
    key: "slowStart",
    resource: "slowStartRateMetricSet",
    get: "playdeveloperreporting.vitals.slowstartrate.get",
    query: "playdeveloperreporting.vitals.slowstartrate.query",
};

pub const SLOW_RENDERING: MetricSet = MetricSet {
    key: "slowRendering",
    resource: "slowRenderingRateMetricSet",
    get: "playdeveloperreporting.vitals.slowrenderingrate.get",
    query: "playdeveloperreporting.vitals.slowrenderingrate.query",
};

pub const EXCESSIVE_WAKEUPS: MetricSet = MetricSet {
    key: "excessiveWakeups",
    resource: "excessiveWakeupRateMetricSet",
    get: "playdeveloperreporting.vitals.excessivewakeuprate.get",
    query: "playdeveloperreporting.vitals.excessivewakeuprate.query",
};

pub const STUCK_WAKELOCKS: MetricSet = MetricSet {
    key: "stuckBackgroundWakelocks",
    resource: "stuckBackgroundWakelockRateMetricSet",
    get: "playdeveloperreporting.vitals.stuckbackgroundwakelockrate.get",
    query: "playdeveloperreporting.vitals.stuckbackgroundwakelockrate.query",
};

pub const LMK: MetricSet = MetricSet {
    key: "lmk",
    resource: "lmkRateMetricSet",
    get: "playdeveloperreporting.vitals.lmkrate.get",
    query: "playdeveloperreporting.vitals.lmkrate.query",
};

/// Порог плохого поведения Google для метрики (проценты пользователей).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Threshold {
    /// Метрика Reporting API, к которой относится порог.
    pub metric: &'static str,
    /// Средний по всем устройствам (overall).
    pub overall_percent: f64,
    /// На одну модель телефона.
    pub per_phone_model_percent: f64,
    /// На одну модель часов (Wear OS).
    pub per_watch_model_percent: f64,
}

/// Пороги плохого поведения (bad behavior thresholds) Android vitals.
///
/// Источник: developer.android.com/topic/performance/vitals, раздел «Core vitals and bad
/// behaviors», таблица «Stability & Battery Vitals» (проверено 2026-11-07):
/// user-perceived crash rate — 1.09 % в среднем, 8 % на модель телефона, 4 % на модель
/// часов; user-perceived ANR rate — 0.47 %, 8 %, 5 %. Google оценивает их по 28-дневному
/// среднему, поэтому сравнивать нужно `…28dUserWeighted`. В discovery-документе Reporting
/// API порогов нет.
///
/// Остальные пороги той же таблицы к метрикам Reporting API не относятся: «excessive
/// partial wake locks» (5 %) — другая метрика, чем `stuckBgWakelockRate` (wake lock в фоне
/// дольше часа), а у excessive wakeups, slow start, slow rendering и LMK порогов плохого
/// поведения нет.
pub const THRESHOLDS: [Threshold; 2] = [
    Threshold {
        metric: "userPerceivedCrashRate",
        overall_percent: 1.09,
        per_phone_model_percent: 8.0,
        per_watch_model_percent: 4.0,
    },
    Threshold {
        metric: "userPerceivedAnrRate",
        overall_percent: 0.47,
        per_phone_model_percent: 8.0,
        per_watch_model_percent: 5.0,
    },
];

/// Порог для метрики (по имени без суффикса `7dUserWeighted`/`28dUserWeighted`).
pub fn threshold(metric: &str) -> Option<&'static Threshold> {
    THRESHOLDS.iter().find(|t| t.metric == metric)
}

/// Календарная дата (пролептический григорианский календарь).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct Date {
    pub year: i64,
    pub month: u32,
    pub day: u32,
}

impl Date {
    /// Дни от 1970-01-01 (алгоритм `days_from_civil` Говарда Хиннанта).
    pub fn to_days(self) -> i64 {
        let year = if self.month <= 2 {
            self.year - 1
        } else {
            self.year
        };
        let era = year.div_euclid(400);
        let yoe = year - era * 400;
        let month = i64::from(self.month);
        let mp = (month + 9) % 12;
        let doy = (153 * mp + 2) / 5 + i64::from(self.day) - 1;
        let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
        era * 146_097 + doe - 719_468
    }

    /// Дата по числу дней от 1970-01-01 (`civil_from_days`).
    pub fn from_days(days: i64) -> Self {
        let z = days + 719_468;
        let era = z.div_euclid(146_097);
        let doe = z - era * 146_097;
        let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
        let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
        let mp = (5 * doy + 2) / 153;
        let day = doy - (153 * mp + 2) / 5 + 1;
        let month = if mp < 10 { mp + 3 } else { mp - 9 };
        let year = yoe + era * 400 + i64::from(month <= 2);
        Self {
            year,
            month: u32::try_from(month).unwrap_or(1),
            day: u32::try_from(day).unwrap_or(1),
        }
    }

    pub fn add_days(self, days: i64) -> Self {
        Self::from_days(self.to_days() + days)
    }

    /// `google.type.DateTime` (`year`, `month`, `day`); `None` — нет полной даты.
    pub fn from_datetime(value: &Value) -> Option<Self> {
        let part = |name: &str| value.get(name).and_then(Value::as_i64).filter(|n| *n > 0);
        Some(Self {
            year: part("year")?,
            month: u32::try_from(part("month")?).ok()?,
            day: u32::try_from(part("day")?).ok()?,
        })
    }

    /// `google.type.DateTime` начала дня в часовом поясе `time_zone`.
    pub fn to_datetime(self, time_zone: &str) -> Value {
        json!({
            "year": self.year,
            "month": self.month,
            "day": self.day,
            "timeZone": {"id": time_zone},
        })
    }

    /// `YYYY-MM-DD`.
    pub fn iso(self) -> String {
        format!("{:04}-{:02}-{:02}", self.year, self.month, self.day)
    }
}

/// Последний полностью посчитанный день данных набора.
#[derive(Debug, Clone, PartialEq)]
pub struct Freshness {
    /// Конец данных (исключительно): первый день, которого ещё нет.
    pub end: Date,
    /// Часовой пояс дат.
    pub time_zone: String,
}

impl Freshness {
    /// Последний день с данными.
    pub fn last_day(&self) -> Date {
        self.end.add_days(-1)
    }
}

/// Имя ресурса набора: `apps/{package}/{resource}`.
pub fn resource_name(package: &str, set: &MetricSet) -> String {
    format!("apps/{package}/{}", set.resource)
}

/// Свежесть дневных данных набора (`get`). `Ok(None)` — дневных данных нет (например,
/// у приложения мало пользователей).
pub async fn daily_freshness(
    ctx: &Context,
    package: &str,
    set: &MetricSet,
) -> Result<Option<Freshness>, ApiError> {
    let name = resource_name(package, set);
    let request = endpoint(set.get)
        .map_err(|err| ApiError::InvalidRequest(err.message))?
        .request(&[("name", name.as_str())])
        .map_err(|err| ApiError::InvalidRequest(err.message))?;
    let response = ctx.api.execute_with_limit(request, RESPONSE_LIMIT).await?;
    let body = json_body(response.body, set.resource)
        .map_err(|err| ApiError::InvalidRequest(err.message))?;
    Ok(parse_daily_freshness(&body))
}

/// `freshnessInfo.freshnesses[aggregationPeriod = DAILY].latestEndTime`.
pub fn parse_daily_freshness(body: &Value) -> Option<Freshness> {
    let entry = body
        .pointer("/freshnessInfo/freshnesses")
        .and_then(Value::as_array)?
        .iter()
        .find(|f| f.get("aggregationPeriod").and_then(Value::as_str) == Some("DAILY"))?;
    let end_time = entry.get("latestEndTime")?;
    Some(Freshness {
        end: Date::from_datetime(end_time)?,
        time_zone: end_time
            .pointer("/timeZone/id")
            .and_then(Value::as_str)
            .unwrap_or(DAILY_TIME_ZONE)
            .to_owned(),
    })
}

/// Тело `…:query` с дневной агрегацией за `[start, end)`.
pub fn daily_query(
    freshness: &Freshness,
    start: Date,
    metrics: &[&str],
    dimensions: &[&str],
    page_size: u32,
) -> Value {
    json!({
        "timelineSpec": {
            "aggregationPeriod": "DAILY",
            "startTime": start.to_datetime(&freshness.time_zone),
            "endTime": freshness.end.to_datetime(&freshness.time_zone),
        },
        "metrics": metrics,
        "dimensions": dimensions,
        "pageSize": page_size,
    })
}

/// Строки ответа `…:query` (одна страница: размер страницы задаёт вызывающий).
pub async fn query_rows(
    ctx: &Context,
    package: &str,
    set: &MetricSet,
    body: Value,
) -> Result<Vec<Value>, ApiError> {
    let name = resource_name(package, set);
    let request: ApiRequest = endpoint(set.query)
        .map_err(|err| ApiError::InvalidRequest(err.message))?
        .request(&[("name", name.as_str())])
        .map_err(|err| ApiError::InvalidRequest(err.message))?
        .with_json(body)
        // `…:query` — чтение через POST: повтор после 5xx безопасен.
        .idempotent(true);
    let response = ctx.api.execute_with_limit(request, RESPONSE_LIMIT).await?;
    let body = json_body(response.body, set.resource)
        .map_err(|err| ApiError::InvalidRequest(err.message))?;
    Ok(body
        .get("rows")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default())
}

/// Значение метрики строки (`metrics[].decimalValue.value`) числом.
pub fn metric_value(row: &Value, metric: &str) -> Option<f64> {
    row.get("metrics")
        .and_then(Value::as_array)?
        .iter()
        .find(|m| m.get("metric").and_then(Value::as_str) == Some(metric))?
        .pointer("/decimalValue/value")
        .and_then(Value::as_str)
        .and_then(|value| value.trim().parse::<f64>().ok())
}

/// Значение измерения строки (`dimensions[].stringValue` или `int64Value`).
pub fn dimension_value(row: &Value, dimension: &str) -> Option<String> {
    let entry = row
        .get("dimensions")
        .and_then(Value::as_array)?
        .iter()
        .find(|d| d.get("dimension").and_then(Value::as_str) == Some(dimension))?;
    entry
        .get("stringValue")
        .or_else(|| entry.get("int64Value"))
        .and_then(Value::as_str)
        .map(str::to_owned)
}

/// Подпись измерения (`valueLabel`), если есть.
pub fn dimension_label(row: &Value, dimension: &str) -> Option<String> {
    row.get("dimensions")
        .and_then(Value::as_array)?
        .iter()
        .find(|d| d.get("dimension").and_then(Value::as_str) == Some(dimension))?
        .get("valueLabel")
        .and_then(Value::as_str)
        .map(str::to_owned)
}

/// Дата строки (`startTime`).
pub fn row_date(row: &Value) -> Option<Date> {
    Date::from_datetime(row.get("startTime")?)
}

/// Доля → проценты, округлённые до 0.001.
pub fn to_percent(fraction: f64) -> f64 {
    (fraction * 100_000.0).round() / 1000.0
}

/// Ставка для ответа: проценты, сравнение с порогом (если он есть).
pub fn rate_json(fraction: f64, limit_percent: Option<f64>) -> Value {
    let percent = to_percent(fraction);
    match limit_percent {
        Some(limit) => json!({
            "percent": percent,
            "thresholdPercent": limit,
            "aboveThreshold": percent > limit,
        }),
        None => json!({"percent": percent}),
    }
}

/// Текст ошибки Reporting API для поля `note` (без секретов).
pub fn error_note(err: ApiError) -> String {
    ToolError::from(err).message
}

/// Нет ли у сервисного аккаунта доступа (403/401): тогда сводка vitals бессмысленна.
pub fn is_permission_error(err: &ApiError) -> bool {
    matches!(err.status(), Some(401 | 403))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dates_round_trip() {
        let date = Date {
            year: 2026,
            month: 3,
            day: 1,
        };
        assert_eq!(date.add_days(-1).iso(), "2026-02-28");
        assert_eq!(date.add_days(-28).iso(), "2026-02-01");
        assert_eq!(
            Date {
                year: 2024,
                month: 3,
                day: 1
            }
            .add_days(-1)
            .iso(),
            "2024-02-29"
        );
        assert_eq!(Date::from_days(0).iso(), "1970-01-01");
        assert_eq!(
            Date {
                year: 2027,
                month: 1,
                day: 1
            }
            .add_days(-1)
            .iso(),
            "2026-12-31"
        );
    }

    #[test]
    fn freshness_takes_the_daily_period() {
        let body = json!({"freshnessInfo": {"freshnesses": [
            {"aggregationPeriod": "HOURLY", "latestEndTime": {"year": 2026, "month": 11, "day": 7, "hours": 5}},
            {"aggregationPeriod": "DAILY", "latestEndTime": {"year": 2026, "month": 11, "day": 6,
                "timeZone": {"id": "America/Los_Angeles"}}}
        ]}});
        let freshness = parse_daily_freshness(&body).unwrap();
        assert_eq!(freshness.end.iso(), "2026-11-06");
        assert_eq!(freshness.last_day().iso(), "2026-11-05");
        assert_eq!(freshness.time_zone, "America/Los_Angeles");
        assert!(parse_daily_freshness(&json!({})).is_none());
    }

    #[test]
    fn metric_values_are_parsed() {
        let row = json!({
            "metrics": [{"metric": "crashRate", "decimalValue": {"value": "0.0123"}}],
            "dimensions": [{"dimension": "versionCode", "int64Value": "42"}],
            "startTime": {"year": 2026, "month": 11, "day": 5}
        });
        assert_eq!(metric_value(&row, "crashRate"), Some(0.0123));
        assert_eq!(metric_value(&row, "anrRate"), None);
        assert_eq!(dimension_value(&row, "versionCode").as_deref(), Some("42"));
        assert_eq!(row_date(&row).map(Date::iso).as_deref(), Some("2026-11-05"));
        assert_eq!(to_percent(0.0123), 1.23);
        assert_eq!(rate_json(0.0123, Some(1.09))["aboveThreshold"], true);
    }

    #[test]
    fn thresholds_match_google_documentation() {
        assert_eq!(
            threshold("userPerceivedCrashRate").unwrap().overall_percent,
            1.09
        );
        assert_eq!(
            threshold("userPerceivedAnrRate").unwrap().overall_percent,
            0.47
        );
        assert!(threshold("slowStartRate").is_none());
    }
}
