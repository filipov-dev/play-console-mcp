//! Имена инструментов («глагол_ресурс») и краткие описания.
//!
//! Имя строится из `id` метода discovery: `androidpublisher.edits.tracks.update` — ресурс
//! `androidpublisher.edits.tracks` и метод `update`. Шаблон метода из `[naming.verbs]`
//! (`update_{singular}`) получает имя ресурса в единственном и множественном числе:
//! `update_edit_track`, `list_edit_tracks`. Имя ресурса — сегменты `id` после сервиса
//! в snake_case, родительские в единственном числе; `[naming.nouns]` задаёт имя ресурса
//! целиком (и тем самым префикс вложенных). Метод без шаблона называется явно в
//! `[naming.overrides]`.

use std::collections::BTreeMap;

use crate::overlay::{Naming, Noun};

/// Предел длины имени инструмента: `mcp__<server>__<tool>` не длиннее 64 символов.
pub const MAX_TOOL_NAME: usize = 40;

/// `camelCase` → `snake_case`; слитные имена Google (`crashrate`) остаются как есть.
pub fn to_snake_case(segment: &str) -> String {
    let mut out = String::new();
    for (index, c) in segment.chars().enumerate() {
        if c.is_ascii_uppercase() {
            if index > 0 {
                out.push('_');
            }
            out.push(c.to_ascii_lowercase());
        } else {
            out.push(c);
        }
    }
    out
}

/// Единственное число слова: `ies` → `y`, иначе без конечной `s` (`ss` не трогается).
pub fn singularize(word: &str) -> String {
    if let Some(stem) = word.strip_suffix("ies") {
        format!("{stem}y")
    } else if word.ends_with('s') && !word.ends_with("ss") {
        word[..word.len() - 1].to_owned()
    } else {
        word.to_owned()
    }
}

fn join(parent: &str, own: &str) -> String {
    match (parent.is_empty(), own.is_empty()) {
        (true, _) => own.to_owned(),
        (_, true) => parent.to_owned(),
        _ => format!("{parent}_{own}"),
    }
}

/// Имена ресурсов по их `id` с учётом `[naming.nouns]`.
pub struct Nouns<'a> {
    overrides: &'a BTreeMap<String, Noun>,
}

impl<'a> Nouns<'a> {
    pub fn new(naming: &'a Naming) -> Self {
        Self {
            overrides: &naming.nouns,
        }
    }

    /// (единственное, множественное) для ресурса `api.r1.r2`.
    pub fn forms(&self, resource: &str) -> (String, String) {
        if let Some(noun) = self.overrides.get(resource) {
            return (noun.singular().to_owned(), noun.plural().to_owned());
        }
        let Some((parent, segment)) = resource.rsplit_once('.') else {
            // Сам сервис: в имена не входит.
            return (String::new(), String::new());
        };
        let parent = self.forms(parent).0;
        let plural = to_snake_case(segment);
        let singular = singularize(&plural);
        (join(&parent, &singular), join(&parent, &plural))
    }
}

/// Шаблон имени для метода `method` сервиса `api`.
pub fn template<'a>(naming: &'a Naming, api: &str, method: &str) -> Option<&'a str> {
    naming
        .api_verbs
        .get(api)
        .and_then(|verbs| verbs.get(method))
        .or_else(|| naming.verbs.get(method))
        .map(String::as_str)
}

/// Подставляет имя ресурса в шаблон.
pub fn apply(template: &str, singular: &str, plural: &str) -> String {
    template
        .replace("{singular}", singular)
        .replace("{plural}", plural)
}

/// Имя инструмента: `[a-z][a-z0-9_]*`, без `__` и `_` на конце, не длиннее предела.
pub fn is_valid_tool_name(name: &str) -> bool {
    name.len() <= MAX_TOOL_NAME
        && name.starts_with(|c: char| c.is_ascii_lowercase())
        && !name.ends_with('_')
        && !name.contains("__")
        && name
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_')
}

/// Сокращения, после которых точка не заканчивает предложение.
const ABBREVIATIONS: &[&str] = &["e.g.", "i.e.", "etc.", "vs."];

/// Первое предложение описания: до точки, за которой пробел или конец текста.
/// Предложение всегда заканчивается точкой.
pub fn first_sentence(text: &str) -> String {
    let text = text.trim();
    let mut end = text.len();
    for (index, _) in text.match_indices('.') {
        let rest = &text[index + 1..];
        if !(rest.is_empty() || rest.starts_with(char::is_whitespace)) {
            continue;
        }
        let head = &text[..=index];
        if ABBREVIATIONS
            .iter()
            .any(|abbr| head.to_ascii_lowercase().ends_with(abbr))
        {
            continue;
        }
        end = index + 1;
        break;
    }
    let sentence = text[..end].split_whitespace().collect::<Vec<_>>().join(" ");
    if sentence.is_empty() || sentence.ends_with('.') {
        sentence
    } else {
        format!("{sentence}.")
    }
}

/// Остаток описания после первого предложения.
pub fn rest_after_first_sentence(text: &str) -> String {
    let text = text.trim();
    let first = first_sentence(text);
    // Первое предложение собрано из слов текста: отрезаем столько же слов.
    let words = first.split_whitespace().count();
    let mut rest = text;
    for _ in 0..words {
        rest = rest.trim_start();
        let cut = rest.find(char::is_whitespace).unwrap_or(rest.len());
        rest = &rest[cut..];
    }
    rest.trim().to_owned()
}
