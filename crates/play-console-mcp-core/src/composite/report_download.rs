//! Составной инструмент `report_download`: ежемесячные отчёты Play Console из облачного
//! хранилища.
//!
//! Доходы, продажи, статистика установок, оценок и сбоев, отзывы старше недели и другие
//! отчёты Google кладёт файлами в бакет облачного хранилища кабинета
//! (`pubsite_prod_rev_…`). Discovery-документа хранилища в снимках нет: инструмент
//! обращается к JSON API хранилища напрямую через исполнитель (сервис
//! [`executor::STORAGE`], хост `storage.googleapis.com` из встроенной таблицы хостов), тем
//! же access token сервисного аккаунта с областью `devstorage.read_only`:
//!
//! - список объектов: `GET /storage/v1/b/{bucket}/o?prefix=…` (режим `list`);
//! - метаданные объекта: `GET /storage/v1/b/{bucket}/o/{object}`;
//! - содержимое: тот же путь с `alt=media`, потоково во временный файл
//!   ([`play_console_api::ApiClient::download_to_file`]).
//!
//! Разрешён только один бакет: из профиля (`auth login --reports-bucket`), иначе из
//! аргумента `bucket`, и только с именем `pubsite_prod_…`. Имя объекта кодируется как один
//! сегмент пути (`/` → `%2F`) и должно лежать под одним из известных каталогов отчётов.
//!
//! В ответ не попадают ни содержимое отчёта, ни ссылки (`mediaLink`, `selfLink`): только
//! имена объектов, размеры, путь файла и короткая сводка.

use std::path::PathBuf;
use std::sync::LazyLock;
use std::time::{SystemTime, UNIX_EPOCH};

use play_console_api::AccessLevel;
use play_console_api::executor::{
    ApiError, ApiRequest, HttpMethod, ResponseBody, STORAGE, persist_new_file, render_path,
    temp_path,
};
use regex::Regex;
use serde_json::{Map, Value, json};

use super::common::{bool_arg, new_file, optional_str, package_name};
use super::{CompositeTool, Context, ToolError, ToolFuture, ToolResult};

mod convert;
#[cfg(test)]
mod tests;

/// Имя инструмента.
pub const NAME: &str = "report_download";

/// Пути JSON API облачного хранилища (снимка discovery для него нет).
const LIST_PATH: &str = "/storage/v1/b/{bucket}/o";
const OBJECT_PATH: &str = "/storage/v1/b/{bucket}/o/{object}";
/// Поля списка и метаданных: без `mediaLink`/`selfLink`.
const LIST_FIELDS: &str = "items(name,size,updated,contentType),nextPageToken";
const OBJECT_FIELDS: &str = "name,size,updated,contentType";
/// Префикс бакетов отчётов Play Console.
const BUCKET_PREFIX: &str = "pubsite_prod_";

/// Сколько объектов просматривать за вызов, не больше.
const MAX_SCANNED: usize = 10_000;
/// Сколько объектов возвращать в режиме `list` по умолчанию и не больше.
const DEFAULT_LIST: usize = 100;
const MAX_LIST: usize = 1000;
/// Предел скачиваемого объекта.
const MAX_OBJECT_BYTES: u64 = 2 * 1024 * 1024 * 1024;

/// Как устроено имя файла отчёта после каталога и начала имени.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Layout {
    /// `<package>_<YYYYMM>_<dimension>.csv` (статистика).
    PackageMonthDimension,
    /// `<package>_<product>_<YYYYMM>_<dimension>.csv` (подписки).
    PackageProductMonthDimension,
    /// `<package>_<YYYYMM>.csv` (отзывы).
    PackageMonth,
    /// `<YYYYMM>…​.zip` (финансовые отчёты по всему кабинету).
    Month,
    /// `<package>.csv` (ответы опроса об отмене подписки).
    Package,
}

/// Вид отчёта.
#[derive(Debug)]
struct Kind {
    name: &'static str,
    /// Каталог в бакете.
    dir: &'static str,
    /// Начало имени файла.
    stem: &'static str,
    layout: Layout,
    dimensions: &'static [&'static str],
    default_dimension: Option<&'static str>,
    /// Нужен доступ к финансовым данным.
    financial: bool,
}

const STATS_DIMENSIONS: &[&str] = &[
    "overview",
    "app_version",
    "carrier",
    "country",
    "device",
    "language",
    "os_version",
];
const CRASH_DIMENSIONS: &[&str] = &["overview", "app_version", "device", "os_version"];
const ACQUISITION_DIMENSIONS: &[&str] = &[
    "channel",
    "country",
    "play_country",
    "play_search",
    "utm_tagged",
];

