//! Профили: настройки в `~/.config/play-console-mcp/profiles.toml`, секреты — в системном
//! хранилище под именем профиля.
//!
//! Один профиль — один способ входа в кабинет разработчика Play Console (`type`):
//! - `service-account` (по умолчанию) — JSON-ключ сервисного аккаунта в системном хранилище;
//! - `gcloud` — gcloud impersonation сервисного аккаунта: в хранилище ничего, в профиле
//!   адрес сервисного аккаунта и путь к gcloud;
//! - `oauth` — свой Google-аккаунт через OAuth-клиент пользователя: в хранилище OAuth-клиент
//!   (client id и client secret), refresh token и выданные области, в профиле — только тип и
//!   проект клиента.
//!
//! В файле профилей нет ключей и других секретов: только адрес сервисного аккаунта и
//! проект (для `auth status`), путь к gcloud, пакеты и бакет отчётов по умолчанию и
//! настройки сервера ([`ProfileSettings::config`]): права, наборы, файлы пользовательских
//! инструментов и параметры запуска. Их меняет только `play-console-mcp ui`.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, bail};
use mcp_kit::ProfileAccess;
use mcp_kit::settings::{Limits, ProfileConfig};
use play_console_api::ServiceAccountKey;
use play_console_api::auth::{AuthError, KeyStore};
use serde::{Deserialize, Serialize};

use play_console_api::user_oauth::UserCredential;

use crate::credentials::{Credentials, GcloudAccount};

/// Переменная окружения, которая переопределяет каталог конфигурации (нужна для тестов).
pub const CONFIG_DIR_ENV: &str = "PLAY_CONSOLE_MCP_CONFIG_DIR";

/// Переменная окружения с именем профиля по умолчанию (только имя, не ключ).
pub const PROFILE_ENV: &str = "PLAY_CONSOLE_MCP_PROFILE";

/// Имя файла профилей в каталоге конфигурации.
pub const PROFILES_FILE: &str = "profiles.toml";

/// Профиль по умолчанию.
pub const DEFAULT_PROFILE: &str = "default";

/// Максимальная длина имени профиля.
const MAX_PROFILE_LEN: usize = 64;

/// Максимальная длина имени пакета Android.
const MAX_PACKAGE_LEN: usize = 255;

/// Способ входа профиля.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ProfileKind {
    /// JSON-ключ сервисного аккаунта в системном хранилище.
    #[default]
    ServiceAccount,
    /// gcloud impersonation сервисного аккаунта.
    Gcloud,
    /// Свой Google-аккаунт через OAuth-клиент пользователя (секреты в хранилище).
    Oauth,
}

impl ProfileKind {
    pub fn is_service_account(&self) -> bool {
        *self == Self::ServiceAccount
    }

    /// Значение `type` в `profiles.toml` и `auth status --json`.
    pub fn name(self) -> &'static str {
        match self {
            Self::ServiceAccount => "service-account",
            Self::Gcloud => "gcloud",
            Self::Oauth => "oauth",
        }
    }

    /// Название для вывода пользователю.
    pub fn describe(self) -> &'static str {
        match self {
            Self::ServiceAccount => "service account key",
            Self::Gcloud => "gcloud impersonation of a service account",
            Self::Oauth => "your Google account through your own OAuth client",
        }
    }
}

