//! JSON-ключ сервисного аккаунта Google Cloud.
//!
//! Ключ — JSON-файл, который выдаёт Google Cloud Console (IAM > Service accounts > Keys >
//! Add key > JSON): `type = service_account`, `client_email`, `private_key` (RSA в PEM
//! PKCS#8), `private_key_id`, `project_id`, `token_uri` и несекретные поля (`client_id`,
//! `auth_uri`, ...). Он хранится в системном хранилище ([`crate::auth`]), в память процесса
//! попадает только как [`ServiceAccountKey`]: его `Debug` не раскрывает ни ключ, ни адрес
//! сервисного аккаунта, а память JSON-текста и PEM затирается при освобождении.
//!
//! `client_email`, `private_key_id` и `project_id` секретами не являются, но относятся к
//! конкретному кабинету, поэтому их `Debug` тоже скрыт: они не должны попадать в логи.
//! Показывать их можно только пользователю в его терминале (`auth status`, в маске).
//!
//! Тексты ошибок разбора не содержат ни ключа, ни значений полей: ошибки JSON сводятся к
//! виду ошибки и позиции.

use std::fmt;

use rsa::pkcs1v15::SigningKey;
use rsa::pkcs8::DecodePrivateKey;
use rsa::sha2::Sha256;
use rsa::traits::PublicKeyParts;
use serde::Deserialize;
use zeroize::{Zeroize, Zeroizing};

/// Предел размера JSON-ключа. Настоящий ключ — около 2,4 КБ.
pub const MAX_KEY_FILE_BYTES: usize = 16 * 1024;

/// Хост, на котором Google выпускает access token для сервисных аккаунтов.
pub const TOKEN_HOST: &str = "oauth2.googleapis.com";

/// Адрес обмена JWT на access token (`token_uri` и claim `aud`).
pub const TOKEN_URL: &str = "https://oauth2.googleapis.com/token";

/// Единственный поддерживаемый `universe_domain` (Google Cloud без суверенных облаков).
pub const UNIVERSE_DOMAIN: &str = "googleapis.com";

/// Минимальный размер ключа RSA в битах. Google выдаёт ключи 2048 бит.
const MIN_RSA_BITS: usize = 2048;

/// Первая строка PEM-блока PKCS#8.
const PEM_BEGIN: &str = concat!("-----", "BEGIN PRIVATE KEY", "-----");
/// Последняя строка PEM-блока PKCS#8.
const PEM_END: &str = concat!("-----", "END PRIVATE KEY", "-----");

/// Пределы длины полей.
const MAX_EMAIL_LEN: usize = 254;
const MAX_ID_LEN: usize = 128;

/// Ошибки разбора ключа. Тексты не содержат ни ключа, ни его частей, ни значений полей.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum KeyError {
    #[error(
        "the service account key is not valid: {0}. Expected the JSON key file of a Google \
         Cloud service account (Google Cloud console > IAM & Admin > Service accounts > Keys > \
         Add key > Create new key > JSON)"
    )]
    Invalid(String),
    /// Системные часы раньше 1970 года: JWT с такими `iat`/`exp` не выпустить.
    #[error("the system clock is set before 1970, cannot sign a JWT")]
    Clock,
    /// Подпись RS256 не удалась (на корректном ключе не случается).
    #[error("could not sign the JWT with the service account key: {0}")]
    Sign(String),
}

fn invalid(reason: impl Into<String>) -> KeyError {
    KeyError::Invalid(reason.into())
}

/// Адрес сервисного аккаунта (`client_email`), например
/// `publisher@my-project.iam.gserviceaccount.com`. `Debug` скрыт.
#[derive(Clone, PartialEq, Eq)]
pub struct ClientEmail(String);

impl ClientEmail {
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// Адрес в маске для вывода пользователю: первые два символа имени и домен
    /// (`pu***@my-project.iam.gserviceaccount.com`).
    pub fn masked(&self) -> String {
        mask_email(&self.0)
    }
}

impl fmt::Debug for ClientEmail {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("ClientEmail(***)")
    }
}

/// Маска адреса: первые два символа имени, `***` и домен. Без `@` — только `***`.
pub fn mask_email(email: &str) -> String {
    match email.split_once('@') {
        Some((local, domain)) => {
            let visible: String = local.chars().take(2).collect();
            format!("{visible}***@{domain}")
        }
        None => "***".to_owned(),
    }
}

/// Идентификатор проекта Google Cloud (`project_id`). `Debug` скрыт.
#[derive(Clone, PartialEq, Eq)]
pub struct ProjectId(String);