/// Виды отчётов — по документации Play Console о выгрузке отчётов в облачное хранилище.
const KINDS: &[Kind] = &[
    Kind {
        name: "earnings",
        dir: "earnings/",
        stem: "earnings_",
        layout: Layout::Month,
        dimensions: &[],
        default_dimension: None,
        financial: true,
    },
    Kind {
        name: "sales",
        dir: "sales/",
        stem: "salesreport_",
        layout: Layout::Month,
        dimensions: &[],
        default_dimension: None,
        financial: true,
    },
    Kind {
        name: "invoice_billing",
        dir: "invoice_billing_reports/",
        stem: "invoice_billing_report_",
        layout: Layout::Month,
        dimensions: &[],
        default_dimension: None,
        financial: true,
    },
    Kind {
        name: "play_balance_krw",
        dir: "play_balance_krw/",
        stem: "play_balance_krw_",
        layout: Layout::Month,
        dimensions: &[],
        default_dimension: None,
        financial: true,
    },
    Kind {
        name: "installs",
        dir: "stats/installs/",
        stem: "installs_",
        layout: Layout::PackageMonthDimension,
        dimensions: STATS_DIMENSIONS,
        default_dimension: Some("overview"),
        financial: false,
    },
    Kind {
        name: "ratings",
        dir: "stats/ratings/",
        stem: "ratings_",
        layout: Layout::PackageMonthDimension,
        dimensions: STATS_DIMENSIONS,
        default_dimension: Some("overview"),
        financial: false,
    },
    Kind {
        name: "crashes",
        dir: "stats/crashes/",
        stem: "crashes_",
        layout: Layout::PackageMonthDimension,
        dimensions: CRASH_DIMENSIONS,
        default_dimension: Some("overview"),
        financial: false,
    },
    Kind {
        name: "store_performance",
        dir: "stats/store_performance/",
        stem: "store_performance_",
        layout: Layout::PackageMonthDimension,
        dimensions: &["country", "traffic_source"],
        default_dimension: Some("country"),
        financial: false,
    },
    Kind {
        name: "subscriptions",
        dir: "financial-stats/subscriptions/",
        stem: "subscriptions_",
        layout: Layout::PackageProductMonthDimension,
        dimensions: &["country"],
        default_dimension: Some("country"),
        financial: true,
    },
    Kind {
        name: "reviews",
        dir: "reviews/",
        stem: "reviews_",
        layout: Layout::PackageMonth,
        dimensions: &[],
        default_dimension: None,
        financial: false,
    },
    Kind {
        name: "subscription_cancellations",
        dir: "subscriptions/cancellations/",
        stem: "freeform_",
        layout: Layout::Package,
        dimensions: &[],
        default_dimension: None,
        financial: true,
    },
    Kind {
        name: "retained_installers",
        dir: "acquisition/retained_installers/",
        stem: "retained_installers_",
        layout: Layout::PackageMonthDimension,
        dimensions: ACQUISITION_DIMENSIONS,
        default_dimension: Some("channel"),
        financial: false,
    },
    Kind {
        name: "buyers_7d",
        dir: "acquisition/buyers_7d/",
        stem: "buyers_7d_",
        layout: Layout::PackageMonthDimension,
        dimensions: ACQUISITION_DIMENSIONS,
        default_dimension: Some("channel"),
        financial: true,
    },
];

const DESCRIPTION: &str = "List or download monthly Google Play Console reports from the \
developer account's Cloud Storage bucket (pubsite_prod_rev_...), the same files as Play \
Console > Download reports. Use it for data the Developer API does not return: earnings, \
estimated sales, installs, ratings and crash statistics, store performance, subscription \
statistics and reviews older than a week. Kinds (bucket folder, file name): \
earnings (earnings/earnings_YYYYMM_*.zip, all apps of the account), sales (estimated sales, \
sales/salesreport_YYYYMM.zip), invoice_billing (invoice_billing_reports/), play_balance_krw \
(Korean Play balance funded), installs / ratings / crashes (stats/<kind>/<kind>_<package>_YYYYMM_<dimension>.csv; \
dimension overview (default), app_version, device, os_version, and for installs and ratings \
also carrier, country, language), store_performance (stats/store_performance/, dimension \
country (default) or traffic_source), subscriptions (financial-stats/subscriptions/, per \
subscription product_id, dimension country), reviews (reviews/reviews_<package>_YYYYMM.csv), \
subscription_cancellations (subscriptions/cancellations/freeform_<package>.csv, cancellation \
survey answers), retained_installers and buyers_7d (legacy acquisition/ reports, no longer \
updated). Statistics and reviews are per package; financial reports cover the whole account. \
Files appear monthly, a few days after the data (earnings by about the 5th of the next month); \
statistics of the current month are updated as data arrives. mode=list (default when no \
save_to) shows which files exist, filtered by kind, package_name, month (YYYY-MM) and \
dimension; nothing is downloaded. mode=download saves one report into a new local file \
save_to (required; existing files are not overwritten) and returns rows, columns, size and a \
summary (date range, totals and totals by currency, number of countries and products) instead \
of the content: choose the file by kind + month (+ package_name, dimension, product_id) or by \
its exact object name from mode=list. zip archives are unpacked (unzip, default true; CSV files \
of one archive are joined under one header) and UTF-16 CSV files are converted to UTF-8 \
(to_utf8, default true). Read the saved file locally instead of asking for its content. The \
bucket comes from the profile (play-console-mcp auth login --reports-bucket); pass bucket only \
if the profile has none. The service account needs the Play Console account permissions View \
app information and download bulk reports, and View financial data for financial kinds. \
Download links are never returned.";

/// Описание инструмента для реестра составных инструментов.
pub fn tools() -> Vec<CompositeTool> {
    vec![CompositeTool {
        name: NAME,
        toolset: "reports",
        access: AccessLevel::Read,
        description: DESCRIPTION,
        input_schema,
        uses_local_files: true,
        run,
    }]
}