/// Настройки профиля. Ключа здесь нет.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ProfileSettings {
    /// Способ входа; для `service-account` не записывается (так файлы прежних версий
    /// читаются и пишутся без изменений).
    #[serde(
        rename = "type",
        skip_serializing_if = "ProfileKind::is_service_account"
    )]
    pub kind: ProfileKind,
    /// Адрес сервисного аккаунта: из ключа (`client_email`, для `auth status`) или тот,
    /// от имени которого gcloud выдаёт токены (профиль `gcloud`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub client_email: Option<String>,
    /// Проект Google Cloud сервисного аккаунта (`project_id`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub project_id: Option<String>,
    /// Путь к gcloud (профиль `gcloud`); без него gcloud ищется в `PATH`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub gcloud: Option<PathBuf>,
    /// Имена пакетов по умолчанию (`com.example.app`).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub packages: Vec<String>,
    /// Бакет отчётов Play Console в облачном хранилище (`pubsite_prod_rev_…`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reports_bucket: Option<String>,
    /// MCP-клиент, в котором `connect` зарегистрировал профиль (`claude-code`, `codex`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub client: Option<String>,
    /// Разрешены операции записи.
    pub allow_write: bool,
    /// Разрешены операции уровня удаления (подразумевает запись).
    pub allow_destructive: bool,
    /// Дополнительные каталоги для локальных файлов инструментов. Абсолютные пути.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub allow_path: Vec<PathBuf>,
    /// Включённые наборы инструментов; пустой список — наборы по умолчанию.
    pub toolsets: Vec<String>,
    /// Наборы инструментов включаются агентом по запросу.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub dynamic_toolsets: bool,
    /// Файлы пользовательских инструментов, кроме `tools.toml`. Абсолютные пути.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub tools_file: Vec<PathBuf>,
    /// Таймаут одного запроса к API, секунды.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub timeout: Option<u64>,
    /// Предел ответа агенту, байт.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_response_bytes: Option<usize>,
    /// Уровень или фильтр логов.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub log_level: Option<String>,
}

impl ProfileSettings {
    /// Новый профиль (`connect`, `auth login`): только чтение, наборы включает агент по
    /// запросу.
    pub fn new_profile() -> Self {
        Self {
            dynamic_toolsets: true,
            ..Self::default()
        }
    }

    /// Приводит права к действующему уровню: `allow_destructive` включает `allow_write`.
    pub fn normalized(mut self) -> Self {
        self.allow_write |= self.allow_destructive;
        self
    }

    /// Настройки сервера. Права на macOS действуют в пределах одобренных
    /// (см. [`mcp_kit::approval`]).
    pub fn config(&self) -> ProfileConfig {
        ProfileConfig {
            access: ProfileAccess::new(
                mcp_kit::AccessLevel::from_flags(self.allow_write, self.allow_destructive),
                self.allow_path.clone(),
            ),
            toolsets: self.toolsets.clone(),
            dynamic_toolsets: self.dynamic_toolsets,
            tools_file: self.tools_file.clone(),
            limits: Limits {
                timeout: self.timeout,
                max_response_bytes: self.max_response_bytes,
                log_level: self.log_level.clone(),
            },
        }
    }

    /// Записывает настройки сервера. Данные учётной записи не меняются.
    pub fn set_config(&mut self, config: &ProfileConfig) {
        let ProfileConfig {
            access,
            toolsets,
            dynamic_toolsets,
            tools_file,
            limits,
        } = config.clone();
        (self.allow_write, self.allow_destructive) = access.level.to_flags();
        self.allow_path = access.allow_path;
        self.toolsets = toolsets;
        self.dynamic_toolsets = dynamic_toolsets;
        self.tools_file = tools_file;
        self.timeout = limits.timeout;
        self.max_response_bytes = limits.max_response_bytes;
        self.log_level = limits.log_level;
    }

    /// Запоминает несекретные данные ключа: адрес сервисного аккаунта и проект. Профиль
    /// становится профилем ключа сервисного аккаунта.
    pub fn remember_key(&mut self, key: &ServiceAccountKey) {
        self.kind = ProfileKind::ServiceAccount;
        self.client_email = Some(key.client_email().as_str().to_owned());
        self.project_id = Some(key.project_id().as_str().to_owned());
        self.gcloud = None;
    }

    /// Профиль gcloud impersonation: адрес сервисного аккаунта, проект и путь к gcloud.
    pub fn remember_gcloud(&mut self, account: &GcloudAccount) {
        self.kind = ProfileKind::Gcloud;
        self.client_email = Some(account.service_account.clone());
        self.project_id = account.project();
        self.gcloud =
            (account.gcloud != GcloudAccount::default_program()).then(|| account.gcloud.clone());
    }

    /// Профиль входа через OAuth-клиент: адреса сервисного аккаунта нет, проект — проект
    /// OAuth-клиента. Секреты — в хранилище.
    pub fn remember_oauth(&mut self, credential: &UserCredential) {
        self.kind = ProfileKind::Oauth;
        self.client_email = None;
        self.project_id = credential.client().project_id().map(str::to_owned);
        self.gcloud = None;
    }

