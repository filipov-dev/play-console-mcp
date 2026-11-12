//! Загрузка медиа (`supportsMediaUpload`): файл с диска на путь `/upload/...` операции.
//!
//! Протоколы Google ([`MediaUploadDef`]):
//!
//! - простая загрузка (`uploadType=media`): весь файл одним `POST` на
//!   [`MediaUploadDef::simple_path`] — для небольших файлов (изображения листинга);
//! - resumable (`uploadType=resumable`): `POST` на [`MediaUploadDef::resumable_path`]
//!   с метаданными и `X-Upload-Content-Type`/`X-Upload-Content-Length` открывает сессию,
//!   адрес сессии приходит в `Location`; затем `PUT` частями по [`DEFAULT_CHUNK_SIZE`] с
//!   `Content-Range: bytes a-b/N`. Ответ `308` значит «часть принята», заголовок `Range`
//!   (`bytes=0-k`) — сколько байт сессия уже сохранила; следующая часть начинается с `k+1`,
//!   даже если сервер принял меньше, чем ему отправили. Последняя часть получает `200`/`201`
//!   с ресурсом (`Bundle`, `Apk`, ...). После обрыва (сеть, таймаут, `5xx`, `429`) клиент
//!   ждёт и спрашивает состояние сессии (`PUT` без тела с `Content-Range: bytes */N`) и
//!   продолжает с последнего принятого байта. `404`/`410` — сессия истекла, файл нужно
//!   загрузить заново;
//! - raw (`X-Goog-Upload-Protocol: raw`, [`UploadProtocol::Raw`]): весь файл одним `POST`
//!   потоком с диска на путь простой загрузки, без `uploadType`; имя файла — в
//!   `X-Goog-Upload-File-Name`. Так загружает сборки Firebase App Distribution (в
//!   discovery у неё только простая загрузка, а сборки бывают в сотни мегабайт): файл не
//!   читается в память целиком, сессии и её адреса нет. Ответ — длительная операция
//!   (`Operation`), её опрашивает вызывающий.
//!
//! Безопасность:
//! - адрес сессии — временные учётные данные загрузки ([`UploadSession`]): он не попадает
//!   в `Debug`, тексты ошибок, логи и ответ. Тело ошибок проходит вырезание токенов и
//!   секретов по виду ([`crate::scrub::scrub_secrets`] вырезает и адреса с `upload_id`);
//! - адрес сессии принимается только в origin сервиса (тот же хост, что у API): только
//!   туда уходит `Authorization` — так делают и клиентские библиотеки Google, и сессия
//!   не может увести токен на чужой хост;
//! - редиректы не выполняются: `308` здесь — шаг протокола, а не перенаправление;
//! - размер проверяется по `maxSize`, тип содержимого — по `accept` до первого запроса;
//! - файл читается частями, целиком в память попадает только при простой загрузке
//!   (не больше [`UploadOptions::simple_limit`]).
//!
//! Попутно считается SHA-256 файла ([`UploadOutcome::sha256`]): им можно сверить ответ
//! Google (`Bundle.sha256`, `Image.sha256`).

use std::fmt;
use std::path::{Path, PathBuf};
use std::time::Duration;

use reqwest::header::{self, HeaderValue};
use reqwest::{StatusCode, redirect};
use rsa::sha2::{Digest, Sha256};
use serde_json::Value;
use tokio::io::{AsyncReadExt, AsyncSeekExt};

use super::{
    ACCEPT_JSON, ApiClient, ApiError, ApiResponse, CONNECT_TIMEOUT, HttpError, USER_AGENT,
    authorization, backoff, describe_client_error, describe_reqwest_error, io_error,
    next_page_token, parse_retry_after, render_path, should_retry,
};
use crate::spec::{MediaUploadDef, OperationDef};

/// Размер части resumable-загрузки по умолчанию: 8 МиБ.
pub const DEFAULT_CHUNK_SIZE: u64 = 8 * 1024 * 1024;

/// Кратность части resumable-загрузки (кроме последней): 256 КиБ.
pub const CHUNK_GRANULARITY: u64 = 256 * 1024;

/// До какого размера файл загружается простой загрузкой при [`UploadProtocol::Auto`].
pub const DEFAULT_SIMPLE_UPLOAD_LIMIT: u64 = 5 * 1024 * 1024;

/// Таймаут одного запроса загрузки. Последняя часть AAB ждёт обработки сборки на стороне
/// Google, это бывает долго.
pub const DEFAULT_UPLOAD_TIMEOUT: Duration = Duration::from_secs(15 * 60);

/// Сколько раз подряд продолжать загрузку после обрыва без продвижения.
pub const DEFAULT_UPLOAD_RETRIES: u32 = 5;

