//! Обработчик MCP-сервера `rmcp` без привязки к транспорту.
//!
//! Набор инструментов строится из таблицы операций, поэтому `ServerHandler` реализован
//! вручную, без макросов `#[tool]`. Транспорт подключает бинарник:
//! `PlayConsoleServer::new(...)?.serve(stdio())`.
//!
//! Access token сервисного аккаунта для каждого запроса берёт клиент API ([`ApiClient`]) из
//! источника токенов профиля; ядро ни ключа, ни токена не видит. Составные инструменты
//! получают общий [`Context`]: тот же клиент API, клиент внешних адресов, политику файлов,
//! хранилище секретов профиля, данные профиля и уровень доступа сервера.
//!
//! Постобработка ответа у всех инструментов одна ([`PlayConsoleServer::finish`]): вырезание
//! учётных данных, подписанных ссылок и адресов сессий загрузки ([`crate::redact`]) → фильтр
//! `jq` → обёртка с выдачей страницами и пометкой `note` о вырезанном → лимит размера.
//! Фильтр получает только очищенный ответ, поэтому не может раскрыть вырезанные значения.
//! Access token клиента вырезается ещё и из итогового текста, а тексты ошибок проходят
//! [`redact_message`].
//!
//! Операции с файлами: загрузка (`file`) идёт через [`ApiClient::upload`] (простая или
//! resumable, адрес сессии остаётся в исполнителе), скачивание (`save_to`) — через
//! [`ApiClient::download_to_file`]; пути проверяет [`FilePolicy`].
//!
//! Состояние сессии — текущий реестр инструментов: в режиме динамических наборов
//! (`ServerOptions::dynamic_toolsets`) `enable_toolset`/`disable_toolset` подменяют его снимок,
//! и клиент получает `notifications/tools/list_changed`: в сессии с `initialize` — сразу после
//! вызова, в протоколе 2026-07-28 — через подписку `subscriptions/listen`. Клоны сервера делят
//! сессию; stdio-сервер обслуживает одну сессию.

use std::path::Path;
use std::sync::{Arc, RwLock};

use play_console_api::TokenSource;
use play_console_api::executor::upload::{UploadOptions, UploadProtocol, UploadRequest};
use play_console_api::executor::{
    ApiClient, ApiRequest, ApiResponse, DEFAULT_MAX_DOWNLOAD_BYTES, ResponseBody,
};
use play_console_api::external::ExternalClient;
use play_console_api::spec::{AccessLevel, OperationDef};
use rmcp::model::{
    CallToolRequestParams, CallToolResponse, CallToolResult, Implementation, JsonObject,
    ListToolsResult, PaginatedRequestParams, ProtocolVersion, ServerCapabilities, ServerConfig,
    SubscriptionFilter, Tool,
};
use rmcp::service::{RequestContext, SubscriptionContext};
use rmcp::{ErrorData, RoleServer, ServerHandler};
use serde_json::{Map, Value, json};

use crate::composite::{Context, ProfileInfo, SecretVault};
use crate::error::ToolError;
use crate::files::FilePolicy;
use crate::jq::{JqFilter, take_jq, takes_jq};
use crate::redact::{Redactions, redact_json, redact_message, redact_text};
use crate::registry::{ToolKind, ToolRegistry, access_name};
use crate::request::{OperationCall, build_call};
use crate::response::{PAGINATION, failure, pagination, response_text, success, wrap};
use crate::routes::RouteMatch;
use crate::validate::check_arguments;
use crate::{HttpMode, ServerOptions};
use crate::{api_request, api_search, dynamic_toolsets, prompts};

/// Имя сервера в `initialize`.
pub const SERVER_NAME: &str = "play-console-mcp";

/// Сколько байт ответа читается для постобработки. Лимит ответа сервера
/// (`max_response_bytes` клиента) применяется к итоговому тексту: фильтр `jq` как раз и
/// нужен, чтобы из большого ответа вернуть агенту малую часть.
pub const PROCESSING_INPUT_LIMIT: usize = 16 * 1024 * 1024;

/// Клиенты и хранилища, с которыми работает сервер.
pub struct Services {
    /// Клиент Google Play API с токенами сервисного аккаунта профиля.
    pub api: ApiClient,
    /// Клиент адресов, выданных Google (подписанные ссылки на APK и отчёты), без
    /// `Authorization`.
    pub external: ExternalClient,
    /// Хранилище секретов, которые создают составные инструменты (записи профиля в системном
    /// keychain, `play_console_api::auth::KeyringVault`).
    pub vault: Arc<dyn SecretVault>,
}

/// MCP-сервер Google Play Console. Дёшево клонируется; клоны делят сессию.
#[derive(Clone)]
pub struct PlayConsoleServer {
    inner: Arc<Inner>,
    session: Arc<Session>,
}

impl std::fmt::Debug for PlayConsoleServer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PlayConsoleServer")
            .field("tools", &self.registry().len())
            .finish_non_exhaustive()
    }
}

struct Inner {
    context: Arc<Context>,
    options: ServerOptions,
    files: FilePolicy,
    instructions: String,
}

/// Изменяемое состояние MCP-сессии.
struct Session {
    registry: RwLock<Arc<ToolRegistry>>,
    /// Счётчик изменений списка инструментов: по нему подписки `subscriptions/listen` узнают,
    /// что пора отправить `notifications/tools/list_changed`.
    changes: tokio::sync::watch::Sender<u64>,
}

impl Session {
    fn new(registry: Arc<ToolRegistry>) -> Self {
        Self {
            registry: RwLock::new(registry),
            changes: tokio::sync::watch::Sender::new(0),
        }
    }

    fn registry(&self) -> Arc<ToolRegistry> {
        // Отравленная блокировка не мешает: внутри только `Arc`, его замена атомарна.
        self.registry
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    fn generation(&self) -> u64 {
        *self.changes.borrow()
    }
}

/// Что делать с аргументом страницы и фильтром при выполнении запроса.
#[derive(Clone, Copy, Default)]
struct Finish<'a> {
    /// Фильтр ответа.
    jq: Option<&'a JqFilter>,
    /// Параметры query передаются объектом `query` (`api_request`): аргумент страницы
    /// называется `query.pageToken`.
    query_args: bool,
}

