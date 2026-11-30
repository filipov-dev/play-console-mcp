//! Динамические наборы инструментов: начальный список, `enable_toolset` с уведомлением
//! `notifications/tools/list_changed` (через сессию с `initialize` и через подписку протокола
//! 2026-07-28), уровень доступа и пользовательские инструменты. Хосты Google подменены
//! `wiremock`.

mod common;

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use common::{args, server, text};
use play_console_api::AccessLevel;
use play_console_mcp_core::{CustomTool, PlayConsoleServer, ServerOptions};
use rmcp::model::{
    CallToolRequestParams, CallToolResult, JsonObject, ProtocolVersion, ServerNotification,
    SubscriptionFilter,
};
use rmcp::service::{NotificationContext, RunningService};
use rmcp::{ClientHandler, ClientServiceExt, RoleClient, ServiceExt};
use serde_json::{Value, json};
use tokio::sync::Notify;
use wiremock::matchers::{method, path, query_param};
use wiremock::{Mock, MockServer, ResponseTemplate};

const CORE_TOOLS: [&str; 5] = [
    "api_request",
    "api_search",
    "disable_toolset",
    "enable_toolset",
    "list_toolsets",
];

const REVIEWS: &str = "/androidpublisher/v3/applications/com.example.app/reviews";

/// Клиент, который считает уведомления о смене списка инструментов.
#[derive(Clone, Default)]
struct CountingClient {
    changes: Arc<AtomicUsize>,
    notify: Arc<Notify>,
}

impl ClientHandler for CountingClient {
    async fn on_tool_list_changed(&self, _context: NotificationContext<RoleClient>) {
        self.changes.fetch_add(1, Ordering::SeqCst);
        self.notify.notify_one();
    }
}

fn options(max_access: AccessLevel, dynamic: bool) -> ServerOptions {
    ServerOptions {
        max_access,
        dynamic_toolsets: dynamic,
        ..ServerOptions::default()
    }
}

fn spawn(server: PlayConsoleServer) -> tokio::io::DuplexStream {
    let (server_io, client_io) = tokio::io::duplex(1024 * 1024);
    tokio::spawn(async move {
        let running = server.serve(server_io).await.unwrap();
        let _ = running.waiting().await;
    });
    client_io
}

async fn call<S: rmcp::Service<RoleClient>>(
    client: &RunningService<RoleClient, S>,
    name: &str,
    value: Value,
) -> CallToolResult {
    client
        .call_tool(CallToolRequestParams::new(name.to_owned()).with_arguments(args(value)))
        .await
        .unwrap()
}

async fn tool_names<S: rmcp::Service<RoleClient>>(
    client: &RunningService<RoleClient, S>,
) -> Vec<String> {
    let mut names: Vec<String> = client
        .list_all_tools()
        .await
        .unwrap()
        .into_iter()
        .map(|t| t.name.to_string())
        .collect();
    names.sort();
    names
}

/// Главный сценарий: агент включает набор, получает уведомление и сразу вызывает
/// инструмент набора (с фильтром `jq`).
#[tokio::test]
async fn enable_toolset_adds_tools_and_notifies() {
    let api = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path(REVIEWS))
        .and(query_param("maxResults", "2"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "reviews": [
                {"reviewId": "r1", "authorName": "Ann"},
                {"reviewId": "r2", "authorName": "Bob"}
            ]
        })))
        .expect(1)
        .mount(&api)
        .await;

    let handler = CountingClient::default();
    let client = handler
        .clone()
        .serve(spawn(server(&api.uri(), options(AccessLevel::Read, true))))
        .await
        .unwrap();

    let info = client.peer_info().unwrap();
    let tools_capability = info.capabilities.tools.as_ref().unwrap();
    assert_eq!(tools_capability.list_changed, Some(true));
    let instructions = info.instructions.as_deref().unwrap();
    assert!(instructions.contains("`enable_toolset`"), "{instructions}");
    assert!(
        instructions.contains("enabled at start: none"),
        "{instructions}"
    );

    assert_eq!(tool_names(&client).await, CORE_TOOLS);

    // До включения набора инструмент недоступен, ошибка подсказывает `enable_toolset` и
    // `api_request`.
    let result = call(
        &client,
        "list_reviews",
        json!({"packageName": "com.example.app"}),
    )
    .await;
    assert_eq!(result.is_error, Some(true));
    let message = text(&result);
    assert!(
        message.contains("`enable_toolset`") && message.contains("toolset: \"reviews\""),
        "{message}"
    );
    assert!(
        message.contains("api_request")
            && message.contains("GET /androidpublisher/v3/applications/{packageName}/reviews"),
        "{message}"
    );

    let listed: Value =
        serde_json::from_str(&text(&call(&client, "list_toolsets", json!({})).await)).unwrap();
    let reviews = listed["toolsets"]
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["toolset"] == "reviews")
        .unwrap();
    assert_eq!(reviews["enabled"], false);

    let result = call(&client, "enable_toolset", json!({"toolset": "reviews"})).await;
    assert_eq!(result.is_error, Some(false), "{}", text(&result));
    tokio::time::timeout(Duration::from_secs(5), handler.notify.notified())
        .await
        .expect("tools/list_changed");
    assert_eq!(handler.changes.load(Ordering::SeqCst), 1);

    let names = tool_names(&client).await;
    assert!(names.iter().any(|n| n == "list_reviews"), "{names:?}");
    // Уровень доступа действует и для включённого набора.
    assert!(!names.iter().any(|n| n == "reply_review"), "{names:?}");

    let result = call(
        &client,
        "list_reviews",
        json!({"packageName": "com.example.app", "maxResults": 2, "jq": "[.reviews[].authorName]"}),
    )
    .await;
    assert_eq!(result.is_error, Some(false), "{}", text(&result));
    assert_eq!(text(&result), r#"["Ann","Bob"]"#);

    // Повторное включение не меняет список и не шлёт уведомление.
    call(&client, "enable_toolset", json!({"toolset": "reviews"})).await;
    let result = call(&client, "disable_toolset", json!({"toolset": "reviews"})).await;
    assert_eq!(result.is_error, Some(false));
    tokio::time::timeout(Duration::from_secs(5), handler.notify.notified())
        .await
        .expect("tools/list_changed");
    assert_eq!(handler.changes.load(Ordering::SeqCst), 2);
    assert_eq!(tool_names(&client).await, CORE_TOOLS);

    client.cancel().await.unwrap();
}

