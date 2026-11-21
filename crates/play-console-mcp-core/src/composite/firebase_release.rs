//! `firebase_release_upload`: тестовая сборка в Firebase App Distribution одним вызовом.
//!
//! Шаги (как в Firebase CLI `appdistribution:distribute`):
//!
//! 1. Для `.aab` — `projects.apps.getAabInfo`: AAB принимается, только если приложение
//!    Firebase связано с Google Play (`integrationState`); иначе ошибка с объяснением до
//!    загрузки.
//! 2. Загрузка `media.upload` протоколом raw (`X-Goog-Upload-Protocol: raw`, файл потоком,
//!    имя в `X-Goog-Upload-File-Name`, [`UploadProtocol::Raw`]). Ответ — длительная
//!    операция (`Operation`): Firebase обрабатывает сборку асинхронно.
//! 3. Опрос `projects.apps.releases.operations.get`, пока операция не завершится или не
//!    выйдет время (`wait_seconds`). Результат — `UploadReleaseResponse`: `result`
//!    (`RELEASE_CREATED`, `RELEASE_UPDATED`, `RELEASE_UNMODIFIED`) и `release`.
//! 4. Заметки к релизу — `projects.apps.releases.patch` с `updateMask=release_notes.text`.
//! 5. Рассылка тестировщикам и группам — `projects.apps.releases.distribute`. Она шлёт
//!    письма живым людям (приглашения новым тестировщикам, письмо о новом релизе остальным),
//!    поэтому выполняется только на сервере уровня `destructive`; ниже инструмент загружает
//!    сборку и задаёт заметки, а в ответе честно пишет, что рассылки не было и что для неё
//!    нужно.
//!
//! Файл — только через политику файлов сервера. Адреса сессии у протокола raw нет;
//! подписанная ссылка на сборку (`binaryDownloadUri`) из ответа убирается.

use std::time::Duration;

use play_console_api::AccessLevel;
use play_console_api::executor::upload::{OCTET_STREAM, UploadProtocol, UploadRequest};
use play_console_api::executor::{ApiError, FIREBASE_APP_DISTRIBUTION, ResponseBody};
use play_console_api::spec;
use serde_json::{Map, Value, json};

use super::media::{self, Artifact, read_path, required_str, upload_summary};
use super::{CompositeTool, Context, ToolError, ToolFuture, endpoint};

const UPLOAD: &str = "firebaseappdistribution.media.upload";
const GET_OPERATION: &str = "firebaseappdistribution.projects.apps.releases.operations.get";
const PATCH_RELEASE: &str = "firebaseappdistribution.projects.apps.releases.patch";
const DISTRIBUTE: &str = "firebaseappdistribution.projects.apps.releases.distribute";
const AAB_INFO: &str = "firebaseappdistribution.projects.apps.getAabInfo";

/// Сколько ждать обработки сборки по умолчанию, секунд (как Firebase CLI).
const DEFAULT_WAIT_SECS: u64 = 300;
/// Наибольшее ожидание, секунд.
const MAX_WAIT_SECS: u64 = 1800;
/// Сколько вместе тестировщиков и групп принимает одна рассылка.
const MAX_RECIPIENTS: usize = 999;

/// Пауза между опросами операции загрузки.
#[cfg(not(test))]
const POLL_INTERVAL: Duration = Duration::from_secs(5);
#[cfg(test)]
const POLL_INTERVAL: Duration = Duration::from_millis(20);

/// Состояния связи с Google Play, при которых Firebase принимает AAB (или не может сказать).
const AAB_ACCEPTED: &[&str] = &[
    "INTEGRATED",
    "AAB_STATE_UNAVAILABLE",
    "AAB_INTEGRATION_STATE_UNSPECIFIED",
];

