//! Инструмент `api_request`: запрос к любому пути API Google Play из снимков.
//!
//! Нужен для операций без своего инструмента (исключённые операции, наборы, которые не
//! включены) и для случаев, когда агенту проще собрать запрос самому.
//!
//! Правила:
//!
//! - `service` — сервис из спецификации (`androidpublisher`, `playdeveloperreporting`,
//!   `gamesConfiguration`, `gamesManagement`, `playcustomapp`); без него сервис определяется
//!   по началу пути. Хост сервиса задаёт исполнитель: облачное хранилище и другие хосты
//!   через `api_request` недоступны.
//! - `path` — относительный путь от корня хоста (`/androidpublisher/v3/…`, `/v1beta1/…`),
//!   query можно дописать после `?` или передать объектом `query`. Полные адреса, `..`,
//!   `//` и прочее, что не проходит проверку пути исполнителя, отклоняются: запрос не уходит
//!   на другой хост.
//! - Заголовков аргументы не принимают: `Authorization` (access token профиля) добавляет
//!   исполнитель, и переопределить его нельзя; параметры query с учётными данными
//!   (`access_token`, `key`, `oauth_token`) тоже отклоняются.
//! - Загрузка и скачивание содержимого файлов (`/upload/…`, `uploadType`, `alt=media`) —
//!   инструментами операций с аргументами `file` и `save_to` и составными инструментами:
//!   загрузке нужен протокол Google (простой или resumable), скачиванию — потоковая запись.
//! - Уровень доступа — по операции, которой соответствует запрос (включая исключённые
//!   операции), иначе по методу ([`crate::routes`]). Запрос выше уровня сервера отклоняется
//!   с объяснением, что его разрешает. Наборы инструментов `api_request` не ограничивают.
//! - Тело — `body` (JSON-объект) или `body_file` (локальный JSON-файл по [`FilePolicy`]).
//! - `save_to` — сохранить JSON-ответ (после вырезания секретов) в новый локальный файл
//!   вместо возврата агенту; с `jq` не сочетается.

use std::path::PathBuf;
use std::sync::Arc;

use percent_encoding::percent_decode_str;
use play_console_api::executor::{ApiRequest, RequestBody, query_values};
use play_console_api::path::validate_relative_path;
use play_console_api::spec::{AccessLevel, HttpMethod, apis, find_api};
use rmcp::model::{JsonObject, Tool};
use serde_json::{Value, json};

use crate::error::ToolError;
use crate::files::FilePolicy;
use crate::jq::add_jq_argument;
use crate::registry::{access_hint, access_name, access_verb, annotations};
use crate::request::{SAVE_TO_ARG, kind};
use crate::routes::{RouteMatch, route, service_for_path};

/// Имя инструмента.
pub const API_REQUEST_TOOL: &str = "api_request";

/// Наибольший размер `body_file`.
pub const MAX_BODY_FILE_BYTES: u64 = 4 * 1024 * 1024;

const ARGS: &[&str] = &[
    "method",
    "service",
    "path",
    "query",
    "body",
    "body_file",
    SAVE_TO_ARG,
];

/// Параметры query, которыми можно было бы передать другие учётные данные.
const CREDENTIAL_PARAMS: &[&str] = &["access_token", "oauth_token", "key", "bearer_token"];

/// Параметры query загрузки файлов.
const UPLOAD_PARAMS: &[&str] = &["uploadtype", "upload_id", "upload_protocol"];