/// Тип содержимого по умолчанию для сборок и файлов деобфускации.
pub const OCTET_STREAM: &str = "application/octet-stream";

/// Каким протоколом загружать.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UploadProtocol {
    /// Простая загрузка для файлов до [`UploadOptions::simple_limit`] без метаданных,
    /// resumable — для остальных (если операция её поддерживает).
    Auto,
    /// Только простая загрузка (`uploadType=media`).
    Simple,
    /// Только resumable (`uploadType=resumable`).
    Resumable,
    /// `X-Goog-Upload-Protocol: raw`: весь файл одним запросом потоком с диска (см. модуль).
    Raw,
}

/// Настройки загрузки.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UploadOptions {
    pub protocol: UploadProtocol,
    /// Размер части resumable-загрузки, кратен [`CHUNK_GRANULARITY`].
    pub chunk_size: u64,
    /// Порог простой загрузки для [`UploadProtocol::Auto`], байт.
    pub simple_limit: u64,
    /// Сколько раз подряд повторять шаг resumable-загрузки после обрыва, `5xx` или `429`
    /// (счётчик сбрасывается, когда сессия принимает новые байты). Паузы — по
    /// [`super::RetryPolicy`] клиента. Простая загрузка повторяется только по правилам
    /// клиента (`429`; `POST` после `5xx` не повторяется).
    pub max_retries: u32,
    /// Таймаут одного запроса загрузки.
    pub timeout: Duration,
}

impl Default for UploadOptions {
    fn default() -> Self {
        Self {
            protocol: UploadProtocol::Auto,
            chunk_size: DEFAULT_CHUNK_SIZE,
            simple_limit: DEFAULT_SIMPLE_UPLOAD_LIMIT,
            max_retries: DEFAULT_UPLOAD_RETRIES,
            timeout: DEFAULT_UPLOAD_TIMEOUT,
        }
    }
}

/// Загрузка файла в операцию с `media_upload`. Пути — с уже подставленными параметрами.
#[derive(Debug, Clone)]
pub struct UploadRequest {
    /// Сервис ([`crate::ApiDef::slug`]).
    pub service: String,
    /// Путь простой загрузки (`/upload/...`).
    pub simple_path: String,
    /// Путь resumable-загрузки (`/resumable/upload/...`); `None` — не поддерживается.
    pub resumable_path: Option<String>,
    /// Параметры query операции (без `uploadType`: его ставит загрузка).
    pub query: Vec<(String, String)>,
    /// JSON-метаданные ресурса: тело запроса, открывающего resumable-сессию. С метаданными
    /// загрузка всегда resumable (простая загрузка без multipart их не передаёт).
    pub metadata: Option<Value>,
    /// Тип содержимого файла (`application/octet-stream`, `image/png`).
    pub content_type: String,
    /// `maxSize` операции.
    pub max_size: Option<u64>,
    /// `accept` операции; пусто — любой тип.
    pub accept: Vec<String>,
    /// Файл: канонический путь, проверенный политикой файлов ядра.
    pub file: PathBuf,
}

impl UploadRequest {
    /// Загрузка по описанию медиа операции: параметры пути подставляются из `params`
    /// ([`render_path`]) в оба шаблона.
    pub fn new<F>(
        service: impl Into<String>,
        def: &MediaUploadDef,
        mut params: F,
        file: impl Into<PathBuf>,
        content_type: impl Into<String>,
    ) -> Result<Self, ApiError>
    where
        F: FnMut(&str) -> Option<String>,
    {
        let simple_path = render_path(def.simple_path, &mut params)?;
        let resumable_path = def
            .resumable_path
            .map(|template| render_path(template, &mut params))
            .transpose()?;
        Ok(Self {
            service: service.into(),
            simple_path,
            resumable_path,
            query: Vec::new(),
            metadata: None,
            content_type: content_type.into(),
            max_size: def.max_size,
            accept: def.accept.iter().map(|s| (*s).to_owned()).collect(),
            file: file.into(),
        })
    }

    /// Загрузка для операции таблицы спецификации (у операции должен быть `media_upload`).
    pub fn for_operation<F>(
        op: &OperationDef,
        params: F,
        file: impl Into<PathBuf>,
        content_type: impl Into<String>,
    ) -> Result<Self, ApiError>
    where
        F: FnMut(&str) -> Option<String>,
    {
        let Some(def) = &op.media_upload else {
            return Err(ApiError::InvalidRequest(format!(
                "`{}` does not accept file uploads",
                op.tool_name
            )));
        };
        Self::new(op.api, def, params, file, content_type)
    }

    /// Добавляет параметр query операции.
    pub fn with_query(mut self, key: impl Into<String>, value: impl Into<String>) -> Self {
        self.query.push((key.into(), value.into()));
        self
    }