    /// Настройки gcloud impersonation профиля `gcloud`.
    pub fn gcloud_account(&self, profile: &str) -> anyhow::Result<GcloudAccount> {
        let Some(service_account) = self.client_email.clone() else {
            bail!(
                "profile `{profile}` uses gcloud impersonation but names no service account; \
                 run `play-console-mcp auth login --profile {profile} --impersonate \
                 <SERVICE_ACCOUNT_EMAIL>`"
            );
        };
        Ok(GcloudAccount {
            service_account,
            gcloud: self
                .gcloud
                .clone()
                .unwrap_or_else(GcloudAccount::default_program),
        })
    }
}

/// Проверяет имя пакета Android: не меньше двух частей через точку, каждая начинается с
/// буквы и состоит из букв, цифр и `_`.
pub fn validate_package(value: &str) -> anyhow::Result<String> {
    let value = value.trim();
    let valid = !value.is_empty()
        && value.len() <= MAX_PACKAGE_LEN
        && value.split('.').count() >= 2
        && value.split('.').all(|part| {
            part.chars().next().is_some_and(|c| c.is_ascii_alphabetic())
                && part.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
        });
    if !valid {
        bail!(
            "invalid package name `{value}`: expected an Android application ID like com.example.app"
        );
    }
    Ok(value.to_owned())
}

/// Проверяет имя бакета облачного хранилища (`gs://` в начале и `/` в конце убираются):
/// 3–222 символа из `a-z`, `0-9`, `-`, `_`, `.`, первый и последний — буква или цифра.
pub fn validate_bucket(value: &str) -> anyhow::Result<String> {
    let value = value.trim();
    let value = value
        .strip_prefix("gs://")
        .unwrap_or(value)
        .trim_end_matches('/');
    let edge_ok = |c: Option<char>| c.is_some_and(|c| c.is_ascii_lowercase() || c.is_ascii_digit());
    let valid = (3..=222).contains(&value.len())
        && value
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '-' | '_' | '.'))
        && edge_ok(value.chars().next())
        && edge_ok(value.chars().last());
    if !valid {
        bail!(
            "invalid reports bucket `{value}`: expected the Cloud Storage bucket shown in Play \
             Console (Download reports > Copy Cloud Storage URI), like pubsite_prod_rev_0123456789"
        );
    }
    Ok(value.to_owned())
}

/// Содержимое `profiles.toml`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct ProfilesDocument {
    profiles: BTreeMap<String, ProfileSettings>,
}

/// Файл профилей.
#[derive(Debug, Clone)]
pub struct ProfileRepo {
    path: PathBuf,
}

impl ProfileRepo {
    /// Файл профилей в каталоге `dir`.
    pub fn in_dir(dir: impl AsRef<Path>) -> Self {
        Self {
            path: dir.as_ref().join(PROFILES_FILE),
        }
    }

    /// Файл профилей в каталоге конфигурации пользователя.
    pub fn open_default() -> anyhow::Result<Self> {
        Ok(Self::in_dir(config_dir()?))
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    fn load(&self) -> anyhow::Result<ProfilesDocument> {
        let text = match fs::read_to_string(&self.path) {
            Ok(text) => text,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                return Ok(ProfilesDocument::default());
            }
            Err(err) => {
                return Err(err).with_context(|| format!("failed to read {}", self.path.display()));
            }
        };
        toml::from_str(&text).with_context(|| format!("failed to parse {}", self.path.display()))
    }

    fn save(&self, document: &ProfilesDocument) -> anyhow::Result<()> {
        if let Some(parent) = self.path.parent() {
            fs::create_dir_all(parent)
                .with_context(|| format!("failed to create {}", parent.display()))?;
        }
        let text = toml::to_string_pretty(document).context("failed to serialize profiles")?;
        fs::write(&self.path, text)
            .with_context(|| format!("failed to write {}", self.path.display()))
    }

    /// Настройки профиля, если он есть в файле.
    pub fn get(&self, name: &str) -> anyhow::Result<Option<ProfileSettings>> {
        Ok(self.load()?.profiles.remove(name))
    }

    /// Настройки профиля; если его нет в файле — по умолчанию (только чтение).
    pub fn settings(&self, name: &str) -> anyhow::Result<ProfileSettings> {
        validate_profile_name(name)?;
        Ok(self.get(name)?.unwrap_or_default())
    }

