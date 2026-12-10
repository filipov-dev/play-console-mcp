//! Построение таблиц операций из discovery-документов и файла-дополнения и генерация
//! Rust-кода.
//!
//! Этапы: сервисы → наборы и ресурсы → разбор методов (параметры, тело, ответ, медиа,
//! выдача, уровень доступа, причина исключения) → имена инструментов → замены
//! исключённых методов → описания и схемы аргументов → проверки → вывод `APIS`,
//! `TOOLSETS`, `OPERATIONS` и `EXCLUDED` и отчёта.
//!
//! Ошибки, которые исправляются правкой дополнения (ресурс без набора, длинное или
//! повторяющееся имя, ссылка на несуществующий метод), собираются в список и выводятся
//! разом: так скрипт обновления снимков показывает все проблемы новой версии за один
//! прогон. Ошибки формы discovery (неизвестный тип параметра, ключ схемы) роняют сборку
//! сразу.
//!
//! Порядок ключей в discovery-документах Google случаен (и может сохраниться, если
//! у `serde_json` включена фича `preserve_order`), поэтому все обходы объектов идут по
//! отсортированным ключам, а JSON Schema сериализуется с ключами по алфавиту.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;

use serde_json::{Map, Value, json};

use crate::access::Exceptions;
use crate::naming::{
    MAX_TOOL_NAME, Nouns, apply, first_sentence, is_valid_tool_name, rest_after_first_sentence,
    template,
};
use crate::overlay::{Level, Overlay};
use crate::schema::{Resolver, describe_with_enum};

/// Ключи метода discovery, которые генератор понимает.
const METHOD_KEYS: &[&str] = &[
    "id",
    "path",
    "flatPath",
    "httpMethod",
    "description",
    "parameters",
    "parameterOrder",
    "request",
    "response",
    "scopes",
    "deprecated",
    "supportsMediaUpload",
    "mediaUpload",
    "supportsMediaDownload",
    "useMediaDownloadService",
];

/// Ключи параметра discovery, которые генератор понимает.
const PARAM_KEYS: &[&str] = &[
    "type",
    "format",
    "location",
    "required",
    "description",
    "pattern",
    "enum",
    "enumDescriptions",
    "enumDeprecated",
    "deprecated",
    "repeated",
    "default",
    "minimum",
    "maximum",
];

const HTTP_METHODS: &[&str] = &["GET", "POST", "PUT", "PATCH", "DELETE"];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Location {
    Path,
    Query,
    Body,
}

impl Location {
    fn rust_name(self) -> &'static str {
        match self {
            Self::Path => "ParamLocation::Path",
            Self::Query => "ParamLocation::Query",
            Self::Body => "ParamLocation::Body",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Exclusion {
    Deprecated,
    Overlay,
}

impl Exclusion {
    fn rust_name(self) -> &'static str {
        match self {
            Self::Deprecated => "ExclusionReason::Deprecated",
            Self::Overlay => "ExclusionReason::Overlay",
        }
    }

    fn as_str(self) -> &'static str {
        match self {
            Self::Deprecated => "deprecated",
            Self::Overlay => "overlay",
        }
    }
}

#[derive(Debug, Clone)]
struct Param {
    /// Ключ в аргументах инструмента.
    name: String,
    /// Имя в пути или строке запроса, как в discovery.
    api_name: String,
    location: Location,
    required: bool,
    description: String,
    /// Имя варианта `ParamType` в `spec.rs`.
    value_type: &'static str,
    repeated: bool,
    reserved_expansion: bool,
    /// JSON Schema значения без описания.
    schema: Value,
}

#[derive(Debug, Clone)]
struct MediaUpload {
    simple_path: String,
    resumable_path: Option<String>,
    max_size: Option<u64>,
    accept: Vec<String>,
}

#[derive(Debug, Clone)]
struct Pagination {
    request_param: &'static str,
    response_field: &'static str,
}

#[derive(Debug)]
struct Operation {
    method_id: String,
    api: String,
    /// `id` ресурса: `androidpublisher.edits.tracks`.
    resource: String,
    /// Имя метода в ресурсе: `update`.
    method_name: String,
    toolset: String,
    tool_name: String,
    summary: String,
    /// Описание discovery без первого предложения.
    details: String,
    description: String,
    http_method: &'static str,
    path: String,
    access: Level,
    access_reason: Option<String>,
    params: Vec<Param>,
    has_body: bool,
    has_response: bool,
    media_upload: Option<MediaUpload>,
    media_download: bool,
    pagination: Option<Pagination>,
    in_edit: bool,
    scopes: Vec<String>,
    exclusion: Option<Exclusion>,
    alternative: String,
    input_schema: String,
}

pub struct Output {
    /// Код `operations.rs`; пустой, если есть ошибки.
    pub code: String,
    /// Отчёт (JSON); пишется и при ошибках, чтобы скрипт обновления показал имена.
    pub report: String,
    /// Ошибки согласования снимков и дополнения.
    pub errors: Vec<String>,
}