fn input_schema() -> Value {
    let kinds: Vec<&str> = KINDS.iter().map(|k| k.name).collect();
    json!({
        "type": "object",
        "additionalProperties": false,
        "properties": {
            "mode": {
                "type": "string",
                "enum": ["list", "download"],
                "description": "list: show the report files that exist (no download). download: save one report to save_to. Default: download if save_to is given, otherwise list."
            },
            "kind": {
                "type": "string",
                "enum": kinds,
                "description": "Report kind. Required for download unless object is given; optional filter for list."
            },
            "package_name": {
                "type": "string",
                "description": "Application id, for example com.example.app. Required to download per-app kinds (statistics, reviews, subscriptions, subscription_cancellations); a filter for list."
            },
            "month": {
                "type": "string",
                "description": "Report month, YYYY-MM (or YYYYMM). Required to download monthly kinds; a filter for list."
            },
            "dimension": {
                "type": "string",
                "description": "Statistics breakdown: overview, app_version, carrier, country, device, language, os_version (installs, ratings, crashes), country or traffic_source (store_performance), country (subscriptions), channel, country, play_country, play_search, utm_tagged (legacy acquisition). Default: overview, country or channel."
            },
            "product_id": {
                "type": "string",
                "description": "kind=subscriptions: subscription product id. Without it, the only matching file is used."
            },
            "object": {
                "type": "string",
                "description": "Exact object name from mode=list, for example stats/installs/installs_com.example.app_202610_overview.csv; replaces kind, month, package_name, dimension and product_id."
            },
            "bucket": {
                "type": "string",
                "description": "Reports bucket (pubsite_prod_rev_..., or gs://pubsite_prod_rev_...) when the profile has none. If the profile has a bucket, only that bucket is allowed."
            },
            "save_to": {
                "type": "string",
                "description": "download: path of the new local file, for example reports/installs-2026-10.csv. The file must not exist."
            },
            "unzip": {
                "type": "boolean",
                "default": true,
                "description": "download: unpack zip reports (earnings, sales, invoices) into one CSV. false keeps the zip as is."
            },
            "to_utf8": {
                "type": "boolean",
                "default": true,
                "description": "download: convert UTF-16 CSV files (statistics, reviews) to UTF-8. false keeps the original bytes (no row summary then)."
            },
            "max_results": {
                "type": "integer",
                "minimum": 1,
                "maximum": MAX_LIST,
                "description": "list: maximum number of files to return. Default: 100."
            }
        }
    })
}

fn run<'a>(ctx: &'a Context, args: Value) -> ToolFuture<'a> {
    Box::pin(execute(ctx, args))
}

async fn execute(ctx: &Context, args: Value) -> ToolResult {
    if !args.is_object() {
        return Err(ToolError::new("arguments must be a JSON object"));
    }
    let mode = match optional_str(&args, "mode")? {
        Some("list") => "list",
        Some("download") => "download",
        Some(other) => {
            return Err(ToolError::new(format!(
                "unknown mode `{other}`: use list or download"
            )));
        }
        None if optional_str(&args, "save_to")?.is_some() => "download",
        None => "list",
    };
    let bucket = bucket(ctx, &args)?;
    if mode == "list" {
        list(ctx, &args, &bucket).await
    } else {
        download(ctx, &args, &bucket).await
    }
}

// ---------------------------------------------------------------------------------------
// Аргументы
// ---------------------------------------------------------------------------------------

/// Бакет: из профиля или аргумента, только `pubsite_prod_…`.
fn bucket(ctx: &Context, args: &Value) -> Result<String, ToolError> {
    let normalize = |value: &str| {
        let value = value.trim();
        value
            .strip_prefix("gs://")
            .unwrap_or(value)
            .trim_end_matches('/')
            .to_string()
    };
    let from_args = optional_str(args, "bucket")?.map(normalize);
    let from_profile = ctx
        .profile
        .reports_bucket
        .as_deref()
        .map(normalize)
        .filter(|b| !b.is_empty());
    let bucket = match (from_args, from_profile) {
        (Some(arg), Some(profile)) if arg != profile => {
            return Err(ToolError::new(format!(
                "this server works only with the reports bucket of the profile, {profile}; \
                 `{arg}` is not allowed. Omit bucket, or ask the user to change the bucket of \
                 the profile: play-console-mcp auth login --profile {} --reports-bucket <BUCKET>",
                profile_name(ctx)
            )));
        }
        (_, Some(profile)) => profile,
        (Some(arg), None) => arg,
        (None, None) => {
            return Err(ToolError::new(format!(
                "no reports bucket: pass bucket (Play Console > Download reports > Copy Cloud \
                 Storage URI, like gs://pubsite_prod_rev_0123456789), or ask the user to save it \
                 in the profile: play-console-mcp auth login --profile {} --reports-bucket <BUCKET>",
                profile_name(ctx)
            )));
        }
    };
    let edge = |c: Option<char>| c.is_some_and(|c| c.is_ascii_lowercase() || c.is_ascii_digit());
    let valid = (3..=222).contains(&bucket.len())
        && bucket.starts_with(BUCKET_PREFIX)
        && bucket
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '-' | '_' | '.'))
        && edge(bucket.chars().next())
        && edge(bucket.chars().last());
    if !valid {
        return Err(ToolError::new(format!(
            "invalid reports bucket `{bucket}`: expected the Play Console bucket \
             {BUCKET_PREFIX}... shown in Play Console > Download reports > Copy Cloud Storage URI"
        )));
    }
    Ok(bucket)
}

fn profile_name(ctx: &Context) -> &str {
    if ctx.profile.name.is_empty() {
        "<PROFILE>"
    } else {
        &ctx.profile.name
    }
}

