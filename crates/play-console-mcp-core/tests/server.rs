//! MCP-сессия с сервером ядра в памяти: список инструментов при разных уровнях доступа и
//! наборах, вызовы операций против `wiremock` (хосты сервисов Google подменены), ошибки
//! Google как `isError: true`.

mod common;

use common::{TOKEN, call, connect, json_of, server, server_with_hosts, text};
use play_console_api::AccessLevel;
use play_console_api::executor::ServiceHosts;
use play_console_api::spec::{operations, toolsets};
use play_console_mcp_core::composite;
use play_console_mcp_core::{ServerOptions, ToolRegistry, default_toolsets};
use serde_json::json;
use wiremock::matchers::{body_json, header, method, path, query_param};
use wiremock::{Mock, MockServer, ResponseTemplate};

fn options(max_access: AccessLevel, toolsets: Option<&[&str]>) -> ServerOptions {
    ServerOptions {
        max_access,
        toolsets: toolsets.map(|t| t.iter().map(|s| (*s).to_owned()).collect()),
        profile: Some("work".into()),
        ..ServerOptions::default()
    }
}

/// Инструменты операций и составные инструменты уровня и наборов, `api_request` и
/// `api_search` (локальные файлы разрешены).
fn expected(access: AccessLevel, toolsets: &[&str]) -> Vec<String> {
    let composite = composite::all();
    let mut names: Vec<String> = operations()
        .iter()
        .filter(|op| access.allows(op.access) && toolsets.contains(&op.toolset))
        .map(|op| op.tool_name.to_owned())
        .chain(
            composite
                .iter()
                .filter(|tool| access.allows(tool.access) && toolsets.contains(&tool.toolset))
                .map(|tool| tool.name.to_owned()),
        )
        .chain(["api_request".to_owned(), "api_search".to_owned()])
        .collect();
    names.sort();
    names
}

/// Уровень доступа инструмента операции или составного; `None` — встроенный.
fn tool_access(name: &str) -> Option<AccessLevel> {
    play_console_api::spec::find(name)
        .map(|op| op.access)
        .or_else(|| {
            composite::all()
                .iter()
                .find(|tool| tool.name == name)
                .map(|tool| tool.access)
        })
}

#[tokio::test]
async fn tool_list_follows_access_and_toolsets() {
    let all: Vec<&str> = toolsets().iter().map(|t| t.slug).collect();
    type Case<'a> = (AccessLevel, Option<&'a [&'a str]>, Vec<&'a str>);
    let cases: Vec<Case> = vec![
        (AccessLevel::Read, None, default_toolsets()),
        (AccessLevel::Write, None, default_toolsets()),
        (AccessLevel::Destructive, Some(&["all"]), all.clone()),
        (
            AccessLevel::Read,
            Some(&["listing", "games"]),
            vec!["listing", "games"],
        ),
    ];
    for (access, chosen, slugs) in cases {
        let client = connect(server("http://127.0.0.1:9", options(access, chosen))).await;
        let tools = client.list_all_tools().await.unwrap();
        let mut names: Vec<String> = tools.iter().map(|t| t.name.to_string()).collect();
        names.sort();
        assert_eq!(names, expected(access, &slugs), "{access:?} {chosen:?}");
        for tool in &tools {
            let annotations = tool.annotations.as_ref().unwrap();
            let Some(level) = tool_access(&tool.name) else {
                // `api_search` — чтение, `api_request` — по уровню сервера.
                let read_only = tool.name == "api_search" || access == AccessLevel::Read;
                assert_eq!(annotations.read_only_hint, Some(read_only), "{}", tool.name);
                continue;
            };
            assert_eq!(
                annotations.read_only_hint,
                Some(level == AccessLevel::Read),
                "{}",
                tool.name
            );
            if level != AccessLevel::Read {
                assert_eq!(
                    annotations.destructive_hint,
                    Some(level == AccessLevel::Destructive),
                    "{}",
                    tool.name
                );
            }
        }
        let info = client.peer_info().unwrap();
        let instructions = info.instructions.as_deref().unwrap();
        assert!(
            instructions.contains("the profile `work`"),
            "{instructions}"
        );
        client.cancel().await.unwrap();
    }
}