impl PlayConsoleServer {
    /// Создаёт сервер. Ошибка — неизвестный набор инструментов в `options.toolsets`,
    /// некорректные составные инструменты или конфликт имён пользовательских инструментов.
    ///
    /// Без [`ServerOptions::local_files`] политика файлов принудительно
    /// [`FilePolicy::disabled`], какой бы ни передали.
    pub fn new(
        services: Services,
        options: ServerOptions,
        files: FilePolicy,
    ) -> Result<Self, String> {
        let files = if options.local_files {
            files
        } else {
            FilePolicy::disabled()
        };
        let registry = Arc::new(ToolRegistry::new(&options)?);
        let instructions = server_instructions(&options, &registry, &files);
        let context = Arc::new(Context {
            api: Arc::new(services.api),
            external: Arc::new(services.external),
            files: Arc::new(files.clone()),
            vault: services.vault,
            profile: ProfileInfo {
                name: options.profile.clone().unwrap_or_default(),
                packages: options.packages.clone(),
                reports_bucket: options.reports_bucket.clone(),
            },
            access: options.max_access,
        });
        Ok(Self {
            inner: Arc::new(Inner {
                context,
                options,
                files,
                instructions,
            }),
            session: Arc::new(Session::new(registry)),
        })
    }

    /// Копия сервера, которая обращается к API с другим источником токенов: реестр,
    /// настройки, политика файлов и инструкции те же, сессия своя. HTTP-режим так обслуживает
    /// запрос с access token Google, присланным клиентом: копия живёт только в этом запросе,
    /// и токен нигде больше не остаётся.
    pub fn with_api_tokens(&self, tokens: Arc<dyn TokenSource>) -> Self {
        let context = &self.inner.context;
        let context = Arc::new(Context {
            api: Arc::new(context.api.with_tokens(tokens)),
            external: Arc::clone(&context.external),
            files: Arc::clone(&context.files),
            vault: Arc::clone(&context.vault),
            profile: context.profile.clone(),
            access: context.access,
        });
        Self {
            inner: Arc::new(Inner {
                context,
                options: self.inner.options.clone(),
                files: self.inner.files.clone(),
                instructions: self.inner.instructions.clone(),
            }),
            session: Arc::new(Session::new(self.registry())),
        }
    }

    /// Текущий реестр инструментов сессии (снимок).
    pub fn registry(&self) -> Arc<ToolRegistry> {
        self.session.registry()
    }

    pub fn instructions(&self) -> &str {
        &self.inner.instructions
    }

    pub fn options(&self) -> &ServerOptions {
        &self.inner.options
    }

    fn client(&self) -> &ApiClient {
        &self.inner.context.api
    }

    /// Вызов инструмента без транспорта. Ошибки возвращаются как `isError: true`;
    /// `Err` — только для неизвестного инструмента (ошибка протокола).
    pub async fn call(&self, name: &str, args: JsonObject) -> Result<CallToolResult, ErrorData> {
        let registry = self.registry();
        let Some(tool) = registry.get(name) else {
            // Известный, но выключенный инструмент: агенту объясняем, что его включает.
            return match registry.unavailable_reason(name) {
                Some(reason) => Ok(failure(&ToolError::new(reason))),
                None => Err(ErrorData::invalid_params(
                    format!("unknown tool `{name}`"),
                    None,
                )),
            };
        };
        let result = match tool.kind {
            ToolKind::Operation(op) => self.call_operation(op, &tool.tool, args).await,
            ToolKind::Composite(index) => self.call_composite(index, &tool.tool, args).await,
            ToolKind::ApiSearch => api_search::search(&args, &registry),
            ToolKind::ApiRequest => self.call_api_request(args).await,
            ToolKind::Custom(index) => self.call_custom(index, args).await,
            ToolKind::ListToolsets => dynamic_toolsets::list(&args, &registry),
            ToolKind::EnableToolset => self.toggle_toolsets(&args, true),
            ToolKind::DisableToolset => self.toggle_toolsets(&args, false),
        };
        // Защита в глубину: токен не попадает в ответ агенту, даже если API его отразил.
        let client = self.client();
        Ok(match result {
            Ok(text) => success(client.scrub_token(text)),
            Err(err) => {
                // Тексты ошибок (в том числе составных инструментов и локальные) проходят
                // проверку значений по форме: в них бывают фрагменты ответов и адреса.
                let err = ToolError::new(redact_message(
                    &client.scrub_token(err.message().to_owned()),
                ));
                tracing::debug!(tool = name, error = %err, "инструмент завершился ошибкой");
                failure(&err)
            }
        })
    }

    /// `enable_toolset`/`disable_toolset`: пересобирает реестр сессии. Замена делается под
    /// блокировкой записи от текущего реестра, чтобы параллельные вызовы не потеряли изменения.
    fn toggle_toolsets(&self, args: &JsonObject, enable: bool) -> Result<String, ToolError> {
        let mut guard = self
            .session
            .registry
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let toggled = dynamic_toolsets::toggle(&guard, args, enable)?;
        if let Some(next) = toggled.registry {
            tracing::info!(
                toolsets = ?next.enabled_toolsets(),
                tools = next.len(),
                "наборы инструментов изменены"
            );
            *guard = Arc::new(next);
            drop(guard);
            self.session
                .changes
                .send_modify(|generation| *generation += 1);
        }
        Ok(toggled.text)
    }

    async fn call_operation(
        &self,
        op: &'static OperationDef,
        tool: &Tool,
        mut args: JsonObject,
    ) -> Result<String, ToolError> {
        // У операций без JSON-ответа аргумента `jq` нет: его отклонит `build_request`.
        let jq = if takes_jq(op) {
            take_jq(&mut args)?
        } else {
            None
        };
        self.run_operation(op, &tool.input_schema, args, jq).await
    }

