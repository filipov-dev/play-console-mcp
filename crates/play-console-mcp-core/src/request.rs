//! Сборка запроса к API из аргументов инструмента операции.
//!
//! Порядок описан в документации `play_console_api::spec`:
//!
//! - аргументы называются [`ParamDef::name`]; неизвестные отклоняются, обязательные
//!   проверяются, значения приводятся по [`ParamType`] и проверяются по `enum` схемы
//!   операции — всё до отправки запроса;
//! - параметры пути подставляются в шаблон [`OperationDef::path`] (`{name}` — одним
//!   сегментом, `{+name}` — с `/` внутри, без `..` и пустых сегментов);
//! - параметры запроса уходят под [`ParamDef::api_name`]; повторяющиеся
//!   ([`ParamDef::repeated`]) — повтором `?a=1&a=2`, одиночное значение вместо массива
//!   допускается;
//! - тело — аргумент `body` (JSON-объект или строка с ним), отправляется JSON-телом;
//! - запрос уходит на хост сервиса [`OperationDef::api`]: хост задаёт исполнитель;
//! - значение `null` считается непереданным аргументом: некоторые клиенты так передают
//!   необязательные параметры;
//! - операции загрузки (`media_upload`) принимают локальный файл `file` и необязательный
//!   `content_type`, JSON-тело таких операций — метаданные ресурса; операции скачивания
//!   (`media_download`) требуют `save_to`, новый локальный файл. Пути проверяет
//!   [`FilePolicy`] сервера ([`build_call`]).
//!
//! Операции чтения через `POST` (`…:query`, `…:search` Reporting API) можно повторить после
//! ошибки сервера: запрос помечается идемпотентным.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use play_console_api::executor::upload::{OCTET_STREAM, UploadRequest, content_type_accepted};
use play_console_api::executor::{ApiRequest, RequestBody, query_values, render_path};
use play_console_api::spec::{AccessLevel, OperationDef, ParamDef, ParamLocation, ParamType};
use rmcp::model::JsonObject;
use serde_json::Value;

use crate::error::ToolError;
use crate::files::FilePolicy;

/// Аргумент ядра у операций загрузки (`media_upload`): путь к локальному файлу.
pub const FILE_ARG: &str = "file";
/// Аргумент ядра у операций загрузки: тип содержимого файла (необязательный).
pub const CONTENT_TYPE_ARG: &str = "content_type";
/// Аргумент ядра у операций скачивания (`media_download`): новый локальный файл.
pub const SAVE_TO_ARG: &str = "save_to";

/// Принимает ли инструмент операции локальный файл для загрузки ([`FILE_ARG`]).
pub fn takes_file(op: &OperationDef) -> bool {
    op.media_upload.is_some()
}

/// Сохраняет ли инструмент операции ответ в локальный файл ([`SAVE_TO_ARG`], обязателен).
pub fn takes_save_to(op: &OperationDef) -> bool {
    op.media_download
}

/// Аргументы, которые ядро добавляет к аргументам операции (кроме `jq`).
pub fn core_arguments(op: &OperationDef) -> &'static [&'static str] {
    if takes_file(op) {
        &[FILE_ARG, CONTENT_TYPE_ARG]
    } else if takes_save_to(op) {
        &[SAVE_TO_ARG]
    } else {
        &[]
    }
}

/// Что выполнить для вызова инструмента операции.
#[derive(Debug)]
pub enum OperationCall {
    /// Обычный запрос с JSON-ответом (или пустым).
    Request(ApiRequest),
    /// Загрузка локального файла ([`play_console_api::ApiClient::upload`]).
    Upload(UploadRequest),
    /// Скачивание содержимого (`alt=media`) в новый файл
    /// ([`play_console_api::ApiClient::download_to_file`]).
    Download {
        request: ApiRequest,
        save_to: PathBuf,
    },
}

/// Параметры операции из аргументов: значения пути, query и тело.
struct Parts {
    path_values: HashMap<&'static str, String>,
    query: Vec<(String, String)>,
    body: RequestBody,
}

