//! Вырезание секретов из ответов и ошибок API Google Play перед отдачей агенту.
//!
//! В контекст агента не должны попадать значения, которые работают как учётные данные:
//! оттуда они легко уходят в логи, коммиты и документацию.
//!
//! - приватные ключи PEM в любом виде: с заголовками (переводы строк настоящие, `\n` или
//!   `\\n` в тексте JSON, заголовки с `%20` и `+` после URL-кодирования, обрезанный блок без
//!   конца) и без заголовков — тело PKCS#8 или PKCS#1 в base64 (`MIIEvQIBADAN…`);
//! - JSON-ключ сервисного аккаунта: рядом с `client_email` скрываются `private_key` и
//!   `private_key_id`;
//! - access token Google (`ya29.…`), refresh token (`1//…`), JWT, значения `Bearer`,
//!   `Basic`, `OAuth`, заголовок `Authorization`, client secret (`GOCSPX-…`), ключи API
//!   (`AIza…`), пароли в URL;
//! - подписанные ссылки (параметры `X-Goog-Signature`, `X-Goog-Credential`, `Signature`,
//!   `GoogleAccessId` и аналоги; так подписаны ссылки `storage.googleapis.com` на отчёты
//!   и файлы) — ссылка скрывается целиком; поля, которые по описанию API всегда содержат
//!   подписанную ссылку ([`SIGNED_URL_KEYS`]: сборка и скриншот отзыва в Firebase App
//!   Distribution), скрываются по имени, каким бы ни был вид ссылки;
//! - адреса resumable-сессий загрузки (`upload_id` в пути `/upload/` или
//!   `/resumable/upload/`) — сам адрес сессии даёт право загружать, он скрывается целиком.
//!
//! Персональные данные покупателей и токены покупок (`purchaseToken`, `linkedPurchaseToken`,
//! параметр пути `token`) не трогаются: это идентификаторы, с которыми агент работает
//! (`purchases.*`), а не учётные данные сервера. Поэтому имя поля `token` само по себе не
//! считается признаком секрета, а параметр `token=` в адресах (выдача страницами у отзывов
//! и аннулированных покупок) не вырезается.
//!
//! Значения заменяются на [`REDACTED`], к результату добавляется пометка
//! ([`Redactions::note`]) — сервер кладёт её в поле `note` обёртки ответа или в конец текста
//! ошибки.
//!
//! Правила:
//!
//! 1. **Поля по имени** ([`is_credential_key`]): строковое значение поля, имя которого похоже
//!    на пароль, секрет, OAuth-токен, приватный ключ или заголовок авторизации
//!    ([`CREDENTIAL_KEYS`]), на любой глубине. Имя приводится к snake_case
//!    (`clientSecret` → `client_secret`) и сравнивается целиком или по суффиксу после `_`.
//!    Признаки (`has_…`, `is_…`) и пустые строки не трогаются. Поля с подписанными
//!    ссылками ([`SIGNED_URL_KEYS`]) — так же по имени целиком, считаются подписанными
//!    ссылками.
//! 2. **Ключ сервисного аккаунта**: в объекте с `client_email` и `private_key` (или
//!    `private_key_id`, или `type: service_account`) скрываются `private_key` и
//!    `private_key_id`.
//! 3. **Адреса** ([`redact_secret_values`]): подписанные ссылки и адреса сессий загрузки
//!    заменяются целиком.
//! 4. **Значения по форме** ([`redact_secret_values`]) в любой строке: заменяется только сам
//!    секрет, остальной текст остаётся.
//!
//! Для текстов (не JSON) и сообщений об ошибках правила 1–2 применяются к парам
//! `"ключ": "строка"` в тексте (в том числе к незакрытой строке в конце, обрезанный JSON),
//! правила 3–4 — ко всему тексту.

use std::borrow::Cow;
use std::collections::BTreeSet;
use std::sync::LazyLock;

use play_console_api::executor::{ApiError, ResponseBody};
use regex::{Captures, Regex};
use serde_json::{Map, Value};

/// Чем заменяются скрытые значения.
pub const REDACTED: &str = "[redacted]";

/// Имена полей с учётными данными. Совпадение — имя целиком или суффикс после `_`
/// (`client_secret`, `x_goog_api_key`, `oauth_refresh_token`) без учёта регистра; camelCase,
/// `-`, `.` и пробелы приводятся к `_`.
///
/// Голого `token` здесь нет намеренно: в Google Play так называются токен покупки (параметр
/// пути `purchases.*`) и токен страницы (`reviews.list`), а `purchaseToken`, `offerToken`,
/// `deliveryToken`, `externalTransactionToken` — идентификаторы, а не учётные данные.
pub const CREDENTIAL_KEYS: &[&str] = &[
    "password",
    "passwd",
    "pwd",
    "passphrase",
    "secret",
    "client_secret",
    "shared_secret",
    "access_token",
    "refresh_token",
    "id_token",
    "oauth_token",
    "auth_token",
    "bearer_token",
    "session_token",
    "security_token",
    "private_key",
    "privatekey",
    "api_key",
    "apikey",
    "credentials",
    "authorization",
    "cookie",
    "set_cookie",
    "assertion",
    "client_assertion",
    "code_verifier",
];

/// Префиксы флагов (`has_password`, `is_secret`): это признаки, а не значения.
const FLAG_PREFIXES: &[&str] = &["has_", "is_", "uses_"];

/// Поля ключа сервисного аккаунта, которые скрываются в объекте с `client_email`.
const SERVICE_ACCOUNT_SECRET_KEYS: &[&str] = &["private_key", "private_key_id"];

/// Параметры адреса, по которым ссылка считается подписанной (сравнение без учёта регистра).
/// Подписанные ссылки Cloud Storage: V4 — `X-Goog-Signature`/`X-Goog-Credential`, V2 —
/// `GoogleAccessId`/`Signature`; для полноты — подписи S3-совместимых хранилищ.
pub const SIGNED_URL_PARAMS: &[&str] = &[
    "x-goog-signature",
    "x-goog-credential",
    "x-goog-security-token",
    "googleaccessid",
    "signature",
    "x-amz-signature",
    "x-amz-credential",
    "x-amz-security-token",
];

