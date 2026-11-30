//! Инструмент `api_search`: поиск по всем операциям API Google Play без обращения к API.
//!
//! Ищет среди инструментов операций (в том числе незарегистрированных на этом сервере и
//! операций с файлами, которые выполняют составные инструменты) и исключённых операций (их
//! вызывают через `api_request`). Каждый результат говорит, можно ли вызвать его здесь, а
//! если нет — почему (набор не включён, уровень доступа выше, нужен файл, операция
//! исключена) и что его включает.
//!
//! Слова запроса сравниваются с именем инструмента, `operationId`, кратким описанием и
//! описанием, сегментами пути (camelCase разбивается на слова) и набором. Русские слова
//! переводятся словарём терминов Play Console ([`RU_EN`]: «релиз» → `release`, `track`,
//! «отзыв» → `review`…), английские сравниваются по началу слова, поэтому `bundle` находит и
//! `bundles`, и `list_edit_bundles`.
//!
//! С аргументом `tool_name` возвращается полное описание одного инструмента со схемой
//! аргументов.
//!
//! Составные инструменты сервера ([`ToolRegistry::composite_tools`]) тоже входят в поиск
//! (запись `Entry::Composite`): по имени, описанию и набору.

use std::sync::Arc;

use play_console_api::spec::{
    AccessLevel, ExcludedOperationDef, OperationDef, excluded_operations, find, operations,
};
use rmcp::model::{JsonObject, Tool};
use serde_json::{Value, json};

use crate::api_request::API_REQUEST_TOOL;
use crate::composite::CompositeTool;
use crate::error::ToolError;
use crate::registry::{
    ToolRegistry, access_hint, access_name, annotations, composite_tool, operation_tool,
};
use crate::request::kind;

/// Имя инструмента.
pub const API_SEARCH_TOOL: &str = "api_search";

/// Результатов по умолчанию и наибольшее число результатов.
const DEFAULT_LIMIT: usize = 15;
const MAX_LIMIT: usize = 50;

