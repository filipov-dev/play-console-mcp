//! Фильтр `jq` через MCP-сессию: инструменты операций с постраничной выдачей, `api_request`,
//! пользовательские инструменты, ошибки до и после запроса, лимит размера. Хосты Google
//! подменены `wiremock`.

mod common;

use common::{args, call, connect, json_of, server, text};
use play_console_api::AccessLevel;
use play_console_mcp_core::{CustomTool, ServerOptions};
use serde_json::{Value, json};
use wiremock::matchers::{method, path, query_param};
use wiremock::{Mock, MockServer, ResponseTemplate};

const REVIEWS: &str = "/androidpublisher/v3/applications/com.example.app/reviews";
const EDITS: &str = "/androidpublisher/v3/applications/com.example.app/edits";

fn reviews(next: Option<&str>) -> Value {
    let mut body = json!({
        "reviews": [
            {"reviewId": "r1", "authorName": "Ann", "comments": [{"userComment": {"starRating": 5}}]},
            {"reviewId": "r2", "authorName": "Bob", "comments": [{"userComment": {"starRating": 1}}]}
        ]
    });
    if let Some(next) = next {
        body["tokenPagination"] = json!({"nextPageToken": next});
    }
    body
}

fn options() -> ServerOptions {
    ServerOptions {
        max_access: AccessLevel::Write,
        toolsets: Some(vec!["reviews".into(), "releases".into()]),
        ..ServerOptions::default()
    }
}

/// Главный сценарий: фильтр списка отзывов возвращает только нужные поля, а выдача
/// страницами остаётся рядом с результатом.
#[tokio::test]
async fn filters_lists_and_keeps_pagination() {
    let api = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path(REVIEWS))
        .and(query_param("maxResults", "2"))
        .respond_with(ResponseTemplate::new(200).set_body_json(reviews(Some("NEXT"))))
        .expect(1)
        .mount(&api)
        .await;
    let client = connect(server(&api.uri(), options())).await;

    let tools = client.list_all_tools().await.unwrap();
    let schema = |name: &str| {
        tools
            .iter()
            .find(|t| t.name == name)
            .map(|t| t.input_schema.clone())
            .unwrap()
    };
    assert!(schema("list_reviews")["properties"].get("jq").is_some());
    assert!(schema("api_request")["properties"].get("jq").is_some());
    // У операций без JSON-ответа аргумента `jq` нет.
    assert!(schema("delete_edit")["properties"].get("jq").is_none());

    let result = call(
        &client,
        "list_reviews",
        json!({
            "packageName": "com.example.app",
            "maxResults": 2,
            "jq": "[.reviews[] | select(.comments[0].userComment.starRating >= 4) | {reviewId, authorName}]"
        }),
    )
    .await;
    assert_eq!(result.is_error, Some(false), "{}", text(&result));
    let value = json_of(&result);
    assert_eq!(
        value["result"],
        json!([{"reviewId": "r1", "authorName": "Ann"}])
    );
    assert_eq!(
        value["pagination"],
        json!({"next_page_token": "NEXT", "pass_as": "token"})
    );
    client.cancel().await.unwrap();
}

#[tokio::test]
async fn filters_api_request_and_custom_tools() {
    let api = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path(REVIEWS))
        .respond_with(ResponseTemplate::new(200).set_body_json(reviews(Some("NEXT"))))
        .expect(3)
        .mount(&api)
        .await;
    let custom = CustomTool::compile(
        serde_json::from_value(json!({
            "name": "review_authors",
            "description": "Authors of the latest reviews",
            "operation": "list_reviews",
            "args": {"packageName": "com.example.app"},
            "jq": "[.reviews[].authorName]"
        }))
        .unwrap(),
        "tools.toml",
    )
    .unwrap();
    let server = server(
        &api.uri(),
        ServerOptions {
            custom_tools: vec![custom],
            ..options()
        },
    );

    let result = server
        .call(
            "api_request",
            args(json!({"method": "GET", "path": REVIEWS, "jq": "[.reviews[].reviewId]"})),
        )
        .await
        .unwrap();
    assert_eq!(result.is_error, Some(false), "{}", text(&result));
    let value = json_of(&result);
    assert_eq!(value["result"], json!(["r1", "r2"]));
    assert_eq!(value["pagination"]["pass_as"], "query.token");

    let result = server
        .call("review_authors", args(json!({})))
        .await
        .unwrap();
    assert_eq!(result.is_error, Some(false), "{}", text(&result));
    assert_eq!(json_of(&result)["result"], json!(["Ann", "Bob"]));
    // Фильтр агента применяется после фильтра из определения, а не вместо него.
    let tool = server
        .registry()
        .get("review_authors")
        .unwrap()
        .tool
        .clone();
    assert!(tool.input_schema["properties"].get("jq").is_some());
    assert!(tool.input_schema["properties"].get("packageName").is_none());
    let result = server
        .call("review_authors", args(json!({"jq": "length"})))
        .await
        .unwrap();
    assert_eq!(result.is_error, Some(false), "{}", text(&result));
    assert_eq!(json_of(&result)["result"], json!(2));
}