fn kind_arg(args: &Value) -> Result<Option<&'static Kind>, ToolError> {
    let Some(name) = optional_str(args, "kind")? else {
        return Ok(None);
    };
    KINDS
        .iter()
        .find(|k| k.name == name)
        .map(Some)
        .ok_or_else(|| {
            let names: Vec<&str> = KINDS.iter().map(|k| k.name).collect();
            ToolError::new(format!(
                "unknown kind `{name}`: use one of {}",
                names.join(", ")
            ))
        })
}

/// Месяц `YYYY-MM` или `YYYYMM` → `(год, месяц)`.
fn month_arg(args: &Value) -> Result<Option<Month>, ToolError> {
    let Some(value) = optional_str(args, "month")? else {
        return Ok(None);
    };
    Month::parse(value).map(Some).ok_or_else(|| {
        ToolError::new(format!(
            "invalid month `{value}`: expected YYYY-MM, for example 2026-10"
        ))
    })
}

fn dimension_arg(args: &Value) -> Result<Option<&str>, ToolError> {
    let Some(value) = optional_str(args, "dimension")? else {
        return Ok(None);
    };
    if value.len() > 64
        || !value
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_')
    {
        return Err(ToolError::new(format!(
            "invalid dimension `{value}`: expected a name like overview, country or app_version"
        )));
    }
    Ok(Some(value))
}

fn product_arg(args: &Value) -> Result<Option<&str>, ToolError> {
    let Some(value) = optional_str(args, "product_id")? else {
        return Ok(None);
    };
    if value.len() > 150
        || !value
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
    {
        return Err(ToolError::new(format!(
            "invalid product_id `{value}`: expected a product id of letters, digits, `.`, `_` and `-`"
        )));
    }
    Ok(Some(value))
}

fn package_arg(args: &Value) -> Result<Option<&str>, ToolError> {
    optional_str(args, "package_name")?
        .map(package_name)
        .transpose()
}

/// Месяц отчёта.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct Month {
    year: u32,
    month: u32,
}

impl Month {
    fn parse(value: &str) -> Option<Self> {
        let digits: String = value.chars().filter(|c| *c != '-').collect();
        if digits.len() != 6
            || !digits.chars().all(|c| c.is_ascii_digit())
            || (value.len() == 7 && value.as_bytes()[4] != b'-')
            || !(value.len() == 6 || value.len() == 7)
        {
            return None;
        }
        let year = digits[..4].parse().ok()?;
        let month = digits[4..].parse().ok()?;
        ((2000..=2999).contains(&year) && (1..=12).contains(&month)).then_some(Self { year, month })
    }

    /// `YYYYMM`, как в именах файлов.
    fn compact(self) -> String {
        format!("{:04}{:02}", self.year, self.month)
    }

    fn previous(self) -> Self {
        if self.month == 1 {
            Self {
                year: self.year - 1,
                month: 12,
            }
        } else {
            Self {
                year: self.year,
                month: self.month - 1,
            }
        }
    }
}

impl std::fmt::Display for Month {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{:04}-{:02}", self.year, self.month)
    }
}

/// Сегодняшняя дата UTC: (месяц, день).
fn today() -> (Month, u32) {
    let days = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() / 86_400)
        .unwrap_or_default() as i64;
    // Перевод числа дней от 1970-01-01 в дату (алгоритм civil_from_days Х. Хиннанта).
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let month = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    let year = (yoe + era * 400 + i64::from(month <= 2)) as u32;
    (Month { year, month }, day)
}

// ---------------------------------------------------------------------------------------
// Имена объектов
// ---------------------------------------------------------------------------------------

/// Разобранное имя файла отчёта.
#[derive(Debug, Clone, PartialEq, Eq)]
struct ReportName {
    kind: &'static Kind,
    /// Пакет; у подписок без известного пакета — `<package>_<product>`.
    package: Option<String>,
    product: Option<String>,
    month: Option<Month>,
    dimension: Option<String>,
}

impl PartialEq for Kind {
    fn eq(&self, other: &Self) -> bool {
        self.name == other.name
    }
}

impl Eq for Kind {}

static PACKAGE_MONTH_DIMENSION: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(r"^(?P<package>.+)_(?P<month>\d{6})_(?P<dimension>[A-Za-z0-9_]+)\.csv$").ok()
});
static PACKAGE_MONTH: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"^(?P<package>.+)_(?P<month>\d{6})\.csv$").ok());
static MONTH_ONLY: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"^(?P<month>\d{6})[^/]*\.(?:zip|csv)$").ok());
static PACKAGE_ONLY: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"^(?P<package>[^/]+)\.csv$").ok());

/// Вид и части имени объекта; `None` — объект не похож на отчёт известного вида.
/// `package_hint` отделяет пакет от product id в именах файлов подписок.
fn parse_name(name: &str, package_hint: Option<&str>) -> Option<ReportName> {
    let kind = KINDS
        .iter()
        .find(|k| name.starts_with(k.dir) && name[k.dir.len()..].starts_with(k.stem))?;
    let rest = &name[kind.dir.len() + kind.stem.len()..];
    let regex = match kind.layout {
        Layout::PackageMonthDimension | Layout::PackageProductMonthDimension => {
            &PACKAGE_MONTH_DIMENSION
        }
        Layout::PackageMonth => &PACKAGE_MONTH,
        Layout::Month => &MONTH_ONLY,
        Layout::Package => &PACKAGE_ONLY,
    };
    let caps = regex.as_ref()?.captures(rest)?;
    let text = |group: &str| caps.name(group).map(|m| m.as_str().to_string());
    let month = match text("month") {
        Some(month) => Some(Month::parse(&month)?),
        None => None,
    };
    let mut package = text("package");
    let mut product = None;
    if kind.layout == Layout::PackageProductMonthDimension
        && let (Some(full), Some(hint)) = (&package, package_hint)
        && let Some(rest) = full.strip_prefix(hint).and_then(|r| r.strip_prefix('_'))
        && !rest.is_empty()
    {
        product = Some(rest.to_string());
        package = Some(hint.to_string());
    }
    Some(ReportName {
        kind,
        package,
        product,
        month,
        dimension: text("dimension"),
    })
}

