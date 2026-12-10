//! Сквозные тесты HTTP-режима: настоящий HTTP-сервер на loopback, Google API и выпуск токенов
//! подменены `wiremock`, запросы MCP отправляются вручную через `reqwest`. Ключ сервисного
//! аккаунта сгенерирован в тесте и читается из файла с правами 0600, как секрет Docker.

use std::path::Path;

use mcp_kit::approval::testing::MemoryStore as Approvals;
use mcp_kit::{AccessLevel as Level, ProfileAccess};
use play_console_api::auth::MemoryStore;
use play_console_api::executor::{
    ANDROID_DEVELOPER_CONSOLE, FIREBASE_APP_DISTRIBUTION, ServiceHosts,
};
use play_console_api::oauth::{SCOPE_ANDROID_DEVELOPER_CONSOLE, SCOPES, StaticToken};
use play_console_api::user_oauth::UserFetcher;
use play_console_api::{CachedTokens, ServiceAccountFetcher};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use wiremock::matchers::{header, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

use super::*;
use crate::profiles::ProfileKind;
use crate::testing::{generated_key, generated_key_json, user_credential};

const PROTOCOL_VERSION: &str = "2025-06-18";
/// Токен Google, который выпускает подменённый `/token` по ключу сервера.
const SERVER_GOOGLE_TOKEN: &str = "ya29.http-server-token-0123456789";
/// Токен Google, который присылает клиент с `google_token = "client"`.
const CLIENT_GOOGLE_TOKEN: &str = "ya29.http-client-token-9876543210";
/// Токен сервера для Firebase App Distribution (отдельный источник с cloud-platform).
const SERVER_FIREBASE_TOKEN: &str = "ya29.http-firebase-token-0123456789";

/// Токены доступа клиентов: собираются из частей, длина — не меньше минимальной.
fn access_token(name: &str) -> String {
    format!("{name}-{}", "0123456789abcdef".repeat(3))
}

fn hash_hex(token: &str) -> String {
    Sha256::digest(token.as_bytes())
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// Запись `[[tokens]]` с дополнительными полями `extra`.
fn token(name: &str, extra: &str) -> String {
    format!(
        "\n[[tokens]]\nname = \"{name}\"\nsha256 = \"{}\"\n{extra}\n",
        hash_hex(&access_token(name))
    )
}

/// Токены тестового сервера.
fn tokens() -> String {
    [
        token("reader", ""),
        token(
            "writer",
            "access = \"write\"\ntoolsets = [\"apps\", \"releases\"]",
        ),
        token("own-google", "google_token = \"client\""),
    ]
    .concat()
}

/// Файл ключа с правами 0600 и поле `key_file` с его путём.
fn key_file(dir: &Path) -> String {
    use std::os::unix::fs::PermissionsExt;
    let path = dir.join("service-account.json");
    std::fs::write(&path, generated_key_json("test-project")).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
    format!("key_file = {path:?}\n")
}

fn parse(text: &str) -> HttpFile {
    HttpFile::parse(text, &HTTP_SPEC).unwrap()
}

/// Настройки без профилей и системного хранилища, как в контейнере.
fn load(text: &str) -> anyhow::Result<HttpSetup> {
    HttpSetup::load(parse(text), &MemoryStore::new(), None, None)
}

/// Текст ошибки запуска с такими настройками.
fn load_error(text: &str) -> String {
    format!("{:#}", load(text).err().unwrap())
}

struct TestServer {
    base: String,
    http: reqwest::Client,
    cancel: CancellationToken,
}

impl Drop for TestServer {
    fn drop(&mut self) {
        self.cancel.cancel();
    }
}

/// Сервер с доступом `write`, ключом из файла, токенами [`tokens`] и полями `extra`. Google
/// API и выпуск токенов — на `api`.
async fn start(api: &MockServer, extra: &str) -> TestServer {
    let dir = tempfile::tempdir().unwrap();
    let key = key_file(dir.path());
    let mut setup = load(&format!("access = \"write\"\n{key}{extra}\n{}", tokens())).unwrap();
    setup.base.config.services = ServiceHosts::all_at(&api.uri()).unwrap();
    setup.base.config.retry.max_retries = 0;
    let fetcher = ServiceAccountFetcher::new(generated_key("test-project"), SCOPES)
        .unwrap()
        .with_token_url(&format!("{}/token", api.uri()))
        .unwrap();
    setup.base.config.tokens = Some(Arc::new(CachedTokens::new(fetcher)));
    // У Firebase App Distribution свой источник токенов по ключу сервера.
    let firebase = setup
        .base
        .config
        .service_tokens
        .get_mut(FIREBASE_APP_DISTRIBUTION)
        .expect("источник токенов Firebase");
    *firebase = Arc::new(StaticToken::new(SERVER_FIREBASE_TOKEN));

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let mut options = setup.http.clone();
    options.allowed_hosts = allowed_hosts(addr, &[]);
    let clients = setup.clients().unwrap();
    let cancel = CancellationToken::new();
    let app = router(clients, &options, cancel.clone());
    let shutdown = cancel.clone();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app)
            .with_graceful_shutdown(async move { shutdown.cancelled_owned().await })
            .await;
    });
    TestServer {
        base: format!("http://{addr}"),
        http: reqwest::Client::new(),
        cancel,
    }
}