/// Русские основы слов и английские термины Google Play. Основа сравнивается с началом слова
/// запроса, поэтому падежи и числа («релизы», «релизов») находятся одной строкой. Если слову
/// подходят несколько основ, берутся самые длинные: «правки» — `edit` («правк»), а не права
/// доступа («прав»), «сборки» — сборки, а не сбои («сбо»).
pub const RU_EN: &[(&str, &[&str])] = &[
    // Действия.
    ("список", &["list"]),
    ("перечен", &["list"]),
    ("получ", &["get"]),
    ("созда", &["create", "insert"]),
    ("нов", &["create", "insert"]),
    ("удал", &["delete"]),
    ("измен", &["update", "patch"]),
    ("обнов", &["update", "patch"]),
    ("добав", &["add", "create"]),
    ("найт", &["search", "list"]),
    ("поиск", &["search"]),
    ("отмен", &["cancel"]),
    ("подтвер", &["acknowledge"]),
    ("потребл", &["consume"]),
    ("возврат", &["refund"]),
    ("вернут", &["refund"]),
    ("отозв", &["revoke"]),
    ("отсроч", &["defer"]),
    ("продл", &["defer"]),
    ("активир", &["activate"]),
    ("деактив", &["deactivate"]),
    ("загрузк", &["upload"]),
    ("загруз", &["upload"]),
    ("скачив", &["download"]),
    ("скача", &["download"]),
    ("проверк", &["validate"]),
    ("провер", &["validate"]),
    ("публикац", &["commit"]),
    ("опубликов", &["commit"]),
    ("закоммит", &["commit"]),
    ("коммит", &["commit"]),
    ("ответ", &["reply"]),
    ("ответит", &["reply"]),
    ("сброс", &["reset"]),
    ("скрыт", &["hide", "hidden"]),
    ("перенос", &["migrate"]),
    ("миграц", &["migrate"]),
    // Приложения и edits.
    ("приложени", &["app", "application"]),
    ("апп", &["app"]),
    ("пакет", &["application", "package"]),
    ("правк", &["edit"]),
    ("черновик", &["edit"]),
    ("сведени", &["details"]),
    ("контакт", &["details"]),
    // Релизы и треки.
    ("релиз", &["release", "track"]),
    ("выпуск", &["release", "track"]),
    ("трек", &["track"]),
    ("дорожк", &["track"]),
    ("канал", &["track"]),
    ("продакшен", &["track", "production"]),
    ("рабоч", &["track", "production"]),
    ("тест", &["track", "tester"]),
    ("внутренн", &["internal", "track"]),
    ("закрыт", &["track", "tester"]),
    ("открыт", &["track"]),
    ("тестировщик", &["tester"]),
    ("тестер", &["tester"]),
    ("поэтапн", &["rollout", "track", "release"]),
    ("развёртыван", &["rollout", "track", "release"]),
    ("развертыван", &["rollout", "track", "release"]),
    ("раскатк", &["rollout", "track"]),
    ("раскат", &["rollout", "track"]),
    ("доступност", &["availability", "country"]),
    ("стран", &["country", "availability"]),
    ("регион", &["region", "country"]),
    ("восстановлени", &["recovery"]),
    ("устройств", &["device"]),
    ("уровн", &["tier"]),
    // Сборки и файлы.
    ("сборк", &["bundle", "apk"]),
    ("билд", &["bundle", "apk"]),
    ("бандл", &["bundle"]),
    ("апк", &["apk"]),
    ("файл", &["file"]),
    ("деобфуск", &["deobfuscation"]),
    ("маппинг", &["deobfuscation"]),
    ("расширени", &["expansion"]),
    ("сгенерирован", &["generated"]),
    ("системн", &["system"]),
    ("вариант", &["variant"]),
    ("подпис", &["signing"]),
    ("ключ", &["key", "signing"]),
    ("обмен", &["sharing"]),
    // Листинг.
    ("листинг", &["listing"]),
    ("страниц", &["listing"]),
    ("магазин", &["listing", "store"]),
    ("описани", &["listing", "details"]),
    ("заголов", &["listing", "title"]),
    ("назван", &["listing", "title"]),
    ("язык", &["listing", "language"]),
    ("локализ", &["listing", "language"]),
    ("перевод", &["listing", "translation"]),
    ("скриншот", &["image", "screenshot"]),
    ("снимк", &["image", "screenshot"]),
    ("изображени", &["image"]),
    ("картинк", &["image"]),
    ("графи", &["image", "graphic"]),
    ("иконк", &["image", "icon"]),
    ("значк", &["image", "icon"]),
    ("баннер", &["image", "graphic"]),
    // Отзывы.
    ("отзыв", &["review"]),
    ("оценк", &["review", "rating"]),
    ("рейтинг", &["review", "rating"]),
    // Vitals.
    ("краш", &["crash"]),
    ("сбо", &["crash", "error"]),
    ("вылет", &["crash"]),
    ("падени", &["crash"]),
    ("ошибк", &["error"]),
    ("зависани", &["anr"]),
    ("аномал", &["anomaly"]),
    ("метрик", &["metric"]),
    ("показател", &["metric"]),
    ("стабильн", &["crash", "anr", "metric"]),
    ("медленн", &["slow"]),
    ("запуск", &["start"]),
    ("отрисовк", &["rendering"]),
    ("рендер", &["rendering"]),
    ("памят", &["memory"]),
    ("пробуждени", &["wakeup"]),
    ("блокировк", &["wakelock"]),
    // Монетизация.
    ("подписк", &["subscription"]),
    // Родительный падеж: «список подписок» — подписки, а не подпись.
    ("подписок", &["subscription"]),
    ("покупк", &["purchase"]),
    ("встроенн", &["inappproduct", "product"]),
    ("товар", &["product"]),
    ("продукт", &["product"]),
    ("разов", &["onetimeproduct", "onetime"]),
    ("базов", &["baseplan", "base"]),
    ("план", &["baseplan", "plan"]),
    ("предложени", &["offer"]),
    ("скидк", &["offer"]),
    ("акци", &["offer"]),
    ("цен", &["price"]),
    ("стоимост", &["price"]),
    ("заказ", &["order"]),
    ("транзакц", &["transaction"]),
    ("внешн", &["external"]),
    ("аннулир", &["voided"]),
    // Пользователи.
    ("пользовател", &["user"]),
    ("прав", &["grant", "permission"]),
    ("разрешени", &["grant", "permission"]),
    ("доступ", &["grant", "user"]),
    // Отчёты, данные.
    ("отчёт", &["report"]),
    ("отчет", &["report"]),
    ("безопасност", &["safety", "datasafety"]),
    // Игры.
    ("игр", &["games", "achievement", "leaderboard"]),
    ("достижени", &["achievement"]),
    ("лидерборд", &["leaderboard"]),
    ("таблиц", &["leaderboard"]),
    ("рекорд", &["leaderboard", "score"]),
    ("очк", &["score"]),
    ("игрок", &["player"]),
    ("событи", &["event"]),
    // Сторонние магазины, приватные приложения.
    ("сторонн", &["appstore", "hosted"]),
    ("корпоратив", &["custom"]),
    ("приватн", &["custom"]),
];