    async fn run_operation(
        &self,
        op: &'static OperationDef,
        schema: &JsonObject,
        args: JsonObject,
        jq: Option<JqFilter>,
    ) -> Result<String, ToolError> {
        let changes = op.access != AccessLevel::Read;
        match build_call(op, schema, &args, &self.inner.files)? {
            OperationCall::Request(request) => {
                tracing::debug!(tool = op.tool_name, path = %request.path, "вызов операции Google Play API");
                let finish = Finish {
                    jq: jq.as_ref(),
                    query_args: false,
                };
                self.execute_with(request, Some((op, schema)), changes, finish)
                    .await
            }
            OperationCall::Upload(upload) => self.upload(op, upload, changes).await,
            OperationCall::Download { request, save_to } => {
                self.download(op, request, &save_to).await
            }
        }
    }

    /// Загрузка файла операцией с `media_upload`: ответ операции и сведения о загрузке (без
    /// адреса сессии). Протокол выбирает исполнитель: простой для небольших файлов без
    /// метаданных, resumable для остальных.
    async fn upload(
        &self,
        op: &'static OperationDef,
        upload: UploadRequest,
        changes: bool,
    ) -> Result<String, ToolError> {
        tracing::debug!(
            tool = op.tool_name,
            path = %upload.simple_path,
            content_type = %upload.content_type,
            "загрузка файла в Google Play API"
        );
        let outcome = self
            .client()
            .upload(upload, &UploadOptions::default())
            .await
            .map_err(ToolError::from)?;
        let protocol = match outcome.protocol {
            UploadProtocol::Resumable => "resumable",
            _ => "simple",
        };
        let mut details = json!({
            "bytes": outcome.bytes,
            "sha256": outcome.sha256,
            "protocol": protocol,
        });
        if outcome.protocol == UploadProtocol::Resumable {
            details["chunks"] = json!(outcome.chunks);
            details["resumed_after_errors"] = json!(outcome.resumed);
        }
        let status = changes.then_some(outcome.response.status);
        let (value, redactions) = match outcome.response.body {
            ResponseBody::Json(mut value) => {
                let redactions = redact_json(&mut value);
                (value, redactions)
            }
            ResponseBody::Text(text) => {
                let (text, redactions) = redact_text(&text);
                (Value::String(text), redactions)
            }
            _ => (json!({}), Redactions::default()),
        };
        let mut extra = Map::new();
        extra.insert("upload".to_owned(), details);
        self.finish(value, with_note(Some(extra), &redactions), status, None)
            .await
    }

    /// Скачивание содержимого (`alt=media`) в новый файл `save_to`.
    async fn download(
        &self,
        op: &'static OperationDef,
        request: ApiRequest,
        save_to: &Path,
    ) -> Result<String, ToolError> {
        tracing::debug!(tool = op.tool_name, path = %request.path, "скачивание файла из Google Play API");
        let file = self
            .client()
            .download_to_file(request, save_to, DEFAULT_MAX_DOWNLOAD_BYTES)
            .await
            .map_err(ToolError::from)?;
        let mut result = json!({
            "saved_to": file.path.display().to_string(),
            "bytes": file.bytes,
            "sha256": file.sha256,
        });
        if let Some(content_type) = file.content_type {
            result["content_type"] = json!(content_type);
        }
        Ok(result.to_string())
    }

    /// Пользовательский инструмент: фиксированные аргументы и фильтр определения, дальше —
    /// тот же путь, что у инструмента его операции (со схемой операции).
    async fn call_custom(&self, index: usize, args: JsonObject) -> Result<String, ToolError> {
        let Some(tool) = self.inner.options.custom_tools.get(index) else {
            return Err(ToolError::new("custom tool is not available"));
        };
        let (args, jq) = tool.build_call(args)?;
        let op = tool.operation;
        let schema: JsonObject = serde_json::from_str(op.input_schema).map_err(|err| {
            ToolError::new(format!("{}: invalid input schema: {err}", op.tool_name))
        })?;
        tracing::debug!(tool = %tool.name, operation = op.tool_name, "пользовательский инструмент");
        self.run_operation(op, &schema, args, jq).await
    }

    /// `api_request`: уровень доступа — по операции, которой соответствует путь; выдача
    /// страницами — по ней же, с аргументом `query.…` или `body.…`.
    async fn call_api_request(&self, mut args: JsonObject) -> Result<String, ToolError> {
        let jq = take_jq(&mut args)?;
        let prepared =
            api_request::prepare(&args, self.registry().max_access(), &self.inner.files)?;
        if jq.is_some() && prepared.save_to.is_some() {
            return Err(ToolError::new(
                "`jq` cannot be combined with `save_to`: a saved response is not filtered",
            ));
        }
        tracing::debug!(
            service = %prepared.request.service,
            method = prepared.request.method.as_str(),
            path = %prepared.request.path,
            access = prepared.access.as_str(),
            "произвольный запрос к Google Play API"
        );
        let op = match prepared.matched {
            Some(RouteMatch::Operation(op)) => {
                let schema: Option<JsonObject> = serde_json::from_str(op.input_schema).ok();
                schema.map(|schema| (op, schema))
            }
            _ => None,
        };
        let changes = prepared.access != AccessLevel::Read;
        let op = op.as_ref().map(|(op, schema)| (*op, schema));
        if let Some(target) = &prepared.save_to {
            return self.execute_to_file(prepared.request, op, target).await;
        }
        let finish = Finish {
            jq: jq.as_ref(),
            query_args: true,
        };
        self.execute_with(prepared.request, op, changes, finish)
            .await
    }

    /// `api_request` с `save_to`: JSON-ответ без учётных данных сохраняется в новый файл
    /// `target`; агент получает путь, размер и выдачу страницами.
    async fn execute_to_file(
        &self,
        request: ApiRequest,
        op: Option<(&OperationDef, &JsonObject)>,
        target: &Path,
    ) -> Result<String, ToolError> {
        let response = self
            .client()
            .execute_with_limit(request, PROCESSING_INPUT_LIMIT)
            .await
            .map_err(ToolError::from)?;
        if matches!(
            response.body,
            ResponseBody::Binary { .. } | ResponseBody::SavedToFile { .. }
        ) {
            return Ok(response_text(&response));
        }
        let status = response.status;
        let mut extra = None;
        let (text, redactions) = match response.body {
            ResponseBody::Json(mut value) => {
                let redactions = redact_json(&mut value);
                extra = pagination(op.map(|(op, _)| op), op.map(|(_, s)| s), &value);
                query_pass_as(&mut extra);
                let text =
                    serde_json::to_string_pretty(&value).unwrap_or_else(|_| value.to_string());
                (text, redactions)
            }
            ResponseBody::Text(text) => redact_text(&text),
            _ => (String::new(), Redactions::default()),
        };
        let text = self.client().scrub_token(text);
        let bytes = api_request::write_json_file(target, &text).await?;
        let result = json!({
            "saved_to": target.display().to_string(),
            "bytes": bytes,
            "status": status,
        });
        Ok(wrap(result, with_note(extra, &redactions)).to_string())
    }

