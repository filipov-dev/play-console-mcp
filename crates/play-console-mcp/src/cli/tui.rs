//! `play-console-mcp ui` — TUI профилей ([`mcp_kit::tui`]): профили и их настройки с
//! одобрением прав на macOS, регистрации в Claude Code и Codex, что видно учётной записи в
//! Play Console и инструменты с вызовом.
//!
//! Здесь только сервисная часть ([`PlayAdapter`]): чтение, проверка и запись
//! `profiles.toml`, состояние учётных данных (без самих ключей и токенов: адрес сервисного
//! аккаунта — в маске), проверка доступа запросами к API, сборка сервера и повторная
//! регистрация командой `serve --profile <имя>`. Сервер для инструментов собирается так же,
//! как для `call`.

use std::path::{Path, PathBuf};

use anyhow::anyhow;
use clap::Args;
use mcp_kit::approval;
use mcp_kit::call::Session;
use mcp_kit::exe::registration_path;
use mcp_kit::registrations::{self, Registration, ServerIdentity};
use mcp_kit::removed;
use mcp_kit::settings::{ProfileConfig, SettingsSpec, ToolsetChoice};
use mcp_kit::tui::{self, Field, ProfileView, ServiceAdapter};
use play_console_api::auth::{KeyStore, KeyringStore};
use play_console_api::key::mask_email;
use play_console_mcp_core::available_toolsets;
use rmcp::model::{CallToolResult, ContentBlock, JsonObject, Tool};
use serde_json::{Value, json};

use crate::cli::serve::{Preview, ServeSettings, Setup};
use crate::clients::claude::{self, CommandRunner, SystemRunner};
use crate::clients::{
    EXE_STEM, IDENTITY, RegisterOptions, Registration as Outcome, Scope, ServerSpec, codex,
    shell_join, validate_new_server_name,
};
use crate::profiles::{PROFILE_ENV, ProfileKind, ProfileRepo, ProfileSettings};
use crate::ui::CaptureUi;

/// Сколько пакетов профиля проверяет `ui`: на каждый — несколько запросов к API.
const MAX_CHECKED_PACKAGES: usize = 3;

const UI_HELP: &str = "\
Tabs: 1 Profile (the account and the state of the credentials, never a key or token), 2 \
Settings, 3 Clients (where the server is registered in Claude Code and Codex), 4 Account (what \
the account can see in Play Console: apps, and releases, reviews and vitals of the default \
package names), 5 Tools (the tools the profile gives the agent, and calls to them).

Settings is the only place to change the access (read, write or destructive, and the extra \
directories for local files), toolsets, custom tools files, the request timeout, the response \
limit and the log level. Right arrow goes to the rows, Enter or space changes a row, x removes \
or resets it; r, w and d set the level, a adds a directory, t adds a tools file, * enables all \
toolsets, 0 returns to the default toolsets, u undoes the changes and s saves them. On macOS, \
saving more access than was approved asks for Touch ID or the macOS password; access that is \
not approved does not take effect. Restart the MCP client to apply the settings.

In Clients, f registers the selected entry again with only `serve --profile <NAME>`: entries \
made by earlier versions contain flags that no longer exist. The profile may not contain what \
was in those flags, so check its settings too.";

#[derive(Debug, Clone, Args)]
#[command(after_help = UI_HELP)]
pub struct UiArgs {}

pub async fn run(_args: UiArgs) -> anyhow::Result<()> {
    let adapter = PlayAdapter {
        repo: ProfileRepo::open_default()?,
        keys: &KeyringStore,
        exe: registration_path()
            .map_err(|err| anyhow!("cannot determine the path of play-console-mcp: {err}"))?,
        codex_home: codex::default_codex_home().ok(),
    };
    tui::run(&adapter).await.map_err(|err| anyhow!(err))
}

