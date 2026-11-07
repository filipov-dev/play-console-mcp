//! `play-console-mcp connect` — подключение сервера к MCP-клиенту одной командой.
//!
//! Сценарий: ключ профиля (сохранённый рабочий ключ используется как есть; иначе —
//! подсказка, как создать сервисный аккаунт, страницы Google Cloud и Play Console в
//! браузере, путь к JSON-ключу, проверка, ключ в системное хранилище) → настройки доступа в
//! `profiles.toml` → запись сервера в конфигурацию клиента после подтверждения → в конце,
//! один раз, предложение удалить исходный файл ключа.
//!
//! Ключ не проходит через агента и не попадает ни в аргументы, ни в конфигурацию клиента:
//! клиент получает только команду `play-console-mcp serve --profile <профиль> ...`.

use std::path::{Path, PathBuf};

use anyhow::{Context, bail};
use clap::Args;
use play_console_api::ServiceAccountKey;
use play_console_api::auth::{AuthError, KeyStore, KeyringStore};
use play_console_api::spec::{find_toolset, toolsets};

use super::ProfileArg;
use crate::browser::{BrowserDecision, BrowserEnv, SkipReason, decide};
use crate::clients::claude::{self, CommandRunner, SystemRunner};
use crate::clients::{
    ClientKind, RegisterOptions, Registration, Scope, ServeFlags, ServerSpec, codex,
    default_server_name,
};
use crate::login::{KeySource, offer_to_delete_key_file, read_key_file, store_new_key};
use crate::profiles::{ProfileRepo, ProfileSettings, validate_profile_name};
use crate::ui::{TerminalUi, Ui};
use crate::verify::{ApiVerifier, KeyVerifier};

/// Сервисные аккаунты проекта Google Cloud (IAM & Admin > Service accounts).
pub const SERVICE_ACCOUNTS_URL: &str = "https://console.cloud.google.com/iam-admin/serviceaccounts";

/// Пользователи и разрешения Play Console: сюда приглашается сервисный аккаунт.
pub const PLAY_CONSOLE_USERS_URL: &str = "https://play.google.com/console/users-and-permissions";

/// Google Play Android Developer API в библиотеке API Google Cloud.
pub const ANDROID_PUBLISHER_API_URL: &str =
    "https://console.cloud.google.com/apis/library/androidpublisher.googleapis.com";

/// Google Play Developer Reporting API в библиотеке API Google Cloud.
pub const REPORTING_API_URL: &str =
    "https://console.cloud.google.com/apis/library/playdeveloperreporting.googleapis.com";

const CONNECT_HELP: &str = "\
The server reads the JSON key of a Google Cloud service account from the system keychain by \
profile name. If the profile has no working key yet, connect explains how to create a service \
account and invite it to Play Console, opens the Google Cloud service accounts page and the \
Play Console users page, and asks for the path to the JSON key file. The key is checked by \
getting an access token and calling GET /v1beta1/apps:search of the Play Developer Reporting \
API, and is stored only in the keychain. If the profile already has a working key (for \
example, after `auth login`), it is reused: re-running connect only changes the settings and \
the client registration. Pass --key-file to replace the stored key.

The client config gets only the command `play-console-mcp serve --profile <profile> ...` with \
the access flags; never the key or tokens. The access settings are also saved in the profile.

By default the server is registered with --dynamic-toolsets: the agent starts with the search, \
request and toolset tools and enables the toolsets it needs, which keeps the tool list of the \
client short. --no-dynamic-toolsets lists every enabled tool at start instead. Either way the \
access flags limit what the enabled toolsets register.

One profile is one service account. The server name in the client is play-console for the \
default profile and gplay-<profile> for others; it may not be longer than 17 characters, so \
that tool names mcp__<server>__<tool> stay within the 64-character limit of clients.

Re-running connect with the same settings changes nothing. An entry with the same name that \
runs another server or another profile is replaced only after an explicit answer or with \
--force. --dry-run shows what would change and changes nothing.

Links open in the default browser; over SSH, without a graphical session or with --no-browser \
they are only printed.";

#[derive(Debug, Clone, Args)]
#[command(after_help = CONNECT_HELP)]
pub struct ConnectArgs {
    /// MCP client to register the server in.
    #[arg(value_enum)]
    pub client: ClientKind,
    #[command(flatten)]
    pub profile: ProfileArg,
    /// MCP server name in the client config, up to 17 characters. Default: play-console for
    /// the default profile, gplay-<profile> for others.
    #[arg(long, value_name = "NAME")]
    pub name: Option<String>,
    /// Where to register the server in the client. Codex supports only `user`.
    #[arg(long, value_enum, default_value_t = Scope::User)]
    pub scope: Scope,
    /// Path to the JSON key file of the service account. Replaces the stored key of the
    /// profile.
    #[arg(long, value_name = "PATH")]
    pub key_file: Option<PathBuf>,
    /// Allow tools that create or modify data in Play Console.
    #[arg(long)]
    pub allow_write: bool,
    /// Allow tools with irreversible or user-visible effects: deletions, committing edits,
    /// releases, prices and products, refunds (implies --allow-write).
    #[arg(long)]
    pub allow_destructive: bool,
    /// Comma-separated toolsets to enable (passed to `serve --toolsets`). Default: the
    /// default set of `serve`.
    #[arg(long, value_delimiter = ',', value_name = "TOOLSET,...")]
    pub toolsets: Vec<String>,
    /// Register the server without --dynamic-toolsets: all enabled tools are listed at
    /// start instead of being loaded by the agent on demand.
    #[arg(long)]
    pub no_dynamic_toolsets: bool,
    /// Directory the server may read files from and write files to, besides the working and
    /// temporary directories (passed to `serve --allow-path` as an absolute path; repeat for
    /// several directories).
    #[arg(long = "allow-path", value_name = "DIR")]
    pub allow_paths: Vec<PathBuf>,
    /// Do not ask for confirmation before changing the client config.
    ///
    /// An entry with the same name that runs another server or another profile is never
    /// replaced with --yes alone; add --force for that.
    #[arg(long, short = 'y')]
    pub yes: bool,
    /// Replace an entry with the same name even if it runs another server or another
    /// profile.
    #[arg(long)]
    pub force: bool,
    /// Show what would change in the keychain, the profile and the client config, and change
    /// nothing.
    #[arg(long)]
    pub dry_run: bool,
    /// Do not check the key against the Google APIs.
    #[arg(long)]
    pub no_verify: bool,
    /// Do not open links in a browser; only print them.
    #[arg(long)]
    pub no_browser: bool,
}

