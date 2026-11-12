//! Хранение JSON-ключей сервисных аккаунтов в системном хранилище.
//!
//! Каждый профиль (один профиль — один сервисный аккаунт, приглашённый в кабинет
//! разработчика Play Console) хранит свой ключ отдельной записью: сервис
//! [`KEYRING_SERVICE`], имя учётной записи — имя профиля. Значение записи — JSON-текст
//! ключа ([`ServiceAccountKey`]) или, для входа под своим Google-аккаунтом, JSON-текст
//! [`UserCredential`] (`type = authorized_user`: OAuth-клиент и refresh token);
//! несекретные настройки лежат в файле профилей CLI.
//!
//! На Windows ключ не помещается в одну запись Credential Manager паролем (UTF-16): там он
//! хранится байтами и при необходимости частями (модуль [`parts`]).
//!
//! Запасного файлового хранилища нет: если системное хранилище недоступно (Linux без
//! Secret Service), операции завершаются ошибкой [`AuthError::Unavailable`] с подсказкой.

use std::collections::HashMap;
use std::sync::{Mutex, MutexGuard};

use crate::key::ServiceAccountKey;
use crate::user_oauth::UserCredential;

#[cfg(any(windows, test))]
mod parts;

/// Имя сервиса записей в Keychain / Credential Manager / Secret Service.
pub const KEYRING_SERVICE: &str = "dev.filipov.play-console-mcp";

/// Системное хранилище на этой платформе — Secret Service (D-Bus). На Linux и BSD keyring
/// работает только через него, и «хранилище недоступно» там почти всегда означает, что в
/// сессии нет демона Secret Service.
const USES_SECRET_SERVICE: bool = cfg!(any(
    target_os = "linux",
    target_os = "freebsd",
    target_os = "openbsd"
));

/// Подсказка для Linux без Secret Service.
const SECRET_SERVICE_HINT: &str = "no Secret Service (org.freedesktop.secrets) is available \
on the D-Bus session bus. play-console-mcp stores service account keys only in the system \
keychain. Run it in a desktop session with a keyring daemon (GNOME Keyring, KDE Wallet, \
KeePassXC with Secret Service integration). On a headless machine start a session bus and an \
unlocked keyring first, for example: dbus-run-session -- sh, then inside it \
gnome-keyring-daemon --unlock --components=secrets (reads the keyring password from stdin)";

#[derive(Debug, thiserror::Error)]
pub enum AuthError {
    #[error(
        "no service account key is stored for profile `{profile}`; store one with \
         `play-console-mcp auth login --profile {profile} --key-file <service-account.json>`"
    )]
    NotFound { profile: String },
    /// В хранилище лежит значение, которое не является ключом сервисного аккаунта.
    #[error(
        "the value stored for profile `{profile}` is not a valid service account key; store \
         the key again with `play-console-mcp auth login --profile {profile} --key-file \
         <service-account.json>`"
    )]
    Corrupted { profile: String },
    /// В хранилище у профиля учётные данные другого вида (вход через OAuth-клиент вместо
    /// ключа сервисного аккаунта или наоборот).
    #[error(
        "profile `{profile}` stores {stored} in the system keychain, not {expected}; check the          profile with `play-console-mcp auth status --profile {profile}` or sign in again with          `play-console-mcp auth login --profile {profile}`"
    )]
    OtherKind {
        profile: String,
        stored: &'static str,
        expected: &'static str,
    },
    #[error("the system keychain is not available: {0}")]
    Unavailable(String),
    #[error("system keychain error: {0}")]
    Backend(String),
}

/// Учётные данные профиля в хранилище.
#[allow(clippy::large_enum_variant)]
#[derive(Debug, Clone, PartialEq)]
pub enum StoredCredential {
    ServiceAccount(ServiceAccountKey),
    User(UserCredential),
}