/// Поля (в snake_case), значение которых по описанию API — подписанная ссылка на файл:
/// `Release.binaryDownloadUri` (сборка, ссылка живёт час) и `FeedbackReport.screenshotUri`
/// Firebase App Distribution. Вид ссылки Google не обещает, поэтому поле скрывается по
/// имени, а не по параметрам адреса.
pub const SIGNED_URL_KEYS: &[&str] = &["binary_download_uri", "screenshot_uri"];

/// Поле с подписанной ссылкой по имени ([`SIGNED_URL_KEYS`]).
pub fn is_signed_url_key(key: &str) -> bool {
    SIGNED_URL_KEYS.contains(&normalize_key(key).as_str())
}

/// Параметр адреса resumable-сессии загрузки Google.
const UPLOAD_ID_PARAM: &str = "upload_id";

/// Что было скрыто в одном ответе.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Redactions {
    /// Имена полей, значения которых скрыты целиком (правило 1).
    pub credential_fields: BTreeSet<String>,
    /// Сколько ключей сервисного аккаунта скрыто (правило 2).
    pub service_account_keys: usize,
    /// Сколько подписанных ссылок скрыто.
    pub signed_urls: usize,
    /// Сколько адресов resumable-сессий загрузки скрыто.
    pub upload_sessions: usize,
    /// Сколько значений, похожих на секреты по форме, скрыто внутри строк (правило 4).
    pub secret_values: usize,
}

impl Redactions {
    pub fn is_empty(&self) -> bool {
        self.credential_fields.is_empty()
            && self.service_account_keys == 0
            && self.signed_urls == 0
            && self.upload_sessions == 0
            && self.secret_values == 0
    }

    pub fn merge(&mut self, other: Redactions) {
        self.credential_fields.extend(other.credential_fields);
        self.service_account_keys += other.service_account_keys;
        self.signed_urls += other.signed_urls;
        self.upload_sessions += other.upload_sessions;
        self.secret_values += other.secret_values;
    }

    /// Пояснение для агента; `None`, если ничего не скрыто.
    pub fn note(&self) -> Option<String> {
        if self.is_empty() {
            return None;
        }
        let mut parts = Vec::new();
        if !self.credential_fields.is_empty() {
            let fields: Vec<&str> = self.credential_fields.iter().map(String::as_str).collect();
            parts.push(format!(
                "Values of fields that look like credentials were replaced with \"{REDACTED}\": \
                 {}.",
                fields.join(", ")
            ));
        }
        if self.service_account_keys > 0 {
            parts.push(format!(
                "{} service account key(s) were hidden (`private_key`, `private_key_id`): the \
                 server keeps the key in the system keychain and signs requests itself.",
                self.service_account_keys
            ));
        }
        if self.signed_urls > 0 {
            parts.push(format!(
                "{} signed URL(s) (Cloud Storage and other links with a signature) were \
                 replaced with \"{REDACTED}\": anyone with such a link can download the file. \
                 Download files with the server's download tools, which fetch these links \
                 themselves and save the file locally.",
                self.signed_urls
            ));
        }
        if self.upload_sessions > 0 {
            parts.push(format!(
                "{} resumable upload session URL(s) were replaced with \"{REDACTED}\": a \
                 session URL works as an upload credential. Upload files with the server's \
                 upload tools, which manage upload sessions themselves.",
                self.upload_sessions
            ));
        }
        if self.secret_values > 0 {
            parts.push(format!(
                "{} value(s) that look like private keys, OAuth tokens, client secrets, API \
                 keys or authorization headers were replaced with \"{REDACTED}\" inside the \
                 text.",
                self.secret_values
            ));
        }
        Some(format!(
            "[{} The server never shows hidden values; do not ask the user for them, and do \
             not try to recover them in other ways.]",
            parts.join(" ")
        ))
    }
}

/// Похоже ли имя поля на поле с учётными данными (см. [`CREDENTIAL_KEYS`]).
pub fn is_credential_key(key: &str) -> bool {
    let key = normalize_key(key);
    if FLAG_PREFIXES.iter().any(|prefix| key.starts_with(prefix)) {
        return false;
    }
    CREDENTIAL_KEYS.iter().any(|candidate| {
        key == *candidate
            || key
                .strip_suffix(candidate)
                .is_some_and(|rest| rest.ends_with('_'))
    })
}

/// `clientSecret`, `X-Goog-Api-Key`, `private_key_id` → `client_secret`, `x_goog_api_key`,
/// `private_key_id`.
fn normalize_key(key: &str) -> String {
    let mut normalized = String::with_capacity(key.len() + 4);
    let mut previous: Option<char> = None;
    for c in key.trim().chars() {
        if c.is_uppercase() && previous.is_some_and(|p| p.is_lowercase() || p.is_ascii_digit()) {
            normalized.push('_');
        }
        if matches!(c, '-' | ' ' | '.') {
            normalized.push('_');
        } else {
            normalized.extend(c.to_lowercase());
        }
        previous = Some(c);
    }
    normalized
}

/// Объект похож на JSON-ключ сервисного аккаунта (правило 2).
fn is_service_account_object(map: &Map<String, Value>) -> bool {
    let has = |key: &str| {
        map.iter()
            .any(|(name, value)| normalize_key(name) == key && !value.is_null())
    };
    has("client_email")
        && (has("private_key")
            || has("private_key_id")
            || map.get("type").and_then(Value::as_str) == Some("service_account"))
}

/// Вырезает значения из JSON (тела ответа API или результата составного инструмента).
pub fn redact_json(json: &mut Value) -> Redactions {
    let mut redactions = Redactions::default();
    walk(json, &mut redactions);
    redactions
}

/// Вырезает значения из тела ответа исполнителя: JSON — [`redact_json`], текст —
/// [`redact_text`]. Двоичное содержимое и сохранённые файлы не меняются.
pub fn redact_body(body: &mut ResponseBody) -> Redactions {
    match body {
        ResponseBody::Json(value) => redact_json(value),
        ResponseBody::Text(text) => {
            let (redacted, found) = redact_text(text);
            *text = redacted;
            found
        }
        ResponseBody::Empty | ResponseBody::Binary { .. } | ResponseBody::SavedToFile { .. } => {
            Redactions::default()
        }
    }
}