/// Описание инструмента.
pub fn api_search_tool() -> Tool {
    let schema = json!({
        "type": "object",
        "additionalProperties": false,
        "properties": {
            "query": {
                "type": "string",
                "description": "Words to search for, in English or Russian, for example \
                    `track release`, `subscription base plan`, `поэтапное развёртывание`, \
                    `отзывы`, `/androidpublisher/v3/applications/{packageName}/reviews`."
            },
            "tool_name": {
                "type": "string",
                "description": "Return the full description and argument schema of this tool \
                    (registered here or not) instead of searching."
            },
            "toolset": {
                "type": "string",
                "description": "Search only in this toolset."
            },
            "limit": {
                "type": "integer",
                "minimum": 1,
                "maximum": MAX_LIMIT,
                "description": "Maximum number of results (default 15)."
            }
        }
    });
    let schema = match schema {
        Value::Object(map) => map,
        _ => JsonObject::new(),
    };
    let mut tool = Tool::new(
        API_SEARCH_TOOL,
        "Search all Google Play API operations by words in English or Russian (tool names, \
         summaries, paths, toolsets), including tools that are not enabled on this server and \
         operations without a tool. Each result says whether it can be called here and, if \
         not, why and what to do: which toolset or setting enables it, or which `api_request` \
         call to use. Pass `tool_name` to get the full description and argument schema of one \
         tool. Does not call the API.",
        Arc::new(schema),
    );
    tool.title = Some("Search Google Play API operations".to_owned());
    tool.annotations = Some(annotations(
        "Search Google Play API operations",
        AccessLevel::Read,
        None,
    ));
    tool
}

