//! Общее для составных инструментов, которые загружают файлы: поиск операции загрузки по
//! `operationId`, загрузка через [`ApiClient::upload`](play_console_api::ApiClient)
//! (простая или resumable) и сведения о загрузке для ответа.
//!
//! Адрес resumable-сессии остаётся внутри исполнителя: в ответ попадают только размер,
//! SHA-256, протокол и число частей.

use std::path::{Path, PathBuf};

use play_console_api::{
    OperationDef,
    executor::{
        ApiError, ResponseBody,
        upload::{UploadOptions, UploadOutcome, UploadProtocol, UploadRequest},
    },
    spec,
};
use serde_json::{Value, json};

use super::{Context, ToolError};

/// Настройки загрузки составных инструментов. В тестах части и порог простой загрузки
/// маленькие, чтобы resumable проверялась на небольших файлах.
pub(crate) fn upload_options() -> UploadOptions {
    #[cfg(not(test))]
    {
        UploadOptions::default()
    }
    #[cfg(test)]
    {
        UploadOptions {
            simple_limit: 64 * 1024,
            chunk_size: 256 * 1024,
            timeout: std::time::Duration::from_secs(5),
            ..UploadOptions::default()
        }
    }
}

/// Операция с загрузкой файла по `operationId`.
pub(crate) fn upload_operation(operation_id: &str) -> Result<&'static OperationDef, ToolError> {
    spec::operations()
        .iter()
        .find(|op| op.operation_id == operation_id && op.media_upload.is_some())
        .ok_or_else(|| {
            ToolError::new(format!(
                "internal error: the upload operation `{operation_id}` is missing from the \
                 server's API description"
            ))
        })
}

/// Загрузка файла в операцию: параметры пути — `params`, query — `query`.
pub(crate) async fn upload(
    ctx: &Context,
    operation_id: &str,
    params: &[(&str, &str)],
    query: &[(&str, String)],
    file: &Path,
    content_type: &str,
    protocol: Option<UploadProtocol>,
) -> Result<UploadOutcome, ApiError> {
    let op = upload_operation(operation_id).map_err(|err| ApiError::InvalidRequest(err.message))?;
    let mut request = UploadRequest::for_operation(
        op,
        |name| {
            params
                .iter()
                .find(|(param, _)| *param == name)
                .map(|(_, value)| (*value).to_owned())
        },
        file,
        content_type,
    )?;
    for (key, value) in query {
        request = request.with_query(*key, value.clone());
    }
    let mut options = upload_options();
    if let Some(protocol) = protocol {
        options.protocol = protocol;
    }
    ctx.api.upload(request, &options).await
}

/// Сведения о загрузке для ответа агенту (без адреса сессии).
pub(crate) fn upload_summary(outcome: &UploadOutcome) -> Value {
    let protocol = match outcome.protocol {
        UploadProtocol::Resumable => "resumable",
        UploadProtocol::Raw => "raw",
        _ => "simple",
    };
    let mut summary = json!({
        "bytes": outcome.bytes,
        "sha256": outcome.sha256,
        "protocol": protocol,
    });
    if outcome.protocol == UploadProtocol::Resumable {
        summary["chunks"] = json!(outcome.chunks);
        summary["resumed_after_errors"] = json!(outcome.resumed);
    }
    summary
}

/// JSON ответа операции загрузки (`Bundle`, `Apk`, `Image`, ...); пустой ответ — `{}`.
pub(crate) fn response_json(outcome: &UploadOutcome) -> Value {
    match &outcome.response.body {
        ResponseBody::Json(value) => value.clone(),
        _ => json!({}),
    }
}

/// Строковый аргумент; пустая строка — как отсутствующий.
pub(crate) fn str_arg<'a>(args: &'a Value, name: &str) -> Result<Option<&'a str>, ToolError> {
    match args.get(name) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(text)) if text.trim().is_empty() => Ok(None),
        Some(Value::String(text)) => Ok(Some(text.trim())),
        Some(_) => Err(ToolError::new(format!("`{name}` must be a string"))),
    }
}

