//! Помощник edits: транзакция изменений приложения в Google Play Developer API.
//!
//! Листинг, треки и релизы, изображения и сборки меняются только внутри edit:
//! `edits.insert` → операции с `editId` → `edits.validate` → `edits.commit` (или
//! `edits.delete`). Составной инструмент передаёт свои шаги замыканием в [`run`], а
//! помощник:
//!
//! 1. открывает edit для `packageName` ([`INSERT`]);
//! 2. выполняет шаги; запросы внутри edit строятся через [`Edit::request`], ошибки API
//!    шагов переводятся в текст для агента через [`api_error`];
//! 3. проверяет edit ([`VALIDATE`]);
//! 4. коммитит его ([`COMMIT`]) только если вызывающий попросил commit и уровень доступа
//!    сервера — `Destructive` (commit публикует изменения). `changesNotSentForReview`
//!    передаётся, только если вызывающий задал его явно. Иначе проверенный edit остаётся
//!    открытым, и агент получает его id, срок действия и что делать дальше
//!    ([`EditOutcome::next_step`]);
//! 5. при ошибке любого шага (шаги, `validate`, `commit`) удаляет edit ([`DELETE`]). Ошибка
//!    удаления не скрывает основную ошибку и не теряется: она дописывается после неё.
//!
//! У приложения одновременно может быть только один действующий edit: новый `edits.insert`
//! (другим инструментом, человеком в Play Console или другим клиентом API) делает прежний
//! недействительным. Такую ошибку помощник распознаёт ([`is_edit_conflict`]) и объясняет
//! агенту; инструментам с edit стоит добавить в описание [`TOOL_DESCRIPTION_NOTE`].
//!
//! Пути операций берутся из таблицы спецификации по `operationId` ([`super::endpoint`]).

use std::future::Future;
use std::time::{SystemTime, UNIX_EPOCH};

use play_console_api::{
    AccessLevel,
    executor::{ApiError, ApiRequest, ResponseBody},
};
use serde_json::{Map, Value, json};

use super::{Context, ToolError, endpoint};

/// `operationId` открытия edit.
pub const INSERT: &str = "androidpublisher.edits.insert";
/// `operationId` проверки edit.
pub const VALIDATE: &str = "androidpublisher.edits.validate";
/// `operationId` публикации edit.
pub const COMMIT: &str = "androidpublisher.edits.commit";
/// `operationId` удаления edit.
pub const DELETE: &str = "androidpublisher.edits.delete";

/// Предупреждение для описаний инструментов, которые работают через edit (английский).
pub const TOOL_DESCRIPTION_NOTE: &str = "The tool works in an edit: it opens one, applies the \
changes, validates them and commits only when `commit` is true and the server allows \
destructive actions; otherwise it returns the validated edit's id. Google Play keeps one \
active edit per app: opening an edit discards an uncommitted edit that another tool or a \
person in Play Console is working on, so do not run edit tools for the same app in parallel.";

/// Как работать с edit: приложение и просьба вызывающего о commit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EditOptions {
    pub package_name: String,
    /// Вызывающий просит опубликовать изменения. Выполняется только при уровне
    /// `Destructive`; иначе edit остаётся проверенным и открытым.
    pub commit: bool,
    /// Параметр `changesNotSentForReview` у commit; `None` — не передаётся (поведение
    /// Google по умолчанию: изменения отправляются на проверку).
    pub changes_not_sent_for_review: Option<bool>,
}

impl EditOptions {
    /// Настройки из аргументов составного инструмента: `packageName` (обязателен),
    /// `commit` (по умолчанию `false`), `changesNotSentForReview` (необязателен). Свойства
    /// схемы — [`schema_properties`].
    pub fn from_args(args: &Value) -> Result<Self, ToolError> {
        let package_name = args
            .get("packageName")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|name| !name.is_empty())
            .ok_or_else(|| ToolError::new("`packageName` is required"))?;
        let flag = |name: &str| -> Result<Option<bool>, ToolError> {
            match args.get(name) {
                None | Some(Value::Null) => Ok(None),
                Some(Value::Bool(value)) => Ok(Some(*value)),
                Some(_) => Err(ToolError::new(format!("`{name}` must be a boolean"))),
            }
        };
        Ok(Self {
            package_name: package_name.to_owned(),
            commit: flag("commit")?.unwrap_or(false),
            changes_not_sent_for_review: flag("changesNotSentForReview")?,
        })
    }
}

