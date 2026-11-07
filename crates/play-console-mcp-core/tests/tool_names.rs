//! Имена инструментов укладываются в лимит клиентов: `mcp__<server>__<tool>` не длиннее 64
//! символов при имени сервера до 17 (`play-console`, `gplay-<profile>`) и имени инструмента
//! до 40.

use std::collections::BTreeSet;

use play_console_api::spec;
use play_console_mcp_core::registry::MAX_TOOL_NAME_LEN;
use play_console_mcp_core::{ServerOptions, ToolRegistry};

/// Самое длинное допустимое имя сервера в MCP-клиенте.
const MAX_SERVER_NAME_LEN: usize = 17;

fn valid(name: &str) -> bool {
    name.chars().next().is_some_and(|c| c.is_ascii_lowercase())
        && name
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_')
}

#[test]
fn operation_names_fit_client_limits() {
    let mut seen = BTreeSet::new();
    for op in spec::operations() {
        assert!(
            op.tool_name.len() <= MAX_TOOL_NAME_LEN,
            "{} is longer than {MAX_TOOL_NAME_LEN}",
            op.tool_name
        );
        assert!(valid(op.tool_name), "{}", op.tool_name);
        assert!(seen.insert(op.tool_name), "{} twice", op.tool_name);
        let full = format!("mcp__{}__{}", "x".repeat(MAX_SERVER_NAME_LEN), op.tool_name);
        assert!(full.len() <= 64, "{full}");
    }
}

#[test]
fn registered_names_fit_client_limits() {
    let registry = ToolRegistry::new(&ServerOptions {
        max_access: play_console_api::AccessLevel::Destructive,
        toolsets: Some(vec!["all".into()]),
        ..ServerOptions::default()
    })
    .unwrap();
    assert!(!registry.is_empty());
    let mut seen = BTreeSet::new();
    for tool in registry.iter() {
        let name = tool.tool.name.as_ref();
        assert!(name.len() <= MAX_TOOL_NAME_LEN && valid(name), "{name}");
        assert!(seen.insert(name.to_owned()), "{name} twice");
    }
    // Все операции (включая загрузку и скачивание файлов) и все составные инструменты.
    let composite = play_console_mcp_core::composite::all();
    assert_eq!(
        registry.len(),
        spec::operations().len() + composite.len() + 2,
        "операции, составные, api_search и api_request"
    );
    for name in [
        "create_account_custom_app",
        "upload_edit_image",
        "upload_edit_bundle",
        "upload_internal_sharing_apk",
        "download_generated_apk",
        "bundle_upload",
        "release_manage",
        "api_search",
        "api_request",
    ] {
        assert!(registry.get(name).is_some(), "{name} is not registered");
    }
    for tool in &composite {
        assert!(registry.get(tool.name).is_some(), "{}", tool.name);
    }
}