/// Имя объекта из аргумента `object`: известный каталог отчётов, без `..` и управляющих
/// символов.
fn object_arg(value: &str) -> Result<(String, ReportName), ToolError> {
    let name = value.trim().trim_start_matches('/');
    let invalid = |reason: &str| {
        Err(ToolError::new(format!(
            "invalid object `{value}`: {reason}"
        )))
    };
    if name.is_empty() || name.len() > 1024 {
        return invalid("expected an object name from mode=list");
    }
    if name.chars().any(char::is_control) || name.split('/').any(|s| s == ".." || s == ".") {
        return invalid("`.`, `..` and control characters are not allowed");
    }
    match parse_name(name, None) {
        Some(parsed) => Ok((name.to_string(), parsed)),
        None => invalid(
            "it is not a Play Console report file of a known kind (see the kinds in the tool \
             description); use an object name from mode=list",
        ),
    }
}

// ---------------------------------------------------------------------------------------
// Запросы к хранилищу
// ---------------------------------------------------------------------------------------

/// Объект бакета (только нужные поля, без ссылок).
#[derive(Debug, Clone)]
struct Object {
    name: String,
    size: Option<u64>,
    updated: Option<String>,
}

impl Object {
    fn from_json(value: &Value) -> Option<Self> {
        Some(Self {
            name: value.get("name")?.as_str()?.to_string(),
            // JSON API отдаёт size строкой (uint64).
            size: match value.get("size") {
                Some(Value::String(s)) => s.parse().ok(),
                Some(Value::Number(n)) => n.as_u64(),
                _ => None,
            },
            updated: value
                .get("updated")
                .and_then(Value::as_str)
                .map(str::to_string),
        })
    }
}

/// Объекты по префиксу (по страницам, не больше `limit`). Второе значение — список
/// обрезан.
async fn list_objects(
    ctx: &Context,
    bucket: &str,
    prefix: &str,
    limit: usize,
) -> Result<(Vec<Object>, bool), ApiError> {
    let path = render_path(LIST_PATH, |name| {
        (name == "bucket").then(|| bucket.to_string())
    })?;
    let mut request = ApiRequest::new(STORAGE, HttpMethod::Get, path)
        .with_query("prefix", prefix)
        .with_query("fields", LIST_FIELDS)
        .with_query("maxResults", "1000");
    let mut objects = Vec::new();
    loop {
        let response = ctx.api.execute(request.clone()).await?;
        if let ResponseBody::Json(body) = &response.body {
            for item in body
                .get("items")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
            {
                if objects.len() >= limit {
                    return Ok((objects, true));
                }
                if let Some(object) = Object::from_json(item) {
                    objects.push(object);
                }
            }
        }
        match response.next_page_token {
            Some(token) if objects.len() < limit => request = request.next_page(&token),
            Some(_) => return Ok((objects, true)),
            None => return Ok((objects, false)),
        }
    }
}

fn object_request(bucket: &str, object: &str) -> Result<ApiRequest, ApiError> {
    let path = render_path(OBJECT_PATH, |name| match name {
        "bucket" => Some(bucket.to_string()),
        "object" => Some(object.to_string()),
        _ => None,
    })?;
    Ok(ApiRequest::new(STORAGE, HttpMethod::Get, path))
}

/// Метаданные объекта; `None` — объекта нет.
async fn object_metadata(
    ctx: &Context,
    bucket: &str,
    object: &str,
) -> Result<Option<Object>, ApiError> {
    let request = object_request(bucket, object)?.with_query("fields", OBJECT_FIELDS);
    match ctx.api.execute(request).await {
        Ok(response) => match response.body {
            ResponseBody::Json(body) => Ok(Object::from_json(&body)),
            _ => Ok(None),
        },
        Err(err) if err.status() == Some(404) && !bucket_missing(&err) => Ok(None),
        Err(err) => Err(err),
    }
}

fn bucket_missing(err: &ApiError) -> bool {
    err.http().is_some_and(|http| {
        let text = format!("{} {}", http.message.as_deref().unwrap_or(""), http.body);
        text.to_ascii_lowercase().contains("bucket")
    })
}

/// Ошибка хранилища — понятным агенту текстом.
fn storage_error(err: ApiError, ctx: &Context, bucket: &str, financial: bool) -> ToolError {
    match err.status() {
        Some(401 | 403) => {
            let mut text = format!(
                "Cloud Storage denied access to the reports bucket {bucket} ({}). The service \
                 account must be invited in Play Console > Users and permissions with the \
                 account-level permission View app information and download bulk reports",
                ToolError::from(err).message()
            );
            if financial {
                text.push_str(" and, for financial reports, View financial data");
            }
            text.push_str(
                ". New permissions can take up to a day to reach Cloud Storage. Also check that \
                 the bucket is the one shown in Play Console > Download reports > Copy Cloud \
                 Storage URI.",
            );
            ToolError::new(text)
        }
        Some(404) if bucket_missing(&err) => ToolError::new(format!(
            "the reports bucket {bucket} does not exist. Copy the bucket from Play Console > \
             Download reports > Copy Cloud Storage URI and save it in the profile: \
             play-console-mcp auth login --profile {} --reports-bucket <BUCKET>",
            profile_name(ctx)
        )),
        _ => err.into(),
    }
}

