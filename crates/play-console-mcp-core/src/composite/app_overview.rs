//! `app_overview`: обзор приложений кабинета или одного приложения.
//!
//! Без `packageName` — список приложений: Reporting API `apps.search` (приложения, к
//! которым у сервисного аккаунта есть доступ) и пакеты из профиля, для каждого — релизы
//! стандартных треков через `applications.tracks.releases.list` (без edits). Запросы
//! идут с ограниченной параллельностью ([`CONCURRENCY`]), число приложений ограничено
//! (`maxApps`).
//!
//! С `packageName` — одно приложение: во временном edit (`edits.insert` → `details.get`,
//! `listings.list`, `tracks.list` → `edits.delete`) детали, языки листинга и все треки, и
//! параллельно `reviews.list` (Google отдаёт отзывы, созданные или изменённые за последнюю
//! неделю): число отзывов и средняя оценка, без текстов.

use futures::StreamExt;
use play_console_api::{AccessLevel, executor::ApiRequest};
use serde_json::{Map, Value, json};

use super::tracks::{self, STANDARD_TRACKS};
use super::{CompositeTool, Context, ToolError, ToolFuture, edits, endpoint};

/// Имя инструмента.
pub const NAME: &str = "app_overview";

/// Сколько запросов выполнять одновременно при обзоре нескольких приложений.
const CONCURRENCY: usize = 4;

const DEFAULT_MAX_APPS: u64 = 20;
const MAX_MAX_APPS: u64 = 100;

/// Сколько страниц `apps.search` читать (по [`APPS_PAGE_SIZE`]).
const APPS_PAGES: usize = 5;
const APPS_PAGE_SIZE: u32 = 100;

/// Сколько страниц отзывов читать (по 100): отзывов за неделю обычно меньше.
const REVIEW_PAGES: usize = 5;
const REVIEWS_PAGE_SIZE: u32 = 100;

const APPS_SEARCH: &str = "playdeveloperreporting.apps.search";
const DETAILS_GET: &str = "androidpublisher.edits.details.get";
const LISTINGS_LIST: &str = "androidpublisher.edits.listings.list";
const REVIEWS_LIST: &str = "androidpublisher.reviews.list";

const DESCRIPTION: &str = "Overview of the Google Play apps this service account can access. \
Without packageName: the apps found by the Reporting API plus the packages saved in the \
profile, each with the releases on the production, beta, alpha and internal tracks (state and \
version codes, no edit is opened). With packageName: one app in detail — default language and \
contact details, the store listing languages with titles and short descriptions, every track \
with its releases (status, version codes, rollout fraction), and the number of reviews created \
or updated in the last week with their average rating (no review texts). Use it to find the \
package name of an app or to get a first picture of one; use release_status for the release \
details and next steps. Read-only: nothing is published. With packageName it reads the app \
in a temporary edit that is deleted right away and never committed; Google Play keeps one \
active edit per app, so do not call it while an edit tool is changing the same app.";

/// Регистрация инструмента.
pub fn tools() -> Vec<CompositeTool> {
    vec![CompositeTool {
        name: NAME,
        toolset: "apps",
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
                "description": "Package name of one app, for example `com.example.app`. Omit it \
                    to list the apps."
            },
            "maxApps": {
                "type": "integer",
                "minimum": 1,
                "maximum": MAX_MAX_APPS,
                "default": DEFAULT_MAX_APPS,
                "description": "Without packageName: how many apps to show with their tracks."
            }
        },
        "additionalProperties": false
    })
}

fn run<'a>(ctx: &'a Context, args: Value) -> ToolFuture<'a> {
    Box::pin(app_overview(ctx, args))
}

