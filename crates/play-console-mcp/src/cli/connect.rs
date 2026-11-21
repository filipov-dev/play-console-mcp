//! `play-console-mcp connect` — подключение сервера к MCP-клиенту одной командой.
//!
//! Сценарий: ключ профиля (сохранённый рабочий ключ используется как есть; иначе — путь к
//! JSON-ключу или пошаговый мастер [`crate::guide`] со страницами Google Cloud и Play
//! Console в браузере, проверка, ключ в системное хранилище) → настройки в `profiles.toml`
//! (права — только если заданы флаги доступа или `--allow-path`; на macOS повышение прав
//! одобряется Touch ID или паролем) → запись сервера в конфигурацию клиента после
//! подтверждения, без флагов доступа → в конце, один раз, предложение удалить исходный файл
//! ключа.
//!
//! `--silent` — тихий режим: ни вопросов, ни браузера, ни вывода, кроме ошибок; запись в
//! клиент — как с `--yes` (чужую запись без `--force` не заменяет).
//!
//! Ключ не проходит через агента и не попадает ни в аргументы, ни в конфигурацию клиента:
//! клиент получает только команду `play-console-mcp serve --profile <профиль> ...`.
//!
//! `--impersonate <email>` вместо ключа настраивает профиль gcloud impersonation (как
//! `auth login --impersonate`); рабочий профиль gcloud повторный `connect` оставляет как есть.
//! Профиль входа через OAuth-клиент создаётся только `auth login --oauth-client`; рабочий
//! такой профиль `connect` тоже оставляет как есть.

use std::path::PathBuf;

use anyhow::{Context, bail};
use clap::Args;
use mcp_kit::approval::{self, ApprovalStore, Presence};
use mcp_kit::{AccessLevel, ProfileAccess};
use play_console_api::ServiceAccountKey;
use play_console_api::auth::{AuthError, KeyStore, KeyringStore};
use play_console_api::spec::{find_toolset, toolsets};

use super::ProfileArg;
use crate::browser::{BrowserDecision, BrowserEnv, decide};
use crate::clients::claude::{self, CommandRunner, SystemRunner};
use crate::clients::{
    ClientKind, EXE_STEM, RegisterOptions, Registration, Scope, ServeFlags, ServerSpec, codex,
    default_server_name,
};
use crate::credentials::Credentials;
use crate::guide::{GuideOptions, PLAY_CONSOLE_USERS_URL, SERVICE_ACCOUNTS_URL};
use crate::login::{
    KeySource, forget_stored_key, offer_to_delete_key_file, read_key_file, setup_gcloud,
    store_new_key,
};
use crate::profiles::{ProfileKind, ProfileRepo, ProfileSettings, validate_profile_name};
use crate::ui::{SilentUi, TerminalUi, Ui};
use crate::verify::{ApiVerifier, KeyVerifier};

const CONNECT_HELP: &str = "\
The server reads the JSON key of a Google Cloud service account from the system keychain by \
profile name. If the profile has no working key yet, connect asks whether you already have the \
JSON key file; if not, it walks you through the setup step by step (Google Cloud project, APIs, \
service account, JSON key, Play Console invitation), opening each page in the browser, and \
finds the downloaded key. The key is checked by \
getting an access token and calling GET /v1beta1/apps:search of the Play Developer Reporting \
API, and is stored only in the keychain. If the profile already has a working key (for \
example, after `auth login`), it is reused: re-running connect only changes the settings and \
the client registration. Pass --key-file to replace the stored key.

Without a key file: --impersonate <SERVICE_ACCOUNT_EMAIL> sets up gcloud impersonation \
instead (you are signed in to gcloud and have the Service Account Token Creator role on the \
service account); no key is created or stored, the profile keeps only the service account \
address and the gcloud path. A profile signed in with your own Google account (`auth login \
--oauth-client`) is reused as well when its sign-in works.

