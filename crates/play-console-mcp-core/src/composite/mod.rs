//! Составные инструменты: несколько запросов к API (и к адресам, которые выдаёт Google)
//! за один вызов MCP-инструмента.
//!
//! Модуль задаёт контракт между составными инструментами и ядром сервера:
//!
//! - каждый инструмент — отдельный модуль с функцией `tools() -> Vec<CompositeTool>`;
//! - [`all`] собирает их в один список, сервер регистрирует его так же, как инструменты
//!   операций: по уровню доступа ([`CompositeTool::access`]), набору
//!   ([`CompositeTool::toolset`]) и признаку локальных файлов;
//! - ответ инструмента проходит ту же постобработку, что и ответы операций (вырезание
//!   секретов [`crate::redact`], `jq`, обёртка, лимит размера). Инструмент сам не кладёт в
//!   ответ то, чего агенту видеть не нужно: адреса сессий загрузки, подписанные ссылки,
//!   содержимое файлов, ключи.
//!
//! Инструменты обращаются к API только через [`Context::api`], к адресам, выданным Google
//! (сессии resumable-загрузки, подписанные ссылки), — только через [`Context::external`],
//! к локальным файлам — только через [`Context::files`]. Пути операций берутся из таблицы
//! спецификации по `operationId` ([`endpoint`]), а не пишутся строками. Изменения внутри
//! edit идут через помощник [`edits`].

use std::{future::Future, path::PathBuf, pin::Pin, sync::Arc};

use play_console_api::{
    AccessLevel,
    auth::KeyringVault,
    executor::{ApiClient, ApiRequest, HttpMethod, render_path},
    external::ExternalClient,
    spec,
};
use serde_json::Value;

pub mod apk_download;
pub mod app_overview;
pub mod bundle_upload;
pub mod common;
pub mod edits;
pub mod firebase_release;
pub mod image_sync;
pub mod internal_share;
mod listing;
pub mod listing_apply;
pub mod listing_export;
mod media;
pub mod release_manage;
pub mod release_status;
pub mod report_download;
pub mod reporting;
pub mod tracks;
pub mod vitals_summary;

/// Результат вызова составного инструмента: JSON для агента.
pub type ToolResult = Result<Value, ToolError>;

/// Будущее значение результата; инструменты асинхронные.
pub type ToolFuture<'a> = Pin<Box<dyn Future<Output = ToolResult> + Send + 'a>>;

/// Описание составного инструмента.
#[derive(Clone, Copy)]
pub struct CompositeTool {
    /// Имя MCP-инструмента, не длиннее 40 символов, не совпадает с инструментами операций.
    pub name: &'static str,
    /// Slug набора инструментов (один из наборов спецификации, [`spec::toolsets`]).
    pub toolset: &'static str,
    /// Уровень доступа, задаётся явно. Инструмент с edit без commit — `Write`; commit
    /// помощник [`edits`] выполняет, только если уровень сервера — `Destructive`.
    pub access: AccessLevel,
    /// Описание для агента (английский): что делает, когда использовать, что вернёт.
    pub description: &'static str,
    /// JSON Schema аргументов: `type: object`, `additionalProperties: false`.
    pub input_schema: fn() -> Value,
    /// Читает или пишет локальные файлы: без локального режима не регистрируется.
    pub uses_local_files: bool,
    /// Выполнение. Аргументы уже проверены сервером по `input_schema`.
    pub run: for<'a> fn(&'a Context, Value) -> ToolFuture<'a>,
}

impl std::fmt::Debug for CompositeTool {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CompositeTool")
            .field("name", &self.name)
            .field("toolset", &self.toolset)
            .field("access", &self.access)
            .finish_non_exhaustive()
    }
}

/// Окружение вызова: клиенты, файлы, хранилище секретов и данные профиля.
pub struct Context {
    /// Клиент API Google Play (access token добавляет он сам).
    pub api: Arc<ApiClient>,
    /// Клиент для адресов, выданных Google (сессии resumable-загрузки, подписанные ссылки
    /// отчётов и APK): без `Authorization`, только https.
    pub external: Arc<ExternalClient>,
    /// Доступ к локальным файлам по правилам сервера ([`crate::files::FilePolicy`]).
    pub files: Arc<dyn LocalFiles>,
    /// Хранилище секретов, которые создают инструменты.
    pub vault: Arc<dyn SecretVault>,
    /// Профиль сервера: имя и настройки, нужные инструментам.
    pub profile: ProfileInfo,
    /// Уровень доступа сервера. Инструмент проверяет его сам, если отдельный режим вызова
    /// требует уровня выше, чем у самого инструмента (commit edit — `Destructive`).
    pub access: AccessLevel,
}