#[tokio::test]
async fn operations_go_to_their_service_host() {
    let publisher = MockServer::start().await;
    let reporting = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path(
            "/androidpublisher/v3/applications/com.example.app/reviews",
        ))
        .and(query_param("maxResults", "1"))
        .and(header("authorization", format!("Bearer {TOKEN}").as_str()))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "reviews": [{"reviewId": "r1", "authorName": "A"}],
            "tokenPagination": {"nextPageToken": "NEXT"}
        })))
        .expect(1)
        .mount(&publisher)
        .await;
    Mock::given(method("POST"))
        .and(path(
            "/v1beta1/apps/com.example.app/crashRateMetricSet:query",
        ))
        .and(body_json(json!({"metrics": ["crashRate"], "pageSize": 1})))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "rows": [{"metrics": []}],
            "nextPageToken": "Q2"
        })))
        .expect(1)
        .mount(&reporting)
        .await;
    let hosts = ServiceHosts::defaults()
        .unwrap()
        .with("androidpublisher", &publisher.uri())
        .unwrap()
        .with("playdeveloperreporting", &reporting.uri())
        .unwrap();
    let client = connect(server_with_hosts(hosts, options(AccessLevel::Read, None))).await;

    let result = call(
        &client,
        "list_reviews",
        json!({"packageName": "com.example.app", "maxResults": 1}),
    )
    .await;
    assert_eq!(result.is_error, Some(false), "{}", text(&result));
    let value = json_of(&result);
    assert_eq!(value["result"]["reviews"][0]["reviewId"], "r1");
    assert_eq!(
        value["pagination"],
        json!({"next_page_token": "NEXT", "pass_as": "token"})
    );

    let result = call(
        &client,
        "query_crash_rate",
        json!({"name": "apps/com.example.app/crashRateMetricSet", "body": {"metrics": ["crashRate"], "pageSize": 1}}),
    )
    .await;
    assert_eq!(result.is_error, Some(false), "{}", text(&result));
    let value = json_of(&result);
    assert_eq!(value["pagination"]["pass_as"], "body.pageToken");
    assert_eq!(value["pagination"]["next_page_token"], "Q2");
    client.cancel().await.unwrap();
}

#[tokio::test]
async fn google_errors_are_tool_results() {
    let api = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path(
            "/androidpublisher/v3/applications/com.example.app/edits/e1",
        ))
        .respond_with(ResponseTemplate::new(403).set_body_json(json!({
            "error": {
                "code": 403,
                "message": "The caller does not have permission",
                "status": "PERMISSION_DENIED"
            }
        })))
        .mount(&api)
        .await;
    Mock::given(method("GET"))
        .and(path(
            "/androidpublisher/v3/applications/com.example.app/reviews/x",
        ))
        .respond_with(ResponseTemplate::new(500).set_body_string("upstream failure"))
        .mount(&api)
        .await;
    let client = connect(server(&api.uri(), options(AccessLevel::Read, None))).await;

    let result = call(
        &client,
        "get_edit",
        json!({"packageName": "com.example.app", "editId": "e1"}),
    )
    .await;
    assert_eq!(result.is_error, Some(true));
    let message = text(&result);
    assert!(
        message.contains("HTTP 403") && message.contains("PERMISSION_DENIED"),
        "{message}"
    );
    assert!(message.contains("Users and permissions"), "{message}");

    let result = call(
        &client,
        "get_review",
        json!({"packageName": "com.example.app", "reviewId": "x"}),
    )
    .await;
    assert_eq!(result.is_error, Some(true));
    assert!(text(&result).contains("HTTP 500"), "{}", text(&result));

    // Аргументы проверяются до запроса.
    let result = call(
        &client,
        "get_edit",
        json!({"packageName": "com.example.app"}),
    )
    .await;
    assert_eq!(result.is_error, Some(true));
    assert!(text(&result).contains("`editId`"), "{}", text(&result));

    // Инструмент выше уровня доступа объясняет, какой доступ нужен.
    let result = call(&client, "create_edit", json!({"packageName": "x"})).await;
    assert_eq!(result.is_error, Some(true));
    assert!(
        text(&result).contains("`write` access"),
        "{}",
        text(&result)
    );
    let result = call(&client, "commit_edit", json!({})).await;
    assert!(
        text(&result).contains("`destructive` access"),
        "{}",
        text(&result)
    );

    // Операция загрузки и составной инструмент записи тоже объясняют доступ.
    for name in ["upload_edit_bundle", "bundle_upload"] {
        let result = call(&client, name, json!({})).await;
        assert_eq!(result.is_error, Some(true));
        assert!(
            text(&result).contains("`write` access"),
            "{}",
            text(&result)
        );
    }

    // Неизвестный инструмент — ошибка протокола.
    let err = client
        .call_tool(rmcp::model::CallToolRequestParams::new("no_such_tool"))
        .await;
    assert!(err.is_err());
    client.cancel().await.unwrap();
}