    /// Задаёт JSON-метаданные (тело запроса, открывающего сессию).
    pub fn with_metadata(mut self, metadata: Value) -> Self {
        self.metadata = Some(metadata);
        self
    }
}

/// Результат загрузки.
#[derive(Debug, Clone, PartialEq)]
pub struct UploadOutcome {
    /// Ответ операции (последняя часть resumable или ответ простой загрузки).
    pub response: ApiResponse,
    /// Размер файла, байт.
    pub bytes: u64,
    /// SHA-256 файла (hex, нижний регистр).
    pub sha256: String,
    /// Каким протоколом загружено: [`UploadProtocol::Simple`],
    /// [`UploadProtocol::Resumable`] или [`UploadProtocol::Raw`].
    pub protocol: UploadProtocol,
    /// Сколько запросов с частями файла отправлено (у простой загрузки — 1).
    pub chunks: u32,
    /// Сколько раз загрузка продолжалась после обрыва.
    pub resumed: u32,
}

/// Адрес resumable-сессии. Это учётные данные загрузки: в `Debug` и `Display` не выводится.
#[derive(Clone)]
pub struct UploadSession(url::Url);

impl fmt::Debug for UploadSession {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("UploadSession(***)")
    }
}

/// Подходит ли тип содержимого под `accept` операции (`image/*`, точное совпадение).
/// Пустой `accept` — любой тип.
pub fn content_type_accepted(content_type: &str, accept: &[String]) -> bool {
    let essence = content_type
        .split(';')
        .next()
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();
    if accept.is_empty() {
        return true;
    }
    accept.iter().any(|pattern| {
        let pattern = pattern.trim().to_ascii_lowercase();
        if pattern == "*/*" {
            return true;
        }
        match pattern.strip_suffix("/*") {
            Some(prefix) => essence
                .split_once('/')
                .is_some_and(|(kind, sub)| kind == prefix && !sub.is_empty()),
            None => essence == pattern,
        }
    })
}

/// SHA-256 байтов (hex, нижний регистр), как в `sha256` ответов Google.
pub fn sha256_hex(bytes: &[u8]) -> String {
    hex(&Sha256::digest(bytes))
}

/// SHA-256 файла (hex, нижний регистр) и его размер. Файл читается частями.
pub async fn sha256_file(path: &Path) -> Result<(String, u64), ApiError> {
    let mut file = tokio::fs::File::open(path)
        .await
        .map_err(|e| io_error("could not open", path, &e))?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 256 * 1024];
    let mut total: u64 = 0;
    loop {
        let read = file
            .read(&mut buf)
            .await
            .map_err(|e| io_error("could not read", path, &e))?;
        if read == 0 {
            break;
        }
        hasher.update(&buf[..read]);
        total += read as u64;
    }
    Ok((hex(&hasher.finalize()), total))
}

fn hex(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        out.push(DIGITS[usize::from(byte >> 4)] as char);
        out.push(DIGITS[usize::from(byte & 0x0f)] as char);
    }
    out
}

/// Описание размера для агента.
fn human_size(bytes: u64) -> String {
    const MIB: u64 = 1024 * 1024;
    if bytes >= MIB {
        format!("{:.1} MiB", bytes as f64 / MIB as f64)
    } else {
        format!("{bytes} bytes")
    }
}

/// Ответ шага resumable-загрузки.
enum Step {
    /// `308`: сессия сохранила байты до этого смещения (не включая).
    Incomplete(u64),
    /// Загрузка завершена, ответ операции.
    Done(ApiResponse),
}

/// Ошибка шага, после которой можно спросить состояние сессии и продолжить.
enum StepError {
    Retryable(ApiError, Option<Duration>),
    Fatal(ApiError),
}

