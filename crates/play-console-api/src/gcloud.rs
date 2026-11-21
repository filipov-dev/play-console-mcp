//! Access token через gcloud impersonation: без JSON-ключа сервисного аккаунта.
//!
//! Пользователь входит в Google Cloud CLI своим аккаунтом (`gcloud auth login`), у этого
//! аккаунта есть роль Service Account Token Creator на сервисном аккаунте, а сервер получает
//! короткий токен от имени сервисного аккаунта командой
//! `gcloud auth print-access-token --impersonate-service-account=<email> --scopes=<…>`.
//! Так работают организации, где политика запрещает создавать ключи сервисных аккаунтов.
//!
//! gcloud запускается как программа: без оболочки, с отдельными аргументами, без stdin, с
//! таймаутом; процесс убивается, если ожидание прервано. Файлы gcloud (`~/.config/gcloud`)
//! сервер не читает. Вывод gcloud — токен: он не попадает в ошибки; stderr попадает в текст
//! ошибки только после вырезания секретов и обрезки.
//!
//! Срок жизни токена берётся из `--format=json` (поле `expiry`); если gcloud его не дал,
//! токен считается действующим [`ASSUMED_LIFETIME`]: gcloud кэширует токен и может выдать
//! уже частично прожитый, а 401 от API всё равно приводит к запросу нового.

use std::fmt;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use zeroize::Zeroizing;

use crate::oauth::{AccessToken, BoxFuture, FetchedToken, TokenError, TokenFetcher, truncate};

/// Имя программы, если путь к gcloud не задан: ищется в `PATH`.
pub const GCLOUD_PROGRAM: &str = "gcloud";

/// Таймаут одного запуска gcloud: первый запуск после обновления CLI бывает долгим.
pub const GCLOUD_TIMEOUT: Duration = Duration::from_secs(60);

/// Сколько считать токен действующим, если gcloud не сообщил срок.
pub const ASSUMED_LIFETIME: Duration = Duration::from_secs(10 * 60);

/// Предел длины stderr gcloud в тексте ошибки.
const MAX_STDERR: usize = 400;

/// Предел вывода gcloud, который мы разбираем.
const MAX_STDOUT: usize = 64 * 1024;

/// Роль, без которой impersonation не работает.
pub const TOKEN_CREATOR_ROLE: &str = "roles/iam.serviceAccountTokenCreator";

/// Проверяет адрес сервисного аккаунта для impersonation: `name@project.iam.gserviceaccount.com`
/// (и другие адреса на `gserviceaccount.com`). Адрес пользователя не подходит.
pub fn validate_service_account_email(email: &str) -> Result<String, TokenError> {
    let email = email.trim();
    let plain = !email.is_empty()
        && email.len() <= 254
        && email
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '@' | '.' | '-' | '_'));
    let domain_ok = email.split_once('@').is_some_and(|(local, domain)| {
        !local.is_empty()
            && !local.starts_with('-')
            && !domain.contains('@')
            && (domain == "gserviceaccount.com" || domain.ends_with(".gserviceaccount.com"))
    });
    if !(plain && domain_ok) {
        return Err(TokenError::Config(format!(
            "`{}` is not a service account address; impersonation needs the email of a Google \
             Cloud service account, like publisher@my-project.iam.gserviceaccount.com",
            truncate(email, 80)
        )));
    }
    Ok(email.to_owned())
}

/// Проект Google Cloud из адреса сервисного аккаунта
/// (`name@project.iam.gserviceaccount.com`, `project@appspot.gserviceaccount.com`).
pub fn project_of_service_account(email: &str) -> Option<String> {
    let (local, domain) = email.split_once('@')?;
    let project = if let Some(project) = domain.strip_suffix(".iam.gserviceaccount.com") {
        project
    } else if domain == "appspot.gserviceaccount.com" {
        local
    } else {
        return None;
    };
    (!project.is_empty()).then(|| project.to_owned())
}