impl TestServer {
    fn post(&self, body: &Value) -> reqwest::RequestBuilder {
        self.http
            .post(format!("{}{MCP_PATH}", self.base))
            .header("accept", "application/json, text/event-stream")
            .header("content-type", "application/json")
            .header("mcp-protocol-version", PROTOCOL_VERSION)
            .body(body.to_string())
    }

    fn authed(&self, name: &str, body: &Value) -> reqwest::RequestBuilder {
        self.post(body)
            .header("authorization", format!("Bearer {}", access_token(name)))
    }

    async fn send(request: reqwest::RequestBuilder) -> (u16, String) {
        let response = request.send().await.unwrap();
        (response.status().as_u16(), response.text().await.unwrap())
    }

    async fn rpc(&self, name: &str, body: &Value) -> Value {
        let (status, body) = Self::send(self.authed(name, body)).await;
        assert_eq!(status, 200, "{body}");
        serde_json::from_str(&body).unwrap()
    }

    async fn tools(&self, name: &str) -> Vec<Value> {
        let message = self.rpc(name, &list_tools()).await;
        message["result"]["tools"].as_array().unwrap().clone()
    }
}

fn initialize() -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": {
            "protocolVersion": PROTOCOL_VERSION,
            "capabilities": {},
            "clientInfo": {"name": "test", "version": "1.0"}
        }
    })
}

fn list_tools() -> Value {
    json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list"})
}

fn call(name: &str, args: Value) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": 7,
        "method": "tools/call",
        "params": {"name": name, "arguments": args}
    })
}

fn names(tools: &[Value]) -> Vec<String> {
    tools
        .iter()
        .filter_map(|t| t["name"].as_str().map(str::to_owned))
        .collect()
}

/// Признаки ключа сервисного аккаунта: строка base64 из середины PEM и маркер PEM.
fn key_marks() -> Vec<String> {
    let json: Value = serde_json::from_str(&generated_key_json("test-project")).unwrap();
    let pem = json["private_key"].as_str().unwrap();
    let line = pem.lines().nth(2).unwrap().to_owned();
    assert!(line.len() >= 32);
    vec![line, ["PRIVATE", " KEY"].concat()]
}

fn assert_no_secrets(text: &str) {
    for mark in key_marks() {
        assert!(!text.contains(&mark), "key material in: {text}");
    }
    for name in ["reader", "writer", "own-google"] {
        assert!(
            !text.contains(&access_token(name)),
            "access token in: {text}"
        );
    }
    assert!(!text.contains(SERVER_GOOGLE_TOKEN), "{text}");
    assert!(!text.contains(CLIENT_GOOGLE_TOKEN), "{text}");
}

async fn mount_google(api: &MockServer, token: &str, token_requests: u64) {
    Mock::given(method("POST"))
        .and(path("/token"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "access_token": SERVER_GOOGLE_TOKEN,
            "expires_in": 3600,
            "token_type": "Bearer"
        })))
        .expect(token_requests)
        .mount(api)
        .await;
    Mock::given(method("GET"))
        .and(path("/v1beta1/apps:search"))
        .and(header("authorization", format!("Bearer {token}").as_str()))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "apps": [{"name": "apps/com.example.app", "packageName": "com.example.app"}]
        })))
        .expect(1)
        .mount(api)
        .await;
}

#[tokio::test]
async fn health_needs_no_token() {
    let api = MockServer::start().await;
    let server = start(&api, "").await;
    let response = server
        .http
        .get(format!("{}{HEALTH_PATH}", server.base))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status().as_u16(), 200);
    let body: Value = response.json().await.unwrap();
    assert_eq!(body["status"], "ok");
    assert_eq!(body["service"], "play-console-mcp");
    assert_eq!(body["mcp_endpoint"], MCP_PATH);
}

#[tokio::test]
async fn missing_malformed_or_foreign_token_is_401() {
    let api = MockServer::start().await;
    let server = start(&api, "").await;

    let response = server.post(&initialize()).send().await.unwrap();
    assert_eq!(response.status().as_u16(), 401);
    assert_eq!(
        response.headers()["www-authenticate"],
        "Bearer realm=\"play-console-mcp\""
    );
    let body = response.text().await.unwrap();
    assert!(
        body.contains("Authorization: Bearer <access token>"),
        "{body}"
    );

    let foreign = access_token("stranger");
    let short = "short-token";
    let cases = [
        (format!("Bearer {foreign}"), "invalid_token"),
        (format!("bearer {foreign}"), "invalid_token"),
        (format!("Bearer {short}"), "invalid_request"),
        (
            format!("Basic {}", access_token("reader")),
            "invalid_request",
        ),
        (access_token("reader"), "invalid_request"),
        ("Bearer".to_owned(), "invalid_request"),
    ];
    for (value, error) in cases {
        let response = server
            .post(&initialize())
            .header("authorization", value.as_str())
            .send()
            .await
            .unwrap();
        assert_eq!(response.status().as_u16(), 401, "{value}");
        let challenge = response.headers()["www-authenticate"].to_str().unwrap();
        assert!(challenge.contains(&format!("error=\"{error}\"")), "{value}");
        let body = response.text().await.unwrap();
        assert!(!body.contains(&foreign) && !body.contains(short), "{body}");
        assert_no_secrets(&body);
    }

    // Два заголовка Authorization — неоднозначно, отклоняется.
    let response = server
        .post(&initialize())
        .header(
            "authorization",
            format!("Bearer {}", access_token("reader")),
        )
        .header(
            "authorization",
            format!("Bearer {}", access_token("writer")),
        )
        .send()
        .await
        .unwrap();
    assert_eq!(response.status().as_u16(), 401);

    // До Google API и выпуска токенов ничего не дошло.
    assert!(api.received_requests().await.unwrap_or_default().is_empty());
}

