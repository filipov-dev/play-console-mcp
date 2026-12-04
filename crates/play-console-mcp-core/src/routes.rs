//! Сопоставление конкретного пути запроса с шаблонами операций спецификации.
//!
//! Нужен `api_request`: уровень доступа произвольного запроса определяется по операции,
//! которой он соответствует (в том числе по исключённым операциям — их вызывают именно
//! через `api_request`). Сопоставление намеренно широкое, чтобы запрос нельзя было провести
//! по более низкому уровню, записав путь иначе:
//!
//! - сегменты пути сравниваются после percent-декодирования, до трёх раундов (`%3Acommit` и
//!   `%253Acommit` — это `:commit`): если что-то между нами и API раскодирует путь
//!   повторно, он всё равно совпадёт со своей операцией;
//! - литералы сравниваются без учёта регистра;
//! - параметр шаблона (`{editId}`, в том числе внутри сегмента: `{editId}:commit`) совпадает
//!   с любым непустым текстом, параметр с резервным раскрытием (`{+name}` Reporting API) — с
//!   одним или несколькими сегментами;
//! - завершающий `/` не учитывается;
//! - версия API сравнивается точно: `/androidpublisher/v3/…` и `/androidpublisher/v2/…` —
//!   разные пути;
//! - сравниваются операции всех сервисов, а не только сервиса запроса: у Play Games
//!   Services два сервиса на одном хосте, и запрос «не к тому» сервису не должен понизить
//!   уровень.
//!
//! Если запросу соответствует несколько операций, берутся самые точные — с наибольшей
//! литеральной частью шаблона — и из них наибольший уровень доступа. Точность важна из-за
//! резервного раскрытия: `PATCH /androidpublisher/v3/{+name}` (изменение пользователя,
//! уровень удаления) формально совпадает с любым `PATCH` сервиса, но Google направляет туда
//! только имена вида `developers/…/users/…`, а путь листинга внутри edit — к своей
//! операции. Если совпадений нет — уровень по методу: `GET` — чтение, `DELETE` — удаление,
//! остальные — запись.
//!
//! Кроме того, путь сравнивается в том виде, к которому его может привести сервер API
//! ([`normalized_segments`]: раскодированные `/` и `\`, отрезанные параметры сегмента после
//! `;`, пробелы, завершающие точки, суффиксы сегментов вроде `.json`). Совпадение в таком
//! виде повышает уровень запроса, а путь, который совпал с операцией только так, или
//! неизвестный путь с подозрительными сегментами ([`suspicious_segment`]) отклоняется:
//! уровень такого запроса проверить нельзя. Раскодированный `;` отклоняется в любом пути.

use play_console_api::path::{decoded_variants, normalized_segments};
use play_console_api::spec::{
    AccessLevel, ExcludedOperationDef, HttpMethod, OperationDef, apis, excluded_operations,
    operations,
};

/// Операция спецификации, которой соответствует запрос.
#[derive(Debug, Clone, Copy)]
pub enum RouteMatch {
    Operation(&'static OperationDef),
    Excluded(&'static ExcludedOperationDef),
}

impl RouteMatch {
    pub fn access(&self) -> AccessLevel {
        match self {
            Self::Operation(op) => op.access,
            Self::Excluded(op) => op.access,
        }
    }

    pub fn path(&self) -> &'static str {
        match self {
            Self::Operation(op) => op.path,
            Self::Excluded(op) => op.path,
        }
    }

    pub fn api(&self) -> &'static str {
        match self {
            Self::Operation(op) => op.api,
            Self::Excluded(op) => op.api,
        }
    }

    /// Длина литеральной части шаблона (без параметров): чем больше, тем точнее
    /// совпадение.
    fn literal_len(&self) -> usize {
        let mut len = 0;
        let mut depth = 0usize;
        for c in self.path().chars() {
            match c {
                '{' => depth += 1,
                '}' => depth = depth.saturating_sub(1),
                _ if depth == 0 => len += 1,
                _ => {}
            }
        }
        len
    }
}

