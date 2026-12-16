use super::DesktopMcpTransport;
use lingxi_core::host::{McpTransport, McpTransportKind};
use std::sync::Arc;

/// Compile-time coverage for the production composition boundary. The
/// target-specific concrete value must implement both registry traits and
/// must be the platform selected by the current target.
#[test]
fn desktop_mcp_transport_is_target_specific_and_dual_wired() {
    let transport = Arc::new(DesktopMcpTransport::new());
    #[cfg(unix)]
    let _: &platform_posix::PosixMcpTransport = &transport;
    #[cfg(windows)]
    let _: &platform_windows::WindowsMcpTransport = &*transport;

    let kinds = transport.supported_transports();
    assert!(kinds.contains(&McpTransportKind::Stdio));
    assert!(kinds.contains(&McpTransportKind::Sse));
    assert!(kinds.contains(&McpTransportKind::Http));
    #[cfg(windows)]
    {
        assert!(kinds.contains(&McpTransportKind::SseIde));
        assert!(kinds.contains(&McpTransportKind::WsIde));
    }

    let _: Arc<dyn McpTransport> = transport.clone();
    let _: Arc<dyn mcp::RawConnectionProvider> = transport;
}

#[tokio::test]
async fn abandoned_startup_releases_the_reconnect_registry() {
    let registry = Arc::new(mcp::McpRegistry::new(Arc::new(DesktopMcpTransport::new())));
    let weak = Arc::downgrade(&registry);
    {
        let _worker = super::start_mcp_reconnect_worker(registry);
        tokio::task::yield_now().await;
        assert!(weak.upgrade().is_some());
        // Simulate returning from startup before lifecycle handoff.
    }
    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        while weak.upgrade().is_some() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("a failed startup must not retain the MCP registry");
}
