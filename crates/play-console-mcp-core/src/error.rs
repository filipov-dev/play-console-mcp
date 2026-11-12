//! Ошибки вызова инструмента.
//!
//! Любая ошибка вызова возвращается MCP-клиенту как `CallToolResult` с `isError: true`
//! и текстом для агента на английском: агент должен понять, что исправить в аргументах
//! или что попросить у пользователя. У всех инструментов сервера (операций, `api_request`,
//! составных) одна и та же ошибка — [`ToolError`].
//!
//! Ключ сервисного аккаунта и access token в тексты ошибок не попадают: [`ApiError`] их не
//! содержит, аргументы инструментов ключа не принимают, а сервер дополнительно вырезает
//! токены клиента и секреты по виду из итогового текста.

use play_console_api::TokenError;
use play_console_api::executor::{ApiError, HttpError};

/// Ошибка вызова инструмента: текст для агента (английский), без секретов.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolError {
    pub message: String,
}

impl ToolError {
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
        }
    }

    /// Текст ошибки для агента.
    pub fn message(&self) -> &str {
        &self.message
    }
}

impl std::fmt::Display for ToolError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for ToolError {}

impl From<ApiError> for ToolError {
    /// Текст исполнителя и подсказка для агента ([`describe_api_error`]).
    fn from(err: ApiError) -> Self {
        // Секреты по виду вырезаются до подсказки; пометка о вырезанном — в конце текста.
        let (err, redactions) = crate::redact::redact_api_error(err);
        let mut message = describe_api_error(&err);
        if let Some(note) = redactions.note() {
            message.push_str("\n\n");
            message.push_str(&note);
        }
        Self::new(message)
    }
}

/// Текст ошибки исполнителя запросов для агента: текст [`ApiError`] (он на английском)
/// и подсказка, что делать дальше.
pub fn describe_api_error(err: &ApiError) -> String {
    match err {
        ApiError::Http(http) => describe_http_error(http),
        ApiError::MissingPathParam(name) => format!("missing path argument `{name}`"),
        ApiError::InvalidPath(detail) => format!(
            "an identifier argument does not form a valid API path ({detail}): empty values, \
             values like `.` or `..` and empty segments are rejected"
        ),
        ApiError::UnknownService(service) => format!(
            "unknown Google API service `{service}`; use one of the services listed in the \
             server instructions"
        ),
        ApiError::InvalidConfig(detail) => {
            // Подробности — для лога: они относятся к настройке сервера.
            tracing::warn!(%detail, "некорректная конфигурация клиента Google Play API");
            "the server is misconfigured (invalid API address or timeouts); ask the user to \
             check the server log"
                .to_owned()
        }
        ApiError::MissingCredentials => "no Google service account key is configured for this \
             server; ask the user to store one as described in the server instructions"
            .to_owned(),
        // Учётные данные не дают области этого API (вход через OAuth-клиент без
        // `--oauth-scope`): совет про новый ключ здесь только запутает.
        ApiError::Token(TokenError::Config(detail)) => format!(
            "the server cannot get an access token for this Google API, so the request was not              sent: {detail}. Ask the user to do this; never ask for credentials in the              conversation"
        ),
        ApiError::Token(detail) => format!(
            "could not get an access token for the stored service account key, so the request \
             was not sent: {detail}. If the key was deleted or disabled in Google Cloud, ask \
             the user to store a new key as described in the server instructions"
        ),
        ApiError::ResponseTooLarge { limit } => format!(
            "the Google API response is larger than {limit} bytes and was not returned. Narrow \
             the request: use a smaller page (`pageSize`, `maxResults`), stricter filters or \
             fewer dimensions and metrics"
        ),
        ApiError::Transport(detail) => format!(
            "could not reach the Google API (network error or timeout); retry later. Details: \
             {detail}"
        ),
        other => other.to_string(),
    }
}