    /// Все профили файла по имени.
    pub fn list(&self) -> anyhow::Result<BTreeMap<String, ProfileSettings>> {
        Ok(self.load()?.profiles)
    }

    /// Создаёт или заменяет профиль. Права сохраняются нормализованными
    /// (см. [`ProfileSettings::normalized`]).
    pub fn upsert(&self, name: &str, settings: ProfileSettings) -> anyhow::Result<()> {
        validate_profile_name(name)?;
        let mut document = self.load()?;
        document
            .profiles
            .insert(name.to_owned(), settings.normalized());
        self.save(&document)
    }

    /// Удаляет профиль. Возвращает `true`, если профиль был.
    pub fn remove(&self, name: &str) -> anyhow::Result<bool> {
        let mut document = self.load()?;
        let removed = document.profiles.remove(name).is_some();
        if removed {
            self.save(&document)?;
        }
        Ok(removed)
    }
}

/// Каталог конфигурации: `PLAY_CONSOLE_MCP_CONFIG_DIR`, иначе `~/.config/play-console-mcp`.
///
/// На macOS тоже используется `~/.config`, а не `~/Library/Application Support`: так путь
/// одинаков на macOS и Linux. На Linux учитывается `XDG_CONFIG_HOME`, на Windows —
/// `%APPDATA%\play-console-mcp` (перемещаемый профиль пользователя).
pub fn config_dir() -> anyhow::Result<PathBuf> {
    if let Some(dir) = std::env::var_os(CONFIG_DIR_ENV).filter(|dir| !dir.is_empty()) {
        return Ok(PathBuf::from(dir));
    }
    let base = if cfg!(target_os = "macos") {
        dirs::home_dir().map(|home| home.join(".config"))
    } else {
        dirs::config_dir()
    };
    base.map(|base| base.join("play-console-mcp"))
        .context("cannot determine the user configuration directory")
}

/// Проверяет имя профиля. Имя попадает в аргументы команд MCP-клиентов, ключи TOML и имя
/// записи в keychain, поэтому допускаются только `[A-Za-z0-9._-]` и имя не начинается с `-`.
pub fn validate_profile_name(name: &str) -> anyhow::Result<()> {
    let valid_chars = name
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'));
    if name.is_empty() || name.len() > MAX_PROFILE_LEN || !valid_chars || name.starts_with('-') {
        bail!(
            "invalid profile name `{name}`: use 1-{MAX_PROFILE_LEN} characters from A-Z, a-z, 0-9, `.`, `_`, `-`, not starting with `-`"
        );
    }
    Ok(())
}

/// JSON-ключ сервисного аккаунта из учётных данных профиля `name`; у профилей без ключа —
/// понятная ошибка.
pub fn service_account_key<'a>(
    credentials: &'a Credentials,
    name: &str,
) -> anyhow::Result<&'a ServiceAccountKey> {
    match credentials {
        Credentials::ServiceAccount(key) => Ok(key),
        Credentials::Gcloud(account) => bail!(
            "profile `{name}` uses gcloud impersonation of {} and has no service account \
             key to pass on. Run gcloud with the same impersonation instead (for example \
             `gcloud --impersonate-service-account=<EMAIL> ...`), or use a profile with a \
             JSON key (`play-console-mcp auth login --profile <name> --key-file <PATH>`)",
            play_console_api::key::mask_email(&account.service_account)
        ),
        Credentials::OAuth(_) => bail!(
            "profile `{name}` signs in with your Google account through an OAuth client and \
             has no service account key to pass on. Use a profile with a JSON key \
             (`play-console-mcp auth login --profile <name> --key-file <PATH>`)"
        ),
    }
}