fn walk(value: &mut Value, redactions: &mut Redactions) {
    match value {
        Value::Object(map) => {
            let service_account = is_service_account_object(map);
            let mut hidden_key = false;
            for (key, item) in map.iter_mut() {
                match item {
                    Value::String(text) => {
                        if text.is_empty() || text == REDACTED {
                            continue;
                        }
                        let normalized = normalize_key(key);
                        if service_account
                            && SERVICE_ACCOUNT_SECRET_KEYS.contains(&normalized.as_str())
                        {
                            *text = REDACTED.to_owned();
                            hidden_key = true;
                        } else if is_credential_key(key) {
                            *text = REDACTED.to_owned();
                            redactions.credential_fields.insert(key.clone());
                        } else if is_signed_url_key(key) {
                            *text = REDACTED.to_owned();
                            redactions.signed_urls += 1;
                        } else {
                            redact_string(text, redactions);
                        }
                    }
                    other => walk(other, redactions),
                }
            }
            if hidden_key {
                redactions.service_account_keys += 1;
            }
        }
        Value::Array(items) => {
            for item in items {
                walk(item, redactions);
            }
        }
        Value::String(text) => redact_string(text, redactions),
        _ => {}
    }
}

/// Строка внутри JSON: пары `"ключ": "строка"` (вложенный JSON-текст) и значения по форме.
fn redact_string(text: &mut String, redactions: &mut Redactions) {
    if text.contains('"') {
        let redacted = redact_credential_pairs(text, redactions);
        if redacted != *text {
            *text = redacted;
        }
    }
    redact_secret_values_in_place(text, redactions);
}

/// Значения по форме (правило 4): регулярное выражение и проверка найденного значения.
struct SecretPattern {
    regex: Regex,
    /// Группа с секретом; остальной текст совпадения сохраняется.
    group: usize,
    /// Дополнительная проверка секрета: отсекает похожие обычные слова.
    accept: fn(&str) -> bool,
}

fn any_value(_: &str) -> bool {
    true
}

fn has_digit(value: &str) -> bool {
    value.chars().any(|c| c.is_ascii_digit())
}

/// Значение после `Basic`: base64 (длина кратна 4) с цифрой или выравниванием `=`.
fn looks_like_base64(value: &str) -> bool {
    value.len().is_multiple_of(4) && (value.ends_with('=') || has_digit(value))
}

/// Значение заголовка `Authorization`: токен (длинный или с цифрами), а не слово из текста
/// ошибки (`Authorization: required`).
fn looks_like_credential(value: &str) -> bool {
    value != "***" && (value.len() >= 16 || (value.len() >= 6 && has_digit(value)))
}

/// Разделитель слов в заголовке PEM: пробел, `+` или `%20` (после URL-кодирования).
const PEM_SPACE: &str = r"(?:[ +]|%20)";

static SECRET_PATTERNS: LazyLock<Vec<SecretPattern>> = LazyLock::new(|| {
    let pattern = |source: &str, group: usize, accept: fn(&str) -> bool| {
        Regex::new(source).ok().map(|regex| SecretPattern {
            regex,
            group,
            accept,
        })
    };
    let pem_label = format!(r"(?:[A-Z0-9]+{PEM_SPACE})*PRIVATE{PEM_SPACE}KEY-----");
    [
        // Блок приватного ключа PEM: до конца блока или до конца текста, если он обрезан.
        // Переводы строк внутри — любые (настоящие, `\n` в тексте JSON).
        pattern(
            &format!(
                r"-----BEGIN{PEM_SPACE}{pem_label}(?s:.*?)(?:-----END{PEM_SPACE}{pem_label}|\z)"
            ),
            0,
            any_value,
        ),
        // Тело ключа без заголовков: DER PKCS#8 (`MIIEvQIBADAN…`, EC — `MIGHAgEAMBMG…`) или
        // PKCS#1 (`MIIEowIBAAKC…`) в base64, в том числе с переводами строк.
        pattern(
            r"(?:MII[A-Za-z0-9+/]{3}(?:IBADAN|IBAAKC)|MIG[A-Za-z0-9+/]AgEAMBMGByqGSM49AgEG)(?:[A-Za-z0-9+/=]|\\[nr]|[\r\n])*",
            0,
            any_value,
        ),
        // Access token Google.
        pattern(r"\bya29\.[0-9A-Za-z_.~+/-]{8,}", 0, any_value),
        // Refresh token Google: `1//…`, но не часть адреса (`http://`) или пути.
        pattern(
            r"(?:^|[^0-9A-Za-z/:._-])(1//[0-9A-Za-z_-]{16,})",
            1,
            any_value,
        ),
        // Client secret OAuth-клиента Google.
        pattern(r"\bGOCSPX-[0-9A-Za-z_-]{10,}", 0, any_value),
        // Ключ API Google.
        pattern(r"\bAIza[0-9A-Za-z_-]{30,}", 0, any_value),
        // Заголовок авторизации строкой: схема остаётся, значение скрывается.
        pattern(
            r"(?i)\b(?:proxy-)?authorization\s*[:=]\s*(?:(?:bearer|basic|oauth|token|negotiate|digest)\s+)?([^\s\x22',;\\]+)",
            1,
            looks_like_credential,
        ),
        pattern(
            r"\b(?:Bearer|OAuth)\s+([A-Za-z0-9._~+/=-][A-Za-z0-9._~+/=_-]{15,})",
            1,
            has_digit,
        ),
        pattern(r"\bBasic\s+([A-Za-z0-9+/]{8,}={0,2})", 1, looks_like_base64),
        // JWT (утверждение сервисного аккаунта, id token).
        pattern(
            r"\beyJ[A-Za-z0-9_-]{8,}\.eyJ[A-Za-z0-9_-]{8,}\.[A-Za-z0-9_-]{8,}",
            0,
            any_value,
        ),
        // Пароль в URL: `scheme://user:пароль@host`.
        pattern(
            r#"\b[A-Za-z][A-Za-z0-9+.-]*://[^\s/:@"'<>]+:([^\s/@"'<>]+)@"#,
            1,
            any_value,
        ),
        // Подпись, сессия загрузки и учётные данные параметрами адреса или формы (фрагмент
        // адреса без схемы, тело запроса токена в тексте ошибки).
        pattern(
            r#"(?i)(?:^|[\s&?"'(,;])(?:x-goog-signature|x-goog-credential|x-goog-security-token|googleaccessid|signature|sig|x-amz-signature|x-amz-credential|x-amz-security-token|upload_id|access_token|oauth_token|refresh_token|id_token|client_secret|client_assertion|assertion|password|code_verifier)=([^&#\s"'<>\\]+)"#,
            1,
            any_value,
        ),
    ]
    .into_iter()
    .flatten()
    .collect()
});