/// Генерирует исходный код `operations.rs` и отчёт. `docs` — разобранные снимки в порядке
/// `[[apis]]` дополнения.
pub fn generate(docs: &[Value], overlay: &Overlay) -> Output {
    let mut errors = Vec::new();
    assert_eq!(
        docs.len(),
        overlay.apis.len(),
        "число снимков не совпадает с [[apis]]"
    );
    check_apis(docs, overlay, &mut errors);

    let mut resources = BTreeSet::new();
    let mut raw_methods = Vec::new();
    for doc in docs {
        let api = str_of(doc, "name");
        collect(
            doc.get("resources").and_then(Value::as_object),
            &api,
            &mut resources,
            &mut raw_methods,
        );
    }
    let owners: BTreeSet<String> = raw_methods.iter().map(|m| m.0.clone()).collect();
    let toolset_of = check_toolsets(overlay, &owners, &mut errors);

    let exceptions = Exceptions::new(&overlay.access, &mut errors);
    let mut operations = Vec::new();
    for (resource, method_name, raw) in &raw_methods {
        let api = resource.split('.').next().unwrap_or_default();
        let doc = docs
            .iter()
            .find(|doc| doc.get("name").and_then(Value::as_str) == Some(api))
            .unwrap_or_else(|| panic!("нет документа {api}"));
        let toolset = toolset_of.get(resource).cloned().unwrap_or_default();
        operations.push(parse_method(
            doc,
            api,
            resource,
            method_name,
            raw,
            toolset,
            &exceptions,
            &mut errors,
        ));
    }

    mark_exclusions(overlay, &mut operations, &mut errors);
    check_references(overlay, &exceptions, &resources, &operations, &mut errors);
    assign_names(overlay, &mut operations, &mut errors);
    disambiguate_summaries(overlay, &mut operations);
    resolve_alternatives(overlay, &mut operations, &mut errors);
    let edit_tools = edit_tools(&operations);
    for op in operations.iter_mut().filter(|op| op.exclusion.is_none()) {
        op.description = describe(op, &edit_tools);
        op.input_schema = input_schema(&op.method_id, &op.params);
    }
    check_invariants(overlay, &operations, &mut errors);

    let (mut kept, mut excluded): (Vec<Operation>, Vec<Operation>) = operations
        .into_iter()
        .partition(|op| op.exclusion.is_none());
    kept.sort_by(|a, b| a.tool_name.cmp(&b.tool_name));
    excluded.sort_by(|a, b| a.method_id.cmp(&b.method_id));
    let code = if errors.is_empty() {
        emit(docs, overlay, &kept, &excluded)
    } else {
        String::new()
    };
    Output {
        code,
        report: report(overlay, &kept, &excluded, &errors),
        errors,
    }
}

fn str_of(value: &Value, key: &str) -> String {
    value
        .get(key)
        .and_then(Value::as_str)
        .unwrap_or_else(|| panic!("нет строкового поля {key}"))
        .to_owned()
}

/// Объект с ключами по алфавиту: порядок ключей discovery случаен.
fn sorted_entries(map: &Map<String, Value>) -> Vec<(&String, &Value)> {
    let mut entries: Vec<(&String, &Value)> = map.iter().collect();
    entries.sort_by(|a, b| a.0.cmp(b.0));
    entries
}

/// Сервисы дополнения совпадают с документами и уникальны.
fn check_apis(docs: &[Value], overlay: &Overlay, errors: &mut Vec<String>) {
    let mut slugs = BTreeSet::new();
    for (api, doc) in overlay.apis.iter().zip(docs) {
        if !slugs.insert(api.slug.as_str()) {
            errors.push(format!("[[apis]]: сервис {} повторяется", api.slug));
        }
        let name = str_of(doc, "name");
        let version = str_of(doc, "version");
        if name != api.slug || version != api.version {
            errors.push(format!(
                "[[apis]]: {} содержит {name} {version}, а не {} {}",
                api.file, api.slug, api.version
            ));
        }
        let service_path = doc
            .get("servicePath")
            .and_then(Value::as_str)
            .unwrap_or_default();
        assert!(
            service_path.is_empty() || service_path.ends_with('/'),
            "{name}: servicePath {service_path} без / на конце"
        );
        let root = str_of(doc, "rootUrl");
        assert!(
            root.starts_with("https://") && root.ends_with(".googleapis.com/"),
            "{name}: неожиданный rootUrl {root}"
        );
    }
}

/// Обходит ресурсы документа: `id` всех ресурсов и методы (ресурс, имя, объект)
/// по отсортированным именам.
fn collect(
    resources: Option<&Map<String, Value>>,
    prefix: &str,
    all: &mut BTreeSet<String>,
    out: &mut Vec<(String, String, Value)>,
) {
    let Some(resources) = resources else {
        return;
    };
    for (name, resource) in sorted_entries(resources) {
        let id = format!("{prefix}.{name}");
        all.insert(id.clone());
        if let Some(methods) = resource.get("methods").and_then(Value::as_object) {
            for (method, raw) in sorted_entries(methods) {
                out.push((id.clone(), method.clone(), raw.clone()));
            }
        }
        collect(
            resource.get("resources").and_then(Value::as_object),
            &id,
            all,
            out,
        );
    }
}

/// Наборы: корректные уникальные slug, каждый ресурс с методами ровно в одном наборе,
/// в дополнении нет ресурсов без методов. Возвращает ресурс → slug набора.
fn check_toolsets(
    overlay: &Overlay,
    owners: &BTreeSet<String>,
    errors: &mut Vec<String>,
) -> BTreeMap<String, String> {
    let mut slugs = BTreeSet::new();
    let mut map = BTreeMap::new();
    for toolset in &overlay.toolsets {
        if !is_valid_slug(&toolset.slug) {
            errors.push(format!("недопустимый slug набора {}", toolset.slug));
        }
        if !slugs.insert(toolset.slug.as_str()) {
            errors.push(format!("slug набора {} повторяется", toolset.slug));
        }
        if toolset.description.trim().is_empty() {
            errors.push(format!("у набора {} нет описания", toolset.slug));
        }
        for resource in &toolset.resources {
            if let Some(other) = map.insert(resource.clone(), toolset.slug.clone()) {
                errors.push(format!(
                    "ресурс {resource} указан в наборах {other} и {}",
                    toolset.slug
                ));
            }
            if !owners.contains(resource) {
                errors.push(format!(
                    "ресурса {resource} из набора {} нет в снимках (или у него нет методов)",
                    toolset.slug
                ));
            }
        }
    }
    for resource in owners {
        if !map.contains_key(resource) {
            errors.push(format!(
                "ресурс {resource} не входит ни в один набор: добавь его в resources [[toolsets]] spec/overlay.toml"
            ));
        }
    }
    map
}