/// Сервисная часть TUI для Google Play Console.
pub struct PlayAdapter<'a> {
    pub repo: ProfileRepo,
    pub keys: &'a dyn KeyStore,
    /// Путь к бинарнику для повторной регистрации.
    pub exe: PathBuf,
    /// `$CODEX_HOME`; `None` — не определить (тогда Codex не регистрируется заново).
    pub codex_home: Option<PathBuf>,
}

impl PlayAdapter<'_> {
    /// Сервер с настройками профиля, как для `call`.
    fn setup(&self, profile: &str) -> anyhow::Result<Setup> {
        let approvals = approval::platform_store(EXE_STEM);
        let settings =
            ServeSettings::load(Some(profile), &self.repo, approvals.as_deref())?.for_console()?;
        Setup::load(&settings, self.keys, &self.repo)
    }

    async fn session(&self, profile: &str) -> Result<Session, String> {
        let setup = self.setup(profile).map_err(|err| format!("{err:#}"))?;
        let server = setup.server().map_err(|err| format!("{err:#}"))?;
        Session::start(server).await.map_err(|err| err.to_string())
    }

    /// Состояние учётных данных профиля: только есть ли они, без значений.
    fn credentials_text(&self, name: &str, settings: &ProfileSettings) -> String {
        match settings.kind {
            ProfileKind::Gcloud => format!(
                "none stored: gcloud impersonation ({})",
                settings.gcloud.as_deref().map_or_else(
                    || "gcloud from PATH".to_owned(),
                    |path| path.display().to_string()
                )
            ),
            kind => match self.keys.contains(name) {
                Ok(true) => "stored in the system keychain".to_owned(),
                Ok(false) if kind == ProfileKind::Oauth => format!(
                    "missing: run `play-console-mcp auth login --profile {name} --oauth-client \
                     <client_secret.json>`"
                ),
                Ok(false) => format!(
                    "missing: run `play-console-mcp auth login --profile {name} --key-file \
                     <service-account.json>`"
                ),
                Err(err) => format!("cannot check the keychain: {err}"),
            },
        }
    }

    fn profile_fields(&self, name: &str, settings: &ProfileSettings) -> Vec<Field> {
        let account = match settings.kind {
            ProfileKind::Oauth => "your Google account".to_owned(),
            _ => settings
                .client_email
                .as_deref()
                .map_or_else(|| "unknown".to_owned(), mask_email),
        };
        let list = |values: &[String], empty: &str| {
            if values.is_empty() {
                empty.to_owned()
            } else {
                values.join(", ")
            }
        };
        vec![
            Field::new("Sign-in", settings.kind.describe()),
            Field::new("Credentials", self.credentials_text(name, settings)),
            Field::new("Account", account),
            Field::new(
                "Project",
                settings
                    .project_id
                    .clone()
                    .unwrap_or_else(|| "unknown".into()),
            ),
            Field::new("Packages", list(&settings.packages, "none")),
            Field::new(
                "Reports bucket",
                settings
                    .reports_bucket
                    .clone()
                    .unwrap_or_else(|| "not set".into()),
            ),
            Field::new(
                "Connected to",
                settings.client.clone().unwrap_or_else(|| "-".into()),
            ),
        ]
    }
}

