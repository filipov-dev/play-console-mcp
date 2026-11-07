//! Перевод схем discovery-документа (`schemas`) в самодостаточную JSON Schema тела запроса.
//!
//! `$ref` в discovery — `id` схемы того же документа (`{"$ref": "Track"}`); ссылки
//! раскрываются на месте: MCP-клиенты не получают `schemas`, поэтому ссылки в схеме
//! инструмента были бы неразрешимы. Рекурсивные и слишком глубокие ссылки заменяются
//! объектом без структуры. Свойства `readOnly` и `deprecated` в аргументы не попадают:
//! их задаёт сервер. `enumDescriptions` сворачиваются в описание поля.
//!
//! Описания полей тела верхнего уровня переносятся целиком (у Reporting API в них списки
//! допустимых измерений и метрик), у вложенных — только первое предложение: повторяющиеся
//! вложенные типы (дата и время, деньги, регион) иначе раздувают схему в разы.

use serde_json::{Map, Value, json};

use crate::naming::first_sentence;

/// Максимальная вложенность раскрытия `$ref`. Глубже схема заменяется объектом без структуры.
const MAX_REF_DEPTH: usize = 8;

/// До какой вложенности свойств описания переносятся целиком (1 — поля самого тела).
const FULL_DESCRIPTION_DEPTH: usize = 1;

/// Ключи схемы, которые переносятся как есть.
const PLAIN_KEYS: &[&str] = &[
    "type", "format", "enum", "default", "minimum", "maximum", "pattern",
];

/// Ключи, которые генератор понимает и обрабатывает отдельно или отбрасывает.
/// Неизвестный ключ — ошибка сборки: новая конструкция discovery должна быть обработана
/// осознанно, а не потеряна молча.
const KNOWN_KEYS: &[&str] = &[
    "$ref",
    "id",
    "description",
    "properties",
    "items",
    "additionalProperties",
    "enumDescriptions",
    "enumDeprecated",
    "readOnly",
    "deprecated",
    "annotations",
];

pub struct Resolver<'a> {
    schemas: &'a Map<String, Value>,
    api: &'a str,
    /// Цепочка раскрываемых ссылок — защита от рекурсивных схем.
    stack: Vec<String>,
    /// Вложенность свойств: 0 — само тело, 1 — его поля.
    depth: usize,
}

impl<'a> Resolver<'a> {
    pub fn new(api: &'a str, doc: &'a Value) -> Self {
        let schemas = doc
            .get("schemas")
            .and_then(Value::as_object)
            .unwrap_or_else(|| panic!("{api}: в документе нет schemas"));
        Self {
            schemas,
            api,
            stack: Vec::new(),
            depth: 0,
        }
    }

    /// Раскрывает схему `id` (тело запроса) в JSON Schema без `$ref`.
    pub fn resolve_ref(&mut self, id: &str) -> Value {
        if self.stack.iter().any(|seen| seen == id) || self.stack.len() >= MAX_REF_DEPTH {
            // Рекурсия или слишком глубокая вложенность: структура не раскрывается,
            // агент может передать объект произвольной формы.
            return json!({
                "type": "object",
                "description": format!("`{id}` object (nested structure is not expanded)."),
            });
        }
        let target = self
            .schemas
            .get(id)
            .unwrap_or_else(|| panic!("{}: схема {id} не найдена", self.api));
        self.stack.push(id.to_owned());
        let resolved = self.resolve(target);
        self.stack.pop();
        resolved
    }