/// Включённый набор даёт только инструменты разрешённого уровня: `enable_toolset` не
/// повышает доступ.
#[tokio::test]
async fn enabled_toolsets_respect_the_access_level() {
    let api = MockServer::start().await;
    let client =
        ().serve(spawn(server(&api.uri(), options(AccessLevel::Write, true))))
            .await
            .unwrap();
    let result = call(
        &client,
        "enable_toolset",
        json!({"toolset": "releases,reviews"}),
    )
    .await;
    assert_eq!(result.is_error, Some(false), "{}", text(&result));
    let names = tool_names(&client).await;
    assert!(names.iter().any(|n| n == "create_edit"), "{names:?}");
    assert!(names.iter().any(|n| n == "list_reviews"), "{names:?}");
    // Публикация и ответы на отзывы требуют `Destructive`.
    assert!(!names.iter().any(|n| n == "commit_edit"), "{names:?}");
    assert!(!names.iter().any(|n| n == "reply_review"), "{names:?}");
    // Операции с файлами и составные инструменты набора включаются вместе с ним.
    for name in ["upload_edit_bundle", "bundle_upload", "release_status"] {
        assert!(names.iter().any(|n| n == name), "{name}: {names:?}");
    }

    // Вызов инструмента выше уровня объясняет, какой доступ нужен (его даёт только пользователь).
    let result = call(
        &client,
        "commit_edit",
        json!({"packageName": "com.example.app", "editId": "e1"}),
    )
    .await;
    assert_eq!(result.is_error, Some(true));
    assert!(
        text(&result).contains("`destructive` access"),
        "{}",
        text(&result)
    );

    // Набор, все инструменты которого выше уровня доступа, ничего не добавляет.
    let read_only =
        ().serve(spawn(server(&api.uri(), options(AccessLevel::Read, true))))
            .await
            .unwrap();
    let result = call(&read_only, "enable_toolset", json!({"toolset": "users"})).await;
    let out: Value = serde_json::from_str(&text(&result)).unwrap();
    assert!(
        !out["added_tools"]
            .as_array()
            .unwrap()
            .iter()
            .any(|n| n == "create_user"),
        "{out}"
    );
    let names = tool_names(&read_only).await;
    assert!(names.iter().any(|n| n == "list_users"), "{names:?}");
    assert!(!names.iter().any(|n| n == "delete_user"), "{names:?}");

    client.cancel().await.unwrap();
    read_only.cancel().await.unwrap();
}

#[tokio::test]
async fn chosen_toolsets_are_enabled_at_start() {
    let api = MockServer::start().await;
    let server = server(
        &api.uri(),
        ServerOptions {
            toolsets: Some(vec!["reviews".into()]),
            ..options(AccessLevel::Read, true)
        },
    );
    assert!(server.registry().get("list_reviews").is_some());
    assert!(server.registry().get("search_apps").is_none());
    assert!(
        server.instructions().contains("enabled at start: reviews"),
        "{}",
        server.instructions()
    );
}