    /// Составной инструмент: аргументы проверяются по его схеме, результат проходит ту же
    /// постобработку, что и ответы операций.
    async fn call_composite(
        &self,
        index: usize,
        tool: &Tool,
        mut args: JsonObject,
    ) -> Result<String, ToolError> {
        let Some(composite) = self.inner.options.composite_tools.get(index) else {
            return Err(ToolError::new("composite tool is not available"));
        };
        let jq = take_jq(&mut args)?;
        check_arguments(&Value::Object((*tool.input_schema).clone()), &mut args)?;
        tracing::debug!(tool = composite.name, "составной инструмент");
        let mut value = (composite.run)(&self.inner.context, Value::Object(args)).await?;
        let redactions = redact_json(&mut value);
        let changed = composite.access != AccessLevel::Read;
        self.finish(
            value,
            with_note(None, &redactions),
            changed.then_some(200),
            jq.as_ref(),
        )
        .await
    }

    /// Выполняет запрос и превращает ответ в текст для агента. `op` — операция запроса и
    /// схема её аргументов (для выдачи страницами), `changes` — запрос изменяет данные:
    /// тогда ошибка размера или фильтра говорит, что изменение выполнено.
    async fn execute_with(
        &self,
        request: ApiRequest,
        op: Option<(&OperationDef, &JsonObject)>,
        changes: bool,
        finish: Finish<'_>,
    ) -> Result<String, ToolError> {
        let max = self.client().config().max_response_bytes;
        let response = self
            .client()
            .execute_with_limit(request, PROCESSING_INPUT_LIMIT.max(max))
            .await
            .map_err(ToolError::from)?;
        let status = changes.then_some(response.status);
        match response {
            ApiResponse {
                body: ResponseBody::Json(mut value),
                ..
            } => {
                let redactions = redact_json(&mut value);
                let mut extra = pagination(op.map(|(op, _)| op), op.map(|(_, s)| s), &value);
                if finish.query_args {
                    query_pass_as(&mut extra);
                }
                self.finish(value, with_note(extra, &redactions), status, finish.jq)
                    .await
            }
            mut other => {
                let mut redactions = Redactions::default();
                if let ResponseBody::Text(text) = &mut other.body {
                    let (redacted, found) = redact_text(text);
                    *text = redacted;
                    redactions = found;
                }
                let mut text = response_text(&other);
                check_size(&text, max, status)?;
                if let Some(note) = redactions.note() {
                    text.push_str("\n\n");
                    text.push_str(&note);
                }
                if finish.jq.is_some() {
                    text.push_str(
                        "\n\n[The `jq` filter was not applied: the response is not JSON.]",
                    );
                }
                Ok(text)
            }
        }
    }

    /// Итоговый текст JSON-результата: фильтр `jq`, обёртка (выдача страницами) и лимит
    /// размера. `status` — статус изменяющего запроса: агенту говорится, что изменение
    /// выполнено.
    ///
    /// Фильтр получает тело ответа без обёртки, поэтому одинаково работает на любой странице;
    /// выдача страницами (токен из исходного ответа) остаётся рядом с его результатом.
    async fn finish(
        &self,
        mut value: Value,
        extra: Option<Map<String, Value>>,
        status: Option<u16>,
        jq: Option<&JqFilter>,
    ) -> Result<String, ToolError> {
        let max = self.client().config().max_response_bytes;
        if let Some(filter) = jq {
            // Токен клиента вырезается до фильтра: итоговая `scrub_token` ищет его только в
            // исходном виде, а фильтр мог бы его преобразовать.
            scrub_token_json(self.client(), &mut value);
            let failed = |problem: String| match status {
                Some(status) => ToolError::new(format!(
                    "the API request succeeded (HTTP {status}), but {problem}. Do not repeat the \
                     request: it changed data, and repeating it would apply the change again"
                )),
                None => ToolError::new(problem),
            };
            let output = self
                .inner
                .options
                .jq
                .run(filter, value, max)
                .await
                .map_err(|err| failed(format!("the `jq` filter failed: {err}. Fix the filter")))?;
            if output.truncated {
                return Err(failed(format!(
                    "the filtered result is larger than {max} bytes; select fewer fields or \
                     items with the filter, or narrow the request"
                )));
            }
            value = serde_json::from_str(&output.text)
                .map_err(|err| failed(format!("the `jq` filter returned invalid JSON: {err}")))?;
        }
        let text = wrap(value, extra).to_string();
        check_size(&text, max, status)?;
        Ok(text)
    }
}

/// У `api_request` параметры query передаются объектом `query`: `pass_as: "pageToken"`
/// превращается в `query.pageToken` (`body.pageToken` не меняется).
fn query_pass_as(extra: &mut Option<Map<String, Value>>) {
    let Some(pass_as) = extra
        .as_mut()
        .and_then(|extra| extra.get_mut(PAGINATION))
        .and_then(|page| page.get_mut("pass_as"))
    else {
        return;
    };
    if let Some(name) = pass_as.as_str().filter(|name| !name.starts_with("body.")) {
        *pass_as = Value::String(format!("query.{name}"));
    }
}

/// Добавляет к обёртке ответа пометку `note` о вырезанных значениях.
fn with_note(
    extra: Option<Map<String, Value>>,
    redactions: &Redactions,
) -> Option<Map<String, Value>> {
    let Some(note) = redactions.note() else {
        return extra;
    };
    let mut extra = extra.unwrap_or_default();
    extra.insert("note".to_owned(), Value::String(note));
    Some(extra)
}