/// Собирает запрос для операции `op` из аргументов инструмента.
///
/// `schema` — схема аргументов инструмента (`input_schema` операции): из неё берутся
/// допустимые значения (`enum`). Аргументы ядра (`file`, `save_to`) здесь не принимаются:
/// вызовы операций с файлами собирает [`build_call`].
pub fn build_request(
    op: &OperationDef,
    schema: &JsonObject,
    args: &JsonObject,
) -> Result<ApiRequest, ToolError> {
    reject_unknown(op, args, &[])?;
    let parts = parts(op, schema, args)?;
    request_from(op, parts)
}

/// Собирает вызов инструмента операции, в том числе загрузку и скачивание файла: пути
/// `file` и `save_to` проверяет политика файлов сервера.
pub fn build_call(
    op: &OperationDef,
    schema: &JsonObject,
    args: &JsonObject,
    files: &FilePolicy,
) -> Result<OperationCall, ToolError> {
    reject_unknown(op, args, core_arguments(op))?;
    let text_arg = |name: &str| -> Result<Option<&str>, ToolError> {
        match args.get(name).filter(|value| !value.is_null()) {
            None => Ok(None),
            Some(Value::String(text)) if text.trim().is_empty() => Ok(None),
            Some(Value::String(text)) => Ok(Some(text.trim())),
            Some(other) => Err(ToolError::new(format!(
                "argument `{name}` must be a string, got {}",
                kind(other)
            ))),
        }
    };
    if takes_file(op) {
        let file = text_arg(FILE_ARG)?;
        let content_type = text_arg(CONTENT_TYPE_ARG)?;
        let parts = parts(op, schema, args)?;
        let Some(file) = file else {
            return Err(ToolError::new(format!(
                "missing required argument(s): `{FILE_ARG}` (the path of the local file to \
                 upload)"
            )));
        };
        let path = files
            .check_read(file)
            .map_err(|err| ToolError::new(format!("argument `{FILE_ARG}`: {err}")))?;
        return upload_request(op, parts, path, content_type).map(OperationCall::Upload);
    }
    if takes_save_to(op) {
        let save_to = text_arg(SAVE_TO_ARG)?;
        let parts = parts(op, schema, args)?;
        let Some(save_to) = save_to else {
            return Err(ToolError::new(format!(
                "missing required argument(s): `{SAVE_TO_ARG}` (the path of a new local file \
                 for the downloaded content)"
            )));
        };
        let save_to = files
            .check_write(save_to)
            .map_err(|err| ToolError::new(format!("argument `{SAVE_TO_ARG}`: {err}")))?;
        let request = request_from(op, parts)?;
        return Ok(OperationCall::Download { request, save_to });
    }
    let parts = parts(op, schema, args)?;
    request_from(op, parts).map(OperationCall::Request)
}

/// Загрузка файла `file` (канонический путь) в операцию: пути загрузки — из описания медиа
/// операции, query — параметры операции, JSON-тело операции — метаданные ресурса
/// (`playcustomapp.accounts.customApps.create`, `appstoreappsreview.upload*`); с
/// метаданными загрузка всегда resumable.
fn upload_request(
    op: &OperationDef,
    parts: Parts,
    file: PathBuf,
    content_type: Option<&str>,
) -> Result<UploadRequest, ToolError> {
    let accept: Vec<String> = op
        .media_upload
        .map(|def| def.accept.iter().map(|s| (*s).to_owned()).collect())
        .unwrap_or_default();
    let content_type = match content_type {
        Some(given) => given.to_owned(),
        None => guess_content_type(&file, &accept),
    };
    let Parts {
        path_values,
        query,
        body,
    } = parts;
    let mut request = UploadRequest::for_operation(
        op,
        |name| path_values.get(name).cloned(),
        file,
        content_type,
    )?;
    for (key, value) in query {
        request = request.with_query(key, value);
    }
    if let RequestBody::Json(body) = body {
        // `json_body` допускает строку с JSON-объектом: метаданные нужны объектом.
        let metadata = match body {
            Value::String(text) => serde_json::from_str(&text).map_err(|err| {
                ToolError::new(format!("argument `body` is not a valid JSON object: {err}"))
            })?,
            other => other,
        };
        request = request.with_metadata(metadata);
    }
    Ok(request)
}