#[tokio::test]
async fn subscription_receives_list_changed() {
    let api = MockServer::start().await;
    let client = ()
        .serve_with_lifecycle(
            spawn(server(&api.uri(), options(AccessLevel::Read, true))),
            rmcp::ClientLifecycleMode::Discover {
                preferred_versions: vec![ProtocolVersion::V_2026_07_28],
            },
        )
        .await
        .unwrap();
    let mut subscription = client
        .listen(SubscriptionFilter::builder().tools_list_changed().build())
        .await
        .unwrap();
    assert_eq!(
        subscription.acknowledged(),
        &SubscriptionFilter::builder().tools_list_changed().build()
    );

    let result = call(&client, "enable_toolset", json!({"toolset": "users"})).await;
    assert_eq!(result.is_error, Some(false), "{}", text(&result));
    let notification = tokio::time::timeout(Duration::from_secs(5), subscription.next())
        .await
        .unwrap()
        .unwrap()
        .expect("tools/list_changed");
    assert!(matches!(
        notification,
        ServerNotification::ToolListChangedNotification(_)
    ));
    let names = tool_names(&client).await;
    assert!(names.iter().any(|n| n == "list_users"), "{names:?}");
    client.cancel().await.unwrap();
}

#[tokio::test]
async fn static_mode_is_unchanged() {
    let api = MockServer::start().await;
    let client =
        ().serve(spawn(server(&api.uri(), options(AccessLevel::Read, false))))
            .await
            .unwrap();
    let info = client.peer_info().unwrap();
    assert_ne!(
        info.capabilities.tools.as_ref().unwrap().list_changed,
        Some(true)
    );
    let names = tool_names(&client).await;
    assert!(names.iter().any(|n| n == "list_reviews"));
    assert!(!names.iter().any(|n| n == "enable_toolset"));
    let result = client
        .call_tool(CallToolRequestParams::new("enable_toolset").with_arguments(JsonObject::new()))
        .await;
    assert!(result.is_err(), "неизвестный инструмент — ошибка протокола");
    client.cancel().await.unwrap();
}

#[tokio::test]
async fn clones_share_the_session() {
    let api = MockServer::start().await;
    let first = server(&api.uri(), options(AccessLevel::Read, true));
    first
        .call("enable_toolset", args(json!({"toolset": "apps"})))
        .await
        .unwrap();
    assert!(first.registry().get("search_apps").is_some());
    assert!(first.clone().registry().get("search_apps").is_some());
}

/// Пользовательские инструменты настроил пользователь: в динамическом режиме они есть сразу,
/// не входят ни в один набор и переживают `enable_toolset`/`disable_toolset`. Уровень
/// доступа действует как обычно.
#[tokio::test]
async fn custom_tools_are_registered_from_start() {
    let custom = |name: &str, operation: &str, fixed: Value| {
        CustomTool::compile(
            serde_json::from_value(json!({
                "name": name,
                "description": "Custom tool",
                "operation": operation,
                "args": fixed
            }))
            .unwrap(),
            "tools.toml",
        )
        .unwrap()
    };
    let api = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path(format!("{REVIEWS}/r1")))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "reviewId": "r1", "authorName": "Ann"
        })))
        .expect(1)
        .mount(&api)
        .await;
    let server = server(
        &api.uri(),
        ServerOptions {
            custom_tools: vec![
                custom(
                    "main_review",
                    "get_review",
                    json!({"packageName": "com.example.app", "reviewId": "r1"}),
                ),
                custom(
                    "open_edit",
                    "create_edit",
                    json!({"packageName": "com.example.app"}),
                ),
            ],
            ..options(AccessLevel::Read, true)
        },
    );
    let names = |server: &PlayConsoleServer| {
        let mut names: Vec<String> = server
            .registry()
            .iter()
            .map(|t| t.tool.name.to_string())
            .collect();
        names.sort();
        names
    };
    let mut expected: Vec<String> = CORE_TOOLS.iter().map(|s| s.to_string()).collect();
    expected.push("main_review".to_owned());
    expected.sort();
    assert_eq!(names(&server), expected);
    // Выше уровня доступа — не зарегистрирован, вызов объясняет, какой доступ нужен.
    let result = server.call("open_edit", args(json!({}))).await.unwrap();
    assert_eq!(result.is_error, Some(true));
    assert!(
        text(&result).contains("`write` access"),
        "{}",
        text(&result)
    );

    for tool in ["enable_toolset", "disable_toolset"] {
        let result = server
            .call(tool, args(json!({"toolset": "reviews"})))
            .await
            .unwrap();
        assert_eq!(result.is_error, Some(false), "{}", text(&result));
        assert!(server.registry().get("main_review").is_some(), "{tool}");
        // Пользовательские инструменты не попадают в списки добавленных и убранных.
        assert!(!text(&result).contains("main_review"), "{}", text(&result));
    }

    let result = server
        .call("main_review", args(json!({"jq": ".authorName"})))
        .await
        .unwrap();
    assert_eq!(result.is_error, Some(false), "{}", text(&result));
    assert_eq!(text(&result), r#""Ann""#);
    // Фиксированный аргумент агент не подменяет.
    let result = server
        .call("main_review", args(json!({"reviewId": "r2"})))
        .await
        .unwrap();
    assert_eq!(result.is_error, Some(true));
    assert!(text(&result).contains("fixed"), "{}", text(&result));
}