impl ConnectArgs {
    fn register_options(&self) -> RegisterOptions {
        RegisterOptions {
            yes: self.yes,
            force: self.force,
            dry_run: self.dry_run,
        }
    }
}

pub async fn run(args: ConnectArgs) -> anyhow::Result<()> {
    let exe = std::env::current_exe().context("cannot determine the path of play-console-mcp")?;
    let codex_home = match args.client {
        ClientKind::Codex => codex::default_codex_home()?,
        ClientKind::ClaudeCode => PathBuf::new(),
    };
    let verifier = (!args.no_verify).then(ApiVerifier::new).transpose()?;
    let mut env = ConnectEnv {
        store: &KeyringStore,
        repo: &ProfileRepo::open_default()?,
        verifier: verifier.as_ref(),
        runner: &mut SystemRunner,
        ui: &mut TerminalUi,
        exe,
        codex_home,
        browser: decide(args.no_browser, &BrowserEnv::current()),
    };
    connect(&mut env, &args).await
}

/// Зависимости `connect`; в тестах подменяются хранилищем в памяти и временными каталогами.
pub struct ConnectEnv<'a, V> {
    pub store: &'a dyn KeyStore,
    pub repo: &'a ProfileRepo,
    /// Проверка ключа; `None` — `--no-verify`.
    pub verifier: Option<&'a V>,
    pub runner: &'a mut dyn CommandRunner,
    pub ui: &'a mut dyn Ui,
    pub exe: PathBuf,
    pub codex_home: PathBuf,
    /// Открывать ли ссылки в браузере (решается в `run` по флагу и окружению).
    pub browser: BrowserDecision,
}

/// Наборы инструментов из флага: без пустых и повторов, только известные.
fn normalize_toolsets(values: &[String]) -> anyhow::Result<Vec<String>> {
    let mut result: Vec<String> = Vec::new();
    for value in values {
        let slug = value.trim();
        if slug.is_empty() || result.iter().any(|known| known == slug) {
            continue;
        }
        let valid_chars = slug
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '_' | '-'));
        if !valid_chars {
            bail!("invalid toolset `{slug}`: use lowercase letters, digits, `_` and `-`");
        }
        if find_toolset(slug).is_none() {
            let known: Vec<&str> = toolsets().iter().map(|toolset| toolset.slug).collect();
            bail!("unknown toolset `{slug}`; available: {}", known.join(", "));
        }
        result.push(slug.to_owned());
    }
    Ok(result)
}

/// Каталоги `--allow-path`: абсолютные (клиент запускает сервер из другого каталога),
/// существующие, без повторов. Путь не канонизируется, чтобы symlink остался symlink.
fn normalize_allow_paths(values: &[PathBuf]) -> anyhow::Result<Vec<String>> {
    let mut result: Vec<String> = Vec::new();
    for value in values {
        let absolute = std::path::absolute(value)
            .with_context(|| format!("cannot resolve --allow-path `{}`", value.display()))?;
        if !absolute.is_dir() {
            bail!(
                "--allow-path `{}` is not an existing directory",
                absolute.display()
            );
        }
        let text = absolute
            .to_str()
            .with_context(|| format!("--allow-path `{}` is not valid UTF-8", absolute.display()))?
            .to_owned();
        if !result.contains(&text) {
            result.push(text);
        }
    }
    Ok(result)
}

/// Уровень доступа для показа пользователю.
fn access_level(flags: &ServeFlags) -> &'static str {
    if flags.allow_destructive {
        "read, write and destructive"
    } else if flags.allow_write {
        "read and write"
    } else {
        "read-only"
    }
}