/// Инструменты модуля.
pub fn tools() -> Vec<CompositeTool> {
    vec![CompositeTool {
        name: "firebase_release_upload",
        toolset: "firebase-distribution",
        access: AccessLevel::Write,
        description: concat!(
            "Upload an Android test build (.apk or .aab) to Firebase App Distribution in one ",
            "call, without the Firebase CLI or Gradle plugins: the tool streams the file to ",
            "Firebase, waits until Firebase has processed it (up to `wait_seconds`), sets the ",
            "release notes and distributes the release to the given testers and groups. This ",
            "is Firebase, not Google Play: nothing is published on Google Play. `app` is the ",
            "Firebase app id (1:<project number>:android:<hash>, Firebase console > Project ",
            "settings > Your apps) or its resource name projects/<project number>/apps/<app ",
            "id>. An .aab needs the Firebase app to be linked to the app in Google Play; the ",
            "tool checks this first. Distribution emails real people (invitations to new ",
            "testers, a new release email to the others), so it runs only on a server with ",
            "destructive access and only for the testers and groups the user named; on ",
            "other servers the tool uploads the build, sets the notes and reports that the ",
            "release was not distributed. Returns the upload result (RELEASE_CREATED, ",
            "RELEASE_UPDATED or RELEASE_UNMODIFIED for a binary uploaded before), the release ",
            "(name, versions, testingUri, firebaseConsoleUri), the SHA-256 of the file and ",
            "what was distributed. The signed binary download link is not returned."
        ),
        input_schema,
        uses_local_files: true,
        run,
    }]
}

fn input_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "app": {
                "type": "string",
                "description": "Firebase app: the app id like `1:1234567890:android:0a1b2c3d4e5f67890` \
                    or the resource name `projects/1234567890/apps/1:1234567890:android:0a1b2c3d4e5f67890`."
            },
            "file": {
                "type": "string",
                "description": "Path of the local .apk or .aab (inside the allowed directories)."
            },
            "release_notes": {
                "type": "string",
                "description": "Release notes that testers see in the invitation and in the \
                    App Tester app."
            },
            "testers": {
                "type": "array",
                "items": {"type": "string"},
                "description": "Email addresses of testers to distribute the release to; new \
                    testers get an invitation email. Needs destructive access. Pass only \
                    addresses the user gave."
            },
            "groups": {
                "type": "array",
                "items": {"type": "string"},
                "description": "Aliases of tester groups to distribute the release to (see \
                    list_firebase_groups). Needs destructive access."
            },
            "wait_seconds": {
                "type": "integer",
                "minimum": 1,
                "maximum": MAX_WAIT_SECS,
                "description": "How long to wait for Firebase to process the upload, seconds \
                    (default 300)."
            }
        },
        "required": ["app", "file"],
        "additionalProperties": false
    })
}

fn run(ctx: &Context, args: Value) -> ToolFuture<'_> {
    Box::pin(upload_release(ctx, args))
}

/// Проверенные аргументы.
struct Plan {
    /// Ресурс приложения: `projects/<номер>/apps/<id>`.
    app: String,
    file: std::path::PathBuf,
    artifact: Artifact,
    notes: Option<String>,
    testers: Vec<String>,
    groups: Vec<String>,
    wait: Duration,
}

fn plan(ctx: &Context, args: &Value) -> Result<Plan, ToolError> {
    let app = app_name(required_str(args, "app")?)?;
    let file = read_path(ctx, "file", required_str(args, "file")?)?;
    let artifact = Artifact::from_path(&file)?;
    let notes = match args.get("release_notes") {
        None | Some(Value::Null) => None,
        Some(Value::String(text)) if text.trim().is_empty() => None,
        Some(Value::String(text)) => Some(text.clone()),
        Some(_) => return Err(ToolError::new("`release_notes` must be a string")),
    };
    let testers = string_list(args, "testers")?;
    for email in &testers {
        let valid = email
            .split_once('@')
            .is_some_and(|(user, domain)| !user.is_empty() && domain.contains('.'));
        if !valid {
            return Err(ToolError::new(format!(
                "`testers`: `{email}` is not an email address"
            )));
        }
    }
    let groups = string_list(args, "groups")?;
    for alias in &groups {
        if alias.contains('/') {
            return Err(ToolError::new(format!(
                "`groups`: pass the group alias (the last part of the group name), not `{alias}`"
            )));
        }
    }
    if testers.len() + groups.len() > MAX_RECIPIENTS {
        return Err(ToolError::new(format!(
            "Firebase distributes a release to at most {MAX_RECIPIENTS} testers and groups in \
             one call"
        )));
    }
    let wait = match args.get("wait_seconds") {
        None | Some(Value::Null) => DEFAULT_WAIT_SECS,
        Some(value) => value
            .as_u64()
            .filter(|secs| (1..=MAX_WAIT_SECS).contains(secs))
            .ok_or_else(|| {
                ToolError::new(format!(
                    "`wait_seconds` must be an integer from 1 to {MAX_WAIT_SECS}"
                ))
            })?,
    };
    Ok(Plan {
        app,
        file,
        artifact,
        notes,
        testers,
        groups,
        wait: Duration::from_secs(wait),
    })
}