/// Уровень доступа запроса и самая точная операция, которой он соответствует.
#[derive(Debug, Clone, Copy)]
pub struct Route {
    pub access: AccessLevel,
    /// Самое точное совпадение (сначала операции сервиса запроса); `None` — путь
    /// неизвестен.
    pub matched: Option<RouteMatch>,
}

/// Все операции (и исключённые), которым соответствует запрос `method path` (в любом
/// раунде percent-декодирования), от самых точных. `path` — относительный путь без query.
pub fn match_route(method: HttpMethod, path: &str) -> Vec<RouteMatch> {
    match_views(method, &decoded_views(path))
}

/// Уровень доступа запроса к сервису `service` (см. описание модуля). `Err` — текст для
/// агента: путь отклоняется, потому что API может привести его к другой операции.
pub fn route(service: &str, method: HttpMethod, path: &str) -> Result<Route, String> {
    if let Some(segment) = raw_segments(path)
        .into_iter()
        .find(|segment| decoded_variants(segment).iter().any(|v| v.contains(';')))
    {
        return Err(format!(
            "`{} {path}`: the path segment `{segment}` contains an encoded `;`. The API may cut \
             a path segment at `;`, so the access level of this request cannot be checked; \
             remove it from the path",
            method.as_str()
        ));
    }
    let found = precise(match_route(method, path));
    let normalized = precise(match_views(method, &normalized_views(path)));
    if found.is_empty() {
        if let Some(op) = normalized.first() {
            return Err(format!(
                "`{} {path}` does not match any operation as written, but the API may read it \
                 as `{} {}` (after decoding, cutting `;…`, spaces, trailing dots or a suffix \
                 like `.json`). Write the path of the operation exactly",
                method.as_str(),
                method.as_str(),
                op.path()
            ));
        }
        if let Some(segment) = raw_segments(path)
            .into_iter()
            .find(|segment| suspicious_segment(segment))
        {
            return Err(format!(
                "`{} {path}` does not match any known operation, and its segment `{segment}` \
                 has an encoded `/`, `\\`, `%`, `;` or whitespace or ends with `.` or a space: \
                 the API may read such a path as another operation, so its access level cannot \
                 be checked. Write the path without these characters; `api_search` finds the \
                 operation you need",
                method.as_str()
            ));
        }
    }
    let access = found
        .iter()
        .chain(&normalized)
        .map(RouteMatch::access)
        .max()
        .unwrap_or_else(|| access_by_method(method));
    let matched = found
        .iter()
        .find(|m| m.api() == service)
        .or(found.first())
        .copied();
    Ok(Route { access, matched })
}

/// Самые точные совпадения: с наибольшей литеральной частью шаблона.
fn precise(found: Vec<RouteMatch>) -> Vec<RouteMatch> {
    let best = found.first().map_or(0, RouteMatch::literal_len);
    found
        .into_iter()
        .filter(|m| m.literal_len() == best)
        .collect()
}

/// Сегмент неизвестного пути, который API может прочитать иначе, чем мы: в раскодированном
/// виде есть `/`, `\`, `%` (двойное кодирование), `;` или пробельный символ, или сегмент
/// кончается на `.` или пробел.
pub fn suspicious_segment(segment: &str) -> bool {
    let variants = decoded_variants(segment);
    variants.iter().skip(1).any(|value| {
        value.contains(['/', '\\', '%', ';']) || value.chars().any(char::is_whitespace)
    }) || variants
        .iter()
        .any(|value| value.ends_with('.') || value.ends_with(char::is_whitespace))
}

fn match_views(method: HttpMethod, views: &[Vec<String>]) -> Vec<RouteMatch> {
    let mut found = Vec::new();
    for op in operations() {
        if op.method == method && views.iter().any(|view| matches(op.path, view)) {
            found.push(RouteMatch::Operation(op));
        }
    }
    for op in excluded_operations() {
        if op.method == method && views.iter().any(|view| matches(op.path, view)) {
            found.push(RouteMatch::Excluded(op));
        }
    }
    found.sort_by_key(|m| std::cmp::Reverse(m.literal_len()));
    found
}