/// Учётные данные профиля с настройками `settings`: ключ — из системного хранилища.
/// Отсутствие ключа — понятная пользователю ошибка с подсказкой.
pub fn load_credentials(
    settings: &ProfileSettings,
    store: &dyn KeyStore,
    name: &str,
) -> anyhow::Result<Credentials> {
    if settings.kind == ProfileKind::Gcloud {
        // В хранилище у такого профиля ничего нет: к нему не обращаемся.
        return Ok(Credentials::Gcloud(settings.gcloud_account(name)?));
    }
    let oauth = settings.kind == ProfileKind::Oauth;
    let loaded = if oauth {
        store.get_user(name).map(Credentials::OAuth)
    } else {
        store.get(name).map(Credentials::ServiceAccount)
    };
    match loaded {
        Ok(credentials) => Ok(credentials),
        Err(AuthError::NotFound { .. }) if oauth => bail!(
            "profile `{name}` has no saved Google sign-in in the system keychain; sign in with \
             `play-console-mcp auth login --profile {name} --oauth-client <client_secret.json>`"
        ),
        Err(
            err @ (AuthError::NotFound { .. }
            | AuthError::Corrupted { .. }
            | AuthError::OtherKind { .. }),
        ) => Err(err.into()),
        Err(err) => {
            let what = if oauth {
                "the Google sign-in"
            } else {
                "the service account key"
            };
            Err(anyhow::Error::new(err).context(format!("cannot load {what} of profile `{name}`")))
        }
    }
}

#[cfg(test)]
mod tests {
    use play_console_api::auth::MemoryStore;

    use super::*;
    use crate::testing::{generated_key, user_credential};

    fn load(repo: &ProfileRepo, store: &MemoryStore, name: &str) -> anyhow::Result<Credentials> {
        load_credentials(&repo.settings(name)?, store, name)
    }

    #[test]
    fn oauth_profiles_load_the_sign_in_from_the_keychain() {
        let dir = tempfile::tempdir().unwrap();
        let repo = ProfileRepo::in_dir(dir.path());
        let store = MemoryStore::new();
        let credential = user_credential(play_console_api::oauth::SCOPES);
        let mut settings = ProfileSettings::default();
        settings.remember_oauth(&credential);
        repo.upsert("me", settings.clone()).unwrap();
        let text = fs::read_to_string(repo.path()).unwrap();
        assert!(text.contains("type = \"oauth\""), "{text}");
        assert!(!text.contains("refresh"), "{text}");
        assert!(!text.contains("secret"), "{text}");
        assert!(!text.contains("testclient"), "{text}");

        let err = load(&repo, &store, "me").unwrap_err().to_string();
        assert!(err.contains("--oauth-client"), "{err}");

        store.set_user("me", &credential).unwrap();
        let credentials = load(&repo, &store, "me").unwrap();
        assert!(matches!(&credentials, Credentials::OAuth(c) if *c == credential));
        assert!(service_account_key(&credentials, "me").is_err());
        assert_eq!(
            repo.settings("me").unwrap().project_id.as_deref(),
            Some("test-project")
        );

        // Профиль ключа, у которого в хранилище вход через OAuth-клиент, — понятная ошибка.
        store.set_user("sa", &credential).unwrap();
        let err = load(&repo, &store, "sa").unwrap_err().to_string();
        assert!(err.contains("OAuth sign-in"), "{err}");
    }

    fn sample() -> ProfileSettings {
        ProfileSettings {
            kind: ProfileKind::ServiceAccount,
            client_email: Some("publisher@test-project.iam.gserviceaccount.com".into()),
            project_id: Some("test-project".into()),
            gcloud: None,
            packages: vec!["com.example.app".into()],
            reports_bucket: Some("pubsite_prod_rev_0123456789".into()),
            client: Some("codex".into()),
            allow_write: true,
            allow_destructive: false,
            allow_path: vec![],
            toolsets: vec!["apps".into(), "releases".into()],
            dynamic_toolsets: true,
            tools_file: vec![],
            timeout: None,
            max_response_bytes: None,
            log_level: None,
        }
    }

    #[test]
    fn config_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let repo = ProfileRepo::in_dir(dir.path());
        let mut settings = sample();
        assert_eq!(settings.config().access.level, mcp_kit::AccessLevel::Write);
        let config = ProfileConfig {
            access: ProfileAccess::new(
                mcp_kit::AccessLevel::Destructive,
                vec![dir.path().join("files")],
            ),
            toolsets: vec!["vitals".into()],
            dynamic_toolsets: false,
            tools_file: vec![dir.path().join("my-tools.toml")],
            limits: Limits {
                timeout: Some(15),
                max_response_bytes: Some(4096),
                log_level: Some("play_console_mcp=debug".into()),
            },
        };
        settings.set_config(&config);
        assert!(settings.allow_write && settings.allow_destructive);
        repo.upsert("work", settings.clone()).unwrap();
        let text = fs::read_to_string(repo.path()).unwrap();
        for field in [
            "allow_path = [",
            "tools_file = [",
            "timeout = 15",
            "max_response_bytes = 4096",
            "log_level = \"play_console_mcp=debug\"",
        ] {
            assert!(text.contains(field), "{field}: {text}");
        }
        let loaded = repo.get("work").unwrap().unwrap();
        assert_eq!(loaded, settings);
        assert_eq!(loaded.config(), config);