pub async fn connect<V: KeyVerifier>(
    env: &mut ConnectEnv<'_, V>,
    args: &ConnectArgs,
) -> anyhow::Result<()> {
    let client = args.client;
    let profile = args.profile.profile.as_str();
    validate_profile_name(profile)?;

    // Всё, что можно проверить без вопросов, — до первого вопроса пользователю.
    let flags = ServeFlags {
        allow_write: args.allow_write || args.allow_destructive,
        allow_destructive: args.allow_destructive,
        toolsets: normalize_toolsets(&args.toolsets)?,
        dynamic_toolsets: !args.no_dynamic_toolsets,
        allow_paths: normalize_allow_paths(&args.allow_paths)?,
    };
    let name = args
        .name
        .clone()
        .unwrap_or_else(|| default_server_name(profile));
    let spec = ServerSpec::new(&name, &env.exe, profile, &flags)?;
    let mut settings = env.repo.get(profile)?.unwrap_or_default();
    match client {
        ClientKind::ClaudeCode => claude::ensure_available(env.runner)?,
        ClientKind::Codex => codex::ensure_scope(args.scope)?,
    }

    let new_key_file = if args.dry_run {
        dry_run_key(env, args.key_file.as_deref(), profile).await?;
        env.ui.say(&format!(
            "Profile `{profile}` in {} would get access {}, toolsets: {}.",
            env.repo.path().display(),
            access_level(&flags),
            if flags.toolsets.is_empty() {
                "the default set".to_owned()
            } else {
                flags.toolsets.join(", ")
            }
        ));
        None
    } else {
        let new_key_file =
            profile_key(env, args.key_file.as_deref(), profile, &mut settings).await?;
        settings.client = Some(client.name().to_owned());
        settings.allow_write = flags.allow_write;
        settings.allow_destructive = flags.allow_destructive;
        settings.toolsets = flags.toolsets.clone();
        settings.dynamic_toolsets = flags.dynamic_toolsets;
        env.repo.upsert(profile, settings)?;
        env.ui.say(&format!(
            "Profile `{profile}` saved to {}.",
            env.repo.path().display()
        ));
        new_key_file
    };

    let options = args.register_options();
    let outcome = match client {
        ClientKind::ClaudeCode => claude::register(env.runner, env.ui, args.scope, &spec, options)?,
        ClientKind::Codex => codex::register(env.ui, &env.codex_home, &spec, options)?,
    };
    let display_name = client.display_name();
    match outcome {
        Registration::Changed => env.ui.say(&format!(
            "Done: {display_name} now runs `{}` as MCP server `{name}`. Restart the client to \
             pick it up.",
            spec.display()
        )),
        Registration::UpToDate if !args.dry_run => env.ui.say(&format!(
            "{display_name} already runs `{}` as MCP server `{name}`. Restart the client if it \
             does not show the server yet.",
            spec.display()
        )),
        Registration::Declined => env.ui.say(&format!(
            "{display_name} config was not changed. The key and the profile are kept; re-run \
             `play-console-mcp connect {} --profile {profile}` to register later.",
            client.name()
        )),
        Registration::UpToDate | Registration::DryRun => {}
    }
    if args.dry_run {
        env.ui.say(
            "Dry run: nothing was changed (keychain, profiles and client config). Re-run \
             without --dry-run to apply.",
        );
    }

    // Один раз за запуск и только для файла, прочитанного в этом запуске.
    if let Some(file) = new_key_file {
        offer_to_delete_key_file(env.ui, &file);
    }
    Ok(())
}

/// Сохранённый ключ профиля: `None`, если его нет или значение испорчено.
fn stored_key(
    store: &dyn KeyStore,
    ui: &mut dyn Ui,
    profile: &str,
) -> anyhow::Result<Option<ServiceAccountKey>> {
    match store.get(profile) {
        Ok(key) => Ok(Some(key)),
        Err(AuthError::NotFound { .. }) => Ok(None),
        Err(AuthError::Corrupted { .. }) => {
            ui.say(&format!(
                "The value stored for profile `{profile}` is not a valid service account key; a \
                 new key is needed."
            ));
            Ok(None)
        }
        Err(err) => Err(err.into()),
    }
}

/// Проверяет сохранённый ключ (если проверка не отключена). `true` — ключ можно оставить.
async fn stored_key_works<V: KeyVerifier>(
    verifier: Option<&V>,
    ui: &mut dyn Ui,
    profile: &str,
    key: &ServiceAccountKey,
) -> bool {
    ui.say(&format!(
        "Profile `{profile}` already has a service account key in the system keychain: {} \
         (project {}).",
        key.client_email().masked(),
        key.project_id().as_str()
    ));
    match verifier {
        None => {
            ui.say("Keeping the stored key (not checked: --no-verify).");
            true
        }
        Some(verifier) => match verifier.check(key).await {
            Ok(outcome) => {
                ui.say(&format!("The stored key works: {outcome}. Keeping it."));
                true
            }
            Err(err) => {
                ui.say(&format!(
                    "The stored key does not work ({err:#}); a new key is needed."
                ));
                false
            }
        },
    }
}

/// Ключ профиля: рабочий сохранённый используется как есть, иначе принимается новый.
/// Записывает адрес сервисного аккаунта и проект в `settings`. Возвращает путь к файлу
/// нового ключа, если ключ был прочитан из файла в этом запуске.
async fn profile_key<V: KeyVerifier>(
    env: &mut ConnectEnv<'_, V>,
    key_file: Option<&Path>,
    profile: &str,
    settings: &mut ProfileSettings,
) -> anyhow::Result<Option<PathBuf>> {
    let stored = stored_key(env.store, env.ui, profile)?;
    match (stored, key_file) {
        (Some(_), Some(_)) => env.ui.say(&format!(
            "Profile `{profile}` already has a service account key in the system keychain; it \
             will be replaced with the key from --key-file."
        )),
        (Some(key), None) => {
            if stored_key_works(env.verifier, env.ui, profile, &key).await {
                settings.remember_key(&key);
                return Ok(None);
            }
        }
        (None, _) => {}
    }

    let source = match key_file {
        Some(path) => KeySource::File(path),
        None => {
            if !env.ui.is_interactive() {
                bail!(
                    "profile `{profile}` has no working service account key; pass --key-file \
                     <service-account.json> (create a service account at {SERVICE_ACCOUNTS_URL} \
                     and invite it at {PLAY_CONSOLE_USERS_URL})"
                );
            }
            show_key_instructions(env.ui, env.browser);
            KeySource::Ask
        }
    };
    let new_key = store_new_key(env.store, env.verifier, env.ui, profile, source).await?;
    settings.remember_key(&new_key.key);
    Ok(new_key.file)
}

/// `--dry-run`: что стало бы с ключом профиля. Ничего не сохраняет и ничего не спрашивает.
async fn dry_run_key<V: KeyVerifier>(
    env: &mut ConnectEnv<'_, V>,
    key_file: Option<&Path>,
    profile: &str,
) -> anyhow::Result<()> {
    if let Some(path) = key_file {
        let key = read_key_file(path)?;
        env.ui.say(&format!(
            "The key from {} ({}, project {}) would be {}stored in the system keychain for \
             profile `{profile}`.",
            path.display(),
            key.client_email().masked(),
            key.project_id().as_str(),
            if env.verifier.is_some() {
                "checked and "
            } else {
                ""
            }
        ));
        return Ok(());
    }
    let stored = stored_key(env.store, env.ui, profile)?;
    let works = match &stored {
        Some(key) => stored_key_works(env.verifier, env.ui, profile, key).await,
        None => false,
    };
    if !works {
        env.ui.say(&format!(
            "Profile `{profile}` has no working service account key: connect would ask for the \
             JSON key file (or pass --key-file). Create a service account at \
             {SERVICE_ACCOUNTS_URL} and invite it at {PLAY_CONSOLE_USERS_URL}."
        ));
    }
    Ok(())
}