impl ApiClient {
    /// Загружает файл `request.file` в операцию с `media_upload` (см. модуль).
    ///
    /// Простая или resumable — по [`UploadOptions::protocol`]. Проверки до запросов: файл
    /// существует и не пуст, размер не больше `maxSize`, тип содержимого подходит под
    /// `accept`, размер части кратен 256 КиБ.
    pub async fn upload(
        &self,
        request: UploadRequest,
        options: &UploadOptions,
    ) -> Result<UploadOutcome, ApiError> {
        if self.config.tokens_for(&request.service).is_none() {
            return Err(ApiError::MissingCredentials);
        }
        if !content_type_accepted(&request.content_type, &request.accept) {
            return Err(ApiError::InvalidRequest(format!(
                "content type `{}` is not accepted by this upload (accepted: {})",
                request.content_type,
                request.accept.join(", ")
            )));
        }
        HeaderValue::from_str(&request.content_type)
            .map_err(|_| ApiError::InvalidRequest("invalid content type of the upload".into()))?;
        if options.chunk_size == 0 || !options.chunk_size.is_multiple_of(CHUNK_GRANULARITY) {
            return Err(ApiError::InvalidRequest(format!(
                "the upload chunk size must be a positive multiple of {CHUNK_GRANULARITY} bytes"
            )));
        }
        let meta = tokio::fs::metadata(&request.file)
            .await
            .map_err(|e| io_error("could not read", &request.file, &e))?;
        if !meta.is_file() {
            return Err(ApiError::InvalidRequest(format!(
                "`{}` is not a regular file",
                request.file.display()
            )));
        }
        let total = meta.len();
        if total == 0 {
            return Err(ApiError::InvalidRequest(format!(
                "`{}` is empty",
                request.file.display()
            )));
        }
        if let Some(max) = request.max_size
            && total > max
        {
            return Err(ApiError::InvalidRequest(format!(
                "`{}` is {}, larger than the {} this upload accepts",
                request.file.display(),
                human_size(total),
                human_size(max)
            )));
        }

        let resumable = match options.protocol {
            UploadProtocol::Raw => {
                if request.metadata.is_some() {
                    return Err(ApiError::InvalidRequest(
                        "upload metadata needs a resumable upload".into(),
                    ));
                }
                return self.upload_raw(&request, options, total).await;
            }
            UploadProtocol::Simple => {
                if request.metadata.is_some() {
                    return Err(ApiError::InvalidRequest(
                        "upload metadata needs a resumable upload".into(),
                    ));
                }
                false
            }
            UploadProtocol::Resumable => true,
            UploadProtocol::Auto => request.metadata.is_some() || total > options.simple_limit,
        };
        if resumable && request.resumable_path.is_none() {
            if options.protocol == UploadProtocol::Resumable || request.metadata.is_some() {
                return Err(ApiError::InvalidRequest(
                    "this operation does not support resumable uploads".into(),
                ));
            }
            // Resumable не поддерживается: простая загрузка, пока файл не слишком велик для
            // памяти (лимит — та же часть resumable-загрузки, умноженная на 8).
            if total > options.simple_limit.max(options.chunk_size * 8) {
                return Err(ApiError::InvalidRequest(format!(
                    "`{}` is too large for a simple upload, and this operation does not support \
                     resumable uploads",
                    request.file.display()
                )));
            }
            return self.upload_simple(&request, options, total).await;
        }
        if resumable {
            self.upload_resumable(&request, options, total).await
        } else {
            self.upload_simple(&request, options, total).await
        }
    }

    /// Клиент для запросов загрузки: без редиректов (у resumable `308` — шаг протокола) и
    /// с долгим таймаутом.
    fn upload_http(&self, options: &UploadOptions) -> Result<reqwest::Client, ApiError> {
        reqwest::Client::builder()
            .user_agent(USER_AGENT)
            .timeout(options.timeout)
            .connect_timeout(CONNECT_TIMEOUT.min(options.timeout))
            .redirect(redirect::Policy::none())
            .build()
            .map_err(|e| ApiError::InvalidConfig(describe_client_error(&e)))
    }

    /// Запрос с `Authorization` (токен сервиса `service`) и повторами по правилам клиента:
    /// `401` — один повтор с новым токеном, `429`/квота — для любого запроса, `5xx` — если
    /// `idempotent`. `build` собирает запрос заново для каждой попытки (тело-поток файла
    /// нельзя отправить дважды).
    async fn send_authorized<F>(
        &self,
        service: &str,
        idempotent: bool,
        mut build: F,
    ) -> Result<reqwest::Response, ApiError>
    where
        F: FnMut() -> Result<reqwest::RequestBuilder, ApiError>,
    {
        let Some(tokens) = self.config.tokens_for(service) else {
            return Err(ApiError::MissingCredentials);
        };
        let retry = self.config.retry;
        let mut attempt: u32 = 0;
        let mut token_renewed = false;
        loop {
            let token = tokens.token().await?;
            let response = build()?
                .header(header::AUTHORIZATION, authorization(&token)?)
                .send()
                .await
                .map_err(|e| ApiError::Transport(describe_reqwest_error(&e.without_url())))?;
            let status = response.status();
            if status.is_success() {
                return Ok(response);
            }
            if status == StatusCode::UNAUTHORIZED && !token_renewed {
                token_renewed = true;
                drop(response);
                tokens.invalidate(&token).await;
                continue;
            }
            let retry_after = parse_retry_after(response.headers());
            let error = self.http_error(status, retry_after, response).await;
            if should_retry(&error, idempotent) && attempt < retry.max_retries {
                let delay = retry_after.unwrap_or_else(|| backoff(retry.default_delay, attempt));
                if delay <= retry.max_delay {
                    attempt += 1;
                    tokio::time::sleep(delay).await;
                    continue;
                }
            }
            return Err(ApiError::Http(Box::new(error)));
        }
    }

