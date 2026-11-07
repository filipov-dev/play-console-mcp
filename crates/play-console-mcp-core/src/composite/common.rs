//! Общие мелочи составных инструментов, которые скачивают файлы: разбор аргументов и
//! новый локальный файл для `save_to`.

use std::path::PathBuf;

use serde_json::Value;

use super::{Context, ToolError};

/// Обязательный строковый аргумент.
pub fn required_str<'a>(args: &'a Value, name: &str) -> Result<&'a str, ToolError> {
    optional_str(args, name)?.ok_or_else(|| ToolError::new(format!("`{name}` is required")))
}

/// Необязательный строковый аргумент: `null` и пустая строка — его нет.
pub fn optional_str<'a>(args: &'a Value, name: &str) -> Result<Option<&'a str>, ToolError> {
    match args.get(name) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) if s.trim().is_empty() => Ok(None),
        Some(Value::String(s)) => Ok(Some(s.trim())),
        Some(_) => Err(ToolError::new(format!("`{name}` must be a string"))),
    }
}

/// Необязательный логический аргумент со значением по умолчанию.
pub fn bool_arg(args: &Value, name: &str, default: bool) -> Result<bool, ToolError> {
    match args.get(name) {
        None | Some(Value::Null) => Ok(default),
        Some(Value::Bool(b)) => Ok(*b),
        Some(_) => Err(ToolError::new(format!("`{name}` must be true or false"))),
    }
}

/// Имя пакета приложения (`com.example.app`): буквы, цифры, `_`, хотя бы одна точка.
pub fn package_name(value: &str) -> Result<&str, ToolError> {
    let valid = value.len() <= 255
        && value.split('.').count() >= 2
        && value.split('.').all(|part| {
            part.chars()
                .next()
                .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
                && part.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
        });
    if valid {
        Ok(value)
    } else {
        Err(ToolError::new(format!(
            "invalid package_name `{value}`: expected an application id like com.example.app"
        )))
    }
}

/// Новый файл для `save_to`: путь проверен правилами локальных файлов сервера, каталог
/// раскрыт до канонического (так его принимает исполнитель), файла с таким именем нет.
pub fn new_file(ctx: &Context, save_to: &str) -> Result<PathBuf, ToolError> {
    let resolved = ctx.files.resolve_write(save_to)?;
    let (Some(parent), Some(name)) = (resolved.parent(), resolved.file_name()) else {
        return Err(ToolError::new(format!(
            "save_to must point to a file: {save_to}"
        )));
    };
    let dir = std::fs::canonicalize(parent).map_err(|e| {
        ToolError::new(format!(
            "the directory for save_to is not available: {}: {e}",
            parent.display()
        ))
    })?;
    let path = dir.join(name);
    if std::fs::symlink_metadata(&path).is_ok() {
        return Err(ToolError::new(format!(
            "file already exists and is not overwritten: {save_to}; choose a new save_to"
        )));
    }
    Ok(path)
}

/// Новый каталог для нескольких файлов: создаётся, если его нет, и раскрывается до
/// канонического пути.
pub fn new_dir(ctx: &Context, save_to: &str) -> Result<PathBuf, ToolError> {
    let resolved = ctx.files.resolve_write_dir(save_to)?;
    std::fs::canonicalize(&resolved).map_err(|e| {
        ToolError::new(format!(
            "the save_to directory is not available: {}: {e}",
            resolved.display()
        ))
    })
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn argument_helpers() {
        let args = json!({"a": " x ", "b": "", "c": 1, "d": true});
        assert_eq!(optional_str(&args, "a").unwrap(), Some("x"));
        assert_eq!(optional_str(&args, "b").unwrap(), None);
        assert!(optional_str(&args, "c").is_err());
        assert!(required_str(&args, "z").is_err());
        assert!(bool_arg(&args, "d", false).unwrap());
        assert!(bool_arg(&args, "z", true).unwrap());
        assert!(bool_arg(&args, "a", true).is_err());
        assert!(package_name("com.example.app").is_ok());
        assert!(package_name("com.example_1.App2").is_ok());
        for bad in ["app", "com..x", "com.1x", "com/x.y", "../x.y", "com.x y"] {
            assert!(package_name(bad).is_err(), "{bad}");
        }
    }
}
