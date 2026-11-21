//! `play-console-mcp ui` — TUI профилей ([`mcp_kit::tui`]): профили и их настройки, права и
//! одобрение на macOS, регистрации в Claude Code и Codex, что видно учётной записи в Play
//! Console и инструменты с вызовом.
//!
//! Здесь только сервисная часть ([`PlayAdapter`]): чтение и запись `profiles.toml`,
//! состояние учётных данных (без самих ключей и токенов: адрес сервисного аккаунта — в
//! маске), проверка доступа запросами к API, сборка сервера и повторная регистрация без
//! флагов доступа. Сервер для инструментов собирается так же, как `serve` без флагов: права
//! профиля, урезанные до одобренных.

use std::path::{Path, PathBuf};

use anyhow::anyhow;
use clap::Args;
use mcp_kit::ProfileAccess;
use mcp_kit::approval;
use mcp_kit::call::Session;
use mcp_kit::registrations::{self, Registration, ServerIdentity};
use mcp_kit::tui::{self, Field, ProfileView, ServiceAdapter};
use play_console_api::auth::{KeyStore, KeyringStore};
use play_console_api::key::mask_email;
use rmcp::model::{CallToolResult, ContentBlock, JsonObject, Tool};
use serde_json::{Value, json};

use crate::cli::serve::{ServeArgs, Setup};
use crate::clients::claude::{self, SystemRunner};
use crate::clients::{
    EXE_STEM, RegisterOptions, Registration as Outcome, Scope, ServeFlags, ServerSpec, codex,
};
use crate::profiles::{DEFAULT_PROFILE, PROFILE_ENV, ProfileKind, ProfileRepo, ProfileSettings};
use crate::ui::CaptureUi;

/// Сколько пакетов профиля проверяет `ui`: на каждый — несколько запросов к API.
const MAX_CHECKED_PACKAGES: usize = 3;

const UI_HELP: &str = "\
Shows the profiles in profiles.toml with their settings and the state of the credentials \
(never a key or token), the access of each profile and whether it is approved, where the \
server is registered in Claude Code and Codex and whether those registrations agree with the \
profile, what the account can see in Play Console (apps, and releases, reviews and vitals of \
the default package names), and the tools the profile gives the agent.

The access (read, write or destructive, and the extra directories for local files) is changed \
here: r, w and d set the level, a adds a directory, x removes one, s saves. On macOS, saving \
more access than was approved asks for Touch ID or the macOS password; access that is not \
approved does not take effect. f registers the selected entry again without access flags. \
Press ? for the keys.";

#[derive(Debug, Clone, Args)]
#[command(after_help = UI_HELP)]
pub struct UiArgs {}

