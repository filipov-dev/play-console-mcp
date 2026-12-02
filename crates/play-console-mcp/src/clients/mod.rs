//! Регистрация MCP-сервера в клиентах (Claude Code, Codex).

pub mod claude;
pub mod codex;

use std::path::Path;

use anyhow::{Context, bail};
use clap::ValueEnum;
use mcp_kit::registrations::{ServerIdentity, serve_args};

use crate::profiles::{DEFAULT_PROFILE, PROFILE_ENV};

/// Абсолютный путь к бинарнику для тестов. В Windows путь без буквы диска не абсолютный,
/// поэтому `/usr/local/bin/...` там не годится.
#[cfg(test)]
pub(crate) const TEST_EXE: &str = if cfg!(windows) {
    r"C:\tools\play-console-mcp.exe"
} else {
    "/usr/local/bin/play-console-mcp"
};

/// Имя сервера в конфигурации MCP-клиентов для профиля `default`.
pub const DEFAULT_SERVER_NAME: &str = "play-console";

/// Префикс имени сервера для остальных профилей: `gplay-<профиль>`.
///
/// Короткий, потому что клиенты называют инструменты `mcp__<сервер>__<инструмент>` и
/// ограничивают это имя 64 символами (см. [`MAX_SERVER_NAME_LEN`]).
pub const PROFILE_SERVER_PREFIX: &str = "gplay-";

/// Имя исполняемого файла `play-console-mcp` без расширения: по нему узнаём свои записи в
/// конфигурации клиентов.
pub const EXE_STEM: &str = "play-console-mcp";

/// Как `connect` и `ui` узнают свои записи в конфигурации клиентов.
pub const IDENTITY: ServerIdentity<'static> = ServerIdentity {
    exe_stem: EXE_STEM,
    default_profile: DEFAULT_PROFILE,
    profile_env: PROFILE_ENV,
};

/// Предел длины полного имени инструмента у клиентов (`mcp__<сервер>__<инструмент>`):
/// имя инструмента в API модели — не длиннее 64 символов.
pub const CLIENT_TOOL_NAME_LIMIT: usize = 64;

/// Самое длинное имя инструмента: генератор операций отклоняет имена длиннее 40 символов.
pub const MAX_TOOL_NAME_LEN: usize = 40;

/// Самое длинное имя сервера, при котором любой инструмент укладывается в
/// [`CLIENT_TOOL_NAME_LIMIT`]: 64 − 40 − `mcp__` − `__` = 17. `play-console` (12) влезает.
pub const MAX_SERVER_NAME_LEN: usize =
    CLIENT_TOOL_NAME_LIMIT - MAX_TOOL_NAME_LEN - "mcp__".len() - "__".len();

/// Поддерживаемые MCP-клиенты.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum ClientKind {
    /// Claude Code (`claude mcp add`).
    ClaudeCode,
    /// OpenAI Codex (`$CODEX_HOME/config.toml`).
    Codex,
}

impl ClientKind {
    pub fn name(self) -> &'static str {
        match self {
            Self::ClaudeCode => "claude-code",
            Self::Codex => "codex",
        }
    }

    pub fn display_name(self) -> &'static str {
        match self {
            Self::ClaudeCode => "Claude Code",
            Self::Codex => "Codex",
        }
    }
}

/// Область конфигурации клиента.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, ValueEnum)]
pub enum Scope {
    /// Available in all projects of the current user.
    #[default]
    User,
    /// Shared with the project (Claude Code: `.mcp.json` in the current directory).
    Project,
    /// Only for the current user in the current project (Claude Code only).
    Local,
}

impl Scope {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::User => "user",
            Self::Project => "project",
            Self::Local => "local",
        }
    }
}

/// Имя сервера по умолчанию для профиля: `play-console` для `default`, иначе
/// `gplay-<профиль>` (`.` в имени профиля заменяется на `-`: в имени сервера точки нельзя).
pub fn default_server_name(profile: &str) -> String {
    if profile == DEFAULT_PROFILE {
        DEFAULT_SERVER_NAME.to_owned()
    } else {
        format!("{PROFILE_SERVER_PREFIX}{}", profile.replace('.', "-"))
    }
}