/// Текст ответа Google со статусом не 2xx: статус, ошибка Google и подсказка.
fn describe_http_error(err: &HttpError) -> String {
    let hint = if err.has_reason("SERVICE_DISABLED") || err.has_reason("accessNotConfigured") {
        " The API is not enabled in the Google Cloud project of the service account: ask the \
         user to enable it in the Google Cloud console (APIs & Services) and retry in a few \
         minutes."
    } else {
        match err.status {
            300..=399 => {
                " The resource is served from another host, and redirects outside the API are \
                 not followed."
            }
            400 | 409 | 412 | 422 => {
                " The request was rejected: check the arguments and the request body against \
                 the tool schema (`api_search` with `tool_name` shows it). An edit can be used \
                 only while it is open: if it was committed, deleted or replaced by a newer \
                 edit, open a new one with `create_edit`."
            }
            401 => {
                " The service account key was rejected: it may be deleted or disabled. Ask the \
                 user to store a new key as described in the server instructions; never ask \
                 for the key in the conversation."
            }
            403 => {
                " The service account is not allowed to do this: ask the user to check that it \
                 is invited to the Play Console developer account (Users and permissions) with \
                 the needed permissions for this app, and that the Google Play Android \
                 Developer API is enabled in its Google Cloud project. Firebase App \
                 Distribution tools need the Firebase App Distribution Admin role in the \
                 Firebase project instead."
            }
            404 => {
                " Not found: check the package name and IDs, and that the service account has \
                 access to the app."
            }
            429 => " Rate limited: the API quota is used up for now; retry later.",
            500..=599 => " Google API server error: retry later.",
            _ => "",
        }
    };
    format!("{err}.{hint}")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn http(status: u16, reasons: &[&str]) -> ApiError {
        ApiError::Http(Box::new(HttpError {
            status,
            message: Some("Request had insufficient authentication scopes.".into()),
            error_status: Some("PERMISSION_DENIED".into()),
            reasons: reasons.iter().map(|r| (*r).to_owned()).collect(),
            ..HttpError::default()
        }))
    }

    #[test]
    fn http_errors_have_status_details_and_hint() {
        let text = describe_api_error(&http(403, &[]));
        assert!(text.contains("HTTP 403"), "{text}");
        assert!(text.contains("PERMISSION_DENIED"), "{text}");
        assert!(text.contains("Users and permissions"), "{text}");

        let text = describe_api_error(&http(403, &["SERVICE_DISABLED"]));
        assert!(text.contains("not enabled"), "{text}");

        let text = describe_api_error(&http(401, &[]));
        assert!(text.contains("never ask for the key"), "{text}");
        let text = describe_api_error(&http(400, &[]));
        assert!(text.contains("create_edit"), "{text}");
    }

    #[test]
    fn other_errors() {
        assert_eq!(
            describe_api_error(&ApiError::MissingPathParam("editId".into())),
            "missing path argument `editId`"
        );
        assert!(describe_api_error(&ApiError::InvalidPath("x".into())).contains("valid API path"));
        let text = describe_api_error(&ApiError::ResponseTooLarge { limit: 1024 });
        assert!(text.contains("1024 bytes"), "{text}");
        assert!(
            describe_api_error(&ApiError::Transport("timeout".into()))
                .contains("could not reach the Google API")
        );
        assert!(describe_api_error(&ApiError::MissingCredentials).contains("server instructions"));
        assert_eq!(
            describe_api_error(&ApiError::InvalidRequest("bad".into())),
            "invalid request: bad"
        );
        let text = describe_api_error(&ApiError::Token(TokenError::Config(
            "sign in again with --oauth-scope https://www.googleapis.com/auth/cloud-platform"
                .into(),
        )));
        assert!(text.contains("--oauth-scope"), "{text}");
        assert!(!text.contains("store a new key"), "{text}");
        let err: ToolError = ApiError::InvalidRequest("bad".into()).into();
        assert_eq!(err.message(), "invalid request: bad");
    }
}
