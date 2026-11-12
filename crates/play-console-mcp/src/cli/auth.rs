//! `play-console-mcp auth` — ключи сервисных аккаунтов и настройки профилей.
//!
//! JSON-ключ принимается только из файла (`--key-file` или ответом на вопрос) или из stdin
//! (`--key-stdin`), не содержимым в аргументе или переменной окружения. Он проверяется
//! (тип, поля, хост `token_uri`, приватный ключ RSA), по умолчанию — пробным получением
//! токена и запросом `GET /v1beta1/apps:search`, и сохраняется только в системном хранилище
//! (общая с `connect` часть — в [`crate::login`]). Команды, которая выводит ключ или токен,
//! нет и быть не должно.
//!
//! При любой ошибке `auth login` ничего не сохраняет: ключ записывается после проверки, а
//! если затем не удалось записать файл профилей, прежний ключ возвращается на место.
//!
//! Без `--key-file` и `--key-stdin` в терминале `auth login` спрашивает, есть ли уже файл
//! ключа, и если нет — проводит по шагам мастера ([`crate::guide`]), открывая каждую
//! страницу в браузере. `--silent` — тихий режим для скриптов и агентов: ни вопросов, ни
//! браузера, ни вывода, кроме ошибок; ключ — только из `--key-file` или `--key-stdin`.
//!
//! После сохранения `auth login` в терминале предлагает удалить исходный файл (по
//! умолчанию — нет). Без терминала (CI, скрипты, `--silent`) вопроса нет и файл не трогается.
//!
//! `auth login --impersonate <email>` создаёт профиль gcloud impersonation: ключа нет, в
//! хранилище ничего, в `profiles.toml` — адрес сервисного аккаунта и путь к gcloud; ключ,
//! оставшийся от прежнего способа входа, удаляется из хранилища.
//!
//! `auth login --oauth-client <client_secret.json>` — вход под своим Google-аккаунтом через
//! OAuth-клиент пользователя ([`crate::oauth_login`]): OAuth-клиент, refresh token и выданные
//! области — в хранилище, в `profiles.toml` — только `type = "oauth"` и проект клиента.
//! `auth logout --forget` такого профиля ещё и отзывает refresh token в Google.

use std::path::PathBuf;

use anyhow::bail;
use clap::{Args, Subcommand};
use play_console_api::auth::{AuthError, KEYRING_SERVICE, KeyStore, KeyringStore};
use play_console_api::key::mask_email;
use serde_json::json;

pub use super::ProfileArg;
use crate::browser::{BrowserEnv, decide};
use crate::credentials::{Credentials, TokenEndpoints};
use crate::guide::GuideOptions;
use crate::login::{
    KeySource, forget_stored_key, offer_to_delete_key_file, restore_stored, setup_gcloud,
    store_new_key,
};
use crate::oauth_login::{OAuthLoginOptions, SIGN_IN_TIMEOUT, short_scopes, sign_in};
use crate::profiles::{
    ProfileKind, ProfileRepo, validate_bucket, validate_package, validate_profile_name,
};
use crate::ui::{SilentUi, TerminalUi, Ui};
use crate::verify::{ApiVerifier, KeyVerifier, check_request};

#[derive(Debug, Subcommand)]
pub enum AuthCommand {
    /// Store the JSON key of a Google Cloud service account for a profile.
    ///
    /// The key is read from the file given with --key-file or from stdin with --key-stdin.
    /// Without them, in a terminal, login asks whether you already have a key file; if not,
    /// it walks you through the setup step by step (Google Cloud project, APIs, service
    /// account, JSON key, Play Console invitation), opening each page in the browser, finds
    /// the downloaded key and checks it, offering to check again while the Play Console
    /// permissions apply. --silent asks nothing, opens nothing and prints only errors. The
    /// key is validated (type service_account, client_email, RSA private key,
    /// token_uri on oauth2.googleapis.com), checked by getting an access token and calling
    /// GET /v1beta1/apps:search of the Play Developer Reporting API unless --no-verify, and
    /// saved in the system keychain. The key itself is never written to profiles.toml or
    /// printed. Replaces the stored key of the profile if there is one. If anything fails,
    /// nothing is stored.
    ///
    /// Without a key: --impersonate <EMAIL> makes a gcloud profile. You sign in to the Google
    /// Cloud CLI with your own account (`gcloud auth login`), your account has the Service
    /// Account Token Creator role on the service account, and the server gets short-lived
    /// tokens with `gcloud auth print-access-token --impersonate-service-account`. Only the
    /// service account address and the gcloud path are saved in profiles.toml; nothing goes
    /// to the keychain.
    ///
    /// With your own Google account: --oauth-client <client_secret.json> signs in through
    /// your OAuth client of type Desktop app. The browser opens the Google consent page
    /// (PKCE, redirect to a loopback address on this machine); without a graphical session
    /// or over SSH the link is printed and you paste the address the browser ends on. The
    /// OAuth client, the refresh token and the granted scopes are saved in the system
    /// keychain. Scopes are fixed at sign-in: add others with --oauth-scope.
    Login(LoginArgs),
    /// Show the profile, its service account (masked), project and whether the key is
    /// stored; with --check also get an access token and call GET /v1beta1/apps:search.
    ///
    /// The key and the access token are never printed. Exits with an error if the key is
    /// missing or the check fails.
    Status(StatusArgs),
    /// Remove the stored service account key or Google sign-in of the profile from the
    /// system keychain.
    ///
    /// With --forget, the Google sign-in of an OAuth profile is also revoked at Google.
    Logout(LogoutArgs),
}