impl StoredCredential {
    /// Разбирает значение записи: `type = authorized_user` — вход через OAuth-клиент, иначе
    /// ключ сервисного аккаунта.
    fn parse(profile: &str, text: &str) -> Result<Self, AuthError> {
        let corrupted = || AuthError::Corrupted {
            profile: profile.to_owned(),
        };
        if UserCredential::is_user_credential(text) {
            UserCredential::parse(text)
                .map(Self::User)
                .map_err(|_| corrupted())
        } else {
            ServiceAccountKey::parse(text)
                .map(Self::ServiceAccount)
                .map_err(|_| corrupted())
        }
    }
}

const SERVICE_ACCOUNT_KEY: &str = "a service account key";
const USER_SIGN_IN: &str = "an OAuth sign-in of a Google account";

/// Хранилище ключей по профилям.
pub trait KeyStore: Send + Sync {
    /// Ключ сервисного аккаунта профиля.
    fn get(&self, profile: &str) -> Result<ServiceAccountKey, AuthError>;
    fn set(&self, profile: &str, key: &ServiceAccountKey) -> Result<(), AuthError>;
    fn delete(&self, profile: &str) -> Result<(), AuthError>;

    /// Учётные данные профиля любого вида. По умолчанию хранилище знает только ключи.
    fn get_credential(&self, profile: &str) -> Result<StoredCredential, AuthError> {
        self.get(profile).map(StoredCredential::ServiceAccount)
    }

    /// Сохраняет вход через OAuth-клиент, заменяя прежнюю запись профиля.
    fn set_user(&self, _profile: &str, _credential: &UserCredential) -> Result<(), AuthError> {
        Err(AuthError::Backend(
            "this key store cannot hold OAuth sign-ins".into(),
        ))
    }

    /// Вход через OAuth-клиент профиля.
    fn get_user(&self, profile: &str) -> Result<UserCredential, AuthError> {
        match self.get_credential(profile)? {
            StoredCredential::User(credential) => Ok(credential),
            StoredCredential::ServiceAccount(_) => Err(AuthError::OtherKind {
                profile: profile.to_owned(),
                stored: SERVICE_ACCOUNT_KEY,
                expected: USER_SIGN_IN,
            }),
        }
    }

    /// Есть ли запись у профиля. Значение наружу не возвращается; запись, которая не
    /// разбирается, или запись другого вида тоже считается существующей.
    fn contains(&self, profile: &str) -> Result<bool, AuthError> {
        match self.get_credential(profile) {
            Ok(_) | Err(AuthError::Corrupted { .. } | AuthError::OtherKind { .. }) => Ok(true),
            Err(AuthError::NotFound { .. }) => Ok(false),
            Err(err) => Err(err),
        }
    }
}

/// Ключ сервисного аккаунта из записи любого вида.
fn service_account_of(
    profile: &str,
    credential: StoredCredential,
) -> Result<ServiceAccountKey, AuthError> {
    match credential {
        StoredCredential::ServiceAccount(key) => Ok(key),
        StoredCredential::User(_) => Err(AuthError::OtherKind {
            profile: profile.to_owned(),
            stored: USER_SIGN_IN,
            expected: SERVICE_ACCOUNT_KEY,
        }),
    }
}

/// Хранилище на базе системного keyring (Keychain на macOS, Credential Manager на Windows,
/// Secret Service на Linux).
#[derive(Debug, Default, Clone, Copy)]
pub struct KeyringStore;

impl KeyringStore {
    fn entry(profile: &str) -> Result<keyring::Entry, AuthError> {
        keyring::Entry::new(KEYRING_SERVICE, profile).map_err(|err| map_error(profile, err))
    }
}

/// Переводит ошибку keyring в [`AuthError`]. Значение ключа в текст ошибки не попадает.
fn map_error(profile: &str, err: keyring::Error) -> AuthError {
    map_error_for(profile, err, USES_SECRET_SERVICE)
}

/// [`map_error`] с явной платформой: так подсказку для Secret Service можно проверить в
/// тестах на любой ОС.
fn map_error_for(profile: &str, err: keyring::Error, secret_service: bool) -> AuthError {
    match err {
        keyring::Error::NoEntry => AuthError::NotFound {
            profile: profile.to_owned(),
        },
        // `BadEncoding` содержит байты сохранённого значения — их не выводим.
        keyring::Error::BadEncoding(_) => AuthError::Corrupted {
            profile: profile.to_owned(),
        },
        // Нет сессионной шины D-Bus, нет демона Secret Service или хранилище заблокировано.
        keyring::Error::NoStorageAccess(details) | keyring::Error::PlatformFailure(details)
            if secret_service =>
        {
            AuthError::Unavailable(format!("{SECRET_SERVICE_HINT}. Details: {details}"))
        }
        keyring::Error::NoStorageAccess(details) => AuthError::Unavailable(details.to_string()),
        other => AuthError::Backend(other.to_string()),
    }
}