/// Ищет программу в каталогах `PATH`. На Windows — с расширениями `.cmd`, `.exe`, `.bat`.
pub fn find_in_path(program: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    let names: Vec<String> = if cfg!(windows) {
        ["cmd", "exe", "bat"]
            .iter()
            .map(|ext| format!("{program}.{ext}"))
            .collect()
    } else {
        vec![program.to_owned()]
    };
    std::env::split_paths(&path)
        .filter(|dir| dir.is_absolute())
        .flat_map(|dir| names.iter().map(move |name| dir.join(name)))
        .find(|candidate| is_executable(candidate))
}

#[cfg(unix)]
fn is_executable(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    path.metadata()
        .is_ok_and(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
}

#[cfg(not(unix))]
fn is_executable(path: &Path) -> bool {
    path.is_file()
}

/// Токены от имени сервисного аккаунта через `gcloud auth print-access-token`.
pub struct GcloudFetcher {
    program: PathBuf,
    service_account: String,
    scopes: Vec<String>,
    timeout: Duration,
}

impl fmt::Debug for GcloudFetcher {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // Адрес сервисного аккаунта относится к кабинету и в логи не попадает.
        f.debug_struct("GcloudFetcher")
            .field("program", &self.program)
            .field("scopes", &self.scopes)
            .finish_non_exhaustive()
    }
}

impl GcloudFetcher {
    /// `program` — путь к gcloud (или [`GCLOUD_PROGRAM`] для поиска в `PATH`).
    pub fn new(
        program: impl Into<PathBuf>,
        service_account: &str,
        scopes: &[&str],
    ) -> Result<Self, TokenError> {
        if scopes.is_empty() {
            return Err(TokenError::Config("no OAuth scopes requested".into()));
        }
        // Области уходят одним аргументом через запятую.
        if let Some(bad) = scopes
            .iter()
            .find(|s| s.is_empty() || s.contains(|c: char| c == ',' || c.is_whitespace()))
        {
            return Err(TokenError::Config(format!("invalid OAuth scope `{bad}`")));
        }
        Ok(Self {
            program: program.into(),
            service_account: validate_service_account_email(service_account)?,
            scopes: scopes.iter().map(|s| (*s).to_owned()).collect(),
            timeout: GCLOUD_TIMEOUT,
        })
    }

    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    pub fn program(&self) -> &Path {
        &self.program
    }

    /// Аргументы gcloud (без самой программы).
    pub fn args(&self) -> Vec<String> {
        vec![
            "auth".into(),
            "print-access-token".into(),
            format!("--impersonate-service-account={}", self.service_account),
            format!("--scopes={}", self.scopes.join(",")),
            "--format=json".into(),
            "--quiet".into(),
            "--verbosity=error".into(),
        ]
    }

    async fn run(&self) -> Result<FetchedToken, TokenError> {
        let mut command = tokio::process::Command::new(&self.program);
        command
            .args(self.args())
            // gcloud не должен ничего спрашивать: stdin закрыт, вопросы выключены.
            .env("CLOUDSDK_CORE_DISABLE_PROMPTS", "1")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        tracing::debug!(program = %self.program.display(), "requesting an access token from gcloud");
        let child = command.spawn().map_err(|err| self.spawn_error(&err))?;
        let output = match tokio::time::timeout(self.timeout, child.wait_with_output()).await {
            Ok(Ok(output)) => output,
            Ok(Err(err)) => {
                return Err(TokenError::Provider(format!(
                    "could not read the output of gcloud: {err}"
                )));
            }
            // Процесс убивается при освобождении (kill_on_drop).
            Err(_) => {
                return Err(TokenError::Provider(format!(
                    "gcloud did not finish in {} seconds",
                    self.timeout.as_secs()
                )));
            }
        };
        let stdout = Zeroizing::new(output.stdout);
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            return Err(TokenError::Provider(describe_failure(
                &self.service_account,
                &output.status.to_string(),
                &stderr,
            )));
        }
        parse_output(&stdout, SystemTime::now())
    }

    fn spawn_error(&self, err: &std::io::Error) -> TokenError {
        let program = self.program.display();
        let text = if err.kind() == std::io::ErrorKind::NotFound {
            format!(
                "gcloud (the Google Cloud CLI) was not found at `{program}`. Install it \
                 (https://cloud.google.com/sdk/docs/install), sign in with `gcloud auth login`, \
                 and give its path with `play-console-mcp auth login --impersonate <EMAIL> \
                 --gcloud <PATH>` if it is not in PATH"
            )
        } else {
            format!("could not run gcloud at `{program}`: {err}")
        };
        TokenError::Provider(text)
    }
}