#[tokio::test]
async fn write_tools_send_json_body() {
    let api = MockServer::start().await;
    let body =
        json!({"track": "internal", "releases": [{"versionCodes": ["42"], "status": "completed"}]});
    Mock::given(method("PUT"))
        .and(path(
            "/androidpublisher/v3/applications/com.example.app/edits/e1/tracks/internal",
        ))
        .and(body_json(&body))
        .respond_with(ResponseTemplate::new(200).set_body_json(&body))
        .expect(1)
        .mount(&api)
        .await;
    let client = connect(server(&api.uri(), options(AccessLevel::Write, None))).await;
    let tools = client.list_all_tools().await.unwrap();
    let tool = tools
        .iter()
        .find(|t| t.name == "update_edit_track")
        .unwrap();
    assert_eq!(
        tool.annotations.as_ref().unwrap().read_only_hint,
        Some(false)
    );
    assert!(tools.iter().all(|t| t.name != "commit_edit"));
    let result = call(
        &client,
        "update_edit_track",
        json!({"packageName": "com.example.app", "editId": "e1", "track": "internal", "body": body}),
    )
    .await;
    assert_eq!(result.is_error, Some(false), "{}", text(&result));
    assert_eq!(json_of(&result)["track"], "internal");
    client.cancel().await.unwrap();
}

#[tokio::test]
async fn responses_are_scrubbed_and_limited() {
    let api = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/androidpublisher/v3/applications/com.example.app/reviews/echo"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "reviewId": "echo",
            "comments": [{"userComment": {"text": format!("token {TOKEN} and Bearer abcdefghijklmnop")}}]
        })))
        .mount(&api)
        .await;
    let big = "x".repeat(300 * 1024);
    Mock::given(method("GET"))
        .and(path(
            "/androidpublisher/v3/applications/com.example.app/reviews/big",
        ))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"reviewId": big})))
        .mount(&api)
        .await;
    let client = connect(server(&api.uri(), options(AccessLevel::Read, None))).await;

    let result = call(
        &client,
        "get_review",
        json!({"packageName": "com.example.app", "reviewId": "echo"}),
    )
    .await;
    assert_eq!(result.is_error, Some(false), "{}", text(&result));
    let out = text(&result);
    assert!(
        !out.contains(TOKEN) && !out.contains("abcdefghijklmnop"),
        "{out}"
    );
    assert!(out.contains("[redacted]"), "{out}");
    assert!(json_of(&result)["note"].is_string(), "{out}");

    let result = call(
        &client,
        "get_review",
        json!({"packageName": "com.example.app", "reviewId": "big"}),
    )
    .await;
    assert_eq!(result.is_error, Some(true));
    assert!(text(&result).contains("larger than"), "{}", text(&result));
    client.cancel().await.unwrap();
}