/// Подсказка, как создать сервисный аккаунт и пригласить его в Play Console, и ссылки на
/// нужные страницы (в браузере, если можно).
fn show_key_instructions(ui: &mut dyn Ui, browser: BrowserDecision) {
    ui.say(&format!(
        "The profile needs the JSON key of a Google Cloud service account invited to Play \
         Console:\n  \
         1. In the Google Cloud console, pick or create a project and enable the Google Play \
         Android Developer API and the Google Play Developer Reporting API:\n       \
         {ANDROID_PUBLISHER_API_URL}\n       \
         {REPORTING_API_URL}\n  \
         2. Create a service account (it needs no Google Cloud roles) at\n       \
         {SERVICE_ACCOUNTS_URL}\n     \
         open it and choose Keys > Add key > Create new key > JSON. Google Cloud lets you \
         download the key only once; keep a backup. If key creation is disabled by an \
         organization policy, ask your Google Cloud administrator.\n  \
         3. In Play Console, open Users and permissions > Invite new users, enter the email of \
         the service account and grant it access to the apps (View app information for \
         read-only tools; release and store presence permissions for changes):\n       \
         {PLAY_CONSOLE_USERS_URL}\n     \
         New permissions can take a while to apply."
    ));
    match browser {
        BrowserDecision::Open => {
            let mut failed = None;
            for url in [SERVICE_ACCOUNTS_URL, PLAY_CONSOLE_USERS_URL] {
                if let Err(err) = ui.open_url(url) {
                    failed = Some(err);
                    break;
                }
            }
            match failed {
                None => ui.say("Opened the Google Cloud and Play Console pages in your browser."),
                Some(err) => ui.say(&format!(
                    "Could not open a browser ({err}); open the links above yourself."
                )),
            }
        }
        BrowserDecision::Skip(SkipReason::Ssh) => {
            ui.say("SSH session: open the links above in a browser on your computer.");
        }
        BrowserDecision::Skip(SkipReason::NoDisplay) => {
            ui.say("No graphical session: open the links above in a browser.");
        }
        BrowserDecision::Skip(SkipReason::Flag) => {}
    }
}

#[cfg(test)]
mod tests {
    use std::fs;

    use play_console_api::auth::MemoryStore;
    use serde_json::Value;

    use super::*;
    use crate::clients::TEST_EXE;
    use crate::clients::claude::testing::{FakeRunner, exists, get_output};
    use crate::profiles::DEFAULT_PROFILE;
    use crate::testing::{generated_key, generated_key_json};
    use crate::ui::testing::ScriptedUi;
    use crate::verify::testing::FakeVerifier;

    const PROJECT: &str = "test-project";

    struct Fixture {
        dir: tempfile::TempDir,
        store: MemoryStore,
        repo: ProfileRepo,
        verifier: FakeVerifier,
        no_verify: bool,
        runner: FakeRunner,
        ui: ScriptedUi,
        codex_home: PathBuf,
        browser: BrowserDecision,
    }

    impl Fixture {
        fn new() -> Self {
            let dir = tempfile::tempdir().unwrap();
            Self {
                store: MemoryStore::new(),
                repo: ProfileRepo::in_dir(dir.path().join("config")),
                verifier: FakeVerifier {
                    valid_project: PROJECT.into(),
                },
                no_verify: false,
                runner: FakeRunner::default(),
                ui: ScriptedUi::default(),
                codex_home: dir.path().join("codex"),
                browser: BrowserDecision::Skip(SkipReason::Flag),
                dir,
            }
        }

        /// Терминал с ответами `values`.
        fn answers(&mut self, values: &[&str]) {
            self.ui = ScriptedUi::answering(values);
        }

        /// Файл ключа `name` с ключом проекта `project`; возвращает путь и текст.
        fn key_file(&self, name: &str, project: &str) -> (PathBuf, String) {
            let text = generated_key_json(project);
            let path = self.dir.path().join(name);
            fs::write(&path, &text).unwrap();
            (path, text)
        }

        /// Профиль с уже сохранённым ключом проекта `project` (как после `auth login`).
        fn with_stored_key(self, profile: &str, project: &str) -> Self {
            let key = generated_key(project);
            self.store.set(profile, &key).unwrap();
            let mut settings = ProfileSettings {
                packages: vec!["com.example.app".into()],
                ..Default::default()
            };
            settings.remember_key(&key);
            self.repo.upsert(profile, settings).unwrap();
            self
        }

        async fn connect(&mut self, args: &ConnectArgs) -> anyhow::Result<()> {
            let mut env = ConnectEnv {
                store: &self.store,
                repo: &self.repo,
                verifier: (!self.no_verify).then_some(&self.verifier),
                runner: &mut self.runner,
                ui: &mut self.ui,
                exe: PathBuf::from(TEST_EXE),
                codex_home: self.codex_home.clone(),
                browser: self.browser,
            };
            connect(&mut env, args).await
        }

        fn codex_config(&self) -> Option<String> {
            fs::read_to_string(codex::config_path(&self.codex_home)).ok()
        }

        fn settings(&self, profile: &str) -> ProfileSettings {
            self.repo.get(profile).unwrap().unwrap()
        }
    }

    fn args(client: ClientKind) -> ConnectArgs {
        ConnectArgs {
            client,
            profile: ProfileArg {
                profile: DEFAULT_PROFILE.into(),
            },
            name: None,
            scope: Scope::User,
            key_file: None,
            allow_write: false,
            allow_destructive: false,
            toolsets: Vec::new(),
            no_dynamic_toolsets: false,
            allow_paths: Vec::new(),
            yes: false,
            force: false,
            dry_run: false,
            no_verify: false,
            no_browser: false,
        }
    }

