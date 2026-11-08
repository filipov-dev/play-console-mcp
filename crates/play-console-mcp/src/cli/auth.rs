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

use std::path::PathBuf;

use anyhow::bail;
use clap::{Args, Subcommand};
use play_console_api::auth::{AuthError, KEYRING_SERVICE, KeyStore, KeyringStore};
use play_console_api::key::mask_email;
use serde_json::json;

pub use super::ProfileArg;
use crate::browser::{BrowserEnv, decide};
use crate::guide::GuideOptions;
use crate::login::{KeySource, offer_to_delete_key_file, store_new_key};
use crate::profiles::{ProfileRepo, validate_bucket, validate_package, validate_profile_name};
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
    Login(LoginArgs),
    /// Show the profile, its service account (masked), project and whether the key is
    /// stored; with --check also get an access token and call GET /v1beta1/apps:search.
    ///
    /// The key and the access token are never printed. Exits with an error if the key is
    /// missing or the check fails.
    Status(StatusArgs),
    /// Remove the stored service account key of the profile from the system keychain.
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
    /// Also remove the profile settings from profiles.toml.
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
            logout(&store, &repo, &mut ui, &args.profile.profile, args.forget)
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

    let previous = store.get(profile).ok();
    let new_key = store_new_key(store, verifier, ui, profile, source).await?;
    settings.remember_key(&new_key.key);
    if !packages.is_empty() {
        settings.packages = packages;
    }
    if reports_bucket.is_some() {
        settings.reports_bucket = reports_bucket;
    }
    if let Err(err) = repo.upsert(profile, settings) {
        // Профиль не записан — возвращаем хранилище в прежнее состояние.
        let restored = match &previous {
            Some(key) => store.set(profile, key),
            None => store.delete(profile),
        };
        if let Err(restore) = restored {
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

    let (key, key_state) = match store.get(profile) {
        Ok(key) => (
            Some(key),
            format!(
                "stored in the system keychain (service `{KEYRING_SERVICE}`, account `{profile}`)"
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
    };
    // Адрес и проект — из ключа; без ключа — из профиля.
    let email = key
        .as_ref()
        .map(|k| k.client_email().masked())
        .or_else(|| settings.client_email.as_deref().map(mask_email));
    let project = key
        .as_ref()
        .map(|k| k.project_id().as_str().to_owned())
        .or_else(|| settings.project_id.clone());

    let (check_state, check_detail) = match (&key, verifier) {
        (None, _) => ("skipped", "the key is not available".to_owned()),
        (Some(_), None) => ("not_checked", "pass --check to call the API".to_owned()),
        (Some(key), Some(verifier)) => match verifier.check(key).await {
            Ok(outcome) => ("ok", outcome.to_string()),
            Err(err) => {
                problems.push(format!("{} failed", check_request()));
                ("failed", format!("{err:#}"))
            }
        },
    };

    if args.json {
        let value = json!({
            "profile": profile,
            "ready": problems.is_empty(),
            "service_account": email,
            "project_id": project,
            "key": key_state,
            "key_stored": key.is_some(),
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
        ui.say(&format!(
            "Service account: {}",
            email.as_deref().unwrap_or("-")
        ));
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
        bail!(
            "profile `{profile}` is not ready: {}. Fix it with `play-console-mcp auth login \
             --profile {profile} --key-file <service-account.json>`",
            problems.join("; ")
        );
    }
    Ok(())
}

pub fn logout(
    store: &dyn KeyStore,
    repo: &ProfileRepo,
    ui: &mut dyn Ui,
    profile: &str,
    forget: bool,
) -> anyhow::Result<()> {
    validate_profile_name(profile)?;
    match store.delete(profile) {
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
    use crate::testing::{generated_key, generated_key_json};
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
        logout(&s.store, &s.repo, &mut ui, "ci", false).unwrap();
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
        logout(&s.store, &s.repo, &mut ui, "ci", true).unwrap();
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
            ui.text().contains("the service account sees 1 app"),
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