The client config gets only the command `play-console-mcp serve --profile <profile> ...` \
without access flags; never the key or tokens. The access is a setting of the profile: \
--allow-write, --allow-destructive and --allow-path change it (without them the profile keeps \
its access, read-only for a new profile), and `play-console-mcp ui` changes it later. On \
macOS, raising the access asks for Touch ID or the macOS password; access that is not approved \
does not take effect.

By default the server is registered with --dynamic-toolsets: the agent starts with the search, \
request and toolset tools and enables the toolsets it needs, which keeps the tool list of the \
client short. --no-dynamic-toolsets lists every enabled tool at start instead. Either way the \
access of the profile limits what the enabled toolsets register.

One profile is one service account. The server name in the client is play-console for the \
default profile and gplay-<profile> for others; it may not be longer than 17 characters, so \
that tool names mcp__<server>__<tool> stay within the 64-character limit of clients.

Re-running connect with the same settings changes nothing. An entry with the same name that \
runs another server or another profile is replaced only after an explicit answer or with \
--force. --dry-run shows what would change and changes nothing.

Links open in the default browser; over SSH, without a graphical session or with --no-browser \
they are only printed.

--silent is for scripts and agents: no questions, no browser, no step-by-step setup and no \
output except errors. It implies --yes (an entry of another server is still replaced only with \
--force) and needs --key-file unless the profile already has a working key.";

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
    /// Use no key: get tokens of this service account through gcloud impersonation.
    #[arg(
        long,
        value_name = "SERVICE_ACCOUNT_EMAIL",
        conflicts_with = "key_file"
    )]
    pub impersonate: Option<String>,
    /// Path to gcloud for --impersonate [default: gcloud found in PATH].
    #[arg(long, value_name = "PATH", requires = "impersonate")]
    pub gcloud: Option<PathBuf>,
    /// Set the access of the profile to write: tools that create or modify data in Play
    /// Console.
    #[arg(long)]
    pub allow_write: bool,
    /// Set the access of the profile to destructive: also tools with irreversible or
    /// user-visible effects: deletions, committing edits, releases, prices and products,
    /// refunds (implies --allow-write).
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
    /// Set the extra directories of the profile: a directory the server may read files from
    /// and write files to, besides the working and temporary directories (saved in the
    /// profile as an absolute path and replacing its list; repeat for several directories).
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
    /// Silent mode for scripts and agents: no questions, no browser and no output except
    /// errors. Implies --yes; needs --key-file unless the profile has a working key.
    #[arg(long, conflicts_with = "dry_run")]
    pub silent: bool,
}

