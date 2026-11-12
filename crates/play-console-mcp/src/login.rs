//! Приём нового JSON-ключа сервисного аккаунта: общая часть `auth login` и `connect`.
//!
//! Ключ принимается только из файла (флагом или ответом на вопрос) или из stdin, не
//! содержимым в аргументе или переменной окружения. Он проверяется (тип, поля, хост
//! `token_uri`, приватный ключ RSA), по умолчанию — пробным получением токена и запросом к
//! API, и только после этого сохраняется в системном хранилище.
//!
//! Без флага ключа в терминале команда спрашивает, есть ли уже файл ключа: если есть —
//! путь к нему, если нет — запускает пошаговый мастер ([`crate::guide`]). Без терминала
//! (CI, скрипты, `--silent`) вопросов нет: нужен `--key-file` или `--key-stdin`.
//!
//! Удалить исходный файл предлагает вызывающая команда ([`offer_to_delete_key_file`]),
//! один раз и в самом конце: так вопрос не повторяется, если команда делает несколько шагов.
//!
//! Профиль gcloud impersonation ([`setup_gcloud`]) ключа не имеет: проверяются адрес
//! сервисного аккаунта и gcloud, по умолчанию — пробным токеном от gcloud и запросом к API.

use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};

use anyhow::{Context, anyhow, bail};
use play_console_api::ServiceAccountKey;
use play_console_api::auth::{AuthError, KEYRING_SERVICE, KeyStore, StoredCredential};
use play_console_api::gcloud::{GCLOUD_PROGRAM, find_in_path, validate_service_account_email};
use play_console_api::key::{MAX_KEY_FILE_BYTES, mask_email};
use zeroize::Zeroizing;

use crate::credentials::{Credentials, GcloudAccount};
use crate::guide::{self, GuideOptions};
use crate::ui::Ui;
use crate::verify::KeyVerifier;

