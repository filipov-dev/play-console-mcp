//! Промпты через MCP-клиент `rmcp`: capability, `prompts/list` и `prompts/get` с проверкой
//! аргументов. Запросов к API нет.

mod common;

use common::{args, connect, server};
use play_console_mcp_core::{ServerOptions, prompts};
use rmcp::model::GetPromptRequestParams;
use serde_json::json;

#[tokio::test]
async fn prompts_are_listed_and_rendered() {
    let client = connect(server("http://127.0.0.1:9", ServerOptions::default())).await;
    let info = client.peer_info().unwrap();
    assert!(info.capabilities.prompts.is_some());

    let listed = client.list_all_prompts().await.unwrap();
    let names: Vec<_> = listed.iter().map(|p| p.name.to_string()).collect();
    let expected: Vec<_> = prompts::all().iter().map(|p| p.name.to_string()).collect();
    assert_eq!(names, expected);
    let triage = listed.iter().find(|p| p.name == "triage_reviews").unwrap();
    assert_eq!(triage.title.as_deref(), Some("Triage user reviews"));
    let arguments = triage.arguments.as_ref().unwrap();
    assert_eq!(arguments[0].name, "package_name");
    assert_eq!(arguments[0].required, Some(true));
    assert_eq!(arguments[1].required, Some(false));

    let result = client
        .get_prompt(
            GetPromptRequestParams::new("triage_reviews")
                .with_arguments(args(json!({"package_name": "com.example.app"}))),
        )
        .await
        .unwrap();
    assert!(result.description.is_some());
    let message = serde_json::to_value(&result.messages[0]).unwrap();
    assert_eq!(message["role"], "user");
    let text = message["content"]["text"].as_str().unwrap();
    assert!(text.contains("com.example.app"), "{text}");
    assert!(text.contains("`reply_review`"), "{text}");

    // Без аргументов можно получить промпт, у которого нет обязательных.
    assert!(
        client
            .get_prompt(GetPromptRequestParams::new("monthly_report"))
            .await
            .is_ok()
    );

    for (name, arguments) in [
        ("triage_reviews", json!({})),
        ("triage_reviews", json!({"package_name": "  "})),
        ("triage_reviews", json!({"package_name": "a", "other": "x"})),
        ("listing_update", json!({"package_name": "a"})),
        ("no_such_prompt", json!({})),
    ] {
        let err = client
            .get_prompt(GetPromptRequestParams::new(name).with_arguments(args(arguments)))
            .await;
        assert!(err.is_err(), "{name}");
    }
    client.cancel().await.unwrap();
}

#[tokio::test]
async fn no_prompts_capability_without_prompts() {
    let options = ServerOptions {
        prompts: Vec::new(),
        ..ServerOptions::default()
    };
    let client = connect(server("http://127.0.0.1:9", options)).await;
    let info = client.peer_info().unwrap();
    assert!(info.capabilities.prompts.is_none());
    client.cancel().await.unwrap();
}