impl ConnectArgs {
    fn register_options(&self) -> RegisterOptions {
        RegisterOptions {
            yes: self.yes || self.silent,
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
    let (mut terminal, mut silent) = (TerminalUi, SilentUi);
    let ui: &mut dyn Ui = if args.silent {
        &mut silent
    } else {
        &mut terminal
    };
    let approvals = approval::platform_store(EXE_STEM);
    let presence = approval::platform_presence();
    let mut env = ConnectEnv {
        approval: approvals.as_deref().zip(presence.as_deref()),
        store: &KeyringStore,
        repo: &ProfileRepo::open_default()?,
        verifier: verifier.as_ref(),
        runner: &mut SystemRunner,
        ui,
        exe,
        codex_home,
        browser: decide(args.no_browser || args.silent, &BrowserEnv::current()),
        downloads: dirs::download_dir(),
    };
    connect(&mut env, &args).await
}

/// Зависимости `connect`; в тестах подменяются хранилищем в памяти и временными каталогами.
pub struct ConnectEnv<'a, V> {
    /// Одобрение прав (macOS); `None` — платформа без одобрения.
    pub approval: Option<(&'a dyn ApprovalStore, &'a dyn Presence)>,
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
    /// Папка загрузок, где мастер ищет скачанный ключ.
    pub downloads: Option<PathBuf>,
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

/// Каталоги `--allow-path`: абсолютные (сервер запускается из другого каталога),
/// существующие, без повторов. При сохранении в профиль mcp-kit разрешает в них
/// символические ссылки.
fn normalize_allow_paths(values: &[PathBuf]) -> anyhow::Result<Vec<PathBuf>> {
    let mut result: Vec<PathBuf> = Vec::new();
    for value in values {
        let absolute = std::path::absolute(value)
            .with_context(|| format!("cannot resolve --allow-path `{}`", value.display()))?;
        if !absolute.is_dir() {
            bail!(
                "--allow-path `{}` is not an existing directory",
                absolute.display()
            );
        }
        if !result.contains(&absolute) {
            result.push(absolute);
        }
    }
    Ok(result)
}

/// Права, которые просят флаги `connect`: `None` — флагов нет, права профиля не меняются.
/// Без флага уровня остаётся уровень профиля, без `--allow-path` — его каталоги.
fn requested_access(
    args: &ConnectArgs,
    allow_path: &[PathBuf],
    current: &ProfileAccess,
) -> Option<ProfileAccess> {
    let level = AccessLevel::requested_by_flags(args.allow_write, args.allow_destructive);
    if level.is_none() && allow_path.is_empty() {
        return None;
    }
    Some(ProfileAccess::new(
        level.unwrap_or(current.level),
        if allow_path.is_empty() {
            current.allow_path.clone()
        } else {
            allow_path.to_vec()
        },
    ))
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
        toolsets: normalize_toolsets(&args.toolsets)?,
        dynamic_toolsets: !args.no_dynamic_toolsets,
    };
    let allow_path = normalize_allow_paths(&args.allow_paths)?;
    let name = args
        .name
        .clone()
        .unwrap_or_else(|| default_server_name(profile));
    let spec = ServerSpec::new(&name, &env.exe, profile, &flags)?;
    let approval = env.approval;
    let mut settings = env.repo.get(profile)?.unwrap_or_default();
    match client {
        ClientKind::ClaudeCode => claude::ensure_available(env.runner)?,
        ClientKind::Codex => codex::ensure_scope(args.scope)?,
    }

    let new_key_file = if args.dry_run {
        dry_run_key(env, args, profile, &settings).await?;
        let current = settings.access();
        let access = match requested_access(args, &allow_path, &current) {
            Some(access) => format!("would get access `{}`", access.summary()),
            None => format!("would keep access `{}`", current.summary()),
        };
        env.ui.say(&format!(
            "Profile `{profile}` in {} {access}, toolsets: {}.",
            env.repo.path().display(),
            if flags.toolsets.is_empty() {
                "the default set".to_owned()
            } else {
                flags.toolsets.join(", ")
            }
        ));
        None
    } else {
        let new_key_file = profile_key(env, args, profile, &mut settings).await?;
        let gcloud = settings.kind == ProfileKind::Gcloud;
        settings.client = Some(client.name().to_owned());
        if let Some(access) = requested_access(args, &allow_path, &settings.access()) {
            change_access(env.ui, approval, profile, &mut settings, &access);
        }
        settings.toolsets = flags.toolsets.clone();
        settings.dynamic_toolsets = flags.dynamic_toolsets;
        env.repo.upsert(profile, settings)?;
        env.ui.say(&format!(
            "Profile `{profile}` saved to {}.",
            env.repo.path().display()
        ));
        if gcloud {
            forget_stored_key(env.store, env.ui, profile);
        }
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

/// Меняет права профиля. На macOS повышение сначала одобряется владельцем; отказ не
/// останавливает `connect`: профиль сохраняет прежние права.
fn change_access(
    ui: &mut dyn Ui,
    approval: Option<(&dyn ApprovalStore, &dyn Presence)>,
    profile: &str,
    settings: &mut ProfileSettings,
    access: &ProfileAccess,
) {
    let before = settings.access();
    let what = format!("{EXE_STEM} profile \"{profile}\"");
    match approval::save_access_with(approval, profile, &what, access, |access| {
        settings.set_access(access);
        Ok(())
    }) {
        Ok(saved) if saved.prompted => ui.say(&format!(
            "Access `{}` approved on this Mac.",
            saved.access.summary()
        )),
        Ok(_) => {}
        Err(err) => ui.say(&format!(
            "The access was not changed: {err}. The profile keeps `{}` access; change it later \
             with `play-console-mcp ui` (profile `{profile}`).",
            before.summary()
        )),
    }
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
        Err(AuthError::Corrupted { .. } | AuthError::OtherKind { .. }) => {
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

/// Профиль gcloud без новых флагов: проверяет его (если проверка не отключена).
async fn gcloud_profile_works<V: KeyVerifier>(
    env: &mut ConnectEnv<'_, V>,
    profile: &str,
    settings: &ProfileSettings,
) -> anyhow::Result<()> {
    let account = settings.gcloud_account(profile)?;
    let masked = play_console_api::key::mask_email(&account.service_account);
    env.ui.say(&format!(
        "Profile `{profile}` uses gcloud impersonation of {masked} ({}).",
        account.gcloud.display()
    ));
    let Some(verifier) = env.verifier else {
        env.ui.say("Keeping it (not checked: --no-verify).");
        return Ok(());
    };
    match verifier
        .check_credentials(&Credentials::Gcloud(account))
        .await
    {
        Ok(outcome) => {
            env.ui
                .say(&format!("Impersonation works: {outcome}. Keeping it."));
            Ok(())
        }
        Err(err) => bail!(
            "gcloud impersonation of profile `{profile}` does not work: {err:#}. Fix it, or \
             re-run connect with --impersonate <SERVICE_ACCOUNT_EMAIL> or --key-file <PATH>"
        ),
    }
}

/// Профиль входа через OAuth-клиент без новых флагов: проверяет сохранённый вход.
async fn oauth_profile_works<V: KeyVerifier>(
    env: &mut ConnectEnv<'_, V>,
    profile: &str,
) -> anyhow::Result<()> {
    let credential = env.store.get_user(profile).map_err(|err| {
        anyhow::anyhow!(
            "profile `{profile}` signs in with your Google account, but the sign-in is not \
             available ({err}). Sign in with `play-console-mcp auth login --profile {profile} \
             --oauth-client <client_secret.json>`, or re-run connect with --key-file <PATH> or \
             --impersonate <SERVICE_ACCOUNT_EMAIL>"
        )
    })?;
    env.ui.say(&format!(
        "Profile `{profile}` signs in with your Google account (OAuth client {}).",
        credential.client().masked_client_id()
    ));
    let Some(verifier) = env.verifier else {
        env.ui.say("Keeping it (not checked: --no-verify).");
        return Ok(());
    };
    match verifier
        .check_credentials(&Credentials::OAuth(credential))
        .await
    {
        Ok(outcome) => {
            env.ui
                .say(&format!("The Google sign-in works: {outcome}. Keeping it."));
            Ok(())
        }
        Err(err) => bail!(
            "the Google sign-in of profile `{profile}` does not work: {err:#}. Sign in again \
             with `play-console-mcp auth login --profile {profile} --oauth-client \
             <client_secret.json>`, then re-run connect"
        ),
    }
}

/// Учётные данные профиля: рабочий сохранённый ключ (или профиль gcloud) используется как
/// есть, иначе принимается новый ключ или настраивается gcloud impersonation
/// (`--impersonate`). Записывает адрес сервисного аккаунта и проект в `settings`.
/// Возвращает путь к файлу нового ключа, если ключ был прочитан из файла в этом запуске.
async fn profile_key<V: KeyVerifier>(
    env: &mut ConnectEnv<'_, V>,
    args: &ConnectArgs,
    profile: &str,
    settings: &mut ProfileSettings,
) -> anyhow::Result<Option<PathBuf>> {
    let key_file = args.key_file.as_deref();
    if let Some(email) = &args.impersonate {
        let account = setup_gcloud(env.verifier, env.ui, email, args.gcloud.as_deref()).await?;
        settings.remember_gcloud(&account);
        return Ok(None);
    }
    if key_file.is_none() && settings.kind == ProfileKind::Gcloud {
        gcloud_profile_works(env, profile, settings).await?;
        return Ok(None);
    }
    if key_file.is_none() && settings.kind == ProfileKind::Oauth {
        oauth_profile_works(env, profile).await?;
        return Ok(None);
    }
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
                     and invite it at {PLAY_CONSOLE_USERS_URL}) or --impersonate \
                     <SERVICE_ACCOUNT_EMAIL> for gcloud impersonation, or run connect in a \
                     terminal without --silent for a step-by-step setup"
                );
            }
            KeySource::Ask(GuideOptions {
                browser: env.browser,
                downloads: env.downloads.clone(),
            })
        }
    };
    let new_key = store_new_key(env.store, env.verifier, env.ui, profile, source).await?;
    settings.remember_key(&new_key.key);
    Ok(new_key.file)
}