/// Описание инструмента; аннотации — по максимальному уровню сервера.
pub fn api_request_tool(max_access: AccessLevel, local_files: bool) -> Tool {
    let methods: Vec<&str> = match max_access {
        AccessLevel::Read => vec!["GET (and read-only POST such as Reporting API `:query`)"],
        AccessLevel::Write => vec!["GET", "POST", "PATCH", "PUT"],
        AccessLevel::Destructive => vec!["GET", "POST", "PATCH", "PUT", "DELETE"],
    };
    let services: Vec<&str> = apis().iter().map(|api| api.slug).collect();
    let schema = json!({
        "type": "object",
        "additionalProperties": false,
        "required": ["path"],
        "properties": {
            "method": {
                "type": "string",
                "enum": ["GET", "POST", "PATCH", "PUT", "DELETE"],
                "description": "HTTP method. Default GET."
            },
            "service": {
                "type": "string",
                "enum": services,
                "description": "Google API service of the path. Default: detected from the \
                    path (`/androidpublisher/v3/...` is androidpublisher, `/v1beta1/...` is \
                    playdeveloperreporting, `/games/v1configuration/...` is gamesConfiguration, \
                    `/games/v1management/...` is gamesManagement, `/playcustomapp/v1/...` is \
                    playcustomapp, `/v1/projects/...` is firebaseappdistribution, \
                    `/v1/developerAccounts/...` is androiddeveloperconsole)."
            },
            "path": {
                "type": "string",
                "description": "API path relative to the service host, as in the operation \
                    templates of `api_search`, for example \
                    `/androidpublisher/v3/applications/com.example.app/reviews` or \
                    `/v1beta1/apps/com.example.app/crashRateMetricSet:query`. Query may follow \
                    `?`. Full URLs are not accepted."
            },
            "query": {
                "type": "object",
                "description": "Query parameters: `{\"maxResults\": 50, \"pageToken\": \"...\"}`. \
                    Arrays are sent as repeated parameters.",
                "additionalProperties": {"type": ["string", "number", "boolean", "array"]}
            },
            "body": {
                "type": "object",
                "description": "JSON request body."
            }
        }
    });
    let mut schema = match schema {
        Value::Object(map) => map,
        _ => JsonObject::new(),
    };
    if local_files && let Some(Value::Object(properties)) = schema.get_mut("properties") {
        properties.insert(
            "body_file".to_owned(),
            json!({
                "type": "string",
                "description": "Path of a local JSON file with the request body (a JSON \
                    object), inside the directories allowed by the server. Use instead of \
                    `body` for large bodies."
            }),
        );
        properties.insert(
            SAVE_TO_ARG.to_owned(),
            json!({
                "type": "string",
                "description": "Save the JSON response to this new local file (inside the \
                    allowed directories; existing files are never overwritten) instead of \
                    returning it; the result reports the path and size. Credentials are \
                    removed from the saved response too. Not together with `jq`."
            }),
        );
    }
    add_jq_argument(&mut schema);
    let description = format!(
        "Call any Google Play API path (Android Publisher, Play Developer Reporting, Play Games \
         Services configuration and management, Play Custom App Publishing, Firebase App \
         Distribution, Android Developer Console) within this \
         server's access level ({}: {}). Use it for operations without a dedicated tool \
         (`api_search` finds them, including excluded ones) and for toolsets that are not \
         enabled. Prefer the dedicated tool when one is registered: it validates arguments and \
         documents the schema. The access level is taken from the operation the request \
         matches; requests above the server's level are rejected. Authorization is added by \
         the server and cannot be overridden; only relative paths of the Google Play APIs are \
         accepted. File uploads and downloads (`/upload/...`, `alt=media`) are done by the \
         operation tools with `file` or `save_to` and by composite tools, not here. `jq` \
         filters a JSON response (not together with `save_to`).",
        access_name(max_access),
        methods.join(", "),
    );
    let mut tool = Tool::new(API_REQUEST_TOOL, description, Arc::new(schema));
    tool.title = Some("Google Play API request".to_owned());
    tool.annotations = Some(annotations("Google Play API request", max_access, None));
    tool
}

/// Подготовленный запрос `api_request`.
#[derive(Debug)]
pub struct Prepared {
    pub request: ApiRequest,
    pub matched: Option<RouteMatch>,
    pub access: AccessLevel,
    /// JSON-ответ сохранить в этот новый файл (путь проверен [`FilePolicy::check_write`]).
    pub save_to: Option<PathBuf>,
}