fn is_valid_slug(slug: &str) -> bool {
    slug.starts_with(|c: char| c.is_ascii_lowercase())
        && !slug.ends_with('-')
        && slug
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
}

#[allow(clippy::too_many_arguments)]
fn parse_method(
    doc: &Value,
    api: &str,
    resource: &str,
    method_name: &str,
    raw: &Value,
    toolset: String,
    exceptions: &Exceptions<'_>,
    errors: &mut Vec<String>,
) -> Operation {
    let object = raw.as_object().expect("метод не является объектом");
    let method_id = str_of(raw, "id");
    assert_eq!(
        method_id,
        format!("{resource}.{method_name}"),
        "id метода не совпадает с его местом в документе"
    );
    for key in object.keys() {
        assert!(
            METHOD_KEYS.contains(&key.as_str()),
            "{method_id}: неподдерживаемый ключ метода {key}"
        );
    }
    let http_method = HTTP_METHODS
        .iter()
        .copied()
        .find(|m| raw.get("httpMethod").and_then(Value::as_str) == Some(*m))
        .unwrap_or_else(|| panic!("{method_id}: неподдерживаемый httpMethod"));
    let service_path = doc
        .get("servicePath")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let path = format!("/{service_path}{}", str_of(raw, "path"));
    let (access, access_reason) = exceptions.access_for(&method_id, http_method, errors);

    let mut params = parse_params(&method_id, raw);
    let mut resolver = Resolver::new(api, doc);
    let media_upload = parse_media_upload(&method_id, raw);
    let has_body = match raw.get("request") {
        Some(request) => {
            let id = request
                .get("$ref")
                .and_then(Value::as_str)
                .unwrap_or_else(|| panic!("{method_id}: request без $ref"));
            let schema = resolver.resolve_ref(id);
            let non_empty = schema
                .get("properties")
                .and_then(Value::as_object)
                .is_some_and(|p| !p.is_empty());
            let own = schema
                .get("description")
                .and_then(Value::as_str)
                .map(|s| format!(" {s}"))
                .unwrap_or_default();
            let mut schema = schema;
            if let Some(object) = schema.as_object_mut() {
                object.remove("description");
            }
            params.push(Param {
                name: "body".to_owned(),
                api_name: "body".to_owned(),
                location: Location::Body,
                // Тело с метаданными загрузки необязательно: главное — сам файл.
                required: non_empty && media_upload.is_none(),
                description: format!("Request body: `{id}` object.{own}"),
                value_type: "Object",
                repeated: false,
                reserved_expansion: false,
                schema,
            });
            true
        }
        None => false,
    };
    check_path_params(&method_id, &path, &params);
    if let Some(upload) = &media_upload {
        let placeholders = |path: &str| placeholders(path).into_iter().collect::<BTreeSet<_>>();
        assert_eq!(
            placeholders(&upload.simple_path),
            placeholders(&path),
            "{method_id}: параметры пути загрузки не совпадают с путём метода"
        );
    }
    let response_id = raw.get("response").map(|r| {
        r.get("$ref")
            .and_then(Value::as_str)
            .unwrap_or_else(|| panic!("{method_id}: response без $ref"))
            .to_owned()
    });
    let pagination = pagination(doc, &params, response_id.as_deref());
    let mut scopes: Vec<String> = raw
        .get("scopes")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(str::to_owned)
        .collect();
    scopes.sort();
    scopes.dedup();
    let description = raw
        .get("description")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let summary = first_sentence(description);
    let in_edit = params
        .iter()
        .any(|p| p.location == Location::Path && p.api_name == "editId");
    let deprecated = raw.get("deprecated").and_then(Value::as_bool) == Some(true);

    Operation {
        api: api.to_owned(),
        resource: resource.to_owned(),
        method_name: method_name.to_owned(),
        toolset,
        tool_name: String::new(),
        summary,
        details: rest_after_first_sentence(description),
        description: String::new(),
        http_method,
        path,
        access,
        access_reason: access_reason.map(str::to_owned),
        params,
        has_body,
        has_response: response_id.is_some(),
        media_upload,
        media_download: raw.get("supportsMediaDownload").and_then(Value::as_bool) == Some(true),
        pagination,
        in_edit,
        scopes,
        exclusion: deprecated.then_some(Exclusion::Deprecated),
        alternative: String::new(),
        input_schema: String::new(),
        method_id,
    }
}