/// Заменяет access token клиента во всех строках и ключах JSON до фильтра `jq`.
fn scrub_token_json(client: &ApiClient, value: &mut Value) {
    match value {
        Value::String(text) => {
            let scrubbed = client.scrub_token(std::mem::take(text));
            *text = scrubbed;
        }
        Value::Array(items) => items
            .iter_mut()
            .for_each(|item| scrub_token_json(client, item)),
        Value::Object(map) => {
            let entries = std::mem::take(map);
            for (key, mut item) in entries {
                scrub_token_json(client, &mut item);
                map.insert(client.scrub_token(key), item);
            }
        }
        _ => {}
    }
}

/// Проверяет итоговый размер ответа.
fn check_size(text: &str, max: usize, status: Option<u16>) -> Result<(), ToolError> {
    if text.len() <= max {
        return Ok(());
    }
    let narrow = "Narrow the request: use a smaller page (`pageSize`, `maxResults`), stricter \
                  filters, fewer dimensions and metrics, or a shorter time range, or select \
                  less with `jq`";
    Err(ToolError::new(match status {
        Some(status) => format!(
            "the API request succeeded (HTTP {status}), but the response is larger than {max} \
             bytes and was not returned. Do not repeat the request: it changed data, and \
             repeating it would apply the change again; read the result with a narrower read \
             request instead. {narrow}"
        ),
        None => format!("the response is larger than {max} bytes and was not returned. {narrow}"),
    }))
}

impl ServerHandler for PlayConsoleServer {
    fn get_info(&self) -> ServerConfig {
        let mut capabilities = if self.inner.options.dynamic_toolsets {
            ServerCapabilities::builder()
                .enable_tools()
                .enable_tool_list_changed()
                .build()
        } else {
            ServerCapabilities::builder().enable_tools().build()
        };
        if !self.inner.options.prompts.is_empty() {
            capabilities.prompts = Some(rmcp::model::PromptsCapability::default());
        }
        ServerConfig::new(capabilities)
            .with_server_info(
                Implementation::new(SERVER_NAME, env!("CARGO_PKG_VERSION"))
                    .with_title("Google Play Console"),
            )
            .with_instructions(self.inner.instructions.clone())
    }