impl ServiceAdapter for PlayAdapter<'_> {
    fn bin(&self) -> &str {
        EXE_STEM
    }

    fn service_name(&self) -> &str {
        "Google Play Console"
    }

    fn identity(&self) -> ServerIdentity<'_> {
        IDENTITY
    }

    fn load_profiles(&self) -> Result<Vec<ProfileView>, String> {
        let profiles = self.repo.list().map_err(|err| format!("{err:#}"))?;
        Ok(profiles
            .iter()
            .map(|(name, settings)| ProfileView {
                name: name.clone(),
                config: settings.config(),
                fields: self.profile_fields(name, settings),
            })
            .collect())
    }

    fn settings(&self) -> SettingsSpec {
        SettingsSpec {
            toolsets: available_toolsets()
                .into_iter()
                .map(|toolset| ToolsetChoice {
                    slug: toolset.slug.to_owned(),
                    description: toolset.description.to_owned(),
                    default: toolset.default,
                })
                .collect(),
            dynamic_toolsets: true,
            grants: Vec::new(),
        }
    }

    fn check_config(&self, config: &ProfileConfig) -> Result<(), String> {
        Preview::new(config, &self.repo)
            .map(drop)
            .map_err(|err| format!("{err:#}"))
    }

    fn save_config(&self, profile: &str, config: &ProfileConfig) -> Result<(), String> {
        let save = || {
            let mut settings = self.repo.settings(profile)?;
            settings.set_config(config);
            self.repo.upsert(profile, settings)
        };
        save().map_err(|err: anyhow::Error| format!("{err:#}"))
    }

    async fn check_account(&self, profile: &str) -> Result<Vec<Field>, String> {
        let packages = self
            .repo
            .get(profile)
            .map_err(|err| format!("{err:#}"))?
            .unwrap_or_default()
            .packages;
        let session = self.session(profile).await?;
        let mut fields = Vec::new();
        for probe in account_probes(&packages) {
            let arguments = object(json!({"path": probe.path, "jq": probe.jq}));
            let value = match session.call("api_request", arguments).await {
                Ok(result) => probe_text(&result, &probe),
                Err(err) => format!("failed: {err}"),
            };
            fields.push(Field::new(probe.label, value));
        }
        session.close().await;
        if packages.is_empty() {
            fields.push(Field::new(
                "Packages",
                format!(
                    "none in the profile: add them with `play-console-mcp auth login --profile \
                     {profile} --package <NAME>` to check releases, reviews and vitals"
                ),
            ));
        }
        fields.push(Field::new(
            "Permissions",
            "Play Console does not report them to the API; see Users and permissions in Play \
             Console",
        ));
        Ok(fields)
    }

    async fn tools(&self, profile: &str) -> Result<Vec<Tool>, String> {
        let session = self.session(profile).await?;
        let tools = session.tools().await.map_err(|err| err.to_string());
        session.close().await;
        tools
    }

    async fn call_tool(
        &self,
        profile: &str,
        tool: &str,
        arguments: JsonObject,
    ) -> Result<CallToolResult, String> {
        let session = self.session(profile).await?;
        let result = session
            .call(tool, arguments)
            .await
            .map_err(|err| err.to_string());
        session.close().await;
        result
    }

    fn reregister(&self, registration: &Registration) -> Result<String, String> {
        reregister(
            &mut SystemRunner,
            registration,
            &self.exe,
            self.codex_home.as_deref(),
            std::env::current_dir().ok().as_deref(),
        )
    }
}

/// Одна проверка доступа: запрос чтения через `api_request` и фильтр, который оставляет от
/// ответа только число (данные кабинета и пользователей на экран не попадают).
#[derive(Debug, Clone, PartialEq, Eq)]
struct Probe {
    label: String,
    path: String,
    jq: &'static str,
    /// Показывать число записей (иначе — только «доступно»).
    counts: bool,
    /// Какое право Play Console обычно нужно для запроса.
    needs: &'static str,
}

/// Проверки доступа: что видно учётной записи. Права в Play Console API не сообщает,
/// поэтому они видны только по тому, какие запросы проходят. Пакеты — из профиля, не
/// больше [`MAX_CHECKED_PACKAGES`].
fn account_probes(packages: &[String]) -> Vec<Probe> {
    let mut probes = vec![Probe {
        label: "Apps".into(),
        path: "/v1beta1/apps:search?pageSize=100".into(),
        jq: ".apps | length",
        counts: true,
        needs: "access to at least one app",
    }];
    for package in packages.iter().take(MAX_CHECKED_PACKAGES) {
        probes.push(Probe {
            label: format!("Releases {package}"),
            path: format!("/androidpublisher/v3/applications/{package}/tracks/production/releases"),
            jq: ".releases | length",
            counts: false,
            needs: "View app information",
        });
        probes.push(Probe {
            label: format!("Reviews {package}"),
            path: format!("/androidpublisher/v3/applications/{package}/reviews?maxResults=1"),
            jq: ".reviews | length",
            counts: false,
            needs: "Reply to reviews",
        });
        probes.push(Probe {
            label: format!("Vitals {package}"),
            path: format!("/v1beta1/apps/{package}/crashRateMetricSet"),
            jq: ".name != null",
            counts: false,
            needs: "View app information",
        });
    }
    probes
}