impl TokenFetcher for GcloudFetcher {
    fn fetch(&self) -> BoxFuture<'_, Result<FetchedToken, TokenError>> {
        Box::pin(self.run())
    }
}

/// Текст ошибки gcloud с подсказкой. stderr — после вырезания секретов и обрезки.
fn describe_failure(service_account: &str, status: &str, stderr: &str) -> String {
    let detail = truncate(
        crate::scrub::scrub_secrets(stderr.trim()).as_str(),
        MAX_STDERR,
    );
    let lower = stderr.to_ascii_lowercase();
    let hint = if lower.contains("iamcredentials.googleapis.com")
        && (lower.contains("disabled") || lower.contains("not been used"))
    {
        "The IAM Service Account Credentials API (iamcredentials.googleapis.com) is not \
         enabled: enable it in the Google Cloud project of the service account (APIs & \
         Services > Library) and try again in a few minutes."
            .to_owned()
    } else if lower.contains("getaccesstoken")
        || lower.contains("permission_denied")
        || lower.contains("permission denied")
        || lower.contains("does not have permission")
    {
        format!(
            "Your gcloud account may not impersonate {service_account}: grant it the Service \
             Account Token Creator role ({TOKEN_CREATOR_ROLE}) on the service account, for \
             example `gcloud iam service-accounts add-iam-policy-binding {service_account} \
             --member=user:<YOUR_EMAIL> --role={TOKEN_CREATOR_ROLE}`; the role can take a few \
             minutes to apply."
        )
    } else if lower.contains("gcloud auth login")
        || lower.contains("no credentialed accounts")
        || lower.contains("active account")
        || lower.contains("reauthentication")
        || lower.contains("refresh")
        || lower.contains("invalid_grant")
    {
        "gcloud is not signed in or the sign-in has expired: run `gcloud auth login` and try \
         again."
            .to_owned()
    } else if lower.contains("not_found") || lower.contains("not found") {
        format!(
            "Check that the service account {service_account} exists and is enabled \
             (Google Cloud console > IAM & Admin > Service accounts)."
        )
    } else {
        "Check that `gcloud auth print-access-token` works in a terminal.".to_owned()
    };
    let mut text = format!("gcloud failed ({status}). {hint}");
    if !detail.is_empty() {
        text.push_str(" gcloud said: ");
        text.push_str(&detail);
    }
    text
}

/// Разбирает вывод `gcloud auth print-access-token --format=json`: объект с `token` (или
/// `access_token`) и необязательным `expiry` (или `token_expiry`); строка JSON или голый
/// токен тоже принимаются. Значение токена в тексты ошибок не попадает.
fn parse_output(stdout: &[u8], now: SystemTime) -> Result<FetchedToken, TokenError> {
    if stdout.len() > MAX_STDOUT {
        return Err(TokenError::Provider(format!(
            "gcloud printed more than {MAX_STDOUT} bytes instead of an access token"
        )));
    }
    let text = Zeroizing::new(String::from_utf8_lossy(stdout).trim().to_owned());
    let (token, expiry) = match serde_json::from_str::<serde_json::Value>(&text) {
        Ok(serde_json::Value::Object(object)) => {
            let token = ["token", "access_token"]
                .iter()
                .find_map(|key| object.get(*key).and_then(serde_json::Value::as_str))
                .map(|token| Zeroizing::new(token.to_owned()));
            let expiry = ["expiry", "token_expiry"]
                .iter()
                .find_map(|key| object.get(*key).and_then(serde_json::Value::as_str))
                .and_then(parse_timestamp);
            let mut object = object;
            // Затираем копию токена в разобранном JSON.
            for value in object.values_mut() {
                if let serde_json::Value::String(s) = value {
                    zeroize::Zeroize::zeroize(s);
                }
            }
            (token, expiry)
        }
        Ok(serde_json::Value::String(mut token)) => {
            let value = Zeroizing::new(token.clone());
            zeroize::Zeroize::zeroize(&mut token);
            (Some(value), None)
        }
        Ok(_) => (None, None),
        Err(_) => (Some(Zeroizing::new(text.to_string())), None),
    };
    let token = token.unwrap_or_default();
    if token.is_empty() || !token.bytes().all(|b| b.is_ascii_graphic()) {
        return Err(TokenError::Provider(
            "gcloud did not print a usable access token".into(),
        ));
    }
    let expires_in = match expiry {
        Some(expiry) => expiry.duration_since(now).unwrap_or(Duration::ZERO),
        None => ASSUMED_LIFETIME,
    };
    Ok(FetchedToken {
        token: AccessToken::new(token.as_str()),
        expires_in,
    })
}

