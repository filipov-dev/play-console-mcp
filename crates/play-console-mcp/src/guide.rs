//! Пошаговый мастер: как получить JSON-ключ сервисного аккаунта и доступ к Play Console.
//!
//! Запускается из `auth login` и `connect`, когда ключ не передан флагом, а stdin —
//! терминал. Каждый шаг объясняет, что сделать, сам открывает свою страницу в браузере
//! (если можно) и ждёт Enter; шаг можно пропустить (`s`) или выйти (`q`). Если пользователь
//! ввёл ID проекта Google Cloud, ссылки следующих шагов открываются сразу в этом проекте.
//!
//! Скачанный ключ мастер ищет в папке загрузок и предлагает, но читает его только как файл
//! ключа ([`read_key_file`]): содержимое не выводится. Адрес сервисного аккаунта
//! показывается целиком только на шаге приглашения в Play Console — его нужно вставить в
//! форму приглашения. Затем ключ проверяется; пока Play Console не применил права, проверку
//! можно повторить, не начиная заново.

use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use anyhow::{Context, bail};
use play_console_api::ServiceAccountKey;
use play_console_api::key::MAX_KEY_FILE_BYTES;

use crate::browser::{BrowserDecision, SkipReason};
use crate::login::{parse_path_answer, read_key_file};
use crate::ui::Ui;
use crate::verify::KeyVerifier;

/// Проекты Google Cloud: список с ID и кнопка создания проекта.
pub const PROJECTS_URL: &str = "https://console.cloud.google.com/cloud-resource-manager";

/// Сервисные аккаунты проекта Google Cloud (IAM & Admin > Service accounts).
pub const SERVICE_ACCOUNTS_URL: &str = "https://console.cloud.google.com/iam-admin/serviceaccounts";

/// Создание сервисного аккаунта.
pub const SERVICE_ACCOUNT_CREATE_URL: &str =
    "https://console.cloud.google.com/iam-admin/serviceaccounts/create";

/// Пользователи и разрешения Play Console: сюда приглашается сервисный аккаунт.
pub const PLAY_CONSOLE_USERS_URL: &str = "https://play.google.com/console/users-and-permissions";

/// Google Play Android Developer API в библиотеке API Google Cloud.
pub const ANDROID_PUBLISHER_API_URL: &str =
    "https://console.cloud.google.com/apis/library/androidpublisher.googleapis.com";

/// Google Play Developer Reporting API в библиотеке API Google Cloud.
pub const REPORTING_API_URL: &str =
    "https://console.cloud.google.com/apis/library/playdeveloperreporting.googleapis.com";

/// API, которые нужны только отдельным наборам инструментов: ссылки печатаются, но не
/// открываются.
const OPTIONAL_APIS: [(&str, &str); 4] = [
    (
        "Google Play Games Services Publishing API (games toolsets)",
        "https://console.cloud.google.com/apis/library/gamesconfiguration.googleapis.com",
    ),
    (
        "Google Play Games Services Management API (games toolsets)",
        "https://console.cloud.google.com/apis/library/gamesmanagement.googleapis.com",
    ),
    (
        "Google Play Custom App Publishing API (private apps for Managed Google Play)",
        "https://console.cloud.google.com/apis/library/playcustomapp.googleapis.com",
    ),
    (
        "Firebase App Distribution API (firebase-distribution toolset; in the Firebase \
         project, where the service account also needs the Firebase App Distribution Admin role)",
        "https://console.cloud.google.com/apis/library/firebaseappdistribution.googleapis.com",
    ),
];

/// Число шагов мастера (проверка ключа в конце — не шаг: она без ссылки и действий).
const STEPS: usize = 7;

/// Насколько свежим должен быть ключ в папке загрузок, чтобы мастер его предложил.
const FRESH_KEY_AGE: Duration = Duration::from_secs(24 * 60 * 60);

/// Сколько JSON-файлов из папки загрузок мастер читает в поисках ключа (самые новые).
const MAX_SCANNED_FILES: usize = 20;

/// Настройки мастера.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GuideOptions {
    /// Открывать ли ссылки в браузере.
    pub browser: BrowserDecision,
    /// Папка загрузок, где мастер ищет скачанный ключ; `None` — не искать.
    pub downloads: Option<PathBuf>,
}