/// Ресурс приложения Firebase из id приложения (`1:<номер проекта>:android:<hash>`, номер
/// проекта в нём второй) или из готового имени `projects/<номер>/apps/<id>`.
fn app_name(value: &str) -> Result<String, ToolError> {
    let invalid = || {
        ToolError::new(format!(
            "invalid `app` `{value}`: pass the Firebase app id like \
             1:1234567890:android:0a1b2c3d4e5f67890 or projects/1234567890/apps/<app id>"
        ))
    };
    let valid_id = |id: &str| {
        let parts: Vec<&str> = id.split(':').collect();
        parts.len() == 4
            && parts[..2]
                .iter()
                .all(|p| !p.is_empty() && p.chars().all(|c| c.is_ascii_digit()))
            && parts[2] == "android"
            && !parts[3].is_empty()
            && parts[3].chars().all(|c| c.is_ascii_alphanumeric())
    };
    let segments: Vec<&str> = value.split('/').collect();
    match segments.as_slice() {
        ["projects", project, "apps", id]
            if !project.is_empty()
                && project.chars().all(|c| c.is_ascii_digit())
                && valid_id(id) =>
        {
            Ok(value.to_owned())
        }
        [id] if valid_id(id) => {
            let project = id.split(':').nth(1).ok_or_else(invalid)?;
            Ok(format!("projects/{project}/apps/{id}"))
        }
        _ => Err(invalid()),
    }
}

/// Необязательный список строк; пустые строки отбрасываются, повторы — тоже.
fn string_list(args: &Value, name: &str) -> Result<Vec<String>, ToolError> {
    let items = match args.get(name) {
        None | Some(Value::Null) => return Ok(Vec::new()),
        Some(Value::Array(items)) => items,
        Some(_) => {
            return Err(ToolError::new(format!(
                "`{name}` must be an array of strings"
            )));
        }
    };
    let mut out: Vec<String> = Vec::new();
    for item in items {
        let text = item
            .as_str()
            .ok_or_else(|| ToolError::new(format!("`{name}` must be an array of strings")))?
            .trim();
        if !text.is_empty() && !out.iter().any(|known| known == text) {
            out.push(text.to_owned());
        }
    }
    Ok(out)
}