#[cfg(not(windows))]
impl KeyStore for KeyringStore {
    fn get(&self, profile: &str) -> Result<ServiceAccountKey, AuthError> {
        service_account_of(profile, self.get_credential(profile)?)
    }

    fn get_credential(&self, profile: &str) -> Result<StoredCredential, AuthError> {
        let password = zeroize::Zeroizing::new(
            Self::entry(profile)?
                .get_password()
                .map_err(|err| map_error(profile, err))?,
        );
        StoredCredential::parse(profile, &password)
    }

    fn set_user(&self, profile: &str, credential: &UserCredential) -> Result<(), AuthError> {
        let json = credential
            .to_json()
            .map_err(|err| AuthError::Backend(err.to_string()))?;
        Self::entry(profile)?
            .set_password(&json)
            .map_err(|err| map_error(profile, err))
    }

    fn set(&self, profile: &str, key: &ServiceAccountKey) -> Result<(), AuthError> {
        Self::entry(profile)?
            .set_password(key.expose_json())
            .map_err(|err| map_error(profile, err))
    }

    fn delete(&self, profile: &str) -> Result<(), AuthError> {
        Self::entry(profile)?
            .delete_credential()
            .map_err(|err| map_error(profile, err))
    }
}

/// Windows: запись профиля (ключ или вход через OAuth-клиент) байтами UTF-8, частями, если
/// не помещается в одну запись Credential Manager.
#[cfg(windows)]
impl KeyStore for KeyringStore {
    fn get(&self, profile: &str) -> Result<ServiceAccountKey, AuthError> {
        service_account_of(profile, self.get_credential(profile)?)
    }

    fn get_credential(&self, profile: &str) -> Result<StoredCredential, AuthError> {
        let text = parts::read_text(&parts::Credentials, profile)?;
        StoredCredential::parse(profile, &text)
    }

    fn set_user(&self, profile: &str, credential: &UserCredential) -> Result<(), AuthError> {
        let json = credential
            .to_json()
            .map_err(|err| AuthError::Backend(err.to_string()))?;
        parts::write_text(&parts::Credentials, profile, &json)
    }

    fn set(&self, profile: &str, key: &ServiceAccountKey) -> Result<(), AuthError> {
        parts::write_text(&parts::Credentials, profile, key.expose_json())
    }

    fn delete(&self, profile: &str) -> Result<(), AuthError> {
        parts::delete_key(&parts::Credentials, profile)
    }
}

/// Имя сервиса записей с секретами, которые создают инструменты сервера. Отдельно от
/// [`KEYRING_SERVICE`]: ключи сервисных аккаунтов и эти секреты не смешиваются, и
/// `auth logout` их не трогает.
pub const SECRETS_KEYRING_SERVICE: &str = "dev.filipov.play-console-mcp.secrets";

/// Хранилище секретов профиля в системном keyring: сервис [`SECRETS_KEYRING_SERVICE`],
/// учётная запись `<профиль>/<имя записи>`. Значения только записываются и проверяются на
/// наличие: наружу (в ответы инструментов) они не отдаются.
#[derive(Debug, Clone)]
pub struct KeyringVault {
    profile: String,
}

impl KeyringVault {
    pub fn new(profile: impl Into<String>) -> Self {
        Self {
            profile: profile.into(),
        }
    }

    /// Имя учётной записи keyring для записи `name`.
    pub fn account(&self, name: &str) -> String {
        format!("{}/{name}", self.profile)
    }

    fn entry(&self, name: &str) -> Result<(keyring::Entry, String), AuthError> {
        let account = self.account(name);
        let entry = keyring::Entry::new(SECRETS_KEYRING_SERVICE, &account)
            .map_err(|err| map_error(&account, err))?;
        Ok((entry, account))
    }