/// Свойства JSON Schema для аргументов [`EditOptions::from_args`]: `packageName`, `commit`,
/// `changesNotSentForReview`. Инструмент добавляет их к своим и делает `packageName`
/// обязательным.
pub fn schema_properties() -> Map<String, Value> {
    let properties = json!({
        "packageName": {
            "type": "string",
            "description": "Package name of the app, for example `com.example.app`."
        },
        "commit": {
            "type": "boolean",
            "description": "Commit the edit after validation, which publishes the changes on \
                Google Play. Works only when the server has destructive access; \
                otherwise the validated edit is left open and its \
                id is returned. Default: false. Ask the user before committing."
        },
        "changesNotSentForReview": {
            "type": "boolean",
            "description": "Passed to the commit: true keeps the changes out of review until \
                they are sent for review in Play Console. Set it only when the user asked, \
                or when the commit fails because the changes cannot be sent for review \
                automatically."
        }
    });
    match properties {
        Value::Object(map) => map,
        _ => Map::new(),
    }
}

/// Открытый edit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Edit {
    pub package_name: String,
    /// `id` edit из ответа `edits.insert`.
    pub id: String,
    /// `expiryTimeSeconds`: до какого момента (Unix time, секунды) edit действует.
    pub expiry_time_seconds: Option<String>,
}

impl Edit {
    /// Запрос к операции внутри edit: `packageName` и `editId` подставляются сами,
    /// остальные параметры пути — из `params`.
    pub fn request(
        &self,
        operation_id: &str,
        params: &[(&str, &str)],
    ) -> Result<ApiRequest, ToolError> {
        let mut all = vec![
            ("packageName", self.package_name.as_str()),
            ("editId", self.id.as_str()),
        ];
        all.extend_from_slice(params);
        endpoint(operation_id)?.request(&all)
    }

    /// Срок действия для текста агенту.
    fn expiry(&self) -> String {
        let Some(at) = self
            .expiry_time_seconds
            .as_deref()
            .and_then(|value| value.parse::<u64>().ok())
        else {
            return "after a while (Google Play did not report the expiry time)".to_owned();
        };
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |elapsed| elapsed.as_secs());
        if at > now {
            format!(
                "at Unix time {at} (in about {} minutes)",
                (at - now).div_ceil(60)
            )
        } else {
            format!("at Unix time {at}")
        }
    }
}

/// Чем закончилась работа с edit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EditState {
    /// Edit проверен и опубликован.
    Committed,
    /// Edit проверен и оставлен открытым (commit не просили или он запрещён уровнем доступа).
    Validated,
}

/// Результат [`run`]: edit, состояние, результат шагов и подсказка агенту.
#[derive(Debug, Clone)]
pub struct EditOutcome<T> {
    pub edit: Edit,
    pub state: EditState,
    /// Значение, которое вернули шаги.
    pub output: T,
    /// `changesNotSentForReview`, с которым выполнен commit.
    pub changes_not_sent_for_review: Option<bool>,
    /// Что делать дальше (английский); `None` после commit.
    pub next_step: Option<String>,
}

impl<T> EditOutcome<T> {
    pub fn committed(&self) -> bool {
        self.state == EditState::Committed
    }

    /// Поля для ответа инструмента: `packageName`, `editId`, `committed`, для открытого edit —
    /// `expiryTimeSeconds` и `next_step`, после commit — `changesNotSentForReview`, если он
    /// передавался.
    pub fn summary(&self) -> Map<String, Value> {
        let mut map = Map::new();
        map.insert("packageName".into(), json!(self.edit.package_name));
        map.insert("editId".into(), json!(self.edit.id));
        map.insert("committed".into(), json!(self.committed()));
        if self.committed() {
            if let Some(value) = self.changes_not_sent_for_review {
                map.insert("changesNotSentForReview".into(), json!(value));
            }
        } else if let Some(expiry) = &self.edit.expiry_time_seconds {
            map.insert("expiryTimeSeconds".into(), json!(expiry));
        }
        if let Some(next) = &self.next_step {
            map.insert("next_step".into(), json!(next));
        }
        map
    }
}