/// Данные профиля, нужные составным инструментам.
#[derive(Debug, Clone, Default)]
pub struct ProfileInfo {
    /// Имя профиля (один профиль — один сервисный аккаунт).
    pub name: String,
    /// Имена пакетов приложений, сохранённые в профиле (подсказка агенту; инструменты
    /// принимают `packageName` явно).
    pub packages: Vec<String>,
    /// Бакет отчётов Play Console (`pubsite_prod_…`), если сохранён в профиле.
    pub reports_bucket: Option<String>,
}

/// Правила локальных файлов сервера (рабочий каталог, временный каталог, каталоги `allow_path`).
///
/// Реализация ядра проверяет путь, разворачивает символические ссылки и возвращает
/// канонический путь; открывать файл нужно по нему.
pub trait LocalFiles: Send + Sync {
    /// Существующий файл для чтения.
    fn resolve_read(&self, path: &str) -> Result<PathBuf, ToolError>;
    /// Новый файл для записи: родительский каталог существует, сам файл — нет
    /// (существующие файлы не перезаписываются).
    fn resolve_write(&self, path: &str) -> Result<PathBuf, ToolError>;
    /// Каталог для записи нескольких новых файлов (создаётся, если его нет).
    fn resolve_write_dir(&self, path: &str) -> Result<PathBuf, ToolError>;
    /// Существующий каталог для чтения (каталог листинга). Файлы внутри открываются только
    /// после [`Self::resolve_read`]: символическая ссылка внутри каталога может вести наружу.
    /// По умолчанию чтение каталогов не поддерживается.
    fn resolve_read_dir(&self, path: &str) -> Result<PathBuf, ToolError> {
        Err(ToolError::new(format!(
            "reading directories is not supported here: {path}"
        )))
    }
}

/// Хранилище секретов, которые создают сами инструменты. Значения наружу не отдаются:
/// агент получает только имя записи.
pub trait SecretVault: Send + Sync {
    /// Сохранить значение под именем записи (`account`), заменив прежнее.
    fn store(&self, account: &str, value: &str) -> Result<(), ToolError>;
    /// Есть ли запись.
    fn contains(&self, account: &str) -> Result<bool, ToolError>;
}

/// Секреты составных инструментов в системном keyring (отдельный сервис, записи профиля).
impl SecretVault for KeyringVault {
    fn store(&self, account: &str, value: &str) -> Result<(), ToolError> {
        KeyringVault::store(self, account, value).map_err(|err| {
            ToolError::new(format!(
                "cannot store the secret in the system keychain: {err}"
            ))
        })
    }

    fn contains(&self, account: &str) -> Result<bool, ToolError> {
        KeyringVault::contains(self, account)
            .map_err(|err| ToolError::new(format!("cannot read the system keychain: {err}")))
    }
}

pub use crate::error::ToolError;

/// Все составные инструменты. Новый модуль добавляет сюда свой `tools()`.
pub fn all() -> Vec<CompositeTool> {
    let mut tools = Vec::new();
    tools.extend(app_overview::tools());
    tools.extend(release_status::tools());
    tools.extend(release_manage::tools());
    tools.extend(vitals_summary::tools());
    tools.extend(report_download::tools());
    tools.extend(apk_download::tools());
    tools.extend(bundle_upload::tools());
    tools.extend(internal_share::tools());
    tools.extend(listing_export::tools());
    tools.extend(listing_apply::tools());
    tools.extend(image_sync::tools());
    tools.extend(firebase_release::tools());
    tools
}

