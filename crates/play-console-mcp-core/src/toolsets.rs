//! Наборы инструментов.
//!
//! Набор — несколько ресурсов discovery под коротким английским slug из
//! `play_console_api::spec::toolsets()`. Набор выбирается точным совпадением slug; `all`
//! включает все наборы. Неизвестный набор — ошибка запуска со списком допустимых.
//!
//! Без выбора включаются наборы, отмеченные в файле-дополнении спецификации как наборы по
//! умолчанию ([`default_toolsets`]): приложения, релизы, отзывы, vitals — то, с чем работают
//! каждый день. Остальные (листинг, товары, подписки, покупки, пользователи, игры и т. д.)
//! нужны реже, а описания их инструментов заметно увеличивают список инструментов в
//! контексте агента.

use play_console_api::spec::{find_toolset, operations, toolsets};

/// Имя, которое включает все наборы.
pub const ALL_TOOLSETS: &str = "all";

/// Набор Android Developer Console (проверка разработчика для приложений вне Play).
/// Единственный набор, который работает только со входом через OAuth-клиент
/// пользователя: токены сервисного аккаунта Google отклоняет
/// (`play_console_api::oauth::USER_OAUTH_ONLY`).
pub const DEV_VERIFICATION_TOOLSET: &str = "dev-verification";

/// Набор инструментов: slug, описание и число операций в спецификации.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Toolset {
    pub slug: &'static str,
    pub description: &'static str,
    /// Ресурсы discovery, входящие в набор.
    pub resources: &'static [&'static str],
    /// Число операций набора в спецификации (без исключённых).
    pub operations: usize,
    /// Включён по умолчанию.
    pub default: bool,
}

/// Наборы, включённые, когда в настройках ничего не выбрано, в порядке дополнения.
pub fn default_toolsets() -> Vec<&'static str> {
    toolsets()
        .iter()
        .filter(|toolset| toolset.default_enabled)
        .map(|toolset| toolset.slug)
        .collect()
}

/// Все наборы в порядке файла-дополнения.
pub fn available_toolsets() -> Vec<Toolset> {
    toolsets()
        .iter()
        .map(|toolset| Toolset {
            slug: toolset.slug,
            description: toolset.description,
            resources: toolset.resources,
            operations: operations()
                .iter()
                .filter(|op| op.toolset == toolset.slug)
                .count(),
            default: toolset.default_enabled,
        })
        .collect()
}

/// Проверяет имена наборов: пробелы по краям и пустые элементы отбрасываются, повторы
/// убираются, `all` раскрывается во все наборы. Неизвестный набор — ошибка.
pub fn normalize_toolsets<S: AsRef<str>>(names: &[S]) -> Result<Vec<String>, String> {
    let mut result: Vec<String> = Vec::new();
    for name in names {
        let name = name.as_ref().trim();
        if name.is_empty() {
            continue;
        }
        if name == ALL_TOOLSETS {
            return Ok(toolsets().iter().map(|t| t.slug.to_owned()).collect());
        }
        if find_toolset(name).is_none() {
            let list: Vec<&str> = toolsets().iter().map(|t| t.slug).collect();
            return Err(format!(
                "unknown toolset `{name}`; available toolsets: {}, or `{ALL_TOOLSETS}`",
                list.join(", ")
            ));
        }
        if !result.iter().any(|known| known == name) {
            result.push(name.to_owned());
        }
    }
    Ok(result)
}

/// Наборы, которые действуют при выборе `selected` (`None` или пусто — по умолчанию).
pub fn effective_toolsets(selected: Option<&[String]>) -> Vec<String> {
    match selected {
        Some(names) if !names.is_empty() => names.to_vec(),
        _ => default_toolsets().into_iter().map(str::to_owned).collect(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_come_from_the_spec() {
        assert_eq!(
            default_toolsets(),
            ["apps", "releases", "reviews", "vitals"]
        );
        let all = available_toolsets();
        assert_eq!(
            all.iter().map(|t| t.operations).sum::<usize>(),
            operations().len()
        );
        assert_eq!(
            all.iter().filter(|t| t.default).count(),
            default_toolsets().len()
        );
    }

    #[test]
    fn normalize_validates_names() {
        assert_eq!(
            normalize_toolsets(&[" apps ", "", "reviews", "apps"]).unwrap(),
            ["apps", "reviews"]
        );
        let err = normalize_toolsets(&["Релизы"]).unwrap_err();
        assert!(err.contains("unknown toolset `Релизы`"), "{err}");
        assert!(
            err.contains("subscriptions") && err.contains("`all`"),
            "{err}"
        );
        let all = normalize_toolsets(&["apps", "all"]).unwrap();
        assert_eq!(all.len(), toolsets().len());
        assert!(normalize_toolsets::<&str>(&[]).unwrap().is_empty());
    }

    #[test]
    fn effective_falls_back_to_defaults() {
        assert_eq!(effective_toolsets(None), default_toolsets());
        assert_eq!(effective_toolsets(Some(&[])), default_toolsets());
        let chosen = vec!["listing".to_owned()];
        assert_eq!(effective_toolsets(Some(&chosen)), ["listing"]);
    }
}