/// Абсолютные адреса в тексте (правило 3).
static URL: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r#"(?i)\bhttps?://[^\s"'<>\\`]+"#).ok());

/// Вид адреса по правилу 3.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum UrlKind {
    Signed,
    UploadSession,
    Plain,
}

fn classify_url(url: &str) -> UrlKind {
    let (path, query) = match url.split_once('?') {
        Some((path, query)) => (path, query),
        None => return UrlKind::Plain,
    };
    let names: Vec<String> = query
        .split(['&', ';'])
        .filter_map(|pair| {
            let name = pair.split('=').next().unwrap_or_default();
            (!name.is_empty()).then(|| name.to_ascii_lowercase())
        })
        .collect();
    if names
        .iter()
        .any(|name| SIGNED_URL_PARAMS.contains(&name.as_str()))
    {
        return UrlKind::Signed;
    }
    let path = path.to_ascii_lowercase();
    if names.iter().any(|name| name == UPLOAD_ID_PARAM)
        && (path.contains("/upload/") || path.contains("/resumable/upload/"))
    {
        return UrlKind::UploadSession;
    }
    UrlKind::Plain
}

/// Заменяет подписанные ссылки и адреса сессий загрузки целиком (правило 3).
fn redact_urls(text: &mut String, redactions: &mut Redactions) {
    let Some(regex) = URL.as_ref() else {
        return;
    };
    let replaced = regex.replace_all(text, |caps: &Captures<'_>| {
        let whole = caps.get(0).map_or("", |m| m.as_str());
        // Знаки препинания после адреса в тексте — не часть адреса.
        let url = whole.trim_end_matches(['.', ',', ';', ':', ')', ']', '}', '!']);
        let tail = &whole[url.len()..];
        match classify_url(url) {
            UrlKind::Signed => {
                redactions.signed_urls += 1;
                format!("{REDACTED}{tail}")
            }
            UrlKind::UploadSession => {
                redactions.upload_sessions += 1;
                format!("{REDACTED}{tail}")
            }
            UrlKind::Plain => whole.to_owned(),
        }
    });
    if let Cow::Owned(updated) = replaced {
        *text = updated;
    }
}

/// Заменяет в тексте подписанные ссылки, адреса сессий загрузки и значения, похожие на
/// секреты по форме (правила 3–4). Возвращает текст и что скрыто.
pub fn redact_secret_values(text: &str) -> (String, Redactions) {
    let mut current = text.to_owned();
    let mut redactions = Redactions::default();
    redact_secret_values_in_place(&mut current, &mut redactions);
    (current, redactions)
}

fn redact_secret_values_in_place(text: &mut String, redactions: &mut Redactions) {
    // Быстрый выход для обычных строк: у всех шаблонов есть одна из этих подстрок.
    const MARKERS: &[&str] = &[
        "PRIVATE",
        "MII",
        "MIG",
        "ya29.",
        "1//",
        "GOCSPX-",
        "AIza",
        "uthorization",
        "UTHORIZATION",
        "Bearer",
        "OAuth",
        "Basic",
        "eyJ",
        "://",
        "=",
    ];
    if !MARKERS.iter().any(|marker| text.contains(marker)) {
        return;
    }
    if text.contains("://") {
        redact_urls(text, redactions);
    }
    for pattern in SECRET_PATTERNS.iter() {
        let replaced = pattern.regex.replace_all(text, |caps: &Captures<'_>| {
            let whole = caps.get(0).map_or("", |m| m.as_str());
            let Some(secret) = caps.get(pattern.group) else {
                return whole.to_owned();
            };
            if is_redacted(secret.as_str()) || !(pattern.accept)(secret.as_str()) {
                return whole.to_owned();
            }
            redactions.secret_values += 1;
            let start = secret.start() - caps.get(0).map_or(0, |m| m.start());
            let end = start + secret.len();
            format!("{}{REDACTED}{}", &whole[..start], &whole[end..])
        });
        if let Cow::Owned(updated) = replaced {
            *text = updated;
        }
    }
}

/// Значение уже скрыто (в том числе после percent-кодирования адреса): повторная обработка
/// его не трогает и не считает.
fn is_redacted(value: &str) -> bool {
    value == REDACTED || value == "%5Bredacted%5D" || value == "***"
}

/// Вырезает значения из текста: строковые значения пар `"ключ": "строка"` с ключами учётных
/// данных (и `private_key_id` в тексте с `client_email`), в том числе незакрытая строка в
/// конце (обрезанный JSON), подписанные ссылки, адреса сессий загрузки и значения, похожие
/// на секреты по форме.
pub fn redact_text(text: &str) -> (String, Redactions) {
    let mut redactions = Redactions::default();
    let mut text = redact_credential_pairs(text, &mut redactions);
    redact_secret_values_in_place(&mut text, &mut redactions);
    (text, redactions)
}