impl ProjectId {
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for ProjectId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("ProjectId(***)")
    }
}

/// Идентификатор ключа (`private_key_id`, заголовок `kid` JWT). `Debug` скрыт.
#[derive(Clone, PartialEq, Eq)]
pub struct PrivateKeyId(String);

impl PrivateKeyId {
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for PrivateKeyId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("PrivateKeyId(***)")
    }
}

/// Поля JSON-ключа, нужные для проверки. Остальные поля игнорируются, но сохраняются в
/// исходном тексте ([`ServiceAccountKey::expose_json`]).
#[derive(Deserialize)]
struct RawKey {
    #[serde(rename = "type")]
    kind: Option<String>,
    project_id: Option<String>,
    private_key_id: Option<String>,
    private_key: Option<String>,
    client_email: Option<String>,
    token_uri: Option<String>,
    universe_domain: Option<String>,
}

impl Drop for RawKey {
    fn drop(&mut self) {
        if let Some(pem) = &mut self.private_key {
            pem.zeroize();
        }
    }
}

/// Проверенный JSON-ключ сервисного аккаунта с ключом подписи RS256.
///
/// Создаётся только через [`ServiceAccountKey::parse`]. `Debug` не раскрывает ни ключ, ни
/// адрес, ни идентификаторы; память JSON-текста, PEM и ключа подписи затирается при
/// освобождении.
#[derive(Clone)]
pub struct ServiceAccountKey {
    json: Zeroizing<String>,
    private_key_pem: Zeroizing<String>,
    client_email: ClientEmail,
    project_id: ProjectId,
    private_key_id: PrivateKeyId,
    signing_key: SigningKey<Sha256>,
}

impl ServiceAccountKey {
    /// Разбирает и проверяет JSON-ключ: тип `service_account`, адрес, идентификаторы,
    /// `token_uri` только на [`TOKEN_HOST`], приватный ключ RSA (не меньше 2048 бит) в PEM
    /// PKCS#8. Текст хранится без BOM и пробелов по краям.
    pub fn parse(text: &str) -> Result<Self, KeyError> {
        if text.len() > MAX_KEY_FILE_BYTES {
            return Err(invalid(format!(
                "the file is larger than {MAX_KEY_FILE_BYTES} bytes"
            )));
        }
        let json = Zeroizing::new(text.trim_start_matches('\u{feff}').trim().to_owned());
        if json.contains(PEM_BEGIN) && !json.starts_with('{') {
            return Err(invalid(
                "the file is a PEM private key, not the JSON key file of a service account",
            ));
        }
        let mut raw: RawKey = serde_json::from_str(&json).map_err(describe_json_error)?;

        match raw.kind.as_deref() {
            Some("service_account") => {}
            Some("authorized_user") => {
                return Err(invalid(
                    "it is a user credential (`type: authorized_user`, created by `gcloud auth \
                     application-default login`), not a service account key",
                ));
            }
            Some("external_account" | "external_account_authorized_user") => {
                return Err(invalid(
                    "it is a workload identity federation configuration (`type: \
                     external_account`); only service account keys are supported",
                ));
            }
            Some("impersonated_service_account") => {
                return Err(invalid(
                    "it is an impersonation configuration (`type: \
                     impersonated_service_account`), not a service account key",
                ));
            }
            Some(_) => return Err(invalid("the `type` field is not `service_account`")),
            None => return Err(invalid("the `type` field is missing")),
        }

        let client_email = parse_client_email(raw.client_email.as_deref())?;
        let private_key_id = parse_private_key_id(raw.private_key_id.as_deref())?;
        let project_id = parse_project_id(raw.project_id.as_deref())?;
        check_token_uri(raw.token_uri.as_deref())?;
        if let Some(domain) = raw.universe_domain.as_deref()
            && domain != UNIVERSE_DOMAIN
        {
            return Err(invalid(format!(
                "`universe_domain` must be `{UNIVERSE_DOMAIN}`; other Google Cloud universes \
                 are not supported"
            )));
        }

        let pem = Zeroizing::new(raw.private_key.take().unwrap_or_default());
        let (private_key_pem, signing_key) = parse_private_key(&pem)?;
        Ok(Self {
            json,
            private_key_pem,
            client_email,
            project_id,
            private_key_id,
            signing_key,
        })
    }

    /// Адрес сервисного аккаунта (`iss` JWT).
    pub fn client_email(&self) -> &ClientEmail {
        &self.client_email
    }