pub async fn run(_args: UiArgs) -> anyhow::Result<()> {
    let adapter = PlayAdapter {
        repo: ProfileRepo::open_default()?,
        keys: &KeyringStore,
        exe: std::env::current_exe()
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
    /// Сервер с правами профиля без флагов (как `serve` без флагов), со всеми наборами.
    fn setup(&self, profile: &str) -> anyhow::Result<Setup> {
        let args = ServeArgs {
            toolsets: vec![play_console_mcp_core::ALL_TOOLSETS.to_owned()],
            ..ServeArgs::stdio(Some(profile.to_owned()))
        };
        let approvals = approval::platform_store(EXE_STEM);
        let mut setup = Setup::load(&args, self.keys, &self.repo, approvals.as_deref())?;
        setup.options.dynamic_toolsets = false;
        Ok(setup)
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
            Field::new("Toolsets", list(&settings.toolsets, "default")),
            Field::new(
                "Dynamic toolsets",
                if settings.dynamic_toolsets {
                    "on"
                } else {
                    "off"
                },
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
        ServerIdentity {
            exe_stem: EXE_STEM,
            default_profile: DEFAULT_PROFILE,
            profile_env: PROFILE_ENV,
        }
    }

    fn load_profiles(&self) -> Result<Vec<ProfileView>, String> {
        let profiles = self.repo.list().map_err(|err| format!("{err:#}"))?;
        Ok(profiles
            .iter()
            .map(|(name, settings)| ProfileView {
                name: name.clone(),
                access: settings.access(),
                fields: self.profile_fields(name, settings),
            })
            .collect())
    }

    fn save_access(&self, profile: &str, access: &ProfileAccess) -> Result<(), String> {
        let mut settings = self
            .repo
            .get(profile)
            .map_err(|err| format!("{err:#}"))?
            .unwrap_or_default();
        settings.set_access(access);
        self.repo
            .upsert(profile, settings)
            .map_err(|err| format!("{err:#}"))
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

/// Регистрирует запись заново: та же команда `serve --profile <профиль>` с теми же наборами,
/// но без флагов доступа. Записи проекта и локальные записи Claude Code — только из их
/// каталога проекта.
fn reregister(
    registration: &Registration,
    exe: &Path,
    codex_home: Option<&Path>,
    cwd: Option<&Path>,
) -> Result<String, String> {
    let serve = &registration.serve;
    let flags = ServeFlags {
        toolsets: serve.toolsets.clone(),
        dynamic_toolsets: serve.dynamic_toolsets.unwrap_or(false),
    };
    let spec = ServerSpec::new(&registration.name, exe, &serve.profile, &flags)
        .map_err(|err| format!("{err:#}"))?;
    let options = RegisterOptions {
        yes: true,
        force: false,
        dry_run: false,
    };
    let mut ui = CaptureUi::default();
    let outcome = match registration.client {
        registrations::Client::ClaudeCode => {
            let scope = match &registration.scope {
                registrations::Scope::User => Scope::User,
                registrations::Scope::Project(dir) if Some(dir.as_path()) == cwd => Scope::Project,
                registrations::Scope::Local(dir) if Some(dir.as_path()) == cwd => Scope::Local,
                other => {
                    let scope = match other {
                        registrations::Scope::Local(_) => "local",
                        _ => "project",
                    };
                    return Err(format!(
                        "`{}` is registered for {other}; run `play-console-mcp connect \
                         claude-code --scope {scope} --name {} --profile {}` in that project",
                        registration.name, registration.name, serve.profile
                    ));
                }
            };
            claude::register(&mut SystemRunner, &mut ui, scope, &spec, options)
        }
        registrations::Client::Codex => {
            let home = codex_home.ok_or("cannot determine $CODEX_HOME")?;
            codex::register(&mut ui, home, &spec, options)
        }
    }
    .map_err(|err| format!("{err:#}"))?;
    match outcome {
        Outcome::Changed | Outcome::UpToDate => Ok(format!(
            "{} now runs `{}` as `{}`; restart the client to pick it up",
            registration.client.display_name(),
            spec.display(),
            spec.name
        )),
        Outcome::Declined | Outcome::DryRun => Err(ui
            .lines
            .last()
            .cloned()
            .unwrap_or_else(|| "not changed".into())),
    }
}

#[cfg(test)]
mod tests {
    use mcp_kit::registrations::ServeInvocation;
    use play_console_api::auth::MemoryStore;

    use super::*;
    use crate::clients::TEST_EXE;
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
    fn shows_profiles_without_the_key_and_saves_access() {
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
        assert_eq!(work.access.level, mcp_kit::AccessLevel::Write);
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

        let root = dir.path().join("files");
        adapter
            .save_access(
                "work",
                &ProfileAccess::new(mcp_kit::AccessLevel::Destructive, vec![root.clone()]),
            )
            .unwrap();
        let saved = adapter.repo.get("work").unwrap().unwrap();
        assert!(saved.allow_destructive);
        assert_eq!(saved.allow_path, vec![root]);
        // Остальные настройки профиля не тронуты.
        assert_eq!(saved.packages, ["com.example.app"]);
        assert_eq!(saved.project_id.as_deref(), Some("test-project"));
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
                toolsets: vec!["apps".into()],
                dynamic_toolsets: Some(true),
                ..ServeInvocation::default()
            },
        }
    }

    #[test]
    fn reregisters_codex_without_access_flags() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("codex");
        std::fs::create_dir_all(&home).unwrap();
        std::fs::write(
            codex::config_path(&home),
            format!(
                "[mcp_servers.gplay-work]\ncommand = {TEST_EXE:?}\nargs = [\"serve\", \"--profile\", \"work\", \"--allow-write\", \"--allow-destructive\", \"--allow-path\", \"/srv\"]\n"
            ),
        )
        .unwrap();
        let reg = registration(registrations::Client::Codex, registrations::Scope::User);
        let message = reregister(&reg, Path::new(TEST_EXE), Some(&home), None).unwrap();
        assert!(message.contains("Codex now runs"), "{message}");
        let config = std::fs::read_to_string(codex::config_path(&home)).unwrap();
        assert!(!config.contains("--allow"), "{config}");
        assert!(
            config.contains(r#"args = ["serve", "--profile", "work", "--toolsets", "apps", "--dynamic-toolsets"]"#),
            "{config}"
        );
    }

    #[test]
    fn project_registration_elsewhere_is_explained() {
        let (here, elsewhere) = if cfg!(windows) {
            (r"C:\here", r"C:\elsewhere")
        } else {
            ("/here", "/elsewhere")
        };
        let reg = registration(
            registrations::Client::ClaudeCode,
            registrations::Scope::Project(PathBuf::from(elsewhere)),
        );
        let err = reregister(&reg, Path::new(TEST_EXE), None, Some(Path::new(here))).unwrap_err();
        assert!(err.contains("--scope project"), "{err}");
        let reg = registration(
            registrations::Client::ClaudeCode,
            registrations::Scope::Local(PathBuf::from(elsewhere)),
        );
        let err = reregister(&reg, Path::new(TEST_EXE), None, Some(Path::new(here))).unwrap_err();
        assert!(err.contains("--scope local"), "{err}");
    }
}