/// `--dry-run`: что стало бы с ключом профиля. Ничего не сохраняет и ничего не спрашивает.
async fn dry_run_key<V: KeyVerifier>(
    env: &mut ConnectEnv<'_, V>,
    args: &ConnectArgs,
    profile: &str,
    settings: &ProfileSettings,
) -> anyhow::Result<()> {
    if let Some(email) = &args.impersonate {
        // Проверка только читает: токен от gcloud и запрос к API ничего не меняют.
        setup_gcloud(env.verifier, env.ui, email, args.gcloud.as_deref()).await?;
        env.ui.say(&format!(
            "Profile `{profile}` would use gcloud impersonation; nothing would be stored in the \
             system keychain."
        ));
        return Ok(());
    }
    if args.key_file.is_none() && settings.kind == ProfileKind::Gcloud {
        return gcloud_profile_works(env, profile, settings).await;
    }
    if args.key_file.is_none() && settings.kind == ProfileKind::Oauth {
        return oauth_profile_works(env, profile).await;
    }
    if let Some(path) = args.key_file.as_deref() {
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

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::Path;

    use mcp_kit::approval::testing::{FakePresence, MemoryStore as MemoryApprovals};
    use play_console_api::auth::MemoryStore;
    use serde_json::Value;

    use super::*;
    use crate::browser::SkipReason;
    use crate::clients::TEST_EXE;
    use crate::clients::claude::testing::{FakeRunner, exists, get_output};
    use crate::guide::{
        ANDROID_PUBLISHER_API_URL, PROJECTS_URL, REPORTING_API_URL, SERVICE_ACCOUNT_CREATE_URL,
    };
    use crate::profiles::DEFAULT_PROFILE;
    use crate::testing::{generated_key, generated_key_json};
    use crate::ui::SilentUi;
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
        /// Одобрение прав, как на macOS; `None` — как на Linux и Windows.
        approval: Option<(MemoryApprovals, FakePresence)>,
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
                approval: None,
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
            let approval = self
                .approval
                .as_ref()
                .map(|(store, presence)| (store as &dyn ApprovalStore, presence as &dyn Presence));
            let mut env = ConnectEnv {
                approval,
                store: &self.store,
                repo: &self.repo,
                verifier: (!self.no_verify).then_some(&self.verifier),
                runner: &mut self.runner,
                ui: &mut self.ui,
                exe: PathBuf::from(TEST_EXE),
                codex_home: self.codex_home.clone(),
                browser: self.browser,
                downloads: None,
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
            impersonate: None,
            gcloud: None,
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
            silent: false,
        }
    }

    /// Ответы мастера: ключа нет, проект и шаги 2–5 пропущены, путь к ключу, шаг 7.
    fn guide_answers(key_file: &Path) -> Vec<String> {
        let mut answers: Vec<String> = ["n", "", "", "", "", ""].map(String::from).to_vec();
        answers.push(key_file.display().to_string());
        answers.push(String::new());
        answers
    }

    /// Аргументы `serve` в TOML-записи Codex.
    /// Серверы из конфига Codex. Конфиг разбирается как TOML, а не ищется подстрокой:
    /// на Windows пути с обратной косой записываются литеральными строками.
    fn codex_servers(config: &str) -> Vec<toml::Table> {
        let table: toml::Table = toml::from_str(config).unwrap();
        table
            .get("mcp_servers")
            .and_then(|servers| servers.as_table())
            .map(|servers| {
                servers
                    .values()
                    .filter_map(|server| server.as_table().cloned())
                    .collect()
            })
            .unwrap_or_default()
    }

    /// Есть ли в конфиге Codex сервер с такими аргументами.
    fn has_args(config: &str, expected: &[&str]) -> bool {
        codex_servers(config).iter().any(|server| {
            server
                .get("args")
                .and_then(|args| args.as_array())
                .is_some_and(|args| {
                    args.iter()
                        .map(|arg| arg.as_str())
                        .eq(expected.iter().map(|arg| Some(*arg)))
                })
        })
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
        // Мастер, запись конфига — да, удалить файл — нет.
        let mut answers = guide_answers(&key_file);
        answers.extend(["y".to_owned(), "n".to_owned()]);
        let answers: Vec<&str> = answers.iter().map(String::as_str).collect();
        fx.answers(&answers);
        let builds = fx.dir.path().join("builds");
        fs::create_dir(&builds).unwrap();
        let mut args = args(ClientKind::Codex);
        args.allow_write = true;
        args.toolsets = vec!["apps".into(), " ".into(), "apps".into(), "releases".into()];
        args.allow_paths = vec![builds.clone(), builds.clone()];

        fx.connect(&args).await.unwrap();

        assert_eq!(
            fx.ui.opened,
            [
                PROJECTS_URL,
                ANDROID_PUBLISHER_API_URL,
                REPORTING_API_URL,
                SERVICE_ACCOUNT_CREATE_URL,
                SERVICE_ACCOUNTS_URL,
                PLAY_CONSOLE_USERS_URL
            ]
        );
        assert_eq!(
            fx.store.get(DEFAULT_PROFILE).unwrap(),
            generated_key(PROJECT)
        );
        let settings = fx.settings(DEFAULT_PROFILE);
        assert_eq!(settings.project_id.as_deref(), Some(PROJECT));
        assert_eq!(settings.client.as_deref(), Some("codex"));
        assert!(settings.allow_write);
        assert!(!settings.allow_destructive);
        // Каталог — в профиле, один раз, после разрешения ссылок.
        assert_eq!(settings.allow_path, [builds.canonicalize().unwrap()]);
        assert_eq!(settings.toolsets, ["apps", "releases"]);
        assert!(settings.dynamic_toolsets);

        let config = fx.codex_config().unwrap();
        assert!(config.contains("[mcp_servers.play-console]"), "{config}");
        // Права профиля в регистрацию не попадают.
        assert!(
            has_args(
                &config,
                &[
                    "serve",
                    "--profile",
                    "default",
                    "--toolsets",
                    "apps,releases",
                    "--dynamic-toolsets"
                ]
            ),
            "{config}"
        );
        assert!(!config.contains("--allow"), "{config}");
        assert_eq!(fx.ui.questions.len(), 10, "{:?}", fx.ui.questions);
        assert!(fx.ui.questions[8].contains("Write the Codex config"));
        assert!(fx.ui.questions[9].contains("Delete the key file"));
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
        assert!(has_args(
            &config,
            &["serve", "--profile", "default", "--dynamic-toolsets"]
        ));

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
        fx.answers(&["y", &key_file.display().to_string(), "y", ""]);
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
            has_args(
                &config,
                &["serve", "--profile", "work", "--dynamic-toolsets"]
            ),
            "{config}"
        );
    }

    #[tokio::test]
    async fn impersonate_sets_up_a_gcloud_profile_without_a_key() {
        let mut fx = Fixture::new().with_stored_key("work", "old-project");
        let gcloud = fx.dir.path().join("gcloud");
        fs::write(&gcloud, "").unwrap();
        let mut args = args(ClientKind::Codex);
        args.profile.profile = "work".into();
        args.impersonate = Some(crate::testing::service_account(PROJECT));
        args.gcloud = Some(gcloud.clone());
        args.yes = true;

        // --dry-run проверяет, но ничего не меняет.
        args.dry_run = true;
        fx.connect(&args).await.unwrap();
        assert!(fx.store.contains("work").unwrap());
        assert!(fx.codex_config().is_none());
        assert!(fx.ui.text().contains("would use gcloud impersonation"));

        args.dry_run = false;
        fx.connect(&args).await.unwrap();
        assert!(fx.ui.questions.is_empty(), "{:?}", fx.ui.questions);
        let saved = fx.settings("work");
        assert_eq!(saved.kind, ProfileKind::Gcloud);
        assert_eq!(saved.gcloud.as_deref(), Some(gcloud.as_path()));
        // Прежний ключ из хранилища убран: профилю gcloud он не нужен.
        assert!(!fx.store.contains("work").unwrap());
        let config = fx.codex_config().unwrap();
        assert!(
            has_args(
                &config,
                &["serve", "--profile", "work", "--dynamic-toolsets"]
            ),
            "{config}"
        );

        // Повторный запуск без флагов проверяет профиль gcloud и ничего не спрашивает.
        args.impersonate = None;
        args.gcloud = None;
        fx.ui = ScriptedUi::default();
        fx.connect(&args).await.unwrap();
        let out = fx.ui.text();
        assert!(out.contains("uses gcloud impersonation"), "{out}");
        assert!(out.contains("Impersonation works"), "{out}");
        assert!(out.contains("already runs"), "{out}");
        assert_eq!(fx.settings("work").kind, ProfileKind::Gcloud);

        // Неработающий профиль gcloud — ошибка с подсказкой, а не мастер ключа.
        fx.verifier.valid_project = "other-project".into();
        let err = fx.connect(&args).await.unwrap_err().to_string();
        assert!(err.contains("does not work"), "{err}");
        assert!(err.contains("--impersonate"), "{err}");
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
            has_args(&config, &["serve", "--profile", "default"]),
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
    async fn access_flags_change_the_profile_not_the_registration() {
        let cases = [(false, false), (true, false), (false, true), (true, true)];
        for (write, destructive) in cases {
            let mut fx = Fixture::new().with_stored_key(DEFAULT_PROFILE, PROJECT);
            let mut args = args(ClientKind::Codex);
            args.allow_write = write;
            args.allow_destructive = destructive;
            args.yes = true;
            fx.connect(&args).await.unwrap();

            let settings = fx.settings(DEFAULT_PROFILE);
            assert_eq!(settings.allow_write, write || destructive);
            assert_eq!(settings.allow_destructive, destructive);

            let config = fx.codex_config().unwrap();
            assert!(
                has_args(
                    &config,
                    &["serve", "--profile", "default", "--dynamic-toolsets"]
                ),
                "{config}"
            );
        }

        // Без флагов права профиля не меняются, --allow-path заменяет только каталоги.
        let mut fx = Fixture::new().with_stored_key(DEFAULT_PROFILE, PROJECT);
        let mut settings = fx.settings(DEFAULT_PROFILE);
        settings.allow_write = true;
        fx.repo.upsert(DEFAULT_PROFILE, settings).unwrap();
        let mut args = args(ClientKind::Codex);
        args.yes = true;
        fx.connect(&args).await.unwrap();
        assert!(fx.settings(DEFAULT_PROFILE).allow_write);
        let files = fx.dir.path().join("files");
        fs::create_dir(&files).unwrap();
        args.allow_paths = vec![files.clone()];
        fx.connect(&args).await.unwrap();
        let settings = fx.settings(DEFAULT_PROFILE);
        assert!(settings.allow_write && !settings.allow_destructive);
        assert_eq!(settings.allow_path, [files.canonicalize().unwrap()]);
    }

    #[tokio::test]
    async fn raising_access_needs_approval_on_macos() {
        let mut fx = Fixture::new().with_stored_key(DEFAULT_PROFILE, PROJECT);
        fx.approval = Some((MemoryApprovals::default(), FakePresence::new(false)));
        let mut args = args(ClientKind::Codex);
        args.allow_destructive = true;
        args.yes = true;
        fx.connect(&args).await.unwrap();
        // Отказ: права прежние, но профиль и регистрация сохранены.
        let settings = fx.settings(DEFAULT_PROFILE);
        assert!(!settings.allow_write && !settings.allow_destructive);
        let text = fx.ui.text();
        assert!(text.contains("The access was not changed"), "{text}");
        assert!(
            text.contains("`play-console-mcp ui` (profile `default`)"),
            "{text}"
        );
        assert!(fx.codex_config().is_some());

        fx.approval = Some((MemoryApprovals::default(), FakePresence::new(true)));
        fx.ui = ScriptedUi::default();
        fx.connect(&args).await.unwrap();
        let settings = fx.settings(DEFAULT_PROFILE);
        assert!(settings.allow_destructive);
        let (approvals, presence) = fx.approval.as_ref().unwrap();
        assert_eq!(presence.asked.get(), 1);
        assert_eq!(
            approvals.load(DEFAULT_PROFILE).unwrap().unwrap().level,
            AccessLevel::Destructive
        );
        assert!(
            fx.ui.text().contains("approved on this Mac"),
            "{}",
            fx.ui.text()
        );
    }

    #[tokio::test]
    async fn ssh_session_only_prints_the_links() {
        let mut fx = Fixture::new();
        fx.browser = BrowserDecision::Skip(SkipReason::Ssh);
        let (key_file, _) = fx.key_file("service-account.json", PROJECT);
        let mut answers = guide_answers(&key_file);
        answers.push("n".to_owned());
        let answers: Vec<&str> = answers.iter().map(String::as_str).collect();
        fx.answers(&answers);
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
        let mut answers = guide_answers(&key_file);
        answers.push("n".to_owned());
        let answers: Vec<&str> = answers.iter().map(String::as_str).collect();
        fx.answers(&answers);
        fx.ui.open_fails = true;
        let mut args = args(ClientKind::Codex);
        args.yes = true;
        fx.connect(&args).await.unwrap();
        let text = fx.ui.text();
        assert!(text.contains("Could not open a browser"), "{text}");
        assert!(fx.store.contains(DEFAULT_PROFILE).unwrap());
    }

    #[tokio::test]
    async fn silent_mode_asks_nothing_and_writes_the_config() {
        // Без рабочего ключа — ошибка с подсказкой, ничего не записано.
        let mut fx = Fixture::new();
        let mut silent = args(ClientKind::Codex);
        silent.silent = true;
        let mut ui = SilentUi;
        let err = {
            let mut env = ConnectEnv {
                store: &fx.store,
                repo: &fx.repo,
                verifier: Some(&fx.verifier),
                runner: &mut fx.runner,
                ui: &mut ui,
                exe: PathBuf::from(TEST_EXE),
                codex_home: fx.codex_home.clone(),
                browser: BrowserDecision::Skip(SkipReason::Flag),
                downloads: None,
                approval: None,
            };
            connect(&mut env, &silent).await.unwrap_err().to_string()
        };
        assert!(err.contains("--key-file"), "{err}");
        assert!(err.contains("without --silent"), "{err}");
        assert!(fx.codex_config().is_none());

        // С ключом из файла: конфиг записан без вопросов (как с --yes), файл не тронут.
        let (key_file, _) = fx.key_file("service-account.json", PROJECT);
        let silent = with_key_file(silent, &key_file);
        assert!(silent.register_options().yes);
        let mut env = ConnectEnv {
            store: &fx.store,
            repo: &fx.repo,
            verifier: Some(&fx.verifier),
            runner: &mut fx.runner,
            ui: &mut ui,
            exe: PathBuf::from(TEST_EXE),
            codex_home: fx.codex_home.clone(),
            browser: BrowserDecision::Skip(SkipReason::Flag),
            downloads: None,
            approval: None,
        };
        connect(&mut env, &silent).await.unwrap();
        assert!(
            fx.codex_config()
                .unwrap()
                .contains("[mcp_servers.play-console]")
        );
        assert!(fx.store.contains(DEFAULT_PROFILE).unwrap());
        assert!(key_file.exists());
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
            codex_servers(&config)
                .iter()
                .any(|server| server.get("command").and_then(|c| c.as_str()) == Some(TEST_EXE)),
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
        assert!(text.contains("would get access `write`"), "{text}");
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