/// Операция API, найденная по `operationId` в таблице спецификации: среди инструментов
/// операций или среди методов, которые отдельными инструментами не зарегистрированы
/// (ими пользуются составные инструменты).
#[derive(Debug, Clone, Copy)]
pub struct Endpoint {
    pub operation_id: &'static str,
    /// Сервис ([`play_console_api::ApiDef::slug`]).
    pub api: &'static str,
    pub method: HttpMethod,
    /// Шаблон пути от корня хоста сервиса.
    pub path: &'static str,
    pub access: AccessLevel,
}

impl Endpoint {
    /// Запрос с подставленными параметрами пути (`(имя, значение)`, имена — как в шаблоне).
    pub fn request(&self, params: &[(&str, &str)]) -> Result<ApiRequest, ToolError> {
        let path = render_path(self.path, |name| {
            params
                .iter()
                .find(|(param, _)| *param == name)
                .map(|(_, value)| (*value).to_owned())
        })?;
        Ok(ApiRequest::new(self.api, self.method, path))
    }
}

/// Операция по `operationId` (`androidpublisher.edits.insert`). Ошибка значит, что снимок
/// спецификации не совпадает с кодом инструмента.
pub fn endpoint(operation_id: &str) -> Result<Endpoint, ToolError> {
    if let Some(op) = spec::operations()
        .iter()
        .find(|op| op.operation_id == operation_id)
    {
        return Ok(Endpoint {
            operation_id: op.operation_id,
            api: op.api,
            method: op.method,
            path: op.path,
            access: op.access,
        });
    }
    if let Some(op) = spec::find_excluded(operation_id) {
        return Ok(Endpoint {
            operation_id: op.operation_id,
            api: op.api,
            method: op.method,
            path: op.path,
            access: op.access,
        });
    }
    Err(ToolError::new(format!(
        "internal error: the API operation `{operation_id}` is missing from the server's API \
         description"
    )))
}

/// Реализации для тестов составных инструментов.
pub mod testing {
    use std::{
        collections::HashMap,
        path::{Component, Path, PathBuf},
        sync::{Arc, Mutex},
        time::Duration,
    };

    use play_console_api::{
        AccessLevel, ApiClient, ClientConfig, ServiceHosts,
        executor::{ApiError, RetryPolicy},
        external::ExternalClient,
        oauth::StaticToken,
    };

    use super::{Context, LocalFiles, ProfileInfo, SecretVault, ToolError};

    /// Контекст для тестов: все сервисы API на одном адресе (`wiremock`), постоянный
    /// токен, повторы без пауз, внешние адреса по http на loopback.
    pub fn context(
        base_url: &str,
        access: AccessLevel,
        files: Arc<dyn LocalFiles>,
    ) -> Result<Context, ApiError> {
        let config = ClientConfig {
            services: ServiceHosts::all_at(base_url)?,
            tokens: Some(Arc::new(StaticToken::new("test-access-token"))),
            service_tokens: Default::default(),
            timeout: Duration::from_secs(10),
            max_response_bytes: 1024 * 1024,
            retry: RetryPolicy {
                max_retries: 0,
                default_delay: Duration::from_millis(1),
                max_delay: Duration::from_millis(10),
            },
        };
        Ok(Context {
            api: Arc::new(ApiClient::new(config)?),
            external: Arc::new(
                ExternalClient::new(Duration::from_secs(10), 1024 * 1024)?.allow_loopback_http(),
            ),
            files,
            vault: Arc::new(MemoryVault::default()),
            profile: ProfileInfo {
                name: "test".into(),
                ..ProfileInfo::default()
            },
            access,
        })
    }

    /// Файлы только внутри одного каталога (обычно `tempfile::TempDir`).
    pub struct DirFiles {
        root: PathBuf,
    }

    impl DirFiles {
        pub fn new(root: &Path) -> Self {
            Self {
                root: root.to_path_buf(),
            }
        }

        fn inside(&self, path: &str) -> Result<PathBuf, ToolError> {
            let candidate = self.root.join(path);
            let escapes = candidate
                .components()
                .any(|c| matches!(c, Component::ParentDir));
            if escapes || !candidate.starts_with(&self.root) {
                return Err(ToolError::new(format!(
                    "path is outside the allowed directories: {path}"
                )));
            }
            Ok(candidate)
        }
    }