/// Тип содержимого по расширению файла; если он не подходит под `accept` операции —
/// первый конкретный тип из `accept`, иначе `application/octet-stream`.
pub fn guess_content_type(file: &Path, accept: &[String]) -> String {
    let ext = file
        .extension()
        .and_then(|ext| ext.to_str())
        .map(str::to_ascii_lowercase);
    let guessed = match ext.as_deref() {
        Some("apk") => Some("application/vnd.android.package-archive"),
        Some("aab" | "obb" | "zip" | "so" | "txt" | "map") => Some(OCTET_STREAM),
        Some("png") => Some("image/png"),
        Some("jpg" | "jpeg") => Some("image/jpeg"),
        Some("webp") => Some("image/webp"),
        Some("gif") => Some("image/gif"),
        Some("pdf") => Some("application/pdf"),
        _ => None,
    };
    if let Some(guessed) = guessed.filter(|guessed| content_type_accepted(guessed, accept)) {
        return guessed.to_owned();
    }
    accept
        .iter()
        .find(|pattern| !pattern.contains('*'))
        .cloned()
        .unwrap_or_else(|| OCTET_STREAM.to_owned())
}

/// Значения пути, query и тело из аргументов: обязательные есть, значения приведены к типам
/// и входят в `enum`.
fn parts(op: &OperationDef, schema: &JsonObject, args: &JsonObject) -> Result<Parts, ToolError> {
    let present = |name: &str| args.get(name).is_some_and(|value| !value.is_null());
    let missing: Vec<String> = op
        .params
        .iter()
        .filter(|param| param.required && !present(param.name))
        .map(|param| format!("`{}`", param.name))
        .collect();
    if !missing.is_empty() {
        return Err(ToolError::new(format!(
            "missing required argument(s): {}",
            missing.join(", ")
        )));
    }

    let mut parts = Parts {
        path_values: HashMap::new(),
        query: Vec::new(),
        body: RequestBody::Empty,
    };
    for param in op.params {
        let Some(value) = args.get(param.name).filter(|value| !value.is_null()) else {
            continue;
        };
        check_enum(schema, param, value)?;
        match param.location {
            ParamLocation::Path => {
                parts
                    .path_values
                    .insert(param.api_name, scalar(param, value)?);
            }
            ParamLocation::Query => {
                for item in query_param(param, value)? {
                    parts.query.push((param.api_name.to_owned(), item));
                }
            }
            ParamLocation::Body => parts.body = RequestBody::Json(json_body(param, value)?),
        }
    }
    Ok(parts)
}

fn request_from(op: &OperationDef, parts: Parts) -> Result<ApiRequest, ToolError> {
    let path = render_path(op.path, |name| parts.path_values.get(name).cloned())?;
    let mut request = ApiRequest::new(op.api, op.method, path);
    request.query = parts.query;
    request.body = parts.body;
    // Чтение через POST (`…:query`) ничего не меняет: его можно повторить после 5xx.
    request.idempotent = op.method.is_idempotent() || op.access == AccessLevel::Read;
    Ok(request)
}

/// Проверяет фиксированный аргумент пользовательского инструмента (`tools.toml`): аргумент
/// есть у операции, не `null`, значение приводится к типу параметра и входит в `enum` — те
/// же проверки, что при вызове, но при загрузке файла.
pub fn check_fixed_argument(
    op: &OperationDef,
    schema: &JsonObject,
    name: &str,
    value: &Value,
) -> Result<(), ToolError> {
    let Some(param) = op.params.iter().find(|param| param.name == name) else {
        return Err(ToolError::new(format!(
            "operation `{}` has no argument `{name}`; its arguments: {}",
            op.tool_name,
            argument_names(op)
                .iter()
                .map(|name| format!("`{name}`"))
                .collect::<Vec<_>>()
                .join(", ")
        )));
    };
    if value.is_null() {
        return Err(ToolError::new(format!(
            "argument `{name}` cannot be fixed to null; remove it to leave it to the agent"
        )));
    }
    check_enum(schema, param, value)?;
    match param.location {
        ParamLocation::Path => scalar(param, value).map(|_| ()),
        ParamLocation::Query => query_param(param, value).map(|_| ()),
        ParamLocation::Body => json_body(param, value).map(|_| ()),
    }
}

