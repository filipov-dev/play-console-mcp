//! Описание сервисов и операций API Google Play.
//!
//! Таблицы [`apis`], [`operations`], [`excluded_operations`] и [`toolsets`] строит
//! генератор из снимков discovery-документов `spec/*.json` и файла-дополнения
//! `spec/overlay.toml`. Типы этого модуля — контракт между генератором, исполнителем
//! запросов и MCP-сервером.
//!
//! Как MCP-сервер строит запрос из аргументов инструмента:
//!
//! 1. Проверить аргументы по [`OperationDef::input_schema`] (неизвестные, недостающие
//!    и аргументы неверного типа отклоняются).
//! 2. Подставить [`ParamLocation::Path`] в шаблон [`OperationDef::path`]: обычный
//!    `{name}` кодируется как один сегмент пути, `{+name}`
//!    ([`ParamDef::reserved_expansion`]) допускает `/` внутри значения
//!    (`apps/com.example/crashRateMetricSet`), но не `..` и пустые сегменты.
//! 3. [`ParamLocation::Query`] передать в строке запроса под именем
//!    [`ParamDef::api_name`]; повторяющиеся ([`ParamDef::repeated`]) — повтором
//!    `?a=1&a=2`.
//! 4. Тело — аргумент `body`, отправляется JSON-телом ([`BodyKind::Json`]).
//! 5. Отправить запрос на хост сервиса ([`ApiDef::root_url`] по [`OperationDef::api`]).
//!
//! Заголовок `Authorization` (access token сервисного аккаунта) в параметры не входит:
//! его добавляет исполнитель.
//!
//! В [`OperationDef::input_schema`] — только параметры API. Аргументы ядра (путь
//! к локальному файлу у [`OperationDef::media_upload`], обязательный `save_to` у
//! [`OperationDef::media_download`]) добавляет MCP-сервер. Описание инструмента —
//! [`OperationDef::summary`], затем [`OperationDef::description`]: остаток описания
//! discovery, причина уровня доступа, отличного от уровня по HTTP-методу, подсказки
//! про edit и выдачу страницами.

/// HTTP-метод операции.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum HttpMethod {
    Get,
    Post,
    Put,
    Patch,
    Delete,
}

impl HttpMethod {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Get => "GET",
            Self::Post => "POST",
            Self::Put => "PUT",
            Self::Patch => "PATCH",
            Self::Delete => "DELETE",
        }
    }
}

/// Уровень доступа операции (из файла-дополнения или по HTTP-методу).
/// Уровни упорядочены: `Read < Write < Destructive`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum AccessLevel {
    Read,
    Write,
    Destructive,
}

impl AccessLevel {
    /// Разрешает ли текущий уровень операцию с уровнем `required`.
    pub fn allows(self, required: AccessLevel) -> bool {
        required <= self
    }

    /// Имя уровня: `read`, `write` или `destructive`.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Read => "read",
            Self::Write => "write",
            Self::Destructive => "destructive",
        }
    }
}

/// Сервис Google API, из discovery-документа которого построены операции.
#[derive(Debug, Clone, Copy)]
pub struct ApiDef {
    /// Короткое имя сервиса — `name` discovery-документа: `androidpublisher`,
    /// `playdeveloperreporting`, `gamesConfiguration`, `gamesManagement`.
    pub slug: &'static str,
    /// Версия API: `v3`, `v1beta1`, `v1configuration`, `v1management`.
    pub version: &'static str,
    /// `revision` снимка discovery-документа.
    pub revision: &'static str,
    /// Заголовок сервиса (`title`).
    pub title: &'static str,
    /// Корень хоста со слешем на конце, например `https://androidpublisher.googleapis.com/`.
    pub root_url: &'static str,
}

/// Где передаётся параметр операции.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ParamLocation {
    /// Подставляется в шаблон пути (`{name}` или `{+name}`).
    Path,
    /// Передаётся в строке запроса.
    Query,
    /// JSON-тело запроса; у операции не больше одного такого параметра, его имя — `body`.
    Body,
}

/// Тип значения параметра в аргументах инструмента.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ParamType {
    String,
    Integer,
    Number,
    Boolean,
    /// Массив значений повторяющегося параметра запроса.
    Array,
    /// JSON-объект (тело запроса).
    Object,
}