#[tokio::test]
async fn foreign_host_and_origin_are_403_even_without_token() {
    let api = MockServer::start().await;
    let server = start(&api, "allowed_origins = [\"http://localhost:6274\"]").await;
    let (status, body) =
        TestServer::send(server.post(&initialize()).header("host", "evil.example")).await;
    assert_eq!(status, 403, "{body}");
    assert!(body.contains("`allowed_hosts`"), "{body}");
    let (status, body) = TestServer::send(
        server
            .authed("reader", &initialize())
            .header("origin", "http://evil.example"),
    )
    .await;
    assert_eq!(status, 403, "{body}");
    assert!(body.contains("`allowed_origins`"), "{body}");
    let (status, _) = TestServer::send(
        server
            .authed("reader", &initialize())
            .header("origin", "http://localhost:6274"),
    )
    .await;
    assert_eq!(status, 200);
}

#[tokio::test]
async fn reader_calls_google_with_the_server_key() {
    let api = MockServer::start().await;
    mount_google(&api, SERVER_GOOGLE_TOKEN, 1).await;
    let server = start(&api, "").await;

    let message = server.rpc("reader", &initialize()).await;
    let text = message.to_string();
    let instructions = message["result"]["instructions"].as_str().unwrap();
    assert!(
        instructions.contains("runs remotely over HTTP"),
        "{instructions}"
    );
    assert!(instructions.contains("server operator"), "{instructions}");
    assert!(!instructions.contains("auth login"), "{instructions}");
    assert!(
        instructions.contains("has no file directory"),
        "{instructions}"
    );
    assert_no_secrets(&text);

    let tools = server.tools("reader").await;
    let tool_names = names(&tools);
    assert!(
        tool_names.contains(&"search_apps".to_owned()),
        "{tool_names:?}"
    );
    assert!(tool_names.contains(&"release_status".to_owned()));
    // Только чтение, без файловых инструментов и аргументов.
    assert!(
        tools
            .iter()
            .all(|t| t["annotations"]["readOnlyHint"] == json!(true))
    );
    let listed = serde_json::to_string(&tools).unwrap();
    assert!(!listed.contains("\"save_to\""), "file arguments listed");
    assert!(!tool_names.contains(&"apk_download".to_owned()));
    // Динамических наборов в HTTP-режиме нет.
    assert!(!tool_names.contains(&"enable_toolset".to_owned()));

    let result = server.rpc("reader", &call("search_apps", json!({}))).await;
    let text = result.to_string();
    assert_eq!(result["result"]["isError"], json!(false), "{text}");
    assert!(text.contains("com.example.app"), "{text}");
    assert_no_secrets(&text);

    // Ключ ушёл в Google только как подписанный JWT: в запросе нет PEM.
    for request in api.received_requests().await.unwrap() {
        let body = String::from_utf8_lossy(&request.body).to_string();
        for mark in key_marks() {
            assert!(!body.contains(&mark), "{body}");
        }
        // Заголовок Authorization клиента к Google не уходит.
        let auth = request
            .headers
            .get("authorization")
            .map(|v| v.to_str().unwrap().to_owned())
            .unwrap_or_default();
        assert!(!auth.contains(&access_token("reader")), "{auth}");
    }
}

#[tokio::test]
async fn token_settings_choose_access_and_toolsets() {
    let api = MockServer::start().await;
    let server = start(&api, "").await;
    let reader = names(&server.tools("reader").await);
    let writer_tools = server.tools("writer").await;
    let writer = names(&writer_tools);
    assert!(
        writer_tools
            .iter()
            .any(|t| t["annotations"]["readOnlyHint"] == json!(false)),
        "{writer:?}"
    );
    // Наборы токена: apps и releases, без reviews и vitals по умолчанию.
    assert!(writer.contains(&"create_edit".to_owned()), "{writer:?}");
    assert!(reader.contains(&"list_reviews".to_owned()), "{reader:?}");
    assert!(!writer.contains(&"list_reviews".to_owned()), "{writer:?}");
    // Закоммитить edit (destructive) не может никто: доступ файла — write, и подсказка
    // называет файл настроек HTTP-режима, а не флаг.
    assert!(!writer.contains(&"commit_edit".to_owned()));
    let message = server
        .rpc("writer", &call("commit_edit", json!({})))
        .await
        .to_string();
    assert!(message.contains("HTTP config file"), "{message}");
    assert!(!message.contains("--allow"), "{message}");
}

