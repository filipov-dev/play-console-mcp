//! Бинарник `play-console-mcp`: CLI и stdio-транспорт MCP-сервера Google Play Console.
//!
//! Подкоманды: `auth` (ключи сервисных аккаунтов и профили), `key exec` (ключ профиля
//! временным файлом для внешних инструментов), `serve` (stdio-транспорт MCP), `call`
//! (вызов инструментов из консоли), `ui` (TUI профилей), `tools` и `toolsets` (список
//! инструментов и наборов). Новые команды — новым вариантом [`Command`].

mod browser;
mod cli;
mod clients;
mod credentials;
mod guide;
mod login;
mod oauth_login;
mod profiles;
mod ui;
mod verify;

use std::process::ExitCode;

use clap::{Parser, Subcommand};
use mcp_kit::removed::{self, Parsed};

use crate::cli::auth::AuthCommand;
use crate::cli::key::KeyCommand;
use crate::cli::serve::ServeArgs;
use crate::cli::tools::ToolsCommand;
use crate::cli::toolsets::ToolsetsArgs;

/// MCP server and CLI for Google Play Console APIs.
#[derive(Debug, Parser)]
#[command(name = "play-console-mcp", version, about)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Manage the Google Cloud service account keys of the profiles.
    #[command(subcommand)]
    Auth(AuthCommand),
    /// Call a tool of the server from the console, with the access of the profile; without
    /// a tool, list the tools.
    Call(cli::call::CallCommand),
    /// Pass the service account key of a profile to other tools (fastlane, gcloud).
    #[command(subcommand)]
    Key(KeyCommand),
    /// Register the MCP server in Claude Code or Codex (stores the service account key in
    /// the system keychain first if the profile has no working key).
    Connect(cli::connect::ConnectArgs),
    /// Run the MCP server over stdio with the settings of the profile, or over HTTP with a
    /// config file.
    Serve(ServeArgs),
    /// List the tools the server registers for a profile; check custom tools.
    #[command(subcommand)]
    Tools(ToolsCommand),
    /// List the toolsets and the number of tools in each by access level.
    Toolsets(ToolsetsArgs),
    /// View the profiles and change their settings: access and its approval, toolsets,
    /// custom tools and limits; also registrations in MCP clients, what the account can see
    /// in Play Console, and the tools.
    Ui(cli::tui::UiArgs),
    /// Internal: evaluate one `jq` filter for `serve` (JSON on stdin and stdout).
    #[command(name = "jq-worker", hide = true)]
    JqWorker,
}

async fn run(cli: Cli) -> anyhow::Result<ExitCode> {
    match cli.command {
        Command::Auth(command) => {
            cli::auth::run(command).await?;
            Ok(ExitCode::SUCCESS)
        }
        // Код завершения `call` — 1, если инструмент вернул ошибку.
        Command::Call(args) => cli::call::run(args).await,
        Command::Key(command) => cli::key::run(command).await,
        Command::Connect(args) => cli::connect::run(args).await.map(|()| ExitCode::SUCCESS),
        Command::Serve(args) => {
            cli::serve::run(args).await?;
            Ok(ExitCode::SUCCESS)
        }
        Command::Tools(command) => {
            cli::tools::run(command)?;
            Ok(ExitCode::SUCCESS)
        }
        Command::Toolsets(args) => {
            cli::toolsets::run(args)?;
            Ok(ExitCode::SUCCESS)
        }
        Command::Ui(args) => cli::tui::run(args).await.map(|()| ExitCode::SUCCESS),
        Command::JqWorker => {
            cli::jq_worker::run()?;
            Ok(ExitCode::SUCCESS)
        }
    }
}