/// Параметры пути и запроса: сначала в порядке `parameterOrder`, затем по имени.
/// Устаревшие параметры запроса в схему не попадают (их можно передать через `api_request`).
fn parse_params(method_id: &str, raw: &Value) -> Vec<Param> {
    let Some(parameters) = raw.get("parameters").and_then(Value::as_object) else {
        return Vec::new();
    };
    let order: Vec<&str> = raw
        .get("parameterOrder")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect();
    let mut names: Vec<&String> = parameters.keys().collect();
    names.sort_by_key(|name| {
        (
            order.iter().position(|o| o == name).unwrap_or(usize::MAX),
            name.to_string(),
        )
    });
    let mut params = Vec::new();
    for name in names {
        let param = &parameters[name];
        let object = param.as_object().expect("параметр не является объектом");
        for key in object.keys() {
            assert!(
                PARAM_KEYS.contains(&key.as_str()),
                "{method_id}: неподдерживаемый ключ параметра {name}: {key}"
            );
        }
        let location = match param.get("location").and_then(Value::as_str) {
            Some("path") => Location::Path,
            Some("query") => Location::Query,
            other => panic!("{method_id}: неподдерживаемое расположение {name}: {other:?}"),
        };
        if location == Location::Query
            && param.get("deprecated").and_then(Value::as_bool) == Some(true)
        {
            continue;
        }
        let repeated = param.get("repeated").and_then(Value::as_bool) == Some(true);
        assert!(
            !(repeated && location == Location::Path),
            "{method_id}: повторяющийся параметр пути {name}"
        );
        let required = location == Location::Path
            || param.get("required").and_then(Value::as_bool) == Some(true);
        let (schema, value_type) = param_schema(method_id, name, object, repeated);
        params.push(Param {
            name: name.clone(),
            api_name: name.clone(),
            location,
            required,
            description: describe_with_enum(object).unwrap_or_default(),
            value_type,
            repeated,
            // Уточняется по шаблону пути в check_path_params.
            reserved_expansion: false,
            schema,
        });
    }
    params
}

/// Схема и тип простого параметра (path, query).
fn param_schema(
    method_id: &str,
    name: &str,
    object: &Map<String, Value>,
    repeated: bool,
) -> (Value, &'static str) {
    let kind = object
        .get("type")
        .and_then(Value::as_str)
        .unwrap_or_else(|| panic!("{method_id}: у параметра {name} нет type"));
    let value_type = match kind {
        "string" => "String",
        "integer" => "Integer",
        "number" => "Number",
        "boolean" => "Boolean",
        other => panic!("{method_id}: неподдерживаемый тип {other} параметра {name}"),
    };
    let mut item = Map::new();
    item.insert("type".into(), json!(kind));
    for key in ["format", "enum", "pattern", "default", "minimum", "maximum"] {
        if let Some(value) = object.get(key) {
            item.insert(key.into(), value.clone());
        }
    }
    if matches!(
        object.get("format").and_then(Value::as_str),
        Some("uint32" | "uint64")
    ) && kind == "integer"
        && !item.contains_key("minimum")
    {
        item.insert("minimum".into(), json!(0));
    }
    if repeated {
        (
            json!({ "type": "array", "items": Value::Object(item) }),
            "Array",
        )
    } else {
        (Value::Object(item), value_type)
    }
}

/// Загрузка медиа: пути простой и resumable-загрузки, размер, типы содержимого.
fn parse_media_upload(method_id: &str, raw: &Value) -> Option<MediaUpload> {
    if raw.get("supportsMediaUpload").and_then(Value::as_bool) != Some(true) {
        assert!(
            raw.get("mediaUpload").is_none(),
            "{method_id}: mediaUpload без supportsMediaUpload"
        );
        return None;
    }
    let media = raw
        .get("mediaUpload")
        .unwrap_or_else(|| panic!("{method_id}: supportsMediaUpload без mediaUpload"));
    let protocols = media
        .get("protocols")
        .and_then(Value::as_object)
        .unwrap_or_else(|| panic!("{method_id}: mediaUpload без protocols"));
    for key in protocols.keys() {
        assert!(
            matches!(key.as_str(), "simple" | "resumable"),
            "{method_id}: неизвестный протокол загрузки {key}"
        );
    }
    let path_of = |protocol: &str| {
        protocols
            .get(protocol)
            .and_then(|p| p.get("path"))
            .and_then(Value::as_str)
            .map(str::to_owned)
    };
    let simple_path =
        path_of("simple").unwrap_or_else(|| panic!("{method_id}: нет простой загрузки"));
    let max_size = media.get("maxSize").map(|size| {
        size.as_str()
            .and_then(|s| s.parse::<u64>().ok())
            .or_else(|| size.as_u64())
            .unwrap_or_else(|| panic!("{method_id}: неверный maxSize {size}"))
    });
    let mut accept: Vec<String> = media
        .get("accept")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(str::to_owned)
        .collect();
    accept.sort();
    Some(MediaUpload {
        simple_path,
        resumable_path: path_of("resumable"),
        max_size,
        accept,
    })
}

/// Выдача страницами: `pageToken` → `nextPageToken` или (старые методы Android Publisher)
/// `token` → `tokenPagination.nextPageToken`.
fn pagination(doc: &Value, params: &[Param], response: Option<&str>) -> Option<Pagination> {
    let schemas = doc.get("schemas")?;
    let properties = |id: &str| -> Option<Map<String, Value>> {
        schemas.get(id)?.get("properties")?.as_object().cloned()
    };
    let has_query = |name: &str| {
        params
            .iter()
            .any(|p| p.location == Location::Query && p.api_name == name)
    };
    let response = properties(response?)?;
    if has_query("pageToken") && response.contains_key("nextPageToken") {
        return Some(Pagination {
            request_param: "pageToken",
            response_field: "/nextPageToken",
        });
    }
    let token = response
        .get("tokenPagination")
        .and_then(|t| t.get("$ref"))
        .and_then(Value::as_str)
        .and_then(properties);
    if has_query("token") && token.is_some_and(|t| t.contains_key("nextPageToken")) {
        return Some(Pagination {
            request_param: "token",
            response_field: "/tokenPagination/nextPageToken",
        });
    }
    None
}