    async fn list_tools(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, ErrorData> {
        Ok(ListToolsResult::with_all_items(self.registry().tools()))
    }

    async fn list_prompts(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> Result<rmcp::model::ListPromptsResult, ErrorData> {
        let prompts = self.inner.options.prompts.iter().map(prompts::info);
        Ok(rmcp::model::ListPromptsResult::with_all_items(
            prompts.collect(),
        ))
    }

    async fn get_prompt(
        &self,
        request: rmcp::model::GetPromptRequestParams,
        _context: RequestContext<RoleServer>,
    ) -> Result<rmcp::model::GetPromptResponse, ErrorData> {
        prompts::get(&self.inner.options.prompts, request).map(Into::into)
    }

    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, ErrorData> {
        let args = request.arguments.unwrap_or_default();
        let before = self.session.generation();
        let result = self.call(&request.name, args).await;
        // В сессии с `initialize` уведомление уходит сразу; в протоколе 2026-07-28 клиент
        // получает его через подписку (`listen`), а незапрошенные уведомления отклоняет.
        if self.session.generation() != before
            && uses_legacy_session(&context)
            && let Err(err) = context.peer.notify_tool_list_changed().await
        {
            tracing::warn!(error = %err, "не удалось отправить tools/list_changed");
        }
        result.map(Into::into)
    }

    fn accepted_subscription_filter(
        &self,
        requested: &SubscriptionFilter,
    ) -> Option<SubscriptionFilter> {
        // Подписка нужна только для смены списка инструментов в динамическом режиме.
        self.inner
            .options
            .dynamic_toolsets
            .then(|| requested.supported_by(&self.get_info().capabilities))
    }

    async fn listen(&self, context: SubscriptionContext) -> Result<(), ErrorData> {
        if context.accepted().tools_list_changed != Some(true) {
            context.cancelled().await;
            return Ok(());
        }
        let mut changes = self.session.changes.subscribe();
        changes.mark_unchanged();
        loop {
            tokio::select! {
                () = context.cancelled() => return Ok(()),
                changed = changes.changed() => {
                    if changed.is_err() {
                        return Ok(());
                    }
                    changes.mark_unchanged();
                    if let Err(err) = context.sink().notify_tool_list_changed().await {
                        tracing::debug!(error = %err, "подписка на tools/list_changed закрыта");
                        return Ok(());
                    }
                }
            }
        }
    }

    fn get_tool(&self, _name: &str) -> Option<Tool> {
        // Аргументы проверяет `build_request` с понятными агенту сообщениями; проверку схемы
        // на стороне rmcp не включаем.
        None
    }
}

fn uses_legacy_session(context: &RequestContext<RoleServer>) -> bool {
    // Версии `YYYY-MM-DD` сравниваются лексикографически так же, как по времени.
    context
        .protocol_version()
        .is_none_or(|version| version.as_str() < ProtocolVersion::V_2026_07_28.as_str())
}

/// Инструкции сервера для агента (поле `instructions` в `initialize`).
pub fn server_instructions(
    options: &ServerOptions,
    registry: &ToolRegistry,
    files: &FilePolicy,
) -> String {
    let access = access_text(options.max_access, options.http.is_some());
    let profile = options.profile.as_deref().unwrap_or("<profile>");
    let account = match (options.http, options.profile.as_deref()) {
        (Some(mode), _) if mode.client_google_token => "This server runs remotely over HTTP. \
             Google API calls use the Google access token that the user's MCP client sends \
             with every request; the server does not store it."
            .to_owned(),
        (Some(_), _) => "This server runs remotely over HTTP and works as one Google Cloud \
                         service account, set up by the server operator."
            .to_owned(),
        (None, Some(name)) => format!(
            "This server works as one Google Cloud service account: the profile `{name}`. For \
             another developer account the user starts another server with another profile."
        ),
        (None, None) => "This server works as one Google Cloud service account (the key of \
                         its profile)."
            .to_owned(),
    };
    let packages = if options.packages.is_empty() {
        String::new()
    } else {
        format!(
            " The user's default package name(s) for this profile: {}.",
            options
                .packages
                .iter()
                .map(|p| format!("`{p}`"))
                .collect::<Vec<_>>()
                .join(", ")
        )
    };
    let enabled = registry.enabled_toolsets();
    let enabled_list = if enabled.is_empty() {
        "none".to_owned()
    } else {
        enabled.join(", ")
    };
    let toolsets = if registry.is_dynamic() {
        format!(
            "Toolsets are enabled on demand; enabled at start: {enabled_list}. `list_toolsets` lists \
             all toolsets, `enable_toolset` adds the tools of a toolset to this session and \
             `disable_toolset` removes them (the client gets `notifications/tools/list_changed`). \
             Enable only the toolsets the task needs; the access level does not change."
        )
    } else {
        format!(
            "Enabled toolsets: {enabled_list}; tools of other toolsets (and above the access \
             level) are not registered, and calling them explains what enables them."
        )
    };
    let files_line = if options.http.is_some() {
        if files.is_disabled() {
            "- Local files: this server runs remotely over HTTP and has no file directory, so \
             tools that read or write files (uploads, downloads, listing export and import) are \
             not registered."
                .to_owned()
        } else {
            format!(
                "- Local files: this server runs remotely over HTTP. File arguments (`file` of \
                 upload tools, `save_to` of downloads, `body_file` and `save_to` of \
                 `api_request`, and the files and directories of composite tools) are paths on \
                 the server, not on the user's machine, inside: {roots}. Other paths are \
                 rejected; the server operator copies files in and out of these directories. \
                 Downloads never overwrite existing files. Large content (APKs, reports) is \
                 never returned in responses: it is saved to `save_to` on the server.",
                roots = files.describe_roots(),
            )
        }
    } else if files.is_disabled() {
        "- Local files: local files are disabled on this server, so tools that read or write \
         files (uploads, downloads, listing export and import) are not registered."
            .to_owned()
    } else {
        format!(
            "- Local files: file arguments (`file` of upload tools, `save_to` of downloads, \
             `body_file` and `save_to` of `api_request`, and the files and directories of \
             composite tools) take a path (absolute, or relative to the server's working \
             directory) inside the allowed directories: {roots}. Other paths and symbolic links \
             leading outside are rejected; the user can allow more directories for the \
             server's profile with `play-console-mcp ui`. Downloads \
             never overwrite existing files. Large content (APKs, reports) is never returned in \
             responses: it is saved to `save_to`.",
            roots = files.describe_roots(),
        )
    };
    let composite = if registry
        .iter()
        .any(|tool| matches!(tool.kind, ToolKind::Composite(_)))
    {
        "\n- Composite tools: some tools run several API calls for a common task (their \
         description says what they do): app and release overviews, rollouts, vitals summaries, \
         reports, uploads of app bundles and APKs, internal sharing, store listing export and \
         import, image sync, APK downloads. Prefer them to chains of operation tools; tools that \
         change an edit commit it only on a destructive-level server and otherwise leave the \
         validated edit open and say what is left."
    } else {
        ""
    };
    let custom = if options.custom_tools.is_empty() {
        String::new()
    } else {
        "\n- Custom tools: some tools are defined by the user in `tools.toml`: they call one \
         operation with some arguments fixed and may filter the response; their description \
         says which operation."
            .to_owned()
    };
    // Android Developer Console принимает только вход пользователя: предупредить агента,
    // пока набор включён с учётными данными, которые Google там отклоняет.
    let verification = if registry.toolset_enabled(crate::toolsets::DEV_VERIFICATION_TOOLSET) {
        "\n- Android developer verification (toolset `dev-verification`, Android Developer \
         Console): registers package names and app signing keys for apps distributed outside \
         Google Play. The API accepts only the user's own Google account sign-in (an OAuth \
         client); service account and gcloud tokens are rejected by Google, and the tools \
         return the sign-in hint. Developer identity verification (KYC) is done in the \
         Android Developer Console UI once and cannot be done through the API: check it with \
         `list_developer_accounts` (`verificationState`). Registering a package name or a \
         key, proving key ownership with a signed snippet APK \
         (`verify_android_package_key_ownership`) and submitting a justification go to \
         Google review and cannot be undone through the API: confirm with the user first."
            .to_owned()
    } else {
        String::new()
    };
    format!(
        "Google Play Console MCP server ({level} access). Every operation tool calls one Google \
         Play API operation (Google Play Android Developer API, Play Developer Reporting API, \
         Play Games Services, Play Custom App Publishing, Firebase App Distribution) and \
         returns its JSON response. \
         {account} {toolsets}\n\
         \n\
         - Access: {access}\n\
         - Apps: the Google Play Developer API has no call that lists the apps of a developer \
         account. `search_apps` (Play Developer Reporting API) lists the apps the service \
         account can access; otherwise ask the user for the package name. Tools take the \
         package name explicitly (`packageName`, like `com.example.app`); Reporting API tools \
         take resource names such as `apps/com.example.app/crashRateMetricSet` in `name`.\
         {packages}\n\
         - Edits: store listings, images, tracks and releases, testers, country availability \
         and app details change through an edit. `create_edit` opens one (its `id` is the \
         `editId` of the other edit tools), the edit tools change it, `validate_edit` checks \
         it, and `commit_edit` publishes all its changes at once (destructive level) or \
         `delete_edit` drops it. Nothing is visible to users before the commit. An app has \
         only one active edit: opening a new edit (here, in another tool such as fastlane, or \
         in Play Console) can invalidate the previous one and its uncommitted changes, so use \
         one edit per task and commit or delete it when done. Edits also expire after a period \
         of inactivity. Pass `changesNotSentForReview` to `commit_edit` only as the user asks: \
         it keeps the changes from being sent for review automatically.\n\
         - Firebase App Distribution (toolset `firebase-distribution`): test builds for \
         testers outside Google Play, in a Firebase project. Apps are addressed by the Firebase \
         app ID (`1:1234567890:android:0a1b2c3d4e5f67890`), not by the package name: resource \
         names look like `projects/1234567890/apps/1:1234567890:android:0a1b2c3d4e5f67890`. \
         `firebase_release_upload` uploads an APK or AAB and creates the release; \
         distributing it emails the testers, so it needs the destructive level.\n\
         {verification}\n\
         - Finding operations: `api_search` searches all Google Play API operations by words \
         in English or Russian (names, summaries, paths), including tools not enabled here and \
         operations without a tool, and tells which toolset or setting enables them. Use it \
         when no listed tool fits. `api_request` calls any path of the Google Play APIs (relative to \
         the service host, like `/androidpublisher/v3/applications/com.example.app/reviews` or \
         `/v1beta1/apps/com.example.app/crashRateMetricSet:query`) within the server's access \
         level; toolsets do not limit it. Prefer the dedicated tool when it is registered: it \
         validates arguments and documents the schema.{composite}\n\
         - Arguments: path and query parameters are plain arguments named as in the API \
         (`packageName`, `editId`, `track`, `pageSize`); a JSON request body goes in the \
         `body` argument as a JSON object. Unknown arguments are rejected. 64-bit integers \
         (IDs, version codes, amounts in micros) are strings in the API.\n\
         - Pagination: when there is a next page, the response is wrapped as \
         `{{\"result\": <response>, \"pagination\": {{\"next_page_token\": <token>, \"pass_as\": \
         <argument>}}}}`. Call the same tool again with the same arguments and the token in \
         the argument named by `pass_as` (`pageToken`, `token`, or `pageToken` inside `body` \
         for `body.pageToken`); repeat until `pagination` is missing.\n\
         - Filtering: operation tools with a JSON response, composite tools, custom tools and \
         `api_request` accept an optional `jq` argument, a jq filter (jaq dialect) applied to the JSON response body, \
         for example `[.reviews[] | {{reviewId, authorName}}]` or `[.tracks[] | .track]`. Use \
         it to keep large responses small. Pagination stays outside the filter: a paginated \
         result is still wrapped as `{{\"result\": <filter output>, \"pagination\": {{...}}}}`. \
         Credentials are redacted before the filter runs; the size limit applies to the \
         filtered result. Several outputs are returned as a JSON array, no output as `[]`. \
         Filters cannot read the environment, files or other inputs. A broken filter is \
         reported before the request is sent; a filter that fails at runtime (after the \
         request succeeded) returns an error that says so: do not repeat a request that \
         changed data just to fix the filter. `jq` cannot be combined with `save_to`.{custom}\n\
         - Errors: Google API errors are returned as tool errors with the HTTP status, the \
         Google error status and message. HTTP 403 usually means that the service account is \
         not invited to the Play Console developer account, lacks permission for this app, or \
         that the API is not enabled in its Google Cloud project: tell the user what to check \
         instead of retrying.\n\
         - Large responses are rejected with an error; narrow the request (a smaller \
         `pageSize` or `maxResults`, stricter filters, fewer dimensions and metrics) or \
         select less with `jq`, or save the response to a file with `api_request` and \
         `save_to`.\n\
         - Files: operation tools that upload (app bundles, APKs, images, deobfuscation and \
         expansion files, private apps) take the local file in `file`; the server uploads it \
         (resumable for large files) and returns the API response with the size and SHA-256. \
         APK downloads take `save_to`. Upload session URLs and signed download links are never \
         shown.\n\
         {files_line}\n\
         - Secrets: {key_text} Never ask the user to paste key files, private keys, tokens \
         or passwords into the conversation, and never write them to files, commits or \
         messages. {rejected} Values that look like credentials are replaced with \"[redacted]\" in every response, \
         including errors, and a `note` says when that happened: private keys (PEM) and \
         service account keys, access and refresh tokens, client secrets, API keys, \
         authorization headers, signed URLs (Cloud Storage links with a signature) and \
         resumable upload session URLs. Do not try to recover hidden values; download files \
         and upload files with the server's tools instead.\n\
         - Personal data: reviews, orders and purchases contain data of real users; use it \
         only for the task at hand.",
        level = access_name(options.max_access),
        key_text = key_text(options.http),
        rejected = rejected_text(options.http, profile),
    )
}

/// Уровень доступа для инструкций. В HTTP-режиме уровень задаёт токен доступа клиента
/// (оператор сервера), а не профиль пользователя.
fn access_text(level: AccessLevel, http: bool) -> &'static str {
    match (level, http) {
        (AccessLevel::Read, false) => {
            "This server is read-only: only tools that read data are available. Tools that \
             change data (opening and changing edits, products, subscriptions, users) are \
             enabled when the user allows `write` access for the server's profile, and tools \
             that publish to users, affect money or delete data (committing an edit, refunds, \
             price changes, replies to reviews) with `destructive` access (the user does it \
             with `play-console-mcp ui`, then restarts the client). If a task needs them, ask \
             the user instead of looking for workarounds."
        }
        (AccessLevel::Read, true) => {
            "This server is read-only for this access token: only tools that read data are \
             available. Tools that change data (opening and changing edits, products, \
             subscriptions, users) and tools that publish to users, affect money or delete \
             data (committing an edit, refunds, price changes, replies to reviews) need an \
             access token with a higher access level from the server operator. If a task \
             needs them, ask the user instead of looking for workarounds."
        }
        (AccessLevel::Write, false) => {
            "This server can read and change data, but not publish, delete or affect money: \
             committing an edit, rollouts outside edits, refunds and cancellations, prices and \
             activation of products, users and permissions, public replies to reviews and \
             deleting need `destructive` access for the server's profile (`play-console-mcp \
             ui`). Changes inside an open edit stay invisible to users until it is committed."
        }
        (AccessLevel::Write, true) => {
            "This server can read and change data with this access token, but not publish, \
             delete or affect money: committing an edit, rollouts outside edits, refunds and \
             cancellations, prices and activation of products, users and permissions, public \
             replies to reviews and deleting need an access token with the destructive level \
             from the server operator. Changes inside an open edit stay invisible to users \
             until it is committed."
        }
        (AccessLevel::Destructive, _) => {
            "This server can read, change, publish and delete data. Committing an edit \
             publishes its changes to real users, refunds and cancellations affect money, and \
             deleting is irreversible: confirm such calls with the user unless they explicitly \
             asked for them."
        }
    }
}

/// Где ключ сервисного аккаунта (или откуда access token) — для строки о секретах.
fn key_text(http: Option<HttpMode>) -> &'static str {
    match http {
        None => {
            "the credentials of the profile (a Google Cloud service account key in the system \
             keychain, gcloud impersonation of a service account without any key, or the \
             user's own Google sign-in through their OAuth client, kept in the system keychain) \
             are used only by the server to get short-lived access tokens; they are never passed \
             in tool arguments."
        }
        Some(mode) if mode.client_google_token => {
            "the Google access token comes from the user's MCP client configuration and is \
             used only for the current request; it is never passed in tool arguments."
        }
        Some(_) => {
            "the service account key (a Google Cloud JSON key) is kept on the server and used \
             only by the server to get short-lived access tokens; it is never passed in tool \
             arguments and never leaves the server."
        }
    }
}