#[derive(Debug, Clone, Args)]
pub struct LoginArgs {
    #[command(flatten)]
    pub profile: ProfileArg,
    /// Path to the JSON key file of the service account (Google Cloud console > IAM & Admin >
    /// Service accounts > Keys > Add key > JSON).
    #[arg(long, value_name = "PATH", conflicts_with = "key_stdin")]
    pub key_file: Option<PathBuf>,
    /// Read the JSON key from stdin, for example from a password manager CLI.
    #[arg(long)]
    pub key_stdin: bool,
    /// Use no key: get tokens of this service account through gcloud impersonation
    /// (needs `gcloud auth login` and the Service Account Token Creator role).
    #[arg(
        long,
        value_name = "SERVICE_ACCOUNT_EMAIL",
        conflicts_with_all = ["key_file", "key_stdin"]
    )]
    pub impersonate: Option<String>,
    /// Path to gcloud for --impersonate [default: gcloud found in PATH].
    #[arg(long, value_name = "PATH", requires = "impersonate")]
    pub gcloud: Option<PathBuf>,
    /// Sign in with your own Google account through your OAuth client of type Desktop app:
    /// path to its JSON (client_secret_....json, Google Cloud console > APIs & Services >
    /// Credentials). The file can be deleted afterwards.
    #[arg(
        long,
        value_name = "PATH",
        conflicts_with_all = ["key_file", "key_stdin", "impersonate"]
    )]
    pub oauth_client: Option<PathBuf>,
    /// Extra scope to request with --oauth-client besides the scopes of the server (repeat),
    /// for example https://www.googleapis.com/auth/cloud-platform.
    #[arg(long = "oauth-scope", value_name = "SCOPE", requires = "oauth_client")]
    pub oauth_scopes: Vec<String>,
    /// Default package name for the tools (repeat or separate with commas). Replaces the
    /// packages saved in the profile.
    #[arg(long = "package", value_name = "NAME", value_delimiter = ',')]
    pub packages: Vec<String>,
    /// Cloud Storage bucket with the Play Console reports (pubsite_prod_rev_...), shown in
    /// Play Console under Download reports > Copy Cloud Storage URI.
    #[arg(long, value_name = "BUCKET")]
    pub reports_bucket: Option<String>,
    /// Store the key without getting a token and calling the API.
    #[arg(long)]
    pub no_verify: bool,
    /// Do not open links in a browser during the step-by-step setup; only print them.
    #[arg(long)]
    pub no_browser: bool,
    /// Silent mode for scripts and agents: no questions, no browser, no step-by-step setup
    /// and no output except errors. Needs --key-file or --key-stdin.
    #[arg(long)]
    pub silent: bool,
}

#[derive(Debug, Clone, Args)]
pub struct StatusArgs {
    #[command(flatten)]
    pub profile: ProfileArg,
    /// Also get an access token and call GET /v1beta1/apps:search of the Play Developer
    /// Reporting API.
    #[arg(long)]
    pub check: bool,
    /// Print the status as a JSON object.
    #[arg(long)]
    pub json: bool,
}

#[derive(Debug, Clone, Args)]
pub struct LogoutArgs {
    #[command(flatten)]
    pub profile: ProfileArg,
    /// Also remove the profile settings from profiles.toml; for a Google sign-in
    /// (--oauth-client) also revoke it at Google.
    #[arg(long)]
    pub forget: bool,
}

pub async fn run(command: AuthCommand) -> anyhow::Result<()> {
    let store = KeyringStore;
    let repo = ProfileRepo::open_default()?;
    let mut ui = TerminalUi;
    match command {
        AuthCommand::Login(args) => {
            let verifier = (!args.no_verify).then(ApiVerifier::new).transpose()?;
            // Без постоянной блокировки stdin: вопросы `Ui` читают его же.
            let mut stdin = std::io::stdin();
            let source = if args.key_stdin {
                KeySource::Reader(&mut stdin)
            } else {
                match &args.key_file {
                    Some(path) => KeySource::File(path),
                    None => KeySource::Ask(GuideOptions::current(decide(
                        args.no_browser,
                        &BrowserEnv::current(),
                    ))),
                }
            };
            let mut silent = SilentUi;
            let ui: &mut dyn Ui = if args.silent { &mut silent } else { &mut ui };
            login(&store, &repo, verifier.as_ref(), ui, &args, source).await
        }
        AuthCommand::Status(args) => {
            let verifier = args.check.then(ApiVerifier::new).transpose()?;
            status(&store, &repo, verifier.as_ref(), &mut ui, &args).await
        }
        AuthCommand::Logout(args) => {
            logout(&store, &repo, &mut ui, &args.profile.profile, args.forget).await
        }
    }
}

pub async fn login<V: KeyVerifier>(
    store: &dyn KeyStore,
    repo: &ProfileRepo,
    verifier: Option<&V>,
    ui: &mut dyn Ui,
    args: &LoginArgs,
    source: KeySource<'_>,
) -> anyhow::Result<()> {
    login_with(
        store,
        repo,
        verifier,
        ui,
        args,
        source,
        &TokenEndpoints::default(),
    )
    .await
}

/// [`login`] с подменёнными адресами Google (тесты входа через OAuth-клиент).
pub async fn login_with<V: KeyVerifier>(
    store: &dyn KeyStore,
    repo: &ProfileRepo,
    verifier: Option<&V>,
    ui: &mut dyn Ui,
    args: &LoginArgs,
    source: KeySource<'_>,
    endpoints: &TokenEndpoints,
) -> anyhow::Result<()> {
    let profile = args.profile.profile.as_str();
    validate_profile_name(profile)?;
    // Всё, что можно проверить без ключа, — до чтения ключа: ошибка не должна стоить
    // лишнего вопроса или запроса.
    let mut settings = repo.get(profile)?.unwrap_or_default();
    let packages = args
        .packages
        .iter()
        .filter(|p| !p.trim().is_empty())
        .map(|p| validate_package(p))
        .collect::<anyhow::Result<Vec<_>>>()?;
    let reports_bucket = args
        .reports_bucket
        .as_deref()
        .map(validate_bucket)
        .transpose()?;

    if !packages.is_empty() {
        settings.packages = packages;
    }
    if reports_bucket.is_some() {
        settings.reports_bucket = reports_bucket;
    }

    if let Some(email) = &args.impersonate {
        let account = setup_gcloud(verifier, ui, email, args.gcloud.as_deref()).await?;
        settings.remember_gcloud(&account);
        repo.upsert(profile, settings)?;
        ui.say(&format!(
            "Profile `{profile}` saved to {} (gcloud impersonation, no key).",
            repo.path().display()
        ));
        // Только после записи профиля: иначе профиль ключа остался бы без ключа.
        forget_stored_key(store, ui, profile);
        return Ok(());
    }

    if let Some(client_file) = &args.oauth_client {
        if args.silent {
            bail!("--oauth-client needs a terminal and a browser; it does not work with --silent");
        }
        let options = OAuthLoginOptions {
            client_file,
            extra_scopes: &args.oauth_scopes,
            browser: decide(args.no_browser, &BrowserEnv::current()),
            endpoints: endpoints.clone(),
            timeout: SIGN_IN_TIMEOUT,
        };
        let grant = sign_in(ui, &options).await?;
        let credential = grant.credential;
        match verifier {
            Some(verifier) => {
                let outcome = verifier
                    .check_credentials(&Credentials::OAuth(credential.clone()))
                    .await
                    .map_err(|err| {
                        anyhow::anyhow!(
                            "{err:#} Nothing was saved. Re-run with --no-verify to save the \
                             sign-in without verification."
                        )
                    })?;
                ui.say(&format!("Sign-in works: {outcome}."));
            }
            None => ui.say("Skipping the check (--no-verify)."),
        }
        let previous = store.get_credential(profile).ok();
        store.set_user(profile, &credential)?;
        settings.remember_oauth(&credential);
        if let Err(err) = repo.upsert(profile, settings) {
            if let Err(restore) = restore_stored(store, profile, previous.as_ref()) {
                return Err(err.context(format!(
                    "the profile was not saved, and the keychain could not be restored \
                     ({restore})"
                )));
            }
            return Err(err.context("the profile was not saved; the keychain was left unchanged"));
        }
        ui.say(&format!(
            "Google sign-in {} in the system keychain (service `{KEYRING_SERVICE}`, account \
             `{profile}`); profile `{profile}` saved to {}.",
            if previous.is_some() {
                "replaced"
            } else {
                "saved"
            },
            repo.path().display()
        ));
        ui.say(&format!(
            "The OAuth client is saved with the sign-in: {} is no longer needed by \
             play-console-mcp.",
            client_file.display()
        ));
        return Ok(());
    }

    let previous = store.get_credential(profile).ok();
    let new_key = store_new_key(store, verifier, ui, profile, source).await?;
    settings.remember_key(&new_key.key);
    if let Err(err) = repo.upsert(profile, settings) {
        // Профиль не записан — возвращаем хранилище в прежнее состояние.
        if let Err(restore) = restore_stored(store, profile, previous.as_ref()) {
            return Err(err.context(format!(
                "the profile was not saved, and the keychain could not be restored ({restore})"
            )));
        }
        return Err(err.context("the profile was not saved; the keychain was left unchanged"));
    }
    ui.say(&format!(
        "Profile `{profile}` saved to {}.",
        repo.path().display()
    ));

    if let Some(file) = &new_key.file {
        offer_to_delete_key_file(ui, file);
    }
    Ok(())
}