/// Логическое значение аргумента ядра.
pub fn boolean(name: &str, value: &Value) -> Result<bool, ToolError> {
    match value {
        Value::Bool(b) => Ok(*b),
        Value::String(s) if s.trim().eq_ignore_ascii_case("true") => Ok(true),
        Value::String(s) if s.trim().eq_ignore_ascii_case("false") => Ok(false),
        other => Err(ToolError::new(format!(
            "argument `{name}` must be a boolean, got {}",
            kind(other)
        ))),
    }
}

/// Имена аргументов инструмента операции.
pub fn argument_names(op: &OperationDef) -> Vec<&'static str> {
    op.params.iter().map(|param| param.name).collect()
}

fn reject_unknown(
    op: &OperationDef,
    args: &JsonObject,
    extra: &[&'static str],
) -> Result<(), ToolError> {
    let mut names = argument_names(op);
    names.extend_from_slice(extra);
    let unknown: Vec<String> = args
        .keys()
        .filter(|key| !names.contains(&key.as_str()))
        .map(|key| format!("`{key}`"))
        .collect();
    if unknown.is_empty() {
        return Ok(());
    }
    let allowed = if names.is_empty() {
        "none".to_owned()
    } else {
        names
            .iter()
            .map(|name| format!("`{name}`"))
            .collect::<Vec<_>>()
            .join(", ")
    };
    // Частая ошибка — поля тела на верхнем уровне аргументов вместо `body`.
    let hint = if names.contains(&"body") {
        " (fields of the request body go inside the `body` object)"
    } else {
        ""
    };
    Err(ToolError::new(format!(
        "unknown argument(s) {}{hint}; allowed arguments: {allowed}",
        unknown.join(", ")
    )))
}

/// Допустимые значения параметра из схемы инструмента: `enum` свойства или его `items`.
fn allowed_values<'a>(schema: &'a JsonObject, name: &str) -> Option<&'a Vec<Value>> {
    let property = schema.get("properties")?.get(name)?;
    property
        .get("enum")
        .or_else(|| property.get("items").and_then(|items| items.get("enum")))
        .and_then(Value::as_array)
}

fn check_enum(schema: &JsonObject, param: &ParamDef, value: &Value) -> Result<(), ToolError> {
    if param.location == ParamLocation::Body {
        return Ok(());
    }
    let Some(allowed) = allowed_values(schema, param.name) else {
        return Ok(());
    };
    let items: Vec<&Value> = match value {
        Value::Array(items) => items.iter().collect(),
        other => vec![other],
    };
    for item in items {
        // Числа и логические значения сравниваются текстом: `enum` бывает и у них.
        let matches = allowed
            .iter()
            .any(|candidate| candidate == item || text(candidate) == text(item));
        if !matches {
            let list: Vec<String> = allowed.iter().map(Value::to_string).collect();
            return Err(ToolError::new(format!(
                "argument `{}`: {} is not an allowed value; allowed values: {}",
                param.name,
                item,
                list.join(", ")
            )));
        }
    }
    Ok(())
}

fn text(value: &Value) -> Option<String> {
    match value {
        Value::String(s) => Some(s.clone()),
        Value::Number(n) => Some(n.to_string()),
        Value::Bool(b) => Some(b.to_string()),
        _ => None,
    }
}