    impl LocalFiles for DirFiles {
        fn resolve_read(&self, path: &str) -> Result<PathBuf, ToolError> {
            let p = self.inside(path)?;
            if !p.is_file() {
                return Err(ToolError::new(format!("file not found: {path}")));
            }
            Ok(p)
        }

        fn resolve_write(&self, path: &str) -> Result<PathBuf, ToolError> {
            let p = self.inside(path)?;
            if p.exists() {
                return Err(ToolError::new(format!("file already exists: {path}")));
            }
            Ok(p)
        }

        fn resolve_write_dir(&self, path: &str) -> Result<PathBuf, ToolError> {
            let p = self.inside(path)?;
            std::fs::create_dir_all(&p).map_err(|e| ToolError::new(e.to_string()))?;
            Ok(p)
        }

        fn resolve_read_dir(&self, path: &str) -> Result<PathBuf, ToolError> {
            let p = self.inside(path)?;
            if !p.is_dir() {
                return Err(ToolError::new(format!("directory not found: {path}")));
            }
            Ok(p)
        }
    }

    /// Хранилище секретов в памяти.
    #[derive(Default)]
    pub struct MemoryVault {
        items: Mutex<HashMap<String, String>>,
    }

    impl MemoryVault {
        /// Значение записи — только для проверок в тестах.
        pub fn value(&self, account: &str) -> Option<String> {
            self.items.lock().ok()?.get(account).cloned()
        }
    }

    impl SecretVault for MemoryVault {
        fn store(&self, account: &str, value: &str) -> Result<(), ToolError> {
            self.items
                .lock()
                .map_err(|_| ToolError::new("vault lock poisoned"))?
                .insert(account.to_string(), value.to_string());
            Ok(())
        }

        fn contains(&self, account: &str) -> Result<bool, ToolError> {
            Ok(self
                .items
                .lock()
                .map_err(|_| ToolError::new("vault lock poisoned"))?
                .contains_key(account))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn edits_endpoints_come_from_the_spec() {
        for (id, method) in [
            (edits::INSERT, HttpMethod::Post),
            (edits::VALIDATE, HttpMethod::Post),
            (edits::COMMIT, HttpMethod::Post),
            (edits::DELETE, HttpMethod::Delete),
        ] {
            let endpoint = endpoint(id).unwrap();
            assert_eq!(endpoint.method, method, "{id}");
            assert_eq!(endpoint.api, "androidpublisher", "{id}");
        }
        assert_eq!(
            endpoint(edits::COMMIT).unwrap().access,
            AccessLevel::Destructive
        );
        let request = endpoint(edits::VALIDATE)
            .unwrap()
            .request(&[("packageName", "com.example.app"), ("editId", "e/1")])
            .unwrap();
        assert_eq!(
            request.path,
            "/androidpublisher/v3/applications/com.example.app/edits/e%2F1:validate"
        );
        assert!(
            endpoint(edits::VALIDATE)
                .unwrap()
                .request(&[("packageName", "com.example.app")])
                .is_err()
        );
        assert!(endpoint("androidpublisher.nothing").is_err());
    }

    #[test]
    fn composite_tools_are_consistent() {
        let tools = all();
        let mut names: Vec<&str> = tools.iter().map(|tool| tool.name).collect();
        names.sort_unstable();
        names.dedup();
        assert_eq!(names.len(), tools.len(), "duplicate composite tool names");
        for tool in &tools {
            assert!(tool.name.len() <= 40, "{}", tool.name);
            assert!(
                spec::find(tool.name).is_none(),
                "{} clashes with an operation",
                tool.name
            );
            assert!(
                spec::find_toolset(tool.toolset).is_some(),
                "{}",
                tool.toolset
            );
            let schema = (tool.input_schema)();
            assert_eq!(schema["type"], "object", "{}", tool.name);
            assert_eq!(schema["additionalProperties"], false, "{}", tool.name);
            assert!(!tool.description.is_empty());
        }
    }

    #[test]
    fn api_errors_become_tool_errors_without_secrets() {
        let err = ToolError::from(play_console_api::executor::ApiError::Transport(
            "timeout for https://storage.googleapis.com/b/o?X-Goog-Signature=abc".into(),
        ));
        assert!(!err.message().contains("X-Goog-Signature"), "{err}");
        assert!(err.message().contains("signed URL"), "{err}");
    }
}