/// Открывает edit, выполняет `steps`, проверяет и, если можно, коммитит edit (см. модуль).
///
/// `steps` получает копию [`Edit`]; контекст замыкание захватывает само. Ошибка шагов
/// возвращается агенту как есть (с припиской об удалении edit), поэтому ошибки API внутри
/// шагов стоит переводить через [`api_error`].
pub async fn run<T, F, Fut>(
    ctx: &Context,
    options: &EditOptions,
    steps: F,
) -> Result<EditOutcome<T>, ToolError>
where
    F: FnOnce(Edit) -> Fut,
    Fut: Future<Output = Result<T, ToolError>>,
{
    let package = options.package_name.as_str();
    if !ctx.access.allows(AccessLevel::Write) {
        return Err(ToolError::new(format!(
            "changing `{package}` needs an edit, and this server is read-only; ask the user \
             to allow `write` access for the server's profile with `play-console-mcp ui` and \
             restart the MCP client"
        )));
    }

    let request = endpoint(INSERT)?
        .request(&[("packageName", package)])?
        .with_json(json!({}));
    let response = ctx
        .api
        .execute(request)
        .await
        .map_err(|err| stage_error(&format!("opening an edit for `{package}`"), err))?;
    let edit = parse_edit(package, &response.body)?;
    tracing::debug!(package, edit = %edit.id, "edit открыт");

    let output = match steps(edit.clone()).await {
        Ok(output) => output,
        Err(err) => return Err(abort(ctx, &edit, err).await),
    };

    let validate = edit.request(VALIDATE, &[])?;
    if let Err(err) = ctx.api.execute(validate).await {
        let err = stage_error(
            &format!("validating edit `{}` of `{package}`", edit.id),
            err,
        );
        return Err(abort(ctx, &edit, err).await);
    }

    let destructive = ctx.access.allows(AccessLevel::Destructive);
    if !(options.commit && destructive) {
        let next_step = if options.commit {
            format!(
                "The edit `{id}` is validated but was not committed: committing publishes the \
                 changes on Google Play, and this server runs without destructive access. \
                 The changes are not live. To publish them, ask the user to allow \
                 `destructive` access for the server's profile (`play-console-mcp ui`) and \
                 restart the MCP client, then call `commit_edit` with packageName \
                 `{package}` and editId `{id}`. The edit expires {expiry}; opening another \
                 edit for this app (with any tool or in Play Console) discards it.",
                id = edit.id,
                expiry = edit.expiry(),
            )
        } else {
            format!(
                "The edit `{id}` is validated but not committed, so the changes are not live. \
                 To publish them, call `commit_edit` with packageName `{package}` and editId \
                 `{id}` (needs a server with destructive access; ask the user \
                 first); to discard them, call `delete_edit`. The edit expires {expiry}; \
                 opening another edit for this app (with any tool or in Play Console) \
                 discards it.",
                id = edit.id,
                expiry = edit.expiry(),
            )
        };
        return Ok(EditOutcome {
            edit,
            state: EditState::Validated,
            output,
            changes_not_sent_for_review: None,
            next_step: Some(next_step),
        });
    }

    let mut commit = edit.request(COMMIT, &[])?;
    if let Some(value) = options.changes_not_sent_for_review {
        commit = commit.with_query("changesNotSentForReview", value.to_string());
    }
    if let Err(err) = ctx.api.execute(commit).await {
        let err = stage_error(
            &format!("committing edit `{}` of `{package}`", edit.id),
            err,
        );
        return Err(abort(ctx, &edit, err).await);
    }
    tracing::info!(package, edit = %edit.id, "edit опубликован");
    Ok(EditOutcome {
        edit,
        state: EditState::Committed,
        output,
        changes_not_sent_for_review: options.changes_not_sent_for_review,
        next_step: None,
    })
}