/// Откуда взять ключ.
pub enum KeySource<'a> {
    /// Файл ключа (`--key-file`).
    File(&'a Path),
    /// Поток (`--key-stdin`): stdin процесса или его подмена в тестах.
    Reader(&'a mut dyn Read),
    /// Не задан: в терминале спросить путь или провести по шагам мастера.
    Ask(GuideOptions),
}

/// Новый ключ, сохранённый в системном хранилище.
#[derive(Debug)]
pub struct NewKey {
    pub key: ServiceAccountKey,
    /// Исходный файл ключа (если ключ пришёл из файла): его можно предложить удалить.
    pub file: Option<PathBuf>,
}

/// Путь из ответа пользователя: без кавычек, которые терминал добавляет при
/// перетаскивании файла, с `\ ` вместо пробелов и `~/` в начале.
pub fn parse_path_answer(answer: &str) -> Option<PathBuf> {
    let mut text = answer.trim();
    for quote in ['"', '\''] {
        if text.len() >= 2 && text.starts_with(quote) && text.ends_with(quote) {
            text = &text[1..text.len() - 1];
        }
    }
    // `\ ` — пробел, экранированный оболочкой Unix (перетаскивание файла в терминал). На
    // Windows `\` — разделитель пути, а путь с пробелами Проводник берёт в кавычки.
    let text = if cfg!(windows) {
        text.to_owned()
    } else {
        text.replace("\\ ", " ")
    };
    if text.is_empty() {
        return None;
    }
    if let Some(rest) = text
        .strip_prefix("~/")
        .or_else(|| text.strip_prefix("~\\").filter(|_| cfg!(windows)))
        && let Some(home) = dirs::home_dir()
    {
        return Some(home.join(rest));
    }
    Some(PathBuf::from(text))
}

/// Читает ключ из потока не больше [`MAX_KEY_FILE_BYTES`] и проверяет его. Содержимое в
/// ошибки не попадает.
fn read_key(reader: &mut dyn Read, origin: &str) -> anyhow::Result<ServiceAccountKey> {
    let mut text = Zeroizing::new(String::new());
    reader
        .take(MAX_KEY_FILE_BYTES as u64 + 1)
        .read_to_string(&mut text)
        .with_context(|| format!("cannot read the key from {origin} as text"))?;
    ServiceAccountKey::parse(&text)
        .with_context(|| format!("{origin} is not a usable service account key"))
}

/// Читает и проверяет файл ключа. Содержимое в ошибки не попадает.
pub fn read_key_file(path: &Path) -> anyhow::Result<ServiceAccountKey> {
    let display = path.display();
    let mut file =
        fs::File::open(path).with_context(|| format!("cannot open the key file `{display}`"))?;
    let metadata = file
        .metadata()
        .with_context(|| format!("cannot read the key file `{display}`"))?;
    if !metadata.is_file() {
        bail!("`{display}` is not a regular file");
    }
    read_key(&mut file, &format!("`{display}`"))
}

/// Ключ, прочитанный из источника.
struct ReadKey {
    key: ServiceAccountKey,
    /// Исходный файл, если ключ пришёл из файла.
    file: Option<PathBuf>,
    /// Ключ уже проверен (мастером): повторная проверка не нужна.
    checked: bool,
}

/// Читает ключ из источника; для файла возвращает и его путь.
async fn read_from_source<V: KeyVerifier>(
    ui: &mut dyn Ui,
    verifier: Option<&V>,
    source: KeySource<'_>,
) -> anyhow::Result<ReadKey> {
    let unchecked = |key, file| ReadKey {
        key,
        file,
        checked: false,
    };
    match source {
        KeySource::File(path) => Ok(unchecked(read_key_file(path)?, Some(path.to_path_buf()))),
        KeySource::Reader(reader) => Ok(unchecked(read_key(reader, "stdin")?, None)),
        KeySource::Ask(options) => {
            if !ui.is_interactive() {
                bail!("no key given; pass --key-file <PATH> or --key-stdin");
            }
            let have_key = ui
                .confirm(
                    "Do you already have the JSON key file of a Google Cloud service account \
                     invited to Play Console? (No starts a step-by-step setup.)",
                    false,
                )
                .context("failed to read the answer; pass --key-file <PATH>")?;
            if have_key {
                let answer = ui
                    .ask("Path to the JSON key file of the service account: ")
                    .context("failed to read the key file path; pass --key-file <PATH>")?;
                let path = parse_path_answer(&answer)
                    .context("no key file given; pass --key-file <PATH> or --key-stdin")?;
                return Ok(unchecked(read_key_file(&path)?, Some(path)));
            }
            let guided = guide::run(ui, &options, verifier).await?;
            Ok(ReadKey {
                key: guided.key,
                file: Some(guided.file),
                checked: guided.checked,
            })
        }
    }
}

/// Читает новый ключ, проверяет его (если `verifier` задан) и сохраняет в системном
/// хранилище. Если чтение или проверка не прошли, ничего не сохраняется.
pub async fn store_new_key<V: KeyVerifier>(
    store: &dyn KeyStore,
    verifier: Option<&V>,
    ui: &mut dyn Ui,
    profile: &str,
    source: KeySource<'_>,
) -> anyhow::Result<NewKey> {
    let ReadKey { key, file, checked } = read_from_source(ui, verifier, source).await?;
    ui.say(&format!(
        "Service account: {} (project {}).",
        key.client_email().masked(),
        key.project_id().as_str()
    ));

    match verifier {
        // Мастер уже проверил ключ (с повторами) и сообщил результат.
        Some(_) if checked => {}
        Some(verifier) => {
            let outcome = verifier.check(&key).await.map_err(|err| {
                anyhow::anyhow!(
                    "{err:#} Nothing was stored. Re-run with --no-verify to store the key \
                     without verification."
                )
            })?;
            ui.say(&format!("Key is valid: {outcome}."));
        }
        None => ui.say("Skipping the key check (--no-verify)."),
    }

    let replaced = store.contains(profile)?;
    store.set(profile, &key)?;
    ui.say(&format!(
        "Service account key {} in the system keychain (service `{KEYRING_SERVICE}`, account \
         `{profile}`).",
        if replaced { "replaced" } else { "saved" }
    ));
    Ok(NewKey { key, file })
}

/// Путь к gcloud: `--gcloud` (абсолютным путём) или найденный в `PATH`. Путь сохраняется в
/// профиле: MCP-клиент может запустить сервер с другим `PATH`.
pub fn resolve_gcloud(path: Option<&Path>) -> anyhow::Result<PathBuf> {
    match path {
        Some(path) => {
            let absolute = std::path::absolute(path)
                .with_context(|| format!("cannot resolve --gcloud `{}`", path.display()))?;
            if !absolute.is_file() {
                bail!("--gcloud `{}` is not a file", absolute.display());
            }
            Ok(absolute)
        }
        None => find_in_path(GCLOUD_PROGRAM).context(
            "gcloud (the Google Cloud CLI) was not found in PATH; install it \
             (https://cloud.google.com/sdk/docs/install), sign in with `gcloud auth login`, or \
             pass its path with --gcloud <PATH>",
        ),
    }
}

/// Настраивает gcloud impersonation сервисного аккаунта `email`: проверяет адрес и gcloud,
/// затем (если `verifier` задан) получает токен через gcloud и вызывает API. Ничего не
/// сохраняет.
pub async fn setup_gcloud<V: KeyVerifier>(
    verifier: Option<&V>,
    ui: &mut dyn Ui,
    email: &str,
    gcloud: Option<&Path>,
) -> anyhow::Result<GcloudAccount> {
    let service_account = validate_service_account_email(email).map_err(|err| anyhow!("{err}"))?;
    let account = GcloudAccount {
        service_account,
        gcloud: resolve_gcloud(gcloud)?,
    };
    ui.say(&format!(
        "Service account: {} through gcloud impersonation ({}).",
        mask_email(&account.service_account),
        account.gcloud.display()
    ));
    match verifier {
        Some(verifier) => {
            let outcome = verifier
                .check_credentials(&Credentials::Gcloud(account.clone()))
                .await
                .map_err(|err| {
                    anyhow!(
                        "{err:#} Nothing was saved. Re-run with --no-verify to save the profile \
                         without verification."
                    )
                })?;
            ui.say(&format!("Impersonation works: {outcome}."));
        }
        None => ui.say("Skipping the check (--no-verify)."),
    }
    Ok(account)
}

/// Убирает из хранилища ключ, оставшийся от прежнего способа входа профиля: профилю
/// gcloud impersonation хранилище не нужно.
pub fn forget_stored_key(store: &dyn KeyStore, ui: &mut dyn Ui, profile: &str) {
    match store.delete(profile) {
        Ok(()) => ui.say(&format!(
            "Removed the credentials stored earlier for profile `{profile}` from the system \
             keychain: with gcloud impersonation the profile needs none."
        )),
        Err(AuthError::NotFound { .. }) => {}
        Err(err) => ui.say(&format!(
            "Could not remove the credentials stored earlier for profile `{profile}` ({err}); \
             remove them in the system keychain (service `{KEYRING_SERVICE}`, account \
             `{profile}`)."
        )),
    }
}

/// Возвращает хранилище профиля в прежнее состояние, если профиль не удалось записать.
pub fn restore_stored(
    store: &dyn KeyStore,
    profile: &str,
    previous: Option<&StoredCredential>,
) -> Result<(), AuthError> {
    match previous {
        Some(StoredCredential::ServiceAccount(key)) => store.set(profile, key),
        Some(StoredCredential::User(credential)) => store.set_user(profile, credential),
        None => match store.delete(profile) {
            Ok(()) | Err(AuthError::NotFound { .. }) => Ok(()),
            Err(err) => Err(err),
        },
    }
}

/// Предлагает удалить исходный файл ключа: только в терминале, по умолчанию — нет
/// (Google Cloud отдаёт JSON-ключ только при создании, и файл может быть единственной
/// резервной копией). Без терминала (CI, скрипты) вопроса нет и файл не трогается.
pub fn offer_to_delete_key_file(ui: &mut dyn Ui, key_file: &Path) {
    if !ui.is_interactive() {
        return;
    }
    let question = format!(
        "Delete the key file {}? Google Cloud lets you download a key only when it is \
         created, so keep a backup (for example, in a password manager) before deleting it.",
        key_file.display()
    );
    match ui.confirm(&question, false) {
        Ok(true) => match fs::remove_file(key_file) {
            Ok(()) => ui.say(&format!("Deleted {}.", key_file.display())),
            Err(err) => ui.say(&format!(
                "Could not delete {}: {err}. Delete it yourself.",
                key_file.display()
            )),
        },
        Ok(false) => ui.say(&format!(
            "Kept {}. Store it safely or delete it: the server only needs the keychain copy.",
            key_file.display()
        )),
        // Ошибка ввода здесь не повод считать команду неудачной: ключ уже сохранён.
        Err(_) => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn path_answers() {
        assert_eq!(parse_path_answer("  "), None);
        assert_eq!(
            parse_path_answer("'/tmp/key.json' "),
            Some(PathBuf::from("/tmp/key.json"))
        );
        assert_eq!(
            parse_path_answer("\"/tmp/a b.json\""),
            Some(PathBuf::from("/tmp/a b.json"))
        );
        if cfg!(windows) {
            assert_eq!(
                parse_path_answer(r#""C:\Users\Jane Doe\key.json""#),
                Some(PathBuf::from(r"C:\Users\Jane Doe\key.json"))
            );
        } else {
            assert_eq!(
                parse_path_answer("/tmp/a\\ b.json"),
                Some(PathBuf::from("/tmp/a b.json"))
            );
        }
        if let Some(home) = dirs::home_dir() {
            assert_eq!(parse_path_answer("~/k.json"), Some(home.join("k.json")));
        }
    }

    #[test]
    fn oversized_input_is_rejected() {
        let big = "x".repeat(MAX_KEY_FILE_BYTES + 10);
        let err = read_key(&mut big.as_bytes(), "stdin").unwrap_err();
        assert!(format!("{err:#}").contains("larger than"), "{err:#}");
    }
}
