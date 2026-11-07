//! Общее для интеграционных тестов ядра: сервер с заранее известным токеном против
//! `wiremock` (хосты сервисов Google подменяются адресами моков) и MCP-клиент `rmcp` поверх
//! `tokio::io::duplex`. Сеть, ключи и системный keychain не используются.

#![allow(dead_code)]

use std::sync::Arc;
use std::time::Duration;

use play_console_api::executor::{ApiClient, ClientConfig, ServiceHosts};
use play_console_api::external::ExternalClient;
use play_console_api::oauth::StaticToken;
use play_console_mcp_core::composite::testing::MemoryVault;
use play_console_mcp_core::{FilePolicy, PlayConsoleServer, ServerOptions, Services};
use rmcp::model::{CallToolRequestParams, CallToolResult, ContentBlock};
use rmcp::service::RunningService;
use rmcp::{RoleClient, ServiceExt};
use serde_json::Value;

/// Токен, который тестовый клиент отправляет в `Authorization`.
pub const TOKEN: &str = "ya29.test-access-token-0123456789";

/// Настройки клиента API с хостами сервисов `hosts` и без повторов.
pub fn client_config(hosts: ServiceHosts, max_response_bytes: usize) -> ClientConfig {
    let mut config = ClientConfig::new(Some(Arc::new(StaticToken::new(TOKEN)))).unwrap();
    config.services = hosts;
    config.max_response_bytes = max_response_bytes;
    config.retry.max_retries = 0;
    config
}

/// Сервер с политикой файлов `files` и хранилищем секретов в памяти.
pub fn server_with_files(
    hosts: ServiceHosts,
    options: ServerOptions,
    files: FilePolicy,
) -> PlayConsoleServer {
    let api = ApiClient::new(client_config(hosts, 256 * 1024)).unwrap();
    let external = ExternalClient::new(Duration::from_secs(5), 1024 * 1024)
        .unwrap()
        .allow_loopback_http();
    PlayConsoleServer::new(
        Services {
            api,
            external,
            vault: Arc::new(MemoryVault::default()),
        },
        options,
        files,
    )
    .unwrap()
}

/// Сервер без разрешённых каталогов для файлов.
pub fn server_with_hosts(hosts: ServiceHosts, options: ServerOptions) -> PlayConsoleServer {
    server_with_files(hosts, options, FilePolicy::new(&[]).unwrap())
}

/// Сервер, у которого все сервисы Google на одном адресе `base_url`.
pub fn server(base_url: &str, options: ServerOptions) -> PlayConsoleServer {
    server_with_hosts(ServiceHosts::all_at(base_url).unwrap(), options)
}

/// MCP-сессия с сервером в памяти.
pub async fn connect(server: PlayConsoleServer) -> RunningService<RoleClient, ()> {
    let (server_io, client_io) = tokio::io::duplex(4 * 1024 * 1024);
    tokio::spawn(async move {
        let running = server.serve(server_io).await.unwrap();
        let _ = running.waiting().await;
    });
    ().serve(client_io).await.unwrap()
}

pub fn args(value: Value) -> serde_json::Map<String, Value> {
    match value {
        Value::Object(map) => map,
        other => panic!("не объект: {other}"),
    }
}

pub async fn call(
    client: &RunningService<RoleClient, ()>,
    name: &str,
    arguments: Value,
) -> CallToolResult {
    client
        .call_tool(CallToolRequestParams::new(name.to_owned()).with_arguments(args(arguments)))
        .await
        .unwrap()
}

pub fn text(result: &CallToolResult) -> String {
    result
        .content
        .iter()
        .filter_map(|block: &ContentBlock| block.as_text().map(|text| text.text.clone()))
        .collect::<Vec<_>>()
        .join("\n")
}

pub fn json_of(result: &CallToolResult) -> Value {
    let text = text(result);
    serde_json::from_str(&text).unwrap_or_else(|err| panic!("не JSON ({err}): {text}"))
}