/// Проверяет имя сервера в конфигурации клиента. Оно становится ключом TOML Codex и
/// аргументом `claude mcp add`, поэтому допускаются только `[A-Za-z0-9_-]`, без `-` в
/// начале.
pub fn validate_server_name(name: &str) -> anyhow::Result<()> {
    let valid_chars = name
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-'));
    if name.is_empty() || !valid_chars || name.starts_with('-') {
        bail!(
            "invalid server name `{name}`: use characters from A-Z, a-z, 0-9, `_`, `-`, not \
             starting with `-`; choose one with --name"
        );
    }
    Ok(())
}

/// Проверяет имя, которое выбирают в `connect`: кроме [`validate_server_name`], длина — не
/// больше [`MAX_SERVER_NAME_LEN`], иначе полные имена самых длинных инструментов
/// (`mcp__<сервер>__<инструмент>`) не уложатся в предел клиентов. У готовой записи, которую
/// исправляет `ui`, имя не меняется, и её длина не проверяется.
pub fn validate_new_server_name(name: &str) -> anyhow::Result<()> {
    validate_server_name(name)?;
    if name.len() > MAX_SERVER_NAME_LEN {
        bail!(
            "server name `{name}` is longer than {MAX_SERVER_NAME_LEN} characters: clients name \
             tools mcp__<server>__<tool> and limit that to {CLIENT_TOOL_NAME_LIMIT} characters, \
             and tool names are up to {MAX_TOOL_NAME_LEN} characters; choose a shorter name with \
             --name"
        );
    }
    Ok(())
}

/// Команда запуска сервера, которую получает MCP-клиент: `serve --profile <имя>`. Ключа и
/// настроек в ней нет: `serve` берёт ключ из системного хранилища, а настройки — из профиля.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServerSpec {
    /// Имя сервера в конфигурации клиента.
    pub name: String,
    /// Профиль, который запускает сервер (`serve --profile`).
    pub profile: String,
    pub command: String,
    pub args: Vec<String>,
}

impl ServerSpec {
    /// `exe` — абсолютный путь к бинарнику, который переживает обновление
    /// ([`mcp_kit::exe::registration_path`]). Здесь он не меняется. Длину имени проверяет
    /// только `connect` ([`validate_new_server_name`]).
    pub fn new(name: &str, exe: &Path, profile: &str) -> anyhow::Result<Self> {
        validate_server_name(name)?;
        if !exe.is_absolute() {
            bail!("executable path `{}` is not absolute", exe.display());
        }
        let command = exe
            .to_str()
            .with_context(|| format!("executable path `{}` is not valid UTF-8", exe.display()))?
            .to_owned();
        Ok(Self {
            name: name.to_owned(),
            profile: profile.to_owned(),
            command,
            args: serve_args(profile),
        })
    }

    /// Команда целиком для показа пользователю.
    pub fn display(&self) -> String {
        shell_join(
            std::iter::once(self.command.as_str()).chain(self.args.iter().map(String::as_str)),
        )
    }
}

/// Запускает ли команда `command` бинарник `play-console-mcp` (по имени файла, с `.exe` или
/// без).
pub fn is_own_command(command: &str) -> bool {
    // Разделители обеих систем: конфиг мог быть записан на другой ОС.
    let file = command.rsplit(['/', '\\']).next().unwrap_or(command);
    // Имя с `.exe` — путь Windows, где регистр в именах файлов не различается. Без `.exe`
    // имя сравнивается точно.
    match file.len().checked_sub(".exe".len()) {
        Some(split)
            if file.is_char_boundary(split) && file[split..].eq_ignore_ascii_case(".exe") =>
        {
            file[..split].eq_ignore_ascii_case(EXE_STEM)
        }
        _ => file == EXE_STEM,
    }
}

