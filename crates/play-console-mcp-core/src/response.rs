//! Представление ответа API в результате инструмента.
//!
//! - JSON без следующей страницы — компактный JSON ответа как есть;
//! - JSON со следующей страницей — `{"result": <ответ>, "pagination": {"next_page_token",
//!   "pass_as"}}`: агент сразу видит токен следующей страницы и аргумент, в котором его
//!   передать (`pageToken`, `token` у старых методов Android Publisher или `body.pageToken`
//!   у запросов `…:query` Reporting API), не разбирая ответ. Токен ищется по
//!   [`OperationDef::pagination`] (`nextPageToken` или `tokenPagination.nextPageToken`);
//! - текст — как есть;
//! - сохранённый файл — `{"saved_to", "bytes", "content_type"}`;
//! - двоичное содержимое агенту не отдаётся: только размер и тип;
//! - пустое тело — `{"status"}`.

use play_console_api::executor::{ApiResponse, NEXT_PAGE_TOKEN, PAGE_TOKEN, ResponseBody};
use play_console_api::spec::{OperationDef, ParamLocation};
use rmcp::model::{CallToolResult, ContentBlock, JsonObject};
use serde_json::{Map, Value, json};

use crate::error::ToolError;

/// Поле обёртки с выдачей страницами.
pub const PAGINATION: &str = "pagination";

/// Поле ответа старых методов Android Publisher с токеном следующей страницы.
const TOKEN_PAGINATION: &str = "/tokenPagination/nextPageToken";

/// Аргумент со страницей у запросов с телом (`…:query` Reporting API).
const BODY_PAGE_TOKEN: &str = "body.pageToken";

/// Выдача страницами: токен следующей страницы и куда его передать.
///
/// `op` — операция запроса (если известна), `schema` — схема её аргументов. Без операции
/// (`api_request` по неизвестному пути) токен ищется в обоих известных полях ответа.
pub fn pagination(
    op: Option<&OperationDef>,
    schema: Option<&JsonObject>,
    body: &Value,
) -> Option<Map<String, Value>> {
    let token_at = |pointer: &str| {
        body.pointer(pointer)
            .and_then(Value::as_str)
            .filter(|token| !token.is_empty())
            .map(str::to_owned)
    };
    let next_page = format!("/{NEXT_PAGE_TOKEN}");
    let (token, pass_as) = match op.and_then(|op| op.pagination) {
        Some(def) => (token_at(def.response_field)?, def.request_param.to_owned()),
        None => {
            if let Some(token) = token_at(&next_page) {
                let in_body = match op {
                    Some(op) => {
                        op.params_in(ParamLocation::Body).next().is_some()
                            && schema.is_some_and(body_takes_page_token)
                    }
                    None => false,
                };
                let pass_as = if in_body {
                    BODY_PAGE_TOKEN.to_owned()
                } else {
                    PAGE_TOKEN.to_owned()
                };
                (token, pass_as)
            } else {
                (token_at(TOKEN_PAGINATION)?, "token".to_owned())
            }
        }
    };
    let mut page = Map::new();
    page.insert("next_page_token".to_owned(), Value::String(token));
    page.insert("pass_as".to_owned(), Value::String(pass_as));
    let mut extra = Map::new();
    extra.insert(PAGINATION.to_owned(), Value::Object(page));
    Some(extra)
}

/// Есть ли в схеме тела инструмента поле `pageToken`.
fn body_takes_page_token(schema: &JsonObject) -> bool {
    schema
        .get("properties")
        .and_then(|properties| properties.get("body"))
        .and_then(|body| body.get("properties"))
        .and_then(|properties| properties.get(PAGE_TOKEN))
        .is_some()
}

/// Оборачивает JSON-результат в `{"result", ...extra}`, если есть что добавить.
pub fn wrap(result: Value, extra: Option<Map<String, Value>>) -> Value {
    match extra {
        None => result,
        Some(extra) => {
            let mut wrapped = Map::new();
            wrapped.insert("result".to_owned(), result);
            wrapped.extend(extra);
            Value::Object(wrapped)
        }
    }
}