/// Запись поиска.
enum Entry<'a> {
    Operation(&'static OperationDef),
    Excluded(&'static ExcludedOperationDef),
    Composite(&'a CompositeTool),
}

impl Entry<'_> {
    /// Длина имени и пути: при равном весе первыми идут более общие записи (`list_reviews`
    /// раньше `list_edit_listings`).
    fn size(&self) -> usize {
        match self {
            Self::Operation(op) => op.tool_name.len() + op.path.len(),
            Self::Excluded(op) => op.operation_id.len() + op.path.len(),
            Self::Composite(tool) => tool.name.len(),
        }
    }

    fn toolset(&self) -> &str {
        match self {
            Self::Operation(op) => op.toolset,
            Self::Excluded(op) => op.toolset,
            Self::Composite(tool) => tool.toolset,
        }
    }

    /// Поля для поиска с весами: имя важнее пути, путь важнее описания.
    fn fields(&self) -> Vec<(String, u32)> {
        match self {
            Self::Operation(op) => vec![
                (op.tool_name.replace('_', " "), 4),
                (split_camel(op.operation_id), 2),
                (split_camel(op.path), 3),
                (op.summary.to_owned(), 2),
                (op.description.to_owned(), 1),
                (op.toolset.replace('-', " "), 1),
            ],
            Self::Excluded(op) => vec![
                (split_camel(op.operation_id), 3),
                (split_camel(op.path), 3),
                (op.summary.to_owned(), 2),
                (op.toolset.replace('-', " "), 1),
            ],
            Self::Composite(tool) => vec![
                (tool.name.replace('_', " "), 4),
                (first_sentence(tool.description).to_owned(), 2),
                (tool.description.to_owned(), 1),
                (tool.toolset.replace('-', " "), 1),
            ],
        }
    }
}

fn first_sentence(text: &str) -> &str {
    let text = text.trim();
    match text.find(". ") {
        Some(end) => &text[..=end],
        None => text,
    }
}

/// Выполняет `api_search`.
pub fn search(args: &JsonObject, registry: &ToolRegistry) -> Result<String, ToolError> {
    for key in args.keys() {
        if !["query", "tool_name", "toolset", "limit"].contains(&key.as_str()) {
            return Err(ToolError::new(format!(
                "unknown argument `{key}`; allowed arguments: `query`, `tool_name`, `toolset`, \
                 `limit`"
            )));
        }
    }
    let text_arg = |name: &str| -> Result<Option<String>, ToolError> {
        match args.get(name) {
            None | Some(Value::Null) => Ok(None),
            Some(Value::String(s)) if s.trim().is_empty() => Ok(None),
            Some(Value::String(s)) => Ok(Some(s.trim().to_owned())),
            Some(other) => Err(ToolError::new(format!(
                "argument `{name}` must be a string, got {}",
                kind(other)
            ))),
        }
    };
    if let Some(name) = text_arg("tool_name")? {
        return describe_tool(&name, registry);
    }
    let Some(query) = text_arg("query")? else {
        return Err(ToolError::new(
            "pass `query` (words to search for) or `tool_name` (a tool to describe)",
        ));
    };
    let toolset = text_arg("toolset")?;
    if let Some(slug) = toolset.as_deref()
        && play_console_api::spec::find_toolset(slug).is_none()
    {
        return Err(ToolError::new(format!(
            "unknown toolset `{slug}`; available: {}",
            play_console_api::spec::toolsets()
                .iter()
                .map(|t| t.slug)
                .collect::<Vec<_>>()
                .join(", ")
        )));
    }
    let limit = match args.get("limit") {
        None | Some(Value::Null) => DEFAULT_LIMIT,
        Some(value) => value
            .as_u64()
            .filter(|n| (1..=MAX_LIMIT as u64).contains(n))
            .map(|n| n as usize)
            .ok_or_else(|| {
                ToolError::new(format!(
                    "argument `limit` must be an integer from 1 to {MAX_LIMIT}"
                ))
            })?,
    };

    let terms = terms(&query);
    if terms.is_empty() {
        return Err(ToolError::new(
            "the query has no searchable words; use words such as `track`, `review`, \
             `subscription`, `crash`",
        ));
    }
    let mut entries: Vec<Entry> = operations().iter().map(Entry::Operation).collect();
    entries.extend(excluded_operations().iter().map(Entry::Excluded));
    entries.extend(registry.composite_tools().iter().map(Entry::Composite));

    let mut scored: Vec<(usize, u32, Entry)> = entries
        .into_iter()
        .filter(|entry| toolset.as_deref().is_none_or(|t| entry.toolset() == t))
        .filter_map(|entry| {
            let (matched, score) = score(&entry, &terms);
            (matched > 0).then_some((matched, score, entry))
        })
        .collect();
    // Сначала записи, где нашлись все слова запроса, затем по весу.
    scored.sort_by(|a, b| {
        b.0.cmp(&a.0)
            .then(b.1.cmp(&a.1))
            .then(a.2.size().cmp(&b.2.size()))
    });
    let best = scored.first().map_or(0, |s| s.0);
    let total = scored.iter().filter(|s| s.0 == best).count();
    let results: Vec<Value> = scored
        .iter()
        .filter(|s| s.0 == best)
        .take(limit)
        .map(|(_, _, entry)| describe_entry(entry, registry))
        .collect();
    let mut out = json!({
        "query": query,
        "matches": total,
        "results": results,
    });
    if best < terms.len() {
        insert(
            &mut out,
            "note",
            json!("no result contains every word of the query; these match some of them"),
        );
    }
    if total > limit {
        insert(
            &mut out,
            "more",
            json!(format!(
                "{} more results; add words, pass `toolset` or raise `limit`",
                total - limit
            )),
        );
    }
    Ok(out.to_string())
}

/// Поисковые термины: русские слова — по словарю, английские — как есть, в нижнем регистре.
/// Каждый элемент — варианты одного слова запроса (достаточно совпадения любого).
fn terms(query: &str) -> Vec<Vec<String>> {
    let mut out = Vec::new();
    for word in split_camel(query)
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
    {
        let word = word.to_lowercase();
        if word.chars().any(|c| matches!(c, 'а'..='я' | 'ё')) {
            let stems: Vec<&(&str, &[&str])> = RU_EN
                .iter()
                .filter(|(stem, _)| word.starts_with(stem))
                .collect();
            let longest = stems
                .iter()
                .map(|(stem, _)| stem.chars().count())
                .max()
                .unwrap_or(0);
            let mut translated: Vec<String> = Vec::new();
            for (stem, en) in stems {
                if stem.chars().count() == longest {
                    for term in en.iter() {
                        if !translated.iter().any(|t| t == term) {
                            translated.push((*term).to_owned());
                        }
                    }
                }
            }
            if !translated.is_empty() {
                out.push(translated);
            }
            continue;
        }
        if STOP_WORDS.contains(&word.as_str()) || (word.len() < 2 && !word.starts_with('v')) {
            continue;
        }
        out.push(vec![singular(&word)]);
    }
    out
}

const STOP_WORDS: &[&str] = &[
    "a", "an", "the", "of", "for", "to", "in", "on", "and", "or", "with", "by", "my", "all",
];

/// Единственное число английского слова (грубо): `bundles` → `bundle`, `anomalies` →
/// `anomal`.
fn singular(word: &str) -> String {
    if let Some(stem) = word.strip_suffix("ies").filter(|s| s.len() > 2) {
        return stem.to_owned();
    }
    if word.len() > 3 && word.ends_with('s') && !word.ends_with("ss") {
        return word[..word.len() - 1].to_owned();
    }
    word.to_owned()
}

/// Разбивает camelCase и разделители на слова: `crashRateMetricSet` → `crash rate metric
/// set`, `/v1beta1/{+name}:query` → ` v1beta1   name  query`.
fn split_camel(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + 8);
    let mut prev_lower = false;
    for c in text.chars() {
        if c.is_uppercase() && prev_lower {
            out.push(' ');
        }
        prev_lower = c.is_lowercase() || c.is_ascii_digit();
        if c.is_alphanumeric() {
            out.extend(c.to_lowercase());
        } else {
            out.push(' ');
        }
    }
    out
}