async fn upload_release(ctx: &Context, args: Value) -> Result<Value, ToolError> {
    let plan = plan(ctx, &args)?;
    if plan.artifact == Artifact::Bundle {
        check_aab_link(ctx, &plan.app).await?;
    }

    let outcome = upload(ctx, &plan).await.map_err(|err| {
        hinted(
            format!(
                "uploading the {} to Firebase failed",
                plan.artifact.as_str()
            ),
            err,
        )
    })?;
    let operation = match &outcome.response.body {
        ResponseBody::Json(value) => value.clone(),
        _ => json!({}),
    };
    let finished = wait_operation(ctx, operation, plan.wait).await?;
    let response = finished.get("response").cloned().unwrap_or_default();
    let result = response
        .get("result")
        .and_then(Value::as_str)
        .unwrap_or("UPLOAD_RELEASE_RESULT_UNSPECIFIED")
        .to_owned();
    let mut release = response.get("release").cloned().unwrap_or_default();
    let release_name = release
        .get("name")
        .and_then(Value::as_str)
        .map(str::to_owned)
        .ok_or_else(|| {
            ToolError::new(
                "Firebase finished processing the upload but did not return the release; find \
                 it with list_firebase_releases",
            )
        })?;

    let mut output = Map::new();
    output.insert("app".into(), json!(plan.app));
    output.insert("artifact".into(), json!(plan.artifact.as_str()));
    output.insert("upload".into(), upload_summary(&outcome));
    output.insert("result".into(), json!(result));

    if let Some(notes) = &plan.notes {
        let request = endpoint(PATCH_RELEASE)?
            .request(&[("name", release_name.as_str())])?
            .with_query("updateMask", "release_notes.text")
            .with_json(json!({"name": release_name, "releaseNotes": {"text": notes}}));
        let response = ctx.api.execute(request).await.map_err(|err| {
            hinted(
                format!(
                    "the release {release_name} was uploaded ({result}), but setting its release \
                     notes failed; retry with patch_firebase_release (updateMask \
                     release_notes.text)"
                ),
                err,
            )
        })?;
        if let ResponseBody::Json(updated) = response.body {
            release = updated;
        }
        output.insert("release_notes".into(), json!("set"));
    }

    if !plan.testers.is_empty() || !plan.groups.is_empty() {
        let recipients = json!({"testers": plan.testers, "groups": plan.groups});
        let distribution = if ctx.access.allows(AccessLevel::Destructive) {
            let mut body = Map::new();
            if !plan.testers.is_empty() {
                body.insert("testerEmails".into(), json!(plan.testers));
            }
            if !plan.groups.is_empty() {
                body.insert("groupAliases".into(), json!(plan.groups));
            }
            let request = endpoint(DISTRIBUTE)?
                .request(&[("name", release_name.as_str())])?
                .with_json(Value::Object(body));
            ctx.api.execute(request).await.map_err(|err| {
                hinted(
                    format!(
                        "the release {release_name} was uploaded ({result}){}, but distributing \
                         it failed; nobody was notified. Fix the testers or groups and retry \
                         with distribute_firebase_release",
                        if plan.notes.is_some() {
                            " and its release notes were set"
                        } else {
                            ""
                        }
                    ),
                    err,
                )
            })?;
            json!({"distributed": true, "to": recipients})
        } else {
            json!({
                "distributed": false,
                "to": recipients,
                "reason": "Distributing a release emails the testers, which needs a server \
                    with destructive access. The release was uploaded but nobody was notified. \
                    Ask the user to allow `destructive` access for the server's profile \
                    (`play-console-mcp ui`) and restart the MCP client, then call \
                    distribute_firebase_release with this release name, or to distribute it \
                    in the Firebase console."
            })
        };
        output.insert("distribution".into(), distribution);
    }

    if let Value::Object(release) = &mut release {
        // Подписанная ссылка на сборку (живёт час) агенту не нужна: файл у пользователя.
        release.remove("binaryDownloadUri");
    }
    output.insert("release".into(), release);
    let next = if output.contains_key("distribution") {
        "Testers open the release from the email or with the App Tester app (testingUri). \
         Check invitations and installs with get_firebase_release."
    } else {
        "The release is not distributed yet: distribute it with distribute_firebase_release \
         (testers and groups the user names; needs destructive access) or in the Firebase \
         console."
    };
    output.insert("next_step".into(), json!(next));
    Ok(Value::Object(output))
}

/// Загрузка файла протоколом raw на путь `media.upload` (метод исключён из инструментов,
/// его описание загрузки — в таблице исключённых).
async fn upload(
    ctx: &Context,
    plan: &Plan,
) -> Result<play_console_api::executor::upload::UploadOutcome, ApiError> {
    let def = spec::find_excluded(UPLOAD)
        .and_then(|op| op.media_upload)
        .ok_or_else(|| {
            ApiError::InvalidRequest(format!(
                "internal error: the upload operation `{UPLOAD}` is missing from the server's \
                 API description"
            ))
        })?;
    let request = UploadRequest::new(
        FIREBASE_APP_DISTRIBUTION,
        &def,
        |name| (name == "app").then(|| plan.app.clone()),
        &plan.file,
        OCTET_STREAM,
    )?;
    let mut options = media::upload_options();
    options.protocol = UploadProtocol::Raw;
    ctx.api.upload(request, &options).await
}