/// Проверяет аргументы и собирает запрос. Пути `body_file` и `save_to` проверяет `files`.
pub fn prepare(
    args: &JsonObject,
    max_access: AccessLevel,
    files: &FilePolicy,
) -> Result<Prepared, ToolError> {
    let unknown: Vec<String> = args
        .keys()
        .filter(|key| !ARGS.contains(&key.as_str()))
        .map(|key| format!("`{key}`"))
        .collect();
    if !unknown.is_empty() {
        let hint = if unknown.iter().any(|k| {
            let k = k.to_ascii_lowercase();
            k.contains("header") || k.contains("auth") || k.contains("token")
        }) {
            " (headers and credentials cannot be set: the server adds Authorization itself)"
        } else if unknown
            .iter()
            .any(|k| k.contains("file") || k.contains("save"))
        {
            " (files are uploaded and downloaded by the operation tools with `file` or \
             `save_to` and by composite tools, not by `api_request`)"
        } else {
            ""
        };
        return Err(ToolError::new(format!(
            "unknown argument(s) {}{hint}; allowed arguments: {}",
            unknown.join(", "),
            ARGS.iter()
                .map(|a| format!("`{a}`"))
                .collect::<Vec<_>>()
                .join(", ")
        )));
    }
    let get = |name: &str| args.get(name).filter(|v| !v.is_null());
    let text = |name: &str| -> Result<Option<&str>, ToolError> {
        match get(name) {
            None => Ok(None),
            Some(Value::String(s)) => Ok(Some(s.trim())),
            Some(other) => Err(ToolError::new(format!(
                "argument `{name}` must be a string, got {}",
                kind(other)
            ))),
        }
    };
    let method = match text("method")? {
        None => HttpMethod::Get,
        Some(m) => parse_method(m)?,
    };
    let Some(raw_path) = text("path")? else {
        return Err(ToolError::new(
            "argument `path` is required: an API path relative to the service host, such as \
             `/androidpublisher/v3/applications/com.example.app/reviews`",
        ));
    };
    if raw_path.contains("://") || raw_path.starts_with("//") {
        return Err(ToolError::new(
            "`path` must be a path relative to the API host (`/androidpublisher/v3/...`, \
             `/v1beta1/...`), not a URL: requests go only to the Google Play API hosts",
        ));
    }
    let (path, inline) = match raw_path.split_once('?') {
        Some((path, query)) => (path, parse_query(query)?),
        None => (raw_path, Vec::new()),
    };
    validate_relative_path(path).map_err(ToolError::from)?;
    if path
        .trim_start_matches('/')
        .split('/')
        .next()
        .is_some_and(|first| {
            let first = percent_decode_str(first).decode_utf8_lossy();
            first.eq_ignore_ascii_case("upload") || first.eq_ignore_ascii_case("resumable")
        })
    {
        return Err(ToolError::new(
            "uploads (`/upload/...` paths) need a local file: use the operation tool with a \
             `file` argument (for example `upload_edit_bundle`) or a composite tool such as \
             `bundle_upload`; find them with `api_search`",
        ));
    }

    let detected = service_for_path(path);
    let service = match text("service")? {
        Some(name) => {
            let Some(api) = find_api(name) else {
                return Err(ToolError::new(format!(
                    "unknown service `{name}`; use one of: {}",
                    service_names()
                )));
            };
            if let Some(detected) = detected.filter(|d| *d != api.slug) {
                return Err(ToolError::new(format!(
                    "the path `{path}` belongs to service `{detected}`, not `{}`; pass \
                     `service: \"{detected}\"` or omit `service`",
                    api.slug
                )));
            }
            api.slug
        }
        None => detected.ok_or_else(|| {
            ToolError::new(format!(
                "cannot tell the service of `{path}`: start the path with the service prefix \
                 (`/androidpublisher/v3/`, `/v1beta1/`, `/games/v1configuration/`, \
                 `/games/v1management/`, `/playcustomapp/v1/`, `/v1/projects/` for Firebase App \
                 Distribution, `/v1/developerAccounts/` for the Android Developer Console) or \
                 pass `service` ({})",
                service_names()
            ))
        })?,
    };

    let mut request = ApiRequest::new(service, method, path);
    request.query = inline;
    if let Some(query) = get("query") {
        request.query.extend(query_object(query)?);
    }
    check_query(&request.query)?;

    // Уровень доступа — по операции, которой соответствует путь.
    let route = route(service, method, &request.path).map_err(ToolError::new)?;
    if !max_access.allows(route.access) {
        return Err(ToolError::new(format!(
            "`{} {}` {} data in Google Play and needs {} access, but the server runs with {} \
             access. Ask the user to {} if this change is intended",
            method.as_str(),
            request.path,
            access_verb(route.access),
            access_name(route.access),
            access_name(max_access),
            access_hint(route.access),
        )));
    }

    let body = match (get("body"), get("body_file")) {
        (Some(_), Some(_)) => {
            return Err(ToolError::new(
                "pass either `body` or `body_file`, not both",
            ));
        }
        (Some(body), None) => Some(parse_body(body)?),
        (None, Some(Value::String(file))) => Some(read_body_file(file, files)?),
        (None, Some(other)) => {
            return Err(ToolError::new(format!(
                "argument `body_file` must be a path to a local JSON file, got {}",
                kind(other)
            )));
        }
        (None, None) => None,
    };
    if let Some(body) = body {
        if method == HttpMethod::Get {
            return Err(ToolError::new("a GET request cannot have a body"));
        }
        request.body = RequestBody::Json(body);
    }
    let save_to = match get(SAVE_TO_ARG) {
        None => None,
        Some(Value::String(path)) => Some(
            files
                .check_write(path.trim())
                .map_err(|err| ToolError::new(format!("argument `{SAVE_TO_ARG}`: {err}")))?,
        ),
        Some(other) => {
            return Err(ToolError::new(format!(
                "argument `{SAVE_TO_ARG}` must be a path to a new local file, got {}",
                kind(other)
            )));
        }
    };
    // Операции чтения через `POST` (`…:query`) можно повторить после 5xx.
    request.idempotent = method.is_idempotent() || route.access == AccessLevel::Read;

    Ok(Prepared {
        request,
        matched: route.matched,
        access: route.access,
        save_to,
    })
}