/// Параметр операции.
#[derive(Debug, Clone, Copy)]
pub struct ParamDef {
    /// Ключ в аргументах инструмента. Имена discovery подходят для схемы как есть
    /// (`packageName`, `editId`, `pageToken`); у тела — `body`.
    pub name: &'static str,
    /// Имя в пути или строке запроса, как в discovery-документе.
    pub api_name: &'static str,
    pub location: ParamLocation,
    /// Обязателен ли параметр. Параметры пути обязательны всегда.
    pub required: bool,
    pub description: &'static str,
    pub value_type: ParamType,
    /// Повторяющийся параметр запроса (`repeated: true`): массив передаётся повтором имени.
    pub repeated: bool,
    /// Параметр пути вида `{+name}`: значение может содержать `/`.
    pub reserved_expansion: bool,
}

/// Вид тела запроса.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BodyKind {
    /// `application/json`: аргумент `body` ([`ParamLocation::Body`]).
    Json,
}

/// Вид успешного ответа.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResponseKind {
    /// JSON (у discovery-метода есть `response`).
    Json,
    /// Пустой ответ (у метода нет `response`, например DELETE).
    Empty,
}

/// Загрузка медиа (`supportsMediaUpload`): файл отправляется на путь `/upload/...`.
#[derive(Debug, Clone, Copy)]
pub struct MediaUploadDef {
    /// Шаблон пути простой загрузки (`uploadType=media`) от корня хоста, например
    /// `/upload/androidpublisher/v3/applications/{packageName}/edits/{editId}/bundles`.
    pub simple_path: &'static str,
    /// Шаблон пути resumable-загрузки (`uploadType=resumable`); `None` — не поддерживается.
    pub resumable_path: Option<&'static str>,
    /// Максимальный размер файла в байтах (`maxSize`); `None` — не указан.
    pub max_size: Option<u64>,
    /// Допустимые типы содержимого (`accept`), например `application/octet-stream`, `image/*`.
    pub accept: &'static [&'static str],
}

/// Набор инструментов: несколько ресурсов discovery под одним slug.
#[derive(Debug, Clone, Copy)]
pub struct ToolsetDef {
    /// Короткое английское имя для `--toolsets`, например `releases`.
    pub slug: &'static str,
    /// Описание набора.
    pub description: &'static str,
    /// Включён ли набор по умолчанию.
    pub default_enabled: bool,
    /// Ресурсы discovery набора (`androidpublisher.edits.tracks`), по алфавиту. Пусто у
    /// набора только из составных инструментов (`reports`).
    pub resources: &'static [&'static str],
}

/// Выдача страницами: токен следующей страницы из ответа передаётся параметром запроса.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PaginationDef {
    /// Параметр запроса с токеном страницы: `pageToken` или (старые методы Android
    /// Publisher: отзывы, внутриигровые товары, отменённые покупки) `token`.
    pub request_param: &'static str,
    /// JSON Pointer токена следующей страницы в ответе: `/nextPageToken` или
    /// `/tokenPagination/nextPageToken`.
    pub response_field: &'static str,
}

/// Метод discovery-документа, доступный как MCP-инструмент.
#[derive(Debug, Clone, Copy)]
pub struct OperationDef {
    /// Имя MCP-инструмента («глагол_ресурс», не длиннее 40 символов), уникально.
    pub tool_name: &'static str,
    /// Исходный `id` метода в discovery, например `androidpublisher.edits.tracks.list`.
    pub operation_id: &'static str,
    /// Сервис ([`ApiDef::slug`]).
    pub api: &'static str,
    /// Slug набора инструментов ([`ToolsetDef::slug`]).
    pub toolset: &'static str,
    /// Первое предложение описания метода.
    pub summary: &'static str,
    pub description: &'static str,
    pub method: HttpMethod,
    /// Шаблон пути от корня хоста сервиса, например
    /// `/androidpublisher/v3/applications/{packageName}/edits/{editId}/tracks`.
    pub path: &'static str,
    pub access: AccessLevel,
    pub params: &'static [ParamDef],
    /// Вид тела запроса; `None` — тела нет.
    pub body: Option<BodyKind>,
    pub response: ResponseKind,
    /// Загрузка медиа; `None` — метод файлы не принимает.
    pub media_upload: Option<MediaUploadDef>,
    /// Метод отдаёт содержимое файла с `alt=media` (`supportsMediaDownload`).
    pub media_download: bool,
    /// Ответ постраничный (есть [`OperationDef::pagination`]).
    pub paginated: bool,
    /// Как получить следующую страницу; `None` — ответ не постраничный.
    pub pagination: Option<PaginationDef>,
    /// Метод работает внутри edit (в пути есть `{editId}`).
    pub in_edit: bool,
    /// OAuth-области метода (`scopes` в discovery).
    pub scopes: &'static [&'static str],
    /// JSON Schema аргументов инструмента в виде JSON-текста.
    ///
    /// Объект с `type: object` и `additionalProperties: false`: параметры пути и запроса
    /// и `body` (JSON-тело с раскрытыми `$ref`). Заголовка авторизации в схеме нет.
    pub input_schema: &'static str,
}

