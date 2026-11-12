//! Скачивание содержимого файла (`alt=media`) в локальный файл.
//!
//! Нужно операциям с `supportsMediaDownload` (`generatedapks.download`,
//! `systemapks.variants.download`) и объектам облачного хранилища (отчёты Play Console):
//! их тело — двоичный файл произвольного размера, агенту оно не отдаётся.
//!
//! [`ApiClient::download_to_file`] отличается от `save_to` в [`ApiRequest`]:
//! - тело пишется потоково во временный файл рядом с целевым, затем временный файл
//!   атомарно получает итоговое имя без перезаписи ([`persist_new_file`]): читатель никогда
//!   не видит недописанный файл под итоговым именем;
//! - размер ограничен (`max_bytes`), при превышении ничего не сохраняется;
//! - считается SHA-256 содержимого;
//! - таймаут попытки — [`MEDIA_DOWNLOAD_TIMEOUT`], а не короткий таймаут клиента.
//!
//! Токен, повторы и разбор ошибок — как у [`ApiClient::execute`]: это тот же клиент, только
//! без чтения тела в память.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use reqwest::StatusCode;
use reqwest::header::{self, HeaderValue};
use rsa::sha2::{Digest, Sha256};
use tokio::io::AsyncWriteExt;

use super::{
    ApiClient, ApiError, ApiRequest, HttpMethod, RequestBody, authorization, backoff,
    check_save_to, content_type, describe_reqwest_error, ensure_same_file, io_error,
    parse_retry_after, should_retry,
};

/// Таймаут одной попытки скачивания, включая чтение тела.
pub const MEDIA_DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(30 * 60);

/// Лимит размера скачиваемого файла по умолчанию: 4 ГиБ (APK и отчёты меньше).
pub const DEFAULT_MAX_DOWNLOAD_BYTES: u64 = 4 * 1024 * 1024 * 1024;

/// Окончание имени временного файла рядом с целевым.
const TEMP_SUFFIX: &str = "part";

/// Скачанный файл.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DownloadedFile {
    /// Итоговый путь (тот, что передан в `save_to`).
    pub path: PathBuf,
    /// Размер, байт.
    pub bytes: u64,
    /// SHA-256 содержимого, 64 шестнадцатеричных символа в нижнем регистре.
    pub sha256: String,
    /// `Content-Type` ответа.
    pub content_type: Option<String>,
}

impl ApiClient {
    /// Скачивает содержимое ресурса (`GET` с `alt=media`) в новый файл `save_to`.
    ///
    /// - `request` — `GET` без тела и без [`ApiRequest::save_to`]; `alt=media` добавляется,
    ///   если `alt` в query не задан.
    /// - `save_to` — абсолютный путь в существующем каноническом каталоге; файла с таким
    ///   именем быть не должно (существующие файлы не перезаписываются, в том числе если
    ///   файл появился во время скачивания).
    /// - `max_bytes` — предел размера; больший ответ — ошибка, файл не создаётся.
    ///
    /// При любой ошибке временный файл удаляется, итоговый не появляется.
    pub async fn download_to_file(
        &self,
        request: ApiRequest,
        save_to: &Path,
        max_bytes: u64,
    ) -> Result<DownloadedFile, ApiError> {
        if request.method != HttpMethod::Get {
            return Err(ApiError::InvalidRequest(
                "file downloads use GET requests".into(),
            ));
        }
        if request.save_to.is_some() || !matches!(request.body, RequestBody::Empty) {
            return Err(ApiError::InvalidRequest(
                "a download request has no body and no save_to of its own".into(),
            ));
        }
        let Some(tokens) = self.config.tokens_for(&request.service) else {
            return Err(ApiError::MissingCredentials);
        };
        let mut query = request.query.clone();
        if !query.iter().any(|(key, _)| key == "alt") {
            query.push(("alt".to_owned(), "media".to_owned()));
        }
        let url = self.build_url(&request.service, &request.path, &query)?;
        check_save_to(save_to).await?;
        let temp = temp_path(save_to)?;
        check_save_to(&temp).await?;

        tracing::debug!(
            service = %request.service,
            path = %request.path,
            "Google API media download"
        );

        let retry = self.config.retry;
        let mut attempt: u32 = 0;
        let mut token_renewed = false;
        let response = loop {
            let token = tokens.token().await?;
            let response = self
                .http
                .get(url.clone())
                .timeout(MEDIA_DOWNLOAD_TIMEOUT)
                .header(header::AUTHORIZATION, authorization(&token)?)
                .header(header::ACCEPT, HeaderValue::from_static("*/*"))
                .send()
                .await
                .map_err(|e| ApiError::Transport(describe_reqwest_error(&e)))?;
            let status = response.status();
            if status.is_success() {
                break response;
            }
            if status == StatusCode::UNAUTHORIZED && !token_renewed {
                token_renewed = true;
                drop(response);
                tokens.invalidate(&token).await;
                continue;
            }
            let retry_after = parse_retry_after(response.headers());
            let error = self.http_error(status, retry_after, response).await;
            // GET идемпотентен: повтор после 5xx безопасен.
            if should_retry(&error, true) && attempt < retry.max_retries {
                let delay = retry_after.unwrap_or_else(|| backoff(retry.default_delay, attempt));
                if delay <= retry.max_delay {
                    attempt += 1;
                    tokio::time::sleep(delay).await;
                    continue;
                }
            }
            return Err(ApiError::Http(Box::new(error)));
        };

        let content_type = content_type(&response);
        if response.content_length().is_some_and(|len| len > max_bytes) {
            return Err(too_large(max_bytes));
        }
        let (bytes, sha256) = write_temp(response, &temp, max_bytes).await?;
        persist_new_file(&temp, save_to).await?;
        Ok(DownloadedFile {
            path: save_to.to_path_buf(),
            bytes,
            sha256,
            content_type,
        })
    }
}

