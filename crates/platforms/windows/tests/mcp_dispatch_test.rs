//! Mirrors posix `mcp_dispatch_test.rs` against `WindowsMcpTransport`.
//!
//! Verifies that `WindowsMcpTransport::connect` dispatches `Sse` and `Http`
//! specs to the shared connectors rather than returning
//! `UnsupportedTransport`.

use lingxi_core::host::{McpError, McpHeaders, McpTransport, McpTransportKind, McpTransportSpec};
use platform_windows::WindowsMcpTransport;

#[tokio::test]
async fn connect_sse_does_not_return_unsupported_transport() {
    let t = WindowsMcpTransport::new();
    let spec = McpTransportSpec::Sse {
        url: "http://127.0.0.1:1/never-listens".into(),
        headers: McpHeaders::new(),
        headers_helper: None,
        oauth: None,
    };
    let err = t.connect(&spec).await.expect_err("should fail to connect");
    assert!(
        !matches!(err, McpError::UnsupportedTransport(_)),
        "expected Connection error, got {err:?}"
    );
}

#[tokio::test]
async fn connect_http_does_not_return_unsupported_transport() {
    // `connect_http` is lazy: it spins up the POST writer task and returns
    // `Ok(Connection)` without doing any I/O. The dispatch test therefore
    // accepts either a successful `connect` OR an error that is NOT
    // `UnsupportedTransport` — both prove the Http arm routes to the shared
    // connector rather than short-circuiting to the unsupported fallthrough.
    let t = WindowsMcpTransport::new();
    let spec = McpTransportSpec::Http {
        url: "http://127.0.0.1:1/never-listens".into(),
        headers: McpHeaders::new(),
        headers_helper: None,
        oauth: None,
    };
    if let Err(McpError::UnsupportedTransport(k)) = t.connect(&spec).await {
        panic!("Http arm should not return UnsupportedTransport({k:?})");
    }
}

#[test]
fn supported_transports_includes_sse_and_http() {
    let t = WindowsMcpTransport::new();
    let kinds = t.supported_transports();
    assert!(kinds.contains(&McpTransportKind::Sse));
    assert!(kinds.contains(&McpTransportKind::Http));
}

#[path = "../../posix/tests/support/mod.rs"]
mod support;

#[tokio::test]
async fn windows_stdio_registry_discovers_calls_and_releases_echo_server() {
    use lingxi_core::types::utf16_json::Utf16JsonProjection;
    use std::sync::Arc;
    let transport = Arc::new(WindowsMcpTransport::new());
    let registry = mcp::McpRegistry::with_raw_conn(transport.clone(), transport);
    let config = mcp::json_config::parse_mcp_json_string(
        &serde_json::json!({"mcpServers":{"fixture":{"command":support::mock_stdio_mcp_bin()}}})
            .to_string(),
        mcp::ConfigScope::Settings(lingxi_core::types::SettingsScope::Project),
    )
    .unwrap()
    .pop()
    .unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(20), async {
        registry.connect(config).await.unwrap();
        assert_eq!(registry.servers_with_tools().await, vec!["fixture"]);
        let input = Utf16JsonProjection::parse(r#"{"text":"roundtrip"}"#).unwrap();
        let result = registry
            .call_tool_with_auth_retry("fixture", "mcp__fixture__echo", input, None, None)
            .await
            .unwrap();
        assert!(!result.is_error);
        registry.disconnect("fixture").await.unwrap();
        assert!(registry.servers_with_tools().await.is_empty());
    })
    .await
    .expect("stdio handshake, call and teardown must finish");
}