impl OperationDef {
    /// Параметры в расположении `location`.
    pub fn params_in(&self, location: ParamLocation) -> impl Iterator<Item = &'static ParamDef> {
        self.params
            .iter()
            .filter(move |param| param.location == location)
    }

    /// Параметр по имени.
    pub fn param(&self, name: &str) -> Option<&'static ParamDef> {
        self.params.iter().find(|param| param.name == name)
    }
}

/// Почему метод discovery не зарегистрирован как MCP-инструмент.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ExclusionReason {
    /// Метод устарел (`deprecated: true` или список устаревших в дополнении).
    Deprecated,
    /// Метод исключён дополнением: им пользуется составной инструмент или он не нужен агенту.
    Overlay,
}

impl ExclusionReason {
    /// Код причины: `deprecated`, `overlay`.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Deprecated => "deprecated",
            Self::Overlay => "overlay",
        }
    }

    /// Объяснение для агента (английский).
    pub fn explanation(self) -> &'static str {
        match self {
            Self::Deprecated => "The method is deprecated in the Google Play API.",
            Self::Overlay => "The method is not exposed as a separate tool.",
        }
    }
}

/// Метод discovery, который не зарегистрирован как MCP-инструмент. Его находит поиск по
/// операциям, а вызвать его можно через `api_request`.
#[derive(Debug, Clone, Copy)]
pub struct ExcludedOperationDef {
    pub operation_id: &'static str,
    pub api: &'static str,
    /// Slug набора инструментов, к которому относится ресурс метода.
    pub toolset: &'static str,
    pub summary: &'static str,
    pub method: HttpMethod,
    /// Шаблон пути от корня хоста сервиса.
    pub path: &'static str,
    /// Уровень доступа, нужный для вызова через `api_request`.
    pub access: AccessLevel,
    pub reason: ExclusionReason,
    /// Что вызвать вместо метода (английский текст для агента); пустая строка — замены нет.
    pub alternative: &'static str,
    /// Загрузка медиа, если метод принимает файл: ей пользуется составной инструмент,
    /// который заменяет метод (загрузка релиза Firebase App Distribution).
    pub media_upload: Option<MediaUploadDef>,
}

// Таблицы `APIS`, `TOOLSETS`, `OPERATIONS` и `EXCLUDED` строит `build.rs` из снимков
// discovery-документов и файла-дополнения.
include!(concat!(env!("OUT_DIR"), "/operations.rs"));

/// Сервисы API в порядке дополнения.
pub fn apis() -> &'static [ApiDef] {
    APIS
}

/// Сервис по slug.
pub fn find_api(slug: &str) -> Option<&'static ApiDef> {
    APIS.iter().find(|api| api.slug == slug)
}

/// Все операции API, отсортированные по имени инструмента.
pub fn operations() -> &'static [OperationDef] {
    OPERATIONS
}

/// Операция по имени MCP-инструмента.
pub fn find(tool_name: &str) -> Option<&'static OperationDef> {
    OPERATIONS
        .binary_search_by(|op| op.tool_name.cmp(tool_name))
        .ok()
        .and_then(|index| OPERATIONS.get(index))
}

/// Методы, не зарегистрированные как инструменты, отсортированные по `operationId`.
pub fn excluded_operations() -> &'static [ExcludedOperationDef] {
    EXCLUDED
}

/// Исключённый метод по `operationId`.
pub fn find_excluded(operation_id: &str) -> Option<&'static ExcludedOperationDef> {
    EXCLUDED
        .binary_search_by(|op| op.operation_id.cmp(operation_id))
        .ok()
        .and_then(|index| EXCLUDED.get(index))
}

/// Наборы инструментов в порядке таблицы дополнения.
pub fn toolsets() -> &'static [ToolsetDef] {
    TOOLSETS
}

/// Набор инструментов по slug.
pub fn find_toolset(slug: &str) -> Option<&'static ToolsetDef> {
    TOOLSETS.iter().find(|toolset| toolset.slug == slug)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn access_levels_are_ordered() {
        assert!(AccessLevel::Destructive.allows(AccessLevel::Write));
        assert!(AccessLevel::Write.allows(AccessLevel::Read));
        assert!(!AccessLevel::Read.allows(AccessLevel::Write));
        assert!(!AccessLevel::Write.allows(AccessLevel::Destructive));
    }
}