    /// Аргументы `serve` в TOML-записи Codex.
    fn toml_args(args: &[&str]) -> String {
        format!("args = {args:?}")
    }

    fn with_key_file(mut args: ConnectArgs, path: &Path) -> ConnectArgs {
        args.key_file = Some(path.to_path_buf());
        args
    }

    /// Вторая строка PEM приватного ключа из JSON-ключа: по ней ищем утечки.
    fn secret_line(text: &str) -> String {
        let value: Value = serde_json::from_str(text).unwrap();
        value["private_key"]
            .as_str()
            .unwrap()
            .lines()
            .nth(1)
            .unwrap()
            .to_owned()
    }

    #[tokio::test]
    async fn first_codex_run_opens_the_pages_and_stores_key_and_config() {
        let mut fx = Fixture::new();
        fx.browser = BrowserDecision::Open;
        let (key_file, text) = fx.key_file("service-account.json", PROJECT);
        let quoted = format!("'{}'", key_file.display());
        // Путь к ключу, запись конфига — да, удалить файл — нет.
        fx.answers(&[&quoted, "y", "n"]);
        let builds = fx.dir.path().join("builds");
        fs::create_dir(&builds).unwrap();
        let mut args = args(ClientKind::Codex);
        args.allow_write = true;
        args.toolsets = vec!["apps".into(), " ".into(), "apps".into(), "releases".into()];
        args.allow_paths = vec![builds.clone(), builds.clone()];

        fx.connect(&args).await.unwrap();

        assert_eq!(fx.ui.opened, [SERVICE_ACCOUNTS_URL, PLAY_CONSOLE_USERS_URL]);
        assert_eq!(
            fx.store.get(DEFAULT_PROFILE).unwrap(),
            generated_key(PROJECT)
        );
        let settings = fx.settings(DEFAULT_PROFILE);
        assert_eq!(settings.project_id.as_deref(), Some(PROJECT));
        assert_eq!(settings.client.as_deref(), Some("codex"));
        assert!(settings.allow_write);
        assert!(!settings.allow_destructive);
        assert_eq!(settings.toolsets, ["apps", "releases"]);
        assert!(settings.dynamic_toolsets);

        let config = fx.codex_config().unwrap();
        assert!(config.contains("[mcp_servers.play-console]"), "{config}");
        let builds = builds.to_str().unwrap();
        assert!(
            config.contains(&toml_args(&[
                "serve",
                "--profile",
                "default",
                "--allow-write",
                "--toolsets",
                "apps,releases",
                "--dynamic-toolsets",
                "--allow-path",
                builds
            ])),
            "{config}"
        );
        assert_eq!(fx.ui.questions.len(), 3, "{:?}", fx.ui.questions);
        assert!(fx.ui.questions[2].contains("Delete the key file"));
        assert!(key_file.exists());
        let output = fx.ui.text();
        assert!(output.contains("Invite new users"), "{output}");
        assert!(output.contains(ANDROID_PUBLISHER_API_URL), "{output}");
        assert!(output.contains("Key is valid"), "{output}");
        // Ключ не выводится и не попадает ни в конфиг клиента, ни в профили.
        let secret = secret_line(&text);
        assert!(!output.contains(&secret));
        assert!(!config.contains(&secret));
        assert!(!config.contains("PRIVATE KEY"));
        assert!(!config.contains("private_key"));
        let profiles = fs::read_to_string(fx.repo.path()).unwrap();
        assert!(!profiles.contains("PRIVATE KEY"), "{profiles}");
        assert!(fx.runner.calls.is_empty());
    }

    #[tokio::test]
    async fn rerun_reuses_working_key_and_changes_nothing_the_second_time() {
        let mut fx = Fixture::new().with_stored_key(DEFAULT_PROFILE, PROJECT);
        let before = fx.store.get(DEFAULT_PROFILE).unwrap();
        fx.answers(&["y"]);
        let mut args = args(ClientKind::Codex);
        args.allow_destructive = true;
        fx.connect(&args).await.unwrap();

        // Ни пути к ключу, ни удаления файла: только запись конфига.
        assert_eq!(fx.ui.questions, ["Write the Codex config?"]);
        assert!(fx.ui.opened.is_empty());
        let text = fx.ui.text();
        assert!(text.contains("already has a service account key"), "{text}");
        assert!(text.contains("The stored key works"), "{text}");
        assert_eq!(fx.store.get(DEFAULT_PROFILE).unwrap(), before);
        let settings = fx.settings(DEFAULT_PROFILE);
        assert!(settings.allow_write);
        assert!(settings.allow_destructive);
        // Несвязанные настройки профиля сохраняются.
        assert_eq!(settings.packages, ["com.example.app"]);
        let config = fx.codex_config().unwrap();
        assert!(config.contains(&toml_args(&[
            "serve",
            "--profile",
            "default",
            "--allow-write",
            "--allow-destructive",
            "--dynamic-toolsets"
        ])));

        // Ещё раз без терминала и без --yes: без вопросов, конфиг не меняется.
        fx.ui = ScriptedUi::default();
        fx.connect(&args).await.unwrap();
        assert!(fx.ui.questions.is_empty());
        assert!(fx.ui.text().contains("already runs"), "{}", fx.ui.text());
        assert_eq!(fx.codex_config().unwrap(), config);
    }