/// Текст успешного ответа без JSON-тела (см. описание модуля). JSON-ответы проходят
/// постобработку сервера.
pub fn response_text(response: &ApiResponse) -> String {
    match &response.body {
        ResponseBody::Json(value) => value.to_string(),
        ResponseBody::Text(text) => text.clone(),
        ResponseBody::SavedToFile {
            path,
            bytes,
            content_type,
        } => json!({
            "saved_to": path.display().to_string(),
            "bytes": bytes,
            "content_type": content_type,
        })
        .to_string(),
        // Двоичное содержимое (APK, отчёты) агенту не отдаётся.
        ResponseBody::Binary {
            bytes,
            content_type,
        } => json!({
            "status": response.status,
            "bytes": bytes.len(),
            "content_type": content_type,
            "note": "binary content is not returned to the agent",
        })
        .to_string(),
        ResponseBody::Empty => json!({"status": response.status}).to_string(),
    }
}

/// Успешный результат инструмента.
pub fn success(text: String) -> CallToolResult {
    CallToolResult::success(vec![ContentBlock::text(text)])
}

/// Результат инструмента с `isError: true`.
pub fn failure(err: &ToolError) -> CallToolResult {
    CallToolResult::error(vec![ContentBlock::text(err.message())])
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use play_console_api::spec::find;

    use super::*;

    fn response(body: ResponseBody) -> ApiResponse {
        ApiResponse {
            status: 204,
            body,
            next_page_token: None,
        }
    }

    fn schema(op: &OperationDef) -> JsonObject {
        serde_json::from_str(op.input_schema).unwrap()
    }

    #[test]
    fn formats_bodies() {
        assert_eq!(
            response_text(&response(ResponseBody::Text("plain".into()))),
            "plain"
        );
        assert_eq!(
            response_text(&response(ResponseBody::Empty)),
            r#"{"status":204}"#
        );
        let saved = response_text(&response(ResponseBody::SavedToFile {
            path: PathBuf::from("/tmp/app.apk"),
            bytes: 42,
            content_type: Some("application/vnd.android.package-archive".into()),
        }));
        assert!(
            saved.contains(r#""saved_to":"/tmp/app.apk""#) && saved.contains(r#""bytes":42"#),
            "{saved}"
        );
        let binary = response_text(&response(ResponseBody::Binary {
            bytes: vec![1, 2, 3],
            content_type: None,
        }));
        assert!(
            binary.contains("\"bytes\":3") && binary.contains("not returned"),
            "{binary}"
        );
    }

    #[test]
    fn finds_the_next_page_token() {
        let reviews = find("list_reviews").unwrap();
        let body = json!({"reviews": [], "tokenPagination": {"nextPageToken": "T2"}});
        let extra = pagination(Some(reviews), Some(&schema(reviews)), &body).unwrap();
        assert_eq!(
            Value::Object(extra),
            json!({"pagination": {"next_page_token": "T2", "pass_as": "token"}})
        );
        assert!(pagination(Some(reviews), None, &json!({"reviews": []})).is_none());
        assert!(
            pagination(
                Some(reviews),
                None,
                &json!({"tokenPagination": {"nextPageToken": ""}})
            )
            .is_none()
        );

        // Запросы `…:query` Reporting API: токен передаётся в теле.
        let query = find("query_crash_rate").unwrap();
        let extra = pagination(
            Some(query),
            Some(&schema(query)),
            &json!({"rows": [], "nextPageToken": "Q2"}),
        )
        .unwrap();
        assert_eq!(extra["pagination"]["pass_as"], "body.pageToken");

        // Неизвестная операция (`api_request`): по полю ответа.
        let extra = pagination(None, None, &json!({"nextPageToken": "N"})).unwrap();
        assert_eq!(extra["pagination"]["pass_as"], "pageToken");
        let extra = pagination(
            None,
            None,
            &json!({"tokenPagination": {"nextPageToken": "N"}}),
        )
        .unwrap();
        assert_eq!(extra["pagination"]["pass_as"], "token");
    }

    #[test]
    fn wraps_only_when_needed() {
        assert_eq!(wrap(json!({"a": 1}), None), json!({"a": 1}));
        let mut extra = Map::new();
        extra.insert("pagination".into(), json!({"next_page_token": "x"}));
        assert_eq!(
            wrap(json!({"a": 1}), Some(extra)),
            json!({"result": {"a": 1}, "pagination": {"next_page_token": "x"}})
        );
    }

    #[test]
    fn error_result_is_flagged() {
        let result = failure(&ToolError::new("boom"));
        assert_eq!(result.is_error, Some(true));
        assert_eq!(success("ok".into()).is_error, Some(false));
    }
}