/// `id` и срок действия из ответа `edits.insert`.
fn parse_edit(package: &str, body: &ResponseBody) -> Result<Edit, ToolError> {
    let ResponseBody::Json(value) = body else {
        return Err(ToolError::new(
            "Google Play did not return the new edit; nothing was changed",
        ));
    };
    let id = value
        .get("id")
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())
        .ok_or_else(|| {
            ToolError::new("Google Play did not return the id of the new edit; nothing was changed")
        })?;
    let expiry_time_seconds = match value.get("expiryTimeSeconds") {
        Some(Value::String(text)) => Some(text.clone()),
        Some(Value::Number(number)) => Some(number.to_string()),
        _ => None,
    };
    Ok(Edit {
        package_name: package.to_owned(),
        id: id.to_owned(),
        expiry_time_seconds,
    })
}

/// Удаляет edit после ошибки и дописывает к ошибке, чем это кончилось. Основная ошибка
/// остаётся первой.
async fn abort(ctx: &Context, edit: &Edit, err: ToolError) -> ToolError {
    let id = &edit.id;
    let package = &edit.package_name;
    let request = match edit.request(DELETE, &[]) {
        Ok(request) => request,
        Err(delete_err) => {
            return ToolError::new(format!(
                "{err}\n\nThe edit `{id}` of `{package}` could not be deleted: {delete_err}"
            ));
        }
    };
    match ctx.api.execute(request).await {
        Ok(_) => ToolError::new(format!(
            "{err}\n\nThe edit `{id}` of `{package}` was deleted, so none of its changes were \
             applied."
        )),
        // Edit уже недействителен (заменён другим edit или истёк): удалять нечего.
        Err(ApiError::Http(http)) if http.status == 404 => ToolError::new(format!(
            "{err}\n\nThe edit `{id}` of `{package}` no longer exists, so none of its changes \
             were applied."
        )),
        Err(delete_err) => {
            tracing::warn!(package = %package, edit = %id, "не удалось удалить edit после ошибки");
            ToolError::new(format!(
                "{err}\n\nDeleting the edit `{id}` of `{package}` also failed: {}. None of its \
                 changes are live; the edit stays open until it expires {} or until another \
                 edit is opened for this app.",
                ToolError::from(delete_err),
                edit.expiry()
            ))
        }
    }
}

/// Подсказка агенту, когда edit стал недействительным.
const CONFLICT_HINT: &str = "The edit is no longer valid: Google Play keeps one active edit per \
app, and another edit was opened or committed for this app since this one was opened (by \
another tool, a person in Play Console or another API client), or the edit expired. Nothing \
from it was published. Check the current state of the app with the read tools, then repeat \
the change in a new edit; if this happens again, ask the user whether someone else is \
editing the app right now.";

/// Подсказка, когда commit требует `changesNotSentForReview`.
const REVIEW_HINT: &str = "Google Play cannot send these changes for review automatically. \
Ask the user whether to commit them without sending them for review (`changesNotSentForReview` \
true; the user then sends them for review in Play Console).";

/// Ошибка API от edit, который стал недействительным: другой edit открыт или опубликован
/// (другим инструментом, в Play Console, другим клиентом), edit удалён или истёк.
pub fn is_edit_conflict(err: &ApiError) -> bool {
    let Some(http) = err.http() else {
        return false;
    };
    if http.status == 409 || http.error_status.as_deref() == Some("ABORTED") {
        return true;
    }
    let text = format!(
        "{} {} {}",
        http.message.as_deref().unwrap_or_default(),
        http.reasons.join(" "),
        http.body
    )
    .to_lowercase();
    if text.contains("conflict") {
        return true;
    }
    text.contains("edit")
        && [
            "deleted",
            "expired",
            "no longer",
            "already committed",
            "has been committed",
            "not found",
            "invalid edit",
        ]
        .iter()
        .any(|marker| text.contains(marker))
}

/// Ошибка API шага внутри edit для агента: текст исполнителя без секретов и, если edit
/// стал недействительным, объяснение конфликта.
pub fn api_error(err: ApiError) -> ToolError {
    let conflict = is_edit_conflict(&err);
    let review = err.http().is_some_and(|http| {
        format!(
            "{} {}",
            http.message.as_deref().unwrap_or_default(),
            http.body
        )
        .contains("changesNotSentForReview")
    });
    let mut message = ToolError::from(err).message;
    if conflict {
        message.push_str("\n\n");
        message.push_str(CONFLICT_HINT);
    } else if review {
        message.push_str("\n\n");
        message.push_str(REVIEW_HINT);
    }
    ToolError::new(message)
}

