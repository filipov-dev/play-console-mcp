//! Реестр MCP-инструментов сервера.
//!
//! Строится при запуске из `play_console_api::spec::operations()` и составных инструментов
//! ([`ServerOptions::composite_tools`]) с учётом [`ServerOptions`]: инструменты выше
//! `max_access` и вне включённых наборов не регистрируются, поэтому не видны в `tools/list`
//! и не вызываются. Для незарегистрированных, но известных инструментов
//! [`ToolRegistry::unavailable_reason`] объясняет, что их включает.
//!
//! Операции с файлами ([`takes_local_file`]) — загрузка медиа (`supportsMediaUpload`:
//! сборки, APK, изображения, файлы деобфускации, приватные приложения) и скачивание
//! (`supportsMediaDownload`: сгенерированные и системные APK) — получают аргументы ядра:
//! `file` (путь к локальному файлу) и необязательный `content_type` у загрузки,
//! обязательный `save_to` у скачивания ([`crate::request`]). Без
//! [`ServerOptions::local_files`] такие операции и составные инструменты с файлами не
//! регистрируются.
//!
//! Инструменты `api_search` и `api_request` регистрируются всегда и в наборы не входят:
//! первый ничего не меняет, второй ограничен уровнем доступа сервера.
//!
//! Пользовательские инструменты ([`crate::custom_tools`]) регистрируются по уровню доступа
//! своей операции; наборы их не ограничивают.
//!
//! В режиме динамических наборов ([`ServerOptions::dynamic_toolsets`]) реестр — снимок для
//! текущего списка включённых наборов: сервер пересобирает его через
//! [`ToolRegistry::with_toolsets`] при `enable_toolset`/`disable_toolset`. Пустой список
//! наборов в этом режиме означает «ни одного», а не набор по умолчанию.
//!
//! Схема аргументов инструмента операции — `input_schema` операции, аргументы файлов и
//! фильтр `jq` ([`crate::jq`]) у операций с JSON-ответом; описание — `summary`,
//! `description` и уровень доступа, аннотации `readOnlyHint`/`destructiveHint` — по уровню.
//! Составные инструменты тоже получают `jq`.

use std::collections::HashMap;
use std::sync::Arc;

use play_console_api::spec::{
    AccessLevel, HttpMethod, OperationDef, find, find_toolset, operations,
};
use rmcp::model::{JsonObject, Tool, ToolAnnotations};
use serde_json::{Value, json};

use crate::ServerOptions;
use crate::api_request::{API_REQUEST_TOOL, api_request_tool};
use crate::api_search::api_search_tool;
use crate::composite::CompositeTool;
use crate::custom_tools::{BUILT_IN_TOOLS, check_names};
use crate::dynamic_toolsets::{
    ENABLE_TOOLSET_TOOL, disable_toolset_tool, enable_toolset_tool, list_toolsets_tool,
};
use crate::jq::{JQ_ARG, add_jq_argument, takes_jq};
use crate::request::{CONTENT_TYPE_ARG, FILE_ARG, SAVE_TO_ARG, takes_file, takes_save_to};
use crate::toolsets::{effective_toolsets, normalize_toolsets};

/// Максимальная длина имени инструмента: клиенты добавляют к имени префикс сервера
/// (`mcp__<server>__`) и ограничивают итог 64 символами.
pub const MAX_TOOL_NAME_LEN: usize = 40;