/// Сломанный фильтр и фильтр, читающий окружение, отклоняются до запроса к API.
#[tokio::test]
async fn broken_filter_is_reported_before_the_request() {
    let api = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path(EDITS))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"id": "e1"})))
        .expect(0)
        .mount(&api)
        .await;
    let server = server(&api.uri(), options());
    for (filter, needle) in [
        (json!(".id |"), "syntax"),
        (json!("env.HOME"), "undefined filter"),
        (json!("$ENV"), "undefined"),
        (json!(42), "must be a string"),
        (json!(""), "empty"),
    ] {
        for tool in ["create_edit", "api_request"] {
            let mut input = json!({"packageName": "com.example.app", "jq": filter});
            if tool == "api_request" {
                input = json!({"method": "POST", "path": EDITS, "jq": filter});
            }
            let result = server.call(tool, args(input)).await.unwrap();
            assert_eq!(result.is_error, Some(true), "{tool} {filter}");
            let message = text(&result);
            assert!(message.contains("`jq`"), "{tool} {filter}: {message}");
            assert!(message.contains(needle), "{tool} {filter}: {message}");
        }
    }
}

/// Ошибка выполнения фильтра после изменяющего запроса: агент узнаёт, что запрос выполнен,
/// и не повторяет его.
#[tokio::test]
async fn runtime_error_says_the_request_succeeded() {
    let api = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path(EDITS))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(json!({"id": "e1", "expiryTimeSeconds": "1700000000"})),
        )
        .expect(2)
        .mount(&api)
        .await;
    let server = server(&api.uri(), options());
    let result = server
        .call(
            "create_edit",
            args(json!({"packageName": "com.example.app", "jq": ".id | error"})),
        )
        .await
        .unwrap();
    assert_eq!(result.is_error, Some(true));
    let message = text(&result);
    assert!(message.contains("succeeded (HTTP 200)"), "{message}");
    assert!(message.contains("Do not repeat"), "{message}");

    let result = server
        .call(
            "api_request",
            args(json!({"method": "POST", "path": EDITS, "jq": "error(\"bad\")"})),
        )
        .await
        .unwrap();
    assert_eq!(result.is_error, Some(true));
    let message = text(&result);
    assert!(message.contains("succeeded (HTTP 200)"), "{message}");
    assert!(message.contains("bad"), "{message}");

    // Чтение не изменяет данных: ошибка фильтра без предупреждения о повторе.
    Mock::given(method("GET"))
        .and(path(REVIEWS))
        .respond_with(ResponseTemplate::new(200).set_body_json(reviews(None)))
        .mount(&api)
        .await;
    let result = server
        .call(
            "list_reviews",
            args(json!({"packageName": "com.example.app", "jq": ".reviews | error"})),
        )
        .await
        .unwrap();
    assert_eq!(result.is_error, Some(true));
    let message = text(&result);
    assert!(message.contains("`jq` filter failed"), "{message}");
    assert!(!message.contains("Do not repeat"), "{message}");
}

/// Лимит ответа действует на результат фильтра: большой ответ можно сузить фильтром, а
/// слишком большой результат — ошибка с подсказкой.
#[tokio::test]
async fn size_limit_applies_to_the_filtered_result() {
    let api = MockServer::start().await;
    let big = "x".repeat(300 * 1024);
    Mock::given(method("GET"))
        .and(path(format!("{REVIEWS}/r1")))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "reviewId": "r1", "authorName": "Ann", "comments": [{"userComment": {"text": big}}]
        })))
        .mount(&api)
        .await;
    let server = server(&api.uri(), options());
    let base = json!({"packageName": "com.example.app", "reviewId": "r1"});
    let with = |jq: &str| {
        let mut value = base.clone();
        value["jq"] = json!(jq);
        args(value)
    };
    let result = server.call("get_review", args(base.clone())).await.unwrap();
    assert_eq!(result.is_error, Some(true));
    assert!(text(&result).contains("`jq`"), "{}", text(&result));

    let result = server
        .call("get_review", with(".authorName"))
        .await
        .unwrap();
    assert_eq!(result.is_error, Some(false), "{}", text(&result));
    assert_eq!(text(&result), r#""Ann""#);

    let result = server
        .call("get_review", with(".comments[0].userComment.text"))
        .await
        .unwrap();
    assert_eq!(result.is_error, Some(true));
    assert!(
        text(&result).contains("filtered result"),
        "{}",
        text(&result)
    );
}

/// Не-JSON ответ возвращается без фильтра, с пояснением.
#[tokio::test]
async fn non_json_response_is_returned_unfiltered() {
    let api = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path(REVIEWS))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("content-type", "text/plain")
                .set_body_string("plain text"),
        )
        .mount(&api)
        .await;
    let server = server(&api.uri(), options());
    let result = server
        .call(
            "api_request",
            args(json!({"method": "GET", "path": REVIEWS, "jq": ".reviews"})),
        )
        .await
        .unwrap();
    assert_eq!(result.is_error, Some(false), "{}", text(&result));
    assert!(text(&result).contains("plain text"), "{}", text(&result));
    assert!(text(&result).contains("not applied"), "{}", text(&result));
}

/// Фильтр видит ответ уже без токена клиента и не может его восстановить.
#[tokio::test]
async fn filter_sees_scrubbed_response() {
    let api = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path(REVIEWS))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "reviews": [{"reviewId": "r1", "authorName": common::TOKEN}]
        })))
        .mount(&api)
        .await;
    let server = server(&api.uri(), options());
    let result = server
        .call(
            "list_reviews",
            args(json!({
                "packageName": "com.example.app",
                "jq": ".reviews[0].authorName | explode | reverse | implode"
            })),
        )
        .await
        .unwrap();
    assert_eq!(result.is_error, Some(false), "{}", text(&result));
    let reversed: String = common::TOKEN.chars().rev().collect();
    assert!(!text(&result).contains(&reversed), "{}", text(&result));
}