/// Плейсхолдеры шаблона пути: имя и признак `{+name}`.
fn placeholders(path: &str) -> Vec<(String, bool)> {
    path.split('{')
        .skip(1)
        .filter_map(|part| part.split_once('}').map(|(name, _)| name))
        .map(|name| match name.strip_prefix('+') {
            Some(name) => (name.to_owned(), true),
            None => (name.to_owned(), false),
        })
        .collect()
}

/// Плейсхолдеры пути совпадают с path-параметрами; отмечает `{+name}`.
fn check_path_params(method_id: &str, path: &str, params: &[Param]) {
    let in_path: BTreeSet<String> = placeholders(path).into_iter().map(|(n, _)| n).collect();
    let declared: BTreeSet<String> = params
        .iter()
        .filter(|p| p.location == Location::Path)
        .map(|p| p.api_name.clone())
        .collect();
    assert_eq!(
        in_path, declared,
        "{method_id}: плейсхолдеры пути {path} не совпадают с path-параметрами"
    );
}

fn mark_reserved(operations: &mut [Operation]) {
    for op in operations {
        let reserved: BTreeSet<String> = placeholders(&op.path)
            .into_iter()
            .filter(|(_, plus)| *plus)
            .map(|(name, _)| name)
            .collect();
        for param in &mut op.params {
            param.reserved_expansion =
                param.location == Location::Path && reserved.contains(&param.api_name);
        }
    }
}

/// Исключения: `deprecated: true`, список устаревших и `[[exclude]]` дополнения.
fn mark_exclusions(overlay: &Overlay, operations: &mut [Operation], errors: &mut Vec<String>) {
    mark_reserved(operations);
    let deprecated: BTreeSet<&str> = overlay
        .deprecated
        .iter()
        .map(|d| d.method.as_str())
        .collect();
    let mut excluded = BTreeSet::new();
    for rule in &overlay.exclude {
        if rule.note.trim().is_empty() {
            errors.push("[[exclude]]: нет note".to_owned());
        }
        for method in &rule.methods {
            if !excluded.insert(method.as_str()) {
                errors.push(format!("[[exclude]]: метод {method} указан дважды"));
            }
            if deprecated.contains(method.as_str()) {
                errors.push(format!(
                    "[[exclude]]: метод {method} уже указан в [[deprecated]]"
                ));
            }
        }
    }
    for op in operations {
        if deprecated.contains(op.method_id.as_str()) {
            op.exclusion = Some(Exclusion::Deprecated);
        } else if excluded.contains(op.method_id.as_str()) {
            if op.exclusion.is_some() {
                errors.push(format!(
                    "[[exclude]]: метод {} уже устарел в discovery; перенеси его в [[deprecated]]",
                    op.method_id
                ));
            }
            op.exclusion = Some(Exclusion::Overlay);
        }
    }
}

/// Все методы и ресурсы, упомянутые в дополнении, есть в снимках.
fn check_references(
    overlay: &Overlay,
    exceptions: &Exceptions<'_>,
    resources: &BTreeSet<String>,
    operations: &[Operation],
    errors: &mut Vec<String>,
) {
    let ids: BTreeSet<&str> = operations.iter().map(|op| op.method_id.as_str()).collect();
    let mut check = |section: &str, id: &str| {
        if !ids.contains(id) {
            errors.push(format!(
                "{section}: метода {id} нет в снимках; убери его из spec/overlay.toml"
            ));
        }
    };
    for id in exceptions.methods() {
        check("[[access]]", id);
    }
    for id in overlay.naming.overrides.keys() {
        check("[naming.overrides]", id);
    }
    for rule in &overlay.deprecated {
        check("[[deprecated]]", &rule.method);
        if let Some(replacement) = &rule.replacement {
            check("[[deprecated]] replacement", replacement);
        }
    }
    for rule in &overlay.exclude {
        for id in &rule.methods {
            check("[[exclude]]", id);
        }
    }
    for resource in overlay.naming.nouns.keys() {
        if !resources.contains(resource) {
            errors.push(format!(
                "[naming.nouns]: ресурса {resource} нет в снимках; убери его из spec/overlay.toml"
            ));
        }
    }
    let apis: BTreeSet<&str> = overlay.apis.iter().map(|a| a.slug.as_str()).collect();
    for api in overlay.naming.api_verbs.keys() {
        if !apis.contains(api.as_str()) {
            errors.push(format!("[naming.api_verbs]: сервиса {api} нет в [[apis]]"));
        }
    }
}

/// Имена инструментов: явное имя из `[naming.overrides]` или шаблон метода с именем
/// ресурса. Имена получают и исключённые методы (для отчёта), но проверяются только
/// у зарегистрированных.
fn assign_names(overlay: &Overlay, operations: &mut [Operation], errors: &mut Vec<String>) {
    let nouns = Nouns::new(&overlay.naming);
    for op in operations.iter_mut() {
        if let Some(name) = overlay.naming.overrides.get(&op.method_id) {
            op.tool_name = name.clone();
            continue;
        }
        match template(&overlay.naming, &op.api, &op.method_name) {
            Some(template) => {
                let (singular, plural) = nouns.forms(&op.resource);
                op.tool_name = apply(template, &singular, &plural);
            }
            None if op.exclusion.is_none() => errors.push(format!(
                "{}: нет шаблона имени для метода {}: добавь его в [naming.verbs] или имя в [naming.overrides]",
                op.method_id, op.method_name
            )),
            None => {}
        }
    }
    for op in operations.iter().filter(|op| op.exclusion.is_none()) {
        if !op.tool_name.is_empty() && !is_valid_tool_name(&op.tool_name) {
            errors.push(format!(
                "{}: имя инструмента {} ({} символов) недопустимо или длиннее {MAX_TOOL_NAME}: \
                 задай имя ресурса в [naming.nouns] или имя в [naming.overrides]",
                op.method_id,
                op.tool_name,
                op.tool_name.len()
            ));
        }
    }
}

