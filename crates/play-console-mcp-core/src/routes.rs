//! Сопоставление конкретного пути запроса с шаблонами операций спецификации.
//!
//! Нужен `api_request`: уровень доступа произвольного запроса определяется по операции,
//! которой он соответствует (в том числе по исключённым операциям — их вызывают именно
//! через `api_request`). Сопоставление намеренно широкое, чтобы запрос нельзя было провести
//! по более низкому уровню, записав путь иначе:
//!
//! - сегменты пути сравниваются после percent-декодирования (`%3Acommit` — это `:commit`);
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

use percent_encoding::percent_decode_str;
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

/// Все операции (и исключённые), которым соответствует запрос `method path`, от самых
/// точных. `path` — относительный путь без query.
pub fn match_route(method: HttpMethod, path: &str) -> Vec<RouteMatch> {
    let segments = split(path);
    let mut found = Vec::new();
    for op in operations() {
        if op.method == method && matches(op.path, &segments) {
            found.push(RouteMatch::Operation(op));
        }
    }
    for op in excluded_operations() {
        if op.method == method && matches(op.path, &segments) {
            found.push(RouteMatch::Excluded(op));
        }
    }
    found.sort_by_key(|m| std::cmp::Reverse(m.literal_len()));
    found
}

/// Уровень доступа запроса к сервису `service` (см. описание модуля).
pub fn route(service: &str, method: HttpMethod, path: &str) -> Route {
    let found = match_route(method, path);
    let best = found.first().map_or(0, RouteMatch::literal_len);
    let precise: Vec<RouteMatch> = found
        .into_iter()
        .filter(|m| m.literal_len() == best)
        .collect();
    let access = precise
        .iter()
        .map(RouteMatch::access)
        .max()
        .unwrap_or_else(|| access_by_method(method));
    let matched = precise
        .iter()
        .find(|m| m.api() == service)
        .or(precise.first())
        .copied();
    Route { access, matched }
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

/// Сегменты пути после percent-декодирования, в нижнем регистре, без пустого последнего.
fn split(path: &str) -> Vec<String> {
    let trimmed = path.trim_start_matches('/');
    let trimmed = trimmed.strip_suffix('/').unwrap_or(trimmed);
    trimmed
        .split('/')
        .map(|segment| {
            percent_decode_str(segment)
                .decode_utf8_lossy()
                .to_lowercase()
        })
        .collect()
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
}