/// Что выполняет инструмент.
#[derive(Debug, Clone, Copy)]
pub enum ToolKind {
    /// Сгенерированная операция Google Play API.
    Operation(&'static OperationDef),
    /// Составной инструмент: индекс в `ServerOptions::composite_tools`.
    Composite(usize),
    /// Поиск по операциям ([`crate::api_search`]).
    ApiSearch,
    /// Запрос к любому пути API ([`crate::api_request`]).
    ApiRequest,
    /// Пользовательский инструмент: индекс в `ServerOptions::custom_tools`.
    Custom(usize),
    /// `list_toolsets` (динамические наборы).
    ListToolsets,
    /// `enable_toolset` (динамические наборы).
    EnableToolset,
    /// `disable_toolset` (динамические наборы).
    DisableToolset,
}

/// Зарегистрированный инструмент: описание для `tools/list` и обработчик.
#[derive(Debug, Clone)]
pub struct RegisteredTool {
    pub tool: Tool,
    pub kind: ToolKind,
    /// Уровень доступа инструмента; у `api_request` — максимальный уровень сервера.
    pub access: AccessLevel,
}

/// Набор инструментов, доступных при заданных [`ServerOptions`].
#[derive(Debug, Clone)]
pub struct ToolRegistry {
    tools: Vec<RegisteredTool>,
    index: HashMap<String, usize>,
    /// Включённые наборы (slug).
    toolsets: Vec<String>,
    max_access: AccessLevel,
    /// Инструменты могут работать с локальными файлами ([`ServerOptions::local_files`]).
    local_files: bool,
    /// Составные инструменты сервера (зарегистрированные и нет).
    composite: Vec<CompositeTool>,
    /// Режим динамических наборов ([`ServerOptions::dynamic_toolsets`]).
    dynamic: bool,
    /// Пользовательские инструменты, доступные при уровне доступа сервера: не зависят от
    /// наборов, при пересборке реестра (`with_toolsets`) переносятся как есть.
    custom: Vec<RegisteredTool>,
    /// Пользовательские инструменты, которые не зарегистрированы, и почему.
    disabled_custom: HashMap<String, String>,
}

/// Работает ли операция с локальным файлом: загрузка (`file`) или скачивание медиа
/// (`save_to`). Без локальных файлов такая операция не регистрируется.
pub fn takes_local_file(op: &OperationDef) -> bool {
    takes_file(op) || takes_save_to(op)
}

impl ToolRegistry {
    /// Строит реестр. Ошибка — неизвестный набор инструментов, конфликт имён составных или
    /// пользовательских инструментов или некорректная схема (последнее — ошибка генератора
    /// или составного инструмента).
    pub fn new(options: &ServerOptions) -> Result<Self, String> {
        let selected = match &options.toolsets {
            Some(names) => Some(normalize_toolsets(names)?),
            None => None,
        };
        let toolsets = if options.dynamic_toolsets {
            selected.unwrap_or_default()
        } else {
            effective_toolsets(selected.as_deref())
        };
        check_builtin_names()?;
        check_composite(&options.composite_tools)?;
        let composite_names: Vec<&str> = options.composite_tools.iter().map(|t| t.name).collect();
        check_names(&options.custom_tools, &composite_names)?;
        let mut custom = Vec::new();
        let mut disabled_custom = HashMap::new();
        for (index, tool) in options.custom_tools.iter().enumerate() {
            let op = tool.operation;
            if options.max_access.allows(op.access) {
                custom.push(RegisteredTool {
                    tool: tool.tool()?,
                    kind: ToolKind::Custom(index),
                    access: op.access,
                });
            } else {
                disabled_custom.insert(
                    tool.name.clone(),
                    format!(
                        "custom tool `{}` is disabled: it {} data in Google Play and the server \
                         runs with {} access. Ask the user to {} if this is intended",
                        tool.name,
                        access_verb(op.access),
                        access_name(options.max_access),
                        access_hint(op.access),
                    ),
                );
            }
        }
        Self {
            tools: Vec::new(),
            index: HashMap::new(),
            toolsets,
            max_access: options.max_access,
            local_files: options.local_files,
            composite: options.composite_tools.clone(),
            dynamic: options.dynamic_toolsets,
            custom,
            disabled_custom,
        }
        .populate()
    }

    /// Тот же реестр с другим списком включённых наборов (динамический режим).
    /// Ошибка — неизвестный набор.
    pub fn with_toolsets(&self, toolsets: &[String]) -> Result<Self, String> {
        let toolsets = normalize_toolsets(toolsets)?;
        Self {
            tools: Vec::new(),
            index: HashMap::new(),
            toolsets: if self.dynamic {
                toolsets
            } else {
                effective_toolsets(Some(&toolsets))
            },
            max_access: self.max_access,
            local_files: self.local_files,
            composite: self.composite.clone(),
            dynamic: self.dynamic,
            custom: self.custom.clone(),
            disabled_custom: self.disabled_custom.clone(),
        }
        .populate()
    }

    /// Заполняет пустой реестр инструментами по его настройкам.
    fn populate(self) -> Result<Self, String> {
        let mut registry = self;
        registry.push(RegisteredTool {
            tool: api_search_tool(),
            kind: ToolKind::ApiSearch,
            access: AccessLevel::Read,
        });
        registry.push(RegisteredTool {
            tool: api_request_tool(registry.max_access, registry.local_files),
            kind: ToolKind::ApiRequest,
            access: registry.max_access,
        });
        if registry.dynamic {
            // Управление наборами меняет только список инструментов этого сервера, данных
            // Google Play не касается — уровень чтения.
            for (tool, kind) in [
                (list_toolsets_tool(), ToolKind::ListToolsets),
                (enable_toolset_tool(), ToolKind::EnableToolset),
                (disable_toolset_tool(), ToolKind::DisableToolset),
            ] {
                registry.push(RegisteredTool {
                    tool,
                    kind,
                    access: AccessLevel::Read,
                });
            }
        }
        for op in operations() {
            if registry.operation_enabled(op) {
                let tool = operation_tool(op)?;
                registry.push(RegisteredTool {
                    tool,
                    kind: ToolKind::Operation(op),
                    access: op.access,
                });
            }
        }
        for (index, composite) in registry.composite.clone().iter().enumerate() {
            if registry.composite_enabled(composite) {
                registry.push(RegisteredTool {
                    tool: composite_tool(composite)?,
                    kind: ToolKind::Composite(index),
                    access: composite.access,
                });
            }
        }
        // Пользовательские инструменты пользователь настроил явно: они регистрируются всегда,
        // в том числе в динамическом режиме, и не входят ни в один набор.
        for tool in registry.custom.clone() {
            registry.push(tool);
        }
        Ok(registry)
    }