#[tokio::test]
async fn client_google_token_is_used_for_one_request() {
    let api = MockServer::start().await;
    // Ключ сервера для этого клиента не используется: токен не выпускается.
    mount_google(&api, CLIENT_GOOGLE_TOKEN, 0).await;
    let server = start(&api, "").await;

    // Без своего токена Google — 400, с токеном у клиента ключа сервера — тоже 400.
    let (status, body) = TestServer::send(server.authed("own-google", &initialize())).await;
    assert_eq!(status, 400, "{body}");
    assert!(body.contains("missing_google_token"), "{body}");
    let (status, body) = TestServer::send(
        server
            .authed("reader", &initialize())
            .header("x-google-access-token", CLIENT_GOOGLE_TOKEN),
    )
    .await;
    assert_eq!(status, 400, "{body}");
    assert!(body.contains("unexpected_google_token"), "{body}");
    assert_no_secrets(&body);

    let message = server.rpc_with_google(&initialize()).await.to_string();
    assert!(
        message.contains("Google access token that the user's MCP client"),
        "{message}"
    );

    let result = server
        .rpc_with_google(&call("search_apps", json!({})))
        .await;
    let text = result.to_string();
    assert_eq!(result["result"]["isError"], json!(false), "{text}");
    assert!(text.contains("com.example.app"), "{text}");
    assert_no_secrets(&text);
}

#[tokio::test]
async fn firebase_tools_use_their_own_server_token_or_the_client_token() {
    let api = MockServer::start().await;
    for (project, token) in [("1", SERVER_FIREBASE_TOKEN), ("2", CLIENT_GOOGLE_TOKEN)] {
        Mock::given(method("GET"))
            .and(path(format!("/v1/projects/{project}/groups")))
            .and(header("authorization", format!("Bearer {token}").as_str()))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"groups": []})))
            .expect(1)
            .mount(&api)
            .await;
    }
    let server = start(&api, "toolsets = [\"apps\", \"firebase-distribution\"]").await;
    let result = server
        .rpc(
            "reader",
            &call("list_firebase_groups", json!({"parent": "projects/1"})),
        )
        .await;
    assert_eq!(result["result"]["isError"], json!(false), "{result}");
    // Токен клиента один на все API: Firebase тоже получает его, а не токен сервера.
    let result = server
        .rpc_with_google(&call(
            "list_firebase_groups",
            json!({"parent": "projects/2"}),
        ))
        .await;
    assert_eq!(result["result"]["isError"], json!(false), "{result}");
    assert_no_secrets(&result.to_string());
}

impl TestServer {
    async fn rpc_with_google(&self, body: &Value) -> Value {
        let (status, body) = Self::send(self.authed("own-google", body).header(
            "x-google-access-token",
            format!("Bearer {CLIENT_GOOGLE_TOKEN}"),
        ))
        .await;
        assert_eq!(status, 200, "{body}");
        serde_json::from_str(&body).unwrap()
    }
}

#[tokio::test]
async fn large_request_body_is_413() {
    let api = MockServer::start().await;
    let server = start(&api, "max_request_bytes = 1024").await;
    let big = call("search_apps", json!({"jq": "x".repeat(4096)}));
    let (status, _) = TestServer::send(server.authed("reader", &big)).await;
    assert_eq!(status, 413);
    assert!(api.received_requests().await.unwrap_or_default().is_empty());
}

#[tokio::test]
async fn allowed_path_enables_file_tools_on_the_server() {
    let api = MockServer::start().await;
    let files = tempfile::tempdir().unwrap();
    let server = start(&api, &format!("allow_path = [{:?}]", files.path())).await;
    let tools = server.tools("writer").await;
    let listed = serde_json::to_string(&tools).unwrap();
    assert!(listed.contains("\"save_to\""), "no file arguments");
    assert!(names(&tools).contains(&"bundle_upload".to_owned()));
    let message = server.rpc("writer", &initialize()).await;
    let instructions = message["result"]["instructions"].as_str().unwrap();
    assert!(
        instructions.contains("paths on the server"),
        "{instructions}"
    );
}