    /// Сохраняет значение записи, заменяя прежнее.
    pub fn store(&self, name: &str, value: &str) -> Result<(), AuthError> {
        let (entry, account) = self.entry(name)?;
        entry
            .set_password(value)
            .map_err(|err| map_error(&account, err))
    }

    /// Есть ли запись. Значение не возвращается.
    pub fn contains(&self, name: &str) -> Result<bool, AuthError> {
        let (entry, account) = self.entry(name)?;
        match entry.get_password() {
            Ok(value) => {
                drop(zeroize::Zeroizing::new(value));
                Ok(true)
            }
            Err(keyring::Error::NoEntry) => Ok(false),
            Err(keyring::Error::BadEncoding(_)) => Ok(true),
            Err(err) => Err(map_error(&account, err)),
        }
    }
}

/// Хранилище в памяти для тестов: системный keychain в автотестах не используется.
#[derive(Debug, Default)]
pub struct MemoryStore {
    keys: Mutex<HashMap<String, StoredCredential>>,
}

impl MemoryStore {
    pub fn new() -> Self {
        Self::default()
    }

    fn lock(&self) -> Result<MutexGuard<'_, HashMap<String, StoredCredential>>, AuthError> {
        self.keys
            .lock()
            .map_err(|_| AuthError::Backend("the in-memory key store is poisoned".into()))
    }
}

impl KeyStore for MemoryStore {
    fn get(&self, profile: &str) -> Result<ServiceAccountKey, AuthError> {
        service_account_of(profile, self.get_credential(profile)?)
    }

    fn get_credential(&self, profile: &str) -> Result<StoredCredential, AuthError> {
        self.lock()?
            .get(profile)
            .cloned()
            .ok_or_else(|| AuthError::NotFound {
                profile: profile.to_owned(),
            })
    }

    fn set(&self, profile: &str, key: &ServiceAccountKey) -> Result<(), AuthError> {
        self.lock()?.insert(
            profile.to_owned(),
            StoredCredential::ServiceAccount(key.clone()),
        );
        Ok(())
    }

    fn set_user(&self, profile: &str, credential: &UserCredential) -> Result<(), AuthError> {
        self.lock()?.insert(
            profile.to_owned(),
            StoredCredential::User(credential.clone()),
        );
        Ok(())
    }