    pub fn project_id(&self) -> &ProjectId {
        &self.project_id
    }

    pub fn private_key_id(&self) -> &PrivateKeyId {
        &self.private_key_id
    }

    /// Адрес обмена JWT на токен. В ключе он может быть только этим ([`TOKEN_URL`]).
    pub fn token_uri(&self) -> &'static str {
        TOKEN_URL
    }

    /// Исходный JSON-текст ключа. Использовать только для записи в системное хранилище и
    /// передачи ключа дочерней команде (`key exec`); не выводить и не логировать.
    pub fn expose_json(&self) -> &str {
        &self.json
    }

    /// PEM-текст приватного ключа. Нужен только маскировщику вывода `key exec`; не выводить.
    pub fn expose_private_key_pem(&self) -> &str {
        &self.private_key_pem
    }

    pub(crate) fn signing_key(&self) -> &SigningKey<Sha256> {
        &self.signing_key
    }
}

impl PartialEq for ServiceAccountKey {
    fn eq(&self, other: &Self) -> bool {
        self.json == other.json
    }
}

impl Eq for ServiceAccountKey {}

impl fmt::Debug for ServiceAccountKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ServiceAccountKey")
            .field("client_email", &self.client_email)
            .field("project_id", &self.project_id)
            .field("private_key_id", &self.private_key_id)
            .finish_non_exhaustive()
    }
}

/// Описание ошибки JSON без фрагментов текста: только вид и позиция.
fn describe_json_error(err: serde_json::Error) -> KeyError {
    use serde_json::error::Category;
    let what = match err.classify() {
        Category::Syntax | Category::Eof | Category::Io => "it is not valid JSON",
        Category::Data => "it is not a JSON object with string fields",
    };
    invalid(format!(
        "{what} (line {}, column {})",
        err.line(),
        err.column()
    ))
}

fn is_plain(value: &str) -> bool {
    value
        .chars()
        .all(|c| c.is_ascii_graphic() && c != '"' && c != '\\')
}

fn parse_client_email(value: Option<&str>) -> Result<ClientEmail, KeyError> {
    let value = value
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .ok_or_else(|| invalid("the `client_email` field is missing"))?;
    let valid = value.len() <= MAX_EMAIL_LEN
        && is_plain(value)
        && value.matches('@').count() == 1
        && value
            .split_once('@')
            .is_some_and(|(local, domain)| !local.is_empty() && domain.contains('.'));
    if !valid {
        return Err(invalid("`client_email` is not an email address"));
    }
    Ok(ClientEmail(value.to_owned()))
}

fn parse_private_key_id(value: Option<&str>) -> Result<PrivateKeyId, KeyError> {
    let value = value
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .ok_or_else(|| invalid("the `private_key_id` field is missing"))?;
    if value.len() > MAX_ID_LEN || !value.chars().all(|c| c.is_ascii_alphanumeric()) {
        return Err(invalid(
            "`private_key_id` must consist of letters and digits",
        ));
    }
    Ok(PrivateKeyId(value.to_owned()))
}

fn parse_project_id(value: Option<&str>) -> Result<ProjectId, KeyError> {
    let value = value
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .ok_or_else(|| invalid("the `project_id` field is missing"))?;
    // Обычный ID — `[a-z][a-z0-9-]{4,28}[a-z0-9]`; у проектов в домене организации бывает
    // префикс `example.com:`.
    let valid = value.len() <= MAX_ID_LEN
        && value
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '-' | '.' | ':'));
    if !valid {
        return Err(invalid("`project_id` is not a Google Cloud project ID"));
    }
    Ok(ProjectId(value.to_owned()))
}

/// `token_uri` принимается только `https://oauth2.googleapis.com/token`: иначе подписанный
/// JWT ушёл бы на чужой хост. Отсутствие поля — значение по умолчанию.
fn check_token_uri(value: Option<&str>) -> Result<(), KeyError> {
    let Some(value) = value.map(str::trim) else {
        return Ok(());
    };
    let reject = || {
        invalid(format!(
            "`token_uri` must be {TOKEN_URL}; tokens are requested only from {TOKEN_HOST}"
        ))
    };
    let url = url::Url::parse(value).map_err(|_| reject())?;
    let host_ok = url
        .host_str()
        .is_some_and(|host| host.eq_ignore_ascii_case(TOKEN_HOST));
    let valid = url.scheme() == "https"
        && host_ok
        && url.port().is_none_or(|port| port == 443)
        && url.username().is_empty()
        && url.password().is_none()
        && url.path() == "/token"
        && url.query().is_none()
        && url.fragment().is_none();
    if valid { Ok(()) } else { Err(reject()) }
}