#[tokio::main]
async fn main() -> ExitCode {
    // Регистрации прежних версий запускают `serve` с удалёнными флагами: агент получает
    // сервер, который объясняет, что исправить, а человек — сообщение в терминале.
    let cli = match removed::parse::<Cli>(clients::EXE_STEM) {
        Parsed::Cli(cli) => cli,
        Parsed::Removed(removed) => return removed.report().await,
    };
    match run(cli).await {
        Ok(code) => code,
        Err(err) => {
            eprintln!("error: {err:#}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod testing {
    use std::sync::OnceLock;

    use play_console_api::ServiceAccountKey;
    use rsa::pkcs8::{EncodePrivateKey, LineEnding};
    use serde_json::json;

    /// Один ключ RSA 2048 на процесс тестов: генерация занимает заметное время.
    fn pem() -> &'static str {
        static PEM: OnceLock<String> = OnceLock::new();
        PEM.get_or_init(|| {
            let key = <rsa::PrivateKey as rsa::Generate>::generate();
            key.to_pkcs8_pem(LineEnding::LF).unwrap().to_string()
        })
    }

    /// JSON-ключ проекта `project` с фиктивным адресом и ключом, сгенерированным в тесте.
    pub fn generated_key_json(project: &str) -> String {
        serde_json::to_string_pretty(&json!({
            "type": "service_account",
            "project_id": project,
            "private_key_id": "0123456789abcdef0123456789abcdef01234567",
            "private_key": pem(),
            "client_email": format!("publisher@{project}.iam.gserviceaccount.com"),
            "client_id": "100000000000000000000",
            "auth_uri": "https://accounts.google.com/o/oauth2/auth",
            "token_uri": "https://oauth2.googleapis.com/token",
            "universe_domain": "googleapis.com"
        }))
        .unwrap()
    }

    pub fn generated_key(project: &str) -> ServiceAccountKey {
        ServiceAccountKey::parse(&generated_key_json(project)).unwrap()
    }

    /// Адрес сервисного аккаунта проекта `project` для профилей gcloud.
    pub fn service_account(project: &str) -> String {
        format!("publisher@{project}.iam.gserviceaccount.com")
    }

    /// Client id выдуманного OAuth-клиента Desktop app.
    pub const OAUTH_CLIENT_ID: &str = "1234567890-testclient.apps.googleusercontent.com";

    /// JSON файла OAuth-клиента Desktop app (`client_secret_….json`) с выдуманными значениями.
    pub fn oauth_client_file() -> String {
        serde_json::to_string_pretty(&json!({
            "installed": {
                "client_id": OAUTH_CLIENT_ID,
                "project_id": "test-project",
                "auth_uri": "https://accounts.google.com/o/oauth2/auth",
                "token_uri": "https://oauth2.googleapis.com/token",
                "client_secret": (["test", "client", "secret"].join("-")),
                "redirect_uris": ["http://localhost"]
            }
        }))
        .unwrap()
    }

    /// Вход через OAuth-клиент с выданными областями `scopes`.
    pub fn user_credential(scopes: &[&str]) -> play_console_api::user_oauth::UserCredential {
        use play_console_api::user_oauth::{OAuthClient, UserCredential};
        let client = OAuthClient::parse_client_file(&oauth_client_file()).unwrap();
        UserCredential::new(
            client,
            "test-refresh-token",
            scopes.iter().map(|s| (*s).to_owned()).collect(),
        )
        .unwrap()
    }

    /// Поддельный gcloud во временном каталоге: печатает токен `token` в формате
    /// `--format=json` и записывает свои аргументы в `args.txt` рядом с собой.
    #[cfg(unix)]
    pub fn fake_gcloud(dir: &std::path::Path, token: &str) -> std::path::PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let path = dir.join("gcloud");
        let log = dir.join("args.txt");
        let script = format!(
            "#!/bin/sh\nprintf '%s\\n' \"$@\" > '{}'\necho '{{\"token\": \"{token}\", \
             \"expiry\": \"2999-01-01T00:00:00Z\"}}'\n",
            log.display()
        );
        std::fs::write(&path, script).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        path
    }
}

#[cfg(test)]
mod tests {
    use clap::CommandFactory;

    use super::*;

    #[test]
    fn cli_is_consistent() {
        Cli::command().debug_assert();
    }

    #[test]
    fn parses_auth_commands() {
        let cli = Cli::try_parse_from([
            "play-console-mcp",
            "auth",
            "login",
            "--profile",
            "ci",
            "--key-file",
            "sa.json",
            "--package",
            "com.example.a,com.example.b",
            "--package",
            "com.example.c",
            "--no-verify",
        ])
        .unwrap();
        let Command::Auth(AuthCommand::Login(args)) = cli.command else {
            panic!("expected auth login");
        };
        assert_eq!(args.profile.profile, "ci");
        assert_eq!(
            args.packages,
            ["com.example.a", "com.example.b", "com.example.c"]
        );
        assert!(args.no_verify);

        // --key-file и --key-stdin взаимоисключающие.
        assert!(
            Cli::try_parse_from([
                "play-console-mcp",
                "auth",
                "login",
                "--key-file",
                "sa.json",
                "--key-stdin"
            ])
            .is_err()
        );
        // Ключ содержимым в аргументе не принимается.
        assert!(Cli::try_parse_from(["play-console-mcp", "auth", "login", "--key", "{}"]).is_err());

        // gcloud impersonation: без ключа; --gcloud только вместе с --impersonate.
        let cli = Cli::try_parse_from([
            "play-console-mcp",
            "auth",
            "login",
            "--impersonate",
            "publisher@test-project.iam.gserviceaccount.com",
            "--gcloud",
            "/opt/gcloud/bin/gcloud",
        ])
        .unwrap();
        let Command::Auth(AuthCommand::Login(args)) = cli.command else {
            panic!("expected auth login");
        };
        assert_eq!(
            args.impersonate.as_deref(),
            Some("publisher@test-project.iam.gserviceaccount.com")
        );
        assert!(args.gcloud.is_some());
        for bad in [
            &[
                "--impersonate",
                "a@b.iam.gserviceaccount.com",
                "--key-file",
                "k.json",
            ][..],
            &[
                "--impersonate",
                "a@b.iam.gserviceaccount.com",
                "--key-stdin",
            ],
            &["--gcloud", "/opt/gcloud"],
        ] {
            let mut argv = vec!["play-console-mcp", "auth", "login"];
            argv.extend_from_slice(bad);
            assert!(Cli::try_parse_from(argv).is_err(), "{bad:?}");
        }
        assert!(
            Cli::try_parse_from([
                "play-console-mcp",
                "connect",
                "codex",
                "--impersonate",
                "a@b.iam.gserviceaccount.com",
                "--key-file",
                "k.json"
            ])
            .is_err()
        );

        let cli = Cli::try_parse_from(["play-console-mcp", "auth", "status", "--check", "--json"])
            .unwrap();
        let Command::Auth(AuthCommand::Status(args)) = cli.command else {
            panic!("expected auth status");
        };
        assert!(args.check && args.json);

        let cli = Cli::try_parse_from([
            "play-console-mcp",
            "auth",
            "logout",
            "--profile",
            "ci",
            "--forget",
        ])
        .unwrap();
        let Command::Auth(AuthCommand::Logout(args)) = cli.command else {
            panic!("expected auth logout");
        };
        assert!(args.forget);
    }

    #[test]
    fn parses_key_exec() {
        let cli = Cli::try_parse_from([
            "play-console-mcp",
            "key",
            "exec",
            "--profile",
            "ci",
            "--env",
            "JSON_KEY",
            "--env",
            "OTHER_KEY",
            "--",
            "fastlane",
            "android",
            "deploy",
            "--env",
            "beta",
        ])
        .unwrap();
        let Command::Key(KeyCommand::Exec(args)) = cli.command else {
            panic!("expected key exec");
        };
        assert_eq!(args.profile.profile, "ci");
        assert_eq!(args.env, ["JSON_KEY", "OTHER_KEY"]);
        // Всё после `--` — аргументы команды, в том числе похожие на наши флаги.
        assert_eq!(
            args.command,
            ["fastlane", "android", "deploy", "--env", "beta"]
        );
        // Команда обязательна.
        assert!(Cli::try_parse_from(["play-console-mcp", "key", "exec"]).is_err());
    }

    #[test]
    fn server_settings_are_not_arguments() {
        // Параметры команд, которые запускают сервер или читают его настройки.
        let known: [(&[&str], &[&str]); 8] = [
            (&["serve"], &["profile", "http_config", "help"]),
            (
                &["call"],
                &[
                    "profile", "tool", "params", "args", "schema", "yes", "raw", "help",
                ],
            ),
            (&["tools", "list"], &["profile", "help"]),
            (&["tools", "check"], &["profile", "help"]),
            (&["toolsets"], &["help"]),
            (&["ui"], &["help"]),
            (&["auth", "status"], &["profile", "check", "json", "help"]),
            (&["auth", "logout"], &["profile", "forget", "help"]),
        ];
        let mut cli = Cli::command();
        cli.build();
        for (path, expected) in known {
            let command = path
                .iter()
                .fold(&cli, |command, name| command.find_subcommand(name).unwrap());
            let mut args: Vec<&str> = command
                .get_arguments()
                .map(|arg| arg.get_id().as_str())
                .collect();
            let mut expected = expected.to_vec();
            args.sort_unstable();
            expected.sort_unstable();
            assert_eq!(args, expected, "{path:?}");
        }
    }

    #[test]
    fn help_has_no_removed_flags() {
        fn check(command: &mut clap::Command) {
            let help = command.render_long_help().to_string();
            for flag in [
                "--allow-",
                "--toolsets",
                "--dynamic-toolsets",
                "--tools-file",
                "--timeout",
                "--max-re",
                "--log-level",
                "--status",
                "--http ",
                "--http)",
                "--listen",
                "--access-tokens",
                "without access flags",
            ] {
                assert!(!help.contains(flag), "{flag} in `{}`", command.get_name());
            }
            for subcommand in command.get_subcommands_mut() {
                check(subcommand);
            }
        }
        check(&mut Cli::command());
    }

    #[test]
    fn old_registrations_are_recognized_before_anything_else() {
        let removed = |args: &[&str]| {
            let args: Vec<_> = ["play-console-mcp"]
                .iter()
                .chain(args)
                .map(std::ffi::OsString::from)
                .collect();
            matches!(
                removed::parse_from::<Cli>(clients::EXE_STEM, &args, false),
                Ok(Parsed::Removed(_))
            )
        };
        assert!(removed(&["serve", "--profile", "ci", "--allow-write"]));
        assert!(removed(&["serve", "--profile", "ci", "--dynamic-toolsets"]));
        assert!(removed(&["serve", "--http", "--access-tokens", "t.toml"]));
        assert!(!removed(&["serve", "--profile", "ci"]));
        assert!(!removed(&["jq-worker"]));
        // У `auth` и `connect` свой `--key-file`.
        assert!(!removed(&["connect", "codex", "--key-file", "sa.json"]));
    }

    #[test]
    fn parses_connect_flags() {
        let cli = Cli::try_parse_from([
            "play-console-mcp",
            "connect",
            "claude-code",
            "--profile",
            "ci",
            "--scope",
            "local",
            "--dry-run",
            "--force",
            "-y",
        ])
        .unwrap();
        let Command::Connect(args) = cli.command else {
            panic!("expected connect");
        };
        assert_eq!(args.client, clients::ClientKind::ClaudeCode);
        assert_eq!(args.profile.profile, "ci");
        assert_eq!(args.scope, clients::Scope::Local);
        assert!(args.dry_run && args.force && args.yes);

        let cli = Cli::try_parse_from(["play-console-mcp", "connect", "codex"]).unwrap();
        let Command::Connect(args) = cli.command else {
            panic!("expected connect");
        };
        assert_eq!(args.scope, clients::Scope::User);
        assert!(!args.dry_run);
        assert!(Cli::try_parse_from(["play-console-mcp", "connect", "cursor"]).is_err());
        // Ключ содержимым в аргументе не принимается.
        assert!(
            Cli::try_parse_from(["play-console-mcp", "connect", "codex", "--key", "{}"]).is_err()
        );
    }

    #[test]
    fn parses_serve_tools_and_toolsets() {
        let parse = |args: &[&str]| {
            Cli::try_parse_from([&["play-console-mcp"], args].concat()).map(|cli| cli.command)
        };
        let Ok(Command::Serve(args)) = parse(&["serve", "--profile", "ci"]) else {
            panic!("expected serve");
        };
        assert_eq!(args.profile.as_deref(), Some("ci"));
        assert_eq!(args.http_config, None);
        let Ok(Command::Serve(args)) = parse(&["serve", "--http-config", "http.toml"]) else {
            panic!("expected serve");
        };
        assert_eq!(args.http_config, Some("http.toml".into()));

        assert!(matches!(
            parse(&["tools", "list", "--profile", "ci"]),
            Ok(Command::Tools(ToolsCommand::List(args))) if args.profile.profile == "ci"
        ));
        assert!(matches!(
            parse(&["tools", "check", "--profile", "ci"]),
            Ok(Command::Tools(ToolsCommand::Check(args))) if args.profile.profile == "ci"
        ));
        let cli = Cli::try_parse_from(["play-console-mcp", "toolsets"]).unwrap();
        assert!(matches!(cli.command, Command::Toolsets(_)));
    }
}