/// Уровень доступа по методу, когда путь не совпал ни с одной операцией.
pub fn access_by_method(method: HttpMethod) -> AccessLevel {
    match method {
        HttpMethod::Get => AccessLevel::Read,
        HttpMethod::Delete => AccessLevel::Destructive,
        HttpMethod::Post | HttpMethod::Put | HttpMethod::Patch => AccessLevel::Write,
    }
}

/// Сервис, которому принадлежит путь: по общему началу путей его операций
/// (`/androidpublisher/v3`, `/v1beta1`, `/games/v1configuration`, …). `None` — путь не
/// начинается ни с одного известного префикса.
pub fn service_for_path(path: &str) -> Option<&'static str> {
    let segments = split(path);
    apis()
        .iter()
        .filter_map(|api| {
            let prefix = service_prefix(api.slug);
            let fits = !prefix.is_empty()
                && segments.len() > prefix.len()
                && prefix
                    .iter()
                    .zip(&segments)
                    .all(|(part, segment)| part.eq_ignore_ascii_case(segment));
            fits.then_some((api.slug, prefix.len()))
        })
        .max_by_key(|(_, len)| *len)
        .map(|(slug, _)| slug)
}

/// Общее начало путей (литеральные сегменты) операций сервиса без путей загрузки.
pub fn service_prefix(slug: &str) -> Vec<&'static str> {
    let mut prefix: Option<Vec<&'static str>> = None;
    let paths = operations()
        .iter()
        .filter(|op| op.api == slug)
        .map(|op| op.path)
        .chain(
            excluded_operations()
                .iter()
                .filter(|op| op.api == slug)
                .map(|op| op.path),
        )
        .filter(|path| !path.starts_with("/upload/"));
    for path in paths {
        let literal: Vec<&'static str> = path
            .trim_start_matches('/')
            .split('/')
            .take_while(|part| !part.contains('{') && !part.contains(':'))
            .collect();
        prefix = Some(match prefix {
            None => literal,
            Some(current) => current
                .into_iter()
                .zip(literal)
                .take_while(|(a, b)| a == b)
                .map(|(a, _)| a)
                .collect(),
        });
    }
    prefix.unwrap_or_default()
}

/// Сегменты пути как есть, без `/` в начале и пустого последнего.
fn raw_segments(path: &str) -> Vec<&str> {
    let trimmed = path.trim_start_matches('/');
    let trimmed = trimmed.strip_suffix('/').unwrap_or(trimmed);
    trimmed.split('/').collect()
}

/// Сегменты пути после полного percent-декодирования, в нижнем регистре.
fn split(path: &str) -> Vec<String> {
    raw_segments(path)
        .into_iter()
        .map(|segment| {
            decoded_variants(segment)
                .last()
                .map_or_else(|| segment.to_lowercase(), |value| value.to_lowercase())
        })
        .collect()
}

/// Варианты пути по раундам percent-декодирования (сегмент, который раскодировался быстрее,
/// остаётся в последнем виде), в нижнем регистре.
fn decoded_views(path: &str) -> Vec<Vec<String>> {
    let segments: Vec<Vec<String>> = raw_segments(path)
        .into_iter()
        .map(decoded_variants)
        .collect();
    let rounds = segments.iter().map(Vec::len).max().unwrap_or(1);
    let mut views: Vec<Vec<String>> = Vec::with_capacity(rounds);
    for round in 0..rounds {
        let view: Vec<String> = segments
            .iter()
            .map(|variants| {
                variants
                    .get(round)
                    .or(variants.last())
                    .map(|value| value.to_lowercase())
                    .unwrap_or_default()
            })
            .collect();
        if !views.contains(&view) {
            views.push(view);
        }
    }
    views
}

/// Путь в виде, к которому его может привести сервер API, и тот же путь без суффиксов
/// сегментов (`e1:commit.json`: сопоставление по суффиксу в старых Spring и Rails).
fn normalized_views(path: &str) -> Vec<Vec<String>> {
    let view = normalized_segments(path);
    let stripped: Vec<String> = view
        .iter()
        .map(|segment| match segment.rsplit_once('.') {
            Some((stem, _)) if !stem.is_empty() => stem.trim_end_matches('.').to_string(),
            _ => segment.clone(),
        })
        .collect();
    if stripped == view {
        vec![view]
    } else {
        vec![view, stripped]
    }
}