/// Проверяет PEM PKCS#8 с ключом RSA. Возвращает нормализованный PEM и ключ подписи.
fn parse_private_key(pem: &str) -> Result<(Zeroizing<String>, SigningKey<Sha256>), KeyError> {
    let normalized = Zeroizing::new(pem.replace("\r\n", "\n"));
    let trimmed = normalized.trim();
    if trimmed.is_empty() {
        return Err(invalid("the `private_key` field is missing"));
    }
    if trimmed.contains("ENCRYPTED PRIVATE KEY") {
        return Err(invalid("`private_key` is encrypted with a password"));
    }
    if trimmed.contains("BEGIN RSA PRIVATE KEY") {
        return Err(invalid(
            "`private_key` is in PKCS#1 format (`BEGIN RSA PRIVATE KEY`), not PKCS#8",
        ));
    }
    if !trimmed.starts_with(PEM_BEGIN) || !trimmed.ends_with(PEM_END) {
        return Err(invalid(
            "`private_key` is not a single PEM block `PRIVATE KEY`",
        ));
    }
    if trimmed.matches(PEM_BEGIN).count() != 1 {
        return Err(invalid("`private_key` contains more than one key"));
    }
    let pem = Zeroizing::new(format!("{trimmed}\n"));
    // Описание ошибки разбора — только вид ошибки ASN.1/PEM, без байтов ключа.
    let key = rsa::PrivateKey::from_pkcs8_pem(&pem)
        .map_err(|err| invalid(format!("`private_key` is not an RSA PKCS#8 key ({err})")))?;
    let bits = key.size() * 8;
    if bits < MIN_RSA_BITS {
        return Err(invalid(format!(
            "`private_key` is a {bits}-bit RSA key; at least {MIN_RSA_BITS} bits are required"
        )));
    }
    Ok((pem, SigningKey::<Sha256>::new(key)))
}

#[cfg(test)]
pub(crate) mod testing {
    use std::sync::OnceLock;

    use rsa::pkcs8::{EncodePrivateKey, LineEnding};
    use serde_json::json;