/// AAB принимается, только если приложение Firebase связано с приложением в Google Play.
async fn check_aab_link(ctx: &Context, app: &str) -> Result<(), ToolError> {
    let name = format!("{app}/aabInfo");
    let request = endpoint(AAB_INFO)?.request(&[("name", name.as_str())])?;
    let response = ctx.api.execute(request).await.map_err(|err| {
        hinted(
            "checking whether the Firebase app accepts app bundles failed".to_owned(),
            err,
        )
    })?;
    let state = match &response.body {
        ResponseBody::Json(value) => value
            .get("integrationState")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned(),
        _ => String::new(),
    };
    if state.is_empty() || AAB_ACCEPTED.contains(&state.as_str()) {
        return Ok(());
    }
    let reason = match state.as_str() {
        "PLAY_ACCOUNT_NOT_LINKED" => {
            "the Firebase project is not linked to a Google Play developer account (Firebase \
             console > Project settings > Integrations > Google Play)"
        }
        "NO_APP_WITH_GIVEN_BUNDLE_ID_IN_PLAY_ACCOUNT" => {
            "the linked Google Play developer account has no app with this package name"
        }
        "APP_NOT_PUBLISHED" => {
            "the app is not published on Google Play yet: upload a first build to any track in \
             Play Console"
        }
        "PLAY_IAS_TERMS_NOT_ACCEPTED" => {
            "the internal app sharing terms are not accepted in Play Console (Setup > Internal \
             app sharing)"
        }
        _ => "the Firebase app is not ready for app bundles",
    };
    Err(ToolError::new(format!(
        "Firebase App Distribution does not accept app bundles for {app} \
         (integrationState {state}): {reason}. Fix it, or upload an APK instead."
    )))
}

/// Опрашивает операцию загрузки, пока она не завершится или не выйдет время. Возвращает
/// завершённую операцию без ошибки.
async fn wait_operation(
    ctx: &Context,
    mut operation: Value,
    wait: Duration,
) -> Result<Value, ToolError> {
    let name = operation
        .get("name")
        .and_then(Value::as_str)
        .map(str::to_owned);
    let started = tokio::time::Instant::now();
    loop {
        if operation.get("done").and_then(Value::as_bool) == Some(true) {
            break;
        }
        let Some(name) = name.as_deref() else {
            return Err(ToolError::new(
                "Firebase accepted the upload but did not return its operation; find the \
                 release with list_firebase_releases",
            ));
        };
        if started.elapsed() >= wait {
            return Err(ToolError::new(format!(
                "Firebase is still processing the upload after {} s. The binary was uploaded: \
                 check the operation {name} with get_firebase_release_operation (when done, its \
                 response has the release), then set release notes with \
                 patch_firebase_release and distribute with distribute_firebase_release.",
                wait.as_secs()
            )));
        }
        tokio::time::sleep(POLL_INTERVAL.min(wait.saturating_sub(started.elapsed()))).await;
        let request = endpoint(GET_OPERATION)?.request(&[("name", name)])?;
        let response = ctx.api.execute(request).await.map_err(|err| {
            hinted(
                format!(
                    "the binary was uploaded, but checking the upload operation {name} failed; \
                     retry with get_firebase_release_operation"
                ),
                err,
            )
        })?;
        operation = match response.body {
            ResponseBody::Json(value) => value,
            _ => json!({}),
        };
    }
    if let Some(error) = operation.get("error") {
        let message = error
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("no details");
        let code = error
            .get("code")
            .and_then(Value::as_i64)
            .unwrap_or_default();
        return Err(ToolError::new(crate::redact::redact_message(&format!(
            "Firebase could not process the upload (code {code}): {message}"
        ))));
    }
    Ok(operation)
}