fn read_body_file(path: &str, files: &FilePolicy) -> Result<Value, ToolError> {
    let checked = files
        .check_read(path.trim())
        .map_err(|err| ToolError::new(format!("argument `body_file`: {err}")))?;
    let size = std::fs::metadata(&checked)
        .map_err(|err| {
            ToolError::new(format!("argument `body_file`: cannot read `{path}`: {err}"))
        })?
        .len();
    if size > MAX_BODY_FILE_BYTES {
        return Err(ToolError::new(format!(
            "argument `body_file`: `{path}` is larger than {MAX_BODY_FILE_BYTES} bytes"
        )));
    }
    let text = std::fs::read_to_string(&checked).map_err(|err| {
        ToolError::new(format!("argument `body_file`: cannot read `{path}`: {err}"))
    })?;
    match serde_json::from_str::<Value>(&text) {
        Ok(value @ Value::Object(_)) => Ok(value),
        Ok(_) => Err(ToolError::new(format!(
            "argument `body_file`: `{path}` must contain a JSON object"
        ))),
        Err(err) => Err(ToolError::new(format!(
            "argument `body_file`: `{path}` is not valid JSON: {err}"
        ))),
    }
}

/// Сохраняет JSON-ответ в новый файл `target` (проверенный [`FilePolicy::check_write`]).
/// Файл создаётся с `create_new`; после создания проверяется, что каталог не подменили.
pub async fn write_json_file(target: &std::path::Path, text: &str) -> Result<u64, ToolError> {
    use tokio::io::AsyncWriteExt;

    let parent = target
        .parent()
        .ok_or_else(|| ToolError::new("`save_to` has no parent directory"))?;
    let mut file = tokio::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(target)
        .await
        .map_err(|err| {
            ToolError::new(format!(
                "cannot create `{}`: {err} (existing files are never overwritten)",
                target.display()
            ))
        })?;
    let same_dir = tokio::fs::canonicalize(parent)
        .await
        .is_ok_and(|canonical| canonical == parent);
    if !same_dir {
        let _ = tokio::fs::remove_file(target).await;
        return Err(ToolError::new(
            "the directory of `save_to` changed while the file was being created; nothing was \
             saved",
        ));
    }
    let written = async {
        file.write_all(text.as_bytes()).await?;
        file.flush().await
    }
    .await;
    if let Err(err) = written {
        drop(file);
        let _ = tokio::fs::remove_file(target).await;
        return Err(ToolError::new(format!(
            "cannot write `{}`: {err}",
            target.display()
        )));
    }
    Ok(text.len() as u64)
}

