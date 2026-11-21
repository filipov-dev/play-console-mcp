//! Сквозные тесты HTTP-режима: настоящий HTTP-сервер на loopback, Google API и выпуск токенов
//! подменены `wiremock`, запросы MCP отправляются вручную через `reqwest`. Ключ сервисного
//! аккаунта сгенерирован в тесте и читается из файла с правами 0600, как секрет Docker.

use std::path::{Path, PathBuf};

use play_console_api::auth::MemoryStore;
use play_console_api::executor::{FIREBASE_APP_DISTRIBUTION, ServiceHosts};
use play_console_api::oauth::{SCOPES, StaticToken};
use play_console_api::{CachedTokens, ServiceAccountFetcher};
use serde_json::{Value, json};
use wiremock::matchers::{header, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

use super::super::access_tokens::hash_hex;
use super::*;
use crate::testing::{generated_key, generated_key_json};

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

fn tokens_file(dir: &Path) -> PathBuf {
    let text = format!(
        r#"
        [[tokens]]
        name = "reader"
        sha256 = "{reader}"

        [[tokens]]
        name = "writer"
        sha256 = "{writer}"
        access = "write"
        toolsets = ["apps", "releases"]

        [[tokens]]
        name = "own-google"
        sha256 = "{own}"
        google_token = "client"
        "#,
        reader = hash_hex(&access_token("reader")),
        writer = hash_hex(&access_token("writer")),
        own = hash_hex(&access_token("own-google")),
    );
    let path = dir.join("tokens.toml");
    std::fs::write(&path, text).unwrap();
    path
}

fn key_file(dir: &Path) -> PathBuf {
    use std::os::unix::fs::PermissionsExt;
    let path = dir.join("service-account.json");
    std::fs::write(&path, generated_key_json("test-project")).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
    path
}

#[derive(Debug, clap::Parser)]
struct Wrapper {
    #[command(flatten)]
    serve: ServeArgs,
}

fn try_parse(args: &[&str]) -> Result<ServeArgs, clap::Error> {
    use clap::Parser;
    let mut argv = vec!["serve"];
    argv.extend_from_slice(args);
    Wrapper::try_parse_from(argv).map(|w| w.serve)
}

fn load(args: &[&str]) -> anyhow::Result<HttpSetup> {
    HttpSetup::load(&try_parse(args).unwrap(), &MemoryStore::new(), None)
}

/// Средства теста: временный каталог, файлы ключа и токенов.
struct Fixture {
    dir: tempfile::TempDir,
    tokens: String,
    key: String,
}

fn fixture() -> Fixture {
    let dir = tempfile::tempdir().unwrap();
    let tokens = tokens_file(dir.path()).to_str().unwrap().to_owned();
    let key = key_file(dir.path()).to_str().unwrap().to_owned();
    Fixture { dir, tokens, key }
}

struct TestServer {
    base: String,
    http: reqwest::Client,
    cancel: CancellationToken,
    _fixture: Fixture,
}

impl Drop for TestServer {
    fn drop(&mut self) {
        self.cancel.cancel();
    }
}

/// Сервер из флагов `serve --http ...` с Google API и выпуском токенов на `api`.
async fn start(api: &MockServer, extra: &[&str]) -> TestServer {
    let fixture = fixture();
    let mut args = vec![
        "--http",
        "--access-tokens",
        fixture.tokens.as_str(),
        "--key-file",
        fixture.key.as_str(),
        "--allow-write",
    ];
    args.extend_from_slice(extra);
    let mut setup = load(&args).unwrap();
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
        _fixture: fixture,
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
    let server = start(&api, &[]).await;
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
    let server = start(&api, &[]).await;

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
    let server = start(&api, &["--allowed-origin", "http://localhost:6274"]).await;
    let (status, body) =
        TestServer::send(server.post(&initialize()).header("host", "evil.example")).await;
    assert_eq!(status, 403, "{body}");
    assert!(body.contains("--allowed-host"), "{body}");
    let (status, body) = TestServer::send(
        server
            .authed("reader", &initialize())
            .header("origin", "http://evil.example"),
    )
    .await;
    assert_eq!(status, 403, "{body}");
    assert!(body.contains("--allowed-origin"), "{body}");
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
    let server = start(&api, &[]).await;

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
    let server = start(&api, &[]).await;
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
    // Закоммитить edit (destructive) не может никто: сервер запущен с --allow-write,
    // и подсказка называет флаг HTTP-режима.
    assert!(!writer.contains(&"commit_edit".to_owned()));
    let message = server
        .rpc("writer", &call("commit_edit", json!({})))
        .await
        .to_string();
    assert!(message.contains("--allow-destructive"), "{message}");
}

#[tokio::test]
async fn client_google_token_is_used_for_one_request() {
    let api = MockServer::start().await;
    // Ключ сервера для этого клиента не используется: токен не выпускается.
    mount_google(&api, CLIENT_GOOGLE_TOKEN, 0).await;
    let server = start(&api, &[]).await;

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
    let server = start(&api, &["--toolsets", "apps,firebase-distribution"]).await;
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
    let server = start(&api, &["--max-request-bytes", "1024"]).await;
    let big = call("search_apps", json!({"jq": "x".repeat(4096)}));
    let (status, _) = TestServer::send(server.authed("reader", &big)).await;
    assert_eq!(status, 413);
    assert!(api.received_requests().await.unwrap_or_default().is_empty());
}

#[tokio::test]
async fn allowed_path_enables_file_tools_on_the_server() {
    let api = MockServer::start().await;
    let files = tempfile::tempdir().unwrap();
    let dir = files.path().to_str().unwrap();
    let server = start(&api, &["--allow-path", dir]).await;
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
fn flags_and_files_are_checked_at_start() {
    let fixture = fixture();
    let (tokens, key) = (fixture.tokens.as_str(), fixture.key.as_str());

    // Флаги HTTP-режима без --http и флаги stdio с --http — ошибки разбора.
    for args in [
        &["--listen", "127.0.0.1:1"][..],
        &["--access-tokens", tokens],
        &["--key-file", key],
        &["--http", "--status"],
        &["--http", "--dynamic-toolsets"],
    ] {
        assert!(try_parse(args).is_err(), "{args:?}");
    }

    let err = load(&["--http"]).err().unwrap().to_string();
    assert!(err.contains("--access-tokens"), "{err}");
    // Токен с записью при сервере только на чтение — ошибка, а не понижение.
    let err = format!(
        "{:#}",
        load(&["--http", "--access-tokens", tokens, "--key-file", key])
            .err()
            .unwrap()
    );
    assert!(err.contains("token `writer` has access `write`"), "{err}");

    // Ключ из хранилища: без каталога профилей — подсказка про --key-file.
    let err = format!(
        "{:#}",
        load(&["--http", "--access-tokens", tokens, "--allow-write"])
            .err()
            .unwrap()
    );
    assert!(err.contains("--key-file"), "{err}");

    // Ключ, открытый другим пользователям, — ошибка запуска.
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(key, std::fs::Permissions::from_mode(0o644)).unwrap();
        let err = format!(
            "{:#}",
            load(&[
                "--http",
                "--access-tokens",
                tokens,
                "--key-file",
                key,
                "--allow-write"
            ])
            .err()
            .unwrap()
        );
        assert!(err.contains("accessible by other users"), "{err}");
        std::fs::set_permissions(key, std::fs::Permissions::from_mode(0o600)).unwrap();
    }

    let setup = load(&[
        "--http",
        "--access-tokens",
        tokens,
        "--key-file",
        key,
        "--allow-write",
        "--toolsets",
        "apps",
    ])
    .unwrap();
    assert_eq!(setup.listen.to_string(), DEFAULT_LISTEN);
    assert_eq!(setup.http.max_request_bytes, DEFAULT_MAX_REQUEST_BYTES);
    assert_eq!(setup.base.options.max_access, AccessLevel::Write);
    assert_eq!(setup.base.options.toolsets, Some(vec!["apps".to_owned()]));
    assert!(!setup.base.options.local_files);
    assert!(setup.base.files.is_disabled());
    assert!(setup.base.config.tokens.is_some());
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
    assert_eq!(clients.servers.len(), 3);
    assert_eq!(
        clients.servers[0].options().toolsets,
        Some(vec!["apps".to_owned()])
    );
    assert_eq!(
        clients.servers[1].options().toolsets,
        Some(vec!["apps".to_owned(), "releases".to_owned()])
    );

    // Все токены со своим токеном Google: ключ сервера не нужен, а --key-file — ошибка.
    let own = fixture.dir.path().join("own.toml");
    std::fs::write(
        &own,
        format!(
            "[[tokens]]\nname = \"own\"\nsha256 = \"{}\"\ngoogle_token = \"client\"\n",
            hash_hex(&access_token("own"))
        ),
    )
    .unwrap();
    let own = own.to_str().unwrap();
    let setup = load(&["--http", "--access-tokens", own]).unwrap();
    assert!(setup.base.config.tokens.is_none());
    assert!(setup.base.config.service_tokens.is_empty());
    let err = load(&["--http", "--access-tokens", own, "--key-file", key])
        .err()
        .unwrap()
        .to_string();
    assert!(err.contains("--key-file is not used"), "{err}");
}