/// Время в UTC: `2025-01-02T03:04:05Z`, с долями секунды, со смещением `+00:00` или без
/// зоны (google-auth хранит срок в UTC без зоны), через `T` или пробел.
fn parse_timestamp(text: &str) -> Option<SystemTime> {
    let text = text.trim();
    let (date, time) = text.split_once(['T', ' '])?;
    let mut date_parts = date.split('-');
    let year: i64 = date_parts.next()?.parse().ok()?;
    let month: u32 = date_parts.next()?.parse().ok()?;
    let day: u32 = date_parts.next()?.parse().ok()?;
    if date_parts.next().is_some() {
        return None;
    }
    // Зона: только UTC.
    let time = time
        .strip_suffix('Z')
        .or_else(|| time.strip_suffix("+00:00"))
        .unwrap_or(time);
    let time = time.split('.').next()?;
    let mut time_parts = time.split(':');
    let hour: u64 = time_parts.next()?.parse().ok()?;
    let minute: u64 = time_parts.next()?.parse().ok()?;
    let second: u64 = time_parts.next()?.parse().ok()?;
    if time_parts.next().is_some()
        || !(1..=12).contains(&month)
        || !(1..=31).contains(&day)
        || hour > 23
        || minute > 59
        || second > 60
    {
        return None;
    }
    let days = days_from_civil(year, month, day);
    let seconds = u64::try_from(days).ok()? * 86_400 + hour * 3600 + minute * 60 + second;
    UNIX_EPOCH.checked_add(Duration::from_secs(seconds))
}

