//! Shared desktop transport with a platform-specific public name.
pub use platform_common::mcp_desktop::{
    connect_ws, spawn_stdio, spawn_stdio_with_handles, DesktopMcpTransport as WindowsMcpTransport,
    McpTransportError, StdioHandles, WsConnectError, AUTH_HEADER_NAME, WS_SUBPROTOCOL,
};
