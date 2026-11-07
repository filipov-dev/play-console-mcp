//! Профили: настройки в `~/.config/play-console-mcp/profiles.toml`, JSON-ключ сервисного
//! аккаунта — в системном хранилище под именем профиля.
//!
//! Один профиль — один сервисный аккаунт, приглашённый в кабинет разработчика Play Console.
//! В файле профилей нет ключей и других секретов: только адрес сервисного аккаунта и
//! проект (для `auth status`), пакеты и бакет отчётов по умолчанию и настройки доступа.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, bail};
use play_console_api::ServiceAccountKey;
use play_console_api::auth::{AuthError, KeyStore};
use serde::{Deserialize, Serialize};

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

/// Настройки профиля. Ключа здесь нет.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ProfileSettings {
    /// Адрес сервисного аккаунта из ключа (`client_email`), для `auth status`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub client_email: Option<String>,
    /// Проект Google Cloud сервисного аккаунта (`project_id`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub project_id: Option<String>,
    /// Имена пакетов по умолчанию (`com.example.app`).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub packages: Vec<String>,
    /// Бакет отчётов Play Console в облачном хранилище (`pubsite_prod_rev_…`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reports_bucket: Option<String>,
    /// MCP-клиент, в котором `connect` зарегистрировал профиль (`claude-code`, `codex`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub client: Option<String>,
    /// Разрешены операции записи (`serve --allow-write`).
    pub allow_write: bool,
    /// Разрешены операции уровня удаления (`serve --allow-destructive`).
    pub allow_destructive: bool,
    /// Включённые наборы инструментов (`serve --toolsets`); пустой список — набор по умолчанию.
    pub toolsets: Vec<String>,
    /// Наборы инструментов включаются агентом по запросу (`serve --dynamic-toolsets`).
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub dynamic_toolsets: bool,
}

impl ProfileSettings {
    /// Действующее разрешение на запись: удаление подразумевает запись.
    pub fn writes_allowed(&self) -> bool {
        self.allow_write || self.allow_destructive
    }

    /// Приводит флаги доступа к действующему уровню: `allow_destructive` включает `allow_write`.
    pub fn normalized(mut self) -> Self {
        self.allow_write = self.writes_allowed();
        self
    }

    /// Запоминает несекретные данные ключа: адрес сервисного аккаунта и проект.
    pub fn remember_key(&mut self, key: &ServiceAccountKey) {
        self.client_email = Some(key.client_email().as_str().to_owned());
        self.project_id = Some(key.project_id().as_str().to_owned());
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

    /// Создаёт или заменяет профиль. Флаги доступа сохраняются нормализованными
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
/// одинаков на macOS и Linux. На Linux учитывается `XDG_CONFIG_HOME`.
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

/// Профиль, готовый к работе: настройки и ключ сервисного аккаунта. `Debug` ключа скрыт
/// (см. [`ServiceAccountKey`]).
// Загрузку профиля целиком используют `serve` и `key exec`; `auth status` проверяет части
// профиля по отдельности, чтобы показать каждую проблему.
#[derive(Debug, Clone)]
pub struct Profile {
    // Настройки читает `serve`; `key exec` нужен только ключ.
    pub settings: ProfileSettings,
    pub key: ServiceAccountKey,
}

/// Загружает профиль: настройки из `profiles.toml` (если есть) и ключ из системного
/// хранилища. Отсутствие ключа — понятная пользователю ошибка с подсказкой.
pub fn load_profile_with(
    repo: &ProfileRepo,
    store: &dyn KeyStore,
    name: &str,
) -> anyhow::Result<Profile> {
    validate_profile_name(name)?;
    let settings = repo.get(name)?.unwrap_or_default();
    let key = match store.get(name) {
        Ok(key) => key,
        Err(err @ (AuthError::NotFound { .. } | AuthError::Corrupted { .. })) => {
            return Err(err.into());
        }
        Err(err) => {
            return Err(anyhow::Error::new(err).context(format!(
                "cannot load the service account key of profile `{name}`"
            )));
        }
    };
    Ok(Profile { settings, key })
}

#[cfg(test)]
mod tests {
    use play_console_api::auth::MemoryStore;

    use super::*;
    use crate::testing::generated_key;

    fn sample() -> ProfileSettings {
        ProfileSettings {
            client_email: Some("publisher@test-project.iam.gserviceaccount.com".into()),
            project_id: Some("test-project".into()),
            packages: vec!["com.example.app".into()],
            reports_bucket: Some("pubsite_prod_rev_0123456789".into()),
            client: Some("codex".into()),
            allow_write: true,
            allow_destructive: false,
            toolsets: vec!["apps".into(), "releases".into()],
            dynamic_toolsets: true,
        }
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
        assert!(old.writes_allowed());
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
        let err = load_profile_with(&repo, &store, "codex").unwrap_err();
        assert!(
            err.to_string().contains("auth login --profile codex"),
            "{err}"
        );

        let key = generated_key("test-project");
        store.set("codex", &key).unwrap();
        repo.upsert("codex", sample()).unwrap();
        let profile = load_profile_with(&repo, &store, "codex").unwrap();
        assert_eq!(profile.settings, sample());
        assert_eq!(profile.key, key);
        assert!(load_profile_with(&repo, &store, "bad name").is_err());
    }
}