    /// Ответ операции из успешного ответа загрузки.
    async fn upload_response(&self, response: reqwest::Response) -> Result<ApiResponse, ApiError> {
        let status = response.status().as_u16();
        let body = self
            .read_body(response, self.config.max_response_bytes)
            .await?;
        let next_page_token = match &body {
            super::ResponseBody::Json(value) => next_page_token(value),
            _ => None,
        };
        Ok(ApiResponse {
            status,
            body,
            next_page_token,
        })
    }

    fn upload_url(
        &self,
        request: &UploadRequest,
        path: &str,
        upload_type: &str,
    ) -> Result<url::Url, ApiError> {
        let mut query = vec![("uploadType".to_owned(), upload_type.to_owned())];
        query.extend(
            request
                .query
                .iter()
                .filter(|(key, _)| key != "uploadType")
                .cloned(),
        );
        self.build_url(&request.service, path, &query)
    }

    async fn upload_simple(
        &self,
        request: &UploadRequest,
        options: &UploadOptions,
        total: u64,
    ) -> Result<UploadOutcome, ApiError> {
        let url = self.upload_url(request, &request.simple_path, "media")?;
        let bytes = tokio::fs::read(&request.file)
            .await
            .map_err(|e| io_error("could not read", &request.file, &e))?;
        if bytes.len() as u64 != total {
            return Err(ApiError::Io(format!(
                "`{}` changed while it was being uploaded",
                request.file.display()
            )));
        }
        let sha256 = hex(&Sha256::digest(&bytes));
        let http = self.upload_http(options)?;
        tracing::debug!(
            service = %request.service,
            path = %request.simple_path,
            bytes = total,
            "простая загрузка файла"
        );
        let content_type = request.content_type.clone();
        let response = self
            .send_authorized(&request.service, false, || {
                Ok(http
                    .post(url.clone())
                    .header(header::ACCEPT, ACCEPT_JSON)
                    .header(header::CONTENT_TYPE, content_type.as_str())
                    .body(bytes.clone()))
            })
            .await?;
        let response = self.upload_response(response).await?;
        Ok(UploadOutcome {
            response,
            bytes: total,
            sha256,
            protocol: UploadProtocol::Simple,
            chunks: 1,
            resumed: 0,
        })
    }

    /// Загрузка протоколом raw: файл потоком с диска одним `POST`. SHA-256 считается до
    /// отправки отдельным чтением; размер файла сверяется до и после.
    async fn upload_raw(
        &self,
        request: &UploadRequest,
        options: &UploadOptions,
        total: u64,
    ) -> Result<UploadOutcome, ApiError> {
        let query: Vec<(String, String)> = request
            .query
            .iter()
            .filter(|(key, _)| key != "uploadType")
            .cloned()
            .collect();
        let url = self.build_url(&request.service, &request.simple_path, &query)?;
        let (sha256, hashed) = sha256_file(&request.file).await?;
        if hashed != total {
            return Err(changed(&request.file));
        }
        let file_name = raw_file_name(&request.file);
        let http = self.upload_http(options)?;
        tracing::debug!(
            service = %request.service,
            path = %request.simple_path,
            bytes = total,
            "загрузка файла протоколом raw"
        );
        let content_type = request.content_type.clone();
        let path = request.file.clone();
        let response = self
            .send_authorized(&request.service, false, || {
                // Тело-поток отправляется один раз: для повтора (401, 429) файл
                // открывается заново.
                let file = std::fs::File::open(&path)
                    .map_err(|e| io_error("could not open", &path, &e))?;
                let body = reqwest::Body::from(tokio::fs::File::from_std(file));
                Ok(http
                    .post(url.clone())
                    .header(header::ACCEPT, ACCEPT_JSON)
                    .header(header::CONTENT_TYPE, content_type.as_str())
                    .header(header::CONTENT_LENGTH, total)
                    .header("x-goog-upload-protocol", "raw")
                    .header("x-goog-upload-file-name", file_name.as_str())
                    .body(body))
            })
            .await?;
        let response = self.upload_response(response).await?;
        let now = tokio::fs::metadata(&request.file)
            .await
            .map_err(|e| io_error("could not read", &request.file, &e))?;
        if now.len() != total {
            return Err(changed(&request.file));
        }
        Ok(UploadOutcome {
            response,
            bytes: total,
            sha256,
            protocol: UploadProtocol::Raw,
            chunks: 1,
            resumed: 0,
        })
    }