    fn operation_enabled(&self, op: &OperationDef) -> bool {
        self.max_access.allows(op.access)
            && self.toolset_enabled(op.toolset)
            && (self.local_files || !takes_local_file(op))
    }

    fn composite_enabled(&self, tool: &CompositeTool) -> bool {
        self.max_access.allows(tool.access)
            && self.toolset_enabled(tool.toolset)
            && (self.local_files || !tool.uses_local_files)
    }

    /// Могут ли инструменты работать с локальными файлами.
    pub fn local_files(&self) -> bool {
        self.local_files
    }

    /// Составные инструменты сервера (зарегистрированные и нет).
    pub fn composite_tools(&self) -> &[CompositeTool] {
        &self.composite
    }

    /// Включён ли набор `slug`.
    pub fn toolset_enabled(&self, slug: &str) -> bool {
        self.toolsets.iter().any(|name| name == slug)
    }

    /// Включённые наборы (slug).
    pub fn enabled_toolsets(&self) -> &[String] {
        &self.toolsets
    }

    /// Максимальный уровень доступа сервера.
    pub fn max_access(&self) -> AccessLevel {
        self.max_access
    }

    /// Режим динамических наборов: наборы включаются инструментом `enable_toolset`.
    pub fn is_dynamic(&self) -> bool {
        self.dynamic
    }

    fn push(&mut self, tool: RegisteredTool) {
        self.index
            .insert(tool.tool.name.to_string(), self.tools.len());
        self.tools.push(tool);
    }

    /// Зарегистрированные инструменты в порядке регистрации: `api_search`, `api_request`,
    /// инструменты динамических наборов, операции по имени, составные, пользовательские.
    pub fn iter(&self) -> impl Iterator<Item = &RegisteredTool> {
        self.tools.iter()
    }

    /// Описания инструментов для `tools/list`.
    pub fn tools(&self) -> Vec<Tool> {
        self.tools.iter().map(|t| t.tool.clone()).collect()
    }

    pub fn len(&self) -> usize {
        self.tools.len()
    }

    pub fn is_empty(&self) -> bool {
        self.tools.is_empty()
    }

    pub fn get(&self, name: &str) -> Option<&RegisteredTool> {
        self.index.get(name).and_then(|&i| self.tools.get(i))
    }