/// Ответ проверки: число записей, «доступно» или «нет доступа» с первой строкой ошибки.
fn probe_text(result: &CallToolResult, probe: &Probe) -> String {
    let text = result
        .content
        .iter()
        .find_map(|content| match content {
            ContentBlock::Text(text) => Some(text.text.clone()),
            _ => None,
        })
        .unwrap_or_default();
    if result.is_error == Some(true) {
        let first = text.lines().next().unwrap_or("error");
        let first: String = first.chars().take(120).collect();
        return format!("no access (usually needs {}): {first}", probe.needs);
    }
    if !probe.counts {
        return "accessible".to_owned();
    }
    let value: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
    let count = match &value {
        Value::Object(map) => map.get("result").cloned().unwrap_or(Value::Null),
        other => other.clone(),
    };
    match count {
        Value::Number(n) => format!("{n} visible"),
        _ => "accessible".to_owned(),
    }
}

fn object(value: Value) -> JsonObject {
    match value {
        Value::Object(map) => map,
        _ => JsonObject::new(),
    }
}

/// Регистрирует запись заново командой [`Registration::repaired_args`]; имя, область и
/// окружение записи остаются. Записи проекта и локальные записи Claude Code — только из их
/// каталога проекта.
fn reregister(
    runner: &mut dyn CommandRunner,
    registration: &Registration,
    exe: &Path,
    codex_home: Option<&Path>,
    cwd: Option<&Path>,
) -> Result<String, String> {
    let name = registration.name.as_str();
    let profile = registration.serve.profile.as_str();
    let mut spec = ServerSpec::new(name, exe, profile).map_err(|err| format!("{err:#}"))?;
    spec.args = registration.repaired_args();
    let mut ui = CaptureUi::default();
    let outcome = match registration.client {
        registrations::Client::ClaudeCode => {
            // `claude mcp` не показывает значения переменных, и новая запись их потеряла бы.
            // Переменная с именем профиля не нужна: профиль теперь в аргументах.
            let env: Vec<&str> = registration
                .env_names
                .iter()
                .map(String::as_str)
                .filter(|name| *name != PROFILE_ENV)
                .collect();
            if !env.is_empty() {
                return Err(format!(
                    "`{name}` sets environment variables ({}) that a new registration would \
                     lose; change its arguments by hand to `{}`",
                    env.join(", "),
                    shell_join(spec.args.iter().map(String::as_str))
                ));
            }
            let scope = match &registration.scope {
                registrations::Scope::User => Scope::User,
                registrations::Scope::Project(dir) if Some(dir.as_path()) == cwd => Scope::Project,
                registrations::Scope::Local(dir) if Some(dir.as_path()) == cwd => Scope::Local,
                // `connect` такое имя не примет.
                other if validate_new_server_name(name).is_err() => {
                    return Err(format!(
                        "`{name}` is registered for {other}; change its command by hand to `{}`",
                        spec.display()
                    ));
                }
                other => {
                    let scope = match other {
                        registrations::Scope::Local(_) => Scope::Local,
                        _ => Scope::Project,
                    };
                    return Err(format!(
                        "`{name}` is registered for {other}; run `play-console-mcp connect \
                         claude-code --scope {} --name {name} --profile {profile}` in that \
                         project: it registers `{}`",
                        scope.as_str(),
                        spec.display()
                    ));
                }
            };
            let options = RegisterOptions {
                yes: true,
                force: false,
                dry_run: false,
            };
            // Запись уже такая: удалять и добавлять её заново незачем.
            if registration.command == exe && registration.args == spec.args {
                Ok(Outcome::UpToDate)
            } else {
                claude::register(runner, &mut ui, scope, &spec, options)
            }
        }
        registrations::Client::Codex => {
            let home = codex_home.ok_or("cannot determine $CODEX_HOME")?;
            codex::repair(home, &spec)
        }
    }
    .map_err(|err| format!("{err:#}"))?;
    match outcome {
        Outcome::Changed | Outcome::UpToDate => {
            let mut message = format!(
                "{} now runs `{}` as `{name}`; restart the client to pick it up",
                registration.client.display_name(),
                spec.display(),
            );
            let flags = &registration.serve.removed;
            if !flags.is_empty() {
                message.push_str(&format!(
                    ". Removed from the entry: {}. The profile may not contain these settings: \
                     check them on tab 2 (Settings)",
                    removed::describe(flags)
                ));
            }
            Ok(message)
        }
        Outcome::Declined | Outcome::DryRun => Err(ui
            .lines
            .last()
            .cloned()
            .unwrap_or_else(|| "not changed".into())),
    }
}