    /// Открывает resumable-сессию: адрес из `Location`, только в origin сервиса.
    async fn start_session(
        &self,
        http: &reqwest::Client,
        request: &UploadRequest,
        path: &str,
        total: u64,
    ) -> Result<UploadSession, ApiError> {
        let url = self.upload_url(request, path, "resumable")?;
        let body = match &request.metadata {
            Some(metadata) => serde_json::to_vec(metadata)
                .map_err(|e| ApiError::InvalidRequest(format!("upload metadata: {e}")))?,
            None => Vec::new(),
        };
        let has_metadata = request.metadata.is_some();
        let content_type = request.content_type.clone();
        // Открытие сессии ничего не создаёт: его можно повторять и после 5xx.
        let response = self
            .send_authorized(&request.service, true, || {
                let mut builder = http
                    .post(url.clone())
                    .header(header::ACCEPT, ACCEPT_JSON)
                    .header("x-upload-content-type", content_type.as_str())
                    .header("x-upload-content-length", total.to_string());
                if has_metadata {
                    builder =
                        builder.header(header::CONTENT_TYPE, "application/json; charset=UTF-8");
                }
                Ok(builder.body(body.clone()))
            })
            .await?;
        let location = response
            .headers()
            .get(header::LOCATION)
            .and_then(|v| v.to_str().ok())
            .map(str::to_owned);
        let Some(location) = location else {
            return Err(ApiError::Http(Box::new(HttpError {
                status: response.status().as_u16(),
                body: "Google did not return a resumable upload session".into(),
                ..HttpError::default()
            })));
        };
        let session = url.join(&location).map_err(|_| invalid_session())?;
        // Сессия только на том же хосте, что и API: туда уходит токен.
        if session.origin() != url.origin() || session.scheme() != url.scheme() {
            return Err(invalid_session());
        }
        Ok(UploadSession(session))
    }

    async fn upload_resumable(
        &self,
        request: &UploadRequest,
        options: &UploadOptions,
        total: u64,
    ) -> Result<UploadOutcome, ApiError> {
        let Some(path) = request.resumable_path.as_deref() else {
            return Err(ApiError::InvalidRequest(
                "this operation does not support resumable uploads".into(),
            ));
        };
        let http = self.upload_http(options)?;
        tracing::debug!(
            service = %request.service,
            path = %path,
            bytes = total,
            "resumable-загрузка файла"
        );
        let session = self.start_session(&http, request, path, total).await?;
        let mut file = tokio::fs::File::open(&request.file)
            .await
            .map_err(|e| io_error("could not open", &request.file, &e))?;

        let mut hasher = Sha256::new();
        let mut hashed: u64 = 0;
        let mut offset: u64 = 0;
        let mut chunks: u32 = 0;
        let mut resumed: u32 = 0;
        let mut failures: u32 = 0;
        let mut pending_status = false;

        let response = loop {
            let step = if pending_status {
                self.session_status(&http, &request.service, &session, total)
                    .await
            } else {
                let end = (offset + options.chunk_size).min(total);
                let chunk = read_chunk(&mut file, &request.file, offset, end).await?;
                // SHA-256 считается по первому прочтению каждого байта: повторно
                // отправленные части в хеш не входят.
                if end > hashed {
                    let skip = usize::try_from(hashed.saturating_sub(offset)).unwrap_or(0);
                    hasher.update(&chunk[skip.min(chunk.len())..]);
                    hashed = end;
                }
                chunks += 1;
                tracing::debug!(offset, end, total, "часть resumable-загрузки");
                self.put_chunk(&http, &request.service, &session, chunk, offset, end, total)
                    .await
            };
            match step {
                Ok(Step::Done(response)) => break response,
                Ok(Step::Incomplete(received)) => {
                    if received > total {
                        return Err(ApiError::Http(Box::new(HttpError {
                            status: 308,
                            body: "the upload session reported more bytes than the file has".into(),
                            ..HttpError::default()
                        })));
                    }
                    let complete = received >= total;
                    if received > offset {
                        failures = 0;
                    } else if !pending_status || complete {
                        // Сессия не приняла ничего нового (или приняла всё, но не отдала
                        // результат): это тоже попытка.
                        failures += 1;
                        if failures > options.max_retries {
                            return Err(ApiError::Http(Box::new(HttpError {
                                status: 308,
                                body: "the resumable upload session stopped accepting data; \
                                       upload the file again"
                                    .into(),
                                ..HttpError::default()
                            })));
                        }
                    }
                    offset = received;
                    // Всё принято, но ответа операции ещё нет: спросить состояние после паузы.
                    pending_status = complete;
                    if complete {
                        self.pause(failures.saturating_sub(1), None).await;
                    }
                }
                Err(StepError::Fatal(err)) => return Err(err),
                Err(StepError::Retryable(err, retry_after)) => {
                    failures += 1;
                    if failures > options.max_retries {
                        return Err(err);
                    }
                    tracing::debug!(failures, "загрузка прервалась, продолжение после паузы");
                    if !pending_status {
                        resumed += 1;
                    }
                    self.pause(failures - 1, retry_after).await;
                    pending_status = true;
                }
            }
        };

        // Хеш дочитывается, если сессия вдруг приняла файл раньше, чем его прочитали.
        if hashed < total {
            let rest = read_chunk(&mut file, &request.file, hashed, total).await?;
            hasher.update(&rest);
        }
        let now = tokio::fs::metadata(&request.file)
            .await
            .map_err(|e| io_error("could not read", &request.file, &e))?;
        if now.len() != total {
            return Err(ApiError::Io(format!(
                "`{}` changed while it was being uploaded",
                request.file.display()
            )));
        }
        Ok(UploadOutcome {
            response,
            bytes: total,
            sha256: hex(&hasher.finalize()),
            protocol: UploadProtocol::Resumable,
            chunks,
            resumed,
        })
    }