fn redact_credential_pairs(text: &str, redactions: &mut Redactions) -> String {
    let service_account = text.contains("\"client_email\"");
    let bytes = text.as_bytes();
    let skip_ws = |mut i: usize| {
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        i
    };
    let mut result = String::with_capacity(text.len());
    let mut copied = 0;
    let mut hidden_key = false;
    let mut i = 0;
    while let Some(offset) = text.get(i..).and_then(|rest| rest.find('"')) {
        let start = i + offset;
        let (key_end, after_key) = string_end(bytes, start);
        i = after_key;
        let colon = skip_ws(after_key);
        if bytes.get(colon) != Some(&b':') {
            continue;
        }
        let value_start = skip_ws(colon + 1);
        if bytes.get(value_start) != Some(&b'"') {
            continue;
        }
        let (value_end, after_value) = string_end(bytes, value_start);
        i = after_value;
        let key = text.get(start + 1..key_end).unwrap_or_default();
        let value = text.get(value_start + 1..value_end).unwrap_or_default();
        if value.is_empty() || value == REDACTED {
            continue;
        }
        let key_part =
            service_account && SERVICE_ACCOUNT_SECRET_KEYS.contains(&normalize_key(key).as_str());
        let signed = !key_part && is_signed_url_key(key);
        if !key_part && !signed && !is_credential_key(key) {
            continue;
        }
        result.push_str(text.get(copied..value_start).unwrap_or_default());
        result.push('"');
        result.push_str(REDACTED);
        result.push('"');
        copied = after_value;
        if key_part {
            hidden_key = true;
        } else if signed {
            redactions.signed_urls += 1;
        } else {
            redactions.credential_fields.insert(key.to_owned());
        }
    }
    if hidden_key {
        redactions.service_account_keys += 1;
    }
    result.push_str(text.get(copied..).unwrap_or_default());
    result
}

/// Для строки, открытой кавычкой в `start`: позиция закрывающей кавычки (или конец текста)
/// и позиция сразу после строки. Обе позиции — границы символов UTF-8: это `"` или конец.
fn string_end(bytes: &[u8], start: usize) -> (usize, usize) {
    let mut j = start + 1;
    while j < bytes.len() {
        match bytes[j] {
            b'\\' => j += 2,
            b'"' => return (j, j + 1),
            _ => j += 1,
        }
    }
    (bytes.len(), bytes.len())
}

fn redact_in(text: &mut String, redactions: &mut Redactions) {
    let (redacted, found) = redact_text(text);
    if !found.is_empty() {
        *text = redacted;
        redactions.merge(found);
    }
}

/// Ошибка исполнителя с вырезанными значениями в тексте ответа Google (сообщение,
/// подробности, тело) и в текстах локальных ошибок, и что скрыто.
pub fn redact_api_error(err: ApiError) -> (ApiError, Redactions) {
    let mut redactions = Redactions::default();
    let err = match err {
        ApiError::Http(mut http) => {
            if let Some(message) = &mut http.message {
                redact_in(message, &mut redactions);
            }
            for detail in &mut http.details {
                redact_in(detail, &mut redactions);
            }
            http.body = match serde_json::from_str::<Value>(&http.body) {
                Ok(mut json) => {
                    let found = redact_json(&mut json);
                    if found.is_empty() {
                        http.body
                    } else {
                        redactions.merge(found);
                        json.to_string()
                    }
                }
                Err(_) => {
                    let (text, found) = redact_text(&http.body);
                    redactions.merge(found);
                    text
                }
            };
            ApiError::Http(http)
        }
        ApiError::Transport(mut text) => {
            redact_in(&mut text, &mut redactions);
            ApiError::Transport(text)
        }
        ApiError::InvalidRequest(mut text) => {
            redact_in(&mut text, &mut redactions);
            ApiError::InvalidRequest(text)
        }
        ApiError::Io(mut text) => {
            redact_in(&mut text, &mut redactions);
            ApiError::Io(text)
        }
        other => other,
    };
    (err, redactions)
}

/// Текст сообщения для агента (ошибки, логи): пары `"ключ": "строка"`, адреса и значения по
/// форме. Возвращает текст с пометкой, если что-то скрыто.
pub fn redact_message(text: &str) -> String {
    let (mut text, redactions) = redact_text(text);
    if let Some(note) = redactions.note() {
        text.push_str("\n\n");
        text.push_str(&note);
    }
    text
}

#[cfg(test)]
mod tests {
    use play_console_api::executor::HttpError;
    use serde_json::json;

    use super::*;

    /// Заголовок, данные и подпись JWT по отдельности (форма настоящего, значения — нет).
    const JWT: &str = concat!(
        "eyJhbGciOiJSUzI1NiIsImtpZCI6InRlc3QifQ",
        ".",
        "eyJpc3MiOiJ0ZXN0QGV4YW1wbGUuY29tIn0",
        ".",
        "c2lnbmF0dXJlc2lnbmF0dXJl"
    );

    /// Начало и конец PEM-блока, собранные из частей, чтобы сканер секретов не сработал на
    /// тестовые строки.
    fn begin(label: &str) -> String {
        format!("-----BEGIN {label}-----")
    }

    fn end(label: &str) -> String {
        format!("-----END {label}-----")
    }

    /// Тело ключа PKCS#8 RSA в base64 (начало настоящей формы, дальше заполнитель).
    fn pkcs8_body() -> String {
        [
            "MIIEvQ",
            "IBADANBgkqhkiG9w0BAQEFAASC",
            "BKcwggSjAgEAAoIBAQ",
            "CxyzABC123",
        ]
        .concat()
    }

    fn private_key() -> String {
        format!(
            "{}\n{}\n{}\n",
            begin("PRIVATE KEY"),
            pkcs8_body(),
            end("PRIVATE KEY")
        )
    }

    fn assert_clean(text: &str) {
        for secret in [
            "MIIEvQ",
            "PRIVATE KEY",
            "ya29.",
            "1//0g",
            "GOCSPX-",
            "AIza",
            "abcdef0123456789",
            "deadbeef",
            "ADPycdsession",
        ] {
            assert!(!text.contains(secret), "{secret} in {text}");
        }
    }