    #[tokio::test]
    async fn broken_stored_key_is_replaced() {
        // Сохранённый ключ проверка не пропускает.
        let mut fx = Fixture::new().with_stored_key(DEFAULT_PROFILE, "revoked-project");
        let (key_file, _) = fx.key_file("service-account.json", PROJECT);
        fx.answers(&[&key_file.display().to_string(), "y", ""]);
        fx.connect(&args(ClientKind::Codex)).await.unwrap();
        let text = fx.ui.text();
        assert!(text.contains("does not work"), "{text}");
        assert!(text.contains("key replaced"), "{text}");
        assert_eq!(
            fx.store.get(DEFAULT_PROFILE).unwrap(),
            generated_key(PROJECT)
        );
        assert_eq!(
            fx.settings(DEFAULT_PROFILE).project_id.as_deref(),
            Some(PROJECT)
        );
        // Файл ключа оставлен (ответ по умолчанию).
        assert!(key_file.exists());
    }

    /// Хранилище, в котором значение профиля не разбирается как ключ.
    struct CorruptedStore;

    impl KeyStore for CorruptedStore {
        fn get(&self, profile: &str) -> Result<ServiceAccountKey, AuthError> {
            Err(AuthError::Corrupted {
                profile: profile.to_owned(),
            })
        }

        fn set(&self, _: &str, _: &ServiceAccountKey) -> Result<(), AuthError> {
            Ok(())
        }

        fn delete(&self, _: &str) -> Result<(), AuthError> {
            Ok(())
        }
    }

    #[test]
    fn corrupted_stored_key_needs_a_new_one() {
        let mut ui = ScriptedUi::default();
        assert_eq!(stored_key(&CorruptedStore, &mut ui, "ci").unwrap(), None);
        assert!(ui.text().contains("not a valid service account key"));
    }

    #[tokio::test]
    async fn key_file_flag_replaces_stored_key_without_questions() {
        let mut fx = Fixture::new().with_stored_key("work", "old-project");
        let (key_file, _) = fx.key_file("service-account.json", PROJECT);
        let mut args = with_key_file(args(ClientKind::Codex), &key_file);
        args.profile.profile = "work".into();
        args.yes = true;
        fx.connect(&args).await.unwrap();
        assert!(fx.ui.questions.is_empty());
        assert_eq!(fx.store.get("work").unwrap(), generated_key(PROJECT));
        // Без терминала файл ключа не трогается.
        assert!(key_file.exists());
        let config = fx.codex_config().unwrap();
        assert!(config.contains("[mcp_servers.gplay-work]"), "{config}");
        assert!(
            config.contains(&toml_args(&[
                "serve",
                "--profile",
                "work",
                "--dynamic-toolsets"
            ])),
            "{config}"
        );
    }

    #[tokio::test]
    async fn no_dynamic_toolsets_lists_every_tool_at_start() {
        let mut fx = Fixture::new().with_stored_key(DEFAULT_PROFILE, PROJECT);
        let mut args = args(ClientKind::Codex);
        args.no_dynamic_toolsets = true;
        args.yes = true;
        fx.connect(&args).await.unwrap();
        assert!(!fx.settings(DEFAULT_PROFILE).dynamic_toolsets);
        let config = fx.codex_config().unwrap();
        assert!(
            config.contains(&toml_args(&["serve", "--profile", "default"])),
            "{config}"
        );

        // Повторный запуск по умолчанию включает динамические наборы снова.
        args.no_dynamic_toolsets = false;
        fx.connect(&args).await.unwrap();
        assert!(fx.settings(DEFAULT_PROFILE).dynamic_toolsets);
        let config = fx.codex_config().unwrap();
        assert!(config.contains("--dynamic-toolsets"), "{config}");
    }