#[test]
fn registry_matches_the_server() {
    let registry = ToolRegistry::new(&options(AccessLevel::Read, None)).unwrap();
    assert_eq!(
        registry.len(),
        expected(AccessLevel::Read, &default_toolsets()).len()
    );
}

#[tokio::test]
async fn api_search_and_api_request() {
    let publisher = MockServer::start().await;
    let reporting = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path(
            "/androidpublisher/v3/applications/com.example.app/subscriptions",
        ))
        .and(query_param("pageSize", "1"))
        .and(header("authorization", format!("Bearer {TOKEN}").as_str()))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "subscriptions": [{"productId": "premium"}],
            "nextPageToken": "P2"
        })))
        .expect(1)
        .mount(&publisher)
        .await;
    Mock::given(method("POST"))
        .and(path("/v1beta1/apps/com.example.app/anrRateMetricSet:query"))
        .and(body_json(json!({"metrics": ["anrRate"]})))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "rows": [],
            "nextPageToken": "R2"
        })))
        .expect(1)
        .mount(&reporting)
        .await;
    let hosts = ServiceHosts::defaults()
        .unwrap()
        .with("androidpublisher", &publisher.uri())
        .unwrap()
        .with("playdeveloperreporting", &reporting.uri())
        .unwrap();
    // Только чтение и только набор `apps`: подписки вызываются через `api_request`.
    let client = connect(server_with_hosts(
        hosts,
        options(AccessLevel::Read, Some(&["apps"])),
    ))
    .await;

    let result = call(&client, "api_search", json!({"query": "список подписок"})).await;
    assert_eq!(result.is_error, Some(false), "{}", text(&result));
    let found = json_of(&result);
    let entry = found["results"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["tool"] == "list_subscriptions")
        .unwrap_or_else(|| panic!("{found}"));
    assert!(
        entry["status"].as_str().unwrap().contains("api_request"),
        "{entry}"
    );

    let result = call(
        &client,
        "api_request",
        json!({
            "path": "/androidpublisher/v3/applications/com.example.app/subscriptions",
            "query": {"pageSize": 1}
        }),
    )
    .await;
    assert_eq!(result.is_error, Some(false), "{}", text(&result));
    let value = json_of(&result);
    assert_eq!(value["result"]["subscriptions"][0]["productId"], "premium");
    assert_eq!(
        value["pagination"],
        json!({"next_page_token": "P2", "pass_as": "query.pageToken"})
    );

    let result = call(
        &client,
        "api_request",
        json!({
            "method": "POST",
            "service": "playdeveloperreporting",
            "path": "/v1beta1/apps/com.example.app/anrRateMetricSet:query",
            "body": {"metrics": ["anrRate"]}
        }),
    )
    .await;
    assert_eq!(result.is_error, Some(false), "{}", text(&result));
    assert_eq!(json_of(&result)["pagination"]["pass_as"], "body.pageToken");

    // Запись на сервере только для чтения отклоняется до запроса.
    let result = call(
        &client,
        "api_request",
        json!({"method": "POST", "path": "/androidpublisher/v3/applications/com.example.app/edits"}),
    )
    .await;
    assert_eq!(result.is_error, Some(true));
    assert!(
        text(&result).contains("`write` access"),
        "{}",
        text(&result)
    );
    // Чужой хост не принимается.
    let result = call(
        &client,
        "api_request",
        json!({"path": format!("{}/androidpublisher/v3/applications/a/reviews", publisher.uri())}),
    )
    .await;
    assert_eq!(result.is_error, Some(true));
    assert!(text(&result).contains("not a URL"), "{}", text(&result));
    client.cancel().await.unwrap();
}