#[cfg(test)]
mod tests {
    use mcp_kit::ProfileAccess;
    use mcp_kit::registrations::ServeInvocation;
    use mcp_kit::settings::Limits;
    use play_console_api::auth::MemoryStore;

    use super::*;
    use crate::clients::TEST_EXE;
    use crate::clients::claude::testing::FakeRunner;
    use crate::testing::generated_key;

    fn adapter<'a>(dir: &Path, keys: &'a MemoryStore) -> PlayAdapter<'a> {
        PlayAdapter {
            repo: ProfileRepo::in_dir(dir.join("config")),
            keys,
            exe: PathBuf::from(TEST_EXE),
            codex_home: Some(dir.join("codex")),
        }
    }

    #[test]
    fn shows_profiles_without_the_key_and_saves_settings() {
        let dir = tempfile::tempdir().unwrap();
        let keys = MemoryStore::new();
        let key = generated_key("test-project");
        keys.set("work", &key).unwrap();
        let adapter = adapter(dir.path(), &keys);
        let mut work = ProfileSettings {
            packages: vec!["com.example.app".into()],
            allow_write: true,
            ..ProfileSettings::default()
        };
        work.remember_key(&key);
        adapter.repo.upsert("work", work).unwrap();
        adapter
            .repo
            .upsert("empty", ProfileSettings::default())
            .unwrap();

        let profiles = adapter.load_profiles().unwrap();
        assert_eq!(profiles.len(), 2);
        let work = profiles.iter().find(|p| p.name == "work").unwrap();
        assert_eq!(work.config.access.level, mcp_kit::AccessLevel::Write);
        let text = format!("{:?}", work.fields);
        assert!(text.contains("stored in the system keychain"), "{text}");
        assert!(text.contains("service account key"), "{text}");
        assert!(text.contains("com.example.app"), "{text}");
        // Адрес сервисного аккаунта — только в маске, ключа нет.
        assert!(text.contains("pu***@"), "{text}");
        assert!(!text.contains("publisher@"), "{text}");
        assert!(!text.contains("PRIVATE KEY"), "{text}");
        let empty = profiles.iter().find(|p| p.name == "empty").unwrap();
        assert!(format!("{:?}", empty.fields).contains("auth login --profile empty"));

        let config = ProfileConfig {
            access: ProfileAccess::new(
                mcp_kit::AccessLevel::Destructive,
                vec![dir.path().join("files")],
            ),
            toolsets: vec!["vitals".into()],
            dynamic_toolsets: true,
            tools_file: vec![dir.path().join("my-tools.toml")],
            limits: Limits {
                timeout: Some(10),
                max_response_bytes: Some(1000),
                log_level: Some("info".into()),
            },
        };
        adapter.save_config("work", &config).unwrap();
        let saved = adapter.repo.get("work").unwrap().unwrap();
        assert_eq!(saved.config(), config);
        // Остальные настройки профиля не тронуты.
        assert_eq!(saved.packages, ["com.example.app"]);
        assert_eq!(saved.project_id.as_deref(), Some("test-project"));
    }

    #[test]
    fn check_config_finds_what_stops_the_server() {
        let dir = tempfile::tempdir().unwrap();
        let keys = MemoryStore::new();
        let adapter = adapter(dir.path(), &keys);
        let spec = adapter.settings();
        assert!(spec.dynamic_toolsets && spec.grants.is_empty());
        assert_eq!(
            spec.enabled_toolsets(&ProfileConfig::default()),
            ["apps", "releases", "reviews", "vitals"]
        );
        assert!(spec.toolsets.iter().all(|t| !t.description.is_empty()));
        let every = ProfileConfig {
            toolsets: spec.toolsets.iter().map(|t| t.slug.clone()).collect(),
            ..ProfileConfig::default()
        };
        adapter.check_config(&every).unwrap();
        adapter.check_config(&ProfileConfig::default()).unwrap();

        let error = |config: ProfileConfig| adapter.check_config(&config).unwrap_err();
        let err = error(ProfileConfig {
            toolsets: vec!["nope".into()],
            ..ProfileConfig::default()
        });
        assert!(err.contains("unknown toolset `nope`"), "{err}");
        let err = error(ProfileConfig {
            limits: Limits {
                log_level: Some("play_console_mcp=loud".into()),
                ..Limits::default()
            },
            ..ProfileConfig::default()
        });
        assert!(err.contains("invalid `log_level`"), "{err}");
        let err = error(ProfileConfig {
            limits: Limits {
                timeout: Some(0),
                ..Limits::default()
            },
            ..ProfileConfig::default()
        });
        assert!(err.contains("`timeout`"), "{err}");
        let missing = dir.path().join("missing");
        let err = error(ProfileConfig {
            access: ProfileAccess::new(mcp_kit::AccessLevel::Read, vec![missing.clone()]),
            ..ProfileConfig::default()
        });
        assert!(err.contains("missing"), "{err}");
        let err = error(ProfileConfig {
            tools_file: vec![missing],
            ..ProfileConfig::default()
        });
        assert!(err.contains("cannot read the custom tools file"), "{err}");

        // Имена в файле профиля сверяются с `tools.toml` пользователя.
        let sample = crate::cli::tools::tests::SAMPLE;
        let config_dir = dir.path().join("config");
        std::fs::create_dir_all(&config_dir).unwrap();
        let extra = dir.path().join("project.toml");
        std::fs::write(&extra, sample).unwrap();
        let config = ProfileConfig {
            tools_file: vec![extra],
            ..ProfileConfig::default()
        };
        adapter.check_config(&config).unwrap();
        std::fs::write(config_dir.join("tools.toml"), sample).unwrap();
        let err = error(config);
        assert!(err.contains("defined more than once"), "{err}");
    }

    #[test]
    fn probes_cover_the_default_packages() {
        let probes = account_probes(&[]);
        assert_eq!(probes.len(), 1);
        assert_eq!(probes[0].label, "Apps");
        let packages: Vec<String> = (1..=5).map(|i| format!("com.example.app{i}")).collect();
        let probes = account_probes(&packages);
        assert_eq!(probes.len(), 1 + 3 * MAX_CHECKED_PACKAGES);
        assert!(
            probes
                .iter()
                .any(|p| p.path == "/v1beta1/apps/com.example.app1/crashRateMetricSet")
        );
        assert!(!probes.iter().any(|p| p.label.contains("app4")));
        // Только чтение и только относительные пути API.
        assert!(probes.iter().all(|p| p.path.starts_with('/')));
    }

    #[test]
    fn probe_results_are_short() {
        let apps = &account_probes(&[])[0];
        let ok = CallToolResult::success(vec![ContentBlock::text(
            r#"{"result": 7, "pagination": {}}"#,
        )]);
        assert_eq!(probe_text(&ok, apps), "7 visible");
        let plain = CallToolResult::success(vec![ContentBlock::text("3")]);
        assert_eq!(probe_text(&plain, apps), "3 visible");
        let reviews = &account_probes(&["com.example.app".to_owned()])[2];
        assert_eq!(probe_text(&plain, reviews), "accessible");
        let err = CallToolResult::error(vec![ContentBlock::text(
            "Google API returned 403 Forbidden\nmore",
        )]);
        assert_eq!(
            probe_text(&err, reviews),
            "no access (usually needs Reply to reviews): Google API returned 403 Forbidden"
        );
    }

    fn registration(client: registrations::Client, scope: registrations::Scope) -> Registration {
        Registration {
            client,
            scope,
            name: "gplay-work".into(),
            command: PathBuf::from(TEST_EXE),
            args: vec![],
            env_names: vec![],
            enabled: true,
            serve: ServeInvocation {
                subcommand: Some("serve".into()),
                profile: "work".into(),
                removed: vec!["--allow-write".into(), "--toolsets apps".into()],
                ..ServeInvocation::default()
            },
        }
    }

    #[test]
    fn reregisters_codex_with_the_profile_only() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("codex");
        std::fs::create_dir_all(&home).unwrap();
        std::fs::write(
            codex::config_path(&home),
            format!(
                "[mcp_servers.gplay-work]\ncommand = {TEST_EXE:?}\nargs = [\"serve\", \"--profile\", \"work\", \"--allow-write\", \"--toolsets\", \"apps\"]\nenabled = false\n\n[mcp_servers.gplay-work.env]\nRUST_LOG = \"info\"\n"
            ),
        )
        .unwrap();
        let mut runner = FakeRunner::default();
        let mut reg = registration(registrations::Client::Codex, registrations::Scope::User);
        reg.env_names = vec!["RUST_LOG".into()];
        let message =
            reregister(&mut runner, &reg, Path::new(TEST_EXE), Some(&home), None).unwrap();
        assert!(message.contains("Codex now runs"), "{message}");
        assert!(
            message.contains("`--allow-write`, `--toolsets apps`"),
            "{message}"
        );
        assert!(message.contains("tab 2 (Settings)"), "{message}");
        // Остальное в записи осталось.
        assert_eq!(
            std::fs::read_to_string(codex::config_path(&home)).unwrap(),
            format!(
                "[mcp_servers.gplay-work]\ncommand = {TEST_EXE:?}\nargs = [\"serve\", \"--profile\", \"work\"]\nenabled = false\n\n[mcp_servers.gplay-work.env]\nRUST_LOG = \"info\"\n"
            )
        );
        assert!(runner.calls.is_empty());
    }

    #[test]
    fn long_names_of_existing_entries_are_kept() {
        let name = "gplay-production-account";
        assert!(validate_new_server_name(name).is_err());
        let dir = tempfile::tempdir().unwrap();
        let entry = |args: &str| {
            format!("[mcp_servers.{name}]\ncommand = {TEST_EXE:?}\nargs = [\"serve\", {args}]\n")
        };
        let config = codex::config_path(dir.path());
        std::fs::write(&config, entry("\"--allow-write\"")).unwrap();
        let mut runner = FakeRunner::default();
        let exe = Path::new(TEST_EXE);
        let mut reg = registration(registrations::Client::Codex, registrations::Scope::User);
        reg.name = name.into();
        reregister(&mut runner, &reg, exe, Some(dir.path()), None).unwrap();
        assert_eq!(
            std::fs::read_to_string(&config).unwrap(),
            entry("\"--profile\", \"work\"")
        );
        assert!(runner.calls.is_empty());

        reg.client = registrations::Client::ClaudeCode;
        reregister(&mut runner, &reg, exe, None, None).unwrap();
        assert_eq!(runner.calls.len(), 1);
        assert!(runner.calls[0].contains(&name.to_owned()));

        // Команду `connect` с таким именем не предлагаем: она его не примет.
        reg.scope = registrations::Scope::Project(dir.path().into());
        let err = reregister(&mut runner, &reg, exe, None, None).unwrap_err();
        assert!(err.contains("by hand to"), "{err}");
        assert!(!err.contains("connect"), "{err}");

        // Остальные проверки имени действуют: оно уходит в аргументы `claude`.
        reg.scope = registrations::Scope::User;
        reg.name = "--scope".into();
        let err = reregister(&mut runner, &reg, exe, None, None).unwrap_err();
        assert!(err.contains("invalid server name"), "{err}");
        assert_eq!(runner.calls.len(), 1);
    }

    #[test]
    fn same_claude_code_command_is_not_registered_again() {
        let mut reg = registration(
            registrations::Client::ClaudeCode,
            registrations::Scope::User,
        );
        reg.args = reg.repaired_args();
        let mut runner = FakeRunner::default();
        let message = reregister(&mut runner, &reg, Path::new(TEST_EXE), None, None).unwrap();
        assert!(message.contains("Claude Code now runs"), "{message}");
        assert!(runner.calls.is_empty());

        // Другой путь (например, внутри `Cellar`) — повод зарегистрировать заново.
        reg.command = "/old/play-console-mcp".into();
        reregister(&mut runner, &reg, Path::new(TEST_EXE), None, None).unwrap();
        assert_eq!(runner.calls.len(), 1);
    }

    #[test]
    fn reregisters_claude_code_and_keeps_its_environment() {
        let run = |reg: &Registration| {
            let mut runner = FakeRunner::default();
            let result = reregister(&mut runner, reg, Path::new(TEST_EXE), None, None);
            (result, runner.calls)
        };
        let mut reg = registration(
            registrations::Client::ClaudeCode,
            registrations::Scope::User,
        );
        // Имя профиля теперь в аргументах, переменная с ним не нужна.
        reg.env_names = vec![PROFILE_ENV.to_owned()];
        let (result, commands) = run(&reg);
        assert!(result.unwrap().contains("Claude Code now runs"));
        assert_eq!(
            commands,
            [[
                "mcp",
                "add",
                "--scope",
                "user",
                "gplay-work",
                "--",
                TEST_EXE,
                "serve",
                "--profile",
                "work"
            ]]
        );

        reg.env_names.push("RUST_LOG".to_owned());
        let (result, commands) = run(&reg);
        let err = result.unwrap_err();
        assert!(
            err.contains("(RUST_LOG)") && err.contains("`serve --profile work`"),
            "{err}"
        );
        assert!(commands.is_empty());
    }

    #[test]
    fn project_registration_elsewhere_is_explained() {
        let (here, elsewhere) = if cfg!(windows) {
            (r"C:\here", r"C:\elsewhere")
        } else {
            ("/here", "/elsewhere")
        };
        let elsewhere_error = |reg: &Registration| {
            let mut runner = FakeRunner::default();
            let cwd = Some(Path::new(here));
            reregister(&mut runner, reg, Path::new(TEST_EXE), None, cwd).unwrap_err()
        };
        let reg = registration(
            registrations::Client::ClaudeCode,
            registrations::Scope::Project(PathBuf::from(elsewhere)),
        );
        let err = elsewhere_error(&reg);
        assert!(err.contains("--scope project"), "{err}");
        assert!(err.contains("serve --profile work`"), "{err}");
        let reg = registration(
            registrations::Client::ClaudeCode,
            registrations::Scope::Local(PathBuf::from(elsewhere)),
        );
        let err = elsewhere_error(&reg);
        assert!(err.contains("--scope local"), "{err}");
    }
}