/// Профиль из аргументов своей записи (`serve --profile <имя>`); без `--profile` — `default`,
/// как у `serve`.
pub fn profile_in_args<'a>(args: impl IntoIterator<Item = &'a str>) -> String {
    let mut args = args.into_iter();
    while let Some(arg) = args.next() {
        if arg == "--profile" {
            if let Some(value) = args.next() {
                return value.to_owned();
            }
        } else if let Some(value) = arg.strip_prefix("--profile=") {
            return value.to_owned();
        }
    }
    DEFAULT_PROFILE.to_owned()
}

/// Прежняя запись с тем же именем.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Existing {
    /// Запись запускает `play-console-mcp` с тем же профилем: её можно заменить.
    SameProfile,
    /// Запись запускает `play-console-mcp` с другим профилем (другим сервисным аккаунтом).
    OtherProfile(String),
    /// Другой сервер.
    Foreign,
}

impl Existing {
    /// Определяет вид записи по её команде и аргументам.
    pub fn classify<'a>(
        command: Option<&str>,
        args: impl IntoIterator<Item = &'a str>,
        profile: &str,
    ) -> Self {
        if !command.is_some_and(is_own_command) {
            return Self::Foreign;
        }
        let existing = profile_in_args(args);
        if existing == profile {
            Self::SameProfile
        } else {
            Self::OtherProfile(existing)
        }
    }

    /// Описание для пользователя.
    pub fn describe(&self) -> String {
        match self {
            Self::SameProfile => "play-console-mcp, the same profile".to_owned(),
            Self::OtherProfile(profile) => {
                format!("play-console-mcp with another profile, `{profile}`")
            }
            Self::Foreign => "another server, not play-console-mcp".to_owned(),
        }
    }
}

/// Как обойтись с записью конфигурации клиента.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RegisterOptions {
    /// Не спрашивать подтверждения (`--yes`). Чужую запись не заменяет.
    pub yes: bool,
    /// Заменять запись с тем же именем, даже если это другой сервер или другой профиль
    /// (`--force`).
    pub force: bool,
    /// Только показать, что изменится (`--dry-run`).
    pub dry_run: bool,
}

/// Чем закончилась регистрация в клиенте.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Registration {
    /// Конфигурация клиента изменена.
    Changed,
    /// Клиент уже запускает ровно эту команду: ничего не менялось.
    UpToDate,
    /// Пользователь отказался.
    Declined,
    /// `--dry-run`: только показано, что изменится.
    DryRun,
}

/// Решение о замене чужой записи (другой сервер или другой профиль): с `--force` — да, с
/// `--yes` без `--force` — ошибка, иначе — явный вопрос в терминале.
pub(crate) fn confirm_foreign_replacement(
    ui: &mut dyn crate::ui::Ui,
    client: &str,
    name: &str,
    existing: &Existing,
    options: RegisterOptions,
) -> anyhow::Result<bool> {
    if options.force {
        ui.say(&format!(
            "Replacing it because of --force: {}.",
            existing.describe()
        ));
        return Ok(true);
    }
    ui.say("To keep that entry, re-run connect with another --name.");
    if options.yes {
        bail!(
            "{client} already has MCP server `{name}` ({}); it was not changed. Choose another \
             name with --name, or re-run with --force (or without --yes) to replace it",
            existing.describe()
        );
    }
    Ok(ui.confirm(&format!("Replace the other server `{name}`?"), false)?)
}

/// Склеивает аргументы в строку для показа, экранируя их как в POSIX shell.
pub fn shell_join<'a>(args: impl IntoIterator<Item = &'a str>) -> String {
    args.into_iter()
        .map(shell_quote)
        .collect::<Vec<_>>()
        .join(" ")
}