// ---------------------------------------------------------------------------------------
// Режим list
// ---------------------------------------------------------------------------------------

/// Префикс поиска для вида отчёта: как можно точнее по пакету и месяцу.
fn search_prefix(kind: &Kind, package: Option<&str>, month: Option<Month>) -> String {
    let mut prefix = format!("{}{}", kind.dir, kind.stem);
    match kind.layout {
        Layout::Month => {
            if let Some(month) = month {
                prefix.push_str(&month.compact());
            }
        }
        Layout::PackageMonth | Layout::PackageMonthDimension => {
            if let Some(package) = package {
                prefix.push_str(package);
                prefix.push('_');
                if let Some(month) = month {
                    prefix.push_str(&month.compact());
                }
            }
        }
        Layout::PackageProductMonthDimension => {
            if let Some(package) = package {
                prefix.push_str(package);
                prefix.push('_');
            }
        }
        Layout::Package => {
            if let Some(package) = package {
                prefix.push_str(package);
                prefix.push_str(".csv");
            }
        }
    }
    prefix
}

/// Подходит ли разобранное имя под фильтры.
fn matches(
    name: &ReportName,
    package: Option<&str>,
    month: Option<Month>,
    dimension: Option<&str>,
    product: Option<&str>,
) -> bool {
    if let Some(package) = package
        && name.kind.layout != Layout::Month
        && name.package.as_deref() != Some(package)
    {
        return false;
    }
    if let Some(month) = month
        && name.month.is_some()
        && name.month != Some(month)
    {
        return false;
    }
    if let Some(dimension) = dimension
        && name.dimension.is_some()
        && name.dimension.as_deref() != Some(dimension)
    {
        return false;
    }
    if let Some(product) = product
        && name.kind.layout == Layout::PackageProductMonthDimension
        && name.product.as_deref() != Some(product)
    {
        return false;
    }
    true
}

fn describe_object(object: &Object, name: &ReportName) -> Value {
    let mut out = Map::new();
    out.insert("object".into(), json!(object.name));
    out.insert("kind".into(), json!(name.kind.name));
    if let Some(package) = &name.package {
        let key =
            if name.kind.layout == Layout::PackageProductMonthDimension && name.product.is_none() {
                "package_and_product"
            } else {
                "package_name"
            };
        out.insert(key.into(), json!(package));
    }
    if let Some(product) = &name.product {
        out.insert("product_id".into(), json!(product));
    }
    if let Some(month) = name.month {
        out.insert("month".into(), json!(month.to_string()));
    }
    if let Some(dimension) = &name.dimension {
        out.insert("dimension".into(), json!(dimension));
    }
    if let Some(size) = object.size {
        out.insert("bytes".into(), json!(size));
    }
    if let Some(updated) = &object.updated {
        out.insert("updated".into(), json!(updated));
    }
    Value::Object(out)
}

async fn list(ctx: &Context, args: &Value, bucket: &str) -> ToolResult {
    for key in ["save_to", "object", "unzip", "to_utf8"] {
        if args.get(key).is_some_and(|v| !v.is_null()) {
            return Err(ToolError::new(format!(
                "`{key}` applies only to mode=download"
            )));
        }
    }
    let kind = kind_arg(args)?;
    let package = package_arg(args)?;
    let month = month_arg(args)?;
    let dimension = dimension_arg(args)?;
    let product = product_arg(args)?;
    let max_results = match args.get("max_results") {
        None | Some(Value::Null) => DEFAULT_LIST,
        Some(value) => value
            .as_u64()
            .filter(|n| (1..=MAX_LIST as u64).contains(n))
            .ok_or_else(|| {
                ToolError::new(format!(
                    "max_results must be an integer from 1 to {MAX_LIST}"
                ))
            })? as usize,
    };
    let kinds: Vec<&Kind> = match kind {
        Some(kind) => vec![kind],
        None => KINDS.iter().collect(),
    };

    let mut found = Vec::new();
    let mut matched = 0usize;
    let mut scan_truncated = false;
    let mut budget = MAX_SCANNED;
    for kind in kinds {
        if budget == 0 {
            scan_truncated = true;
            break;
        }
        let prefix = search_prefix(kind, package, month);
        let (objects, truncated) = list_objects(ctx, bucket, &prefix, budget)
            .await
            .map_err(|err| storage_error(err, ctx, bucket, kind.financial))?;
        budget = budget.saturating_sub(objects.len());
        scan_truncated |= truncated;
        for object in &objects {
            let Some(name) = parse_name(&object.name, package) else {
                continue;
            };
            if !matches(&name, package, month, dimension, product) {
                continue;
            }
            matched += 1;
            if found.len() < max_results {
                found.push(describe_object(object, &name));
            }
        }
    }

    let message = if found.is_empty() {
        let mut text = "No report files match these filters.".to_string();
        if let Some(month) = month {
            text.push_str(&not_ready_note(month));
        }
        text.push_str(
            " Check package_name and kind, or list without filters; statistics and reviews exist \
             only for apps the service account can access.",
        );
        text
    } else {
        format!(
            "{matched} report file(s) match{}. Download one with mode=download and object (or \
             kind, month, package_name, dimension) and save_to.",
            if found.len() < matched {
                format!(", the first {} are shown", found.len())
            } else {
                String::new()
            }
        )
    };
    let mut out = Map::new();
    out.insert("bucket".into(), json!(bucket));
    out.insert("count".into(), json!(found.len()));
    out.insert("matched".into(), json!(matched));
    out.insert("objects".into(), Value::Array(found));
    if scan_truncated {
        out.insert(
            "truncated".into(),
            json!(format!(
                "only the first {MAX_SCANNED} objects of the bucket were examined; add kind, \
                 package_name or month to narrow the search"
            )),
        );
    }
    out.insert("message".into(), json!(message));
    Ok(Value::Object(out))
}