/// Делает готовый временный файл `temp` файлом `target` без перезаписи: жёсткая ссылка
/// (атомарно и с ошибкой, если `target` уже есть), затем удаление `temp`. Если файловая
/// система не поддерживает жёсткие ссылки, содержимое копируется в новый файл `target`
/// (`create_new`). `temp` удаляется в любом случае; при ошибке `target` не остаётся.
///
/// Каталоги обоих путей должны быть проверены вызывающим (обычно это один каталог).
pub async fn persist_new_file(temp: &Path, target: &Path) -> Result<(), ApiError> {
    let result = match tokio::fs::hard_link(temp, target).await {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => Err(exists(target)),
        Err(_) => copy_new(temp, target).await,
    };
    let _ = tokio::fs::remove_file(temp).await;
    result
}

/// Путь временного файла рядом с `target`: `.<имя>.<pid>-<n>.part`.
pub fn temp_path(target: &Path) -> Result<PathBuf, ApiError> {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let (Some(dir), Some(name)) = (target.parent(), target.file_name()) else {
        return Err(ApiError::InvalidRequest(format!(
            "save_to must point to a file: `{}`",
            target.display()
        )));
    };
    let unique = COUNTER.fetch_add(1, Ordering::Relaxed);
    Ok(dir.join(format!(
        ".{}.{}-{unique}.{TEMP_SUFFIX}",
        name.to_string_lossy(),
        std::process::id()
    )))
}

/// SHA-256 в шестнадцатеричном виде.
pub fn sha256_hex(digest: &[u8]) -> String {
    digest.iter().map(|b| format!("{b:02x}")).collect()
}

async fn write_temp(
    mut response: reqwest::Response,
    temp: &Path,
    max_bytes: u64,
) -> Result<(u64, String), ApiError> {
    let mut file = tokio::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(temp)
        .await
        .map_err(|e| io_error("could not create the file", temp, &e))?;
    let created = file
        .metadata()
        .await
        .map_err(|e| io_error("could not read the file metadata", temp, &e))?;
    // Как и у save_to: если каталог подменили после проверки, ничего не пишем и не удаляем
    // по пути, который теперь ведёт в другое место.
    ensure_same_file(temp, &created).await?;

    let result = async {
        let mut hasher = Sha256::new();
        let mut written: u64 = 0;
        while let Some(chunk) = response
            .chunk()
            .await
            .map_err(|e| ApiError::Transport(describe_reqwest_error(&e)))?
        {
            written += chunk.len() as u64;
            if written > max_bytes {
                return Err(too_large(max_bytes));
            }
            hasher.update(&chunk);
            file.write_all(&chunk)
                .await
                .map_err(|e| io_error("could not write the file", temp, &e))?;
        }
        file.flush()
            .await
            .map_err(|e| io_error("could not write the file", temp, &e))?;
        file.sync_all()
            .await
            .map_err(|e| io_error("could not write the file", temp, &e))?;
        Ok((written, sha256_hex(&hasher.finalize())))
    }
    .await;
    drop(file);
    if result.is_err() {
        let _ = tokio::fs::remove_file(temp).await;
    }
    result
}

async fn copy_new(temp: &Path, target: &Path) -> Result<(), ApiError> {
    let mut out = match tokio::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(target)
        .await
    {
        Ok(out) => out,
        Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => return Err(exists(target)),
        Err(err) => return Err(io_error("could not create the file", target, &err)),
    };
    let result = async {
        let mut source = tokio::fs::File::open(temp)
            .await
            .map_err(|e| io_error("could not read the file", temp, &e))?;
        tokio::io::copy(&mut source, &mut out)
            .await
            .map_err(|e| io_error("could not write the file", target, &e))?;
        out.sync_all()
            .await
            .map_err(|e| io_error("could not write the file", target, &e))
    }
    .await;
    drop(out);
    if result.is_err() {
        let _ = tokio::fs::remove_file(target).await;
    }
    result
}

fn exists(target: &Path) -> ApiError {
    ApiError::InvalidRequest(format!(
        "the file already exists and is not overwritten: `{}`",
        target.display()
    ))
}

fn too_large(max_bytes: u64) -> ApiError {
    ApiError::Io(format!(
        "the file is larger than the download limit of {max_bytes} bytes; nothing was saved"
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn persist_does_not_overwrite_and_removes_the_temp_file() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().canonicalize().unwrap();
        let target = base.join("out.bin");
        let temp = temp_path(&target).unwrap();
        assert_eq!(temp.parent(), Some(base.as_path()));
        assert!(
            temp.file_name()
                .unwrap()
                .to_string_lossy()
                .starts_with(".out.bin.")
        );

        std::fs::write(&temp, b"one").unwrap();
        persist_new_file(&temp, &target).await.unwrap();
        assert_eq!(std::fs::read(&target).unwrap(), b"one");
        assert!(!temp.exists());

        let temp = temp_path(&target).unwrap();
        std::fs::write(&temp, b"two").unwrap();
        let err = persist_new_file(&temp, &target).await.unwrap_err();
        assert!(err.to_string().contains("already exists"), "{err}");
        assert_eq!(std::fs::read(&target).unwrap(), b"one");
        assert!(!temp.exists());
    }

    #[test]
    fn sha256_is_lower_hex() {
        let digest = Sha256::digest(b"abc");
        assert_eq!(
            sha256_hex(&digest),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }
}