    #[tokio::test]
    async fn non_interactive_run_without_key_explains_what_to_pass() {
        let mut fx = Fixture::new();
        let err = fx
            .connect(&args(ClientKind::Codex))
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("--key-file"), "{err}");
        assert!(err.contains(SERVICE_ACCOUNTS_URL), "{err}");
        assert!(fx.codex_config().is_none());
        assert_eq!(fx.repo.get(DEFAULT_PROFILE).unwrap(), None);
    }

    #[tokio::test]
    async fn invalid_key_is_not_stored_and_client_is_not_changed() {
        let mut fx = Fixture::new();
        let (key_file, _) = fx.key_file("service-account.json", "no-access-project");
        let mut args = with_key_file(args(ClientKind::Codex), &key_file);
        args.yes = true;
        let err = fx.connect(&args).await.unwrap_err().to_string();
        assert!(err.contains("no access to Play Console"), "{err}");
        assert!(err.contains("Nothing was stored"), "{err}");
        assert!(!fx.store.contains(DEFAULT_PROFILE).unwrap());
        assert!(fx.codex_config().is_none());
        assert_eq!(fx.repo.get(DEFAULT_PROFILE).unwrap(), None);
    }

    #[tokio::test]
    async fn no_verify_stores_unchecked_key() {
        let mut fx = Fixture::new();
        fx.no_verify = true;
        let (key_file, _) = fx.key_file("service-account.json", "no-access-project");
        let mut args = with_key_file(args(ClientKind::Codex), &key_file);
        args.no_verify = true;
        args.yes = true;
        fx.connect(&args).await.unwrap();
        assert!(fx.store.contains(DEFAULT_PROFILE).unwrap());
        assert!(fx.ui.text().contains("--no-verify"));
    }

    #[tokio::test]
    async fn access_flag_combinations() {
        let cases: [(bool, bool, &[&str]); 4] = [
            (false, false, &[]),
            (true, false, &["--allow-write"]),
            (false, true, &["--allow-write", "--allow-destructive"]),
            (true, true, &["--allow-write", "--allow-destructive"]),
        ];
        for (write, destructive, flags) in cases {
            let mut fx = Fixture::new().with_stored_key(DEFAULT_PROFILE, PROJECT);
            let mut args = args(ClientKind::Codex);
            args.allow_write = write;
            args.allow_destructive = destructive;
            args.yes = true;
            fx.connect(&args).await.unwrap();

            let settings = fx.settings(DEFAULT_PROFILE);
            assert_eq!(settings.allow_write, write || destructive);
            assert_eq!(settings.allow_destructive, destructive);

            let mut expected = vec!["serve", "--profile", "default"];
            expected.extend_from_slice(flags);
            expected.push("--dynamic-toolsets");
            let config = fx.codex_config().unwrap();
            assert!(config.contains(&toml_args(&expected)), "{config}");
        }
    }

    #[tokio::test]
    async fn ssh_session_only_prints_the_links() {
        let mut fx = Fixture::new();
        fx.browser = BrowserDecision::Skip(SkipReason::Ssh);
        let (key_file, _) = fx.key_file("service-account.json", PROJECT);
        fx.answers(&[&key_file.display().to_string(), "n"]);
        let mut args = args(ClientKind::Codex);
        args.yes = true;
        fx.connect(&args).await.unwrap();
        assert!(fx.ui.opened.is_empty());
        let text = fx.ui.text();
        assert!(text.contains(SERVICE_ACCOUNTS_URL), "{text}");
        assert!(text.contains(PLAY_CONSOLE_USERS_URL), "{text}");
        assert!(text.contains("SSH session"), "{text}");
    }

    #[tokio::test]
    async fn browser_failure_only_prints_the_links() {
        let mut fx = Fixture::new();
        fx.browser = BrowserDecision::Open;
        let (key_file, _) = fx.key_file("service-account.json", PROJECT);
        fx.answers(&[&key_file.display().to_string(), "n"]);
        fx.ui.open_fails = true;
        let mut args = args(ClientKind::Codex);
        args.yes = true;
        fx.connect(&args).await.unwrap();
        let text = fx.ui.text();
        assert!(text.contains("Could not open a browser"), "{text}");
        assert!(fx.store.contains(DEFAULT_PROFILE).unwrap());
    }

    #[tokio::test]
    async fn key_file_flag_does_not_open_the_browser() {
        let mut fx = Fixture::new();
        fx.browser = BrowserDecision::Open;
        let (key_file, _) = fx.key_file("service-account.json", PROJECT);
        // Удалить файл — да: он удаляется после регистрации.
        fx.answers(&["y"]);
        let mut args = with_key_file(args(ClientKind::Codex), &key_file);
        args.yes = true;
        fx.connect(&args).await.unwrap();
        assert!(fx.ui.opened.is_empty());
        assert!(!fx.ui.text().contains(SERVICE_ACCOUNTS_URL));
        assert!(!key_file.exists());
        assert!(fx.ui.text().contains("Deleted"), "{}", fx.ui.text());
    }

    #[tokio::test]
    async fn declined_config_write_keeps_key_and_profile() {
        let mut fx = Fixture::new().with_stored_key(DEFAULT_PROFILE, PROJECT);
        fx.answers(&["n"]);
        fx.connect(&args(ClientKind::Codex)).await.unwrap();
        assert!(fx.codex_config().is_none());
        assert!(fx.store.contains(DEFAULT_PROFILE).unwrap());
        assert_eq!(
            fx.settings(DEFAULT_PROFILE).client.as_deref(),
            Some("codex")
        );
        assert!(fx.ui.text().contains("config was not changed"));
    }

    #[tokio::test]
    async fn existing_codex_config_is_preserved() {
        let mut fx = Fixture::new().with_stored_key(DEFAULT_PROFILE, PROJECT);
        fs::create_dir_all(&fx.codex_home).unwrap();
        let existing =
            "# my settings\nmodel = \"gpt-5\"\n\n[mcp_servers.other]\ncommand = \"npx\"  # keep\n";
        fs::write(codex::config_path(&fx.codex_home), existing).unwrap();
        let mut args = args(ClientKind::Codex);
        args.yes = true;
        fx.connect(&args).await.unwrap();
        let config = fx.codex_config().unwrap();
        assert!(config.starts_with(existing), "{config}");
        assert!(config.contains("[mcp_servers.play-console]"), "{config}");
    }

    #[tokio::test]
    async fn foreign_codex_entry_needs_force() {
        let mut fx = Fixture::new().with_stored_key(DEFAULT_PROFILE, PROJECT);
        fs::create_dir_all(&fx.codex_home).unwrap();
        let existing = "[mcp_servers.play-console]\ncommand = \"npx\"\nargs = [\"other\"]\n";
        fs::write(codex::config_path(&fx.codex_home), existing).unwrap();
        let mut args = args(ClientKind::Codex);
        args.yes = true;
        let err = fx.connect(&args).await.unwrap_err();
        assert!(err.to_string().contains("--force"), "{err}");
        assert_eq!(fx.codex_config().unwrap(), existing);

        args.force = true;
        fx.connect(&args).await.unwrap();
        let config = fx.codex_config().unwrap();
        assert!(
            config.contains(TEST_EXE.replace('\\', "\\\\").as_str()),
            "{config}"
        );
        assert!(!config.contains("npx"), "{config}");
    }

    #[tokio::test]
    async fn dry_run_changes_nothing() {
        // Без ключа: ничего не спрашивается и не сохраняется.
        let mut fx = Fixture::new();
        let mut args = args(ClientKind::Codex);
        args.dry_run = true;
        args.allow_write = true;
        fx.connect(&args).await.unwrap();
        let text = fx.ui.text();
        assert!(
            text.contains("connect would ask for the JSON key file"),
            "{text}"
        );
        assert!(text.contains("would get access read and write"), "{text}");
        assert!(text.contains("[mcp_servers.play-console]"), "{text}");
        assert!(text.contains("Dry run: nothing was changed"), "{text}");
        assert!(fx.ui.questions.is_empty());
        assert!(fx.codex_config().is_none());
        assert!(!fx.repo.path().exists());
        assert!(!fx.store.contains(DEFAULT_PROFILE).unwrap());

        // С --key-file: ключ разбирается, но не сохраняется.
        let (key_file, _) = fx.key_file("service-account.json", PROJECT);
        let args = with_key_file(args, &key_file);
        fx.ui = ScriptedUi::default();
        fx.connect(&args).await.unwrap();
        assert!(
            fx.ui.text().contains("would be checked and stored"),
            "{}",
            fx.ui.text()
        );
        assert!(!fx.store.contains(DEFAULT_PROFILE).unwrap());
        assert!(key_file.exists());

        // Claude Code с рабочим ключом: только `--version` и `mcp get`.
        let mut fx = Fixture::new().with_stored_key(DEFAULT_PROFILE, PROJECT);
        let settings = fx.settings(DEFAULT_PROFILE);
        fx.runner.results = [
            claude::CommandOutput {
                success: true,
                ..Default::default()
            },
            get_output("npx", &["other"]),
        ]
        .into();
        let mut args = self::args(ClientKind::ClaudeCode);
        args.dry_run = true;
        fx.connect(&args).await.unwrap();
        assert_eq!(
            fx.runner.calls,
            [
                vec!["--version".to_owned()],
                claude::get_args("play-console")
            ]
        );
        assert!(
            fx.ui.text().contains("The stored key works"),
            "{}",
            fx.ui.text()
        );
        assert!(fx.ui.text().contains("--force"), "{}", fx.ui.text());
        assert_eq!(fx.settings(DEFAULT_PROFILE), settings);
    }

    #[tokio::test]
    async fn claude_flow_with_custom_name_and_local_scope() {
        let mut fx = Fixture::new().with_stored_key("work", PROJECT);
        fx.answers(&["y"]);
        let mut args = args(ClientKind::ClaudeCode);
        args.profile.profile = "work".into();
        args.scope = Scope::Local;
        args.name = Some("gplay-team".into());
        fx.connect(&args).await.unwrap();

        assert_eq!(
            fx.runner.calls,
            [
                vec!["--version".to_owned()],
                claude::add_args(
                    Scope::Local,
                    &ServerSpec {
                        name: "gplay-team".into(),
                        profile: "work".into(),
                        command: TEST_EXE.into(),
                        args: vec![
                            "serve".into(),
                            "--profile".into(),
                            "work".into(),
                            "--dynamic-toolsets".into()
                        ],
                    }
                )
            ]
        );
        assert_eq!(fx.settings("work").client.as_deref(), Some("claude-code"));
        assert!(fx.codex_config().is_none());
    }

    #[tokio::test]
    async fn claude_rerun_with_the_same_command_is_up_to_date() {
        let mut fx = Fixture::new().with_stored_key(DEFAULT_PROFILE, PROJECT);
        fx.runner.results = [
            claude::CommandOutput {
                success: true,
                ..Default::default()
            },
            exists(),
            get_output(
                TEST_EXE,
                &["serve", "--profile", "default", "--dynamic-toolsets"],
            ),
        ]
        .into();
        let mut args = args(ClientKind::ClaudeCode);
        args.yes = true;
        fx.connect(&args).await.unwrap();
        assert_eq!(fx.runner.calls.len(), 3, "{:?}", fx.runner.calls);
        assert!(fx.ui.text().contains("already runs"), "{}", fx.ui.text());
    }

    #[tokio::test]
    async fn claude_missing_cli_fails_before_questions() {
        let mut fx = Fixture::new();
        fx.runner.results = [claude::CommandOutput {
            success: false,
            stderr: "broken".into(),
            ..Default::default()
        }]
        .into();
        let err = fx.connect(&args(ClientKind::ClaudeCode)).await.unwrap_err();
        assert!(err.to_string().contains("broken"), "{err}");
        assert!(fx.ui.output.is_empty());
        assert!(fx.ui.questions.is_empty());
    }

    #[test]
    fn relative_allow_path_becomes_absolute() {
        let paths = normalize_allow_paths(&[PathBuf::from(".")]).unwrap();
        assert_eq!(paths.len(), 1);
        assert!(Path::new(&paths[0]).is_absolute(), "{paths:?}");
    }

    #[tokio::test]
    async fn invalid_input_fails_before_questions() {
        let fx = Fixture::new();
        let missing_dir = fx.dir.path().join("missing");
        let mut cases = Vec::new();
        let mut codex_project = args(ClientKind::Codex);
        codex_project.scope = Scope::Project;
        cases.push((codex_project, "--scope user"));
        let mut codex_local = args(ClientKind::Codex);
        codex_local.scope = Scope::Local;
        cases.push((codex_local, "--scope user"));
        let mut toolset = args(ClientKind::Codex);
        toolset.toolsets = vec!["Bad Set".into()];
        cases.push((toolset, "invalid toolset"));
        let mut unknown = args(ClientKind::Codex);
        unknown.toolsets = vec!["nope".into()];
        cases.push((unknown, "unknown toolset `nope`; available: apps"));
        let mut profile = args(ClientKind::Codex);
        profile.profile.profile = "--evil".into();
        cases.push((profile, "invalid profile name"));
        let mut name = args(ClientKind::Codex);
        name.name = Some("a b".into());
        cases.push((name, "invalid server name"));
        let mut long_name = args(ClientKind::Codex);
        long_name.name = Some("play-console-production".into());
        cases.push((long_name, "longer than 17"));
        let mut long_profile = args(ClientKind::ClaudeCode);
        long_profile.profile.profile = "production-account".into();
        cases.push((long_profile, "gplay-production-account` is longer than 17"));
        let mut allow_path = args(ClientKind::Codex);
        allow_path.allow_paths = vec![missing_dir];
        cases.push((allow_path, "is not an existing directory"));

        for (args, expected) in cases {
            let mut fx = Fixture::new();
            fx.answers(&[]);
            let err = fx.connect(&args).await.unwrap_err();
            assert!(format!("{err:#}").contains(expected), "{expected}: {err:#}");
            assert!(fx.ui.output.is_empty());
            assert!(fx.ui.questions.is_empty());
            assert!(fx.runner.calls.is_empty());
            assert_eq!(fx.repo.get(DEFAULT_PROFILE).unwrap(), None);
        }
    }
}