/// Сколько слов запроса нашлось и суммарный вес.
fn score(entry: &Entry, terms: &[Vec<String>]) -> (usize, u32) {
    let fields: Vec<(Vec<String>, String, u32)> = entry
        .fields()
        .into_iter()
        .map(|(text, weight)| {
            let lower = split_camel(&text);
            let words = lower.split_whitespace().map(str::to_owned).collect();
            // Слитная запись поля: `baseplan` находит `basePlans`.
            let joined = lower.split_whitespace().collect::<String>();
            (words, joined, weight)
        })
        .collect();
    let mut matched = 0;
    let mut total = 0;
    for variants in terms {
        // Целое слово весит вдвое больше начала слова.
        let best = fields
            .iter()
            .filter_map(|(words, joined, weight)| {
                let exact = variants
                    .iter()
                    .any(|term| words.iter().any(|w| w == term || singular(w) == *term));
                let partial = variants.iter().any(|term| {
                    words.iter().any(|w| w.starts_with(term.as_str()))
                        || (term.len() > 6 && joined.contains(term.as_str()))
                });
                if exact {
                    Some(weight * 2)
                } else if partial {
                    Some(*weight)
                } else {
                    None
                }
            })
            .max();
        if let Some(weight) = best {
            matched += 1;
            total += weight;
        }
    }
    (matched, total)
}