    fn delete(&self, profile: &str) -> Result<(), AuthError> {
        self.lock()?
            .remove(profile)
            .map(|_| ())
            .ok_or_else(|| AuthError::NotFound {
                profile: profile.to_owned(),
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::key::testing::key_json;

    fn key(project: &str) -> ServiceAccountKey {
        let mut json = key_json();
        json["project_id"] = project.into();
        ServiceAccountKey::parse(&json.to_string()).unwrap()
    }

    #[test]
    fn memory_store_round_trip() {
        let store = MemoryStore::new();
        assert!(!store.contains("codex").unwrap());
        assert!(matches!(
            store.get("codex"),
            Err(AuthError::NotFound { profile }) if profile == "codex"
        ));

        let (k1, k2, k3) = (key("project-one"), key("project-two"), key("project-three"));
        store.set("codex", &k1).unwrap();
        store.set("claude-code", &k2).unwrap();
        assert_eq!(store.get("codex").unwrap(), k1);
        assert!(store.contains("claude-code").unwrap());

        store.set("codex", &k3).unwrap();
        assert_eq!(store.get("codex").unwrap(), k3);

        store.delete("codex").unwrap();
        assert!(!store.contains("codex").unwrap());
        assert!(matches!(
            store.delete("codex"),
            Err(AuthError::NotFound { .. })
        ));
        assert_eq!(store.get("claude-code").unwrap(), k2);
    }

    #[test]
    fn memory_store_keeps_user_sign_ins_apart_from_keys() {
        use crate::user_oauth::{OAuthClient, testing::client_file};
        let store = MemoryStore::new();
        let client = OAuthClient::parse_client_file(&client_file()).unwrap();
        let user = UserCredential::new(client, "test-refresh", vec!["scope-a".into()]).unwrap();
        store.set_user("me", &user).unwrap();
        assert!(store.contains("me").unwrap());
        assert_eq!(store.get_user("me").unwrap(), user);
        let err = store.get("me").unwrap_err();
        assert!(matches!(err, AuthError::OtherKind { .. }), "{err:?}");
        assert!(err.to_string().contains("OAuth sign-in"), "{err}");

        store.set("me", &key("project-one")).unwrap();
        assert!(matches!(
            store.get_user("me"),
            Err(AuthError::OtherKind { .. })
        ));
        assert!(matches!(
            store.get_credential("me").unwrap(),
            StoredCredential::ServiceAccount(_)
        ));
    }

    #[test]
    fn stored_values_are_told_apart_by_type() {
        use crate::user_oauth::{OAuthClient, testing::client_file};
        let client = OAuthClient::parse_client_file(&client_file()).unwrap();
        let user = UserCredential::new(client, "test-refresh", vec!["scope-a".into()]).unwrap();
        let json = user.to_json().unwrap();
        assert_eq!(
            StoredCredential::parse("p", &json).unwrap(),
            StoredCredential::User(user)
        );
        let key_text = key_json().to_string();
        assert!(matches!(
            StoredCredential::parse("p", &key_text).unwrap(),
            StoredCredential::ServiceAccount(_)
        ));
        assert!(matches!(
            StoredCredential::parse("p", "{\"type\":\"authorized_user\"}"),
            Err(AuthError::Corrupted { .. })
        ));
    }

    #[test]
    fn keyring_errors_are_mapped_without_values() {
        assert!(matches!(
            map_error("p", keyring::Error::NoEntry),
            AuthError::NotFound { profile } if profile == "p"
        ));
        let err = map_error("p", keyring::Error::BadEncoding(b"secret-bytes".to_vec()));
        assert!(matches!(err, AuthError::Corrupted { .. }), "{err:?}");
        assert!(!err.to_string().contains("secret"));
        let err = AuthError::NotFound {
            profile: "ci".into(),
        };
        assert!(err.to_string().contains("auth login --profile ci"), "{err}");
    }

    #[test]
    fn missing_secret_service_gets_a_hint() {
        let no_bus = || keyring::Error::PlatformFailure("no session bus".into());
        let err = map_error_for("p", no_bus(), true);
        assert!(matches!(err, AuthError::Unavailable(_)), "{err:?}");
        let text = err.to_string();
        assert!(text.contains("Secret Service"), "{text}");
        assert!(text.contains("dbus-run-session"), "{text}");
        assert!(text.contains("no session bus"), "{text}");

        let err = map_error_for("p", keyring::Error::NoStorageAccess("locked".into()), true);
        assert!(err.to_string().contains("Secret Service"), "{err}");

        // На macOS и Windows подсказки про D-Bus нет.
        let err = map_error_for("p", no_bus(), false);
        assert!(matches!(err, AuthError::Backend(_)), "{err:?}");
        assert!(!err.to_string().contains("Secret Service"), "{err}");
        let err = map_error_for("p", keyring::Error::NoStorageAccess("denied".into()), false);
        assert!(matches!(err, AuthError::Unavailable(_)), "{err:?}");
    }

    #[test]
    fn vault_accounts_are_per_profile() {
        let vault = KeyringVault::new("work");
        assert_eq!(vault.account("upload-session"), "work/upload-session");
        assert_ne!(SECRETS_KEYRING_SERVICE, KEYRING_SERVICE);
    }

    /// Проверка с настоящим системным хранилищем: запускать вручную (`cargo test -- --ignored`).
    #[test]
    #[ignore = "uses the real system keychain"]
    fn keyring_store_round_trip() {
        let store = KeyringStore;
        let profile = "play-console-mcp-test-profile";
        let _ = store.delete(profile);
        assert!(!store.contains(profile).unwrap());
        let value = key("test-project");
        store.set(profile, &value).unwrap();
        assert_eq!(store.get(profile).unwrap(), value);
        store.delete(profile).unwrap();
        assert!(!store.contains(profile).unwrap());
    }
}