/// Ошибка шага с текстом исполнителя и подсказкой для Firebase.
fn hinted(stage: String, err: ApiError) -> ToolError {
    let hint = match err.status() {
        Some(403) if !err.http().is_some_and(|h| h.has_reason("SERVICE_DISABLED")) => {
            "\n\nFirebase App Distribution needs the Firebase App Distribution Admin role for \
             the account of this server in the Firebase project (Google Cloud console > IAM), \
             and access tokens with the cloud-platform scope."
        }
        Some(404) => {
            "\n\nCheck the app id: it must be the Firebase app id of an Android app in this \
             Firebase project (Firebase console > Project settings > Your apps)."
        }
        _ => "",
    };
    let message = ToolError::from(err).message;
    ToolError::new(format!("{stage}: {message}{hint}"))
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use serde_json::json;
    use wiremock::matchers::{body_json, header, method, path, query_param};
    use wiremock::{Mock, MockServer, Request, ResponseTemplate};

    use super::*;
    use crate::composite::testing::{self, DirFiles};

    const APP_ID: &str = "1:1234567890:android:0a1b2c3d4e5f6789";
    const APP: &str = "/v1/projects/1234567890/apps/1%3A1234567890%3Aandroid%3A0a1b2c3d4e5f6789";
    const OPERATION: &str =
        "projects/1234567890/apps/1:1234567890:android:0a1b2c3d4e5f6789/releases/-/operations/op1";
    const RELEASE: &str =
        "projects/1234567890/apps/1:1234567890:android:0a1b2c3d4e5f6789/releases/r1";
    const RELEASE_PATH: &str =
        "/v1/projects/1234567890/apps/1%3A1234567890%3Aandroid%3A0a1b2c3d4e5f6789/releases/r1";
    const OPERATION_PATH: &str = "/v1/projects/1234567890/apps/1%3A1234567890%3Aandroid%3A0a1b2c3d4e5f6789/releases/-/operations/op1";

    struct Env {
        server: MockServer,
        dir: tempfile::TempDir,
    }

    impl Env {
        async fn new() -> Self {
            Self {
                server: MockServer::start().await,
                dir: tempfile::tempdir().unwrap(),
            }
        }

        fn ctx(&self, access: AccessLevel) -> Context {
            let files = Arc::new(DirFiles::new(self.dir.path()));
            testing::context(&self.server.uri(), access, files).unwrap()
        }

        fn file(&self, name: &str, len: usize) -> Vec<u8> {
            let data: Vec<u8> = (0..len).map(|i| (i % 251) as u8).collect();
            std::fs::write(self.dir.path().join(name), &data).unwrap();
            data
        }
    }

    fn release() -> Value {
        json!({
            "name": RELEASE,
            "displayVersion": "1.2.3",
            "buildVersion": "42",
            "testingUri": "https://appdistribution.firebase.google.com/testerapps/x/releases/r1",
            "binaryDownloadUri": "https://firebaseappdistribution.example/b/r1?token=opaque",
            "firebaseConsoleUri": "https://console.firebase.google.com/project/p/appdistribution"
        })
    }

    async fn mount_upload(env: &Env, data: Vec<u8>, file_name: &str) {
        Mock::given(method("POST"))
            .and(path(format!("/upload{APP}/releases:upload")))
            .and(header("x-goog-upload-protocol", "raw"))
            .and(header("x-goog-upload-file-name", file_name))
            .and(header("authorization", "Bearer test-access-token"))
            .and(move |request: &Request| {
                request.body == data && !request.url.query().unwrap_or("").contains("uploadType")
            })
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"name": OPERATION})))
            .expect(1)
            .mount(&env.server)
            .await;
    }

    async fn mount_operation(env: &Env, pending: u64) {
        if pending > 0 {
            Mock::given(method("GET"))
                .and(path(OPERATION_PATH))
                .respond_with(ResponseTemplate::new(200).set_body_json(json!({"name": OPERATION})))
                .up_to_n_times(pending)
                .expect(pending)
                .mount(&env.server)
                .await;
        }
        Mock::given(method("GET"))
            .and(path(OPERATION_PATH))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "name": OPERATION,
                "done": true,
                "response": {
                    "@type": "type.googleapis.com/google.firebase.appdistro.v1.UploadReleaseResponse",
                    "result": "RELEASE_CREATED",
                    "release": release()
                }
            })))
            .expect(1)
            .mount(&env.server)
            .await;
    }

    #[test]
    fn app_names() {
        assert_eq!(
            app_name(APP_ID).unwrap(),
            "projects/1234567890/apps/1:1234567890:android:0a1b2c3d4e5f6789"
        );
        let full = "projects/1234567890/apps/1:1234567890:android:0a1b2c3d4e5f6789";
        assert_eq!(app_name(full).unwrap(), full);
        for bad in [
            "com.example.app",
            "1:123:ios:abc",
            "projects/p/apps/1:1:android:a",
            "projects/1/apps/1:1:android:a/releases/r",
            "1:12a:android:abc",
            "1:123:android:",
            "projects/1/apps/../x",
        ] {
            assert!(app_name(bad).is_err(), "{bad}");
        }
        assert_eq!(
            string_list(&json!({"t": [" a ", "", "a", "b"]}), "t").unwrap(),
            ["a", "b"]
        );
        assert!(string_list(&json!({"t": "a"}), "t").is_err());
    }

    #[tokio::test]
    async fn uploads_waits_sets_notes_and_distributes() {
        let env = Env::new().await;
        let data = env.file("app release.apk", 4096);
        mount_upload(&env, data, "app%20release.apk").await;
        mount_operation(&env, 2).await;
        let mut patched = release();
        patched["releaseNotes"] = json!({"text": "Fixes"});
        Mock::given(method("PATCH"))
            .and(path(RELEASE_PATH))
            .and(query_param("updateMask", "release_notes.text"))
            .and(body_json(
                json!({"name": RELEASE, "releaseNotes": {"text": "Fixes"}}),
            ))
            .respond_with(ResponseTemplate::new(200).set_body_json(patched))
            .expect(1)
            .mount(&env.server)
            .await;
        Mock::given(method("POST"))
            .and(path(format!("{RELEASE_PATH}:distribute")))
            .and(body_json(json!({
                "testerEmails": ["qa@example.com"],
                "groupAliases": ["qa-team"]
            })))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({})))
            .expect(1)
            .mount(&env.server)
            .await;

        let ctx = env.ctx(AccessLevel::Destructive);
        let out = upload_release(
            &ctx,
            json!({
                "app": APP_ID,
                "file": "app release.apk",
                "release_notes": "Fixes",
                "testers": ["qa@example.com", "qa@example.com"],
                "groups": ["qa-team"]
            }),
        )
        .await
        .unwrap();
        assert_eq!(out["result"], "RELEASE_CREATED");
        assert_eq!(out["artifact"], "apk");
        assert_eq!(out["upload"]["protocol"], "raw");
        assert_eq!(out["upload"]["bytes"], 4096);
        assert_eq!(out["release_notes"], "set");
        assert_eq!(out["distribution"]["distributed"], true);
        assert_eq!(out["release"]["releaseNotes"]["text"], "Fixes");
        assert_eq!(out["release"]["buildVersion"], "42");
        assert!(out["release"].get("binaryDownloadUri").is_none());
        assert!(!out.to_string().contains("token=opaque"));
    }

    #[tokio::test]
    async fn without_destructive_access_the_release_is_not_distributed() {
        let env = Env::new().await;
        let data = env.file("app.apk", 1000);
        mount_upload(&env, data, "app.apk").await;
        mount_operation(&env, 0).await;
        Mock::given(method("POST"))
            .and(path(format!("{RELEASE_PATH}:distribute")))
            .respond_with(ResponseTemplate::new(200))
            .expect(0)
            .mount(&env.server)
            .await;

        let ctx = env.ctx(AccessLevel::Write);
        let out = upload_release(
            &ctx,
            json!({
                "app": "projects/1234567890/apps/1:1234567890:android:0a1b2c3d4e5f6789",
                "file": "app.apk",
                "groups": ["qa-team"]
            }),
        )
        .await
        .unwrap();
        assert_eq!(out["distribution"]["distributed"], false);
        assert_eq!(out["distribution"]["to"]["groups"][0], "qa-team");
        let reason = out["distribution"]["reason"].as_str().unwrap();
        assert!(reason.contains("destructive access"), "{reason}");
        assert!(out.get("release_notes").is_none());
    }

    #[tokio::test]
    async fn app_bundles_need_a_play_link() {
        let env = Env::new().await;
        env.file("app.aab", 100);
        Mock::given(method("GET"))
            .and(path(format!("{APP}/aabInfo")))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "name": "x/aabInfo",
                "integrationState": "PLAY_ACCOUNT_NOT_LINKED"
            })))
            .expect(1)
            .mount(&env.server)
            .await;
        Mock::given(method("POST"))
            .and(path(format!("/upload{APP}/releases:upload")))
            .respond_with(ResponseTemplate::new(200))
            .expect(0)
            .mount(&env.server)
            .await;
        let ctx = env.ctx(AccessLevel::Write);
        let err = upload_release(&ctx, json!({"app": APP_ID, "file": "app.aab"}))
            .await
            .unwrap_err();
        assert!(err.message().contains("PLAY_ACCOUNT_NOT_LINKED"), "{err}");
        assert!(err.message().contains("Integrations"), "{err}");
    }

    #[tokio::test]
    async fn linked_app_bundles_are_uploaded() {
        let env = Env::new().await;
        let data = env.file("app.aab", 300);
        Mock::given(method("GET"))
            .and(path(format!("{APP}/aabInfo")))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(json!({"integrationState": "INTEGRATED"})),
            )
            .expect(1)
            .mount(&env.server)
            .await;
        mount_upload(&env, data, "app.aab").await;
        mount_operation(&env, 0).await;
        let ctx = env.ctx(AccessLevel::Read);
        let out = upload_release(&ctx, json!({"app": APP_ID, "file": "app.aab"}))
            .await
            .unwrap();
        assert_eq!(out["artifact"], "bundle");
        assert!(out.get("distribution").is_none());
        assert!(
            out["next_step"]
                .as_str()
                .unwrap()
                .contains("distribute_firebase_release")
        );
    }

    #[tokio::test]
    async fn failed_and_slow_processing_are_reported() {
        let env = Env::new().await;
        let data = env.file("app.apk", 10);
        mount_upload(&env, data, "app.apk").await;
        Mock::given(method("GET"))
            .and(path(OPERATION_PATH))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "name": OPERATION,
                "done": true,
                "error": {"code": 3, "message": "The APK is not signed."}
            })))
            .expect(1)
            .mount(&env.server)
            .await;
        let ctx = env.ctx(AccessLevel::Write);
        let err = upload_release(&ctx, json!({"app": APP_ID, "file": "app.apk"}))
            .await
            .unwrap_err();
        assert!(err.message().contains("not signed"), "{err}");

        let env = Env::new().await;
        let data = env.file("app.apk", 10);
        mount_upload(&env, data, "app.apk").await;
        Mock::given(method("GET"))
            .and(path(OPERATION_PATH))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"name": OPERATION})))
            .mount(&env.server)
            .await;
        let ctx = env.ctx(AccessLevel::Write);
        let err = upload_release(
            &ctx,
            json!({"app": APP_ID, "file": "app.apk", "wait_seconds": 1}),
        )
        .await
        .unwrap_err();
        assert!(err.message().contains("still processing"), "{err}");
        assert!(err.message().contains(OPERATION), "{err}");
    }

    #[tokio::test]
    async fn permission_errors_have_a_firebase_hint() {
        let env = Env::new().await;
        env.file("app.apk", 10);
        Mock::given(method("POST"))
            .and(path(format!("/upload{APP}/releases:upload")))
            .respond_with(ResponseTemplate::new(403).set_body_json(json!({
                "error": {"code": 403, "message": "The caller does not have permission",
                          "status": "PERMISSION_DENIED"}
            })))
            .expect(1)
            .mount(&env.server)
            .await;
        let ctx = env.ctx(AccessLevel::Write);
        let err = upload_release(&ctx, json!({"app": APP_ID, "file": "app.apk"}))
            .await
            .unwrap_err();
        assert!(
            err.message().contains("Firebase App Distribution Admin"),
            "{err}"
        );
    }

    #[tokio::test]
    async fn arguments_are_checked_before_requests() {
        let env = Env::new().await;
        env.file("app.apk", 10);
        env.file("app.zip", 10);
        let ctx = env.ctx(AccessLevel::Destructive);
        for (args, text) in [
            (
                json!({"app": "com.example", "file": "app.apk"}),
                "invalid `app`",
            ),
            (json!({"app": APP_ID, "file": "app.zip"}), ".aab"),
            (json!({"app": APP_ID, "file": "missing.apk"}), "`file`"),
            (
                json!({"app": APP_ID, "file": "app.apk", "testers": ["nobody"]}),
                "not an email",
            ),
            (
                json!({"app": APP_ID, "file": "app.apk", "groups": ["projects/1/groups/a"]}),
                "group alias",
            ),
            (
                json!({"app": APP_ID, "file": "app.apk", "wait_seconds": 0}),
                "wait_seconds",
            ),
        ] {
            let err = upload_release(&ctx, args).await.unwrap_err();
            assert!(err.message().contains(text), "{text}: {err}");
        }
        assert!(env.server.received_requests().await.unwrap().is_empty());
    }
}