fn shell_quote(arg: &str) -> String {
    let safe = !arg.is_empty()
        && arg.chars().all(|c| {
            c.is_ascii_alphanumeric()
                || matches!(c, '-' | '_' | '.' | '/' | ',' | ':' | '=' | '@' | '+')
        });
    if safe {
        arg.to_owned()
    } else {
        format!("'{}'", arg.replace('\'', r"'\''"))
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;

    #[test]
    fn server_spec_args() {
        let exe = PathBuf::from(TEST_EXE);
        let spec = ServerSpec::new("gplay-x", &exe, "x").unwrap();
        assert_eq!(spec.name, "gplay-x");
        assert_eq!(spec.profile, "x");
        assert_eq!(spec.command, TEST_EXE);
        assert_eq!(spec.args, ["serve", "--profile", "x"]);
        assert!(spec.display().ends_with("serve --profile x"));
    }

    #[test]
    fn server_spec_requires_absolute_path_and_valid_name() {
        assert!(ServerSpec::new("gplay", Path::new("play-console-mcp"), "x").is_err());
        let exe = PathBuf::from(TEST_EXE);
        for bad in ["", "-x", "a b", "a.b", "a/b", "консоль"] {
            assert!(ServerSpec::new(bad, &exe, "x").is_err(), "{bad}");
            assert!(validate_new_server_name(bad).is_err(), "{bad}");
        }
        // Длина ограничена только для имени, которое выбирают в `connect`.
        let long = "x".repeat(MAX_SERVER_NAME_LEN + 1);
        ServerSpec::new(&long, &exe, "x").unwrap();
        assert!(validate_new_server_name(&long).is_err());
        for good in ["play-console", "gplay_2", "gplay-work", &"x".repeat(17)] {
            validate_new_server_name(good).unwrap();
        }
    }

    #[test]
    fn default_names_fit_the_tool_name_limit() {
        assert_eq!(MAX_SERVER_NAME_LEN, 17);
        assert_eq!(default_server_name(DEFAULT_PROFILE), "play-console");
        assert_eq!(default_server_name("work"), "gplay-work");
        assert_eq!(default_server_name("a.b"), "gplay-a-b");
        validate_new_server_name(&default_server_name("a.b")).unwrap();
        // `gplay-` + 11 символов профиля — ещё в пределе, 12 — уже нет.
        validate_new_server_name(&default_server_name("abcdefghijk")).unwrap();
        let err = validate_new_server_name(&default_server_name("abcdefghijkl")).unwrap_err();
        let err = err.to_string();
        assert!(err.contains("longer than 17"), "{err}");
        assert!(err.contains("--name"), "{err}");
    }

    #[test]
    fn recognizes_own_command() {
        assert!(is_own_command("/opt/homebrew/bin/play-console-mcp"));
        assert!(is_own_command(r"C:\tools\play-console-mcp.exe"));
        assert!(is_own_command("play-console-mcp"));
        assert!(is_own_command(r"C:\Tools\PLAY-CONSOLE-MCP.EXE"));
        assert!(!is_own_command(r"C:\tools\play-console-mcp-old.exe"));
        assert!(!is_own_command(r"C:\tools\play-console-mcp.exe.bak"));
        assert!(!is_own_command(r"C:\play-console-mcp\node.exe"));
        // Без `.exe` имя сравнивается точно: в Unix это другой файл.
        assert!(!is_own_command("/usr/local/bin/Play-Console-MCP"));
        assert!(!is_own_command(".exe"));
        assert!(!is_own_command("npx"));
    }

    #[test]
    fn classifies_existing_entries() {
        let own = Some("/opt/homebrew/bin/play-console-mcp");
        assert_eq!(
            Existing::classify(own, ["serve", "--profile", "work"], "work"),
            Existing::SameProfile
        );
        assert_eq!(
            Existing::classify(own, ["serve", "--profile=work"], "work"),
            Existing::SameProfile
        );
        assert_eq!(
            Existing::classify(own, ["serve"], DEFAULT_PROFILE),
            Existing::SameProfile
        );
        assert_eq!(
            Existing::classify(own, ["serve", "--profile", "other"], "work"),
            Existing::OtherProfile("other".into())
        );
        assert_eq!(
            Existing::classify(Some("node"), ["serve", "--profile", "work"], "work"),
            Existing::Foreign
        );
        assert_eq!(Existing::classify(None, [], "work"), Existing::Foreign);
    }

    #[test]
    fn shell_join_quotes_unsafe_args() {
        assert_eq!(
            shell_join(["/My Apps/bin", "it's", "plain-arg"]),
            r"'/My Apps/bin' 'it'\''s' plain-arg"
        );
    }
}