#[test]
fn settings_and_files_are_checked_at_start() {
    let dir = tempfile::tempdir().unwrap();
    let key = key_file(dir.path());
    let tokens = tokens();

    for (text, expected) in [
        ("access = \"write\"\n".to_owned(), "no access tokens"),
        // Токен с записью при сервере только на чтение — ошибка, а не понижение.
        (tokens.clone(), "token `writer` has access `write`"),
        (format!("profil = \"x\"\n{tokens}"), "unknown field"),
        (
            token("a", "google_token = \"both\""),
            "`google_token` must be one of: server, client",
        ),
        (
            token("reader", "toolsets = [\" \"]"),
            "token `reader`: `toolsets` is empty",
        ),
    ] {
        let err = HttpFile::parse(&text, &HTTP_SPEC).unwrap_err().to_string();
        assert!(err.contains(expected), "{text}: {err}");
    }

    let reader = token("reader", "");
    for (text, expected) in [
        // Профиль, а каталога профилей нет — подсказка про `key_file`.
        (reader.clone(), "`key_file`"),
        (format!("profile = \"a/b\"\n{key}{reader}"), "a/b"),
        (
            format!("{key}toolsets = [\"nope\"]\n{reader}"),
            "unknown toolset `nope`",
        ),
        (
            format!("{key}{}", token("reader", "toolsets = [\"nope\"]")),
            "token `reader`: unknown toolset `nope`",
        ),
        (
            format!("{key}allow_path = [\"/\"]\ntools_file = [\"/no/tools.toml\"]\n{reader}"),
            "/no/tools.toml",
        ),
    ] {
        let err = load_error(&text);
        assert!(err.contains(expected), "{text}: {err}");
    }

    // Ключ, открытый другим пользователям, — ошибка запуска.
    {
        use std::os::unix::fs::PermissionsExt;
        let path = dir.path().join("service-account.json");
        let chmod = |mode| {
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode)).unwrap();
        };
        chmod(0o644);
        let err = load_error(&format!("{key}{reader}"));
        assert!(err.contains("accessible by other users"), "{err}");
        chmod(0o600);
    }

    let setup = load(&format!(
        "access = \"write\"\ntoolsets = [\"apps\"]\n{key}{tokens}"
    ))
    .unwrap();
    assert_eq!(setup.listen.to_string(), DEFAULT_LISTEN);
    assert_eq!(setup.http.max_request_bytes, DEFAULT_MAX_REQUEST_BYTES);
    assert_eq!(setup.base.options.max_access, AccessLevel::Write);
    assert_eq!(setup.base.options.toolsets, Some(vec!["apps".to_owned()]));
    assert!(!setup.base.options.local_files);
    assert!(setup.base.files.is_disabled());
    assert!(setup.base.config.tokens.is_some());
    assert_eq!(setup.base.config.timeout, Duration::from_secs(60));
    assert_eq!(setup.base.config.max_response_bytes, 262_144);
    assert_eq!(setup.base.transfer_timeout, Duration::from_secs(300));
    assert!(
        setup
            .base
            .config
            .service_tokens
            .contains_key(FIREBASE_APP_DISTRIBUTION)
    );
    // В логах запуска — только имена токенов.
    let debug = format!("{:?}", setup.tokens);
    assert!(debug.contains("reader") && !debug.contains(&hash_hex(&access_token("reader"))));
    let clients = setup.clients().unwrap();
    let toolsets: Vec<_> = clients
        .servers
        .iter()
        .map(|client| client.server.options().toolsets.clone().unwrap().join(","))
        .collect();
    assert_eq!(toolsets, ["apps", "apps,releases", "apps"]);

    // Поля файла доходят до сервера.
    let setup = load(&format!(
        "listen = \"127.0.0.1:1234\"\nallowed_hosts = [\"mcp.example:443\"]\nprofile = \"team\"\n\
         timeout = 600\nmax_response_bytes = 1024\nmax_request_bytes = 2048\n{key}{reader}"
    ))
    .unwrap();
    assert_eq!(setup.listen.to_string(), "127.0.0.1:1234");
    assert!(
        setup
            .http
            .allowed_hosts
            .contains(&"mcp.example:443".to_owned())
    );
    assert_eq!(setup.http.max_request_bytes, 2048);
    assert_eq!(setup.base.options.profile.as_deref(), Some("team"));
    assert_eq!(setup.base.config.timeout, Duration::from_secs(600));
    assert_eq!(setup.base.config.max_response_bytes, 1024);
    assert_eq!(setup.base.transfer_timeout, Duration::from_secs(600));

    // Все токены со своим токеном Google: ключ сервера не нужен, а `key_file` — ошибка.
    let own = token("own", "google_token = \"client\"");
    let setup = load(&own).unwrap();
    assert!(setup.base.config.tokens.is_none());
    assert!(setup.base.config.service_tokens.is_empty());
    let err = load_error(&format!("{key}{own}"));
    assert!(err.contains("`key_file` is not used"), "{err}");
}

/// Профиль каждого типа с правами записи в каталоге `files` и его учётные данные.
fn profiles(dir: &Path) -> (ProfileRepo, MemoryStore, ProfileAccess) {
    let files = dir.join("files");
    std::fs::create_dir(&files).unwrap();
    let access = ProfileAccess::new(Level::Write, vec![files])
        .canonicalized()
        .unwrap();
    let repo = ProfileRepo::in_dir(dir.join("config"));
    let store = MemoryStore::new();
    for kind in [
        ProfileKind::ServiceAccount,
        ProfileKind::Gcloud,
        ProfileKind::Oauth,
    ] {
        let name = kind.name();
        let mut settings = ProfileSettings::default();
        match kind {
            ProfileKind::ServiceAccount => {
                store.set(name, &generated_key("test-project")).unwrap();
            }
            ProfileKind::Gcloud => {
                settings.kind = kind;
                settings.client_email =
                    Some("publisher@test-project.iam.gserviceaccount.com".into());
            }
            ProfileKind::Oauth => {
                let credential = user_credential(SCOPES);
                settings.remember_oauth(&credential);
                store.set_user(name, &credential).unwrap();
            }
        }
        // Настройки stdio в HTTP-режиме не действуют.
        settings.set_config(&mcp_kit::settings::ProfileConfig {
            access: access.clone(),
            toolsets: vec!["games".into()],
            dynamic_toolsets: true,
            tools_file: vec![dir.join("missing.toml")],
            limits: mcp_kit::settings::Limits {
                timeout: Some(7),
                max_response_bytes: Some(7),
                log_level: Some("trace".into()),
            },
        });
        repo.upsert(name, settings).unwrap();
    }
    (repo, store, access)
}