fn describe_entry(entry: &Entry, registry: &ToolRegistry) -> Value {
    match entry {
        Entry::Operation(op) => {
            let status = match registry.unavailable_reason(op.tool_name) {
                None if registry.get(op.tool_name).is_some() => "available".to_owned(),
                None => "not registered".to_owned(),
                Some(reason) => format!(
                    "not registered: {}",
                    with_api_request(&reason, op.access, registry)
                ),
            };
            json!({
                "tool": op.tool_name,
                "summary": op.summary,
                "method": op.method.as_str(),
                "path": op.path,
                "service": op.api,
                "operation_id": op.operation_id,
                "toolset": op.toolset,
                "access": op.access.as_str(),
                "status": status,
            })
        }
        Entry::Excluded(op) => {
            let mut status = format!(
                "no tool: {} Call it with `{API_REQUEST_TOOL}` (service `{}`, {} {})",
                op.reason.explanation(),
                op.api,
                op.method.as_str(),
                op.path
            );
            if !op.alternative.is_empty() {
                status.push_str(". Better: ");
                status.push_str(op.alternative);
            }
            if !registry.max_access().allows(op.access) {
                status.push_str(&format!(
                    ". It needs {} access: ask the user to {}",
                    access_name(op.access),
                    access_hint(op.access)
                ));
            }
            json!({
                "operation_id": op.operation_id,
                "summary": op.summary,
                "method": op.method.as_str(),
                "path": op.path,
                "service": op.api,
                "toolset": op.toolset,
                "access": op.access.as_str(),
                "excluded": op.reason.as_str(),
                "status": status,
            })
        }
        Entry::Composite(tool) => {
            let status = match registry.unavailable_reason(tool.name) {
                None if registry.get(tool.name).is_some() => "available".to_owned(),
                None => "not registered".to_owned(),
                Some(reason) => format!("not registered: {reason}"),
            };
            json!({
                "tool": tool.name,
                "summary": first_sentence(tool.description),
                "kind": "composite",
                "toolset": tool.toolset,
                "access": tool.access.as_str(),
                "status": status,
            })
        }
    }
}

/// К причине «набор не включён» `unavailable_reason` уже добавляет `api_request`; к причине
/// «уровень доступа» — нет: `api_request` тоже не превышает уровень сервера.
fn with_api_request(reason: &str, access: AccessLevel, registry: &ToolRegistry) -> String {
    if registry.max_access().allows(access) || reason.contains(API_REQUEST_TOOL) {
        reason.to_owned()
    } else {
        format!("{reason}; `{API_REQUEST_TOOL}` is limited to the same access level")
    }
}

fn insert(value: &mut Value, key: &str, item: Value) {
    if let Value::Object(map) = value {
        map.insert(key.to_owned(), item);
    }
}