/// Подсказка про месяц, отчёты которого могли ещё не появиться.
fn not_ready_note(month: Month) -> String {
    let (current, day) = today();
    if month > current {
        format!(" {month} is in the future.")
    } else if month == current || (month == current.previous() && day <= 7) {
        format!(
            " Reports for {month} are probably not generated yet: Google publishes monthly files \
             a few days after the month (earnings and invoices by about the 5th, statistics 3-7 \
             days after the data). Try again later or choose an earlier month."
        )
    } else {
        String::new()
    }
}

// ---------------------------------------------------------------------------------------
// Режим download
// ---------------------------------------------------------------------------------------

async fn download(ctx: &Context, args: &Value, bucket: &str) -> ToolResult {
    if args.get("max_results").is_some_and(|v| !v.is_null()) {
        return Err(ToolError::new("`max_results` applies only to mode=list"));
    }
    let Some(save_to) = optional_str(args, "save_to")? else {
        return Err(ToolError::new(
            "mode=download needs save_to: the path of a new local file for the report",
        ));
    };
    let unzip = bool_arg(args, "unzip", true)?;
    let to_utf8 = bool_arg(args, "to_utf8", true)?;
    // Путь проверяется до запросов: ошибка в нём не должна стоить скачивания.
    let target = new_file(ctx, save_to)?;
    let (object, name) = find_object(ctx, args, bucket).await?;
    if let Some(size) = object.size
        && size > MAX_OBJECT_BYTES
    {
        return Err(ToolError::new(format!(
            "{} is {size} bytes, more than the {} GiB limit of this tool",
            object.name,
            MAX_OBJECT_BYTES / (1024 * 1024 * 1024)
        )));
    }

    let is_zip = object.name.to_ascii_lowercase().ends_with(".zip");
    let unzip = unzip && is_zip;
    let request = object_request(bucket, &object.name)?;
    let financial = name.kind.financial;

    let mut out = Map::new();
    out.insert("object".into(), json!(object.name));
    if let Value::Object(described) = describe_object(&object, &name) {
        for (key, value) in described {
            if key != "object" && key != "bytes" {
                out.insert(key, value);
            }
        }
    }

    // Без распаковки и перекодировки файл сохраняется как есть.
    if !unzip && (!to_utf8 || is_zip) {
        let saved = ctx
            .api
            .download_to_file(request, &target, MAX_OBJECT_BYTES)
            .await
            .map_err(|err| storage_error(err, ctx, bucket, financial))?;
        out.insert("path".into(), json!(saved.path.display().to_string()));
        out.insert("bytes".into(), json!(saved.bytes));
        out.insert("sha256".into(), json!(saved.sha256));
        out.insert(
            "message".into(),
            json!(format!(
                "Saved {} as is ({} bytes{}).",
                object.name,
                saved.bytes,
                if is_zip { ", zip archive" } else { "" }
            )),
        );
        return Ok(Value::Object(out));
    }

    let download_temp = TempFile(temp_path(&target)?);
    let downloaded = ctx
        .api
        .download_to_file(request, &download_temp.0, MAX_OBJECT_BYTES)
        .await
        .map_err(|err| storage_error(err, ctx, bucket, financial))?;
    let output_temp = TempFile(temp_path(&target)?);
    let options = convert::Options { unzip, to_utf8 };
    let (source, output) = (download_temp.0.clone(), output_temp.0.clone());
    let converted =
        tokio::task::spawn_blocking(move || convert::convert(&source, &output, options))
            .await
            .map_err(|e| ToolError::new(format!("report conversion failed: {e}")))??;
    drop(download_temp);
    persist_new_file(&output_temp.0, &target).await?;

    out.insert("path".into(), json!(target.display().to_string()));
    out.insert("bytes".into(), json!(converted.bytes));
    out.insert("downloaded_bytes".into(), json!(downloaded.bytes));
    if let Some(rows) = converted.rows {
        out.insert("rows".into(), json!(rows));
        out.insert("columns".into(), json!(converted.columns));
    }
    if let Some(encoding) = converted.encoding {
        out.insert("source_encoding".into(), json!(encoding.as_str()));
    }
    out.insert("converted_to_utf8".into(), json!(converted.converted));
    if unzip {
        out.insert("unzipped_files".into(), json!(converted.entries));
    }
    let message = describe(&object.name, &converted);
    let mut summary = converted.summary;
    if !summary.is_empty() {
        out.insert(
            "summary".into(),
            Value::Object(std::mem::take(&mut summary)),
        );
    }
    out.insert("message".into(), json!(message));
    Ok(Value::Object(out))
}