/// Что делать, если API отверг ключ или токен (HTTP 401).
fn rejected_text(http: Option<HttpMode>, profile: &str) -> String {
    match http {
        None => format!(
            "If getting a token fails or the API rejects it (HTTP 401), ask the user to check \
             the profile with `play-console-mcp auth status --profile {profile} --check` and to \
             sign in again with `play-console-mcp auth login --profile {profile}` themselves."
        ),
        Some(mode) if mode.client_google_token => {
            "If the API rejects the Google access token (HTTP 401), it has probably expired: \
             ask the user to put a fresh one into their MCP client configuration."
                .to_owned()
        }
        Some(_) => "If the API rejects the key (HTTP 401), ask the user to have the server \
                    operator check the service account key of the server."
            .to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn instructions(options: &ServerOptions) -> String {
        instructions_with(options, &FilePolicy::new(&[]).unwrap())
    }

    fn instructions_with(options: &ServerOptions, files: &FilePolicy) -> String {
        let registry = ToolRegistry::new(options).unwrap();
        server_instructions(options, &registry, files)
    }

    #[test]
    fn instructions_for_http_mode() {
        let http = |level, client_google_token, files: &FilePolicy| {
            let options = ServerOptions {
                max_access: level,
                profile: Some("ci".into()),
                http: Some(HttpMode {
                    client_google_token,
                }),
                ..ServerOptions::default()
            };
            instructions_with(&options, files)
        };
        let disabled = FilePolicy::disabled();
        let read = http(AccessLevel::Read, false, &disabled);
        assert!(read.contains("runs remotely over HTTP"), "{read}");
        assert!(read.contains("server operator"), "{read}");
        assert!(read.contains("kept on the server"), "{read}");
        assert!(read.contains("has no file directory"), "{read}");
        // Профиль и команды CLI к пользователю HTTP-сервера не относятся.
        assert!(!read.contains("play-console-mcp ui"), "{read}");
        assert!(!read.contains("auth login"), "{read}");
        assert!(!read.contains("system keychain"), "{read}");
        let write = http(AccessLevel::Write, false, &disabled);
        assert!(write.contains("destructive level"), "{write}");
        assert!(!write.contains("play-console-mcp ui"), "{write}");

        let dir = tempfile::tempdir().unwrap();
        let files = FilePolicy::new(&[dir.path().to_path_buf()]).unwrap();
        let own = http(AccessLevel::Read, true, &files);
        assert!(own.contains("Google access token that the user's"), "{own}");
        assert!(own.contains("probably expired"), "{own}");
        assert!(own.contains("paths on the server"), "{own}");
        assert!(!own.contains("play-console-mcp ui"), "{own}");
    }

    #[test]
    fn instructions_depend_on_access() {
        let read = instructions(&ServerOptions::default());
        assert!(read.contains("(read-only access)"), "{read}");
        assert!(read.contains("`write` access") && read.contains("`destructive` access"));
        assert!(read.contains("play-console-mcp ui"), "{read}");
        assert!(
            read.contains("Enabled toolsets: apps, releases, reviews, vitals;"),
            "{read}"
        );
        assert!(read.contains("auth login --profile <profile>"), "{read}");
        assert!(read.contains("\"pagination\""), "{read}");
        assert!(read.contains("`create_edit`") && read.contains("`commit_edit`"));
        assert!(read.contains("only one active edit"), "{read}");
        assert!(read.contains("`search_apps`"), "{read}");
        assert!(
            read.contains("Never ask the user to paste key files"),
            "{read}"
        );
        assert!(!read.contains("default package name"), "{read}");
        assert!(read.contains("allowed directories: none"), "{read}");
        assert!(read.contains("- Composite tools:"), "{read}");
        assert!(read.contains("\"[redacted]\""), "{read}");

        let write = instructions(&ServerOptions {
            max_access: AccessLevel::Write,
            toolsets: Some(vec!["listing".into()]),
            profile: Some("work".into()),
            packages: vec!["com.example.app".into()],
            ..ServerOptions::default()
        });
        assert!(write.contains("(write access)"), "{write}");
        assert!(write.contains("Enabled toolsets: listing;"), "{write}");
        assert!(write.contains("auth login --profile work"), "{write}");
        assert!(write.contains("the profile `work`"), "{write}");
        assert!(write.contains("`com.example.app`"), "{write}");

        let all = instructions_with(
            &ServerOptions {
                max_access: AccessLevel::Destructive,
                local_files: false,
                composite_tools: Vec::new(),
                ..ServerOptions::default()
            },
            &FilePolicy::disabled(),
        );
        assert!(all.contains("(destructive access)"), "{all}");
        assert!(all.contains("irreversible"), "{all}");
        assert!(all.contains("local files are disabled"), "{all}");
        assert!(!all.contains("- Composite tools:"), "{all}");

        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let roots = instructions_with(
            &ServerOptions::default(),
            &FilePolicy::new(std::slice::from_ref(&root)).unwrap(),
        );
        // На Windows canonicalize даёт verbatim-путь, а инструкции показывают его без префикса.
        let root = root.display().to_string();
        let shown = root.strip_prefix(r"\\?\").unwrap_or(&root);
        assert!(roots.contains(shown), "{roots}");
    }

    #[test]
    fn size_limit_mentions_completed_changes() {
        assert!(check_size("abc", 3, None).is_ok());
        let err = check_size("abcd", 3, None).unwrap_err();
        assert!(err.message().contains("larger than 3 bytes"), "{err}");
        let err = check_size("abcd", 3, Some(200)).unwrap_err();
        assert!(err.message().contains("succeeded (HTTP 200)"), "{err}");
    }
}