    async fn pause(&self, attempt: u32, retry_after: Option<Duration>) {
        let retry = self.config.retry;
        let delay = retry_after
            .unwrap_or_else(|| backoff(retry.default_delay, attempt))
            .min(retry.max_delay);
        tokio::time::sleep(delay).await;
    }

    /// Часть файла `[start, end)` в сессию.
    #[allow(clippy::too_many_arguments)]
    async fn put_chunk(
        &self,
        http: &reqwest::Client,
        service: &str,
        session: &UploadSession,
        chunk: Vec<u8>,
        start: u64,
        end: u64,
        total: u64,
    ) -> Result<Step, StepError> {
        let range = format!("bytes {start}-{}/{total}", end - 1);
        self.session_step(http, service, session, chunk, range)
            .await
    }

    /// Состояние сессии: `PUT` без тела с `Content-Range: bytes */N`.
    async fn session_status(
        &self,
        http: &reqwest::Client,
        service: &str,
        session: &UploadSession,
        total: u64,
    ) -> Result<Step, StepError> {
        self.session_step(
            http,
            service,
            session,
            Vec::new(),
            format!("bytes */{total}"),
        )
        .await
    }

    async fn session_step(
        &self,
        http: &reqwest::Client,
        service: &str,
        session: &UploadSession,
        body: Vec<u8>,
        content_range: String,
    ) -> Result<Step, StepError> {
        let Some(tokens) = self.config.tokens_for(service) else {
            return Err(StepError::Fatal(ApiError::MissingCredentials));
        };
        let mut token_renewed = false;
        loop {
            let token = tokens
                .token()
                .await
                .map_err(|e| StepError::Fatal(e.into()))?;
            let auth = authorization(&token).map_err(StepError::Fatal)?;
            let sent = http
                .put(session.0.clone())
                .header(header::AUTHORIZATION, auth)
                .header(header::ACCEPT, ACCEPT_JSON)
                .header(header::CONTENT_RANGE, content_range.as_str())
                .body(body.clone())
                .send()
                .await;
            let response = match sent {
                Ok(response) => response,
                // Обрыв сети или таймаут: часть могла дойти частично — спросить состояние.
                Err(e) => {
                    return Err(StepError::Retryable(
                        ApiError::Transport(describe_reqwest_error(&e.without_url())),
                        None,
                    ));
                }
            };
            let status = response.status();
            if status.as_u16() == 308 {
                let received = response
                    .headers()
                    .get(header::RANGE)
                    .and_then(|v| v.to_str().ok())
                    .and_then(parse_range_end)
                    .unwrap_or(0);
                return Ok(Step::Incomplete(received));
            }
            if status.is_success() {
                return match self.upload_response(response).await {
                    Ok(response) => Ok(Step::Done(response)),
                    // Тело ответа оборвалось: результат спросим запросом состояния.
                    Err(err @ ApiError::Transport(_)) => Err(StepError::Retryable(err, None)),
                    Err(err) => Err(StepError::Fatal(err)),
                };
            }
            if status == StatusCode::UNAUTHORIZED && !token_renewed {
                token_renewed = true;
                drop(response);
                tokens.invalidate(&token).await;
                continue;
            }
            let retry_after = parse_retry_after(response.headers());
            let mut error = self.http_error(status, retry_after, response).await;
            if matches!(status.as_u16(), 404 | 410) {
                error.body = format!(
                    "the resumable upload session expired or was cancelled by Google; upload \
                     the file again{}",
                    if error.body.is_empty() {
                        String::new()
                    } else {
                        format!(" ({})", error.body)
                    }
                );
                return Err(StepError::Fatal(ApiError::Http(Box::new(error))));
            }
            // Шаги сессии идемпотентны: часть с тем же Content-Range можно отправить снова.
            if should_retry(&error, true) {
                return Err(StepError::Retryable(
                    ApiError::Http(Box::new(error)),
                    retry_after,
                ));
            }
            return Err(StepError::Fatal(ApiError::Http(Box::new(error))));
        }
    }
}

