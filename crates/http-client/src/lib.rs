//! Shared pure-Rust HTTP transport (`reqwest` + `rustls-tls`).
//!
//! Single source of truth for the production [`lingxi_core::host::http::HttpTransport`]
//! used by every host (desktop, windows, mobile). Replaces the formerly
//! duplicated `platforms/{common,windows,posix}` copies.

mod mcp_system_roots;
pub mod reqwest_http;
mod tls_config;

pub use reqwest_http::ReqwestHttp;
pub use tls_config::prewarm_native_roots;

/// Apply the shared process TLS trust and client identity configuration.
///
/// General HTTP/provider clients retain their environment-based CA roots and
/// mTLS settings, including branded environment aliases.
#[must_use]
pub fn configure_client_tls(
    builder: lingxi_llm_client::transport::http_backend::ClientBuilder,
) -> lingxi_llm_client::transport::http_backend::ClientBuilder {
    tls_config::TlsSettings::from_env().apply_to_builder(builder)
}

/// Apply MCP's explicit OS-store trust policy and shared client identity.
///
/// Native MCP uses the runtime's system store and `NODE_EXTRA_CA_CERTS`.
/// Direct MCP trust ignores OpenSSL path overrides; the agent-proxy fallback
/// independently applies its explicit `SSL_CERT_FILE` bundle.
/// This per-client policy leaves ordinary HTTP/provider TLS behavior intact.
#[must_use]
pub fn configure_mcp_client_tls(
    builder: lingxi_llm_client::transport::http_backend::ClientBuilder,
) -> lingxi_llm_client::transport::http_backend::ClientBuilder {
    tls_config::TlsSettings::from_env().apply_to_mcp_builder(builder)
}

mod monitor_websocket;
mod native_proxy;
mod provider_connect;

/// Construct provider networking using the SDK; general-purpose HTTP stays separate.
pub fn provider_transport(
) -> Result<lingxi_llm_client::HttpTransport, lingxi_llm_client::protocol::LlmError> {
    let tls = tls_config::TlsSettings::from_env();
    build_provider_transport(None, tls)
}

/// Construct provider networking with a second, request-scoped Native Claude
/// proxy pool. The default pool retains reqwest's existing proxy behavior for
/// every other provider; the SDK selects the Native pool only for first-party
/// Claude/Foundry requests.
pub fn provider_transport_with_proxy_auth_helper(
    helper: std::sync::Arc<dyn lingxi_llm_client::transport::ProxyAuthHelper>,
) -> Result<lingxi_llm_client::HttpTransport, lingxi_llm_client::protocol::LlmError> {
    let tls = tls_config::TlsSettings::from_env();
    build_provider_transport(Some(helper), tls)
}

fn build_provider_transport(
    helper: Option<std::sync::Arc<dyn lingxi_llm_client::transport::ProxyAuthHelper>>,
    tls: tls_config::TlsSettings,
) -> Result<lingxi_llm_client::HttpTransport, lingxi_llm_client::protocol::LlmError> {
    let configure = |builder: lingxi_llm_client::transport::http_backend::ClientBuilder| {
        tls.apply_to_builder(builder)
            .connector_layer(tower::layer::layer_fn(provider_connect::ProviderConnect))
    };
    // Keep the SDK's connection budget for both pools. Cold proxy and TLS
    // handshakes can exceed the general HTTP client's 10s limit. A shorter
    // request deadline still wins, and no model request is replayed.
    lingxi_llm_client::HttpTransport::with_read_timeout_and_native_proxy(
        None,
        helper,
        configure,
        |builder, helper| native_proxy::install_process_proxy(configure(builder), helper),
    )
}