    /// Почему известный инструмент не зарегистрирован; `None` — инструмент неизвестен или
    /// зарегистрирован.
    pub fn unavailable_reason(&self, name: &str) -> Option<String> {
        if self.get(name).is_some() {
            return None;
        }
        if let Some(reason) = self.disabled_custom.get(name) {
            return Some(reason.clone());
        }
        // Операция, её набор и альтернатива через `api_request` (у операций с файлами её нет:
        // `api_request` файлов не загружает и не скачивает).
        let (access, toolset, files, alternative) = if let Some(op) = find(name) {
            let alternative = (!takes_local_file(op)).then(|| {
                format!(
                    "or call the operation with `{API_REQUEST_TOOL}` (service `{}`, {} {})",
                    op.api,
                    op.method.as_str(),
                    op.path,
                )
            });
            (op.access, op.toolset, takes_local_file(op), alternative)
        } else {
            let tool = self.composite.iter().find(|tool| tool.name == name)?;
            (tool.access, tool.toolset, tool.uses_local_files, None)
        };
        if !self.local_files && files {
            return Some(format!(
                "tool `{name}` is not available on this server: it reads or writes local files, \
                 and local files are disabled"
            ));
        }
        if !self.max_access.allows(access) {
            return Some(format!(
                "tool `{name}` is disabled: it {} data in Google Play and the server runs with \
                 {} access. Ask the user to {} if this change is intended",
                access_verb(access),
                access_name(self.max_access),
                access_hint(access),
            ));
        }
        if !self.toolset_enabled(toolset) {
            let alternative = alternative
                .map(|text| format!(", {text}"))
                .unwrap_or_default();
            if self.dynamic {
                return Some(format!(
                    "tool `{name}` belongs to toolset `{toolset}`, which is not enabled: call \
                     `{ENABLE_TOOLSET_TOOL}` with `toolset: \"{toolset}\"` first{alternative}"
                ));
            }
            return Some(format!(
                "tool `{name}` belongs to toolset `{toolset}`, which is not enabled (enabled: \
                 {}); the user can enable it for the server's profile in `play-console-mcp ui` \
                 (in HTTP mode: in the HTTP config file of the server){alternative}",
                self.toolsets.join(", "),
            ));
        }
        None
    }
}

/// Проверяет составные инструменты: имена уникальны, не совпадают с операциями и
/// встроенными инструментами, не длиннее [`MAX_TOOL_NAME_LEN`], набор существует.
fn check_composite(tools: &[CompositeTool]) -> Result<(), String> {
    let mut seen: Vec<&str> = BUILT_IN_TOOLS.to_vec();
    for tool in tools {
        if seen.contains(&tool.name) {
            return Err(format!(
                "composite tool `{}` is defined twice or clashes with a built-in tool",
                tool.name
            ));
        }
        if find(tool.name).is_some() {
            return Err(format!(
                "composite tool `{}` clashes with the operation tool of the same name",
                tool.name
            ));
        }
        if tool.name.len() > MAX_TOOL_NAME_LEN || tool.name.is_empty() {
            return Err(format!(
                "composite tool name `{}` must be 1-{MAX_TOOL_NAME_LEN} characters long",
                tool.name
            ));
        }
        if find_toolset(tool.toolset).is_none() {
            return Err(format!(
                "composite tool `{}` belongs to an unknown toolset `{}`",
                tool.name, tool.toolset
            ));
        }
        seen.push(tool.name);
    }
    Ok(())
}

/// Встроенные имена ядра не совпадают с операциями спецификации (ошибка генератора или
/// дополнения).
fn check_builtin_names() -> Result<(), String> {
    for name in BUILT_IN_TOOLS {
        if find(name).is_some() {
            return Err(format!(
                "operation `{name}` clashes with the built-in tool of the same name"
            ));
        }
    }
    Ok(())
}

/// Описание MCP-инструмента для операции.
///
/// Схема — `input_schema` операции плюс добавления ядра: `file` и `content_type` у загрузки,
/// обязательный `save_to` у скачивания, `jq` у операций с JSON-ответом. Описание —
/// `summary`, `description`, пояснения к файлам и уровень доступа.
pub fn operation_tool(op: &'static OperationDef) -> Result<Tool, String> {
    let mut schema: JsonObject = serde_json::from_str(op.input_schema)
        .map_err(|err| format!("{}: invalid input schema: {err}", op.tool_name))?;
    if let Some(media) = &op.media_upload {
        let accept = if media.accept.is_empty() {
            "any type".to_owned()
        } else {
            media.accept.join(", ")
        };
        add_property(
            op.tool_name,
            &mut schema,
            FILE_ARG,
            json!({
                "type": "string",
                "description": "Path of the local file to upload (absolute, or relative to the \
                    server's working directory), inside the directories allowed by the server."
            }),
            true,
        )?;
        add_property(
            op.tool_name,
            &mut schema,
            CONTENT_TYPE_ARG,
            json!({
                "type": "string",
                "description": format!(
                    "Content type of the file. Default: from the file extension. Accepted: \
                     {accept}."
                )
            }),
            false,
        )?;
    }
    if takes_save_to(op) {
        add_property(
            op.tool_name,
            &mut schema,
            SAVE_TO_ARG,
            json!({
                "type": "string",
                "description": "Path of a new local file to save the downloaded content to \
                    (absolute, or relative to the server's working directory). The directory \
                    must exist and be inside the directories allowed by the server; existing \
                    files are never overwritten."
            }),
            true,
        )?;
    }
    if takes_jq(op) {
        add_jq(op.tool_name, &mut schema)?;
    }

    let summary = op.summary.trim();
    let mut description = summary.to_owned();
    let details = op.description.trim();
    if !details.is_empty() && details != summary {
        if !description.is_empty() {
            description.push_str("\n\n");
        }
        description.push_str(details);
    }
    if let Some(media) = &op.media_upload {
        description.push_str(
            "\n\nThe file is read from `file` (a local path inside the allowed directories) and \
             uploaded by the server",
        );
        if op.body.is_some() {
            description.push_str("; `body` carries the metadata of the new resource");
        }
        if let Some(max) = media.max_size {
            description.push_str(&format!(" (at most {} MiB)", max / (1024 * 1024)));
        }
        description.push_str(
            ". The result is the API response with `upload` details (size, SHA-256, protocol).",
        );
    }
    if takes_save_to(op) {
        description.push_str(
            "\n\nThe content is a file: it is saved to `save_to` (a new file inside the allowed \
             directories) and the result reports its path, size and SHA-256.",
        );
    }
    description.push_str("\n\nAccess: ");
    description.push_str(access_description(op.access));

    let mut tool = Tool::new(op.tool_name, description, Arc::new(schema));
    if !summary.is_empty() {
        tool.title = Some(summary.to_owned());
    }
    let idempotent = matches!(op.method, HttpMethod::Put | HttpMethod::Delete);
    tool.annotations = Some(annotations(summary, op.access, Some(idempotent)));
    Ok(tool)
}

/// Описание MCP-инструмента для составного инструмента: его схема с аргументом `jq`,
/// описание с уровнем доступа и аннотации по уровню.
pub fn composite_tool(composite: &CompositeTool) -> Result<Tool, String> {
    let Value::Object(mut schema) = (composite.input_schema)() else {
        return Err(format!(
            "composite tool `{}`: the input schema is not a JSON object",
            composite.name
        ));
    };
    if schema.get("type").and_then(Value::as_str) != Some("object") {
        return Err(format!(
            "composite tool `{}`: the input schema must have `type: object`",
            composite.name
        ));
    }
    add_jq(composite.name, &mut schema)?;
    let mut description = composite.description.trim().to_owned();
    description.push_str("\n\nAccess: ");
    description.push_str(access_description(composite.access));
    let mut tool = Tool::new(composite.name, description, Arc::new(schema));
    tool.annotations = Some(annotations("", composite.access, None));
    Ok(tool)
}

/// Добавляет аргумент `jq`; ошибка — у инструмента уже есть свойство с этим именем.
fn add_jq(tool: &str, schema: &mut JsonObject) -> Result<(), String> {
    if schema
        .get("properties")
        .and_then(|properties| properties.get(JQ_ARG))
        .is_some()
    {
        return Err(format!(
            "{tool}: parameter `{JQ_ARG}` clashes with the response filter argument"
        ));
    }
    schema
        .entry("properties")
        .or_insert_with(|| Value::Object(JsonObject::new()));
    add_jq_argument(schema);
    Ok(())
}

/// Добавляет свойство в схему инструмента; ошибка — свойство с этим именем уже есть.
fn add_property(
    tool: &str,
    schema: &mut JsonObject,
    name: &str,
    property: Value,
    required: bool,
) -> Result<(), String> {
    let properties = schema
        .entry("properties")
        .or_insert_with(|| Value::Object(JsonObject::new()));
    let Value::Object(properties) = properties else {
        return Err(format!("{tool}: `properties` is not an object"));
    };
    if properties.contains_key(name) {
        return Err(format!(
            "{tool}: parameter `{name}` clashes with the argument added by the server"
        ));
    }
    properties.insert(name.to_owned(), property);
    if required {
        let list = schema
            .entry("required")
            .or_insert_with(|| Value::Array(Vec::new()));
        let Value::Array(list) = list else {
            return Err(format!("{tool}: `required` is not an array"));
        };
        list.push(Value::String(name.to_owned()));
    }
    Ok(())
}

/// Текст уровня доступа в описании инструмента.
pub fn access_description(access: AccessLevel) -> &'static str {
    match access {
        AccessLevel::Read => "read-only.",
        AccessLevel::Write => "write (creates or changes data).",
        AccessLevel::Destructive => {
            "destructive (deletes data, publishes changes to users or affects money)."
        }
    }
}