/// Значение path- или query-параметра строкой.
fn scalar(param: &ParamDef, value: &Value) -> Result<String, ToolError> {
    let invalid = |expected: &str| {
        ToolError::new(format!(
            "argument `{}` must be {expected}, got {}",
            param.name,
            kind(value)
        ))
    };
    match param.value_type {
        ParamType::Integer => match value {
            Value::Number(n) if n.is_i64() || n.is_u64() => Ok(n.to_string()),
            Value::String(s) if is_integer(s.trim()) => Ok(s.trim().to_owned()),
            _ => Err(invalid("an integer (a number or a string of digits)")),
        },
        ParamType::Number => match value {
            Value::Number(n) => Ok(n.to_string()),
            Value::String(s) if s.trim().parse::<f64>().is_ok_and(f64::is_finite) => {
                Ok(s.trim().to_owned())
            }
            _ => Err(invalid("a number")),
        },
        ParamType::Boolean => match value {
            Value::Bool(b) => Ok(b.to_string()),
            Value::String(s) if s.trim().eq_ignore_ascii_case("true") => Ok("true".to_owned()),
            Value::String(s) if s.trim().eq_ignore_ascii_case("false") => Ok("false".to_owned()),
            _ => Err(invalid("a boolean")),
        },
        // Строки и элементы массивов: числа принимаем их текстовой записью — в Google API
        // int64 передаются строками (`orderId`, `versionCode`), а агенты часто шлют числа.
        ParamType::String | ParamType::Array => match value {
            Value::String(s) => Ok(s.clone()),
            Value::Number(n) => Ok(n.to_string()),
            Value::Bool(b) => Ok(b.to_string()),
            _ => Err(invalid("a string")),
        },
        ParamType::Object => Err(invalid("a string")),
    }
}

/// Значения query-параметра: массив повторяющегося параметра — несколькими значениями,
/// одиночное значение допустимо.
fn query_param(param: &ParamDef, value: &Value) -> Result<Vec<String>, ToolError> {
    match value {
        Value::Array(items) if param.repeated || param.value_type == ParamType::Array => {
            for item in items {
                scalar(param, item)?;
            }
            query_values(param.api_name, value).map_err(|_| {
                ToolError::new(format!(
                    "argument `{}`: array items must be strings, numbers or booleans",
                    param.name
                ))
            })
        }
        _ => scalar(param, value).map(|item| vec![item]),
    }
}

/// JSON-тело. Строка с JSON-объектом допускается: исполнитель разберёт её и отправит
/// объектом (некоторые клиенты передают тело строкой).
fn json_body(param: &ParamDef, value: &Value) -> Result<Value, ToolError> {
    let parsed = match value {
        Value::String(text) => serde_json::from_str::<Value>(text).ok(),
        other => Some(other.clone()),
    };
    if matches!(parsed, Some(Value::Object(_))) {
        return Ok(value.clone());
    }
    Err(ToolError::new(format!(
        "argument `{}` must be a JSON object (the request body, see the tool schema), got {}",
        param.name,
        kind(value)
    )))
}

fn is_integer(s: &str) -> bool {
    let digits = s.strip_prefix('-').unwrap_or(s);
    !digits.is_empty() && digits.chars().all(|c| c.is_ascii_digit())
}

/// Вид JSON-значения для сообщений.
pub fn kind(value: &Value) -> &'static str {
    match value {
        Value::Null => "null",
        Value::Bool(_) => "a boolean",
        Value::Number(_) => "a number",
        Value::String(_) => "a string",
        Value::Array(_) => "an array",
        Value::Object(_) => "an object",
    }
}

#[cfg(test)]
mod tests {
    use play_console_api::HttpMethod;
    use play_console_api::spec::find;
    use serde_json::json;

    use super::*;