/// Файл изменился во время загрузки.
fn changed(path: &Path) -> ApiError {
    ApiError::Io(format!(
        "`{}` changed while it was being uploaded",
        path.display()
    ))
}

/// Символы, которые кодируются в имени файла заголовка `X-Goog-Upload-File-Name` (как
/// `encodeURIComponent` в Firebase CLI): заголовок остаётся ASCII при любом имени.
const FILE_NAME_COMPONENT: &percent_encoding::AsciiSet = &percent_encoding::NON_ALPHANUMERIC
    .remove(b'-')
    .remove(b'.')
    .remove(b'_')
    .remove(b'~');

/// Имя файла для `X-Goog-Upload-File-Name`: последний компонент пути, percent-кодированный.
/// Каталоги в заголовок не попадают.
fn raw_file_name(path: &Path) -> String {
    let name = path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .filter(|name| !name.is_empty())
        .unwrap_or_else(|| "upload".to_owned());
    percent_encoding::utf8_percent_encode(&name, FILE_NAME_COMPONENT).to_string()
}

fn invalid_session() -> ApiError {
    ApiError::Http(Box::new(HttpError {
        status: 200,
        body: "Google returned a resumable upload session on another host; the upload was \
               not started"
            .into(),
        ..HttpError::default()
    }))
}

/// Конец принятого диапазона из `Range: bytes=0-k`: сколько байт принято (`k + 1`).
fn parse_range_end(value: &str) -> Option<u64> {
    let value = value.trim();
    let range = value.strip_prefix("bytes=").unwrap_or(value);
    let (_, end) = range.split_once('-')?;
    end.trim().parse::<u64>().ok().map(|end| end + 1)
}

/// Читает `[start, end)` файла.
async fn read_chunk(
    file: &mut tokio::fs::File,
    path: &Path,
    start: u64,
    end: u64,
) -> Result<Vec<u8>, ApiError> {
    let len = usize::try_from(end - start)
        .map_err(|_| ApiError::InvalidRequest("upload chunk is too large".into()))?;
    file.seek(std::io::SeekFrom::Start(start))
        .await
        .map_err(|e| io_error("could not read", path, &e))?;
    let mut buf = vec![0u8; len];
    file.read_exact(&mut buf).await.map_err(|e| {
        if e.kind() == std::io::ErrorKind::UnexpectedEof {
            ApiError::Io(format!(
                "`{}` changed while it was being uploaded",
                path.display()
            ))
        } else {
            io_error("could not read", path, &e)
        }
    })?;
    Ok(buf)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accept_patterns() {
        let images = vec!["image/*".to_owned()];
        assert!(content_type_accepted("image/png", &images));
        assert!(content_type_accepted("IMAGE/JPEG; q=1", &images));
        assert!(!content_type_accepted("application/octet-stream", &images));
        assert!(!content_type_accepted("image/", &images));
        let apk = vec![
            "application/octet-stream".to_owned(),
            "application/vnd.android.package-archive".to_owned(),
        ];
        assert!(content_type_accepted(
            "application/vnd.android.package-archive",
            &apk
        ));
        assert!(!content_type_accepted("text/plain", &apk));
        assert!(content_type_accepted("anything/else", &[]));
    }

    #[test]
    fn range_header() {
        assert_eq!(parse_range_end("bytes=0-262143"), Some(262_144));
        assert_eq!(parse_range_end("0-9"), Some(10));
        assert_eq!(parse_range_end("bytes=0-"), None);
        assert_eq!(parse_range_end("garbage"), None);
    }

    #[test]
    fn session_is_hidden_in_debug() {
        let session = UploadSession(
            url::Url::parse("https://androidpublisher.googleapis.com/upload/x?upload_id=SECRET")
                .unwrap(),
        );
        assert_eq!(format!("{session:?}"), "UploadSession(***)");
    }

    #[test]
    fn raw_file_names() {
        assert_eq!(
            raw_file_name(Path::new("/tmp/out/app-release.apk")),
            "app-release.apk"
        );
        assert_eq!(raw_file_name(Path::new("/tmp/My App.aab")), "My%20App.aab");
        assert_eq!(
            raw_file_name(Path::new("/tmp/сборка.apk")),
            "%D1%81%D0%B1%D0%BE%D1%80%D0%BA%D0%B0.apk"
        );
        assert_eq!(raw_file_name(Path::new("/")), "upload");
    }

    #[test]
    fn hex_digest() {
        assert_eq!(
            hex(&Sha256::digest(b"abc")),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert_eq!(human_size(10), "10 bytes");
        assert_eq!(human_size(3 * 1024 * 1024), "3.0 MiB");
    }
}