fn yes_no(value: bool) -> &'static str {
    if value { "yes" } else { "no" }
}

pub async fn status<V: KeyVerifier>(
    store: &dyn KeyStore,
    repo: &ProfileRepo,
    verifier: Option<&V>,
    ui: &mut dyn Ui,
    args: &StatusArgs,
) -> anyhow::Result<()> {
    let profile = args.profile.profile.as_str();
    validate_profile_name(profile)?;
    let saved = repo.get(profile)?;
    let settings = saved.clone().unwrap_or_default();
    // Что мешает работе профиля; при непустом списке команда завершается ошибкой.
    let mut problems: Vec<String> = Vec::new();

    let kind = settings.kind;
    let (credentials, key_state) = match kind {
        ProfileKind::ServiceAccount => match store.get(profile) {
            Ok(key) => (
                Some(Credentials::ServiceAccount(key)),
                format!(
                    "stored in the system keychain (service `{KEYRING_SERVICE}`, account \
                     `{profile}`)"
                ),
            ),
            Err(AuthError::NotFound { .. }) => {
                problems.push("no service account key in the keychain".into());
                (None, "not found in the system keychain".to_owned())
            }
            Err(err @ AuthError::Corrupted { .. }) => {
                problems.push(err.to_string());
                (
                    None,
                    "the stored value is not a valid service account key".to_owned(),
                )
            }
            Err(err) => {
                problems.push("the system keychain is not available".into());
                (None, format!("unavailable ({err})"))
            }
        },
        ProfileKind::Oauth => match store.get_user(profile) {
            Ok(credential) => {
                let missing = credential.missing_scopes(play_console_api::oauth::SCOPES);
                if !missing.is_empty() {
                    problems.push(format!(
                        "the Google sign-in does not include the scopes the server needs ({})",
                        missing.join(", ")
                    ));
                }
                (
                    Some(Credentials::OAuth(credential)),
                    format!(
                        "Google sign-in stored in the system keychain (service \
                         `{KEYRING_SERVICE}`, account `{profile}`)"
                    ),
                )
            }
            Err(AuthError::NotFound { .. }) => {
                problems.push("no Google sign-in in the keychain".into());
                (None, "not found in the system keychain".to_owned())
            }
            Err(err @ (AuthError::Corrupted { .. } | AuthError::OtherKind { .. })) => {
                problems.push(err.to_string());
                (None, "the stored value is not a Google sign-in".to_owned())
            }
            Err(err) => {
                problems.push("the system keychain is not available".into());
                (None, format!("unavailable ({err})"))
            }
        },
        // У профиля gcloud в хранилище ничего нет: к нему не обращаемся.
        ProfileKind::Gcloud => match settings.gcloud_account(profile) {
            Ok(account) => {
                let state = format!(
                    "none needed: gcloud impersonation with {}",
                    account.gcloud.display()
                );
                if account.gcloud.is_absolute() && !account.gcloud.is_file() {
                    problems.push(format!("gcloud not found at {}", account.gcloud.display()));
                }
                (Some(Credentials::Gcloud(account)), state)
            }
            Err(err) => {
                problems.push(format!("{err:#}"));
                (
                    None,
                    "gcloud impersonation without a service account".to_owned(),
                )
            }
        },
    };
    // Адрес и проект — из учётных данных; без них — из профиля.
    let oauth = match &credentials {
        Some(Credentials::OAuth(credential)) => Some(credential),
        _ => None,
    };
    let email = match &credentials {
        Some(Credentials::OAuth(_)) => None,
        Some(credentials) => Some(credentials.masked_account()),
        None => settings.client_email.as_deref().map(mask_email),
    };
    let project = credentials
        .as_ref()
        .and_then(Credentials::project)
        .or_else(|| settings.project_id.clone());

    let (check_state, check_detail) = match (&credentials, verifier) {
        (None, _) => ("skipped", "the credentials are not available".to_owned()),
        (Some(_), None) => ("not_checked", "pass --check to call the API".to_owned()),
        (Some(credentials), Some(verifier)) => {
            match verifier.check_credentials(credentials).await {
                Ok(outcome) => ("ok", outcome.to_string()),
                Err(err) => {
                    problems.push(format!("{} failed", check_request()));
                    ("failed", format!("{err:#}"))
                }
            }
        }
    };

    if args.json {
        let value = json!({
            "profile": profile,
            "type": kind.name(),
            "ready": problems.is_empty(),
            "service_account": email,
            "project_id": project,
            "key": key_state,
            "key_stored": matches!(credentials, Some(Credentials::ServiceAccount(_))),
            "oauth_client": oauth.map(|c| c.client().masked_client_id()),
            "oauth_scopes": oauth.map(|c| c.scopes().to_vec()),
            "check": {"status": check_state, "detail": check_detail},
            "packages": settings.packages,
            "reports_bucket": settings.reports_bucket,
            "allow_write": settings.writes_allowed(),
            "allow_destructive": settings.allow_destructive,
            "toolsets": settings.toolsets,
            "profiles_file": repo.path().display().to_string(),
            "problems": problems,
        });
        ui.say(&serde_json::to_string_pretty(&value)?);
    } else {
        ui.say(&format!("Profile:         {profile}"));
        ui.say(&format!("Sign-in:         {}", kind.describe()));
        match oauth {
            Some(credential) => {
                ui.say(&format!(
                    "Account:         your Google account (OAuth client {})",
                    credential.client().masked_client_id()
                ));
                ui.say(&format!(
                    "Scopes:          {}",
                    short_scopes(credential.scopes())
                ));
            }
            None => ui.say(&format!(
                "Service account: {}",
                email.as_deref().unwrap_or("-")
            )),
        }
        ui.say(&format!(
            "Project:         {}",
            project.as_deref().unwrap_or("-")
        ));
        ui.say(&format!("Key:             {key_state}"));
        let check = match check_state {
            "ok" => format!("ok, {check_detail}"),
            "failed" => format!("failed: {check_detail}"),
            "not_checked" => format!("not checked ({check_detail})"),
            _ => format!("skipped: {check_detail}"),
        };
        ui.say(&format!("Check:           {check}"));
        let packages = if settings.packages.is_empty() {
            "-".to_owned()
        } else {
            settings.packages.join(", ")
        };
        ui.say(&format!("Packages:        {packages}"));
        ui.say(&format!(
            "Reports bucket:  {}",
            settings.reports_bucket.as_deref().unwrap_or("-")
        ));
        if saved.is_some() {
            // Действующий уровень, как у `serve`: удаление подразумевает запись.
            ui.say(&format!(
                "Write:           {}",
                yes_no(settings.writes_allowed())
            ));
            ui.say(&format!(
                "Delete:          {}",
                yes_no(settings.allow_destructive)
            ));
            let toolsets = if settings.toolsets.is_empty() {
                "default".to_owned()
            } else {
                settings.toolsets.join(",")
            };
            ui.say(&format!("Toolsets:        {toolsets}"));
        } else {
            ui.say("Settings:        none (read-only defaults)");
        }
        ui.say(&format!("Profiles:        {}", repo.path().display()));
    }

    if !problems.is_empty() {
        let fix = match kind {
            ProfileKind::ServiceAccount => "--key-file <service-account.json>",
            ProfileKind::Gcloud => "--impersonate <SERVICE_ACCOUNT_EMAIL>",
            ProfileKind::Oauth => "--oauth-client <client_secret.json>",
        };
        bail!(
            "profile `{profile}` is not ready: {}. Fix it with `play-console-mcp auth login \
             --profile {profile} {fix}`",
            problems.join("; ")
        );
    }
    Ok(())
}