/// Обязательный строковый аргумент.
pub(crate) fn required_str<'a>(args: &'a Value, name: &str) -> Result<&'a str, ToolError> {
    str_arg(args, name)?.ok_or_else(|| ToolError::new(format!("`{name}` is required")))
}

/// Логический аргумент.
pub(crate) fn bool_arg(args: &Value, name: &str) -> Result<Option<bool>, ToolError> {
    match args.get(name) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Bool(value)) => Ok(Some(*value)),
        Some(_) => Err(ToolError::new(format!("`{name}` must be a boolean"))),
    }
}

/// Локальный файл для чтения по правилам сервера.
pub(crate) fn read_path(ctx: &Context, name: &str, path: &str) -> Result<PathBuf, ToolError> {
    ctx.files
        .resolve_read(path)
        .map_err(|err| ToolError::new(format!("`{name}`: {err}")))
}

/// Вид сборки по расширению файла.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Artifact {
    Bundle,
    Apk,
}

impl Artifact {
    pub(crate) fn from_path(path: &Path) -> Result<Self, ToolError> {
        let ext = path
            .extension()
            .and_then(|e| e.to_str())
            .map(str::to_ascii_lowercase);
        match ext.as_deref() {
            Some("aab") => Ok(Self::Bundle),
            Some("apk") => Ok(Self::Apk),
            _ => Err(ToolError::new(
                "the file must be an Android App Bundle (.aab) or an APK (.apk)",
            )),
        }
    }

    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Bundle => "bundle",
            Self::Apk => "apk",
        }
    }

    /// Тип содержимого загрузки.
    pub(crate) fn content_type(self) -> &'static str {
        match self {
            Self::Bundle => play_console_api::executor::upload::OCTET_STREAM,
            Self::Apk => "application/vnd.android.package-archive",
        }
    }
}

/// `versionCode` из ответа загрузки сборки (`Bundle` или `Apk`): число или строка.
pub(crate) fn version_code(response: &Value) -> Option<i64> {
    match response.get("versionCode") {
        Some(Value::Number(number)) => number.as_i64(),
        Some(Value::String(text)) => text.parse().ok(),
        _ => None,
    }
}

/// SHA-256, который вернул Google: `sha256` у `Bundle` и артефакта внутреннего доступа,
/// `binary.sha256` у `Apk`.
pub(crate) fn google_sha256(response: &Value) -> Option<&str> {
    response
        .get("sha256")
        .or_else(|| {
            response
                .get("binary")
                .and_then(|binary| binary.get("sha256"))
        })
        .and_then(Value::as_str)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn upload_operations_exist() {
        for id in [
            "androidpublisher.edits.bundles.upload",
            "androidpublisher.edits.apks.upload",
            "androidpublisher.edits.deobfuscationfiles.upload",
            "androidpublisher.edits.images.upload",
            "androidpublisher.internalappsharingartifacts.uploadbundle",
            "androidpublisher.internalappsharingartifacts.uploadapk",
        ] {
            let op = upload_operation(id).unwrap();
            assert!(op.media_upload.unwrap().resumable_path.is_some(), "{id}");
        }
        assert!(upload_operation("androidpublisher.edits.insert").is_err());
    }

    #[test]
    fn artifacts_and_response_fields() {
        assert_eq!(
            Artifact::from_path(Path::new("a/app.AAB")).unwrap(),
            Artifact::Bundle
        );
        assert_eq!(
            Artifact::from_path(Path::new("app.apk")).unwrap(),
            Artifact::Apk
        );
        assert!(Artifact::from_path(Path::new("app.zip")).is_err());
        assert_eq!(version_code(&json!({"versionCode": 12})), Some(12));
        assert_eq!(version_code(&json!({"versionCode": "13"})), Some(13));
        assert_eq!(
            google_sha256(&json!({"binary": {"sha256": "ab"}})),
            Some("ab")
        );
    }
}