/// Аннотации по уровню доступа. `idempotentHint` имеет смысл только для изменяющих
/// инструментов: `PUT` и `DELETE` идемпотентны, `POST` и `PATCH` — нет.
pub fn annotations(title: &str, access: AccessLevel, idempotent: Option<bool>) -> ToolAnnotations {
    let base = if title.is_empty() {
        ToolAnnotations::new()
    } else {
        ToolAnnotations::with_title(title)
    }
    .open_world(true);
    let changing = |base: ToolAnnotations, destructive: bool| {
        let base = base.read_only(false).destructive(destructive);
        match idempotent {
            Some(idempotent) => base.idempotent(idempotent),
            None => base,
        }
    };
    match access {
        AccessLevel::Read => base.read_only(true),
        AccessLevel::Write => changing(base, false),
        AccessLevel::Destructive => changing(base, true),
    }
}

pub(crate) fn access_verb(access: AccessLevel) -> &'static str {
    match access {
        AccessLevel::Read => "reads",
        AccessLevel::Write => "creates or changes",
        AccessLevel::Destructive => "deletes, publishes or irreversibly changes",
    }
}

/// Название уровня доступа для сообщений и инструкций.
pub fn access_name(access: AccessLevel) -> &'static str {
    match access {
        AccessLevel::Read => "read-only",
        AccessLevel::Write => "write",
        AccessLevel::Destructive => "destructive",
    }
}