pub async fn logout(
    store: &dyn KeyStore,
    repo: &ProfileRepo,
    ui: &mut dyn Ui,
    profile: &str,
    forget: bool,
) -> anyhow::Result<()> {
    logout_with(store, repo, ui, profile, forget, &TokenEndpoints::default()).await
}

/// [`logout`] с подменёнными адресами Google (тесты).
pub async fn logout_with(
    store: &dyn KeyStore,
    repo: &ProfileRepo,
    ui: &mut dyn Ui,
    profile: &str,
    forget: bool,
    endpoints: &TokenEndpoints,
) -> anyhow::Result<()> {
    validate_profile_name(profile)?;
    let kind = repo.get(profile)?.unwrap_or_default().kind;
    if kind == ProfileKind::Oauth {
        return logout_oauth(store, repo, ui, profile, forget, endpoints).await;
    }
    match store.delete(profile) {
        // Ключ, оставшийся от прежнего способа входа, тоже удаляется.
        Ok(()) if kind == ProfileKind::Gcloud => ui.say(&format!(
            "Removed a leftover service account key of profile `{profile}` from the system \
             keychain."
        )),
        Err(AuthError::NotFound { .. }) if kind == ProfileKind::Gcloud => ui.say(&format!(
            "Profile `{profile}` uses gcloud impersonation: nothing is stored in the system \
             keychain. Remove the profile with --forget, or sign out of gcloud (`gcloud auth \
             revoke`)."
        )),
        Ok(()) => ui.say(&format!(
            "Service account key of profile `{profile}` removed from the system keychain. If \
             the key is no longer needed anywhere, also delete it in Google Cloud (IAM & Admin \
             > Service accounts > Keys)."
        )),
        Err(AuthError::NotFound { .. }) => {
            ui.say(&format!(
                "No service account key stored for profile `{profile}`."
            ));
        }
        Err(err) => return Err(err.into()),
    }
    forget_settings(repo, ui, profile, forget)
}

/// Выход из профиля Google-аккаунта: запись удаляется из хранилища, а с `--forget` вход
/// ещё и отзывается в Google. Без `--forget` не отзываем: отзыв снимает доступ OAuth-клиента
/// к аккаунту целиком, в том числе у других профилей с тем же клиентом и аккаунтом.
async fn logout_oauth(
    store: &dyn KeyStore,
    repo: &ProfileRepo,
    ui: &mut dyn Ui,
    profile: &str,
    forget: bool,
    endpoints: &TokenEndpoints,
) -> anyhow::Result<()> {
    let stored = match store.get_user(profile) {
        Ok(credential) => Some(credential),
        Err(AuthError::NotFound { .. }) => None,
        Err(AuthError::Corrupted { .. } | AuthError::OtherKind { .. }) => None,
        Err(err) => return Err(err.into()),
    };
    if forget && let Some(credential) = &stored {
        let revoked = match endpoints.oauth() {
            Ok(endpoints) => play_console_api::user_oauth::revoke(credential, &endpoints).await,
            Err(err) => Err(err),
        };
        match revoked {
            Ok(()) => ui.say(&format!(
                "Google sign-in of profile `{profile}` revoked: the OAuth client no longer has \
                 access to your Google account (other profiles signed in with the same client \
                 and account need to sign in again)."
            )),
            Err(err) => ui.say(&format!("Warning: {err}")),
        }
    }
    match store.delete(profile) {
        Ok(()) if forget => ui.say(&format!(
            "Google sign-in of profile `{profile}` removed from the system keychain."
        )),
        Ok(()) => ui.say(&format!(
            "Google sign-in of profile `{profile}` removed from the system keychain. The OAuth \
             client keeps access to your Google account until you remove it at \
             https://myaccount.google.com/connections or run `auth logout --forget`."
        )),
        Err(AuthError::NotFound { .. }) => ui.say(&format!(
            "No Google sign-in stored for profile `{profile}`."
        )),
        Err(err) => return Err(err.into()),
    }
    forget_settings(repo, ui, profile, forget)
}