    /// Один ключ RSA 2048 на процесс тестов: генерация занимает заметное время.
    pub fn rsa_key() -> &'static rsa::PrivateKey {
        static KEY: OnceLock<rsa::PrivateKey> = OnceLock::new();
        KEY.get_or_init(<rsa::PrivateKey as rsa::Generate>::generate)
    }

    pub fn pem() -> String {
        rsa_key().to_pkcs8_pem(LineEnding::LF).unwrap().to_string()
    }

    /// JSON-ключ с фиктивными адресом и проектом и ключом, сгенерированным в тесте.
    pub fn key_json() -> serde_json::Value {
        json!({
            "type": "service_account",
            "project_id": "test-project",
            "private_key_id": "0123456789abcdef0123456789abcdef01234567",
            "private_key": pem(),
            "client_email": "publisher@test-project.iam.gserviceaccount.com",
            "client_id": "100000000000000000000",
            "auth_uri": "https://accounts.google.com/o/oauth2/auth",
            "token_uri": "https://oauth2.googleapis.com/token",
            "universe_domain": "googleapis.com"
        })
    }
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};

    use super::testing::{key_json, pem};
    use super::*;

    fn with(field: &str, value: Value) -> String {
        let mut key = key_json();
        key[field] = value;
        key.to_string()
    }

    fn without(field: &str) -> String {
        let mut key = key_json();
        key.as_object_mut().unwrap().remove(field);
        key.to_string()
    }

    #[test]
    fn parses_service_account_key() {
        let text = format!(
            "\u{feff}  {}\n",
            serde_json::to_string_pretty(&key_json()).unwrap()
        );
        let key = ServiceAccountKey::parse(&text).unwrap();
        assert_eq!(
            key.client_email().as_str(),
            "publisher@test-project.iam.gserviceaccount.com"
        );
        assert_eq!(key.project_id().as_str(), "test-project");
        assert_eq!(
            key.private_key_id().as_str(),
            "0123456789abcdef0123456789abcdef01234567"
        );
        assert_eq!(key.token_uri(), TOKEN_URL);
        assert_eq!(
            key.expose_json(),
            text.trim_start_matches('\u{feff}').trim()
        );
        assert_eq!(key.expose_private_key_pem(), pem());
        // Без token_uri и universe_domain — значения по умолчанию.
        let mut minimal = key_json();
        let object = minimal.as_object_mut().unwrap();
        object.remove("token_uri");
        object.remove("universe_domain");
        ServiceAccountKey::parse(&minimal.to_string()).unwrap();
        // CRLF в PEM приводится к LF.
        ServiceAccountKey::parse(&with("private_key", json!(pem().replace('\n', "\r\n")))).unwrap();
    }

    #[test]
    fn masks_email() {
        assert_eq!(
            mask_email("publisher@test-project.iam.gserviceaccount.com"),
            "pu***@test-project.iam.gserviceaccount.com"
        );
        assert_eq!(mask_email("a@b.c"), "a***@b.c");
        assert_eq!(mask_email("nope"), "***");
    }

    #[test]
    fn rejects_other_texts_without_echoing_them() {
        let pem = pem();
        let body_line = pem.lines().nth(1).unwrap().to_owned();
        let broken_pem = pem.replace(&body_line, &body_line.chars().rev().collect::<String>());
        let pkcs1 = concat!(
            "-----",
            "BEGIN RSA PRIVATE KEY-----\nAAAA\n-----",
            "END RSA PRIVATE KEY-----\n"
        );
        let cases: Vec<(String, &str)> = vec![
            (String::new(), "not valid JSON"),
            ("{\"type\": ".into(), "not valid JSON"),
            (pem.clone(), "PEM private key"),
            ("[1, 2]".into(), "JSON object"),
            (with("type", json!("authorized_user")), "user credential"),
            (with("type", json!("external_account")), "workload identity"),
            (with("type", json!("other")), "not `service_account`"),
            (without("type"), "`type` field is missing"),
            (
                with("client_email", json!(5)),
                "JSON object with string fields",
            ),
            (without("client_email"), "`client_email` field is missing"),
            (with("client_email", json!("no-at-sign")), "not an email"),
            (with("client_email", json!("a b@c.d")), "not an email"),
            (
                without("private_key_id"),
                "`private_key_id` field is missing",
            ),
            (with("private_key_id", json!("ab-cd")), "letters and digits"),
            (without("project_id"), "`project_id` field is missing"),
            (with("project_id", json!("Bad Project")), "project ID"),
            (
                with("token_uri", json!("https://evil.example/token")),
                "token_uri",
            ),
            (
                with("token_uri", json!("http://oauth2.googleapis.com/token")),
                "token_uri",
            ),
            (
                with(
                    "token_uri",
                    json!("https://oauth2.googleapis.com.evil/token"),
                ),
                "token_uri",
            ),
            (
                with(
                    "token_uri",
                    json!("https://user@oauth2.googleapis.com/token"),
                ),
                "token_uri",
            ),
            (
                with(
                    "token_uri",
                    json!("https://oauth2.googleapis.com:8443/token"),
                ),
                "token_uri",
            ),
            (with("token_uri", json!("not a url")), "token_uri"),
            (
                with("universe_domain", json!("example.com")),
                "universe_domain",
            ),
            (without("private_key"), "`private_key` field is missing"),
            (with("private_key", json!(pkcs1)), "PKCS#1"),
            (with("private_key", json!("hello")), "single PEM block"),
            (
                with("private_key", json!(format!("{pem}{pem}"))),
                "more than one key",
            ),
            (
                with("private_key", json!(broken_pem)),
                "not an RSA PKCS#8 key",
            ),
            ("x".repeat(MAX_KEY_FILE_BYTES + 1), "larger than"),
        ];
        for (text, expected) in cases {
            let err = ServiceAccountKey::parse(&text).unwrap_err().to_string();
            assert!(err.contains(expected), "{expected}: {err}");
            assert!(!err.contains(&body_line), "{err}");
            assert!(!err.contains("publisher@"), "{err}");
            assert!(!err.contains("evil"), "{err}");
        }
    }

    #[test]
    fn debug_hides_values() {
        let key = ServiceAccountKey::parse(&key_json().to_string()).unwrap();
        let debug = format!("{key:?}");
        assert!(!debug.contains("publisher"), "{debug}");
        assert!(!debug.contains("test-project"), "{debug}");
        assert!(!debug.contains("0123456789abcdef"), "{debug}");
        assert!(!debug.contains("PRIVATE KEY"), "{debug}");
        assert!(debug.contains("ServiceAccountKey"), "{debug}");
        assert_eq!(format!("{:?}", key.client_email()), "ClientEmail(***)");
    }
}