#[test]
fn access_is_limited_by_the_profile_of_the_credentials() {
    let dir = tempfile::tempdir().unwrap();
    let (repo, store, access) = profiles(dir.path());
    let levels = |setup: &HttpSetup| -> Vec<AccessLevel> {
        setup
            .variants
            .iter()
            .map(|variant| variant.access)
            .collect()
    };
    for kind in ["service-account", "gcloud", "oauth"] {
        // Токен клиента рядом с токенами сервера ограничение не снимает.
        let text = |level: &str| {
            format!(
                "access = \"{level}\"\nprofile = \"{kind}\"\nallow_path = [{:?}]\n{}",
                access.allow_path[0],
                tokens(),
            )
        };
        let load = |text: &str, approvals: &Approvals| {
            HttpSetup::load(parse(text), &store, Some(&repo), Some(approvals))
        };

        // Не одобрено: только чтение, без каталогов и с пониженными токенами.
        let approvals = Approvals::default();
        let setup = load(&text("write"), &approvals).unwrap();
        let warning = setup.warning.as_deref().unwrap();
        assert!(warning.contains(&format!("profile `{kind}`")), "{warning}");
        assert!(warning.contains("play-console-mcp ui"), "{warning}");
        assert_eq!(setup.base.options.max_access, AccessLevel::Read);
        assert!(!setup.base.options.local_files);
        assert!(setup.base.files.is_disabled());
        assert_eq!(levels(&setup), [AccessLevel::Read; 3]);
        for client in setup.clients().unwrap().servers {
            assert_eq!(client.server.options().max_access, AccessLevel::Read);
            assert!(!client.server.options().local_files);
        }

        // Одобрено другому профилю — то же самое.
        approvals.save("other", &access).unwrap();
        let setup = load(&text("write"), &approvals).unwrap();
        assert_eq!(setup.base.options.max_access, AccessLevel::Read);

        // Одобрено: права файла действуют, остальные настройки stdio — нет.
        approvals.save(kind, &access).unwrap();
        let setup = load(&text("write"), &approvals).unwrap();
        assert_eq!(setup.warning, None);
        assert_eq!(setup.base.options.max_access, AccessLevel::Write);
        assert_eq!(setup.base.files.roots(), access.allow_path);
        assert_eq!(
            levels(&setup),
            [AccessLevel::Read, AccessLevel::Write, AccessLevel::Read]
        );
        assert_eq!(setup.base.options.toolsets, None);
        assert!(!setup.base.options.dynamic_toolsets);
        assert!(setup.base.options.custom_tools.is_empty());
        assert_eq!(setup.base.config.timeout, Duration::from_secs(60));
        assert_eq!(setup.base.config.max_response_bytes, 262_144);

        // Больше, чем в профиле, — ошибка, даже если одобрено больше.
        let more = ProfileAccess::new(Level::Destructive, access.allow_path.clone());
        approvals.save(kind, &more).unwrap();
        let err = load(&text("destructive"), &approvals).err().unwrap();
        let err = format!("{err:#}");
        assert!(err.contains("asks for more than profile"), "{err}");
        let outside = format!(
            "access = \"write\"\nprofile = \"{kind}\"\nallow_path = [{:?}]\n{}",
            dir.path(),
            tokens(),
        );
        let err = load(&outside, &approvals).err().unwrap().to_string();
        assert!(err.contains("asks for more than profile"), "{err}");

        // Хранилище недоступно — только чтение.
        let broken = Approvals {
            broken: true,
            ..Approvals::default()
        };
        let setup = load(&text("write"), &broken).unwrap();
        assert!(setup.warning.is_some());
        assert_eq!(setup.base.options.max_access, AccessLevel::Read);
    }
}

#[test]
fn access_is_checked_before_the_key_is_read() {
    let dir = tempfile::tempdir().unwrap();
    let (repo, _, _) = profiles(dir.path());
    // В хранилище ключей пусто: первой всё равно приходит ошибка о правах.
    let text = format!(
        "access = \"destructive\"\nprofile = \"oauth\"\n{}",
        token("reader", "")
    );
    let load = |text: &str| {
        let approvals = Approvals::default();
        let keys = MemoryStore::new();
        let setup = HttpSetup::load(parse(text), &keys, Some(&repo), Some(&approvals));
        format!("{:#}", setup.err().unwrap())
    };
    let err = load(&text);
    assert!(err.contains("asks for more than profile"), "{err}");
    // Профиль без настроек (и профиль по умолчанию) — только чтение.
    let err = load(&format!("access = \"write\"\n{}", token("reader", "")));
    assert!(err.contains("profile `default`"), "{err}");
    let err = load(&token("reader", ""));
    assert!(err.contains("cannot load profile `default`"), "{err}");
}