    #[test]
    fn credential_keys() {
        for key in [
            "password",
            "client_secret",
            "clientSecret",
            "refresh_token",
            "accessToken",
            "id_token",
            "privateKey",
            "private_key",
            "X-Goog-Api-Key",
            "Authorization",
            "Proxy-Authorization",
            "Set-Cookie",
            "assertion",
        ] {
            assert!(is_credential_key(key), "{key}");
        }
        for key in [
            "purchaseToken",
            "linkedPurchaseToken",
            "expiredPurchaseToken",
            "pendingRefundToken",
            "offerToken",
            "deliveryToken",
            "externalTransactionToken",
            "token",
            "nextPageToken",
            "pageToken",
            "tokenPagination",
            "private_key_id",
            "client_email",
            "key",
            "cloudKmsKey",
            "hasSecret",
            "isPasswordRequired",
            "downloadUrl",
        ] {
            assert!(!is_credential_key(key), "{key}");
        }
    }

    #[test]
    fn service_account_key_json() {
        let mut body = json!({
            "config": {
                "type": "service_account",
                "project_id": "demo-project",
                "private_key_id": "0123456789abcdef0123456789abcdef01234567",
                "private_key": private_key(),
                "client_email": "robot@demo-project.iam.gserviceaccount.com",
                "client_id": "100000000000000000001",
                "token_uri": "https://oauth2.googleapis.com/token"
            }
        });
        let found = redact_json(&mut body);
        let config = &body["config"];
        assert_eq!(config["private_key"], REDACTED);
        assert_eq!(config["private_key_id"], REDACTED);
        assert_eq!(
            config["client_email"],
            "robot@demo-project.iam.gserviceaccount.com"
        );
        assert_eq!(config["token_uri"], "https://oauth2.googleapis.com/token");
        assert_eq!(found.service_account_keys, 1);
        assert!(found.credential_fields.is_empty(), "{found:?}");
        let note = found.note().unwrap();
        assert!(note.contains("service account key"), "{note}");
        assert!(note.contains("do not ask the user"), "{note}");
        assert_clean(&body.to_string());

        // Без `client_email` идентификатор ключа — не секрет.
        let mut other = json!({"private_key_id": "abc"});
        assert!(redact_json(&mut other).is_empty());
    }

    #[test]
    fn service_account_key_as_text() {
        let key = json!({
            "type": "service_account",
            "private_key_id": "0123456789abcdef0123456789abcdef01234567",
            "private_key": private_key(),
            "client_email": "robot@demo-project.iam.gserviceaccount.com"
        })
        .to_string();
        // Ключ строкой внутри JSON и в тексте ошибки (обрезанный).
        let mut body = json!({"value": key});
        let found = redact_json(&mut body);
        assert_eq!(found.service_account_keys, 1, "{found:?}");
        assert_clean(&body.to_string());

        let truncated = &key[..key.len() - 20];
        let (text, found) = redact_text(&format!("invalid key: {truncated}"));
        assert_clean(&text);
        assert!(text.contains("robot@demo-project"), "{text}");
        assert!(found.service_account_keys >= 1 || found.secret_values >= 1);
    }

    #[test]
    fn private_keys_in_every_form() {
        let label = "PRIVATE KEY";
        let body = pkcs8_body();
        let escaped = format!("{}\\n{body}\\n{}\\n", begin(label), end(label));
        let double_escaped = format!("{}\\\\n{body}\\\\n{}", begin(label), end(label));
        let crlf = format!("{}\r\n{body}\r\n{}", begin(label), end(label));
        let rsa = format!(
            "{}\n{body}\n{}",
            begin("RSA PRIVATE KEY"),
            end("RSA PRIVATE KEY")
        );
        let encrypted = format!(
            "{}\nMIIFHzBJBgkqhkiG9w0BBQ0wPDAbBgkq\n{}",
            begin("ENCRYPTED PRIVATE KEY"),
            end("ENCRYPTED PRIVATE KEY")
        );
        let url_encoded = format!(
            "{}{}%0A{body}%0A-----END%20PRIVATE%20KEY-----",
            "-----BEGIN%20PRIVATE", "%20KEY-----"
        );
        // Маркер собирается из частей: gitleaks экспорта не должен принимать тест за ключ.
        let form_encoded = format!("{}{}%0A{body}", "-----BEGIN+PRIVATE", "+KEY-----");
        let truncated = format!("{}\n{body}", begin(label));
        let bare = format!("{body}\\n{body}==");
        for input in [
            private_key(),
            escaped,
            double_escaped,
            crlf,
            rsa,
            encrypted,
            url_encoded,
            form_encoded,
            truncated,
            bare,
        ] {
            let text = format!("key: {input} tail");
            let (redacted, found) = redact_secret_values(&text);
            assert!(found.secret_values >= 1, "{text}");
            assert!(!redacted.contains("MII"), "{redacted}");
            assert!(!redacted.contains("PRIVATE"), "{redacted}");
            assert!(redacted.starts_with("key: [redacted]"), "{redacted}");
            // Повторная обработка ничего не меняет.
            assert_eq!(redact_secret_values(&redacted).0, redacted);
        }
        // Сертификаты и открытые ключи — не секрет.
        let cert = format!(
            "{}\nMIIBszCCAVmg\n{}",
            begin("CERTIFICATE"),
            end("CERTIFICATE")
        );
        assert_eq!(redact_secret_values(&cert).0, cert);
        let public = format!("{}\nMFkwEwYH\n{}", begin("PUBLIC KEY"), end("PUBLIC KEY"));
        assert_eq!(redact_secret_values(&public).0, public);
    }