/// Одинаковые краткие описания разных инструментов (у метрик Reporting API — «Queries the
/// metrics in the metric set.») дополняются именем ресурса: агент выбирает инструмент
/// по описанию.
fn disambiguate_summaries(overlay: &Overlay, operations: &mut [Operation]) {
    let nouns = Nouns::new(&overlay.naming);
    let mut counts: BTreeMap<String, usize> = BTreeMap::new();
    for op in operations.iter().filter(|op| op.exclusion.is_none()) {
        *counts.entry(op.summary.clone()).or_default() += 1;
    }
    for op in operations.iter_mut().filter(|op| op.exclusion.is_none()) {
        if counts.get(&op.summary).copied().unwrap_or_default() < 2 {
            continue;
        }
        let noun = nouns.forms(&op.resource).0.replace('_', " ");
        if noun.is_empty() {
            continue;
        }
        let base = op.summary.trim_end_matches('.');
        op.summary = format!("{base} ({noun}).");
    }
}

/// Что вызвать вместо исключённого метода (текст для агента в `api_search`).
fn resolve_alternatives(overlay: &Overlay, operations: &mut [Operation], errors: &mut Vec<String>) {
    let kept: BTreeMap<String, String> = operations
        .iter()
        .filter(|op| op.exclusion.is_none())
        .map(|op| (op.method_id.clone(), op.tool_name.clone()))
        .collect();
    let mut texts = BTreeMap::new();
    for rule in &overlay.deprecated {
        let mut parts = Vec::new();
        if let Some(note) = &rule.note {
            parts.push(note.trim().to_owned());
        }
        if let Some(replacement) = &rule.replacement {
            match kept.get(replacement) {
                Some(tool) => parts.push(format!("Use `{tool}` instead.")),
                None => errors.push(format!(
                    "[[deprecated]]: замена {replacement} для {} не зарегистрирована",
                    rule.method
                )),
            }
        }
        if parts.is_empty() {
            errors.push(format!(
                "[[deprecated]]: у {} нет ни replacement, ни note",
                rule.method
            ));
        }
        texts.insert(rule.method.clone(), parts.join(" "));
    }
    for rule in &overlay.exclude {
        for method in &rule.methods {
            texts.insert(method.clone(), rule.note.trim().to_owned());
        }
    }
    for op in operations.iter_mut().filter(|op| op.exclusion.is_some()) {
        op.alternative = texts.get(&op.method_id).cloned().unwrap_or_default();
    }
}

/// Инструменты открытия и публикации edit — для подсказок в описаниях методов edit.
fn edit_tools(operations: &[Operation]) -> (String, String) {
    let tool = |id: &str| {
        operations
            .iter()
            .find(|op| op.method_id == id && op.exclusion.is_none())
            .map(|op| op.tool_name.clone())
            .unwrap_or_default()
    };
    (
        tool("androidpublisher.edits.insert"),
        tool("androidpublisher.edits.commit"),
    )
}

/// Описание операции для агента: остаток описания discovery и то, чего нет в `summary`
/// и схеме аргументов.
fn describe(op: &Operation, (open_edit, commit_edit): &(String, String)) -> String {
    let mut parts: Vec<String> = Vec::new();
    if !op.details.is_empty() {
        parts.push(op.details.clone());
    }
    if let Some(reason) = &op.access_reason {
        let level = match op.access {
            Level::Read => "Read-only",
            Level::Write => "Write",
            Level::Destructive => "Destructive",
        };
        parts.push(format!("{level}: {reason}"));
    }
    if op.in_edit && !open_edit.is_empty() && op.tool_name != *open_edit {
        let mut text = format!("Works inside an edit: `editId` comes from `{open_edit}`.");
        if op.access != Level::Read && op.tool_name != *commit_edit && !commit_edit.is_empty() {
            let _ = write!(text, " Changes go live only after `{commit_edit}`.");
        }
        parts.push(text);
    }
    if let Some(page) = &op.pagination {
        let field = page
            .response_field
            .trim_start_matches('/')
            .replace('/', ".");
        parts.push(format!(
            "Paginated: pass `{field}` from the response as `{}` to get the next page.",
            page.request_param
        ));
    }
    parts.join("\n\n")
}

/// JSON Schema аргументов инструмента.
fn input_schema(method_id: &str, params: &[Param]) -> String {
    let mut properties = Map::new();
    let mut required = Vec::new();
    for param in params {
        let mut schema = param.schema.clone();
        let object = schema
            .as_object_mut()
            .expect("схема параметра не является объектом");
        let description = if param.description.is_empty() {
            param.api_name.clone()
        } else {
            param.description.clone()
        };
        object.insert("description".into(), Value::String(description));
        assert!(
            properties.insert(param.name.clone(), schema).is_none(),
            "{method_id}: аргумент {} повторяется",
            param.name
        );
        if param.required {
            required.push(Value::String(param.name.clone()));
        }
    }
    let mut schema = Map::new();
    schema.insert("type".into(), json!("object"));
    schema.insert("properties".into(), Value::Object(properties));
    if !required.is_empty() {
        schema.insert("required".into(), Value::Array(required));
    }
    schema.insert("additionalProperties".into(), json!(false));
    serde_json::to_string(&sorted(Value::Object(schema))).expect("сериализация JSON Schema")
}