#[test]
fn access_of_the_file_is_enough_without_credentials_of_a_profile() {
    let dir = tempfile::tempdir().unwrap();
    let (repo, _, _) = profiles(dir.path());
    let key = key_file(dir.path());
    // Учётные данные не из профиля: ни его прав, ни одобрения файлу не нужно.
    for text in [
        format!("{key}{}", tokens()),
        token("bot", "access = \"write\"\ngoogle_token = \"client\""),
    ] {
        let text = format!(
            "access = \"destructive\"\nallow_path = [{:?}]\n{text}",
            dir.path()
        );
        let approvals = Approvals {
            broken: true,
            ..Approvals::default()
        };
        let keys = MemoryStore::new();
        let setup = HttpSetup::load(parse(&text), &keys, Some(&repo), Some(&approvals)).unwrap();
        assert_eq!(setup.warning, None);
        assert_eq!(setup.base.options.max_access, AccessLevel::Destructive);
        assert!(setup.base.options.local_files);
        assert!(
            setup
                .variants
                .iter()
                .any(|variant| variant.access == AccessLevel::Write)
        );
    }
}

#[test]
fn custom_tools_come_only_from_the_file() {
    let dir = tempfile::tempdir().unwrap();
    let key = key_file(dir.path());
    let repo = ProfileRepo::in_dir(dir.path());
    // `tools.toml` пользователя не читается, даже сломанный.
    std::fs::write(dir.path().join("tools.toml"), "broken").unwrap();
    let mine = dir.path().join("my.toml");
    std::fs::write(&mine, crate::cli::tools::tests::SAMPLE).unwrap();
    let load =
        |text: &str| HttpSetup::load(parse(text), &MemoryStore::new(), Some(&repo), None).unwrap();
    let reader = token("reader", "");
    assert!(
        load(&format!("{key}{reader}"))
            .base
            .options
            .custom_tools
            .is_empty()
    );
    let setup = load(&format!("{key}tools_file = [{mine:?}]\n{reader}"));
    assert!(!setup.base.options.custom_tools.is_empty());
    setup.clients().unwrap();
}

#[test]
fn equal_tokens_share_settings() {
    let dir = tempfile::tempdir().unwrap();
    let text = [
        key_file(dir.path()),
        token("a", "toolsets = [\"apps\"]"),
        token("b", "toolsets = [\" apps \"]"),
        token("c", "google_token = \"client\""),
    ]
    .concat();
    let setup = load(&text).unwrap();
    assert_eq!(setup.variants[0], setup.variants[1]);
    assert_ne!(setup.variants[0], setup.variants[2]);
    let clients = setup.clients().unwrap();
    let names: Vec<_> = clients.servers.iter().map(|c| c.name.as_str()).collect();
    assert_eq!(names, ["a", "b", "c"]);
}

#[test]
fn example_config_is_valid() {
    let text = include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../http.example.toml"
    ));
    let file = parse(text);
    assert_eq!(file.config.access, ProfileAccess::read_only());
    assert_eq!(file.allowed_hosts, ["play-console-mcp"]);
    assert_eq!(
        file.service.key_file.as_deref(),
        Some(Path::new("/run/secrets/play-console-key"))
    );
    assert_eq!(file.tokens.clients().count(), 1);
}

// ---------------------------------------------------------------------------
// Android Developer Console (dev-verification): вход только через OAuth-клиент.
// ---------------------------------------------------------------------------

/// Токен Google, который выпускает подменённый `/token` по refresh token входа
/// через OAuth-клиент (источник токенов Android Developer Console).
const SERVER_VERIFICATION_TOKEN: &str = "ya29.http-verification-token-0123456789";