    #[test]
    fn tokens_and_secrets_by_shape() {
        let refresh = ["1//0g", "AbCdEfGhIjKlMnOpQrStUv-wxyz"].concat();
        let secret = ["GOCSPX-", "AbCdEfGhIjKlMnOpQrStUvWx"].concat();
        let api_key = ["AIza", "SyAbCdEfGhIjKlMnOpQrStUvWxYz0123456"].concat();
        let cases = [
            (
                "token ya29.a0AfH6SMBx-abc_def.ghi rejected".to_owned(),
                "token [redacted] rejected".to_owned(),
            ),
            (
                format!("refresh_token: {refresh}"),
                "refresh_token: [redacted]".to_owned(),
            ),
            (
                format!("{{\"refresh\":\"{refresh}\"}}"),
                "{\"refresh\":\"[redacted]\"}".to_owned(),
            ),
            (format!("secret {secret}."), "secret [redacted].".to_owned()),
            (format!("key={api_key}"), "key=[redacted]".to_owned()),
            (format!("jwt {JWT} end"), "jwt [redacted] end".to_owned()),
            (
                "Authorization: Bearer abcdefghijklmnop1234".to_owned(),
                "Authorization: Bearer [redacted]".to_owned(),
            ),
            (
                "authorization: abcdef0123456789xyz".to_owned(),
                "authorization: [redacted]".to_owned(),
            ),
            (
                "Proxy-Authorization: Basic dXNlcjpwYXNzd29yZA==".to_owned(),
                "Proxy-Authorization: Basic [redacted]".to_owned(),
            ),
            (
                "https://user:pa55@host.example.com/x".to_owned(),
                "https://user:[redacted]@host.example.com/x".to_owned(),
            ),
            (
                "grant_type=refresh_token&client_secret=abc123&refresh_token=xyz".to_owned(),
                "grant_type=refresh_token&client_secret=[redacted]&refresh_token=[redacted]"
                    .to_owned(),
            ),
            (
                "body: assertion=abc.def.ghi&grant_type=jwt".to_owned(),
                "body: assertion=[redacted]&grant_type=jwt".to_owned(),
            ),
        ];
        for (input, expected) in cases {
            let (text, found) = redact_secret_values(&input);
            assert_eq!(text, expected, "{input}");
            assert!(found.secret_values >= 1, "{input}");
            assert_eq!(
                redact_secret_values(&text),
                (text.clone(), Redactions::default())
            );
        }
        for plain in [
            "Bearer token",
            "Authorization: required",
            "Basic auth is not used",
            "https://androidpublisher.googleapis.com/androidpublisher/v3/applications/com.example/reviews?token=abc&maxResults=10",
            "http://example.com//path",
            "edit 1//",
            "a = b",
            "purchaseToken=opaque-token-value",
        ] {
            assert_eq!(
                redact_secret_values(plain),
                (plain.to_owned(), Redactions::default()),
                "{plain}"
            );
        }
    }

    #[test]
    fn signed_urls_are_hidden_whole() {
        let v4 = "https://storage.googleapis.com/pubsite_prod_rev_0123/earnings/earnings_202601.zip?X-Goog-Algorithm=GOOG4-RSA-SHA256&X-Goog-Credential=robot%40p.iam.gserviceaccount.com%2F20260101%2Fauto%2Fstorage%2Fgoog4_request&X-Goog-Date=20260101T000000Z&X-Goog-Expires=900&X-Goog-SignedHeaders=host&X-Goog-Signature=deadbeef00";
        let v2 = "https://storage.googleapis.com/bucket/report.csv?GoogleAccessId=robot@p.iam.gserviceaccount.com&Expires=1767225600&Signature=deadbeef%2B%3D";
        let mut body = json!({
            "downloadUrl": v4,
            "items": [{"link": v2}],
            "message": format!("fetch {v4}, then retry"),
        });
        let found = redact_json(&mut body);
        assert_eq!(body["downloadUrl"], REDACTED);
        assert_eq!(body["items"][0]["link"], REDACTED);
        assert_eq!(body["message"], "fetch [redacted], then retry");
        assert_eq!(found.signed_urls, 3);
        assert_eq!(found.secret_values, 0);
        let note = found.note().unwrap();
        assert!(note.contains("signed URL"), "{note}");
        assert!(!body.to_string().contains("googleapis.com/bucket"));
        assert_clean(&body.to_string());

        // Фрагмент адреса без схемы: скрывается значение подписи.
        let (text, found) = redact_secret_values("query ?X-Goog-Signature=deadbeef00&a=1");
        assert_eq!(text, "query ?X-Goog-Signature=[redacted]&a=1");
        assert_eq!(found.secret_values, 1);
    }