impl GuideOptions {
    /// Мастер текущего пользователя: папка загрузок из системы.
    pub fn current(browser: BrowserDecision) -> Self {
        Self {
            browser,
            downloads: dirs::download_dir(),
        }
    }
}

/// Ключ, полученный мастером.
#[derive(Debug)]
pub struct GuidedKey {
    pub key: ServiceAccountKey,
    /// Файл ключа: его можно предложить удалить.
    pub file: PathBuf,
    /// Ключ уже проверен мастером (повторно проверять не нужно).
    pub checked: bool,
}

/// Ответ на шаге.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Reply {
    Done,
    Skip,
    Quit,
}

fn parse_reply(answer: &str) -> Option<Reply> {
    match answer.trim().to_ascii_lowercase().as_str() {
        "" => Some(Reply::Done),
        "s" | "skip" => Some(Reply::Skip),
        "q" | "quit" => Some(Reply::Quit),
        _ => None,
    }
}

/// Ошибка выхода из мастера: ничего не сохранено.
fn cancelled() -> anyhow::Error {
    anyhow::anyhow!(
        "setup cancelled; nothing was stored. Re-run the command to start again, or pass \
         --key-file <PATH> if you already have the key"
    )
}

/// ID проекта Google Cloud: 6–30 символов из строчных букв, цифр и `-`, с буквы, не на `-`.
/// Старые проекты Google Workspace бывают с доменом (`example.com:project`), поэтому `.` и
/// `:` тоже допускаются. В ссылку ID попадает только после этой проверки.
pub fn validate_project_id(id: &str) -> anyhow::Result<()> {
    let valid_chars = id
        .chars()
        .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '-' | '.' | ':'));
    let starts_with_letter = id.chars().next().is_some_and(|c| c.is_ascii_lowercase());
    if !(6..=63).contains(&id.len()) || !valid_chars || !starts_with_letter || id.ends_with('-') {
        bail!(
            "`{id}` is not a project ID: use the ID from the project list (6-30 lowercase \
             letters, digits and hyphens, starting with a letter), not the project name or number"
        );
    }
    Ok(())
}

/// Ссылка на страницу Google Cloud в проекте `project`.
fn in_project(url: &str, project: Option<&str>) -> String {
    match project {
        Some(id) => format!("{url}?project={id}"),
        None => url.to_owned(),
    }
}

/// Ключи сервисных аккаунтов в `dir`, изменённые не раньше `since`: самые новые первыми.
/// Читаются только `*.json` не больше лимита ключа, не больше [`MAX_SCANNED_FILES`] файлов;
/// файлы, которые не являются ключом, пропускаются молча.
pub fn find_downloaded_keys(dir: &Path, since: SystemTime) -> Vec<(PathBuf, ServiceAccountKey)> {
    let Ok(entries) = fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut candidates: Vec<(SystemTime, PathBuf)> = entries
        .filter_map(Result::ok)
        .filter(|entry| {
            entry
                .path()
                .extension()
                .is_some_and(|ext| ext.eq_ignore_ascii_case("json"))
        })
        .filter_map(|entry| {
            let metadata = entry.metadata().ok()?;
            let modified = metadata.modified().ok()?;
            (metadata.is_file() && metadata.len() <= MAX_KEY_FILE_BYTES as u64 && modified >= since)
                .then(|| (modified, entry.path()))
        })
        .collect();
    candidates.sort_by_key(|(modified, _)| std::cmp::Reverse(*modified));
    candidates
        .into_iter()
        .take(MAX_SCANNED_FILES)
        .filter_map(|(_, path)| read_key_file(&path).ok().map(|key| (path, key)))
        .collect()
}

struct Guide<'a> {
    ui: &'a mut dyn Ui,
    browser: BrowserDecision,
    /// Браузер не открылся: дальше ссылки только печатаются.
    browser_failed: bool,
    project: Option<String>,
}