fn matches(template: &str, segments: &[String]) -> bool {
    let parts: Vec<&str> = template.trim_start_matches('/').split('/').collect();
    match_parts(&parts, segments)
}

fn match_parts(parts: &[&str], segments: &[String]) -> bool {
    let Some((part, rest)) = parts.split_first() else {
        return segments.is_empty();
    };
    if part.contains("{+") {
        // Резервное раскрытие: один или несколько сегментов, оставшиеся части — после.
        let available = segments.len().saturating_sub(rest.len());
        return (1..=available).any(|take| {
            let joined = segments[..take].join("/");
            match_part(part, &joined) && match_parts(rest, &segments[take..])
        });
    }
    match segments.split_first() {
        Some((segment, tail)) => match_part(part, segment) && match_parts(rest, tail),
        None => false,
    }
}

/// Один сегмент шаблона: литерал или `префикс{параметр}суффикс` (параметр непустой).
fn match_part(part: &str, segment: &str) -> bool {
    let (Some(open), Some(close)) = (part.find('{'), part.rfind('}')) else {
        return part.eq_ignore_ascii_case(segment);
    };
    let prefix = &part[..open];
    let suffix = &part[close + 1..];
    segment.len() > prefix.len() + suffix.len()
        && segment
            .get(..prefix.len())
            .is_some_and(|p| p.eq_ignore_ascii_case(prefix))
        && segment
            .get(segment.len() - suffix.len()..)
            .is_some_and(|s| s.eq_ignore_ascii_case(suffix))
}

#[cfg(test)]
mod tests {
    use play_console_api::executor::{
        ANDROIDPUBLISHER, FIREBASE_APP_DISTRIBUTION, GAMES_CONFIGURATION, GAMES_MANAGEMENT,
        PLAYCUSTOMAPP, PLAYDEVELOPERREPORTING,
    };

    use super::*;

    /// Уровень и совпадение пути, который должен проходить проверку.
    fn route(service: &str, method: HttpMethod, path: &str) -> Route {
        super::route(service, method, path).unwrap_or_else(|err| panic!("{path}: {err}"))
    }