fn service_names() -> String {
    apis()
        .iter()
        .map(|api| format!("`{}`", api.slug))
        .collect::<Vec<_>>()
        .join(", ")
}

fn parse_method(method: &str) -> Result<HttpMethod, ToolError> {
    match method.to_ascii_uppercase().as_str() {
        "GET" => Ok(HttpMethod::Get),
        "POST" => Ok(HttpMethod::Post),
        "PATCH" => Ok(HttpMethod::Patch),
        "PUT" => Ok(HttpMethod::Put),
        "DELETE" => Ok(HttpMethod::Delete),
        other => Err(ToolError::new(format!(
            "unsupported method `{other}`; use GET, POST, PATCH, PUT or DELETE"
        ))),
    }
}

/// Query из строки после `?`: пары `ключ=значение`, percent-кодирование раскрывается.
fn parse_query(query: &str) -> Result<Vec<(String, String)>, ToolError> {
    let decode = |text: &str| {
        percent_decode_str(&text.replace('+', " "))
            .decode_utf8()
            .map(|cow| cow.into_owned())
            .map_err(|_| ToolError::new("the query string of `path` is not valid UTF-8"))
    };
    query
        .split('&')
        .filter(|pair| !pair.is_empty())
        .map(|pair| {
            let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
            Ok((decode(key)?, decode(value)?))
        })
        .collect()
}

/// Query из объекта: массивы — повторяющиеся параметры.
fn query_object(value: &Value) -> Result<Vec<(String, String)>, ToolError> {
    let Value::Object(map) = value else {
        return Err(ToolError::new(format!(
            "argument `query` must be an object of query parameters, got {}",
            kind(value)
        )));
    };
    let mut pairs = Vec::new();
    for (key, value) in map {
        for text in query_values(key, value).map_err(ToolError::from)? {
            pairs.push((key.clone(), text));
        }
    }
    Ok(pairs)
}

/// Отклоняет параметры с учётными данными, загрузку и скачивание файлов.
fn check_query(query: &[(String, String)]) -> Result<(), ToolError> {
    for (key, value) in query {
        let lower = key.trim().to_ascii_lowercase();
        if CREDENTIAL_PARAMS.contains(&lower.as_str()) {
            return Err(ToolError::new(format!(
                "query parameter `{key}` is not accepted: credentials are added by the server \
                 and cannot be passed in requests"
            )));
        }
        if UPLOAD_PARAMS.contains(&lower.as_str()) {
            return Err(ToolError::new(format!(
                "query parameter `{key}` is not accepted: uploads need a local file and are \
                 done by the operation tools with `file` and by composite tools of this server"
            )));
        }
        if lower == "alt" && !value.trim().eq_ignore_ascii_case("json") {
            return Err(ToolError::new(
                "only JSON responses are returned by `api_request` (`alt=json`); file \
                 downloads (`alt=media`) are done by the operation tools with `save_to` (such as \
                 `download_generated_apk`) and by composite tools such as `apk_download`",
            ));
        }
    }
    Ok(())
}

fn parse_body(value: &Value) -> Result<Value, ToolError> {
    let parsed = match value {
        Value::String(text) => serde_json::from_str::<Value>(text).ok(),
        other => Some(other.clone()),
    };
    match parsed {
        Some(object @ Value::Object(_)) => Ok(object),
        _ => Err(ToolError::new(format!(
            "argument `body` must be a JSON object (the request body), got {}",
            kind(value)
        ))),
    }
}