/// Ключи объектов по алфавиту на всех уровнях: результат не зависит от фичи
/// `preserve_order` у `serde_json`, которую может включить любая зависимость.
fn sorted(value: Value) -> Value {
    match value {
        Value::Object(object) => {
            let entries: BTreeMap<String, Value> = object
                .into_iter()
                .map(|(key, value)| (key, sorted(value)))
                .collect();
            Value::Object(entries.into_iter().collect())
        }
        Value::Array(items) => Value::Array(items.into_iter().map(sorted).collect()),
        other => other,
    }
}

/// Имя свойства схемы, которое принимают клиенты: `^[a-zA-Z0-9_.-]{1,64}$`.
fn is_valid_property_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-'))
}

fn check_invariants(overlay: &Overlay, operations: &[Operation], errors: &mut Vec<String>) {
    let mut names = BTreeMap::new();
    let mut ids = BTreeSet::new();
    for op in operations {
        assert!(
            ids.insert(op.method_id.as_str()),
            "id метода {} повторяется",
            op.method_id
        );
        if op.summary.is_empty() {
            errors.push(format!("{}: нет описания", op.method_id));
        }
        if op.exclusion.is_some() {
            continue;
        }
        if let Some(other) = names.insert(op.tool_name.as_str(), op.method_id.as_str()) {
            errors.push(format!(
                "имя инструмента {} у {other} и {}: задай имя в [naming.overrides]",
                op.tool_name, op.method_id
            ));
        }
        for param in &op.params {
            if !is_valid_property_name(&param.name) {
                errors.push(format!(
                    "{}: недопустимое имя аргумента {}",
                    op.method_id, param.name
                ));
            }
        }
        if op.media_download && op.has_response {
            errors.push(format!(
                "{}: скачивание медиа с JSON-ответом не поддерживается",
                op.method_id
            ));
        }
    }
    for toolset in &overlay.toolsets {
        if !toolset.resources.is_empty()
            && !operations
                .iter()
                .any(|op| op.exclusion.is_none() && op.toolset == toolset.slug)
        {
            errors.push(format!("в наборе {} нет операций", toolset.slug));
        }
    }
}

fn rust_method(method: &str) -> &'static str {
    match method {
        "GET" => "HttpMethod::Get",
        "POST" => "HttpMethod::Post",
        "PUT" => "HttpMethod::Put",
        "PATCH" => "HttpMethod::Patch",
        "DELETE" => "HttpMethod::Delete",
        other => panic!("неподдерживаемый метод {other}"),
    }
}