/// Что пользователь делает, чтобы включить уровень `access`: права — настройка профиля, на
/// macOS повышение ещё и одобряется Touch ID. Фраза продолжает «Ask the user to …». В
/// HTTP-режиме права сервера и токенов доступа задаёт его файл настроек.
pub fn access_hint(access: AccessLevel) -> String {
    if access == AccessLevel::Read {
        return "keep the read-only access".to_owned();
    }
    format!(
        "allow `{}` access for the server's profile in `play-console-mcp ui` and restart the \
         MCP client (in HTTP mode: in the HTTP config file of the server, for the server and \
         for the access token)",
        access_name(access)
    )
}

#[cfg(test)]
mod tests {
    use play_console_api::spec::toolsets;

    use super::*;
    use crate::composite::{Context, ToolFuture};
    use crate::toolsets::default_toolsets;

    fn options(max_access: AccessLevel, toolsets: Option<&[&str]>) -> ServerOptions {
        ServerOptions {
            max_access,
            toolsets: toolsets.map(|t| t.iter().map(|s| s.to_string()).collect()),
            composite_tools: Vec::new(),
            ..ServerOptions::default()
        }
    }

    fn all() -> Option<&'static [&'static str]> {
        Some(&["all"])
    }

    /// Число инструментов уровня и наборов: операции и всегда зарегистрированные
    /// `api_search` и `api_request`.
    fn count(access: AccessLevel, toolsets: &[&str]) -> usize {
        2 + operations()
            .iter()
            .filter(|op| access.allows(op.access) && toolsets.contains(&op.toolset))
            .count()
    }

    fn all_slugs() -> Vec<&'static str> {
        toolsets().iter().map(|t| t.slug).collect()
    }

    fn run_nothing(_ctx: &Context, _args: Value) -> ToolFuture<'_> {
        Box::pin(async { Ok(json!({})) })
    }

    fn composite(name: &'static str, access: AccessLevel, files: bool) -> CompositeTool {
        CompositeTool {
            name,
            toolset: "releases",
            access,
            description: "Test tool.",
            input_schema: || json!({"type": "object", "additionalProperties": false, "properties": {}}),
            uses_local_files: files,
            run: run_nothing,
        }
    }

    #[test]
    fn schemas_match_operations() {
        assert!(!operations().is_empty());
        for op in operations() {
            let tool = operation_tool(op).unwrap();
            assert_eq!(tool.name, op.tool_name);
            assert!(op.tool_name.len() <= MAX_TOOL_NAME_LEN, "{}", op.tool_name);
            let expected: Value = serde_json::from_str(op.input_schema).unwrap();
            let mut actual = Value::Object((*tool.input_schema).clone());
            // Ядро добавляет `jq` только операциям с JSON-ответом, `file` и `content_type` —
            // загрузкам, обязательный `save_to` — скачиваниям.
            let props = actual["properties"].as_object_mut().unwrap();
            let jq = props.remove("jq");
            assert_eq!(jq.is_some(), crate::jq::takes_jq(op), "{}", op.tool_name);
            assert_eq!(props.remove(FILE_ARG).is_some(), takes_file(op));
            assert_eq!(props.remove(CONTENT_TYPE_ARG).is_some(), takes_file(op));
            assert_eq!(props.remove(SAVE_TO_ARG).is_some(), takes_save_to(op));
            if takes_local_file(op) {
                let required = actual["required"].as_array_mut().unwrap();
                let added = if takes_file(op) {
                    FILE_ARG
                } else {
                    SAVE_TO_ARG
                };
                assert_eq!(required.pop(), Some(json!(added)), "{}", op.tool_name);
                if required.is_empty() && expected.get("required").is_none() {
                    actual.as_object_mut().unwrap().remove("required");
                }
            }
            assert_eq!(actual, expected, "{}", op.tool_name);
            assert_eq!(actual["type"], "object", "{}", op.tool_name);
            assert_eq!(actual["additionalProperties"], false, "{}", op.tool_name);
            let description = tool.description.as_deref().unwrap();
            assert!(description.contains("Access: "), "{}", op.tool_name);
        }
    }

    #[test]
    fn annotations_follow_access_level() {
        for op in operations() {
            let tool = operation_tool(op).unwrap();
            let a = tool.annotations.as_ref().unwrap();
            assert_eq!(a.open_world_hint, Some(true));
            match op.access {
                AccessLevel::Read => {
                    assert_eq!(a.read_only_hint, Some(true), "{}", op.tool_name);
                    assert_eq!(a.destructive_hint, None, "{}", op.tool_name);
                }
                AccessLevel::Write | AccessLevel::Destructive => {
                    assert_eq!(a.read_only_hint, Some(false), "{}", op.tool_name);
                    assert_eq!(
                        a.destructive_hint,
                        Some(op.access == AccessLevel::Destructive),
                        "{}",
                        op.tool_name
                    );
                }
            }
        }
    }

    #[test]
    fn access_filtering() {
        let slugs = all_slugs();
        let read = ToolRegistry::new(&options(AccessLevel::Read, all())).unwrap();
        assert_eq!(read.len(), count(AccessLevel::Read, &slugs));
        assert!(read.iter().all(|t| t.access == AccessLevel::Read));
        assert!(
            read.iter().all(|t| {
                t.tool.annotations.as_ref().and_then(|a| a.read_only_hint) == Some(true)
            })
        );
        assert!(read.get("list_reviews").is_some());
        assert!(read.get("search_apps").is_some());
        assert!(read.get("create_edit").is_none());

        let write = ToolRegistry::new(&options(AccessLevel::Write, all())).unwrap();
        assert_eq!(write.len(), count(AccessLevel::Write, &slugs));
        assert!(write.get("create_edit").is_some());
        assert!(write.get("commit_edit").is_none());
        let destructive = ToolRegistry::new(&options(AccessLevel::Destructive, all())).unwrap();
        assert_eq!(destructive.len(), count(AccessLevel::Destructive, &slugs));
        assert!(destructive.get("commit_edit").is_some());
        assert!(read.len() < write.len() && write.len() < destructive.len());
    }

    #[test]
    fn toolset_filtering() {
        let default = ToolRegistry::new(&options(AccessLevel::Destructive, None)).unwrap();
        assert_eq!(default.enabled_toolsets(), default_toolsets());
        assert_eq!(
            default.len(),
            count(AccessLevel::Destructive, &default_toolsets())
        );
        let empty = ToolRegistry::new(&options(AccessLevel::Destructive, Some(&[]))).unwrap();
        assert_eq!(empty.len(), default.len());

        let chosen = ToolRegistry::new(&options(AccessLevel::Read, Some(&["listing"]))).unwrap();
        assert!(!chosen.is_empty());
        assert!(chosen.iter().all(|t| match t.kind {
            ToolKind::Operation(op) => op.toolset == "listing",
            _ => true,
        }));
        assert!(chosen.get("list_reviews").is_none());

        let err = ToolRegistry::new(&options(AccessLevel::Read, Some(&["Релизы"]))).unwrap_err();
        assert!(err.contains("unknown toolset `Релизы`"), "{err}");
    }

    #[test]
    fn unavailable_reasons_say_what_enables_the_tool() {
        let read = ToolRegistry::new(&options(AccessLevel::Read, all())).unwrap();
        let reason = read.unavailable_reason("create_edit").unwrap();
        assert!(reason.contains("`write` access"), "{reason}");
        let reason = read.unavailable_reason("commit_edit").unwrap();
        assert!(reason.contains("`destructive` access"), "{reason}");
        assert!(read.unavailable_reason("list_reviews").is_none());
        assert!(read.unavailable_reason("no_such_tool").is_none());

        let listing = ToolRegistry::new(&options(AccessLevel::Read, Some(&["listing"]))).unwrap();
        let reason = listing.unavailable_reason("list_reviews").unwrap();
        assert!(reason.contains("toolset `reviews`"), "{reason}");
        assert!(reason.contains("(enabled: listing)"), "{reason}");
        assert!(reason.contains("`play-console-mcp ui`"), "{reason}");
        assert!(reason.contains("HTTP config file"), "{reason}");
    }

    #[test]
    fn file_operations_need_local_files() {
        let full = ToolRegistry::new(&options(AccessLevel::Destructive, all())).unwrap();
        let file_ops: Vec<&OperationDef> = operations()
            .iter()
            .filter(|op| takes_local_file(op))
            .collect();
        for name in [
            "upload_edit_bundle",
            "upload_edit_image",
            "create_account_custom_app",
            "download_generated_apk",
        ] {
            assert!(
                file_ops.iter().any(|op| op.tool_name == name),
                "{name} is not a file operation"
            );
        }
        for op in &file_ops {
            let tool = full.get(op.tool_name).unwrap();
            let required = tool.tool.input_schema["required"].as_array().unwrap();
            let arg = if takes_file(op) {
                FILE_ARG
            } else {
                SAVE_TO_ARG
            };
            assert!(required.contains(&json!(arg)), "{}", op.tool_name);
        }
        // Метаданные приватного приложения — JSON-тело операции.
        let custom_app = full.get("create_account_custom_app").unwrap();
        assert!(custom_app.tool.input_schema["properties"]["body"].is_object());
        assert_eq!(custom_app.access, AccessLevel::Destructive);

        let without = ToolRegistry::new(&ServerOptions {
            local_files: false,
            ..options(AccessLevel::Destructive, all())
        })
        .unwrap();
        for op in &file_ops {
            assert!(without.get(op.tool_name).is_none(), "{}", op.tool_name);
            let reason = without.unavailable_reason(op.tool_name).unwrap();
            assert!(reason.contains("local files are disabled"), "{reason}");
        }
        assert_eq!(without.len(), full.len() - file_ops.len());
        // Без файлов `api_request` не принимает `body_file` и `save_to`.
        let request = without.get(API_REQUEST_TOOL).unwrap();
        assert!(
            request.tool.input_schema["properties"]
                .get("save_to")
                .is_none()
        );
        let request = full.get(API_REQUEST_TOOL).unwrap();
        assert!(
            request.tool.input_schema["properties"]
                .get("save_to")
                .is_some()
        );
    }

    #[test]
    fn composite_tools_follow_access_toolsets_and_files() {
        let tools = vec![
            composite("test_read", AccessLevel::Read, false),
            composite("test_write", AccessLevel::Write, false),
            composite("test_files", AccessLevel::Read, true),
        ];
        let read = ToolRegistry::new(&ServerOptions {
            composite_tools: tools.clone(),
            ..options(AccessLevel::Read, None)
        })
        .unwrap();
        let tool = read.get("test_read").unwrap();
        assert!(matches!(tool.kind, ToolKind::Composite(0)));
        assert!(
            tool.tool
                .description
                .as_deref()
                .unwrap()
                .contains("Access: read-only.")
        );
        assert!(tool.tool.input_schema["properties"].get("jq").is_some());
        let hints = tool.tool.annotations.as_ref().unwrap();
        assert_eq!(hints.read_only_hint, Some(true));
        assert!(read.get("test_files").is_some());
        assert!(read.get("test_write").is_none());
        assert!(
            read.unavailable_reason("test_write")
                .unwrap()
                .contains("`write` access")
        );

        let no_files = ToolRegistry::new(&ServerOptions {
            composite_tools: tools.clone(),
            local_files: false,
            ..options(AccessLevel::Write, None)
        })
        .unwrap();
        let write = no_files.get("test_write").unwrap();
        let hints = write.tool.annotations.as_ref().unwrap();
        assert_eq!(hints.read_only_hint, Some(false));
        assert_eq!(hints.destructive_hint, Some(false));
        assert!(no_files.get("test_files").is_none());
        assert!(
            no_files
                .unavailable_reason("test_files")
                .unwrap()
                .contains("local files are disabled")
        );

        let other = ToolRegistry::new(&ServerOptions {
            composite_tools: tools,
            ..options(AccessLevel::Read, Some(&["apps"]))
        })
        .unwrap();
        let reason = other.unavailable_reason("test_read").unwrap();
        assert!(
            reason.contains("toolset `releases`") && !reason.contains("api_request"),
            "{reason}"
        );

        for bad in [
            vec![composite("list_reviews", AccessLevel::Read, false)],
            vec![composite("api_request", AccessLevel::Read, false)],
            vec![
                composite("twice", AccessLevel::Read, false),
                composite("twice", AccessLevel::Read, false),
            ],
            vec![CompositeTool {
                toolset: "nope",
                ..composite("x", AccessLevel::Read, false)
            }],
        ] {
            assert!(
                ToolRegistry::new(&ServerOptions {
                    composite_tools: bad,
                    ..options(AccessLevel::Read, None)
                })
                .is_err()
            );
        }
    }

    #[test]
    fn real_composite_tools_register_by_level() {
        let read = ToolRegistry::new(&ServerOptions {
            max_access: AccessLevel::Read,
            toolsets: Some(vec!["all".into()]),
            ..ServerOptions::default()
        })
        .unwrap();
        let destructive = ToolRegistry::new(&ServerOptions {
            max_access: AccessLevel::Destructive,
            toolsets: Some(vec!["all".into()]),
            ..ServerOptions::default()
        })
        .unwrap();
        for composite in crate::composite::all() {
            assert!(
                destructive.get(composite.name).is_some(),
                "{}",
                composite.name
            );
            assert_eq!(
                read.get(composite.name).is_some(),
                composite.access == AccessLevel::Read,
                "{}",
                composite.name
            );
        }
        assert!(read.get("app_overview").is_some());
        assert!(read.get("bundle_upload").is_none());
    }
}