#[cfg(test)]
mod tests {
    use play_console_api::executor::{ANDROIDPUBLISHER, PLAYDEVELOPERREPORTING};

    use super::*;

    fn args(value: Value) -> JsonObject {
        match value {
            Value::Object(map) => map,
            _ => panic!("не объект"),
        }
    }

    fn prepare_with(value: Value, access: AccessLevel) -> Result<Prepared, ToolError> {
        prepare(&args(value), access, &FilePolicy::disabled())
    }

    #[test]
    fn relative_paths_and_query() {
        let prepared = prepare_with(
            json!({
                "path": "/androidpublisher/v3/applications/com.example.app/reviews?maxResults=5&translationLanguage=ru%2DRU",
                "query": {"token": "T1", "productIds": ["a", "b"]}
            }),
            AccessLevel::Read,
        )
        .unwrap();
        assert_eq!(prepared.request.service, ANDROIDPUBLISHER);
        assert_eq!(prepared.request.method, HttpMethod::Get);
        assert_eq!(
            prepared.request.path,
            "/androidpublisher/v3/applications/com.example.app/reviews"
        );
        assert_eq!(
            prepared.request.query,
            vec![
                ("maxResults".to_owned(), "5".to_owned()),
                ("translationLanguage".to_owned(), "ru-RU".to_owned()),
                ("productIds".to_owned(), "a".to_owned()),
                ("productIds".to_owned(), "b".to_owned()),
                ("token".to_owned(), "T1".to_owned()),
            ]
        );
        assert!(
            matches!(prepared.matched, Some(RouteMatch::Operation(op)) if op.tool_name == "list_reviews")
        );

        // Сервис Reporting определяется по пути; чтение через POST разрешено без записи.
        let prepared = prepare_with(
            json!({
                "method": "post",
                "path": "/v1beta1/apps/com.example.app/crashRateMetricSet:query",
                "body": {"metrics": ["crashRate"]}
            }),
            AccessLevel::Read,
        )
        .unwrap();
        assert_eq!(prepared.request.service, PLAYDEVELOPERREPORTING);
        assert_eq!(prepared.access, AccessLevel::Read);
        assert!(prepared.request.idempotent);
        assert!(matches!(prepared.request.body, RequestBody::Json(_)));
    }

    #[test]
    fn rejects_foreign_and_unsafe_paths() {
        for path in [
            "https://example.com/androidpublisher/v3/applications/a/reviews",
            "https://androidpublisher.googleapis.com/androidpublisher/v3/applications/a/reviews",
            "//example.com/androidpublisher/v3/applications",
            "/androidpublisher/v3/../v3/applications/a/reviews",
            "/androidpublisher/v3/applications/%2e%2e/x",
            "/androidpublisher//v3/applications",
            "androidpublisher/v3/applications/a/reviews",
            "/storage/v1/b/bucket/o",
            "/upload/androidpublisher/v3/applications/a/edits/e/bundles",
        ] {
            let err = prepare_with(json!({ "path": path }), AccessLevel::Destructive).unwrap_err();
            assert!(!err.message().is_empty(), "{path}");
        }
        let reviews = "/androidpublisher/v3/applications/a/reviews";
        for args in [
            json!({"path": reviews, "headers": {"Authorization": "Bearer x"}}),
            json!({"path": reviews, "authorization": "Bearer x"}),
        ] {
            let err = prepare_with(args, AccessLevel::Read).unwrap_err();
            assert!(err.message().contains("cannot be set"), "{err}");
        }
        for query in [
            json!({"access_token": "x"}),
            json!({"key": "x"}),
            json!({"alt": "media"}),
            json!({"uploadType": "media"}),
        ] {
            let err = prepare_with(json!({"path": reviews, "query": query}), AccessLevel::Read)
                .unwrap_err();
            assert!(
                err.message().contains("not accepted") || err.message().contains("alt=media"),
                "{err}"
            );
        }
        let err = prepare_with(
            json!({"path": format!("{reviews}?access_token=x")}),
            AccessLevel::Read,
        )
        .unwrap_err();
        assert!(err.message().contains("credentials"), "{err}");
        // Сервис не из спецификации и путь чужого сервиса.
        let err = prepare_with(
            json!({"path": reviews, "service": "storage"}),
            AccessLevel::Read,
        )
        .unwrap_err();
        assert!(err.message().contains("unknown service"), "{err}");
        let err = prepare_with(
            json!({"path": reviews, "service": "playdeveloperreporting"}),
            AccessLevel::Read,
        )
        .unwrap_err();
        assert!(
            err.message()
                .contains("belongs to service `androidpublisher`"),
            "{err}"
        );
    }