    fn tool(route: &Route) -> Option<&'static str> {
        match route.matched {
            Some(RouteMatch::Operation(op)) => Some(op.tool_name),
            _ => None,
        }
    }

    #[test]
    fn matches_operations_and_excluded() {
        let found = route(
            ANDROIDPUBLISHER,
            HttpMethod::Get,
            "/androidpublisher/v3/applications/com.example.app/reviews",
        );
        assert_eq!(found.access, AccessLevel::Read);
        assert_eq!(tool(&found), Some("list_reviews"));

        let commit = route(
            ANDROIDPUBLISHER,
            HttpMethod::Post,
            "/androidpublisher/v3/applications/com.example.app/edits/e1:commit",
        );
        assert_eq!(commit.access, AccessLevel::Destructive);
        assert_eq!(tool(&commit), Some("commit_edit"));

        // Исключённая (устаревшая) операция тоже находится.
        let cancel = route(
            ANDROIDPUBLISHER,
            HttpMethod::Post,
            "/androidpublisher/v3/applications/a/purchases/subscriptions/s/tokens/t:cancel",
        );
        assert!(
            matches!(cancel.matched, Some(RouteMatch::Excluded(_))),
            "{cancel:?}"
        );
        assert_eq!(cancel.access, AccessLevel::Destructive);
    }

    #[test]
    fn reserved_expansion_spans_segments() {
        let query = route(
            PLAYDEVELOPERREPORTING,
            HttpMethod::Post,
            "/v1beta1/apps/com.example.app/crashRateMetricSet:query",
        );
        assert_eq!(query.access, AccessLevel::Read);
        assert!(
            tool(&query).is_some_and(|t| t.starts_with("query_")),
            "{query:?}"
        );
        let issues = route(
            PLAYDEVELOPERREPORTING,
            HttpMethod::Get,
            "/v1beta1/apps/com.example.app/errorIssues:search",
        );
        assert_eq!(tool(&issues), Some("search_error_issues"));
        let search = route(
            PLAYDEVELOPERREPORTING,
            HttpMethod::Get,
            "/v1beta1/apps:search",
        );
        assert_eq!(tool(&search), Some("search_apps"));
    }

    #[test]
    fn spelling_does_not_lower_the_access_level() {
        for path in [
            "/androidpublisher/v3/applications/com.example.app/edits/e1:commit",
            "/ANDROIDPUBLISHER/v3/applications/com.example.app/edits/e1:COMMIT",
            "/androidpublisher/v3/applications/com.example.app/edits/e1:commit/",
            "/androidpublisher/v3/applications/com.example.app/edits/e1%3Acommit",
            "/%61ndroidpublisher/v3/applications/com.example.app/edits/e1:commit",
        ] {
            assert_eq!(
                route(ANDROIDPUBLISHER, HttpMethod::Post, path).access,
                AccessLevel::Destructive,
                "{path}"
            );
        }
        // Резервное раскрытие не перекрывает точный шаблон: листинг внутри edit — запись,
        // пользователь аккаунта — удаление.
        let listing = route(
            ANDROIDPUBLISHER,
            HttpMethod::Patch,
            "/androidpublisher/v3/applications/a/edits/e1/listings/ru-RU",
        );
        assert_eq!(listing.access, AccessLevel::Write);
        assert_eq!(tool(&listing), Some("patch_edit_listing"));
        let user = route(
            ANDROIDPUBLISHER,
            HttpMethod::Patch,
            "/androidpublisher/v3/developers/1/users/someone%40example.com",
        );
        assert_eq!(user.access, AccessLevel::Destructive);
        // Запрос к соседнему сервису на том же хосте не понижает уровень.
        assert_eq!(
            route(
                GAMES_CONFIGURATION,
                HttpMethod::Post,
                "/games/v1management/achievements/resetAllForAllPlayers"
            )
            .access,
            AccessLevel::Destructive
        );
    }

    #[test]
    fn unknown_paths_use_the_method() {
        // `/androidpublisher/v3/{+name}` совпадает с любым путём сервиса, поэтому неизвестный
        // путь — у Play Games Services.
        let path = "/games/v1management/nothing";
        assert_eq!(
            route(GAMES_MANAGEMENT, HttpMethod::Get, path).access,
            AccessLevel::Read
        );
        assert_eq!(
            route(GAMES_MANAGEMENT, HttpMethod::Post, path).access,
            AccessLevel::Write
        );
        assert_eq!(
            route(GAMES_MANAGEMENT, HttpMethod::Patch, path).access,
            AccessLevel::Write
        );
        assert_eq!(
            route(GAMES_MANAGEMENT, HttpMethod::Delete, path).access,
            AccessLevel::Destructive
        );
        assert!(
            route(GAMES_MANAGEMENT, HttpMethod::Get, path)
                .matched
                .is_none()
        );
        // Версия сравнивается точно.
        assert!(
            route(
                ANDROIDPUBLISHER,
                HttpMethod::Get,
                "/games/v2management/applications/a/players/hidden"
            )
            .matched
            .is_none()
        );
    }

    #[test]
    fn every_operation_matches_itself() {
        for op in operations() {
            let concrete = op
                .path
                .replace("{+", "x/")
                .replace('{', "x")
                .replace('}', "");
            let route = route(op.api, op.method, &concrete);
            assert!(route.access >= op.access, "{}", op.tool_name);
            assert!(route.matched.is_some(), "{} {concrete}", op.tool_name);
        }
    }

    #[test]
    fn services_by_path() {
        for (path, service) in [
            (
                "/androidpublisher/v3/applications/a/edits",
                ANDROIDPUBLISHER,
            ),
            ("/v1beta1/apps:search", PLAYDEVELOPERREPORTING),
            ("/games/v1configuration/achievements/1", GAMES_CONFIGURATION),
            ("/games/v1management/scores/reset", GAMES_MANAGEMENT),
            ("/playcustomapp/v1/accounts/1/customApps", PLAYCUSTOMAPP),
            (
                "/v1/projects/1/apps/1:1:android:a/releases",
                FIREBASE_APP_DISTRIBUTION,
            ),
            ("/v1/projects/1/testers", FIREBASE_APP_DISTRIBUTION),
        ] {
            assert_eq!(service_for_path(path), Some(service), "{path}");
        }
        assert_eq!(service_for_path("/storage/v1/b/x/o"), None);
        assert_eq!(service_for_path("/androidpublisher/v3"), None);
    }

    #[test]
    fn multiple_decoding_does_not_lower_the_access_level() {
        for path in [
            "/androidpublisher/v3/applications/a/edits/e1:commit",
            "/androidpublishe%72/v3/applications/a/edits/e1:commit",
            "/androidpublishe%2572/v3/applications/a/edits/e1:commit",
            "/androidpublishe%252572/v3/applications/a/edits/e1:commit",
            "/androidpublisher/v3/applications/a/edits/e1%253Acommit",
            "/androidpublisher/v3/applications/a/edits/e1:commi%2574",
        ] {
            assert_eq!(
                route(ANDROIDPUBLISHER, HttpMethod::Post, path).access,
                AccessLevel::Destructive,
                "{path}"
            );
        }
        let ack =
            "/androidpublisher/v3/applications/a/purchases/products/p/tokens/t:acknowledg%2565";
        assert_eq!(
            route(ANDROIDPUBLISHER, HttpMethod::Post, ack).access,
            route(
                ANDROIDPUBLISHER,
                HttpMethod::Post,
                "/androidpublisher/v3/applications/a/purchases/products/p/tokens/t:acknowledge"
            )
            .access
        );
    }

    #[test]
    fn normalized_paths_do_not_lower_the_access_level() {
        // Путь, который API приведёт к операции выше уровня записи, отклоняется: так его
        // уровень не проверить.
        for path in [
            "/androidpublisher/v3/applications/a/edits/e1:commit%3B",
            "/androidpublisher/v3/applications/a/edits/e1:commit%253Bx=1",
            "/androidpublisher/v3/applications/a/edits/e1:commit%20",
            "/androidpublisher/v3/applications/a/edits/e1:commit.",
            "/androidpublisher/v3/applications/a/edits/e1:commit.json",
            "/androidpublisher/v3/applications/a/edits%2Fe1:commit",
            "/androidpublisher/v3/applications/a/purchases/products/p/tokens/t:acknowledge%3B",
            "/androidpublisher/v3/applications/a/purchases/products/p/tokens/t:acknowledge%20",
        ] {
            let result = super::route(ANDROIDPUBLISHER, HttpMethod::Post, path);
            assert!(result.is_err(), "{path}: {result:?}");
        }
        // Раскодированный `;` отклоняется и в пути, совпавшем с операцией.
        assert!(
            super::route(
                ANDROIDPUBLISHER,
                HttpMethod::Get,
                "/androidpublisher/v3/applications/a%3Bb/reviews"
            )
            .is_err()
        );
        // Неизвестный путь с подозрительным сегментом.
        for path in [
            "/games/v1management/nothing%20",
            "/games/v1management/nothing.",
            "/games/v1management/nothing%2Fx",
            "/games/v1management/nothing%255Cx",
            "/games/v1management/nothing%2520",
            "/games/v1management/no%09thing",
        ] {
            let result = super::route(GAMES_MANAGEMENT, HttpMethod::Post, path);
            assert!(result.is_err(), "{path}: {result:?}");
        }
        // Обычные пути и значения параметров с такими символами не ломаются.
        assert_eq!(
            route(
                ANDROIDPUBLISHER,
                HttpMethod::Get,
                "/androidpublisher/v3/applications/com.example.app/reviews/r%20x"
            )
            .access,
            AccessLevel::Read
        );
        assert_eq!(
            route(
                GAMES_MANAGEMENT,
                HttpMethod::Post,
                "/games/v1management/nothing.x"
            )
            .access,
            AccessLevel::Write
        );
    }
}