/// Сервер с доступом `destructive` и набором `dev-verification`. Токен Google Play —
/// по ключу сервера; токен Android Developer Console — по входу через OAuth-клиент с
/// областью `androiddeveloperconsole` (обмен refresh token — на `api`).
async fn start_verification(api: &MockServer, extra: &str) -> TestServer {
    let dir = tempfile::tempdir().unwrap();
    let key = key_file(dir.path());
    let verifier = token(
        "verifier",
        "access = \"destructive\"\ntoolsets = [\"dev-verification\"]",
    );
    let mut setup = load(&format!(
        "access = \"destructive\"\n{key}{extra}\n{verifier}"
    ))
    .unwrap();
    setup.base.config.services = ServiceHosts::all_at(&api.uri()).unwrap();
    setup.base.config.retry.max_retries = 0;
    let fetcher = ServiceAccountFetcher::new(generated_key("test-project"), SCOPES)
        .unwrap()
        .with_token_url(&format!("{}/token", api.uri()))
        .unwrap();
    setup.base.config.tokens = Some(Arc::new(CachedTokens::new(fetcher)));
    // Источник Android Developer Console — вход через OAuth-клиент пользователя.
    let endpoints = crate::credentials::TokenEndpoints {
        token_url: Some(format!("{}/token", api.uri())),
        ..crate::credentials::TokenEndpoints::default()
    };
    let user = UserFetcher::new(
        user_credential(&[SCOPE_ANDROID_DEVELOPER_CONSOLE]),
        &endpoints.oauth().unwrap(),
    )
    .unwrap();
    let source = setup
        .base
        .config
        .service_tokens
        .get_mut(ANDROID_DEVELOPER_CONSOLE)
        .expect("источник токенов Android Developer Console");
    *source = Arc::new(CachedTokens::new(user));

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let mut options = setup.http.clone();
    options.allowed_hosts = allowed_hosts(addr, &[]);
    let clients = setup.clients().unwrap();
    let cancel = CancellationToken::new();
    let app = router(clients, &options, cancel.clone());
    let shutdown = cancel.clone();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app)
            .with_graceful_shutdown(async move { shutdown.cancelled_owned().await })
            .await;
    });
    TestServer {
        base: format!("http://{addr}"),
        http: reqwest::Client::new(),
        cancel,
    }
}

/// С ключом сервисного аккаунта инструменты набора отвечают подсказкой о входе, а
/// запрос в Google не уходит: Google такие токены там отклоняет.
#[tokio::test]
async fn dev_verification_refuses_service_account_credentials_without_a_request() {
    let api = MockServer::start().await;
    let server = start(&api, "toolsets = [\"apps\", \"dev-verification\"]").await;
    let result = server
        .rpc("reader", &call("list_developer_accounts", json!({})))
        .await;
    let text = result.to_string();
    assert_eq!(result["result"]["isError"], json!(true), "{text}");
    assert!(
        text.contains("only the sign-in of your Google account"),
        "{text}"
    );
    assert!(text.contains("--oauth-scope"), "{text}");
    let requests = api.received_requests().await.unwrap_or_default();
    assert!(
        requests
            .iter()
            .all(|r| !r.url.path().starts_with("/v1/developerAccounts")),
        "{text}"
    );
}

/// Со входом через OAuth-клиент: список кабинетов читается токеном входа, snippet-APK
/// для проверки ключа уходит на путь `:verify`.
#[tokio::test]
async fn dev_verification_uses_the_user_oauth_source_and_uploads_the_snippet() {
    let api = MockServer::start().await;
    let files = tempfile::tempdir().unwrap();
    let server = start_verification(&api, &format!("allow_path = [{:?}]", files.path())).await;

    // Обмен refresh token на access token (вход через OAuth-клиент).
    Mock::given(method("POST"))
        .and(path("/token"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "access_token": SERVER_VERIFICATION_TOKEN,
            "expires_in": 3599,
            "token_type": "Bearer"
        })))
        .mount(&api)
        .await;
    Mock::given(method("GET"))
        .and(path("/v1/developerAccounts"))
        .and(header(
            "authorization",
            format!("Bearer {SERVER_VERIFICATION_TOKEN}").as_str(),
        ))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "developerAccounts": [
                {"name": "developerAccounts/123", "displayName": "Filipov Dev",
                 "verificationState": "VERIFIED"}
            ]
        })))
        .expect(1)
        .mount(&api)
        .await;
    let result = server
        .rpc("verifier", &call("list_developer_accounts", json!({})))
        .await;
    let text = result.to_string();
    assert_eq!(result["result"]["isError"], json!(false), "{text}");
    assert!(text.contains("VERIFIED"), "{text}");
    assert!(!text.contains("test-refresh-token"), "{text}");

    // Проверка ключа: snippet-APK из allow_path уходит на `:verify` с токеном входа.
    let snippet = files.path().join("snippet.apk");
    std::fs::write(&snippet, b"PK snippet apk with adi-registration.properties").unwrap();
    let fingerprint = "ab".repeat(32);
    Mock::given(method("POST"))
        .and(path(format!(
            "/upload/v1/developerAccounts/123/androidPackages/dev.filipov.games.piubul.duo/\
             keys/{fingerprint}:verify"
        )))
        .and(header(
            "authorization",
            format!("Bearer {SERVER_VERIFICATION_TOKEN}").as_str(),
        ))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "name": format!(
                "developerAccounts/123/androidPackages/dev.filipov.games.piubul.duo/\
                 keys/{fingerprint}"
            ),
            "certificateFingerprintSha256": fingerprint,
            "state": "IN_REVIEW"
        })))
        .expect(1)
        .mount(&api)
        .await;
    let result = server
        .rpc(
            "verifier",
            &call(
                "verify_android_package_key_ownership",
                json!({
                    "developerAccount": "123",
                    "androidPackage": "dev.filipov.games.piubul.duo",
                    "certificateFingerprintSha256": fingerprint,
                    "file": snippet.display().to_string(),
                }),
            ),
        )
        .await;
    let text = result.to_string();
    assert_eq!(result["result"]["isError"], json!(false), "{text}");
    assert!(text.contains("IN_REVIEW"), "{text}");
    assert!(!text.contains("ya29."), "{text}");
}