    #[test]
    fn path_normalization_does_not_lower_the_access_level() {
        // Подтверждение покупки и публикация edit — уровень удаления; запись пути, которую
        // API приведёт к ним, не проходит по уровню записи.
        let token = "/androidpublisher/v3/applications/a/purchases/products/p/tokens/t";
        let edit = "/androidpublisher/v3/applications/a/edits/e1";
        for path in [
            format!("{token}:acknowledge;"),
            format!("{token}:acknowledge;x=1"),
            format!("{token}:acknowledge%3B"),
            format!("{token}:acknowledge%20"),
            format!("{edit}:commit;"),
            format!("{edit}:commit%253B"),
            format!("{edit}:commit.json"),
            "/androidpublishe%2572/v3/applications/a/edits/e1:commit".to_owned(),
        ] {
            let result = prepare_with(
                json!({"method": "POST", "path": path, "body": {}}),
                AccessLevel::Write,
            );
            assert!(result.is_err(), "{path}");
        }
        // Неизвестный путь с подозрительным сегментом отклоняется при любом уровне.
        let err = prepare_with(
            json!({"method": "POST", "path": "/games/v1management/unknownThings%20", "body": {}}),
            AccessLevel::Destructive,
        )
        .unwrap_err();
        assert!(err.message().contains("cannot be checked"), "{err}");
    }

    #[test]
    fn access_comes_from_the_operation() {
        let edits = "/androidpublisher/v3/applications/com.example.app/edits";
        let err =
            prepare_with(json!({"method": "POST", "path": edits}), AccessLevel::Read).unwrap_err();
        assert!(err.message().contains("`write` access"), "{err}");
        assert!(prepare_with(json!({"method": "POST", "path": edits}), AccessLevel::Write).is_ok());
        let err = prepare_with(
            json!({"method": "POST", "path": format!("{edits}/e1:commit")}),
            AccessLevel::Write,
        )
        .unwrap_err();
        assert!(err.message().contains("`destructive` access"), "{err}");
        // Исключённая (устаревшая) операция — по её уровню.
        let err = prepare_with(
            json!({"method": "POST", "path": "/androidpublisher/v3/applications/a/purchases/subscriptions/s/tokens/t:defer"}),
            AccessLevel::Write,
        )
        .unwrap_err();
        assert!(err.message().contains("`destructive` access"), "{err}");
        // Неизвестный путь — по методу.
        let err = prepare_with(
            json!({"method": "DELETE", "path": "/androidpublisher/v3/applications/a/unknownThings/1"}),
            AccessLevel::Write,
        )
        .unwrap_err();
        assert!(err.message().contains("`destructive` access"), "{err}");
        let prepared = prepare_with(
            json!({"method": "PATCH", "path": "/games/v1management/unknownThings/1", "body": {}}),
            AccessLevel::Write,
        )
        .unwrap();
        assert_eq!(prepared.access, AccessLevel::Write);
        assert!(prepared.matched.is_none());
        assert!(!prepared.request.idempotent);
    }