/// Строковые литералы выводятся через `{:?}`: это корректное экранирование для Rust.
fn emit(
    docs: &[Value],
    overlay: &Overlay,
    operations: &[Operation],
    excluded: &[Operation],
) -> String {
    let mut out = String::new();
    out.push_str(
        "// Сгенерировано build.rs из spec/*.json и spec/overlay.toml. Не редактировать.\n",
    );
    out.push_str("static APIS: &[ApiDef] = &[\n");
    for doc in docs {
        let _ = writeln!(
            out,
            "    ApiDef {{ slug: {:?}, version: {:?}, revision: {:?}, title: {:?}, root_url: {:?} }},",
            str_of(doc, "name"),
            str_of(doc, "version"),
            str_of(doc, "revision"),
            str_of(doc, "title"),
            str_of(doc, "rootUrl"),
        );
    }
    out.push_str("];\n\n");
    out.push_str("static TOOLSETS: &[ToolsetDef] = &[\n");
    for toolset in &overlay.toolsets {
        let mut resources = toolset.resources.clone();
        resources.sort();
        let _ = writeln!(
            out,
            "    ToolsetDef {{ slug: {:?}, description: {:?}, default_enabled: {}, resources: &{:?} }},",
            toolset.slug,
            toolset.description.trim(),
            toolset.default,
            resources
        );
    }
    out.push_str("];\n\n");
    out.push_str("static OPERATIONS: &[OperationDef] = &[\n");
    for op in operations {
        let _ = writeln!(out, "    OperationDef {{");
        let _ = writeln!(out, "        tool_name: {:?},", op.tool_name);
        let _ = writeln!(out, "        operation_id: {:?},", op.method_id);
        let _ = writeln!(out, "        api: {:?},", op.api);
        let _ = writeln!(out, "        toolset: {:?},", op.toolset);
        let _ = writeln!(out, "        summary: {:?},", op.summary);
        let _ = writeln!(out, "        description: {:?},", op.description);
        let _ = writeln!(out, "        method: {},", rust_method(op.http_method));
        let _ = writeln!(out, "        path: {:?},", op.path);
        let _ = writeln!(out, "        access: {},", op.access.rust_name());
        let _ = writeln!(out, "        params: &[");
        for param in &op.params {
            let description = if param.description.is_empty() {
                param.api_name.as_str()
            } else {
                param.description.as_str()
            };
            let _ = writeln!(
                out,
                "            ParamDef {{ name: {:?}, api_name: {:?}, location: {}, required: {}, description: {:?}, value_type: ParamType::{}, repeated: {}, reserved_expansion: {} }},",
                param.name,
                param.api_name,
                param.location.rust_name(),
                param.required,
                description,
                param.value_type,
                param.repeated,
                param.reserved_expansion,
            );
        }
        let _ = writeln!(out, "        ],");
        let body = if op.has_body {
            "Some(BodyKind::Json)"
        } else {
            "None"
        };
        let _ = writeln!(out, "        body: {body},");
        let response = if op.has_response {
            "ResponseKind::Json"
        } else {
            "ResponseKind::Empty"
        };
        let _ = writeln!(out, "        response: {response},");
        match &op.media_upload {
            Some(upload) => {
                let _ = writeln!(
                    out,
                    "        media_upload: Some(MediaUploadDef {{ simple_path: {:?}, resumable_path: {:?}, max_size: {:?}, accept: &{:?} }}),",
                    upload.simple_path, upload.resumable_path, upload.max_size, upload.accept
                );
            }
            None => {
                let _ = writeln!(out, "        media_upload: None,");
            }
        }
        let _ = writeln!(out, "        media_download: {},", op.media_download);
        let _ = writeln!(out, "        paginated: {},", op.pagination.is_some());
        match &op.pagination {
            Some(page) => {
                let _ = writeln!(
                    out,
                    "        pagination: Some(PaginationDef {{ request_param: {:?}, response_field: {:?} }}),",
                    page.request_param, page.response_field
                );
            }
            None => {
                let _ = writeln!(out, "        pagination: None,");
            }
        }
        let _ = writeln!(out, "        in_edit: {},", op.in_edit);
        let _ = writeln!(out, "        scopes: &{:?},", op.scopes);
        let _ = writeln!(out, "        input_schema: {:?},", op.input_schema);
        let _ = writeln!(out, "    }},");
    }
    out.push_str("];\n\n");
    out.push_str("static EXCLUDED: &[ExcludedOperationDef] = &[\n");
    for op in excluded {
        let reason = op.exclusion.map(Exclusion::rust_name).unwrap_or_default();
        let media_upload = match &op.media_upload {
            Some(upload) => format!(
                "Some(MediaUploadDef {{ simple_path: {:?}, resumable_path: {:?}, max_size: {:?}, accept: &{:?} }})",
                upload.simple_path, upload.resumable_path, upload.max_size, upload.accept
            ),
            None => "None".to_owned(),
        };
        let _ = writeln!(
            out,
            "    ExcludedOperationDef {{ operation_id: {:?}, api: {:?}, toolset: {:?}, summary: {:?}, method: {}, path: {:?}, access: {}, reason: {reason}, alternative: {:?}, media_upload: {media_upload} }},",
            op.method_id,
            op.api,
            op.toolset,
            op.summary,
            rust_method(op.http_method),
            op.path,
            op.access.rust_name(),
            op.alternative,
        );
    }
    out.push_str("];\n");
    out
}

/// Отчёт для `spec/update_spec.py` и ревью: счётчики, исключения, размеры схем.
fn report(
    overlay: &Overlay,
    operations: &[Operation],
    excluded: &[Operation],
    errors: &[String],
) -> String {
    let mut by_access: BTreeMap<&str, usize> = BTreeMap::new();
    let mut by_toolset: BTreeMap<&str, (usize, usize)> = BTreeMap::new();
    for op in operations {
        *by_access.entry(op.access.as_str()).or_default() += 1;
        by_toolset.entry(&op.toolset).or_default().0 += 1;
    }
    for op in excluded {
        by_toolset.entry(&op.toolset).or_default().1 += 1;
    }
    let toolsets: Vec<Value> = overlay
        .toolsets
        .iter()
        .map(|t| {
            let (kept, excluded) = by_toolset.get(t.slug.as_str()).copied().unwrap_or_default();
            json!({ "slug": t.slug, "tools": kept, "excluded": excluded })
        })
        .collect();
    let mut sizes: Vec<(usize, &str)> = operations
        .iter()
        .map(|op| (op.input_schema.len(), op.tool_name.as_str()))
        .collect();
    sizes.sort_by(|a, b| b.cmp(a));
    let total_schema: usize = sizes.iter().map(|(size, _)| size).sum();
    let tools: Vec<Value> = operations
        .iter()
        .map(|op| {
            json!({
                "tool": op.tool_name,
                "operation_id": op.method_id,
                "method": op.http_method,
                "path": op.path,
                "access": op.access.as_str(),
                "toolset": op.toolset,
                "schema_bytes": op.input_schema.len(),
            })
        })
        .collect();
    let excluded_list: Vec<Value> = excluded
        .iter()
        .map(|op| {
            json!({
                "operation_id": op.method_id,
                "method": op.http_method,
                "path": op.path,
                "reason": op.exclusion.map(Exclusion::as_str),
                "alternative": op.alternative,
            })
        })
        .collect();
    let report = json!({
        "errors": errors,
        "tools_total": operations.len(),
        "excluded_total": excluded.len(),
        "by_access": by_access,
        "toolsets": toolsets,
        "apis": overlay.apis.iter().map(|api| json!({
            "slug": api.slug,
            "manual": api.manual,
        })).collect::<Vec<_>>(),
        "schema_bytes_total": total_schema,
        "largest_schemas": sizes.iter().take(20).map(|(size, name)| json!([name, size])).collect::<Vec<_>>(),
        "tools": tools,
        "excluded": excluded_list,
    });
    serde_json::to_string_pretty(&report).expect("сериализация отчёта")
}