    #[test]
    fn firebase_signed_links_are_hidden_by_field() {
        // Вид ссылки неизвестен заранее: поле скрывается по имени даже без подписи в адресе.
        let mut body = json!({
            "releases": [{
                "name": "projects/123/apps/1:123:android:abc/releases/r1",
                "binaryDownloadUri": "https://firebaseappdistribution.example/download/r1?token=opaque",
                "testingUri": "https://appdistribution.firebase.google.com/testerapps/1:123:android:abc/releases/r1",
                "firebaseConsoleUri": "https://console.firebase.google.com/project/p/appdistribution/app/android:x/releases/r1",
                "releaseNotes": {"text": "Fixes"}
            }],
            "feedback": {"screenshotUri": "https://example.invalid/shot.png", "text": "Crash"}
        });
        let found = redact_json(&mut body);
        assert_eq!(body["releases"][0]["binaryDownloadUri"], REDACTED);
        assert_eq!(body["feedback"]["screenshotUri"], REDACTED);
        assert!(
            body["releases"][0]["testingUri"]
                .as_str()
                .unwrap()
                .starts_with("https://appdistribution.firebase.google.com/")
        );
        assert!(
            body["releases"][0]["firebaseConsoleUri"]
                .as_str()
                .unwrap()
                .contains("console")
        );
        assert_eq!(found.signed_urls, 2);
        assert!(found.credential_fields.is_empty());
        assert!(found.note().unwrap().contains("signed URL"));

        let (text, found) =
            redact_text(r#"{"binaryDownloadUri": "https://x.example/b?sig", "name": "r1"}"#);
        assert_eq!(text, r#"{"binaryDownloadUri": "[redacted]", "name": "r1"}"#);
        assert_eq!(found.signed_urls, 1);
    }

    #[test]
    fn upload_sessions_are_hidden_whole() {
        let session = "https://androidpublisher.googleapis.com/upload/androidpublisher/v3/applications/com.example/edits/123/bundles?uploadType=resumable&upload_id=ADPycdsession0123";
        let legacy = "https://www.googleapis.com/resumable/upload/storage/v1/b/bucket/o?uploadType=resumable&upload_id=ADPycdsession4567";
        let (text, found) = redact_text(&format!("Location: {session}\nretry at {legacy}."));
        assert_eq!(text, "Location: [redacted]\nretry at [redacted].");
        assert_eq!(found.upload_sessions, 2);
        assert!(found.note().unwrap().contains("upload session"));
        assert_clean(&text);

        // Обычный адрес загрузки без сессии и адреса API не трогаются.
        for plain in [
            "https://androidpublisher.googleapis.com/upload/androidpublisher/v3/applications/com.example/edits/123/bundles?uploadType=resumable",
            "https://androidpublisher.googleapis.com/androidpublisher/v3/applications/com.example/edits/123",
            "https://play.google.com/apps/test/com.example/123",
        ] {
            assert_eq!(redact_text(plain).0, plain);
        }
        // Идентификатор сессии параметром без адреса.
        let (text, _) = redact_text("?uploadType=resumable&upload_id=ADPycdsession89");
        assert_eq!(text, "?uploadType=resumable&upload_id=[redacted]");
    }

    #[test]
    fn credential_fields_and_purchase_data() {
        let mut body = json!({
            "orderId": "GPA.1234-5678-9012-34567",
            "purchaseToken": "opaque-purchase-token.AO-J1Ozabc",
            "linkedPurchaseToken": "older-token",
            "kind": "androidpublisher#subscriptionPurchaseV2",
            "emailAddress": "buyer@example.com",
            "profileName": "Buyer Name",
            "tokenPagination": {"nextPageToken": "page-2"},
            "oauth": {"access_token": "opaque-access", "refresh_token": "opaque-refresh", "token_type": "Bearer"},
            "headers": {"Authorization": "Bearer opaque", "Content-Type": "application/json"},
            "client_secret": "opaque-secret",
            "hasPassword": "yes"
        });
        let found = redact_json(&mut body);
        assert_eq!(body["purchaseToken"], "opaque-purchase-token.AO-J1Ozabc");
        assert_eq!(body["linkedPurchaseToken"], "older-token");
        assert_eq!(body["emailAddress"], "buyer@example.com");
        assert_eq!(body["profileName"], "Buyer Name");
        assert_eq!(body["tokenPagination"]["nextPageToken"], "page-2");
        assert_eq!(body["oauth"]["access_token"], REDACTED);
        assert_eq!(body["oauth"]["refresh_token"], REDACTED);
        assert_eq!(body["oauth"]["token_type"], "Bearer");
        assert_eq!(body["headers"]["Authorization"], REDACTED);
        assert_eq!(body["headers"]["Content-Type"], "application/json");
        assert_eq!(body["client_secret"], REDACTED);
        assert_eq!(body["hasPassword"], "yes");
        assert_eq!(
            found.credential_fields.iter().collect::<Vec<_>>(),
            [
                "Authorization",
                "access_token",
                "client_secret",
                "refresh_token"
            ]
        );
        // Повторная обработка ничего не находит.
        assert!(redact_json(&mut body).is_empty());
    }

    #[test]
    fn plain_responses_are_untouched() {
        let original = json!({
            "id": "1234567890",
            "expiryTimeSeconds": "1767225600",
            "tracks": [{"track": "production", "releases": [{"versionCodes": ["42"], "status": "completed"}]}],
            "reviews": [{"comments": [{"userComment": {"text": "Great app = 5 stars, 1// best"}}]}],
            "nextPageToken": "abc"
        });
        let mut body = original.clone();
        assert!(redact_json(&mut body).is_empty());
        assert_eq!(body, original);
        assert!(Redactions::default().note().is_none());
    }

    #[test]
    fn text_and_truncated_json() {
        let (text, found) =
            redact_text(r#"{"name": "x", "client_secret": "s1", "password": "unterminat"#);
        assert_eq!(
            text,
            r#"{"name": "x", "client_secret": "[redacted]", "password": "[redacted]""#
        );
        assert_eq!(found.credential_fields.len(), 2);
    }

    #[test]
    fn response_bodies() {
        let mut json_body = ResponseBody::Json(json!({"access_token": "x"}));
        assert_eq!(redact_body(&mut json_body).credential_fields.len(), 1);
        let mut text_body = ResponseBody::Text("token ya29.abcdefghijkl".into());
        assert_eq!(redact_body(&mut text_body).secret_values, 1);
        assert_eq!(text_body, ResponseBody::Text("token [redacted]".into()));
        let mut empty = ResponseBody::Empty;
        assert!(redact_body(&mut empty).is_empty());
    }

    #[test]
    fn api_errors() {
        let signed = "https://storage.googleapis.com/b/o?X-Goog-Signature=deadbeef00";
        let err = ApiError::Http(Box::new(HttpError {
            status: 400,
            message: Some(format!("cannot fetch {signed}")),
            error_status: Some("INVALID_ARGUMENT".into()),
            reasons: vec!["badRequest".into()],
            details: vec![format!("assertion {JWT} is invalid")],
            body: r#"{"error": {"message": "x"}, "client_secret": "s"}"#.into(),
            retry_after: None,
        }));
        let (err, found) = redact_api_error(err);
        let ApiError::Http(http) = err else {
            panic!("ожидалась HTTP-ошибка");
        };
        assert_eq!(http.message.as_deref(), Some("cannot fetch [redacted]"));
        assert_eq!(http.details, ["assertion [redacted] is invalid"]);
        assert!(!http.body.contains("\"s\""), "{}", http.body);
        assert_eq!(http.reasons, ["badRequest"]);
        assert_eq!(found.signed_urls, 1);
        assert_eq!(found.secret_values, 1);
        assert!(found.credential_fields.contains("client_secret"));

        let (err, found) = redact_api_error(ApiError::Transport(
            "error sending request for https://x.example/upload/a?upload_id=ADPycdsession1".into(),
        ));
        assert_eq!(found.upload_sessions, 1);
        assert!(!err.to_string().contains("ADPycd"), "{err}");

        let (err, found) = redact_api_error(ApiError::MissingCredentials);
        assert!(matches!(err, ApiError::MissingCredentials));
        assert!(found.is_empty());

        let message = redact_message(&format!("failed with {JWT}"));
        assert!(message.starts_with("failed with [redacted]"), "{message}");
        assert!(message.contains("do not ask the user"), "{message}");
        assert_eq!(redact_message("plain"), "plain");
    }
}