/// Объект для скачивания: по `object` или по виду и фильтрам.
async fn find_object(
    ctx: &Context,
    args: &Value,
    bucket: &str,
) -> Result<(Object, ReportName), ToolError> {
    if let Some(value) = optional_str(args, "object")? {
        for key in ["kind", "package_name", "month", "dimension", "product_id"] {
            if args.get(key).is_some_and(|v| !v.is_null()) {
                return Err(ToolError::new(format!(
                    "pass either object or {key} (with kind and the other filters), not both"
                )));
            }
        }
        let (name, parsed) = object_arg(value)?;
        let object = object_metadata(ctx, bucket, &name)
            .await
            .map_err(|err| storage_error(err, ctx, bucket, parsed.kind.financial))?
            .ok_or_else(|| {
                ToolError::new(format!(
                    "{name} is not in the bucket {bucket}; list the files with mode=list"
                ))
            })?;
        return Ok((object, parsed));
    }

    let Some(kind) = kind_arg(args)? else {
        return Err(ToolError::new(
            "mode=download needs kind (with month, package_name and so on) or object",
        ));
    };
    let package = package_arg(args)?;
    let month = month_arg(args)?;
    let product = product_arg(args)?;
    let mut dimension = dimension_arg(args)?;
    if kind.dimensions.is_empty() {
        if dimension.is_some() {
            return Err(ToolError::new(format!(
                "kind={} has no dimensions",
                kind.name
            )));
        }
    } else {
        dimension = dimension.or(kind.default_dimension);
        if let Some(dimension) = dimension
            && !kind.dimensions.contains(&dimension)
        {
            return Err(ToolError::new(format!(
                "kind={} has no dimension `{dimension}`; use one of {}",
                kind.name,
                kind.dimensions.join(", ")
            )));
        }
    }
    if product.is_some() && kind.layout != Layout::PackageProductMonthDimension {
        return Err(ToolError::new(
            "product_id applies only to kind=subscriptions",
        ));
    }
    let needs_package = kind.layout != Layout::Month;
    let needs_month = kind.layout != Layout::Package;
    match (needs_package, package) {
        (true, None) => {
            return Err(ToolError::new(format!(
                "kind={} is a per-app report: pass package_name",
                kind.name
            )));
        }
        (false, Some(_)) => {
            return Err(ToolError::new(format!(
                "kind={} covers all apps of the account and has no package_name",
                kind.name
            )));
        }
        _ => {}
    }
    let month = match (needs_month, month) {
        (true, None) => {
            return Err(ToolError::new(format!(
                "kind={} needs month (YYYY-MM)",
                kind.name
            )));
        }
        (false, Some(_)) => {
            return Err(ToolError::new(format!(
                "kind={} is not monthly: omit month",
                kind.name
            )));
        }
        (_, month) => month,
    };

    let financial = kind.financial;
    let prefix = search_prefix(kind, package, month);
    let (objects, _) = list_objects(ctx, bucket, &prefix, MAX_SCANNED)
        .await
        .map_err(|err| storage_error(err, ctx, bucket, financial))?;
    let mut candidates: Vec<(Object, ReportName)> = objects
        .into_iter()
        .filter_map(|object| {
            let name = parse_name(&object.name, package)?;
            (name.kind == kind && matches(&name, package, month, dimension, product))
                .then_some((object, name))
        })
        .collect();
    match candidates.len() {
        1 => Ok(candidates.remove(0)),
        0 => {
            let what = [
                Some(format!("kind={}", kind.name)),
                package.map(|p| format!("package_name={p}")),
                month.map(|m| format!("month={m}")),
                dimension.map(|d| format!("dimension={d}")),
                product.map(|p| format!("product_id={p}")),
            ]
            .into_iter()
            .flatten()
            .collect::<Vec<_>>()
            .join(", ");
            let mut text = format!("no report file in {bucket} for {what}; nothing was saved.");
            match month {
                Some(month) if !not_ready_note(month).is_empty() => {
                    text.push_str(&not_ready_note(month))
                }
                _ => text.push_str(
                    " There is no data for this period (no sales, installs or reviews then), or \
                     the app has no such report. List the existing files with mode=list.",
                ),
            }
            Err(ToolError::new(text))
        }
        _ => {
            let names: Vec<&str> = candidates
                .iter()
                .take(20)
                .map(|(o, _)| o.name.as_str())
                .collect();
            Err(ToolError::new(format!(
                "{} files match ({}{}); pass object with one of them{}",
                candidates.len(),
                names.join(", "),
                if candidates.len() > names.len() {
                    ", ..."
                } else {
                    ""
                },
                if kind.layout == Layout::PackageProductMonthDimension {
                    ", or product_id"
                } else {
                    ""
                }
            )))
        }
    }
}

fn describe(object: &str, done: &convert::Converted) -> String {
    let mut text = match done.rows {
        Some(rows) => format!(
            "Saved {object}: {rows} data row(s), {} column(s), {} byte(s)",
            done.columns.len(),
            done.bytes
        ),
        None => format!("Saved {object}: {} byte(s)", done.bytes),
    };
    if done.converted {
        text.push_str(", converted from UTF-16 to UTF-8");
    }
    if done.entries.len() > 1 {
        text.push_str(&format!(
            ", {} files of the archive joined",
            done.entries.len()
        ));
    }
    text.push('.');
    if let Some(range) = done.summary.get("date_range") {
        let from = range
            .get("from")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let to = range.get("to").and_then(Value::as_str).unwrap_or_default();
        text.push_str(&format!(" Dates: {from} to {to}."));
    }
    if done.rows == Some(0) {
        text.push_str(" The report has no data rows.");
    }
    text
}

/// Временный файл рядом с итоговым; удаляется при выходе из области видимости.
struct TempFile(PathBuf);

impl Drop for TempFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}
