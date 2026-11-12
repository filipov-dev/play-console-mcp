//! Ядро MCP-сервера Google Play Console: регистрация инструментов, уровни доступа,
//! постобработка ответов и инструкции для агентов. Не зависит от транспорта.
//!
//! - [`server`] — обработчик `rmcp` ([`PlayConsoleServer`]) и инструкции для агента;
//! - [`registry`] — какие инструменты регистрируются при заданных [`ServerOptions`];
//! - [`request`] — сборка запроса к API из аргументов инструмента операции;
//! - [`validate`] — проверка аргументов по JSON Schema инструмента (составные инструменты);
//! - [`response`] — представление ответа API (с выдачей страницами) в результате инструмента;
//! - [`error`] — ошибки вызова с текстом для агента;
//! - [`toolsets`] — наборы инструментов (`--toolsets`) и наборы по умолчанию.
//!
//! Транспорт (stdio) и CLI живут в крейте `play-console-mcp`, клиент API —
//! в `play-console-api`.
//!
//! - [`redact`] — вырезание секретов из ответов и ошибок (ключи, токены, подписанные
//!   ссылки, адреса сессий загрузки);
//! - [`files`] — политика доступа к локальным файлам ([`FilePolicy`]);
//! - [`composite`] — составные инструменты, их контракт с сервером и помощник edits;
//!   сервер регистрирует [`ServerOptions::composite_tools`] наравне с инструментами операций;
//! - [`prompts`] — MCP-промпты для частых сценариев.

pub mod api_request;
pub mod api_search;
pub mod composite;
pub mod custom_tools;
pub mod dynamic_toolsets;
pub mod error;
pub mod files;
pub mod jq;
pub mod prompts;
pub mod redact;
pub mod registry;
pub mod request;
pub mod response;
pub mod routes;
pub mod server;
pub mod toolsets;
pub mod validate;

pub use composite::CompositeTool;
pub use custom_tools::{CustomTool, CustomToolDef, CustomToolsFile};
pub use error::ToolError;
pub use files::{FilePolicy, FilePolicyError, LOCAL_FILES_DISABLED};
pub use jq::{JqFilter, JqRunner};
pub use play_console_api;
pub use prompts::PromptDef;
pub use registry::{RegisteredTool, ToolKind, ToolRegistry, access_name};
pub use server::{PlayConsoleServer, SERVER_NAME, Services};
pub use toolsets::{
    ALL_TOOLSETS, Toolset, available_toolsets, default_toolsets, effective_toolsets,
    normalize_toolsets,
};

use play_console_api::AccessLevel;

/// Настройки MCP-сервера.
#[derive(Debug, Clone)]
pub struct ServerOptions {
    /// Максимальный разрешённый уровень доступа. Инструменты выше него не регистрируются.
    pub max_access: AccessLevel,
    /// Включённые наборы инструментов (slug, проверяются [`normalize_toolsets`]).
    /// `None` или пустой список — наборы по умолчанию ([`default_toolsets`]).
    pub toolsets: Option<Vec<String>>,
    /// Профиль (сервисный аккаунт), с которым запущен сервер: подставляется в инструкции
    /// (`play-console-mcp auth login --profile …`).
    pub profile: Option<String>,
    /// Имена пакетов по умолчанию из профиля: подсказка агенту в инструкциях (в Google Play
    /// Developer API нет списка приложений кабинета).
    pub packages: Vec<String>,
    /// Пользовательские инструменты из `tools.toml` ([`custom_tools`]).
    pub custom_tools: Vec<CustomTool>,
    /// Режим динамических наборов ([`dynamic_toolsets`]): при запуске регистрируются только
    /// `api_search`, `api_request`, управление наборами, наборы из `toolsets` (без него — ни
    /// одного) и пользовательские инструменты.
    pub dynamic_toolsets: bool,
    /// Как выполняются фильтры `jq`. По умолчанию — в потоке этого процесса; `serve`
    /// использует отдельный процесс ([`JqRunner::subprocess`]).
    pub jq: JqRunner,
    /// Промпты сервера (`prompts/list`, `prompts/get`). По умолчанию — [`prompts::all`];
    /// пустой список — capability `prompts` не объявляется.
    pub prompts: Vec<PromptDef>,
    /// Бакет отчётов Play Console (`pubsite_prod_…`) из профиля: контекст составных
    /// инструментов (`report_download`).
    pub reports_bucket: Option<String>,
    /// Инструменты могут читать и писать локальные файлы (загрузка и скачивание операций,
    /// `body_file` и `save_to` у `api_request`, составные инструменты с файлами). `false` —
    /// такие инструменты не регистрируются, а любой путь отклоняется
    /// ([`FilePolicy::disabled`]). Сервер stdio работает на машине агента, поэтому по
    /// умолчанию `true`.
    pub local_files: bool,
    /// Составные инструменты, из которых регистрируются подходящие по уровню доступа, набору
    /// и локальным файлам. По умолчанию — [`composite::all`].
    pub composite_tools: Vec<CompositeTool>,
    /// Сервер работает по HTTP на другой машине (`serve --http`): инструкции для агента
    /// говорят об операторе сервера и каталоге на сервере вместо флагов запуска, профиля и
    /// файлов пользователя. `None` — stdio-сервер на машине агента.
    pub http: Option<HttpMode>,
}

/// Особенности HTTP-режима, которые влияют на инструкции для агента.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct HttpMode {
    /// Access token Google присылает клиент MCP в каждом запросе (сервер его не хранит);
    /// иначе токены выпускает сервер по ключу сервисного аккаунта на своей стороне.
    pub client_google_token: bool,
}

impl Default for ServerOptions {
    fn default() -> Self {
        Self {
            max_access: AccessLevel::Read,
            toolsets: None,
            profile: None,
            packages: Vec::new(),
            custom_tools: Vec::new(),
            dynamic_toolsets: false,
            jq: JqRunner::default(),
            prompts: prompts::all(),
            reports_bucket: None,
            local_files: true,
            composite_tools: composite::all(),
            http: None,
        }
    }
}

/// Уровень доступа по флагам `--allow-write` и `--allow-destructive`: удаление подразумевает
/// запись. Единое правило для `serve`, статуса и профилей.
pub fn access_from_flags(allow_write: bool, allow_destructive: bool) -> AccessLevel {
    if allow_destructive {
        AccessLevel::Destructive
    } else if allow_write {
        AccessLevel::Write
    } else {
        AccessLevel::Read
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn destructive_implies_write() {
        assert_eq!(access_from_flags(false, false), AccessLevel::Read);
        assert_eq!(access_from_flags(true, false), AccessLevel::Write);
        assert_eq!(access_from_flags(false, true), AccessLevel::Destructive);
        assert_eq!(access_from_flags(true, true), AccessLevel::Destructive);
    }
}