        // Настройки по умолчанию убирают необязательные поля, учётная запись остаётся.
        settings.set_config(&ProfileConfig::default());
        repo.upsert("work", settings).unwrap();
        let text = fs::read_to_string(repo.path()).unwrap();
        for field in [
            "allow_path",
            "dynamic_toolsets",
            "tools_file",
            "timeout",
            "max_response_bytes",
            "log_level",
        ] {
            assert!(!text.contains(field), "{field}: {text}");
        }
        let account = |settings: ProfileSettings| ProfileSettings {
            allow_write: false,
            toolsets: vec![],
            dynamic_toolsets: false,
            ..settings
        };
        let loaded = repo.get("work").unwrap().unwrap();
        assert_eq!(loaded.config(), ProfileConfig::default());
        assert_eq!(loaded, account(sample()));
    }

    #[test]
    fn files_of_earlier_versions_are_read() {
        let dir = tempfile::tempdir().unwrap();
        let repo = ProfileRepo::in_dir(dir.path());
        let text = "[profiles.codex]
client_email = \"publisher@test-project.iam.gserviceaccount.com\"
project_id = \"test-project\"
packages = [\"com.example.app\"]
reports_bucket = \"pubsite_prod_rev_0123456789\"
client = \"codex\"
allow_write = true
allow_destructive = false
toolsets = [
    \"apps\",
    \"releases\",
]
dynamic_toolsets = true
";
        fs::write(repo.path(), text).unwrap();
        let settings = repo.get("codex").unwrap().unwrap();
        assert_eq!(settings, sample());
        // Без новых настроек файл пишется так же, как прежними версиями.
        repo.upsert("codex", settings).unwrap();
        assert_eq!(fs::read_to_string(repo.path()).unwrap(), text);
    }

    #[test]
    fn round_trip_in_temp_dir() {
        let dir = tempfile::tempdir().unwrap();
        let repo = ProfileRepo::in_dir(dir.path().join("nested"));
        assert_eq!(repo.get("codex").unwrap(), None);

        repo.upsert("codex", sample()).unwrap();
        repo.upsert(DEFAULT_PROFILE, ProfileSettings::default())
            .unwrap();
        assert_eq!(repo.get("codex").unwrap(), Some(sample()));
        assert_eq!(
            repo.get(DEFAULT_PROFILE).unwrap(),
            Some(ProfileSettings::default())
        );

        let text = fs::read_to_string(repo.path()).unwrap();
        assert!(text.contains("[profiles.codex]"), "{text}");
        assert!(text.contains("project_id = \"test-project\""), "{text}");
        assert!(text.contains("allow_write = true"), "{text}");
        assert!(text.contains("dynamic_toolsets = true"), "{text}");
        // Пустые необязательные поля не записываются.
        assert_eq!(text.matches("reports_bucket").count(), 1, "{text}");
        assert_eq!(text.matches("packages").count(), 1, "{text}");

        assert!(repo.remove("codex").unwrap());
        assert!(!repo.remove("codex").unwrap());
        assert_eq!(repo.get("codex").unwrap(), None);
        assert!(repo.get(DEFAULT_PROFILE).unwrap().is_some());
    }

    #[test]
    fn destructive_implies_write() {
        let dir = tempfile::tempdir().unwrap();
        let repo = ProfileRepo::in_dir(dir.path());
        fs::write(repo.path(), "[profiles.old]\nallow_destructive = true\n").unwrap();
        let old = repo.get("old").unwrap().unwrap();
        assert!(!old.allow_write);
        assert_eq!(old.config().access.level, mcp_kit::AccessLevel::Destructive);
        repo.upsert("old", old).unwrap();
        assert!(repo.get("old").unwrap().unwrap().allow_write);
    }

    #[test]
    fn rejects_unknown_fields() {
        let dir = tempfile::tempdir().unwrap();
        let repo = ProfileRepo::in_dir(dir.path());
        // Ключ в файле профилей не предусмотрен.
        fs::write(repo.path(), "[profiles.ci]\nprivate_key = \"x\"\n").unwrap();
        assert!(repo.get("ci").is_err());
    }

    #[test]
    fn validates_names_packages_and_buckets() {
        for good in ["default", "claude-code", "ci_1", "a.b"] {
            validate_profile_name(good).unwrap();
        }
        for bad in ["", "-x", "a b", "a/b", "проф", &"x".repeat(65)] {
            assert!(validate_profile_name(bad).is_err(), "{bad}");
        }
        assert_eq!(
            validate_package(" com.example.app ").unwrap(),
            "com.example.app"
        );
        validate_package("com.Example_1.app2").unwrap();
        for bad in [
            "",
            "app",
            "com..app",
            "com.1app",
            "com.example-app",
            "com.example.",
        ] {
            assert!(validate_package(bad).is_err(), "{bad}");
        }
        assert_eq!(
            validate_bucket("gs://pubsite_prod_rev_0123456789/").unwrap(),
            "pubsite_prod_rev_0123456789"
        );
        for bad in [
            "", "ab", "Bucket", "-bucket", "bucket-", "a b c", "gs://x/y",
        ] {
            assert!(validate_bucket(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn load_profile_requires_a_key() {
        let dir = tempfile::tempdir().unwrap();
        let repo = ProfileRepo::in_dir(dir.path());
        let store = MemoryStore::new();
        let err = load(&repo, &store, "codex").unwrap_err();
        assert!(
            err.to_string().contains("auth login --profile codex"),
            "{err}"
        );

        let key = generated_key("test-project");
        store.set("codex", &key).unwrap();
        repo.upsert("codex", sample()).unwrap();
        let credentials = load(&repo, &store, "codex").unwrap();
        assert_eq!(service_account_key(&credentials, "codex").unwrap(), &key);
        assert_eq!(repo.settings("codex").unwrap(), sample());
        assert_eq!(repo.settings("other").unwrap(), ProfileSettings::default());
        assert!(load(&repo, &store, "bad name").is_err());
    }

    #[test]
    fn gcloud_profiles_need_no_keychain() {
        let dir = tempfile::tempdir().unwrap();
        let repo = ProfileRepo::in_dir(dir.path());
        let store = MemoryStore::new();
        let account = GcloudAccount {
            service_account: "publisher@test-project.iam.gserviceaccount.com".into(),
            gcloud: PathBuf::from("/opt/google-cloud-sdk/bin/gcloud"),
        };
        let mut settings = sample();
        settings.remember_gcloud(&account);
        repo.upsert("work", settings).unwrap();
        let text = fs::read_to_string(repo.path()).unwrap();
        assert!(text.contains("type = \"gcloud\""), "{text}");
        assert!(
            text.contains("gcloud = \"/opt/google-cloud-sdk/bin/gcloud\""),
            "{text}"
        );
        let credentials = load(&repo, &store, "work").unwrap();
        assert!(matches!(&credentials, Credentials::Gcloud(a) if *a == account));
        assert_eq!(
            repo.settings("work").unwrap().project_id.as_deref(),
            Some("test-project")
        );
        let err = service_account_key(&credentials, "work")
            .unwrap_err()
            .to_string();
        assert!(err.contains("gcloud impersonation"), "{err}");

        // Без пути gcloud ищется в PATH; обратно в профиль ключа — без пути к gcloud.
        let mut settings = repo.get("work").unwrap().unwrap();
        settings.remember_gcloud(&GcloudAccount {
            gcloud: GcloudAccount::default_program(),
            ..account
        });
        assert_eq!(settings.gcloud, None);
        settings.remember_key(&generated_key("test-project"));
        assert_eq!(settings.kind, ProfileKind::ServiceAccount);
        repo.upsert("work", settings).unwrap();
        assert!(!fs::read_to_string(repo.path()).unwrap().contains("type"));

        // Профиль gcloud без адреса — ошибка с подсказкой.
        fs::write(repo.path(), "[profiles.broken]\ntype = \"gcloud\"\n").unwrap();
        let err = load(&repo, &store, "broken").unwrap_err();
        assert!(err.to_string().contains("--impersonate"), "{err}");
    }
}