/// `--forget`: удаляет настройки профиля из `profiles.toml`.
fn forget_settings(
    repo: &ProfileRepo,
    ui: &mut dyn Ui,
    profile: &str,
    forget: bool,
) -> anyhow::Result<()> {
    if forget {
        if repo.remove(profile)? {
            ui.say(&format!(
                "Profile `{profile}` removed from {}.",
                repo.path().display()
            ));
        } else {
            ui.say(&format!("Profile `{profile}` has no saved settings."));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::fs;

    use play_console_api::auth::MemoryStore;
    use serde_json::{Value, json};
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use super::*;
    use crate::browser::{BrowserDecision, SkipReason};
    use crate::profiles::DEFAULT_PROFILE;
    use crate::testing::{generated_key, generated_key_json, service_account};
    use crate::ui::testing::ScriptedUi;
    use crate::verify::CHECK_PATH;
    use crate::verify::testing::FakeVerifier;

    fn verifier() -> FakeVerifier {
        FakeVerifier {
            valid_project: "test-project".into(),
        }
    }

    fn args(profile: &str) -> LoginArgs {
        LoginArgs {
            profile: ProfileArg {
                profile: profile.into(),
            },
            key_file: None,
            key_stdin: false,
            impersonate: None,
            gcloud: None,
            oauth_client: None,
            oauth_scopes: Vec::new(),
            packages: Vec::new(),
            reports_bucket: None,
            no_verify: false,
            no_browser: false,
            silent: false,
        }
    }

    /// Ключ не задан: спросить в терминале (без браузера и папки загрузок).
    fn ask<'a>() -> KeySource<'a> {
        KeySource::Ask(GuideOptions {
            browser: BrowserDecision::Skip(SkipReason::Flag),
            downloads: None,
        })
    }

    fn status_args(profile: &str, check: bool, json: bool) -> StatusArgs {
        StatusArgs {
            profile: ProfileArg {
                profile: profile.into(),
            },
            check,
            json,
        }
    }

    struct Setup {
        dir: tempfile::TempDir,
        repo: ProfileRepo,
        store: MemoryStore,
    }

    impl Setup {
        /// Файл ключа `name` с ключом проекта `project`; возвращает путь и текст.
        fn key_file(&self, name: &str, project: &str) -> (PathBuf, String) {
            let text = generated_key_json(project);
            let path = self.dir.path().join(name);
            fs::write(&path, &text).unwrap();
            (path, text)
        }
    }

    fn setup() -> Setup {
        let dir = tempfile::tempdir().unwrap();
        let repo = ProfileRepo::in_dir(dir.path().join("config"));
        Setup {
            dir,
            repo,
            store: MemoryStore::new(),
        }
    }

    fn pem_line(text: &str) -> String {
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
    async fn login_status_logout_with_flags() {
        let s = setup();
        let mut ui = ScriptedUi::default();
        let err = status(
            &s.store,
            &s.repo,
            Some(&verifier()),
            &mut ui,
            &status_args("ci", true, false),
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("not ready"), "{err}");
        assert!(
            ui.text().contains("Key:             not found"),
            "{}",
            ui.text()
        );

        let (key_file, text) = s.key_file("sa.json", "test-project");
        let login_args = LoginArgs {
            key_file: Some(key_file.clone()),
            packages: vec!["com.example.app".into(), "com.example.other".into()],
            reports_bucket: Some("gs://pubsite_prod_rev_0123456789".into()),
            ..args("ci")
        };
        let mut ui = ScriptedUi::default();
        login(
            &s.store,
            &s.repo,
            Some(&verifier()),
            &mut ui,
            &login_args,
            KeySource::File(&key_file),
        )
        .await
        .unwrap();
        assert!(ui.questions.is_empty());
        let out = ui.text();
        assert!(
            out.contains("Service account: pu***@test-project.iam.gserviceaccount.com (project test-project)."),
            "{out}"
        );
        assert!(out.contains("Key is valid: access token issued"), "{out}");
        assert!(out.contains("Service account key saved"), "{out}");
        assert!(!out.contains(&pem_line(&text)), "{out}");
        assert_eq!(s.store.get("ci").unwrap().expose_json(), text.trim());
        // Без терминала файл ключа не трогается и вопроса нет.
        assert!(key_file.exists());

        let saved = s.repo.get("ci").unwrap().unwrap();
        assert_eq!(saved.project_id.as_deref(), Some("test-project"));
        assert_eq!(saved.packages, ["com.example.app", "com.example.other"]);
        assert_eq!(
            saved.reports_bucket.as_deref(),
            Some("pubsite_prod_rev_0123456789")
        );
        assert!(!saved.allow_write);
        // Ключ в файл профилей не пишется.
        let file = fs::read_to_string(s.repo.path()).unwrap();
        assert!(!file.contains("PRIVATE KEY"), "{file}");
        assert!(!file.contains("private_key_id"), "{file}");

        let mut ui = ScriptedUi::default();
        status(
            &s.store,
            &s.repo,
            Some(&verifier()),
            &mut ui,
            &status_args("ci", true, false),
        )
        .await
        .unwrap();
        let out = ui.text();
        assert!(
            out.contains("Service account: pu***@test-project.iam.gserviceaccount.com"),
            "{out}"
        );
        assert!(!out.contains("publisher@"), "{out}");
        assert!(out.contains("Project:         test-project"), "{out}");
        assert!(out.contains("Key:             stored"), "{out}");
        assert!(
            out.contains("Check:           ok, access token issued"),
            "{out}"
        );
        assert!(
            out.contains("Packages:        com.example.app, com.example.other"),
            "{out}"
        );
        assert!(out.contains("Write:           no"), "{out}");

        // Без --check — без запроса; --json — объект.
        let mut ui = ScriptedUi::default();
        status::<FakeVerifier>(
            &s.store,
            &s.repo,
            None,
            &mut ui,
            &status_args("ci", false, true),
        )
        .await
        .unwrap();
        let value: Value = serde_json::from_str(&ui.text()).unwrap();
        assert_eq!(value["ready"], json!(true));
        assert_eq!(value["check"]["status"], json!("not_checked"));
        assert_eq!(
            value["service_account"],
            json!("pu***@test-project.iam.gserviceaccount.com")
        );
        assert_eq!(value["project_id"], json!("test-project"));
        assert_eq!(value["key_stored"], json!(true));

        let mut ui = ScriptedUi::default();
        logout(&s.store, &s.repo, &mut ui, "ci", false)
            .await
            .unwrap();
        assert!(!s.store.contains("ci").unwrap());
        assert!(s.repo.get("ci").unwrap().is_some());
        let mut ui = ScriptedUi::default();
        let err = status::<FakeVerifier>(
            &s.store,
            &s.repo,
            None,
            &mut ui,
            &status_args("ci", false, false),
        )
        .await
        .unwrap_err();
        assert!(
            err.to_string()
                .contains("no service account key in the keychain"),
            "{err}"
        );
        // Без ключа адрес и проект — из профиля.
        assert!(
            ui.text().contains("Project:         test-project"),
            "{}",
            ui.text()
        );

        // Повторный logout — не ошибка; --forget удаляет настройки.
        let mut ui = ScriptedUi::default();
        logout(&s.store, &s.repo, &mut ui, "ci", true)
            .await
            .unwrap();
        assert!(ui.text().contains("No service account key stored"));
        assert_eq!(s.repo.get("ci").unwrap(), None);
    }

    #[tokio::test]
    async fn login_reads_stdin_or_asks_for_the_file() {
        let s = setup();
        let text = generated_key_json("test-project");
        let mut input = text.as_bytes();
        let mut ui = ScriptedUi::default();
        let stdin_args = LoginArgs {
            key_stdin: true,
            no_verify: true,
            ..args("stdin")
        };
        login::<FakeVerifier>(
            &s.store,
            &s.repo,
            None,
            &mut ui,
            &stdin_args,
            KeySource::Reader(&mut input),
        )
        .await
        .unwrap();
        assert!(
            ui.text().contains("Skipping the key check"),
            "{}",
            ui.text()
        );
        assert_eq!(s.store.get("stdin").unwrap().expose_json(), text);

        // В терминале: файл ключа уже есть — да, путь, удалить файл — да.
        let (key_file, _) = s.key_file("asked.json", "test-project");
        let quoted = format!("'{}'", key_file.display());
        let mut ui = ScriptedUi::answering(&["y", &quoted, "y"]);
        login(
            &s.store,
            &s.repo,
            Some(&verifier()),
            &mut ui,
            &args(DEFAULT_PROFILE),
            ask(),
        )
        .await
        .unwrap();
        assert_eq!(ui.questions.len(), 3, "{:?}", ui.questions);
        assert!(ui.questions[0].contains("Do you already have the JSON key file"));
        assert!(ui.questions[1].contains("Path to the JSON key file"));
        assert!(ui.questions[2].contains("Delete the key file"));
        assert!(!key_file.exists());

        // Повторный вход: ключ заменяется, пакеты из профиля сохраняются, файл оставлен.
        let (key_file, text) = s.key_file("other.json", "test-project");
        let mut ui = ScriptedUi::answering(&[""]);
        let rerun = LoginArgs {
            packages: vec!["com.example.app".into()],
            ..args(DEFAULT_PROFILE)
        };
        login(
            &s.store,
            &s.repo,
            Some(&verifier()),
            &mut ui,
            &rerun,
            KeySource::File(&key_file),
        )
        .await
        .unwrap();
        let out = ui.text();
        assert!(out.contains("Service account key replaced"), "{out}");
        assert!(out.contains("Kept"), "{out}");
        assert!(key_file.exists());
        assert_eq!(s.store.get(DEFAULT_PROFILE).unwrap().expose_json(), text);
        let mut ui = ScriptedUi::answering(&[""]);
        login(
            &s.store,
            &s.repo,
            Some(&verifier()),
            &mut ui,
            &args(DEFAULT_PROFILE),
            KeySource::File(&key_file),
        )
        .await
        .unwrap();
        assert_eq!(
            s.repo.get(DEFAULT_PROFILE).unwrap().unwrap().packages,
            ["com.example.app"]
        );
    }

    #[tokio::test]
    async fn guided_login_stores_the_checked_key() {
        let s = setup();
        let (key_file, text) = s.key_file("guided.json", "test-project");
        let path = key_file.display().to_string();
        // Ключа нет — мастер: проект пропущен, шаги 2–5, путь, шаг 7; удалить файл — нет.
        let mut ui = ScriptedUi::answering(&["n", "", "", "", "", "", &path, "", "n"]);
        login(
            &s.store,
            &s.repo,
            Some(&verifier()),
            &mut ui,
            &args(DEFAULT_PROFILE),
            ask(),
        )
        .await
        .unwrap();
        assert_eq!(s.store.get(DEFAULT_PROFILE).unwrap().expose_json(), text);
        let out = ui.text();
        assert!(out.contains("Step 7 of 7"), "{out}");
        // Мастер уже проверил ключ: второй проверки нет.
        assert_eq!(out.matches("Key is valid").count(), 1, "{out}");
        assert!(out.contains("Kept"), "{out}");
        assert!(key_file.exists());

        // Выход из мастера ничего не сохраняет.
        let mut ui = ScriptedUi::answering(&["n", "q"]);
        let err = login(
            &s.store,
            &s.repo,
            Some(&verifier()),
            &mut ui,
            &args("quit"),
            ask(),
        )
        .await
        .unwrap_err();
        assert!(format!("{err:#}").contains("setup cancelled"), "{err:#}");
        assert!(s.store.get("quit").is_err());
        assert!(s.repo.get("quit").unwrap().is_none());
    }

    #[tokio::test]
    async fn silent_login_asks_nothing() {
        let s = setup();
        let (key_file, text) = s.key_file("silent.json", "test-project");
        let silent = LoginArgs {
            silent: true,
            ..args("silent")
        };
        login(
            &s.store,
            &s.repo,
            Some(&verifier()),
            &mut SilentUi,
            &silent,
            KeySource::File(&key_file),
        )
        .await
        .unwrap();
        assert_eq!(s.store.get("silent").unwrap().expose_json(), text);
        // Файл не трогается: вопроса об удалении нет.
        assert!(key_file.exists());

        // Без ключа — ошибка с подсказкой, а не вопрос или мастер.
        let err = login(
            &s.store,
            &s.repo,
            Some(&verifier()),
            &mut SilentUi,
            &silent,
            ask(),
        )
        .await
        .unwrap_err();
        assert!(format!("{err:#}").contains("pass --key-file"), "{err:#}");
    }

    /// Вход под своим Google-аккаунтом: без браузера (вставленный адрес), статус, выход.
    #[tokio::test]
    async fn oauth_login_status_logout() {
        use wiremock::matchers::body_string_contains;

        use crate::oauth_login::testing::PasteUi;
        use crate::testing::oauth_client_file;

        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/token"))
            .and(body_string_contains("grant_type=authorization_code"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "access_token": "ya29.login-token",
                "expires_in": 3599,
                "refresh_token": "test-refresh-from-login",
                "scope": play_console_api::oauth::SCOPES.join(" "),
                "token_type": "Bearer"
            })))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/revoke"))
            .and(body_string_contains("token=test-refresh-from-login"))
            .respond_with(ResponseTemplate::new(200))
            .expect(1)
            .mount(&server)
            .await;
        let endpoints = TokenEndpoints {
            token_url: Some(format!("{}/token", server.uri())),
            revoke_url: Some(format!("{}/revoke", server.uri())),
            auth_url: Some(format!("{}/auth", server.uri())),
        };
        let s = setup();
        let client_file = s.dir.path().join("client_secret_test.json");
        fs::write(&client_file, oauth_client_file()).unwrap();
        // Ключ, сохранённый раньше, заменяется входом через OAuth-клиент.
        s.store.set("me", &generated_key("test-project")).unwrap();
        let oauth_args = LoginArgs {
            oauth_client: Some(client_file.clone()),
            no_browser: true,
            ..args("me")
        };
        let mut ui = PasteUi(ScriptedUi::default());
        login_with(
            &s.store,
            &s.repo,
            Some(&verifier()),
            &mut ui,
            &oauth_args,
            ask(),
            &endpoints,
        )
        .await
        .unwrap();
        let out = ui.0.text();
        assert!(out.contains("Sign-in works"), "{out}");
        assert!(out.contains("Google sign-in replaced"), "{out}");
        assert!(!out.contains("test-refresh-from-login"), "{out}");
        assert!(!out.contains("test-client-secret"), "{out}");
        let stored = s.store.get_user("me").unwrap();
        assert_eq!(stored.scopes(), play_console_api::oauth::SCOPES);
        let saved = s.repo.get("me").unwrap().unwrap();
        assert_eq!(saved.kind, ProfileKind::Oauth);
        assert_eq!(saved.client_email, None);
        let file = fs::read_to_string(s.repo.path()).unwrap();
        assert!(file.contains("type = \"oauth\""), "{file}");
        assert!(!file.contains("refresh"), "{file}");
        assert!(!file.contains("secret"), "{file}");

        let mut ui = ScriptedUi::default();
        status(
            &s.store,
            &s.repo,
            Some(&verifier()),
            &mut ui,
            &status_args("me", true, false),
        )
        .await
        .unwrap();
        let out = ui.text();
        assert!(
            out.contains("Sign-in:         your Google account"),
            "{out}"
        );
        assert!(
            out.contains("Account:         your Google account (OAuth client 123456***"),
            "{out}"
        );
        assert!(out.contains("Scopes:          androidpublisher"), "{out}");
        assert!(out.contains("Check:           ok"), "{out}");
        let mut ui = ScriptedUi::default();
        status::<FakeVerifier>(
            &s.store,
            &s.repo,
            None,
            &mut ui,
            &status_args("me", false, true),
        )
        .await
        .unwrap();
        let value: Value = serde_json::from_str(&ui.text()).unwrap();
        assert_eq!(value["type"], json!("oauth"));
        assert_eq!(value["ready"], json!(true));
        assert_eq!(value["oauth_scopes"].as_array().unwrap().len(), 4);
        assert!(!ui.text().contains("test-refresh"), "{}", ui.text());

        // Без --forget вход только удаляется из хранилища, без отзыва.
        let mut ui = ScriptedUi::default();
        logout_with(&s.store, &s.repo, &mut ui, "me", false, &endpoints)
            .await
            .unwrap();
        assert!(ui.text().contains("keeps access"), "{}", ui.text());
        assert!(!s.store.contains("me").unwrap());
        let err = status::<FakeVerifier>(
            &s.store,
            &s.repo,
            None,
            &mut ScriptedUi::default(),
            &status_args("me", false, false),
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("--oauth-client"), "{err}");

        // С --forget вход отзывается в Google и профиль удаляется.
        s.store.set_user("me", &stored).unwrap();
        let mut ui = ScriptedUi::default();
        logout_with(&s.store, &s.repo, &mut ui, "me", true, &endpoints)
            .await
            .unwrap();
        assert!(ui.text().contains("revoked"), "{}", ui.text());
        assert!(!s.store.contains("me").unwrap());
        assert_eq!(s.repo.get("me").unwrap(), None);

        // Тихий режим не подходит: нужен браузер и терминал.
        let silent = LoginArgs {
            silent: true,
            ..oauth_args.clone()
        };
        let err = login_with(
            &s.store,
            &s.repo,
            Some(&verifier()),
            &mut SilentUi,
            &silent,
            ask(),
            &endpoints,
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("--silent"), "{err}");
    }

    #[tokio::test]
    async fn gcloud_login_status_logout() {
        let s = setup();
        let gcloud = s.dir.path().join("gcloud");
        fs::write(&gcloud, "").unwrap();
        // Ключ, оставшийся от прежнего входа, удаляется после записи профиля.
        s.store.set("work", &generated_key("test-project")).unwrap();
        let gcloud_args = LoginArgs {
            impersonate: Some(service_account("test-project")),
            gcloud: Some(gcloud.clone()),
            packages: vec!["com.example.app".into()],
            ..args("work")
        };
        let mut ui = ScriptedUi::default();
        login(
            &s.store,
            &s.repo,
            Some(&verifier()),
            &mut ui,
            &gcloud_args,
            ask(),
        )
        .await
        .unwrap();
        let out = ui.text();
        assert!(ui.questions.is_empty(), "{:?}", ui.questions);
        assert!(out.contains("through gcloud impersonation"), "{out}");
        assert!(out.contains("Impersonation works"), "{out}");
        assert!(
            out.contains("Removed the credentials stored earlier"),
            "{out}"
        );
        assert!(!s.store.contains("work").unwrap());
        let saved = s.repo.get("work").unwrap().unwrap();
        assert_eq!(saved.kind, ProfileKind::Gcloud);
        assert_eq!(saved.gcloud.as_deref(), Some(gcloud.as_path()));
        assert_eq!(saved.project_id.as_deref(), Some("test-project"));
        assert_eq!(saved.packages, ["com.example.app"]);
        let file = fs::read_to_string(s.repo.path()).unwrap();
        assert!(file.contains("type = \"gcloud\""), "{file}");

        let mut ui = ScriptedUi::default();
        status(
            &s.store,
            &s.repo,
            Some(&verifier()),
            &mut ui,
            &status_args("work", true, false),
        )
        .await
        .unwrap();
        let out = ui.text();
        assert!(
            out.contains("Sign-in:         gcloud impersonation"),
            "{out}"
        );
        assert!(out.contains("Service account: pu***@test-project"), "{out}");
        assert!(out.contains("Key:             none needed"), "{out}");
        assert!(out.contains("Check:           ok"), "{out}");
        let mut ui = ScriptedUi::default();
        status::<FakeVerifier>(
            &s.store,
            &s.repo,
            None,
            &mut ui,
            &status_args("work", false, true),
        )
        .await
        .unwrap();
        let value: Value = serde_json::from_str(&ui.text()).unwrap();
        assert_eq!(value["type"], json!("gcloud"));
        assert_eq!(value["key_stored"], json!(false));
        assert_eq!(value["ready"], json!(true));

        // Не тот проект — ничего не сохраняется; адрес пользователя — ошибка сразу.
        for (email, expected) in [
            (service_account("other-project"), "Nothing was saved"),
            ("someone@example.com".to_owned(), "not a service account"),
        ] {
            let bad = LoginArgs {
                impersonate: Some(email),
                gcloud: Some(gcloud.clone()),
                ..args("bad")
            };
            let err = login(
                &s.store,
                &s.repo,
                Some(&verifier()),
                &mut ScriptedUi::default(),
                &bad,
                ask(),
            )
            .await
            .unwrap_err();
            assert!(format!("{err:#}").contains(expected), "{err:#}");
            assert!(s.repo.get("bad").unwrap().is_none());
        }
        let missing = LoginArgs {
            impersonate: Some(service_account("test-project")),
            gcloud: Some(s.dir.path().join("missing")),
            ..args("bad")
        };
        let err = login::<FakeVerifier>(
            &s.store,
            &s.repo,
            None,
            &mut ScriptedUi::default(),
            &missing,
            ask(),
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("is not a file"), "{err}");

        // gcloud пропал — профиль не готов.
        fs::remove_file(&gcloud).unwrap();
        let err = status::<FakeVerifier>(
            &s.store,
            &s.repo,
            None,
            &mut ScriptedUi::default(),
            &status_args("work", false, false),
        )
        .await
        .unwrap_err();
        let text = err.to_string();
        assert!(text.contains("gcloud not found"), "{text}");
        assert!(
            text.contains("--impersonate <SERVICE_ACCOUNT_EMAIL>"),
            "{text}"
        );

        let mut ui = ScriptedUi::default();
        logout(&s.store, &s.repo, &mut ui, "work", true)
            .await
            .unwrap();
        let out = ui.text();
        assert!(
            out.contains("nothing is stored in the system keychain"),
            "{out}"
        );
        assert!(s.repo.get("work").unwrap().is_none());
    }

    #[tokio::test]
    async fn failures_store_nothing() {
        let s = setup();
        let (rejected_file, rejected_text) = s.key_file("rejected.json", "other-project");
        let secret_line = pem_line(&rejected_text);
        let (good_file, _) = s.key_file("good.json", "test-project");
        let not_a_key = s.dir.path().join("cert.json");
        fs::write(
            &not_a_key,
            r#"{"type": "authorized_user", "client_id": "x"}"#,
        )
        .unwrap();
        let missing = s.dir.path().join("missing.json");

        let cases: Vec<(LoginArgs, KeySource<'_>, &str)> = vec![
            // Проверка не прошла.
            (
                args("ci"),
                KeySource::File(&rejected_file),
                "Nothing was stored",
            ),
            (
                args("ci"),
                KeySource::File(&not_a_key),
                "not a usable service account key",
            ),
            (
                args("ci"),
                KeySource::File(&missing),
                "cannot open the key file",
            ),
            (args("ci"), ask(), "pass --key-file <PATH> or --key-stdin"),
            (
                LoginArgs {
                    packages: vec!["not a package".into()],
                    ..args("ci")
                },
                KeySource::File(&good_file),
                "invalid package name",
            ),
            (
                LoginArgs {
                    reports_bucket: Some("Bad Bucket".into()),
                    ..args("ci")
                },
                KeySource::File(&good_file),
                "invalid reports bucket",
            ),
            (
                args("bad name"),
                KeySource::File(&good_file),
                "invalid profile name",
            ),
        ];
        for (case, source, expected) in cases {
            let err = login(
                &s.store,
                &s.repo,
                Some(&verifier()),
                &mut ScriptedUi::default(),
                &case,
                source,
            )
            .await
            .unwrap_err();
            let text = format!("{err:#}");
            assert!(text.contains(expected), "{expected}: {text}");
            assert!(!text.contains(&secret_line), "{text}");
            if expected == "Nothing was stored" {
                assert!(text.contains("--no-verify"), "{text}");
            }
        }
        assert!(!s.store.contains("ci").unwrap());
        assert_eq!(s.repo.get("ci").unwrap(), None);

        // Файл профилей не записывается — ключ в хранилище возвращается к прежнему, а
        // нового ключа без прежнего не остаётся.
        let previous = generated_key("previous-project");
        s.store.set("ci", &previous).unwrap();
        fs::create_dir_all(s.repo.path().parent().unwrap()).unwrap();
        fs::write(s.repo.path(), "").unwrap();
        let mut permissions = fs::metadata(s.repo.path()).unwrap().permissions();
        permissions.set_readonly(true);
        fs::set_permissions(s.repo.path(), permissions).unwrap();
        // root (CI в контейнере) пишет и в файл только для чтения: там сбой записи так не
        // воспроизвести, и эта часть проверки пропускается.
        if fs::OpenOptions::new()
            .write(true)
            .open(s.repo.path())
            .is_ok()
        {
            eprintln!("skipped: the read-only profiles file is still writable (running as root)");
            return;
        }
        for profile in ["ci", "fresh"] {
            let err = login(
                &s.store,
                &s.repo,
                Some(&verifier()),
                &mut ScriptedUi::default(),
                &args(profile),
                KeySource::File(&good_file),
            )
            .await
            .unwrap_err();
            assert!(
                format!("{err:#}").contains("keychain was left unchanged"),
                "{err:#}"
            );
        }
        assert_eq!(s.store.get("ci").unwrap(), previous);
        assert!(!s.store.contains("fresh").unwrap());
    }

    /// Полный сценарий с настоящим исполнителем и обменом токена против локального wiremock.
    #[tokio::test]
    async fn login_and_status_against_mock_google() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/token"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "access_token": "ya29.status-token-value",
                "expires_in": 3599,
                "token_type": "Bearer"
            })))
            .expect(2)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path(CHECK_PATH))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(json!({"apps": [{"name": "apps/x"}]})),
            )
            .expect(2)
            .mount(&server)
            .await;
        let api = ApiVerifier::with_base_url(&server.uri()).unwrap();
        let s = setup();
        let (key_file, _) = s.key_file("sa.json", "test-project");
        let mut ui = ScriptedUi::default();
        login(
            &s.store,
            &s.repo,
            Some(&api),
            &mut ui,
            &args(DEFAULT_PROFILE),
            KeySource::File(&key_file),
        )
        .await
        .unwrap();
        assert!(
            ui.text().contains("the account sees 1 app"),
            "{}",
            ui.text()
        );

        let mut ui = ScriptedUi::default();
        status(
            &s.store,
            &s.repo,
            Some(&api),
            &mut ui,
            &status_args(DEFAULT_PROFILE, true, false),
        )
        .await
        .unwrap();
        let out = ui.text();
        assert!(out.contains("Check:           ok"), "{out}");
        assert!(!out.contains("ya29"), "{out}");
        assert!(!out.contains("Bearer"), "{out}");
    }
}