    /// Раскрывает схему в JSON Schema без `$ref`.
    pub fn resolve(&mut self, schema: &Value) -> Value {
        let Some(object) = schema.as_object() else {
            return schema.clone();
        };
        for key in object.keys() {
            assert!(
                PLAIN_KEYS.contains(&key.as_str()) || KNOWN_KEYS.contains(&key.as_str()),
                "{}: неподдерживаемый ключ схемы {key}",
                self.api
            );
        }

        if let Some(reference) = object.get("$ref").and_then(Value::as_str) {
            // Описание рядом с `$ref` относится к конкретному полю и точнее описания типа.
            let local = self.description(object);
            let mut resolved = self.resolve_ref(reference);
            if let (Some(text), Some(target)) = (local, resolved.as_object_mut()) {
                target.insert("description".into(), Value::String(text));
            }
            return resolved;
        }

        let mut out = Map::new();
        for key in PLAIN_KEYS {
            if let Some(value) = object.get(*key) {
                out.insert((*key).into(), value.clone());
            }
        }
        if let Some(text) = self.description(object) {
            out.insert("description".into(), Value::String(text));
        }
        if let Some(items) = object.get("items") {
            out.insert("items".into(), self.resolve(items));
        } else if object.get("type").and_then(Value::as_str) == Some("array") {
            // Часть клиентов отклоняет массив без `items`: разрешаем любые элементы.
            out.insert("items".into(), json!({}));
        }
        if let Some(properties) = object.get("properties").and_then(Value::as_object) {
            let mut resolved = Map::new();
            let mut names: Vec<&String> = properties.keys().collect();
            names.sort();
            for name in names {
                let property = &properties[name];
                if self.is_hidden(name, property) {
                    continue;
                }
                self.depth += 1;
                let value = self.resolve(property);
                self.depth -= 1;
                resolved.insert(name.clone(), value);
            }
            out.insert("properties".into(), Value::Object(resolved));
        }
        if let Some(additional) = object.get("additionalProperties") {
            let value = if additional.is_object() {
                self.depth += 1;
                let value = self.resolve(additional);
                self.depth -= 1;
                value
            } else {
                additional.clone()
            };
            out.insert("additionalProperties".into(), value);
        }
        Value::Object(out)
    }

    /// Описание схемы с учётом вложенности: целиком или первое предложение.
    fn description(&self, object: &Map<String, Value>) -> Option<String> {
        if self.depth <= FULL_DESCRIPTION_DEPTH {
            describe_with_enum(object)
        } else {
            description_of(object)
                .map(|text| short_description(&text))
                .filter(|text| !text.is_empty())
        }
    }

    /// Свойство не нужно в аргументах: только для чтения (`readOnly`, «Output only.»),
    /// устарело или это `kind` — постоянный тип ресурса, который задаёт сервер.
    fn is_hidden(&self, name: &str, property: &Value) -> bool {
        let flagged = ["readOnly", "deprecated"]
            .iter()
            .any(|key| property.get(*key).and_then(Value::as_bool) == Some(true));
        let description = property
            .get("description")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .trim_start();
        flagged
            || description.starts_with("Output only.")
            || (name == "kind" && description.contains("identifies the type of this resource"))
    }
}

/// Описание схемы (`description`) без лишних пробелов.
pub fn description_of(object: &Map<String, Value>) -> Option<String> {
    object
        .get("description")
        .and_then(Value::as_str)
        .map(|s| s.split_whitespace().collect::<Vec<_>>().join(" "))
        .filter(|s| !s.is_empty())
}

/// Первое предложение описания; пометка `Optional.` отбрасывается (необязательность
/// видна по схеме), `Required.` остаётся.
pub fn short_description(text: &str) -> String {
    let text = text.trim();
    if let Some(rest) = text.strip_prefix("Required.") {
        let first = first_sentence(rest);
        return if first.is_empty() {
            "Required.".to_owned()
        } else {
            format!("Required. {first}")
        };
    }
    first_sentence(text.strip_prefix("Optional.").unwrap_or(text))
}

/// Описание вместе с расшифровкой значений `enum` (`enumDescriptions` discovery).
/// Устаревшие значения (`enumDeprecated`) помечаются, но остаются допустимыми.
pub fn describe_with_enum(object: &Map<String, Value>) -> Option<String> {
    let base = description_of(object);
    let values = object.get("enum").and_then(Value::as_array);
    let descriptions = object.get("enumDescriptions").and_then(Value::as_array);
    let deprecated = object.get("enumDeprecated").and_then(Value::as_array);
    let (Some(values), Some(descriptions)) = (values, descriptions) else {
        return base;
    };
    let mut items = Vec::new();
    for (index, value) in values.iter().enumerate() {
        let Some(value) = value.as_str() else {
            continue;
        };
        let text = descriptions
            .get(index)
            .and_then(Value::as_str)
            .map(|s| s.split_whitespace().collect::<Vec<_>>().join(" "))
            .unwrap_or_default();
        let is_deprecated = deprecated
            .and_then(|flags| flags.get(index))
            .and_then(Value::as_bool)
            == Some(true);
        let mut item = format!("`{value}`");
        if is_deprecated {
            item.push_str(" (deprecated)");
        }
        if !text.is_empty() && !text.eq_ignore_ascii_case(value) {
            item.push_str(": ");
            item.push_str(text.trim_end_matches('.'));
        }
        items.push(item);
    }
    if items.is_empty() {
        return base;
    }
    let values = format!("Values: {}.", items.join("; "));
    Some(match base {
        Some(base) => format!("{base} {values}"),
        None => values,
    })
}