    fn op(name: &str) -> &'static OperationDef {
        find(name).unwrap_or_else(|| panic!("нет операции {name}"))
    }

    fn schema(op: &OperationDef) -> JsonObject {
        serde_json::from_str(op.input_schema).unwrap()
    }

    fn build(name: &str, args: Value) -> Result<ApiRequest, ToolError> {
        let op = op(name);
        let Value::Object(args) = args else {
            panic!("не объект");
        };
        build_request(op, &schema(op), &args)
    }

    #[test]
    fn path_and_query_parameters() {
        let request = build(
            "list_reviews",
            json!({"packageName": "com.example.app", "maxResults": 10, "token": "t1", "translationLanguage": null}),
        )
        .unwrap();
        assert_eq!(request.service, "androidpublisher");
        assert_eq!(request.method, HttpMethod::Get);
        assert_eq!(
            request.path,
            "/androidpublisher/v3/applications/com.example.app/reviews"
        );
        assert_eq!(
            request.query,
            vec![
                ("maxResults".to_owned(), "10".to_owned()),
                ("token".to_owned(), "t1".to_owned())
            ]
        );
        assert!(request.idempotent);
    }

    #[test]
    fn reserved_expansion_and_read_posts() {
        let request = build(
            "query_crash_rate",
            json!({"name": "apps/com.example.app/crashRateMetricSet", "body": {"metrics": ["crashRate"]}}),
        )
        .unwrap();
        assert_eq!(request.service, "playdeveloperreporting");
        assert_eq!(
            request.path,
            "/v1beta1/apps/com.example.app/crashRateMetricSet:query"
        );
        assert_eq!(request.method, HttpMethod::Post);
        // Чтение через POST можно повторить после ошибки сервера.
        assert!(request.idempotent);
        assert!(matches!(request.body, RequestBody::Json(ref b) if b["metrics"][0] == "crashRate"));

        // `..` и пустые сегменты в `{+name}` отклоняются.
        for name in ["apps/../x", "apps//x", "/apps/x"] {
            assert!(
                build("query_crash_rate", json!({"name": name, "body": {}})).is_err(),
                "{name}"
            );
        }
        // Обычный параметр пути — один сегмент.
        let request = build(
            "get_edit",
            json!({"packageName": "com.example.app", "editId": "a/b"}),
        )
        .unwrap();
        assert!(request.path.ends_with("/edits/a%2Fb"), "{}", request.path);
    }

    #[test]
    fn writes_are_not_idempotent_by_default() {
        let request = build(
            "create_edit",
            json!({"packageName": "com.example.app", "body": "{}"}),
        )
        .unwrap();
        assert_eq!(request.method, HttpMethod::Post);
        assert!(!request.idempotent);
    }

    #[test]
    fn rejects_bad_arguments() {
        let cases = [
            (json!({}), "missing required argument(s): `packageName`"),
            (
                json!({"packageName": "com.example.app", "title": "x"}),
                "unknown argument(s) `title`",
            ),
            (
                json!({"packageName": "com.example.app", "maxResults": "ten"}),
                "must be an integer",
            ),
            (
                json!({"packageName": {"a": 1}}),
                "`packageName` must be a string",
            ),
        ];
        for (args, expected) in cases {
            let err = build("list_reviews", args.clone()).unwrap_err();
            assert!(err.message().contains(expected), "{args}: {err}");
        }
        let err = build(
            "create_edit",
            json!({"packageName": "com.example.app", "body": [1]}),
        )
        .unwrap_err();
        assert!(err.message().contains("JSON object"), "{err}");
        let err = build(
            "patch_edit_track",
            json!({"packageName": "p", "editId": "1", "track": "beta", "releases": []}),
        )
        .unwrap_err();
        assert!(err.message().contains("inside the `body` object"), "{err}");
    }

    #[test]
    fn repeated_parameters_and_enums() {
        // Ищем операцию с повторяющимся параметром запроса и проверяем повтор `?a=1&a=2`.
        let Some(op) = play_console_api::spec::operations().iter().find(|op| {
            op.params_in(ParamLocation::Query)
                .any(|p| p.repeated && p.value_type == ParamType::Array)
                && op.params_in(ParamLocation::Body).next().is_none()
        }) else {
            return;
        };
        let param = op
            .params_in(ParamLocation::Query)
            .find(|p| p.repeated)
            .unwrap();
        let mut args = JsonObject::new();
        for required in op.params.iter().filter(|p| p.required) {
            args.insert(required.name.to_owned(), json!("x"));
        }
        let schema = schema(op);
        let values: Vec<Value> = match allowed_values(&schema, param.name) {
            Some(allowed) => allowed.iter().take(2).cloned().collect(),
            None => vec![json!("a"), json!("b")],
        };
        args.insert(param.name.to_owned(), Value::Array(values.clone()));
        let request = build_request(op, &schema, &args).unwrap();
        let sent: Vec<&str> = request
            .query
            .iter()
            .filter(|(k, _)| k == param.api_name)
            .map(|(_, v)| v.as_str())
            .collect();
        assert_eq!(sent.len(), values.len(), "{}", op.tool_name);
        if allowed_values(&schema, param.name).is_some() {
            args.insert(param.name.to_owned(), json!(["NOT_A_VALUE"]));
            let err = build_request(op, &schema, &args).unwrap_err();
            assert!(err.message().contains("not an allowed value"), "{err}");
        }
    }

    /// Обязательные аргументы операции: первое допустимое значение `enum` или `"1"`.
    fn required_args(op: &OperationDef) -> JsonObject {
        let schema = schema(op);
        let mut args = JsonObject::new();
        for param in op.params.iter().filter(|p| p.required) {
            let value = allowed_values(&schema, param.name)
                .and_then(|allowed| allowed.first().cloned())
                .unwrap_or_else(|| json!("1"));
            args.insert(param.name.to_owned(), value);
        }
        args
    }

    fn call(op: &OperationDef, args: &JsonObject, files: &FilePolicy) -> OperationCall {
        build_call(op, &schema(op), args, files).unwrap_or_else(|err| panic!("{err}"))
    }

    #[test]
    fn uploads_take_a_local_file() {
        let dir = tempfile::tempdir().unwrap();
        let files = FilePolicy::new(&[dir.path().to_path_buf()]).unwrap();
        let file = dir.path().join("payload.bin");
        std::fs::write(&file, b"data").unwrap();
        let canonical = file.canonicalize().unwrap();

        let uploads: Vec<&OperationDef> = play_console_api::spec::operations()
            .iter()
            .filter(|op| takes_file(op))
            .collect();
        assert!(uploads.len() >= 8, "{}", uploads.len());
        for op in uploads {
            let mut args = required_args(op);
            args.insert(FILE_ARG.to_owned(), json!(file.to_str().unwrap()));
            let OperationCall::Upload(request) = call(op, &args, &files) else {
                panic!("{}: not an upload", op.tool_name);
            };
            assert_eq!(request.file, canonical, "{}", op.tool_name);
            assert!(
                request.simple_path.starts_with("/upload/"),
                "{}: {}",
                op.tool_name,
                request.simple_path
            );
            assert!(
                !request.simple_path.contains('{'),
                "{}",
                request.simple_path
            );
            assert!(!request.content_type.is_empty(), "{}", op.tool_name);

            // Без файла — понятная ошибка до запроса.
            args.remove(FILE_ARG);
            let err = build_call(op, &schema(op), &args, &files).unwrap_err();
            assert!(err.message().contains("`file`"), "{err}");
        }
    }

    #[test]
    fn upload_content_type_and_metadata() {
        let dir = tempfile::tempdir().unwrap();
        let files = FilePolicy::new(&[dir.path().to_path_buf()]).unwrap();
        let image = dir.path().join("icon.png");
        std::fs::write(&image, b"png").unwrap();

        let op = op("upload_edit_image");
        let mut args = required_args(op);
        args.insert(FILE_ARG.to_owned(), json!(image.to_str().unwrap()));
        let OperationCall::Upload(request) = call(op, &args, &files) else {
            panic!("not an upload");
        };
        assert_eq!(request.content_type, "image/png");
        assert!(request.metadata.is_none());
        args.insert(CONTENT_TYPE_ARG.to_owned(), json!("image/jpeg"));
        let OperationCall::Upload(request) = call(op, &args, &files) else {
            panic!("not an upload");
        };
        assert_eq!(request.content_type, "image/jpeg");

        // Приватное приложение: JSON-тело операции — метаданные загрузки.
        let apk = dir.path().join("app.apk");
        std::fs::write(&apk, b"apk").unwrap();
        let op = self::op("create_account_custom_app");
        let mut args = required_args(op);
        args.insert(FILE_ARG.to_owned(), json!(apk.to_str().unwrap()));
        args.insert(
            "body".to_owned(),
            json!(r#"{"title": "Field app", "languageCode": "en_US"}"#),
        );
        let OperationCall::Upload(request) = call(op, &args, &files) else {
            panic!("not an upload");
        };
        assert_eq!(
            request.content_type,
            "application/vnd.android.package-archive"
        );
        assert_eq!(
            request.metadata,
            Some(json!({"title": "Field app", "languageCode": "en_US"}))
        );

        // Файл вне разрешённых каталогов и чужие аргументы отклоняются.
        args.insert(FILE_ARG.to_owned(), json!("/definitely/not/allowed.apk"));
        let err = build_call(op, &schema(op), &args, &files).unwrap_err();
        assert!(err.message().contains("argument `file`"), "{err}");
        args.insert(FILE_ARG.to_owned(), json!(apk.to_str().unwrap()));
        args.insert(SAVE_TO_ARG.to_owned(), json!("out.json"));
        let err = build_call(op, &schema(op), &args, &files).unwrap_err();
        assert!(err.message().contains("save_to"), "{err}");
    }

    #[test]
    fn downloads_need_a_new_file() {
        let dir = tempfile::tempdir().unwrap();
        let files = FilePolicy::new(&[dir.path().to_path_buf()]).unwrap();
        let downloads: Vec<&OperationDef> = play_console_api::spec::operations()
            .iter()
            .filter(|op| takes_save_to(op))
            .collect();
        assert!(downloads.len() >= 2, "{}", downloads.len());
        for op in downloads {
            let mut args = required_args(op);
            let err = build_call(op, &schema(op), &args, &files).unwrap_err();
            assert!(err.message().contains("`save_to`"), "{err}");

            let target = dir.path().join(format!("{}.apk", op.tool_name));
            args.insert(SAVE_TO_ARG.to_owned(), json!(target.to_str().unwrap()));
            let OperationCall::Download { request, save_to } = call(op, &args, &files) else {
                panic!("{}: not a download", op.tool_name);
            };
            assert_eq!(save_to.file_name(), target.file_name());
            assert!(!request.path.contains('{'), "{}", request.path);

            // Существующий файл не перезаписывается.
            std::fs::write(&target, b"old").unwrap();
            let err = build_call(op, &schema(op), &args, &files).unwrap_err();
            assert!(err.message().contains("argument `save_to`"), "{err}");
        }
    }

    #[test]
    fn plain_operations_reject_file_arguments() {
        let files = FilePolicy::disabled();
        let op = op("list_reviews");
        let mut args = required_args(op);
        assert!(matches!(call(op, &args, &files), OperationCall::Request(_)));
        args.insert(FILE_ARG.to_owned(), json!("x.bin"));
        let err = build_call(op, &schema(op), &args, &files).unwrap_err();
        assert!(err.message().contains("file"), "{err}");
    }

    #[test]
    fn content_type_guess_follows_accept() {
        let any = vec!["*/*".to_owned()];
        assert_eq!(
            guess_content_type(Path::new("a.APK"), &any),
            "application/vnd.android.package-archive"
        );
        assert_eq!(guess_content_type(Path::new("a.aab"), &any), OCTET_STREAM);
        let images = vec!["image/png".to_owned(), "image/jpeg".to_owned()];
        assert_eq!(
            guess_content_type(Path::new("a.jpg"), &images),
            "image/jpeg"
        );
        assert_eq!(
            guess_content_type(Path::new("a.tiff"), &images),
            "image/png"
        );
        assert_eq!(guess_content_type(Path::new("noext"), &[]), OCTET_STREAM);
    }
}