/// Число дней от 1970-01-01 (алгоритм Howard Hinnant `days_from_civil`).
fn days_from_civil(year: i64, month: u32, day: u32) -> i64 {
    let year = if month <= 2 { year - 1 } else { year };
    let era = year.div_euclid(400);
    let yoe = year - era * 400;
    let month = i64::from(month);
    let mp = (month + 9) % 12;
    let doy = (153 * mp + 2) / 5 + i64::from(day) - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_service_account_addresses() {
        for good in [
            "publisher@test-project.iam.gserviceaccount.com",
            " test-project@appspot.gserviceaccount.com ",
            "123-compute@developer.gserviceaccount.com",
        ] {
            validate_service_account_email(good).unwrap();
        }
        for bad in [
            "",
            "user@example.com",
            "no-at-sign",
            "-x@p.iam.gserviceaccount.com",
            "a b@p.iam.gserviceaccount.com",
            "a@b@p.iam.gserviceaccount.com",
            "a@evilgserviceaccount.com",
        ] {
            let err = validate_service_account_email(bad).unwrap_err().to_string();
            assert!(
                err.contains("not a service account address"),
                "{bad}: {err}"
            );
        }
        assert_eq!(
            project_of_service_account("publisher@test-project.iam.gserviceaccount.com").as_deref(),
            Some("test-project")
        );
        assert_eq!(
            project_of_service_account("test-project@appspot.gserviceaccount.com").as_deref(),
            Some("test-project")
        );
        assert_eq!(
            project_of_service_account("1-compute@developer.gserviceaccount.com"),
            None
        );
    }

    #[test]
    fn builds_arguments_without_a_shell() {
        let fetcher = GcloudFetcher::new(
            "/opt/gcloud",
            "publisher@test-project.iam.gserviceaccount.com",
            &["https://a/x", "https://a/y"],
        )
        .unwrap();
        assert_eq!(
            fetcher.args(),
            [
                "auth",
                "print-access-token",
                "--impersonate-service-account=publisher@test-project.iam.gserviceaccount.com",
                "--scopes=https://a/x,https://a/y",
                "--format=json",
                "--quiet",
                "--verbosity=error"
            ]
        );
        assert!(!format!("{fetcher:?}").contains("publisher"));
        assert!(GcloudFetcher::new("gcloud", "a@p.iam.gserviceaccount.com", &[]).is_err());
        assert!(GcloudFetcher::new("gcloud", "a@p.iam.gserviceaccount.com", &["a,b"]).is_err());
        assert!(GcloudFetcher::new("gcloud", "a@p.iam.gserviceaccount.com", &["a b"]).is_err());
    }

    #[test]
    fn parses_json_and_plain_output() {
        let now = UNIX_EPOCH + Duration::from_secs(1_735_786_800); // 2025-01-02T03:00:00Z
        let json = br#"{"token": "ya29.json-token", "expiry": "2025-01-02T03:50:00Z"}"#;
        let fetched = parse_output(json, now).unwrap();
        assert_eq!(fetched.token.expose(), "ya29.json-token");
        assert_eq!(fetched.expires_in, Duration::from_secs(50 * 60));

        let other_keys =
            br#"{"access_token": "ya29.other", "token_expiry": "2025-01-02 03:10:00.5"}"#;
        let fetched = parse_output(other_keys, now).unwrap();
        assert_eq!(fetched.token.expose(), "ya29.other");
        assert_eq!(fetched.expires_in, Duration::from_secs(600));

        let fetched = parse_output(b"ya29.plain-token\n", now).unwrap();
        assert_eq!(fetched.token.expose(), "ya29.plain-token");
        assert_eq!(fetched.expires_in, ASSUMED_LIFETIME);
        let fetched = parse_output(br#""ya29.string""#, now).unwrap();
        assert_eq!(fetched.token.expose(), "ya29.string");

        // Срок в прошлом — нулевой срок, а не ошибка: кэш сразу попросит новый.
        let past = br#"{"token": "ya29.t", "expiry": "2020-01-01T00:00:00+00:00"}"#;
        assert_eq!(parse_output(past, now).unwrap().expires_in, Duration::ZERO);

        for bad in [&b""[..], b"{}", b"[1]", b"two words", b"{\"token\": \"\"}"] {
            let err = parse_output(bad, now).unwrap_err().to_string();
            assert!(err.contains("usable access token"), "{err}");
        }
    }

    #[test]
    fn parses_timestamps() {
        let at =
            |s: &str| parse_timestamp(s).map(|t| t.duration_since(UNIX_EPOCH).unwrap().as_secs());
        assert_eq!(at("1970-01-01T00:00:00Z"), Some(0));
        assert_eq!(at("2000-03-01T00:00:00Z"), Some(951_868_800));
        assert_eq!(at("2024-02-29T12:00:00.123456"), Some(1_709_208_000));
        for bad in [
            "",
            "2024-13-01T00:00:00Z",
            "2024-01-01",
            "2024-01-01T25:00:00",
            "x",
        ] {
            assert_eq!(at(bad), None, "{bad}");
        }
    }

    #[test]
    fn failures_get_hints_without_secrets() {
        let sa = "publisher@test-project.iam.gserviceaccount.com";
        let cases = [
            (
                "ERROR: (gcloud.auth.print-access-token) PERMISSION_DENIED: Permission \
                 'iam.serviceAccounts.getAccessToken' denied on resource",
                "Service Account Token Creator",
            ),
            (
                "ERROR: You do not currently have an active account selected. Please run:\n  \
                 $ gcloud auth login",
                "run `gcloud auth login`",
            ),
            (
                "ERROR: There was a problem refreshing your current auth tokens: \
                 Reauthentication failed. ya29.leaked-token-value",
                "run `gcloud auth login`",
            ),
            (
                "IAM Service Account Credentials API has not been used in project 1 before or \
                 it is disabled. Enable it by visiting iamcredentials.googleapis.com",
                "iamcredentials.googleapis.com",
            ),
            (
                "NOT_FOUND: Requested entity was not found.",
                "exists and is enabled",
            ),
            ("something else", "print-access-token"),
        ];
        for (stderr, hint) in cases {
            let text = describe_failure(sa, "exit status: 1", stderr);
            assert!(text.contains(hint), "{hint}: {text}");
            assert!(text.contains("exit status: 1"), "{text}");
            assert!(!text.contains("leaked-token"), "{text}");
        }
        let long = "x".repeat(2000);
        assert!(describe_failure(sa, "1", &long).len() < 1000);
    }

    /// Поддельный gcloud: shell-скрипт во временном каталоге.
    ///
    /// Файл пишет отдельный процесс `sh`, а не этот: если тест держит открытый
    /// на запись дескриптор скрипта, параллельный тест может в этот момент
    /// сделать fork и унаследовать его до exec, и запуск скрипта падает с
    /// «Text file busy» (ETXTBSY).
    #[cfg(unix)]
    fn fake_gcloud(dir: &Path, body: &str) -> PathBuf {
        use std::io::Write;
        use std::process::{Command, Stdio};
        let path = dir.join("gcloud");
        let mut child = Command::new("/bin/sh")
            .args(["-c", "cat > \"$1\" && chmod 755 \"$1\"", "sh"])
            .arg(&path)
            .stdin(Stdio::piped())
            .spawn()
            .unwrap();
        let mut stdin = child.stdin.take().unwrap();
        stdin
            .write_all(format!("#!/bin/sh\n{body}\n").as_bytes())
            .unwrap();
        drop(stdin);
        assert!(child.wait().unwrap().success());
        path
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn runs_a_fake_gcloud() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("args.txt");
        let body = format!(
            "printf '%s\\n' \"$@\" > '{log}'\n\
             printf '%s\\n' \"$CLOUDSDK_CORE_DISABLE_PROMPTS\" >> '{log}'\n\
             echo '{{\"token\": \"ya29.fake-gcloud-token\", \"expiry\": \"2999-01-01T00:00:00Z\"}}'",
            log = log.display()
        );
        let program = fake_gcloud(dir.path(), &body);
        let fetcher = GcloudFetcher::new(
            &program,
            "publisher@test-project.iam.gserviceaccount.com",
            &["https://www.googleapis.com/auth/androidpublisher"],
        )
        .unwrap();
        let fetched = fetcher.fetch().await.unwrap();
        assert_eq!(fetched.token.expose(), "ya29.fake-gcloud-token");
        assert!(fetched.expires_in > Duration::from_secs(3600));
        let logged = std::fs::read_to_string(&log).unwrap();
        let lines: Vec<&str> = logged.lines().collect();
        assert_eq!(&lines[..lines.len() - 1], fetcher.args());
        assert_eq!(lines.last(), Some(&"1"));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn reports_gcloud_failures() {
        let dir = tempfile::tempdir().unwrap();
        let sa = "publisher@test-project.iam.gserviceaccount.com";
        let scopes = ["https://www.googleapis.com/auth/androidpublisher"];

        let program = fake_gcloud(
            dir.path(),
            "echo 'ERROR: PERMISSION_DENIED: iam.serviceAccounts.getAccessToken \
             ya29.secret-in-stderr' >&2\nexit 1",
        );
        let err = GcloudFetcher::new(&program, sa, &scopes)
            .unwrap()
            .fetch()
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("Service Account Token Creator"), "{err}");
        assert!(!err.contains("secret-in-stderr"), "{err}");

        let err = GcloudFetcher::new(dir.path().join("missing"), sa, &scopes)
            .unwrap()
            .fetch()
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("was not found"), "{err}");
        assert!(err.contains("--gcloud <PATH>"), "{err}");

        let slow = dir.path().join("slow");
        std::fs::create_dir(&slow).unwrap();
        let program = fake_gcloud(&slow, "sleep 5");
        let err = GcloudFetcher::new(&program, sa, &scopes)
            .unwrap()
            .with_timeout(Duration::from_millis(200))
            .fetch()
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("did not finish"), "{err}");
    }

    #[cfg(unix)]
    #[test]
    fn checks_that_programs_are_executable() {
        let dir = tempfile::tempdir().unwrap();
        let program = fake_gcloud(dir.path(), "exit 0");
        assert!(is_executable(&program));
        std::fs::write(dir.path().join("plain"), "").unwrap();
        assert!(!is_executable(&dir.path().join("plain")));
    }
}