impl Guide<'_> {
    fn header(&mut self, step: usize, title: &str) {
        self.ui.say(&format!("\nStep {step} of {STEPS}. {title}"));
    }

    /// Печатает ссылку и открывает её в браузере, если можно.
    fn link(&mut self, url: &str) {
        self.ui.say(&format!("  {url}"));
        if self.browser != BrowserDecision::Open || self.browser_failed {
            return;
        }
        match self.ui.open_url(url) {
            Ok(()) => self.ui.say("  (opened in your browser)"),
            Err(err) => {
                self.browser_failed = true;
                self.ui.say(&format!(
                    "  Could not open a browser ({err}); open the links yourself."
                ));
            }
        }
    }

    /// Ждёт, пока пользователь сделает шаг: Enter — готово, `s` — пропустить, `q` — выйти.
    fn wait(&mut self) -> anyhow::Result<Reply> {
        loop {
            let answer = self
                .ui
                .ask("Press Enter when done (s to skip, q to quit): ")
                .context("no answer; setup cancelled and nothing was stored")?;
            match parse_reply(&answer) {
                Some(Reply::Quit) => return Err(cancelled()),
                Some(reply) => return Ok(reply),
                None => self.ui.say("Press Enter, or type s to skip or q to quit."),
            }
        }
    }

    fn intro(&mut self) {
        self.ui.say(&format!(
            "Step-by-step setup of a Google Cloud service account for Play Console ({STEPS} \
             steps). Each step opens its page; press Enter when it is done, s to skip a step \
             you have already done, q to quit. Nothing is stored until the key is checked."
        ));
        match self.browser {
            BrowserDecision::Open => {}
            BrowserDecision::Skip(SkipReason::Ssh) => self
                .ui
                .say("SSH session: open the links in a browser on your computer."),
            BrowserDecision::Skip(SkipReason::NoDisplay) => self
                .ui
                .say("No graphical session: open the links in a browser."),
            BrowserDecision::Skip(SkipReason::Flag) => {
                self.ui.say("Links are only printed (--no-browser).");
            }
        }
    }

    fn project_step(&mut self) -> anyhow::Result<()> {
        self.header(1, "Google Cloud project");
        self.ui.say(
            "  The service account lives in a Google Cloud project. Pick an existing project \
             or click Create project (any name; billing is not needed), then copy its ID from \
             the ID column.",
        );
        self.link(PROJECTS_URL);
        loop {
            let answer = self
                .ui
                .ask("Project ID (Enter to pick the project on each page instead, q to quit): ")
                .context("no answer; setup cancelled and nothing was stored")?;
            let answer = answer.trim();
            match parse_reply(answer) {
                Some(Reply::Done | Reply::Skip) => return Ok(()),
                Some(Reply::Quit) => return Err(cancelled()),
                None => {}
            }
            match validate_project_id(answer) {
                Ok(()) => {
                    self.ui
                        .say(&format!("  The next pages open in project `{answer}`."));
                    self.project = Some(answer.to_owned());
                    return Ok(());
                }
                Err(err) => self.ui.say(&format!("  {err}")),
            }
        }
    }

    fn url(&self, base: &str) -> String {
        in_project(base, self.project.as_deref())
    }

    fn enable_apis_steps(&mut self) -> anyhow::Result<()> {
        self.header(2, "Enable the Google Play Android Developer API");
        self.ui.say(
            "  It serves apps, releases, the store listing, reviews and purchases. Click \
             Enable; if the page shows Manage, the API is already enabled.",
        );
        let url = self.url(ANDROID_PUBLISHER_API_URL);
        self.link(&url);
        self.wait()?;

        self.header(3, "Enable the Google Play Developer Reporting API");
        self.ui
            .say("  It serves vitals (crashes, ANRs) and the key check at the end. Click Enable.");
        let url = self.url(REPORTING_API_URL);
        self.link(&url);
        self.ui
            .say("  Only if you need them, enable these the same way (not opened):");
        for (name, base) in OPTIONAL_APIS {
            let url = self.url(base);
            self.ui.say(&format!("    {name}: {url}"));
        }
        self.wait()?;
        Ok(())
    }

    fn service_account_steps(&mut self) -> anyhow::Result<()> {
        self.header(4, "Create a service account");
        self.ui.say(
            "  Enter a name such as play-console-mcp and click Create and continue. Skip the \
             optional roles and principals: the service account needs no Google Cloud roles, \
             its access is granted in Play Console. Click Done. If you already have a service \
             account for Play Console, skip this step.",
        );
        let url = self.url(SERVICE_ACCOUNT_CREATE_URL);
        self.link(&url);
        self.wait()?;

        self.header(5, "Create a JSON key");
        self.ui.say(
            "  Open the service account, go to the Keys tab and choose Add key > Create new \
             key > JSON > Create. The browser downloads the key file. Google Cloud lets you \
             download a key only once: keep a backup, for example in a password manager. If \
             key creation is blocked by the organization policy \
             iam.disableServiceAccountKeyCreation, ask your Google Cloud administrator.",
        );
        let url = self.url(SERVICE_ACCOUNTS_URL);
        self.link(&url);
        self.wait()?;
        Ok(())
    }

    /// Шаг 6: файл ключа. Сначала предлагает свежий ключ из папки загрузок, затем
    /// спрашивает путь, пока не получит рабочий файл ключа.
    fn key_file_step(
        &mut self,
        downloads: Option<&Path>,
        since: SystemTime,
    ) -> anyhow::Result<(ServiceAccountKey, PathBuf)> {
        self.header(6, "Point to the key file");
        let mut found = downloads
            .map(|dir| find_downloaded_keys(dir, since))
            .unwrap_or_default();
        // Ключ выбранного проекта — первым.
        if let Some(project) = &self.project {
            found.sort_by_key(|(_, key)| key.project_id().as_str() != project);
        }
        if let Some((path, key)) = found.into_iter().next() {
            let question = format!(
                "  Found {}: service account {}, project {}. Use this key?",
                path.display(),
                key.client_email().masked(),
                key.project_id().as_str()
            );
            if self.ui.confirm(&question, true)? {
                return Ok((key, path));
            }
        }
        loop {
            let answer = self
                .ui
                .ask("Path to the JSON key file (you can drag the file here; q to quit): ")
                .context("no answer; setup cancelled and nothing was stored")?;
            if parse_reply(&answer) == Some(Reply::Quit) {
                return Err(cancelled());
            }
            let Some(path) = parse_path_answer(&answer) else {
                self.ui
                    .say("  Enter the path to the downloaded JSON key file.");
                continue;
            };
            match read_key_file(&path) {
                Ok(key) => {
                    self.ui.say(&format!(
                        "  Service account {}, project {}.",
                        key.client_email().masked(),
                        key.project_id().as_str()
                    ));
                    return Ok((key, path));
                }
                Err(err) => self.ui.say(&format!("  {err:#}")),
            }
        }
    }

    fn invite_step(&mut self, key: &ServiceAccountKey) -> anyhow::Result<()> {
        if let Some(project) = &self.project
            && key.project_id().as_str() != project
        {
            self.ui.say(&format!(
                "  Note: this key belongs to project {}, not {project}.",
                key.project_id().as_str()
            ));
        }
        self.header(7, "Invite the service account to Play Console");
        // Адрес целиком: его вставляют в форму приглашения. Он не секрет, но в остальном
        // выводе CLI маскируется.
        self.ui.say(&format!(
            "  Click Invite new users and enter this email address:\n    {}\n  Grant access \
             on the Account permissions tab (all apps) or under App permissions (chosen \
             apps):\n    \
             - read-only tools: View app information and download bulk reports (read only); \
             for orders and subscriptions also View financial data;\n    \
             - changes, only if you will enable them: Release apps to testing tracks, Release \
             to production, Manage testing tracks and edit tester lists, Manage store \
             presence, Reply to reviews, Manage orders and subscriptions.\n  \
             Click Invite user and confirm. New permissions can take a few minutes, sometimes \
             longer, to apply.",
            key.client_email().as_str()
        ));
        self.link(PLAY_CONSOLE_USERS_URL);
        self.wait()?;
        Ok(())
    }

    /// Проверка ключа с повтором: права в Play Console применяются не сразу.
    /// `Ok(true)` — ключ проверен, `Ok(false)` — проверка отключена.
    async fn check<V: KeyVerifier>(
        &mut self,
        verifier: Option<&V>,
        key: &ServiceAccountKey,
    ) -> anyhow::Result<bool> {
        let Some(verifier) = verifier else {
            return Ok(false);
        };
        loop {
            self.ui.say("\nChecking the key...");
            match verifier.check(key).await {
                Ok(outcome) if outcome.apps > 0 => {
                    self.ui.say(&format!("Key is valid: {outcome}."));
                    return Ok(true);
                }
                Ok(outcome) => {
                    self.ui.say(&format!(
                        "The key works ({outcome}), but the service account sees no apps yet. \
                         Check the invitation and the app permissions in Play Console: new \
                         permissions can take a while to apply."
                    ));
                    if self.ui.confirm("Check again?", true)? {
                        continue;
                    }
                    if self.ui.confirm(
                        "Store the key anyway and check later with `auth status --check`?",
                        true,
                    )? {
                        return Ok(true);
                    }
                    return Err(cancelled());
                }
                Err(err) => {
                    self.ui.say(&format!("The check failed: {err:#}"));
                    if self.ui.confirm("Check again?", true)? {
                        continue;
                    }
                    bail!(
                        "the key was not stored. Fix the problem above and re-run the command \
                         with --key-file <PATH>, or add --no-verify to store the key without \
                         the check"
                    );
                }
            }
        }
    }
}

