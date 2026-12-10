//! Файл-дополнение `spec/overlay.toml`: всё, чего нет в discovery-документах Google.
//!
//! Методы в дополнении называются по `id` из discovery
//! (`androidpublisher.edits.tracks.update`), ресурсы — по `id` без имени метода
//! (`androidpublisher.edits.tracks`). Ссылка на метод или ресурс, которых нет в снимках, —
//! ошибка сборки, чтобы дополнение не устаревало молча. Неизвестные ключи тоже ошибка.

use std::collections::BTreeMap;

use serde::Deserialize;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Overlay {
    /// Сервисы и файлы их снимков в порядке вывода.
    pub apis: Vec<Api>,
    /// Наборы инструментов в порядке вывода.
    pub toolsets: Vec<Toolset>,
    pub naming: Naming,
    /// Исключения из уровня доступа по HTTP-методу.
    #[serde(default)]
    pub access: Vec<AccessRule>,
    /// Устаревшие методы и их замены.
    #[serde(default)]
    pub deprecated: Vec<Deprecated>,
    /// Методы, которые не регистрируются как инструменты.
    #[serde(default)]
    pub exclude: Vec<Exclude>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Api {
    /// `name` discovery-документа.
    pub slug: String,
    pub version: String,
    /// Имя файла снимка в `spec/`.
    pub file: String,
    /// Снимок составлен вручную (Google не отдаёт discovery-документ без ключа):
    /// `update_spec.py` его не скачивает и не перезаписывает, SHA-256 рядом обязателен.
    #[serde(default)]
    pub manual: bool,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Toolset {
    pub slug: String,
    pub description: String,
    /// Включён ли набор по умолчанию.
    #[serde(default)]
    pub default: bool,
    /// Ресурсы discovery с методами (`androidpublisher.edits.tracks`).
    pub resources: Vec<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Naming {
    /// Имя метода → шаблон имени инструмента с `{singular}` и `{plural}`.
    pub verbs: BTreeMap<String, String>,
    /// Slug сервиса → шаблоны, которые важнее общих.
    #[serde(default)]
    pub api_verbs: BTreeMap<String, BTreeMap<String, String>>,
    /// Ресурс → имя ресурса целиком.
    #[serde(default)]
    pub nouns: BTreeMap<String, Noun>,
    /// Метод → явное имя инструмента.
    #[serde(default)]
    pub overrides: BTreeMap<String, String>,
}

/// Имя ресурса: одна форма для обоих чисел или `[единственное, множественное]`.
#[derive(Debug, Clone, Deserialize)]
#[serde(untagged)]
pub enum Noun {
    Same(String),
    Forms(String, String),
}

impl Noun {
    pub fn singular(&self) -> &str {
        match self {
            Self::Same(both) => both,
            Self::Forms(singular, _) => singular,
        }
    }

    pub fn plural(&self) -> &str {
        match self {
            Self::Same(both) => both,
            Self::Forms(_, plural) => plural,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Level {
    Read,
    Write,
    Destructive,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AccessRule {
    pub level: Level,
    /// Короткое английское объяснение для агента: попадает в описание инструмента.
    pub reason: String,
    pub methods: Vec<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Deprecated {
    pub method: String,
    /// Метод, который вызвать вместо устаревшего (должен быть зарегистрирован).
    #[serde(default)]
    pub replacement: Option<String>,
    /// Пояснение для агента.
    #[serde(default)]
    pub note: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Exclude {
    pub methods: Vec<String>,
    /// Почему метод не нужен как инструмент и что вызвать вместо него.
    pub note: String,
}

pub fn parse(raw: &str) -> Overlay {
    toml::from_str(raw).unwrap_or_else(|err| panic!("spec/overlay.toml: {err}"))
}