    #[test]
    fn bodies() {
        let edits = "/androidpublisher/v3/applications/a/edits";
        let err = prepare_with(json!({"path": edits, "body": {}}), AccessLevel::Write).unwrap_err();
        assert!(
            err.message().contains("GET request cannot have a body"),
            "{err}"
        );
        let err = prepare_with(
            json!({"method": "POST", "path": edits, "body": [1]}),
            AccessLevel::Write,
        )
        .unwrap_err();
        assert!(err.message().contains("JSON object"), "{err}");
        let prepared = prepare_with(
            json!({"method": "POST", "path": edits, "body": "{\"a\": 1}"}),
            AccessLevel::Write,
        )
        .unwrap();
        assert!(matches!(prepared.request.body, RequestBody::Json(ref v) if v["a"] == 1));
        let err = prepare_with(
            json!({"method": "TRACE", "path": edits}),
            AccessLevel::Write,
        )
        .unwrap_err();
        assert!(err.message().contains("unsupported method"), "{err}");
    }

    #[test]
    fn tool_annotations_follow_server_access() {
        for (access, read_only, destructive) in [
            (AccessLevel::Read, Some(true), None),
            (AccessLevel::Write, Some(false), Some(false)),
            (AccessLevel::Destructive, Some(false), Some(true)),
        ] {
            let tool = api_request_tool(access, true);
            let a = tool.annotations.unwrap();
            assert_eq!(
                (a.read_only_hint, a.destructive_hint),
                (read_only, destructive)
            );
            assert!(tool.input_schema["properties"].get("service").is_some());
            assert!(tool.input_schema["properties"].get("headers").is_none());
            assert!(tool.input_schema["properties"].get("body_file").is_some());
        }
        let tool = api_request_tool(AccessLevel::Read, false);
        assert!(tool.input_schema["properties"].get("body_file").is_none());
        assert!(tool.input_schema["properties"].get(SAVE_TO_ARG).is_none());
    }

    #[test]
    fn body_files_and_save_to() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        std::fs::write(root.join("body.json"), r#"{"a": 1}"#).unwrap();
        std::fs::write(root.join("list.json"), "[1]").unwrap();
        let files = FilePolicy::new(std::slice::from_ref(&root)).unwrap();
        let edits = "/androidpublisher/v3/applications/com.example.app/edits";
        let with_files = |value: Value| prepare(&args(value), AccessLevel::Write, &files);

        let body_file = root.join("body.json").display().to_string();
        let prepared =
            with_files(json!({"method": "POST", "path": edits, "body_file": body_file})).unwrap();
        assert!(matches!(prepared.request.body, RequestBody::Json(ref v) if v["a"] == 1));
        let err = with_files(
            json!({"method": "POST", "path": edits, "body_file": body_file, "body": {}}),
        )
        .unwrap_err();
        assert!(err.message().contains("not both"), "{err}");
        let list = root.join("list.json").display().to_string();
        let err =
            with_files(json!({"method": "POST", "path": edits, "body_file": list})).unwrap_err();
        assert!(err.message().contains("JSON object"), "{err}");
        let err = with_files(json!({"method": "POST", "path": edits, "body_file": "/etc/hosts"}))
            .unwrap_err();
        assert!(err.message().contains("body_file"), "{err}");

        let target = root.join("reviews.json");
        let prepared = with_files(json!({
            "path": "/androidpublisher/v3/applications/com.example.app/reviews",
            "save_to": target.display().to_string()
        }))
        .unwrap();
        assert_eq!(prepared.save_to, Some(target));
        let err = with_files(json!({
            "path": "/androidpublisher/v3/applications/com.example.app/reviews",
            "save_to": body_file
        }))
        .unwrap_err();
        assert!(err.message().contains("save_to"), "{err}");

        // Без локальных файлов любой путь отклоняется.
        let err = prepare_with(
            json!({"method": "POST", "path": edits, "body_file": "body.json"}),
            AccessLevel::Write,
        )
        .unwrap_err();
        assert!(err.message().contains("body_file"), "{err}");
    }

    #[tokio::test]
    async fn json_files_are_created_once() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().canonicalize().unwrap().join("out.json");
        assert_eq!(write_json_file(&target, "{}").await.unwrap(), 2);
        let err = write_json_file(&target, "{}").await.unwrap_err();
        assert!(err.message().contains("never overwritten"), "{err}");
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "{}");
    }
}
