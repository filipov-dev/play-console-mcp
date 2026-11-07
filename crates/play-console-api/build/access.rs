//! Уровни доступа операций.
//!
//! По умолчанию уровень задаёт HTTP-метод: `GET` — чтение, `DELETE` — удаление, остальное —
//! запись. Всё остальное — явные исключения из `spec/overlay.toml` (секция `[[access]]`):
//! действия с последствиями для пользователей Google Play и денег поднимаются до удаления,
//! удаление внутри открытого edit опускается до записи, POST без изменений — до чтения.

use std::collections::BTreeMap;

use crate::overlay::{AccessRule, Level};

impl Level {
    pub fn rust_name(self) -> &'static str {
        match self {
            Self::Read => "AccessLevel::Read",
            Self::Write => "AccessLevel::Write",
            Self::Destructive => "AccessLevel::Destructive",
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Read => "read",
            Self::Write => "write",
            Self::Destructive => "destructive",
        }
    }
}

/// Уровень по HTTP-методу, без исключений.
pub fn default_access(http_method: &str) -> Level {
    match http_method {
        "GET" => Level::Read,
        "DELETE" => Level::Destructive,
        _ => Level::Write,
    }
}

/// Исключения: `id` метода → (уровень, объяснение).
pub struct Exceptions<'a> {
    by_method: BTreeMap<&'a str, (Level, &'a str)>,
}

impl<'a> Exceptions<'a> {
    /// Разбирает правила; повтор метода и пустое объяснение — ошибки дополнения.
    pub fn new(rules: &'a [AccessRule], errors: &mut Vec<String>) -> Self {
        let mut by_method = BTreeMap::new();
        for rule in rules {
            if rule.reason.trim().is_empty() {
                errors.push("[[access]]: у правила нет reason".to_owned());
            }
            for method in &rule.methods {
                let previous = by_method.insert(method.as_str(), (rule.level, rule.reason.trim()));
                if previous.is_some() {
                    errors.push(format!("[[access]]: метод {method} указан дважды"));
                }
            }
        }
        Self { by_method }
    }

    pub fn methods(&self) -> impl Iterator<Item = &&'a str> {
        self.by_method.keys()
    }

    /// Уровень метода и объяснение исключения (`None` — уровень по умолчанию).
    /// Исключение, совпадающее с уровнем по умолчанию, — ошибка дополнения.
    pub fn access_for(
        &self,
        method_id: &str,
        http_method: &str,
        errors: &mut Vec<String>,
    ) -> (Level, Option<&'a str>) {
        let default = default_access(http_method);
        match self.by_method.get(method_id) {
            Some((level, reason)) => {
                if *level == default {
                    errors.push(format!(
                        "[[access]]: исключение для {method_id} совпадает с уровнем по умолчанию"
                    ));
                }
                (*level, Some(*reason))
            }
            None => (default, None),
        }
    }
}