/// Проводит пользователя по шагам и возвращает выбранный (и, если проверка включена,
/// проверенный) ключ. Ничего не сохраняет: это делает вызывающая команда.
pub async fn run<V: KeyVerifier>(
    ui: &mut dyn Ui,
    options: &GuideOptions,
    verifier: Option<&V>,
) -> anyhow::Result<GuidedKey> {
    // Ключ, скачанный во время мастера или незадолго до него.
    let since = SystemTime::now()
        .checked_sub(FRESH_KEY_AGE)
        .unwrap_or(SystemTime::UNIX_EPOCH);
    let mut guide = Guide {
        ui,
        browser: options.browser,
        browser_failed: false,
        project: None,
    };
    guide.intro();
    guide.project_step()?;
    guide.enable_apis_steps()?;
    guide.service_account_steps()?;
    let (key, file) = guide.key_file_step(options.downloads.as_deref(), since)?;
    guide.invite_step(&key)?;
    let checked = guide.check(verifier, &key).await?;
    Ok(GuidedKey { key, file, checked })
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::collections::VecDeque;

    use super::*;
    use crate::testing::generated_key_json;
    use crate::ui::testing::ScriptedUi;
    use crate::verify::CheckOutcome;
    use crate::verify::testing::FakeVerifier;

    const PROJECT: &str = "test-project";

    /// Проверка с заранее заданными ответами по порядку.
    struct SequenceVerifier(RefCell<VecDeque<anyhow::Result<CheckOutcome>>>);

    impl SequenceVerifier {
        fn new(results: Vec<anyhow::Result<CheckOutcome>>) -> Self {
            Self(RefCell::new(results.into()))
        }
    }

    impl KeyVerifier for SequenceVerifier {
        async fn check(&self, _: &ServiceAccountKey) -> anyhow::Result<CheckOutcome> {
            self.0
                .borrow_mut()
                .pop_front()
                .unwrap_or_else(|| Err(anyhow::anyhow!("no more results")))
        }
    }

    fn apps(count: usize) -> anyhow::Result<CheckOutcome> {
        Ok(CheckOutcome {
            status: 200,
            apps: count,
            more: false,
        })
    }

    fn verifier() -> FakeVerifier {
        FakeVerifier {
            valid_project: PROJECT.into(),
        }
    }

    fn options(downloads: Option<&Path>) -> GuideOptions {
        GuideOptions {
            browser: BrowserDecision::Open,
            downloads: downloads.map(Path::to_path_buf),
        }
    }

    fn write_key(dir: &Path, name: &str, project: &str) -> PathBuf {
        let path = dir.join(name);
        fs::write(&path, generated_key_json(project)).unwrap();
        path
    }

    #[test]
    fn project_ids() {
        for id in ["my-project", "test-project-123", "example.com:my-project"] {
            validate_project_id(id).unwrap();
        }
        for id in [
            "",
            "short",
            "My-Project",
            "1project",
            "project-",
            "my project",
            "a/b?c=d",
        ] {
            assert!(validate_project_id(id).is_err(), "{id}");
        }
        assert_eq!(
            in_project(SERVICE_ACCOUNTS_URL, Some("my-project")),
            format!("{SERVICE_ACCOUNTS_URL}?project=my-project")
        );
        assert_eq!(in_project(SERVICE_ACCOUNTS_URL, None), SERVICE_ACCOUNTS_URL);
    }

    #[test]
    fn downloaded_keys_are_found_newest_first() {
        let dir = tempfile::tempdir().unwrap();
        write_key(dir.path(), "old.json", "old-project");
        std::thread::sleep(Duration::from_millis(20));
        let newest = write_key(dir.path(), "new.JSON", PROJECT);
        fs::write(dir.path().join("other.json"), r#"{"a": 1}"#).unwrap();
        fs::write(dir.path().join("key.txt"), generated_key_json(PROJECT)).unwrap();

        let found = find_downloaded_keys(dir.path(), SystemTime::UNIX_EPOCH);
        let names: Vec<_> = found.iter().map(|(p, _)| p.clone()).collect();
        assert_eq!(names.len(), 2, "{names:?}");
        assert_eq!(names[0], newest);
        // Старее порога — не предлагается.
        let future = SystemTime::now() + Duration::from_secs(60);
        assert!(find_downloaded_keys(dir.path(), future).is_empty());
        assert!(
            find_downloaded_keys(&dir.path().join("missing"), SystemTime::UNIX_EPOCH).is_empty()
        );
    }

    #[tokio::test]
    async fn full_run_opens_every_page_in_the_project_and_uses_the_downloaded_key() {
        let downloads = tempfile::tempdir().unwrap();
        write_key(downloads.path(), "other.json", "other-project");
        std::thread::sleep(Duration::from_millis(20));
        let wanted = write_key(downloads.path(), "test-project-0123.json", PROJECT);
        // Проект, шаги 2–5, «использовать найденный ключ» — да, шаг 7.
        let mut ui = ScriptedUi::answering(&[PROJECT, "", "", "", "", "y", ""]);

        let guided = run(&mut ui, &options(Some(downloads.path())), Some(&verifier()))
            .await
            .unwrap();

        assert_eq!(guided.file, wanted);
        assert!(guided.checked);
        let in_project = |base: &str| format!("{base}?project={PROJECT}");
        assert_eq!(
            ui.opened,
            [
                PROJECTS_URL.to_owned(),
                in_project(ANDROID_PUBLISHER_API_URL),
                in_project(REPORTING_API_URL),
                in_project(SERVICE_ACCOUNT_CREATE_URL),
                in_project(SERVICE_ACCOUNTS_URL),
                PLAY_CONSOLE_USERS_URL.to_owned(),
            ]
        );
        let text = ui.text();
        for step in 1..=STEPS {
            assert!(text.contains(&format!("Step {step} of {STEPS}")), "{text}");
        }
        // Полный адрес — только для формы приглашения; содержимое ключа не выводится.
        assert!(
            text.contains("publisher@test-project.iam.gserviceaccount.com"),
            "{text}"
        );
        assert!(!text.contains("PRIVATE KEY"), "{text}");
        assert!(text.contains("Key is valid"), "{text}");
    }

    #[tokio::test]
    async fn skipped_steps_and_asked_path_without_browser() {
        let dir = tempfile::tempdir().unwrap();
        let key = write_key(dir.path(), "key.json", PROJECT);
        let quoted = format!("'{}'", key.display());
        let missing = dir.path().join("missing.json");
        // Без проекта, неверный ответ, пропуски шагов, сначала несуществующий путь.
        let missing = missing.display().to_string();
        let mut ui =
            ScriptedUi::answering(&["", "x", "s", "s", "", "s", "", &missing, &quoted, "s"]);
        let mut opts = options(None);
        opts.browser = BrowserDecision::Skip(SkipReason::Ssh);

        let guided = run(&mut ui, &opts, Some(&verifier())).await.unwrap();

        assert_eq!(guided.file, key);
        assert!(ui.opened.is_empty());
        let text = ui.text();
        assert!(text.contains("SSH session"), "{text}");
        assert!(text.contains("Press Enter, or type s"), "{text}");
        assert!(text.contains("cannot open the key file"), "{text}");
        // Без проекта ссылки без параметра.
        assert!(
            text.contains(&format!("  {SERVICE_ACCOUNTS_URL}")),
            "{text}"
        );
        assert!(!text.contains("?project="), "{text}");
    }

    #[tokio::test]
    async fn invalid_project_id_is_asked_again_and_browser_failure_only_prints() {
        let dir = tempfile::tempdir().unwrap();
        let key = write_key(dir.path(), "key.json", PROJECT);
        let path = key.display().to_string();
        let mut ui = ScriptedUi::answering(&["My Project", PROJECT, "", "", "", "", &path, ""]);
        ui.open_fails = true;

        run(&mut ui, &options(None), Some(&verifier()))
            .await
            .unwrap();

        let text = ui.text();
        assert!(text.contains("is not a project ID"), "{text}");
        assert_eq!(
            text.matches("Could not open a browser").count(),
            1,
            "{text}"
        );
    }

    #[tokio::test]
    async fn quit_cancels_at_any_step() {
        for answers in [
            &["q"][..],
            &["", "q"],
            &["", "", "", "", "", "q"],
            &["", "", "", "", "", "/no/such.json", "q"],
        ] {
            let mut ui = ScriptedUi::answering(answers);
            let err = run(&mut ui, &options(None), Some(&verifier()))
                .await
                .unwrap_err();
            assert!(
                format!("{err:#}").contains("setup cancelled"),
                "{answers:?}: {err:#}"
            );
        }
        // Ответы кончились (EOF) — тоже отмена, без паники.
        let mut ui = ScriptedUi::answering(&[]);
        let err = run(&mut ui, &options(None), Some(&verifier()))
            .await
            .unwrap_err();
        assert!(format!("{err:#}").contains("nothing was stored"), "{err:#}");
    }

    #[tokio::test]
    async fn check_is_repeated_until_the_apps_are_visible() {
        let dir = tempfile::tempdir().unwrap();
        let key = write_key(dir.path(), "key.json", PROJECT);
        let path = key.display().to_string();
        let steps = ["", "", "", "", "", path.as_str(), ""];

        // Сначала 403, затем ноль приложений, затем приложения видны.
        let verifier =
            SequenceVerifier::new(vec![Err(anyhow::anyhow!("HTTP 403")), apps(0), apps(3)]);
        let mut answers = steps.to_vec();
        answers.extend(["y", "y"]);
        let mut ui = ScriptedUi::answering(&answers);
        let guided = run(&mut ui, &options(None), Some(&verifier)).await.unwrap();
        assert!(guided.checked);
        let text = ui.text();
        assert!(text.contains("The check failed: HTTP 403"), "{text}");
        assert!(text.contains("sees no apps yet"), "{text}");
        assert!(text.contains("Key is valid"), "{text}");

        // Ноль приложений: не проверять снова, но сохранить.
        let verifier = SequenceVerifier::new(vec![apps(0)]);
        let mut answers = steps.to_vec();
        answers.extend(["n", "y"]);
        let mut ui = ScriptedUi::answering(&answers);
        assert!(
            run(&mut ui, &options(None), Some(&verifier))
                .await
                .unwrap()
                .checked
        );

        // Ошибка проверки и отказ повторять — ничего не сохраняется.
        let verifier = SequenceVerifier::new(vec![Err(anyhow::anyhow!("HTTP 401"))]);
        let mut answers = steps.to_vec();
        answers.push("n");
        let mut ui = ScriptedUi::answering(&answers);
        let err = run(&mut ui, &options(None), Some(&verifier))
            .await
            .unwrap_err();
        assert!(
            format!("{err:#}").contains("the key was not stored"),
            "{err:#}"
        );

        // Без проверки (--no-verify) ключ возвращается непроверенным.
        let mut ui = ScriptedUi::answering(&steps);
        let guided = run::<FakeVerifier>(&mut ui, &options(None), None)
            .await
            .unwrap();
        assert!(!guided.checked);
    }
}