async fn app_overview(ctx: &Context, args: Value) -> Result<Value, ToolError> {
    let has_package = args
        .get("packageName")
        .and_then(Value::as_str)
        .is_some_and(|name| !name.trim().is_empty());
    if has_package {
        let package = tracks::package_name(&args)?;
        return one_app(ctx, &package).await;
    }
    let max_apps = match args.get("maxApps") {
        None | Some(Value::Null) => DEFAULT_MAX_APPS,
        Some(value) => value
            .as_u64()
            .filter(|n| (1..=MAX_MAX_APPS).contains(n))
            .ok_or_else(|| {
                ToolError::new(format!(
                    "`maxApps` must be an integer from 1 to {MAX_MAX_APPS}"
                ))
            })?,
    };
    all_apps(ctx, usize::try_from(max_apps).unwrap_or(usize::MAX)).await
}

/// Приложение из списка: имя пакета, название и откуда оно известно.
struct AppEntry {
    package: String,
    display_name: Option<String>,
    sources: Vec<&'static str>,
}

async fn all_apps(ctx: &Context, max_apps: usize) -> Result<Value, ToolError> {
    let mut apps: Vec<AppEntry> = Vec::new();
    let mut notes = Vec::new();
    match search_apps(ctx).await {
        Ok((found, more)) => {
            for app in found {
                let Some(package) = app.get("packageName").and_then(Value::as_str) else {
                    continue;
                };
                apps.push(AppEntry {
                    package: package.to_owned(),
                    display_name: app
                        .get("displayName")
                        .and_then(Value::as_str)
                        .map(str::to_owned),
                    sources: vec!["reporting"],
                });
            }
            if more {
                notes.push(format!(
                    "The Reporting API lists more than {} apps; only the first are shown.",
                    APPS_PAGES * APPS_PAGE_SIZE as usize
                ));
            }
        }
        // Без доступа к Reporting API остаются пакеты профиля.
        Err(err) if !ctx.profile.packages.is_empty() => notes.push(format!(
            "The app list from the Reporting API is not available: {err}"
        )),
        Err(err) => return Err(err),
    }
    for package in &ctx.profile.packages {
        if tracks::check_package(package).is_err() {
            continue;
        }
        match apps.iter_mut().find(|app| &app.package == package) {
            Some(app) => app.sources.push("profile"),
            None => apps.push(AppEntry {
                package: package.clone(),
                display_name: None,
                sources: vec!["profile"],
            }),
        }
    }
    let total = apps.len();
    let truncated = total > max_apps;
    apps.truncate(max_apps);

    // Все пары (приложение, трек) — одним потоком с ограниченной параллельностью.
    let jobs: Vec<(usize, &'static str)> = (0..apps.len())
        .flat_map(|index| STANDARD_TRACKS.iter().map(move |track| (index, *track)))
        .collect();
    // Будущие значения собираются заранее: замыкание в `StreamExt::map` с async-блоком
    // не проходит проверку времён жизни у `for<'a> fn` инструмента.
    let futures: Vec<_> = jobs
        .into_iter()
        .map(|(index, track)| job(ctx, index, apps[index].package.clone(), track))
        .collect();
    let results: Vec<JobResult> = futures::stream::iter(futures)
        .buffered(CONCURRENCY)
        .collect()
        .await;

    let mut per_app: Vec<(Map<String, Value>, Vec<String>)> =
        apps.iter().map(|_| (Map::new(), Vec::new())).collect();
    for (index, track, result) in results {
        let Some((tracks_map, errors)) = per_app.get_mut(index) else {
            continue;
        };
        match result {
            Ok(releases) if releases.is_empty() => {}
            Ok(releases) => {
                tracks_map.insert(track.to_owned(), json!(releases));
            }
            Err(err) => errors.push(format!("{track}: {err}")),
        }
    }

    let list: Vec<Value> = apps
        .iter()
        .zip(per_app)
        .map(|(app, (tracks_map, errors))| {
            let mut entry = Map::new();
            entry.insert("packageName".into(), json!(app.package));
            if let Some(name) = &app.display_name {
                entry.insert("displayName".into(), json!(name));
            }
            entry.insert("source".into(), json!(app.sources));
            entry.insert("tracks".into(), Value::Object(tracks_map));
            if !errors.is_empty() {
                entry.insert("errors".into(), json!(errors));
            }
            Value::Object(entry)
        })
        .collect();

    let mut result = json!({
        "apps": list,
        "totalApps": total,
        "truncated": truncated,
    });
    if let Value::Object(map) = &mut result {
        if total == 0 {
            notes.push(
                "No apps found: invite the service account to the Play Console developer \
                 account (Users and permissions) with access to the apps, or pass packageName."
                    .to_owned(),
            );
        }
        if !notes.is_empty() {
            map.insert("notes".into(), json!(notes));
        }
    }
    Ok(result)
}

/// Приложения из `apps.search`: список и признак, что есть ещё страницы.
async fn search_apps(ctx: &Context) -> Result<(Vec<Value>, bool), ToolError> {
    let mut request = endpoint(APPS_SEARCH)?
        .request(&[])?
        .with_query("pageSize", APPS_PAGE_SIZE.to_string());
    let mut apps = Vec::new();
    for _ in 0..APPS_PAGES {
        let response = ctx
            .api
            .execute_with_limit(request.clone(), tracks::RESPONSE_LIMIT)
            .await
            .map_err(|err| {
                ToolError::new(format!("could not list the apps: {}", ToolError::from(err)))
            })?;
        let token = response.next_page_token.clone();
        let body = tracks::json_body(response.body, "the apps")?;
        apps.extend(
            body.get("apps")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default(),
        );
        match token {
            Some(token) => request = request.next_page(&token),
            None => return Ok((apps, false)),
        }
    }
    Ok((apps, true))
}

/// Результат пары (приложение, трек): индекс приложения, трек, релизы или ошибка.
type JobResult = (usize, &'static str, Result<Vec<Value>, String>);

/// Одна пара (приложение, трек) для потока с ограниченной параллельностью.
async fn job(ctx: &Context, index: usize, package: String, track: &'static str) -> JobResult {
    (index, track, track_releases(ctx, &package, track).await)
}

/// Релизы трека без edit. Трека нет (404) — пустой список.
async fn track_releases(ctx: &Context, package: &str, track: &str) -> Result<Vec<Value>, String> {
    let request = tracks::releases_request(package, track).map_err(|err| err.message)?;
    match ctx
        .api
        .execute_with_limit(request, tracks::RESPONSE_LIMIT)
        .await
    {
        Ok(response) => {
            let body = tracks::json_body(response.body, "the releases").map_err(|e| e.message)?;
            Ok(tracks::summarize_release_summaries(&body))
        }
        Err(err) if err.status() == Some(404) => Ok(Vec::new()),
        Err(err) => Err(ToolError::from(err).message),
    }
}

/// Данные одного приложения из временного edit.
struct EditData {
    details: Value,
    listings: Value,
    tracks: Vec<Value>,
}

async fn one_app(ctx: &Context, package: &str) -> Result<Value, ToolError> {
    let (edit, reviews) = futures::join!(
        tracks::with_read_edit(ctx, package, |edit| async move {
            let details = async {
                let request = edit.request(DETAILS_GET, &[])?;
                tracks::fetch_json(ctx, request, "the app details").await
            };
            let listings = async {
                let request = edit.request(LISTINGS_LIST, &[])?;
                tracks::fetch_json(ctx, request, "the store listings").await
            };
            let (details, listings, all_tracks) =
                futures::join!(details, listings, tracks::list_tracks(ctx, &edit));
            Ok(EditData {
                details: details?,
                listings: listings?,
                tracks: all_tracks?,
            })
        }),
        reviews_summary(ctx, package),
    );
    let edit = edit?;
    let data = edit.output;

    let mut details = Map::new();
    for key in [
        "defaultLanguage",
        "contactEmail",
        "contactWebsite",
        "contactPhone",
    ] {
        if let Some(value) = data.details.get(key).filter(|v| !v.is_null()) {
            details.insert(key.into(), value.clone());
        }
    }
    let listings: Vec<Value> = data
        .listings
        .get("listings")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .map(|listing| {
            json!({
                "language": listing.get("language"),
                "title": listing.get("title"),
                "shortDescription": listing.get("shortDescription"),
                "fullDescriptionLength": listing
                    .get("fullDescription")
                    .and_then(Value::as_str)
                    .map_or(0, |text| text.chars().count()),
            })
        })
        .collect();
    let mut all_tracks = data.tracks;
    all_tracks.sort_by_key(|track| {
        tracks::track_rank(
            track
                .get("track")
                .and_then(Value::as_str)
                .unwrap_or_default(),
        )
    });
    let track_list: Vec<Value> = all_tracks
        .iter()
        .filter(|track| {
            track
                .get("releases")
                .and_then(Value::as_array)
                .is_some_and(|r| !r.is_empty())
        })
        .map(|track| {
            let mut summary = tracks::summarize_track(track, false);
            // В обзоре — только статус, коды и доля; подробности даёт release_status.
            if let Some(Value::Array(releases)) = summary.get_mut("releases") {
                for release in releases {
                    if let Value::Object(map) = release {
                        map.retain(|key, _| {
                            matches!(
                                key.as_str(),
                                "name" | "status" | "versionCodes" | "rolloutPercent"
                            )
                        });
                    }
                }
            }
            summary
        })
        .collect();

    let mut result = Map::new();
    result.insert("packageName".into(), json!(package));
    result.insert("details".into(), Value::Object(details));
    result.insert("listings".into(), json!(listings));
    result.insert("tracks".into(), json!(track_list));
    match reviews {
        Ok(summary) => {
            result.insert("reviewsLastWeek".into(), summary);
        }
        Err(note) => {
            result.insert("reviewsLastWeek".into(), Value::Null);
            result.insert("notes".into(), json!([note]));
        }
    }
    if let Some(warning) = edit.warning {
        result.insert("warning".into(), json!(warning));
    }
    Ok(Value::Object(result))
}

/// Число отзывов за неделю, средняя оценка и распределение оценок (без текстов). Ошибка —
/// пояснение для `notes`, а не ошибка инструмента.
async fn reviews_summary(ctx: &Context, package: &str) -> Result<Value, String> {
    let request = endpoint(REVIEWS_LIST)
        .and_then(|endpoint| endpoint.request(&[("packageName", package)]))
        .map_err(|err| err.message)?
        .with_query("maxResults", REVIEWS_PAGE_SIZE.to_string());
    let mut ratings: Vec<u64> = Vec::new();
    let mut truncated = false;
    let mut next: Option<ApiRequest> = Some(request);
    let mut pages = 0;
    while let Some(request) = next.take() {
        if pages == REVIEW_PAGES {
            truncated = true;
            break;
        }
        pages += 1;
        let response = ctx
            .api
            .execute_with_limit(request.clone(), tracks::RESPONSE_LIMIT)
            .await
            .map_err(|err| format!("Reviews are not available: {}", edits::api_error(err)))?;
        let body = tracks::json_body(response.body, "the reviews").map_err(|e| e.message)?;
        for review in body
            .get("reviews")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            let rating = review
                .get("comments")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .find_map(|comment| comment.pointer("/userComment/starRating"))
                .and_then(Value::as_u64)
                .filter(|r| (1..=5).contains(r));
            if let Some(rating) = rating {
                ratings.push(rating);
            }
        }
        // У отзывов токен следующей страницы — `tokenPagination.nextPageToken`, параметр — `token`.
        if let Some(token) = body
            .pointer("/tokenPagination/nextPageToken")
            .and_then(Value::as_str)
            .filter(|t| !t.is_empty())
        {
            let mut following = request;
            following.query.retain(|(key, _)| key != "token");
            following.query.push(("token".into(), token.to_owned()));
            next = Some(following);
        }
    }
    let count = ratings.len();
    let average = (count > 0).then(|| {
        let sum: u64 = ratings.iter().sum();
        ((sum as f64 / count as f64) * 100.0).round() / 100.0
    });
    let mut by_rating = Map::new();
    for star in 1..=5u64 {
        by_rating.insert(
            star.to_string(),
            json!(ratings.iter().filter(|r| **r == star).count()),
        );
    }
    Ok(json!({
        "count": count,
        "averageRating": average,
        "byRating": by_rating,
        "truncated": truncated,
    }))
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use serde_json::json;
    use wiremock::matchers::{method, path, query_param};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use super::*;
    use crate::composite::testing::{self, DirFiles};

    const APP: &str = "/androidpublisher/v3/applications/com.example.app";

    fn context(server: &MockServer, packages: &[&str]) -> Context {
        let files = Arc::new(DirFiles::new(&std::env::temp_dir()));
        let mut ctx = testing::context(&server.uri(), AccessLevel::Read, files).unwrap();
        ctx.profile.packages = packages.iter().map(|p| (*p).to_owned()).collect();
        ctx
    }

    async fn mount(server: &MockServer, verb: &str, route: String, body: Value, times: u64) {
        Mock::given(method(verb))
            .and(path(route.clone()))
            .respond_with(ResponseTemplate::new(200).set_body_json(body))
            .expect(times)
            .named(route)
            .mount(server)
            .await;
    }

    #[tokio::test]
    async fn one_app_reads_edit_and_reviews() {
        let server = MockServer::start().await;
        mount(
            &server,
            "POST",
            format!("{APP}/edits"),
            json!({"id": "e1"}),
            1,
        )
        .await;
        mount(
            &server,
            "GET",
            format!("{APP}/edits/e1/details"),
            json!({"defaultLanguage": "en-US", "contactEmail": "support@example.com"}),
            1,
        )
        .await;
        mount(
            &server,
            "GET",
            format!("{APP}/edits/e1/listings"),
            json!({"listings": [{"language": "en-US", "title": "Example", "shortDescription": "Short",
                "fullDescription": "Long text"}]}),
            1,
        )
        .await;
        mount(
            &server,
            "GET",
            format!("{APP}/edits/e1/tracks"),
            json!({"tracks": [
                {"track": "beta", "releases": [{"status": "completed", "versionCodes": ["5"],
                    "releaseNotes": [{"language": "en-US", "text": "x"}]}]},
                {"track": "production", "releases": [{"status": "inProgress", "versionCodes": ["4"],
                    "userFraction": 0.25}]},
                {"track": "alpha"}
            ]}),
            1,
        )
        .await;
        Mock::given(method("DELETE"))
            .and(path(format!("{APP}/edits/e1")))
            .respond_with(ResponseTemplate::new(204))
            .expect(1)
            .mount(&server)
            .await;
        let review = |stars: u64| {
            json!({"reviewId": "r", "authorName": "A",
                "comments": [{"userComment": {"text": "secret text", "starRating": stars}}]})
        };
        Mock::given(method("GET"))
            .and(path(format!("{APP}/reviews")))
            .and(query_param("token", "page2"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"reviews": [review(2)]})))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path(format!("{APP}/reviews")))
            .and(query_param("maxResults", "100"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "reviews": [review(5), review(4)],
                "tokenPagination": {"nextPageToken": "page2"}
            })))
            .up_to_n_times(1)
            .expect(1)
            .mount(&server)
            .await;

        let ctx = context(&server, &[]);
        let out = app_overview(&ctx, json!({"packageName": "com.example.app"}))
            .await
            .unwrap();
        assert_eq!(out["details"]["defaultLanguage"], "en-US");
        assert_eq!(out["listings"][0]["title"], "Example");
        assert_eq!(out["listings"][0]["fullDescriptionLength"], 9);
        assert_eq!(out["tracks"][0]["track"], "production");
        assert_eq!(
            out["tracks"][0]["releases"][0]["rolloutPercent"],
            json!(25.0)
        );
        assert!(
            out["tracks"][1]["releases"][0]
                .get("releaseNotesLanguages")
                .is_none()
        );
        assert_eq!(out["tracks"].as_array().unwrap().len(), 2);
        assert_eq!(out["reviewsLastWeek"]["count"], 3);
        assert_eq!(out["reviewsLastWeek"]["averageRating"], json!(3.67));
        assert_eq!(out["reviewsLastWeek"]["byRating"]["5"], 1);
        assert!(!out.to_string().contains("secret text"));
        assert!(out.get("notes").is_none());
    }

    #[tokio::test]
    async fn lists_apps_from_reporting_and_profile() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/v1beta1/apps:search"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"apps": [
                {"name": "apps/com.example.app", "packageName": "com.example.app",
                 "displayName": "Example"}
            ]})))
            .expect(1)
            .mount(&server)
            .await;
        mount(
            &server,
            "GET",
            format!("{APP}/tracks/production/releases"),
            json!({"releases": [{"releaseName": "1.0",
                "releaseLifecycleState": "RELEASE_LIFECYCLE_STATE_PUBLISHED",
                "activeArtifacts": [{"versionCode": 10}]}]}),
            1,
        )
        .await;
        for track in ["beta", "alpha", "internal"] {
            mount(
                &server,
                "GET",
                format!("{APP}/tracks/{track}/releases"),
                json!({}),
                1,
            )
            .await;
        }
        let other = "/androidpublisher/v3/applications/com.example.other";
        for track in STANDARD_TRACKS {
            Mock::given(method("GET"))
                .and(path(format!("{other}/tracks/{track}/releases")))
                .respond_with(ResponseTemplate::new(404).set_body_json(json!({
                    "error": {"code": 404, "status": "NOT_FOUND", "message": "Track not found"}
                })))
                .expect(1)
                .mount(&server)
                .await;
        }

        let ctx = context(&server, &["com.example.app", "com.example.other"]);
        let out = app_overview(&ctx, json!({})).await.unwrap();
        assert_eq!(out["totalApps"], 2);
        assert_eq!(out["truncated"], false);
        let apps = out["apps"].as_array().unwrap();
        assert_eq!(apps[0]["source"], json!(["reporting", "profile"]));
        assert_eq!(apps[0]["tracks"]["production"][0]["state"], "published");
        assert_eq!(
            apps[0]["tracks"]["production"][0]["versionCodes"],
            json!(["10"])
        );
        assert!(apps[0]["tracks"].get("beta").is_none());
        assert_eq!(apps[1]["packageName"], "com.example.other");
        assert_eq!(apps[1]["tracks"], json!({}));
        // 1 apps.search + 2 приложения × 4 трека.
        assert_eq!(server.received_requests().await.unwrap().len(), 9);
    }

    #[tokio::test]
    async fn max_apps_limits_requests() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/v1beta1/apps:search"))
            .respond_with(ResponseTemplate::new(403).set_body_json(json!({
                "error": {"code": 403, "status": "PERMISSION_DENIED", "message": "denied"}
            })))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({})))
            .mount(&server)
            .await;
        let ctx = context(&server, &["com.a", "com.b", "com.c"]);
        let out = app_overview(&ctx, json!({"maxApps": 1})).await.unwrap();
        assert_eq!(out["apps"].as_array().unwrap().len(), 1);
        assert_eq!(out["truncated"], true);
        assert!(out["notes"][0].as_str().unwrap().contains("denied"));
        assert_eq!(server.received_requests().await.unwrap().len(), 5);

        let empty = context(&server, &[]);
        let err = app_overview(&empty, json!({})).await.unwrap_err();
        assert!(err.message().contains("denied"), "{err}");
    }
}