/// Полное описание одного инструмента (`tool_name`).
fn describe_tool(name: &str, registry: &ToolRegistry) -> Result<String, ToolError> {
    let (tool, status) = if let Some(registered) = registry.get(name) {
        (registered.tool.clone(), "available".to_owned())
    } else if let Some(op) = find(name) {
        let tool = operation_tool(op).map_err(ToolError::new)?;
        let reason = registry
            .unavailable_reason(name)
            .unwrap_or_else(|| "not registered".to_owned());
        (tool, format!("not registered: {reason}"))
    } else if let Some(composite) = registry.composite_tools().iter().find(|t| t.name == name) {
        let tool = composite_tool(composite).map_err(ToolError::new)?;
        let reason = registry
            .unavailable_reason(name)
            .unwrap_or_else(|| "not registered".to_owned());
        (tool, format!("not registered: {reason}"))
    } else {
        return Err(ToolError::new(format!(
            "no tool named `{name}`; search with `query` to find the right name"
        )));
    };
    let mut value = json!({
        "tool": tool.name,
        "status": status,
        "description": tool.description,
        "input_schema": Value::Object((*tool.input_schema).clone()),
    });
    if let Some(op) = find(name) {
        insert(&mut value, "method", json!(op.method.as_str()));
        insert(&mut value, "path", json!(op.path));
        insert(&mut value, "service", json!(op.api));
        insert(&mut value, "toolset", json!(op.toolset));
        insert(&mut value, "access", json!(op.access.as_str()));
    }
    Ok(value.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ServerOptions;

    fn registry(access: AccessLevel, toolsets: Option<&[&str]>) -> ToolRegistry {
        ToolRegistry::new(&ServerOptions {
            max_access: access,
            toolsets: toolsets.map(|t| t.iter().map(|s| (*s).to_owned()).collect()),
            ..ServerOptions::default()
        })
        .unwrap()
    }

    fn run(registry: &ToolRegistry, args: Value) -> Value {
        let Value::Object(args) = args else {
            panic!("не объект");
        };
        serde_json::from_str(&search(&args, registry).unwrap()).unwrap()
    }

    fn tools(result: &Value) -> Vec<String> {
        result["results"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|r| r["tool"].as_str().map(str::to_owned))
            .collect()
    }

    fn entry<'a>(result: &'a Value, tool: &str) -> &'a Value {
        result["results"]
            .as_array()
            .unwrap()
            .iter()
            .find(|r| r["tool"] == tool)
            .unwrap_or_else(|| panic!("нет {tool}: {result}"))
    }

    #[test]
    fn finds_operations_by_english_words() {
        let registry = registry(AccessLevel::Read, None);
        for (query, expected) in [
            ("list reviews", "list_reviews"),
            ("edit tracks", "list_edit_tracks"),
            ("crash rate", "query_crash_rate"),
            ("ANR", "query_anr_rate"),
            ("base plan", "activate_base_plan"),
            ("search apps", "search_apps"),
            ("refund order", "refund_order"),
            (
                "/androidpublisher/v3/applications/{packageName}/reviews",
                "list_reviews",
            ),
        ] {
            let result = run(&registry, json!({"query": query, "limit": 50}));
            assert!(
                tools(&result).contains(&expected.to_owned()),
                "{query}: {result}"
            );
        }
    }

    #[test]
    fn finds_operations_by_russian_words() {
        let registry = registry(AccessLevel::Read, None);
        for (query, expected) in [
            ("релизы", "track"),
            ("трек", "track"),
            ("отзывы", "review"),
            ("ответить на отзыв", "reply_review"),
            ("подписки", "subscription"),
            ("список подписок", "subscription"),
            ("покупки", "purchase"),
            ("листинг", "listing"),
            ("скриншоты", "image"),
            ("сборки", "bundle"),
            ("краши", "crash"),
            ("сбои", "crash"),
            ("ANR", "anr"),
            ("внутреннее тестирование", "track"),
            ("закрытое тестирование", "track"),
            ("тестировщики", "tester"),
            ("поэтапное развёртывание", "track"),
            ("страница в магазине", "listing"),
            ("базовый план", "base_plan"),
            ("возврат заказа", "refund_order"),
            ("правки", "edit"),
            ("права пользователей", "grant"),
            ("достижения", "achievement"),
        ] {
            let result = run(&registry, json!({"query": query, "limit": 50}));
            assert!(
                tools(&result).iter().any(|t| t.contains(expected)),
                "{query}: {result}"
            );
        }
        // Самая длинная основа: «сборки» — не сбои, «правки» — не права доступа.
        assert_eq!(
            terms("сборки"),
            [vec!["bundle".to_owned(), "apk".to_owned()]]
        );
        assert_eq!(terms("правки"), [vec!["edit".to_owned()]]);
    }

    #[test]
    fn explains_unavailable_results() {
        let registry = registry(AccessLevel::Read, Some(&["apps", "releases"]));
        let result = run(&registry, json!({"query": "create edit"}));
        let status = entry(&result, "create_edit")["status"].as_str().unwrap();
        assert!(status.contains("`write` access"), "{status}");
        assert!(status.contains("same access level"), "{status}");

        let result = run(&registry, json!({"query": "list subscriptions"}));
        let status = entry(&result, "list_subscriptions")["status"]
            .as_str()
            .unwrap();
        assert!(
            status.contains("toolset `subscriptions`")
                && status.contains("`play-console-mcp ui`")
                && status.contains("api_request"),
            "{status}"
        );

        // Операция с файлом и составной инструмент находятся вместе и объясняют уровень.
        let result = run(&registry, json!({"query": "upload edit bundle"}));
        let status = entry(&result, "upload_edit_bundle")["status"]
            .as_str()
            .unwrap();
        assert!(status.contains("`write` access"), "{status}");
        let result = run(&registry, json!({"query": "bundle upload", "limit": 50}));
        let composite = entry(&result, "bundle_upload");
        assert_eq!(composite["kind"], "composite");
        assert!(
            composite["status"]
                .as_str()
                .unwrap()
                .contains("`write` access")
        );
        let result = run(&registry, json!({"query": "app overview"}));
        assert_eq!(entry(&result, "app_overview")["status"], "available");
        let result = run(&registry, json!({"tool_name": "release_manage"}));
        assert!(result["input_schema"]["properties"].is_object(), "{result}");
        assert!(
            result["status"]
                .as_str()
                .unwrap()
                .contains("`write` access"),
            "{result}"
        );

        // Исключённые операции находятся с причиной и заменой.
        let result = run(
            &registry,
            json!({"query": "defer subscription purchase", "limit": 50}),
        );
        let excluded = result["results"]
            .as_array()
            .unwrap()
            .iter()
            .find(|r| r["excluded"] == "deprecated")
            .unwrap();
        let status = excluded["status"].as_str().unwrap();
        assert!(
            status.contains("api_request")
                && status.contains("Better:")
                && status.contains("`destructive` access"),
            "{status}"
        );

        let result = run(&registry, json!({"query": "list reviews"}));
        assert!(
            entry(&result, "list_reviews")["status"]
                .as_str()
                .unwrap()
                .contains("toolset `reviews`")
        );
        let result = run(&registry, json!({"query": "get edit"}));
        assert_eq!(entry(&result, "get_edit")["status"], "available");
    }

    #[test]
    fn describes_one_tool_and_filters_by_toolset() {
        let registry = registry(AccessLevel::Read, None);
        let result = run(&registry, json!({"tool_name": "update_edit_track"}));
        assert!(
            result["status"]
                .as_str()
                .unwrap()
                .contains("`write` access")
        );
        assert!(result["input_schema"]["properties"].get("body").is_some());
        assert_eq!(result["method"], "PUT");
        assert_eq!(result["service"], "androidpublisher");

        let result = run(
            &registry,
            json!({"query": "get", "toolset": "vitals", "limit": 50}),
        );
        for entry in result["results"].as_array().unwrap() {
            assert_eq!(entry["toolset"], "vitals", "{entry}");
        }

        for bad in [
            json!({"query": "x", "nope": 1}),
            json!({}),
            json!({"tool_name": "no_such_tool"}),
            json!({"query": "track", "toolset": "nope"}),
            json!({"query": "track", "limit": 0}),
            json!({"query": "!!!"}),
        ] {
            let Value::Object(bad) = bad else {
                unreachable!()
            };
            assert!(search(&bad, &registry).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn splits_words() {
        assert_eq!(
            split_camel("crashRateMetricSet")
                .split_whitespace()
                .collect::<Vec<_>>(),
            ["crash", "rate", "metric", "set"]
        );
        assert_eq!(singular("bundles"), "bundle");
        assert_eq!(singular("anomalies"), "anomal");
        assert_eq!(singular("access"), "access");
    }
}