fn stage_error(stage: &str, err: ApiError) -> ToolError {
    ToolError::new(format!("{stage} failed: {}", api_error(err)))
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use serde_json::json;
    use wiremock::matchers::{body_json, method, path, query_param, query_param_is_missing};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use super::*;
    use crate::composite::testing::{self, DirFiles};

    const PACKAGE: &str = "com.example.app";
    const EDITS: &str = "/androidpublisher/v3/applications/com.example.app/edits";
    const EDIT: &str = "/androidpublisher/v3/applications/com.example.app/edits/e1";
    const TRACK: &str =
        "/androidpublisher/v3/applications/com.example.app/edits/e1/tracks/production";

    fn context(server: &MockServer, access: AccessLevel) -> Context {
        let files = Arc::new(DirFiles::new(&std::env::temp_dir()));
        testing::context(&server.uri(), access, files).unwrap()
    }

    fn options(commit: bool, changes_not_sent_for_review: Option<bool>) -> EditOptions {
        EditOptions {
            package_name: PACKAGE.into(),
            commit,
            changes_not_sent_for_review,
        }
    }

    fn google_error(code: u16, status: &str, message: &str) -> ResponseTemplate {
        ResponseTemplate::new(code).set_body_json(json!({
            "error": {"code": code, "status": status, "message": message}
        }))
    }

    /// `edits.insert` (ожидается `inserts` раз).
    async fn mount_insert(server: &MockServer, inserts: u64) {
        Mock::given(method("POST"))
            .and(path(EDITS))
            .and(body_json(json!({})))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "id": "e1",
                "expiryTimeSeconds": "4102444800"
            })))
            .expect(inserts)
            .named("edits.insert")
            .mount(server)
            .await;
    }

    async fn mount(
        server: &MockServer,
        verb: &str,
        route: String,
        response: ResponseTemplate,
        times: u64,
        name: &str,
    ) {
        Mock::given(method(verb))
            .and(path(route))
            .respond_with(response)
            .expect(times)
            .named(name)
            .mount(server)
            .await;
    }

    /// Шаг: читает трек внутри edit.
    async fn read_track(ctx: &Context, edit: Edit) -> Result<String, ToolError> {
        let request = edit.request(
            "androidpublisher.edits.tracks.get",
            &[("track", "production")],
        )?;
        let response = ctx.api.execute(request).await.map_err(api_error)?;
        match response.body {
            ResponseBody::Json(value) => Ok(value["track"].as_str().unwrap_or_default().to_owned()),
            _ => Err(ToolError::new("unexpected body")),
        }
    }

    async fn mount_track(server: &MockServer, times: u64) {
        mount(
            server,
            "GET",
            TRACK.into(),
            ResponseTemplate::new(200).set_body_json(json!({"track": "production"})),
            times,
            "edits.tracks.get",
        )
        .await;
    }

    #[tokio::test]
    async fn commits_at_destructive_level() {
        let server = MockServer::start().await;
        mount_insert(&server, 1).await;
        mount_track(&server, 1).await;
        let ok = || ResponseTemplate::new(200).set_body_json(json!({"id": "e1"}));
        mount(
            &server,
            "POST",
            format!("{EDIT}:validate"),
            ok(),
            1,
            "validate",
        )
        .await;
        Mock::given(method("POST"))
            .and(path(format!("{EDIT}:commit")))
            .and(query_param("changesNotSentForReview", "true"))
            .respond_with(ok())
            .expect(1)
            .named("commit")
            .mount(&server)
            .await;
        mount(&server, "DELETE", EDIT.into(), ok(), 0, "delete").await;

        let ctx = context(&server, AccessLevel::Destructive);
        let outcome = run(&ctx, &options(true, Some(true)), |edit| {
            read_track(&ctx, edit)
        })
        .await
        .unwrap();
        assert_eq!(outcome.state, EditState::Committed);
        assert_eq!(outcome.output, "production");
        assert!(outcome.next_step.is_none());
        let summary = outcome.summary();
        assert_eq!(summary["editId"], "e1");
        assert_eq!(summary["committed"], true);
        assert_eq!(summary["changesNotSentForReview"], true);
        assert!(!summary.contains_key("expiryTimeSeconds"));
    }

    #[tokio::test]
    async fn commit_without_review_flag_sends_no_parameter() {
        let server = MockServer::start().await;
        mount_insert(&server, 1).await;
        let ok = || ResponseTemplate::new(200).set_body_json(json!({"id": "e1"}));
        mount(
            &server,
            "POST",
            format!("{EDIT}:validate"),
            ok(),
            1,
            "validate",
        )
        .await;
        Mock::given(method("POST"))
            .and(path(format!("{EDIT}:commit")))
            .and(query_param_is_missing("changesNotSentForReview"))
            .respond_with(ok())
            .expect(1)
            .named("commit")
            .mount(&server)
            .await;

        let ctx = context(&server, AccessLevel::Destructive);
        let outcome = run(&ctx, &options(true, None), |_| async { Ok(()) })
            .await
            .unwrap();
        assert!(outcome.committed());
        assert!(!outcome.summary().contains_key("changesNotSentForReview"));
    }

    #[tokio::test]
    async fn write_level_leaves_validated_edit() {
        let server = MockServer::start().await;
        mount_insert(&server, 2).await;
        mount_track(&server, 2).await;
        let ok = || ResponseTemplate::new(200).set_body_json(json!({"id": "e1"}));
        mount(
            &server,
            "POST",
            format!("{EDIT}:validate"),
            ok(),
            2,
            "validate",
        )
        .await;
        // Commit невозможен ниже уровня удаления, даже если его попросили.
        mount(&server, "POST", format!("{EDIT}:commit"), ok(), 0, "commit").await;
        mount(&server, "DELETE", EDIT.into(), ok(), 0, "delete").await;

        let ctx = context(&server, AccessLevel::Write);
        let outcome = run(&ctx, &options(true, Some(false)), |edit| {
            read_track(&ctx, edit)
        })
        .await
        .unwrap();
        assert_eq!(outcome.state, EditState::Validated);
        let next = outcome.next_step.clone().unwrap();
        assert!(next.contains("destructive access"), "{next}");
        assert!(
            next.contains("`commit_edit`") && next.contains("`e1`"),
            "{next}"
        );
        assert!(next.contains("Unix time 4102444800"), "{next}");
        let summary = outcome.summary();
        assert_eq!(summary["committed"], false);
        assert_eq!(summary["expiryTimeSeconds"], "4102444800");
        assert!(!summary.contains_key("changesNotSentForReview"));

        // Commit не просили: подсказка, как опубликовать или удалить edit.
        let outcome = run(&ctx, &options(false, None), |edit| read_track(&ctx, edit))
            .await
            .unwrap();
        let next = outcome.next_step.unwrap();
        assert!(next.contains("`delete_edit`"), "{next}");
    }

    #[tokio::test]
    async fn destructive_level_without_commit_request_does_not_commit() {
        let server = MockServer::start().await;
        mount_insert(&server, 1).await;
        let ok = || ResponseTemplate::new(200).set_body_json(json!({"id": "e1"}));
        mount(
            &server,
            "POST",
            format!("{EDIT}:validate"),
            ok(),
            1,
            "validate",
        )
        .await;
        mount(&server, "POST", format!("{EDIT}:commit"), ok(), 0, "commit").await;

        let ctx = context(&server, AccessLevel::Destructive);
        let outcome = run(&ctx, &options(false, Some(true)), |_| async { Ok(()) })
            .await
            .unwrap();
        assert_eq!(outcome.state, EditState::Validated);
    }

    #[tokio::test]
    async fn step_error_deletes_edit() {
        let server = MockServer::start().await;
        mount_insert(&server, 1).await;
        let ok = || ResponseTemplate::new(204);
        mount(
            &server,
            "POST",
            format!("{EDIT}:validate"),
            ok(),
            0,
            "validate",
        )
        .await;
        mount(&server, "POST", format!("{EDIT}:commit"), ok(), 0, "commit").await;
        mount(&server, "DELETE", EDIT.into(), ok(), 1, "delete").await;

        let ctx = context(&server, AccessLevel::Destructive);
        let err = run(&ctx, &options(true, None), |_| async {
            Err::<(), _>(ToolError::new("the listing title is too long"))
        })
        .await
        .unwrap_err();
        let message = err.message();
        assert!(
            message.starts_with("the listing title is too long"),
            "{message}"
        );
        assert!(
            message.contains("`e1`") && message.contains("was deleted"),
            "{message}"
        );
    }

    #[tokio::test]
    async fn delete_failure_is_reported_after_the_main_error() {
        let server = MockServer::start().await;
        mount_insert(&server, 1).await;
        mount(
            &server,
            "GET",
            TRACK.into(),
            google_error(400, "INVALID_ARGUMENT", "Track name is invalid."),
            1,
            "edits.tracks.get",
        )
        .await;
        mount(
            &server,
            "DELETE",
            EDIT.into(),
            google_error(500, "INTERNAL", "Backend error."),
            1,
            "delete",
        )
        .await;

        let ctx = context(&server, AccessLevel::Write);
        let err = run(&ctx, &options(false, None), |edit| read_track(&ctx, edit))
            .await
            .unwrap_err();
        let message = err.message();
        let main = message.find("Track name is invalid.").unwrap();
        let delete = message.find("Deleting the edit `e1`").unwrap();
        assert!(main < delete, "{message}");
        assert!(message.contains("Backend error."), "{message}");
        assert!(message.contains("expires"), "{message}");
    }

    #[tokio::test]
    async fn validate_error_deletes_edit() {
        let server = MockServer::start().await;
        mount_insert(&server, 1).await;
        mount(
            &server,
            "POST",
            format!("{EDIT}:validate"),
            google_error(
                400,
                "INVALID_ARGUMENT",
                "APK specifies a version code that has already been used.",
            ),
            1,
            "validate",
        )
        .await;
        let ok = || ResponseTemplate::new(204);
        mount(&server, "POST", format!("{EDIT}:commit"), ok(), 0, "commit").await;
        mount(&server, "DELETE", EDIT.into(), ok(), 1, "delete").await;

        let ctx = context(&server, AccessLevel::Destructive);
        let err = run(&ctx, &options(true, None), |_| async { Ok(()) })
            .await
            .unwrap_err();
        let message = err.message();
        assert!(message.starts_with("validating edit `e1`"), "{message}");
        assert!(message.contains("already been used"), "{message}");
        assert!(message.contains("was deleted"), "{message}");
        assert!(!message.contains("no longer valid"), "{message}");
    }

    #[tokio::test]
    async fn conflict_on_commit_is_explained() {
        let server = MockServer::start().await;
        mount_insert(&server, 1).await;
        let ok = || ResponseTemplate::new(200).set_body_json(json!({"id": "e1"}));
        mount(
            &server,
            "POST",
            format!("{EDIT}:validate"),
            ok(),
            1,
            "validate",
        )
        .await;
        mount(
            &server,
            "POST",
            format!("{EDIT}:commit"),
            google_error(400, "INVALID_ARGUMENT", "This Edit has been deleted."),
            1,
            "commit",
        )
        .await;
        mount(
            &server,
            "DELETE",
            EDIT.into(),
            google_error(404, "NOT_FOUND", "Edit not found."),
            1,
            "delete",
        )
        .await;

        let ctx = context(&server, AccessLevel::Destructive);
        let err = run(&ctx, &options(true, None), |_| async { Ok(()) })
            .await
            .unwrap_err();
        let message = err.message();
        assert!(message.starts_with("committing edit `e1`"), "{message}");
        assert!(message.contains("one active edit per app"), "{message}");
        assert!(message.contains("no longer exists"), "{message}");
    }

    #[tokio::test]
    async fn review_hint_on_commit() {
        let server = MockServer::start().await;
        mount_insert(&server, 1).await;
        let ok = || ResponseTemplate::new(200).set_body_json(json!({"id": "e1"}));
        mount(
            &server,
            "POST",
            format!("{EDIT}:validate"),
            ok(),
            1,
            "validate",
        )
        .await;
        mount(
            &server,
            "POST",
            format!("{EDIT}:commit"),
            google_error(
                400,
                "FAILED_PRECONDITION",
                "Changes cannot be sent for review automatically. Please set the query \
                 parameter changesNotSentForReview to true.",
            ),
            1,
            "commit",
        )
        .await;
        mount(
            &server,
            "DELETE",
            EDIT.into(),
            ResponseTemplate::new(204),
            1,
            "delete",
        )
        .await;

        let ctx = context(&server, AccessLevel::Destructive);
        let err = run(&ctx, &options(true, None), |_| async { Ok(()) })
            .await
            .unwrap_err();
        assert!(err.message().contains("Ask the user whether"), "{err}");
    }

    #[tokio::test]
    async fn insert_error_and_read_level() {
        let server = MockServer::start().await;
        mount(
            &server,
            "POST",
            EDITS.into(),
            google_error(
                403,
                "PERMISSION_DENIED",
                "The caller does not have permission",
            ),
            1,
            "edits.insert",
        )
        .await;
        mount(
            &server,
            "DELETE",
            EDIT.into(),
            ResponseTemplate::new(204),
            0,
            "delete",
        )
        .await;

        let ctx = context(&server, AccessLevel::Write);
        let err = run(&ctx, &options(false, None), |_| async { Ok(()) })
            .await
            .unwrap_err();
        assert!(
            err.message()
                .starts_with("opening an edit for `com.example.app` failed")
        );
        assert!(err.message().contains("does not have permission"), "{err}");

        // Только чтение: edit даже не открывается (иначе второй вызов insert нарушил бы
        // ожидание в один запрос).
        let ctx = context(&server, AccessLevel::Read);
        let err = run(&ctx, &options(false, None), |_| async { Ok(()) })
            .await
            .unwrap_err();
        assert!(err.message().contains("`write` access"), "{err}");
    }

    #[test]
    fn options_from_args() {
        let options = EditOptions::from_args(&json!({
            "packageName": "com.example.app",
            "commit": true,
            "changesNotSentForReview": false
        }))
        .unwrap();
        assert_eq!(options, self::options(true, Some(false)));
        let options = EditOptions::from_args(&json!({"packageName": "com.example.app"})).unwrap();
        assert_eq!(options, self::options(false, None));
        assert!(EditOptions::from_args(&json!({})).is_err());
        assert!(EditOptions::from_args(&json!({"packageName": "x", "commit": "yes"})).is_err());
        let properties = schema_properties();
        assert!(properties.contains_key("packageName"));
        assert_eq!(properties["commit"]["type"], "boolean");
    }

    #[test]
    fn conflicts_are_recognized() {
        use play_console_api::executor::HttpError;
        let http = |status: u16, error_status: &str, message: &str| {
            ApiError::Http(Box::new(HttpError {
                status,
                message: Some(message.into()),
                error_status: Some(error_status.into()),
                ..HttpError::default()
            }))
        };
        assert!(is_edit_conflict(&http(409, "ABORTED", "Conflict")));
        assert!(is_edit_conflict(&http(
            400,
            "INVALID_ARGUMENT",
            "This Edit has been deleted."
        )));
        assert!(is_edit_conflict(&http(
            400,
            "INVALID_ARGUMENT",
            "The edit has expired."
        )));
        assert!(!is_edit_conflict(&http(
            404,
            "NOT_FOUND",
            "Track not found."
        )));
        assert!(!is_edit_conflict(&http(
            403,
            "PERMISSION_DENIED",
            "No access."
        )));
        assert!(!is_edit_conflict(&ApiError::MissingCredentials));
    }

    /// Будущее помощника можно вернуть из `CompositeTool::run` (оно `Send`).
    #[test]
    fn run_future_is_send() {
        fn tool<'a>(ctx: &'a Context, _args: Value) -> crate::composite::ToolFuture<'a> {
            Box::pin(async move {
                let options = EditOptions {
                    package_name: PACKAGE.into(),
                    commit: false,
                    changes_not_sent_for_review: None,
                };
                let outcome = run(
                    ctx,
                    &options,
                    |edit| async move { Ok::<_, ToolError>(edit.id) },
                )
                .await?;
                Ok(Value::Object(outcome.summary()))
            })
        }
        let _: for<'a> fn(&'a Context, Value) -> crate::composite::ToolFuture<'a> = tool;
    }
}
