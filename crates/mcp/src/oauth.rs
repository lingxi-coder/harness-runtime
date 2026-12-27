//! OAuth 2.1 Authorization-Code + PKCE handshake for remote (SSE/HTTP) MCP
//! servers.
//!
//! Faithful core port of `claude-code/src/services/mcp/auth.ts` (2466 lines):
//!
//! 1. **Discovery** — RFC 9728 (`/.well-known/oauth-protected-resource`) →
//!    RFC 8414 (`/.well-known/oauth-authorization-server`) to locate the
//!    authorization/token/registration endpoints
//!    (`fetchAuthServerMetadata`, auth.ts:256-311).
//! 2. **Dynamic Client Registration** (RFC 7591, public client) when no
//!    `client_id` is configured (`ClaudeAuthProvider.clientMetadata`,
//!    auth.ts:1417-1437).
//! 3. **PKCE** — `code_verifier`/`code_challenge` (S256) generation.
//! 4. **Loopback callback** — bind `127.0.0.1:{port}`, capture the auth code.
//! 5. **Authorization URL** — built for the host/user to open.
//! 6. **Token exchange** — `authorization_code` grant (form-encoded per
//!    RFC 6749 / the MCP SDK).
//! 7. **Refresh** — `refresh_token` grant, run on token expiry / a 401.
//!
//! Tokens are persisted via `lingxi-secret`'s [`lingxi_core::host::SecureStorage`] seam
//! keyed by a `getServerKey`-equivalent (`name|sha256({type,url,headers})[..16]`,
//! auth.ts:325-341), the inner access/refresh strings wrapped in
//! [`lingxi_core::types::Secret`].
//!
//! The [`OAuthState`] enum models the handshake stages; [`perform_oauth_flow`]
//! drives discovery → (DCR) → PKCE → listener → URL → exchange.
//!
//! **Implemented since the initial port:**
//! - **Token revocation (RFC 7009)** — [`revoke_token`] / [`revoke_server_tokens`]
//!   (port of `revokeToken`/`revokeServerTokens`, auth.ts:365-577), wired into
//!   `McpRegistry::disconnect` (best-effort, refresh-then-access, then always
//!   clear locally). The `preserveStepUpState` re-auth variant (auth.ts:578-617)
//!   is not the logout path and stays residual.
//! - **Step-up scope (403 `insufficient_scope`)** — detection + cached-scope
//!   re-auth + retry in `registry.rs` (port of `wrapFetchWithStepUpDetection` /
//!   `cachedStepUpScope`, auth.ts:1354-1374, 906-935). A structured
//!   403-with-headers path (vs the flattened error string) is a noted residual,
//!   parallel to the existing 401 note.
//! - **XAA cross-app-access (SEP-990)** — the exchange engine + orchestrator
//!   ([`crate::xaa`]) and the `LINGXI_ENABLE_XAA` + `oauth.xaa` gate in
//!   `registry.rs` (port of `xaa.ts` + `performMCPXaaAuth`, auth.ts:847-900).
//!
//! **Residual (noted, not ported):**
//! - The XAA **IdP-login / secret config surface** — `getXaaIdpSettings`,
//!   `acquireIdpIdToken` (the one OIDC browser pop), `discoverOidc`, the
//!   keychain `id_token` cache, the `xaaRefresh` silent path, the AS
//!   `client_secret`/`mcpOAuthClientConfig` config seam, and analytics
//!   (auth.ts:664-744). Supplied via the [`crate::registry::XaaConfigProvider`]
//!   seam; absent it, an XAA-flagged server hard-fails with actionable copy.
//! - CIMD (`client_id_metadata_document`), Slack-style `200`-with-error-body
//!   normalization, cross-process lockfile refresh coordination, and analytics
//!   events.

use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use lingxi_core::host::{Clock, HttpError, HttpTransport, McpTransportSpec};
use lingxi_core::types::{HttpMethod, HttpRequest, Secret};
use rand::Rng;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::sync::Arc;
use std::time::{Duration, SystemTime};
use telemetry::pii::Verified;
use tokio::io::{AsyncBufRead, AsyncBufReadExt};

pub mod callback;
pub(crate) mod retry_storage;
pub(crate) mod schemas;
pub(crate) mod sdk_flow;
pub(crate) mod session;
pub use session::{configure_client_secret, configure_client_secret_source, McpOAuthIdentity};

#[cfg(test)]
#[path = "oauth/native_322_tests.rs"]
mod native_322_tests;

pub use callback::{CallbackError, CallbackListener, CallbackParams};

#[derive(Debug, Clone)]
pub struct McpOAuthTelemetryContext {
    pub transport_type: Verified,
    pub mcp_server_key_hash: Verified,
}

impl McpOAuthTelemetryContext {
    #[must_use]
    pub fn for_server(name: &str, spec: &McpTransportSpec) -> Self {
        Self {
            transport_type: Verified::assert_safe(spec.kind().to_string()),
            mcp_server_key_hash: telemetry_server_key_hash(name, spec),
        }
    }
}

#[must_use]
pub fn telemetry_server_key_hash(name: &str, _spec: &McpTransportSpec) -> Verified {
    // Oracle `tP(name)` is exactly the 12-hex hash of the configured server
    // name. It is deliberately independent of the OAuth credential storage
    // key (`name|configHash`) and therefore stable across URL/header changes.
    telemetry_server_key_hash_for_key(name)
}

#[must_use]
pub fn telemetry_server_key_hash_for_key(key: &str) -> Verified {
    let digest = Sha256::digest(key.as_bytes());
    let mut short = String::with_capacity(12);
    for byte in digest.iter().take(6) {
        use std::fmt::Write as _;
        let _ = write!(&mut short, "{byte:02x}");
    }
    Verified::assert_safe(short)
}

fn new_flow_attempt_id() -> Verified {
    let mut rng = rand::rng();
    let bytes: [u8; 16] = std::array::from_fn(|_| rng.random::<u8>());
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{byte:02x}");
    }
    Verified::assert_safe(out)
}

fn emit_oauth_flow_start(ctx: Option<&McpOAuthTelemetryContext>, flow_attempt_id: &Verified) {
    let Some(ctx) = ctx else { return };
    let payload = telemetry::tengu::mcp::OAuthFlowStartPayload {
        flow_attempt_id: flow_attempt_id.clone(),
        is_oauth_flow: true,
        transport_type: ctx.transport_type.clone(),
        mcp_server_key_hash: ctx.mcp_server_key_hash.clone(),
    };
    telemetry::emit_mcp_oauth_flow_start(&payload);
    #[cfg(test)]
    record_test_oauth_telemetry_event(telemetry::tengu::mcp::OAUTH_FLOW_START, &payload);
}

fn emit_oauth_flow_success(ctx: Option<&McpOAuthTelemetryContext>, flow_attempt_id: &Verified) {
    let Some(ctx) = ctx else { return };
    let payload = telemetry::tengu::mcp::OAuthFlowSuccessPayload {
        flow_attempt_id: flow_attempt_id.clone(),
        transport_type: ctx.transport_type.clone(),
        mcp_server_key_hash: ctx.mcp_server_key_hash.clone(),
    };
    telemetry::emit_mcp_oauth_flow_success(&payload);
    #[cfg(test)]
    record_test_oauth_telemetry_event(telemetry::tengu::mcp::OAUTH_FLOW_SUCCESS, &payload);
}

fn emit_oauth_flow_error(
    ctx: Option<&McpOAuthTelemetryContext>,
    flow_attempt_id: &Verified,
    err: &OAuthError,
) {
    let Some(ctx) = ctx else { return };
    let (reason, error_code, http_status) = oauth_flow_error_fields(err);
    let payload = telemetry::tengu::mcp::OAuthFlowErrorPayload {
        flow_attempt_id: flow_attempt_id.clone(),
        reason: Verified::assert_safe(reason.to_string()),
        error_code: error_code.map(|code| Verified::assert_safe(code.to_string())),
        http_status,
        transport_type: ctx.transport_type.clone(),
        mcp_server_key_hash: ctx.mcp_server_key_hash.clone(),
    };
    telemetry::emit_mcp_oauth_flow_error(&payload);
    #[cfg(test)]
    record_test_oauth_telemetry_event(telemetry::tengu::mcp::OAUTH_FLOW_ERROR, &payload);
}

fn oauth_flow_error_fields(err: &OAuthError) -> (&'static str, Option<&'static str>, Option<u16>) {
    let message = err.to_string();
    let status = message
        .split_whitespace()
        .find_map(|part| part.parse::<u16>().ok())
        .filter(|status| (100..=599).contains(status));
    match err {
        OAuthError::Discovery(_) => ("discovery_failed", None, status),
        OAuthError::Registration(_) => ("dcr_failed", None, status),
        OAuthError::RegistrationHtml(status) => ("dcr_failed", None, Some(*status)),
        OAuthError::Callback(message) if message.contains("timed out") => ("timeout", None, None),
        OAuthError::Callback(message) if message.contains("state mismatch") => {
            ("state_mismatch", None, None)
        }
        OAuthError::Callback(message) if message.contains("authorization server returned") => {
            ("provider_denied", None, None)
        }
        OAuthError::Callback(message)
            if message.contains("already in use")
                || message.contains("EADDRINUSE")
                || message.contains("No available port")
                || message.contains("bind failed")
                || message.contains("callback server failed") =>
        {
            ("port_unavailable", None, None)
        }
        OAuthError::Callback(_) => ("cancelled", None, None),
        OAuthError::Token(message) => {
            let error_code = if message.contains("invalid_client") {
                Some("invalid_client")
            } else if message.contains("unauthorized_client") {
                Some("unauthorized_client")
            } else {
                None
            };
            ("token_exchange_failed", error_code, status)
        }
        OAuthError::RefreshRejected(_) => ("token_exchange_failed", Some("invalid_grant"), None),
    }
}

pub fn emit_oauth_browser_open(
    ctx: &McpOAuthTelemetryContext,
    success: bool,
    headless: bool,
    platform: &str,
) {
    let payload = telemetry::tengu::mcp::OAuthBrowserOpenPayload {
        success,
        headless,
        platform: Verified::assert_safe(platform.to_string()),
        transport_type: ctx.transport_type.clone(),
        mcp_server_key_hash: ctx.mcp_server_key_hash.clone(),
    };
    telemetry::emit_mcp_oauth_browser_open(&payload);
    #[cfg(test)]
    record_test_oauth_telemetry_event(telemetry::tengu::mcp::OAUTH_BROWSER_OPEN, &payload);
}

pub fn emit_auth_config_authenticate(ctx: &McpOAuthTelemetryContext, was_authenticated: bool) {
    let payload = telemetry::tengu::mcp::AuthConfigAuthenticatePayload {
        was_authenticated,
        transport_type: ctx.transport_type.clone(),
        mcp_server_key_hash: ctx.mcp_server_key_hash.clone(),
    };
    telemetry::emit_mcp_auth_config_authenticate(&payload);
    #[cfg(test)]
    record_test_oauth_telemetry_event(telemetry::tengu::mcp::AUTH_CONFIG_AUTHENTICATE, &payload);
}

pub fn emit_auth_config_clear(ctx: &McpOAuthTelemetryContext) {
    let payload = telemetry::tengu::mcp::AuthConfigClearPayload {
        transport_type: ctx.transport_type.clone(),
        mcp_server_key_hash: ctx.mcp_server_key_hash.clone(),
    };
    telemetry::emit_mcp_auth_config_clear(&payload);
    #[cfg(test)]
    record_test_oauth_telemetry_event(telemetry::tengu::mcp::AUTH_CONFIG_CLEAR, &payload);
}

pub fn emit_oauth_refresh_success(ctx: &McpOAuthTelemetryContext) {
    let payload = telemetry::tengu::mcp::OAuthRefreshSuccessPayload {
        transport_type: ctx.transport_type.clone(),
        mcp_server_key_hash: ctx.mcp_server_key_hash.clone(),
    };
    telemetry::emit_mcp_oauth_refresh_success(&payload);
    #[cfg(test)]
    record_test_oauth_telemetry_event(telemetry::tengu::mcp::OAUTH_REFRESH_SUCCESS, &payload);
}

pub fn emit_oauth_refresh_failure(ctx: &McpOAuthTelemetryContext, reason: &str) {
    let payload = telemetry::tengu::mcp::OAuthRefreshFailurePayload {
        transport_type: ctx.transport_type.clone(),
        mcp_server_key_hash: ctx.mcp_server_key_hash.clone(),
        reason: Verified::assert_safe(reason.to_string()),
    };
    telemetry::emit_mcp_oauth_refresh_failure(&payload);
    #[cfg(test)]
    record_test_oauth_telemetry_event(telemetry::tengu::mcp::OAUTH_REFRESH_FAILURE, &payload);
}

pub fn emit_oauth_token_persist_failed(ctx: &McpOAuthTelemetryContext, reason: &str) {
    let payload = telemetry::tengu::mcp::OAuthTokenPersistFailedPayload {
        transport_type: ctx.transport_type.clone(),
        mcp_server_key_hash: ctx.mcp_server_key_hash.clone(),
        reason: Verified::assert_safe(reason.to_string()),
    };
    telemetry::emit_mcp_oauth_token_persist_failed(&payload);
    #[cfg(test)]
    record_test_oauth_telemetry_event(telemetry::tengu::mcp::OAUTH_TOKEN_PERSIST_FAILED, &payload);
}

/// Timeout for the discovery / DCR / token-exchange / refresh POSTs. Mirrors
/// claude-code's 15-second auth-request deadline.
const OAUTH_HTTP_TIMEOUT: Duration = Duration::from_secs(15);

/// Upper bound on the browser-authorization (loopback callback) wait in the
/// non-interactive (auto-browser) flow. Mirrors claude-code's browser-auth
/// deadline ("The browser authorization timed out after 5 minutes."). Without
/// it the callback `accept()` waits forever — and, on the MCP connect path,
/// holds the per-server lifecycle lock for that whole time (the connect
/// MCP_TIMEOUT covers only transport connect/initialize, not the OAuth stage),
/// blocking every other lifecycle op for that server.
const OAUTH_CALLBACK_TIMEOUT: Duration = Duration::from_secs(300);

/// Stages of the OAuth handshake.
///
/// `Secret<T>` deliberately does not implement `Clone`, so neither does
/// `OAuthState`; the registry holds the value behind an `RwLock` and
/// moves between variants when a transition happens.
#[derive(Debug)]
pub enum OAuthState {
    /// Local PKCE pair generated, listener about to start.
    Initiated {
        /// Loopback port the callback listener will bind to.
        callback_port: u16,
        /// PKCE code verifier.
        code_verifier: String,
        /// CSRF state token.
        state_token: String,
    },
    /// Listening on the loopback callback URL for the auth code.
    AwaitingCallback {
        /// Loopback port the callback listener is bound to.
        callback_port: u16,
        /// PKCE code verifier carried forward to token exchange.
        code_verifier: String,
        /// CSRF state token that must match the redirect.
        state_token: String,
        /// Authorization URL shown to the user.
        auth_url: String,
    },
    /// Exchanging the received code for tokens.
    ExchangingCode {
        /// Authorization code returned by the redirect.
        code: String,
    },
    /// Tokens acquired and ready for use.
    Authenticated {
        /// Bearer access token.
        access_token: lingxi_core::types::Secret<String>,
        /// Optional long-lived refresh token.
        refresh_token: Option<lingxi_core::types::Secret<String>>,
        /// Expiry of the current access token.
        expires_at: OAuthExpiry,
    },
    /// Refreshing the access token using the refresh token.
    Refreshing {
        /// Refresh token being exchanged.
        refresh_token: lingxi_core::types::Secret<String>,
    },
}

/// Expiry carrier with the same three storage states as the Native provider:
/// an omitted/undefined value, explicit JSON null, or a JavaScript Number in
/// epoch milliseconds. `Number` intentionally retains infinities while live;
/// JSON serialization turns them into `null`, matching `JSON.stringify`.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub enum OAuthExpiry {
    /// `expires_in` was omitted and the Native `expiresAt` property is absent.
    #[default]
    Undefined,
    /// The persisted Native value was JSON null (including a serialized infinity).
    Null,
    /// Native epoch-millisecond Number; may be non-finite only before persistence.
    Number(f64),
}

impl OAuthExpiry {
    fn is_undefined(&self) -> bool {
        matches!(self, Self::Undefined)
    }

    pub fn from_expires_in(base: SystemTime, seconds: f64) -> Self {
        Self::Number(date_now_millis(base) + seconds * 1000.0)
    }

    /// Represent an existing host clock instant as Native's epoch-millisecond
    /// expiry number (used for XAA's existing no-expiry lifecycle policy).
    pub fn from_system_time(time: SystemTime) -> Self {
        Self::Number(date_now_millis(time))
    }

    /// Native computes `(expiresAt - Date.now()) / 1000`; null participates as
    /// zero, while an absent property leaves the remaining time undefined.
    pub fn remaining_seconds(self, now: SystemTime) -> Option<f64> {
        match self {
            Self::Undefined => None,
            Self::Null => Some(-date_now_millis(now) / 1000.0),
            Self::Number(expires_at_millis) => {
                Some((expires_at_millis - date_now_millis(now)) / 1000.0)
            }
        }
    }

    /// A credential-store reread is a winner only with a usable access token
    /// and no expiry or more than 300 seconds remaining.
    pub fn is_fresh_refresh_winner(self, now: SystemTime) -> bool {
        match self {
            Self::Undefined | Self::Null => true,
            Self::Number(_) => self
                .remaining_seconds(now)
                .is_some_and(|remaining| remaining > 300.0),
        }
    }
}

impl Serialize for OAuthExpiry {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        match self {
            Self::Undefined | Self::Null => serializer.serialize_none(),
            Self::Number(value) => {
                let projection =
                    lingxi_core::types::utf16_json::Utf16JsonProjection::from_serde_value(
                        &serde_json::json!(value),
                    )
                    .map_err(serde::ser::Error::custom)?;
                lingxi_core::types::utf16_json::raw_json_serde::serialize(&projection, serializer)
            }
        }
    }
}

impl<'de> Deserialize<'de> for OAuthExpiry {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        struct ExpiryVisitor;

        impl<'de> serde::de::Visitor<'de> for ExpiryVisitor {
            type Value = OAuthExpiry;

            fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                formatter.write_str("null or an epoch-millisecond number")
            }

            fn visit_unit<E>(self) -> Result<Self::Value, E>
            where
                E: serde::de::Error,
            {
                Ok(OAuthExpiry::Null)
            }

            fn visit_none<E>(self) -> Result<Self::Value, E>
            where
                E: serde::de::Error,
            {
                Ok(OAuthExpiry::Null)
            }

            fn visit_some<D>(self, deserializer: D) -> Result<Self::Value, D::Error>
            where
                D: serde::Deserializer<'de>,
            {
                deserializer.deserialize_any(self)
            }

            fn visit_i64<E>(self, value: i64) -> Result<Self::Value, E>
            where
                E: serde::de::Error,
            {
                Ok(OAuthExpiry::Number(value as f64))
            }

            fn visit_u64<E>(self, value: u64) -> Result<Self::Value, E>
            where
                E: serde::de::Error,
            {
                Ok(OAuthExpiry::Number(value as f64))
            }

            fn visit_f64<E>(self, value: f64) -> Result<Self::Value, E>
            where
                E: serde::de::Error,
            {
                Ok(OAuthExpiry::Number(value))
            }
        }

        deserializer.deserialize_option(ExpiryVisitor)
    }
}

fn date_now_millis(time: SystemTime) -> f64 {
    match time.duration_since(SystemTime::UNIX_EPOCH) {
        Ok(duration) => duration.as_millis() as f64,
        Err(before_epoch) => -(before_epoch.duration().as_millis() as f64),
    }
}

/// OAuth-flow failures.
#[derive(Debug, thiserror::Error)]
pub enum OAuthError {
    /// `.well-known` discovery failed (network, status, parse, or no AS found).
    #[error("oauth discovery failed: {0}")]
    Discovery(String),
    /// Dynamic client registration (RFC 7591) failed.
    #[error("oauth client registration failed: {0}")]
    Registration(String),
    /// A gateway or login page is not a DCR response. Never retain its body.
    #[error("Sign-in unavailable (HTTP {0}). Check your proxy or firewall, or {advice}.", advice = registration_advice(*.0))]
    RegistrationHtml(u16),
    /// Loopback callback failed (bind, parse, or state mismatch).
    #[error("oauth callback failed: {0}")]
    Callback(String),
    /// Token exchange / refresh against the authorization server failed.
    #[error("oauth token request failed: {0}")]
    Token(String),
    /// Stored `refresh_token` was rejected (`invalid_grant`); re-auth required.
    #[error("oauth refresh rejected: {0}")]
    RefreshRejected(String),
}

fn registration_advice(status: u16) -> &'static str {
    if status == 429 || status >= 500 {
        "try again later"
    } else {
        "ask the server's owner"
    }
}

fn registration_is_html(resp: &lingxi_core::types::HttpResponse) -> bool {
    if resp.headers.iter().any(|(name, value)| {
        name.eq_ignore_ascii_case("content-type")
            && value
                .split(';')
                .next()
                .is_some_and(|mime| mime.trim().eq_ignore_ascii_case("text/html"))
    }) {
        return true;
    }
    // Some proxies send a branded HTML error with a missing or incorrect MIME type.
    // Leave structured OAuth error JSON on the normal sanitization path.
    let body = resp.body.trim_start();
    if body.starts_with(['{', '[']) {
        return false;
    }
    let prefix = body
        .chars()
        .take(512)
        .collect::<String>()
        .to_ascii_lowercase();
    prefix.contains("<!doctype html") || prefix.contains("<html") || prefix.contains("<body")
}

impl OAuthError {
    pub(crate) fn is_registration_rejection(&self) -> bool {
        matches!(self, Self::Registration(_))
            || matches!(self, Self::RegistrationHtml(status) if *status < 500 && *status != 429)
    }
}

/// Which Native credential fields are cleared after a terminal refresh error.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CredentialInvalidation {
    /// Clear access and refresh tokens, retaining client information.
    Tokens,
    /// Clear access/refresh tokens and client information.
    All,
}

pub(crate) fn refresh_credential_invalidation(
    error: &OAuthError,
) -> Option<CredentialInvalidation> {
    match error {
        OAuthError::RefreshRejected(_) => Some(CredentialInvalidation::Tokens),
        OAuthError::Token(message) => match oauth_error_code(message).as_deref() {
            Some("invalid_client" | "unauthorized_client") => Some(CredentialInvalidation::All),
            _ => None,
        },
        _ => None,
    }
}

impl From<OAuthError> for lingxi_core::host::McpError {
    fn from(e: OAuthError) -> Self {
        lingxi_core::host::McpError::OAuth(e.to_string().into())
    }
}

impl From<CallbackError> for OAuthError {
    fn from(e: CallbackError) -> Self {
        OAuthError::Callback(e.to_string())
    }
}

// ---------------------------------------------------------------------------
// PKCE (RFC 7636) — copied from anthropic-oauth/src/pkce.rs.
// ---------------------------------------------------------------------------

/// Generate a `(code_verifier, code_challenge)` pair (S256, URL-safe base64,
/// no padding). The challenge goes in the authorize URL; the verifier is held
/// by the client and supplied at the token-exchange step.
#[must_use]
pub fn generate_pkce() -> (String, String) {
    let mut rng = rand::rng();
    let bytes: [u8; 43] = std::array::from_fn(|_| rng.random::<u8>());
    pkce_from_random_bytes(&bytes)
}

fn pkce_from_random_bytes(bytes: &[u8; 43]) -> (String, String) {
    // Native's shipped generator draws 43 bytes and indexes the RFC7636
    // alphabet with byte %66, rather than base64-encoding 32 random bytes.
    const ALPHABET: &[u8; 66] =
        b"abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789-._~";
    let verifier: String = bytes
        .iter()
        .map(|byte| char::from(ALPHABET[usize::from(*byte) % 66]))
        .collect();
    let mut h = Sha256::new();
    h.update(verifier.as_bytes());
    let challenge = URL_SAFE_NO_PAD.encode(h.finalize());

    (verifier, challenge)
}

/// Generate a 32-byte CSRF state token, base64url-encoded (no padding). Sent
/// in the authorize URL and validated against the redirect callback's `state`.
#[must_use]
pub fn generate_state_token() -> String {
    let mut rng = rand::rng();
    let bytes: [u8; 32] = std::array::from_fn(|_| rng.random::<u8>());
    URL_SAFE_NO_PAD.encode(bytes)
}

// ---------------------------------------------------------------------------
// Discovery (RFC 9728 → RFC 8414).
// ---------------------------------------------------------------------------

/// `.well-known/oauth-protected-resource` body (RFC 9728). `authorization_servers`
/// (the first entry is the AS issuer URL) drives RFC 8414 discovery;
/// `resource` (the protected-resource identifier the document echoes back) is
/// checked against the server URL actually being connected to — §24c,
/// `validate_resource_indicator` below.
#[derive(Debug, Deserialize)]
struct ProtectedResourceMetadata {
    #[serde(default)]
    authorization_servers: Vec<String>,
    #[serde(default)]
    scopes_supported: Option<Vec<String>>,
    /// RFC 9728 `resource` — REQUIRED, matching the oracle's PRM schema
    /// `Wot=Ia({resource:pe().url(), authorization_servers:...optional(), …})`
    /// (@181753670): `resource` alone carries no `.optional()`, so
    /// `Wot.parse` THROWS on a document that omits it. `Hxt` swallows that
    /// throw (`catch(o){if(o instanceof TypeError)throw o}`), leaving the
    /// resource metadata undefined and falling back to the MCP server's own
    /// origin as the authorization server.
    ///
    /// Modelling it as optional-and-skip-validation was not merely
    /// permissive: it let a `WWW-Authenticate: resource_metadata="…"`
    /// challenge point at a document with no `resource` at all, whose
    /// `authorization_servers[0]` was then trusted un-validated for RFC 8414
    /// discovery and the interactive PKCE flow. Declaring it required makes
    /// serde reject such a document, so `discover_auth_server_metadata`'s
    /// `if let Ok(pr)` skips the whole block exactly as the oracle does.
    resource: String,
}

/// A `WWW-Authenticate` challenge's parsed fields (RFC 9728's
/// `resource_metadata` param + RFC 6750's `scope`/`error`/`error_description`).
/// Oracle `Be`/`H0e` (auth.ts, @182022194 / @182113452): fields are extracted
/// ONLY when the challenge's auth-scheme token is (case-insensitively)
/// `Bearer` and something follows it — any other scheme, or a bare `Bearer`
/// with nothing after it, yields every field `None`, matching the oracle's
/// `if(r?.toLowerCase()!=="bearer"||!s)return{}` gate byte-for-byte (including
/// its incidental quirk: a DOUBLE space after `Bearer` also yields `None`,
/// because `t.split(" ")`'s second element is then the empty string between
/// the two spaces).
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(crate) struct WwwAuthChallenge {
    /// RFC 9728 `resource_metadata` — a URL naming where THIS server's
    /// Protected Resource Metadata document actually lives (may differ from
    /// the well-known guess). `None` when absent, unparseable as a URL, or the
    /// Bearer-scheme gate above failed.
    pub resource_metadata_url: Option<String>,
    /// RFC 6750 `scope` — the scope the server says is required.
    #[allow(dead_code)]
    // parsed for oracle parity; not consumed at this call site (see doc comment on the function below), same as the oracle's own `Be`/`H0e` callers.
    pub scope: Option<String>,
    /// RFC 6750 `error` (e.g. `invalid_token`, `insufficient_scope`).
    #[allow(dead_code)] // see `scope`.
    pub error: Option<String>,
    /// RFC 6750 `error_description`.
    #[allow(dead_code)] // see `scope`.
    pub error_description: Option<String>,
}

/// Parse a raw `WWW-Authenticate` header value into its challenge fields.
/// Faithful port of oracle `Be`/`H0e` + their shared `Tr`/`T` param extractor
/// (`<param>=(?:"([^"]+)"|([^\s,]+))`).
pub(crate) fn parse_www_authenticate_challenge(header: &str) -> WwwAuthChallenge {
    // `t.split(" ")` splits on every literal space (not whitespace-runs);
    // `[r,s]` destructures the first two elements. Mirrored with `.split(' ')`
    // + `.next()` twice rather than `splitn(2, ' ')` so a double space after
    // the scheme reproduces the oracle's empty-second-element quirk.
    let mut tokens = header.split(' ');
    let scheme = tokens.next().unwrap_or("");
    let second = tokens.next();
    let gate_ok = scheme.eq_ignore_ascii_case("bearer") && second.is_some_and(|s| !s.is_empty());
    if !gate_ok {
        return WwwAuthChallenge::default();
    }
    let resource_metadata_url = challenge_param(header, "resource_metadata")
        .and_then(|value| url::Url::parse(&value).ok())
        .map(|url| url.to_string());
    WwwAuthChallenge {
        resource_metadata_url,
        scope: challenge_param(header, "scope"),
        error: challenge_param(header, "error"),
        error_description: challenge_param(header, "error_description"),
    }
}

/// `<name>=(?:"([^"]+)"|([^\s,]+))` against the raw header text — the
/// oracle's `Tr`/`T` helper. Returns the quoted or bare value, whichever
/// matched.
fn challenge_param(header: &str, name: &str) -> Option<String> {
    let pattern = format!(r#"{}=(?:"([^"]+)"|([^\s,]+))"#, regex::escape(name));
    let re = regex::Regex::new(&pattern).ok()?;
    let caps = re.captures(header)?;
    caps.get(1)
        .or_else(|| caps.get(2))
        .map(|m| m.as_str().to_string())
}

/// RFC 8707 resource-indicator validation (oracle `jc`/`Ms`/`js`, auth.ts).
/// The PRM document's `resource` field must name the same origin as the MCP
/// `server_url` actually being connected to, and its path must be a prefix of
/// (or equal to) the server URL's path — otherwise a malicious or
/// misconfigured protected-resource document could bind tokens to the wrong
/// audience. `server_url` is canonicalized (fragment stripped, oracle `Ms`)
/// before comparison; the error message's expected-side uses that
/// canonicalized form (`${s}` where `s = Ms(e)` is a `URL`, stringified),
/// while the offending side is the RAW `resource` string (oracle interpolates
/// `r.resource` directly, never reparsed).
fn validate_resource_indicator(server_url: &str, resource: &str) -> Result<(), OAuthError> {
    let mut requested = url::Url::parse(server_url)
        .map_err(|e| OAuthError::Discovery(format!("invalid server URL '{server_url}': {e}")))?;
    requested.set_fragment(None);
    let configured = url::Url::parse(resource).map_err(|e| {
        OAuthError::Discovery(format!(
            "protected-resource metadata `resource` is not a valid URL: '{resource}' ({e})"
        ))
    })?;
    if resource_matches(&requested, &configured) {
        Ok(())
    } else {
        Err(OAuthError::Discovery(format!(
            "Protected resource {resource} does not match expected {requested} (or origin)"
        )))
    }
}

/// URL serialization inserts a slash for a bare origin. Remember whether
/// the PRM actually supplied that slash until the authorization host is known.
#[derive(Clone)]
struct ValidatedResource {
    canonical: String,
    bare_origin: bool,
}

impl ValidatedResource {
    fn for_authorization_endpoint(mut self, endpoint: &str) -> String {
        // Claude Code 2.1.358 preserves a bare Entra audience exactly in
        // both the authorization URL and the authorization-code exchange.
        if self.bare_origin
            && url::Url::parse(endpoint).is_ok_and(|url| {
                matches!(
                    url.host_str(),
                    Some(
                        "login.microsoftonline.com"
                            | "login.microsoftonline.us"
                            | "login.chinacloudapi.cn"
                            | "login.partner.microsoftonline.cn"
                    )
                )
            })
        {
            self.canonical.pop();
        }
        self.canonical
    }
}

fn validated_resource_url(
    server_url: &str,
    resource: &str,
) -> Result<ValidatedResource, OAuthError> {
    validate_resource_indicator(server_url, resource)?;
    let configured = url::Url::parse(resource).map_err(|e| {
        OAuthError::Discovery(format!(
            "protected-resource metadata `resource` is not a valid URL: '{resource}' ({e})"
        ))
    })?;
    let bare_origin = configured.path() == "/"
        && configured.query().is_none()
        && configured.fragment().is_none()
        && resource
            .split_once("://")
            .is_some_and(|(_, rest)| !rest.contains('/'));
    Ok(ValidatedResource {
        canonical: configured.to_string(),
        bare_origin,
    })
}

/// Oracle `js({requestedResource, configuredResource})`: same origin, and the
/// configured (PRM) path is a prefix of the requested (server URL) path once
/// both are trailing-slash-normalized.
fn resource_matches(requested: &url::Url, configured: &url::Url) -> bool {
    if requested.origin() != configured.origin() {
        return false;
    }
    let (requested_path, configured_path) = (requested.path(), configured.path());
    if requested_path.len() < configured_path.len() {
        return false;
    }
    let with_trailing_slash = |p: &str| {
        if p.ends_with('/') {
            p.to_string()
        } else {
            format!("{p}/")
        }
    };
    with_trailing_slash(requested_path).starts_with(&with_trailing_slash(configured_path))
}

/// Authorization-server metadata (RFC 8414, `.well-known/oauth-authorization-server`).
///
/// Mirrors the subset of `OAuthMetadataSchema` (auth.ts) the flow consumes.
#[derive(Debug, Clone, Deserialize)]
pub struct AuthServerMetadata {
    /// Authorization endpoint (the user opens this; `response_type=code`).
    pub authorization_endpoint: String,
    /// Token endpoint (`authorization_code` / `refresh_token` grants).
    pub token_endpoint: String,
    /// Dynamic-client-registration endpoint (RFC 7591), if advertised.
    #[serde(default)]
    pub registration_endpoint: Option<String>,
    /// Scopes the server advertises (`scopes_supported`), if any.
    #[serde(default)]
    pub scopes_supported: Option<Vec<String>>,
    /// Non-standard curated `scope` string some servers publish (claude-code
    /// `getCuratedMetadataScope` first branch: `if ("scope" in e && typeof
    /// e.scope === "string") return e.scope`). Preferred over the
    /// `scopes_supported` catalog when present.
    #[serde(default)]
    pub scope: Option<String>,
    /// Non-standard curated `default_scope` string (the fallback after
    /// `scope` in claude-code's curated-scope reader).
    #[serde(default)]
    pub default_scope: Option<String>,
    /// Token revocation endpoint (RFC 7009), if advertised (auth.ts:495-498).
    #[serde(default)]
    pub revocation_endpoint: Option<String>,
    /// Client-auth methods the revocation endpoint accepts (RFC 7009,
    /// auth.ts:503-508). Preferred over `token_endpoint_auth_methods_supported`
    /// when present.
    #[serde(default)]
    pub revocation_endpoint_auth_methods_supported: Option<Vec<String>>,
    /// Client-auth methods the token endpoint accepts (RFC 8414). Fallback for
    /// revocation auth-method selection (auth.ts:509-511).
    #[serde(default)]
    pub token_endpoint_auth_methods_supported: Option<Vec<String>>,
}

/// Private projection of RFC 8414 fields used by the standard MCP SDK's
/// authorization-response issuer check. Keep these fields out of the public
/// metadata DTO to avoid changing its struct-literal API.
#[derive(Debug)]
struct AuthServerMetadataDocument {
    metadata: AuthServerMetadata,
    issuer: Option<String>,
    issuer_units: Vec<u16>,
    raw: String,
    client_id_metadata_document_supported: bool,
    authorization_response_iss_parameter_supported: Option<bool>,
}

#[derive(Debug, Clone)]
struct DiscoveredAuthServer {
    metadata: AuthServerMetadata,
    /// Validated resource indicator, including Entra's bare-origin exception.
    /// Both authorization and code exchange must use this exact spelling.
    resource: Option<String>,
    resource_scopes_supported: Option<Vec<String>>,
    /// RFC 8414's issuer field, not `authorization_servers[0]` from PRM.
    issuer: Option<String>,
    issuer_parameter_supported: bool,
    issuer_units: Vec<u16>,
    authorization_server_url: String,
    authorization_metadata: Option<String>,
    cimd_supported: bool,
}

fn validate_issuer_echo(
    expected: &str,
    received: Option<&str>,
    enforce: bool,
) -> Result<(), OAuthError> {
    if !enforce
        || received.is_some_and(|received| {
            received == expected || expected.strip_suffix('/') == Some(received)
        })
    {
        return Ok(());
    }
    let same_origin = received
        .and_then(|received| {
            url::Url::parse(expected)
                .ok()
                .zip(url::Url::parse(received).ok())
        })
        .is_some_and(|(expected, received)| {
            matches!(expected.scheme(), "http" | "https")
                && matches!(received.scheme(), "http" | "https")
                && expected.username().is_empty()
                && expected.password().is_none()
                && received.username().is_empty()
                && received.password().is_none()
                && received.query().is_none()
                && received.fragment().is_none()
                && expected.origin() == received.origin()
        });
    if same_origin {
        Ok(())
    } else {
        Err(OAuthError::Discovery(
            "Issuer echo cross-origin mismatch (RFC 8414 §3.3)".into(),
        ))
    }
}

fn projection_strings(
    value: &lingxi_core::types::utf16_json::Utf16JsonProjection,
    pointer: &str,
) -> Option<Vec<String>> {
    Some(
        (0..value.array_len(pointer)?)
            .map(|index| {
                value
                    .string_at(&format!("{pointer}/{index}"))
                    .unwrap_or_default()
                    .to_owned()
            })
            .collect(),
    )
}
fn parse_authorization_document(
    raw: &str,
    oidc: bool,
) -> Result<AuthServerMetadataDocument, OAuthError> {
    let validated = schemas::validate_authorization(raw, oidc).map_err(OAuthError::Discovery)?;
    let value = validated.projection();
    let string = |key: &str| value.string_at(key).map(str::to_owned);
    Ok(AuthServerMetadataDocument {
        metadata: AuthServerMetadata {
            authorization_endpoint: string("/authorization_endpoint").unwrap(),
            token_endpoint: string("/token_endpoint").unwrap(),
            registration_endpoint: string("/registration_endpoint"),
            scopes_supported: projection_strings(value, "/scopes_supported"),
            scope: string("/scope"),
            default_scope: string("/default_scope"),
            revocation_endpoint: string("/revocation_endpoint"),
            revocation_endpoint_auth_methods_supported: projection_strings(
                value,
                "/revocation_endpoint_auth_methods_supported",
            ),
            token_endpoint_auth_methods_supported: projection_strings(
                value,
                "/token_endpoint_auth_methods_supported",
            ),
        },
        issuer: string("/issuer"),
        issuer_units: value.string_units("/issuer").unwrap(),
        raw: validated.source().to_owned(),
        client_id_metadata_document_supported: value
            .at_pointer("/client_id_metadata_document_supported")
            .and_then(|value| value.as_bool())
            .unwrap_or(false),
        authorization_response_iss_parameter_supported: value
            .at_pointer("/authorization_response_iss_parameter_supported")
            .and_then(|value| value.as_bool()),
    })
}

/// Build a `.well-known` URL by inserting the well-known path between the
/// origin and any path component (RFC 8414 §3: the well-known segment is
/// inserted after the host, before the issuer path).
fn well_known_url(base: &str, suffix: &str) -> String {
    let Ok(mut url) = url::Url::parse(base) else {
        return format!("{base}/.well-known/{suffix}");
    };
    let path = url
        .path()
        .strip_suffix('/')
        .unwrap_or(url.path())
        .to_owned();
    url.set_path(&format!("/.well-known/{suffix}{path}"));
    url.set_fragment(None);
    url.to_string()
}

fn authorization_metadata_urls(base: &str) -> Result<Vec<String>, OAuthError> {
    let url = url::Url::parse(base).map_err(|error| {
        OAuthError::Discovery(format!("invalid authorization server URL: {error}"))
    })?;
    let origin = url.origin().ascii_serialization();
    let path = url.path().strip_suffix('/').unwrap_or(url.path());
    let mut urls = vec![
        format!("{origin}/.well-known/oauth-authorization-server{path}"),
        format!("{origin}/.well-known/openid-configuration{path}"),
    ];
    if !path.is_empty() {
        urls.push(format!("{origin}{path}/.well-known/openid-configuration"));
    }
    Ok(urls)
}

const MCP_OAUTH_PROTOCOL_VERSION: &str = "2025-11-25";

async fn fetch_discovery_response(
    http: &Arc<dyn HttpTransport>,
    url: &str,
    accept: bool,
) -> Result<lingxi_core::types::HttpResponse, OAuthError> {
    let mut headers = vec![(
        "MCP-Protocol-Version".into(),
        MCP_OAUTH_PROTOCOL_VERSION.into(),
    )];
    if accept {
        headers.push(("Accept".into(), "application/json".into()));
    }
    http.request(HttpRequest {
        method: HttpMethod::Get,
        url: url.to_owned(),
        headers,
        body: None,
        body_bytes: None,
        timeout: Some(OAUTH_HTTP_TIMEOUT),
    })
    .await
    .map_err(|error| OAuthError::Discovery(format!("transport: {error}")))
}

async fn discover_authorization_metadata(
    http: &Arc<dyn HttpTransport>,
    base: &str,
) -> Result<Option<AuthServerMetadataDocument>, OAuthError> {
    for (index, candidate) in authorization_metadata_urls(base)?.into_iter().enumerate() {
        let response = fetch_discovery_response(http, &candidate, true).await?;
        if !(200..300).contains(&response.status) {
            if (400..500).contains(&response.status) || response.status == 502 {
                continue;
            }
            return Err(OAuthError::Discovery(format!(
                "HTTP {} fetching {candidate}",
                response.status
            )));
        }
        return parse_authorization_document(&response.body, index > 0).map(Some);
    }
    Ok(None)
}

/// One discovery `GET` returning a parsed JSON body, or `Err` on non-200.
async fn get_authorization_document(
    http: &Arc<dyn HttpTransport>,
    url: &str,
) -> Result<AuthServerMetadataDocument, OAuthError> {
    let req = HttpRequest {
        method: HttpMethod::Get,
        url: url.to_string(),
        headers: vec![("accept".into(), "application/json".into())],
        body: None,
        body_bytes: None,
        timeout: Some(OAUTH_HTTP_TIMEOUT),
    };
    let resp = http
        .request(req)
        .await
        .map_err(|e| OAuthError::Discovery(format!("transport: {e}")))?;
    if !(200..300).contains(&resp.status) {
        return Err(OAuthError::Discovery(format!(
            "HTTP {} fetching {url}",
            resp.status
        )));
    }
    parse_authorization_document(&resp.body, false)
}

/// Discover the authorization-server metadata for an MCP `server_url`.
///
/// Order (auth.ts:243-310):
/// 1. If `configured_url` is set, fetch it directly (must be https).
/// 2. RFC 9728: probe for the protected-resource document — at
///    `resource_metadata_url` when the caller has one from a live
///    `WWW-Authenticate` challenge (oracle `Hxt`/`Uc`/`kxt`, §24c: the server
///    NAMES where its PRM document lives, so we fetch it there instead of
///    guessing), else the well-known path on the server itself — read
///    `authorization_servers[0]`, then RFC 8414 against that issuer. When the
///    document's `resource` (required — see [`ProtectedResourceMetadata`]) is
///    validated against `server_url` (RFC 8707 resource-indicator check,
///    oracle `jc`); a mismatch is a hard discovery failure, matching the
///    oracle throwing uncaught out of this same call chain. A document
///    MISSING `resource` fails to decode and is ignored wholesale, matching
///    the oracle's zod schema rejecting it.
/// 3. Fallback: RFC 8414 directly against the server URL (path-aware).
///
/// # Errors
/// [`OAuthError::Discovery`] if no usable metadata can be located, or if the
/// protected-resource document's `resource` fails the indicator check above.
pub async fn discover_auth_server_metadata(
    http: &Arc<dyn HttpTransport>,
    server_url: &str,
    configured_url: Option<&str>,
    resource_metadata_url: Option<&str>,
) -> Result<AuthServerMetadata, OAuthError> {
    Ok(
        discover_auth_server(http, server_url, configured_url, resource_metadata_url)
            .await?
            .metadata,
    )
}

async fn discover_auth_server(
    http: &Arc<dyn HttpTransport>,
    server_url: &str,
    configured_url: Option<&str>,
    resource_metadata_url: Option<&str>,
) -> Result<DiscoveredAuthServer, OAuthError> {
    discover_auth_server_for_flow(
        http,
        server_url,
        configured_url,
        resource_metadata_url,
        false,
    )
    .await
}

/// Interactive SDK auth supports the default endpoints when discovery finds
/// no metadata. The public discovery-only helper retains its error contract.
async fn discover_auth_server_for_flow(
    http: &Arc<dyn HttpTransport>,
    server_url: &str,
    configured_url: Option<&str>,
    resource_metadata_url: Option<&str>,
    allow_default_endpoints: bool,
) -> Result<DiscoveredAuthServer, OAuthError> {
    if let Some(cfg) = configured_url {
        if !cfg.starts_with("https://") {
            return Err(OAuthError::Discovery(format!(
                "authServerMetadataUrl must use https:// (got: {cfg})"
            )));
        }
        // The configured metadata document and the protected-resource probe
        // do not use each other's results. The issuer lookup below stays
        // sequential because it reads `authorization_servers`.
        let protected_http = Arc::clone(http);
        let (metadata, protected_resource) = tokio::try_join!(
            get_authorization_document(http, cfg),
            discover_protected_resource(&protected_http, server_url, resource_metadata_url),
        )?;
        let resource_scopes = protected_resource
            .as_ref()
            .and_then(|(metadata, _)| metadata.scopes_supported.clone());
        let issuer = metadata.issuer.clone().unwrap_or_default();
        return discovered_metadata(
            metadata,
            protected_resource.map(|(_, resource)| resource),
            resource_scopes,
            &issuer,
        );
    }

    let protected_resource =
        discover_protected_resource(http, server_url, resource_metadata_url).await?;
    let resource = protected_resource
        .as_ref()
        .map(|(_, resource)| resource.clone());
    let resource_scopes = protected_resource
        .as_ref()
        .and_then(|(metadata, _)| metadata.scopes_supported.clone());
    let server = url::Url::parse(server_url)
        .map_err(|error| OAuthError::Discovery(format!("invalid MCP server URL: {error}")))?;
    let issuer = protected_resource
        .as_ref()
        .and_then(|(metadata, _)| metadata.authorization_servers.first())
        .cloned()
        .unwrap_or_else(|| {
            server
                .join("/")
                .expect("hierarchical MCP endpoint")
                .to_string()
        });
    match discover_authorization_metadata(http, &issuer).await {
        Ok(Some(metadata)) => {
            return discovered_metadata(metadata, resource, resource_scopes, &issuer)
        }
        // SDK v9t propagates genuine HTTP/JSON failures. A missing document
        // (4xx/502 at every candidate) is the distinct default-endpoint case.
        Err(error) if allow_default_endpoints => return Err(error),
        Ok(None) | Err(_) => {}
    }
    // The application preflight retains its path-aware legacy discovery
    // after the standard origin/PRM chain has no usable metadata.
    if server.path() != "/" {
        match discover_authorization_metadata(http, server_url).await {
            Ok(Some(metadata)) => {
                return discovered_metadata(metadata, resource, resource_scopes, server_url)
            }
            Err(error) if allow_default_endpoints => return Err(error),
            Ok(None) | Err(_) => {}
        }
    }
    if allow_default_endpoints {
        return default_discovered(&issuer, resource, resource_scopes);
    }
    Err(OAuthError::Discovery(format!(
        "no usable metadata at {}",
        authorization_metadata_urls(&issuer)?[0]
    )))
}

fn default_discovered(
    issuer: &str,
    resource: Option<ValidatedResource>,
    resource_scopes: Option<Vec<String>>,
) -> Result<DiscoveredAuthServer, OAuthError> {
    let issuer =
        url::Url::parse(issuer).map_err(|error| OAuthError::Discovery(error.to_string()))?;
    let endpoint = |path| {
        issuer
            .join(path)
            .map(String::from)
            .map_err(|error| OAuthError::Discovery(error.to_string()))
    };
    let authorization_endpoint = endpoint("/authorize")?;
    let resource = resource.map(|value| value.for_authorization_endpoint(&authorization_endpoint));
    Ok(DiscoveredAuthServer {
        metadata: AuthServerMetadata {
            authorization_endpoint,
            token_endpoint: endpoint("/token")?,
            registration_endpoint: Some(endpoint("/register")?),
            scopes_supported: None,
            scope: None,
            default_scope: None,
            revocation_endpoint: None,
            revocation_endpoint_auth_methods_supported: None,
            token_endpoint_auth_methods_supported: None,
        },
        resource,
        resource_scopes_supported: resource_scopes,
        issuer: None,
        issuer_parameter_supported: false,
        issuer_units: issuer.as_str().encode_utf16().collect(),
        authorization_server_url: issuer.to_string(),
        authorization_metadata: None,
        cimd_supported: false,
    })
}

async fn discover_protected_resource(
    http: &Arc<dyn HttpTransport>,
    server_url: &str,
    resource_metadata_url: Option<&str>,
) -> Result<Option<(ProtectedResourceMetadata, ValidatedResource)>, OAuthError> {
    let mut pr_url = match resource_metadata_url {
        Some(named) => url::Url::parse(named)
            .map_err(|error| {
                OAuthError::Discovery(format!("invalid resource metadata URL: {error}"))
            })?
            .to_string(),
        None => well_known_url(server_url, "oauth-protected-resource"),
    };
    let mut response = fetch_discovery_response(http, &pr_url, false).await?;
    let server = url::Url::parse(server_url)
        .map_err(|error| OAuthError::Discovery(format!("invalid MCP server URL: {error}")))?;
    if resource_metadata_url.is_none()
        && server.path() != "/"
        && ((400..500).contains(&response.status) || response.status == 502)
    {
        pr_url = server
            .join("/.well-known/oauth-protected-resource")
            .map_err(|error| OAuthError::Discovery(error.to_string()))?
            .to_string();
        response = fetch_discovery_response(http, &pr_url, false).await?;
    }
    if !(200..300).contains(&response.status) {
        return Ok(None);
    }
    let Ok(validated) = schemas::validate_prm(&response.body) else {
        return Ok(None);
    };
    let value = validated.projection();
    let metadata = ProtectedResourceMetadata {
        authorization_servers: projection_strings(value, "/authorization_servers")
            .unwrap_or_default(),
        scopes_supported: projection_strings(value, "/scopes_supported"),
        resource: value.string_at("/resource").unwrap().to_owned(),
    };
    let resource = validated_resource_url(server_url, &metadata.resource)?;
    Ok(Some((metadata, resource)))
}

fn discovered_metadata(
    document: AuthServerMetadataDocument,
    resource: Option<ValidatedResource>,
    resource_scopes_supported: Option<Vec<String>>,
    authorization_server_url: &str,
) -> Result<DiscoveredAuthServer, OAuthError> {
    for endpoint in [
        &document.metadata.authorization_endpoint,
        &document.metadata.token_endpoint,
    ] {
        url::Url::parse(endpoint)
            .map_err(|error| OAuthError::Discovery(format!("invalid OAuth endpoint: {error}")))?;
    }
    let resource = resource
        .map(|value| value.for_authorization_endpoint(&document.metadata.authorization_endpoint));
    Ok(DiscoveredAuthServer {
        metadata: document.metadata,
        resource,
        resource_scopes_supported,
        issuer: document.issuer,
        issuer_units: document.issuer_units,
        authorization_server_url: authorization_server_url.into(),
        authorization_metadata: Some(document.raw),
        cimd_supported: document.client_id_metadata_document_supported,
        issuer_parameter_supported: document
            .authorization_response_iss_parameter_supported
            .unwrap_or(false),
    })
}

// ---------------------------------------------------------------------------
// Dynamic Client Registration (RFC 7591, public client).
// ---------------------------------------------------------------------------

/// DCR request body (RFC 7591). Public client per claude-code's
/// `ClaudeAuthProvider.clientMetadata` (auth.ts:1417-1437):
/// `grant_types:[authorization_code, refresh_token]`, `response_types:[code]`,
/// `token_endpoint_auth_method:none`.
#[derive(Debug)]
struct RegistrationRequest<'a> {
    client_name: String,
    redirect_uris: Vec<&'a str>,
    grant_types: Vec<&'a str>,
    response_types: Vec<&'a str>,
    token_endpoint_auth_method: &'a str,
    scope: Option<&'a str>,
    application_type: &'static str,
    scope_precedes_application_type: bool,
}

impl Serialize for RegistrationRequest<'_> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeMap;
        let mut map = serializer.serialize_map(Some(6 + usize::from(self.scope.is_some())))?;
        map.serialize_entry("client_name", &self.client_name)?;
        map.serialize_entry("redirect_uris", &self.redirect_uris)?;
        map.serialize_entry("grant_types", &self.grant_types)?;
        map.serialize_entry("response_types", &self.response_types)?;
        map.serialize_entry(
            "token_endpoint_auth_method",
            self.token_endpoint_auth_method,
        )?;
        // Jd appends application_type after provider client metadata; th's
        // scope spread retains an existing key's position or appends it.
        if self.scope_precedes_application_type {
            if let Some(scope) = self.scope {
                map.serialize_entry("scope", scope)?;
            }
        }
        map.serialize_entry("application_type", self.application_type)?;
        if !self.scope_precedes_application_type {
            if let Some(scope) = self.scope {
                map.serialize_entry("scope", scope)?;
            }
        }
        map.end()
    }
}

fn client_application_type(redirect_uri: &str) -> &'static str {
    let Ok(url) = url::Url::parse(redirect_uri) else {
        return "web";
    };
    if !matches!(url.scheme(), "http" | "https") || is_oauth_loopback(&url) {
        "native"
    } else {
        "web"
    }
}

fn is_oauth_loopback(url: &url::Url) -> bool {
    matches!(
        url.host_str(),
        Some("localhost" | "127.0.0.1" | "[::1]" | "::1")
    )
}

fn token_endpoint_url(endpoint: &str) -> Result<url::Url, OAuthError> {
    let url = url::Url::parse(endpoint)
        .map_err(|error| OAuthError::Token(format!("invalid token endpoint: {error}")))?;
    if url.scheme() != "https" && !is_oauth_loopback(&url) {
        return Err(OAuthError::Token(format!(
            "OAuth token endpoint must use HTTPS or a loopback host: {url}"
        )));
    }
    Ok(url)
}

fn form_body<'a>(form: impl IntoIterator<Item = (&'a str, &'a str)>) -> String {
    url::form_urlencoded::Serializer::new(String::new())
        .extend_pairs(form)
        .finish()
}

/// JavaScript encodeURIComponent, used only by revocation Basic auth. Token
/// grants use raw Latin-1 btoa bytes and URLSearchParams uses form encoding.
fn encode_uri_component(value: &str) -> String {
    let mut encoded = String::new();
    for byte in value.bytes() {
        if byte.is_ascii_alphanumeric() || b"-_.!~*'()".contains(&byte) {
            encoded.push(char::from(byte));
        } else {
            use std::fmt::Write as _;
            let _ = write!(&mut encoded, "%{byte:02X}");
        }
    }
    encoded
}

fn token_basic_authorization(client_id: &str, client_secret: &str) -> Result<String, OAuthError> {
    if client_secret.is_empty() {
        return Err(OAuthError::Token(
            "client_secret_basic authentication requires a client_secret".into(),
        ));
    }
    let bytes = format!("{client_id}:{client_secret}")
        .chars()
        .map(|character| u8::try_from(u32::from(character)).ok())
        .collect::<Option<Vec<_>>>()
        .ok_or_else(|| {
            OAuthError::Token("Invalid character in client_secret_basic credentials".into())
        })?;
    Ok(format!(
        "Basic {}",
        base64::engine::general_purpose::STANDARD.encode(bytes)
    ))
}

/// DCR response — we only need the issued `client_id`.
#[derive(Debug, Deserialize)]
struct RegistrationResponse {
    client_id: String,
}

/// Register a public client with the authorization server (RFC 7591).
///
/// # Errors
/// [`OAuthError::RegistrationHtml`] for an HTML response, or
/// [`OAuthError::Registration`] on other network, status or schema failures.
pub async fn register_client(
    http: &Arc<dyn HttpTransport>,
    registration_endpoint: &str,
    redirect_uri: &str,
    server_name: &str,
    scope: Option<&str>,
) -> Result<String, OAuthError> {
    register_client_with_scope_order(
        http,
        registration_endpoint,
        redirect_uri,
        server_name,
        scope,
        false,
    )
    .await
}

async fn register_client_with_scope_order(
    http: &Arc<dyn HttpTransport>,
    registration_endpoint: &str,
    redirect_uri: &str,
    server_name: &str,
    scope: Option<&str>,
    scope_precedes_application_type: bool,
) -> Result<String, OAuthError> {
    register_client_information(
        http,
        registration_endpoint,
        redirect_uri,
        server_name,
        scope,
        scope_precedes_application_type,
        &McpOAuthIdentity::default(),
    )
    .await
    .map(|client| client.client_id)
}

async fn register_client_information(
    http: &Arc<dyn HttpTransport>,
    registration_endpoint: &str,
    redirect_uri: &str,
    server_name: &str,
    scope: Option<&str>,
    scope_precedes_application_type: bool,
    identity: &McpOAuthIdentity,
) -> Result<session::ClientInformation, OAuthError> {
    let body = RegistrationRequest {
        redirect_uris: vec![redirect_uri],
        grant_types: vec!["authorization_code", "refresh_token"],
        response_types: vec!["code"],
        token_endpoint_auth_method: "none",
        // claude-code uses `Claude Code (${serverName})` (auth.ts:1419); keep
        // the LingXi rebrand but mirror the per-server suffix.
        client_name: format!("{} ({server_name})", identity.client_name),
        scope,
        application_type: client_application_type(redirect_uri),
        scope_precedes_application_type,
    };
    let body = serde_json::to_string(&body)
        .map_err(|e| OAuthError::Registration(format!("encode: {e}")))?;
    let req = HttpRequest {
        method: HttpMethod::Post,
        url: registration_endpoint.to_string(),
        headers: vec![("Content-Type".into(), "application/json".into())],
        body: Some(body),
        body_bytes: None,
        timeout: Some(OAUTH_HTTP_TIMEOUT),
    };
    let resp = http
        .request(req)
        .await
        .map_err(|e| OAuthError::Registration(format!("transport: {e}")))?;
    if registration_is_html(&resp) {
        return Err(OAuthError::RegistrationHtml(resp.status));
    }
    // RFC 7591 mandates 201 Created; accept any 2xx for robustness.
    if !(200..300).contains(&resp.status) {
        return Err(OAuthError::Registration(format!(
            "status {}: {}",
            resp.status, resp.body
        )));
    }
    let validated = schemas::validate_registration(&resp.body).map_err(OAuthError::Registration)?;
    let value = validated.projection();
    Ok(session::ClientInformation {
        client_id: value.string_at("/client_id").unwrap().into(),
        client_secret: value.string_at("/client_secret").map(str::to_owned),
        token_endpoint_auth_method: value
            .string_at("/token_endpoint_auth_method")
            .map(str::to_owned),
        raw: validated.source().to_owned(),
    })
}

// ---------------------------------------------------------------------------
// Authorization URL + token exchange + refresh.
// ---------------------------------------------------------------------------

/// Tokens returned by [`exchange_code`] / [`refresh_tokens`].
#[derive(Debug)]
pub struct Tokens {
    /// Bearer access token.
    pub access_token: Secret<String>,
    /// Refresh token, if the server issued one.
    pub refresh_token: Option<Secret<String>>,
    /// Native-style expiry in epoch milliseconds. `Undefined` means the
    /// response omitted `expires_in`; `Null` remains distinct after storage.
    pub expires_at: OAuthExpiry,
    /// Effective OAuth `client_id` these tokens were minted with — the
    /// DCR-issued id (when the client was dynamically registered) or the
    /// configured id. Persisted so silent refresh re-sends the SAME `client_id`
    /// most public-client auth servers require (auth.ts `saveClientInformation`
    /// /`clientInformation`, 1482-1538). `None` only when the record has no id
    /// or a refresh whose origin client_id wasn't threaded.
    pub client_id: Option<String>,
}

/// Raw token-endpoint response (`authorization_code` / `refresh_token` grants).
#[derive(Debug, Deserialize)]
struct TokenResponse {
    access_token: String,
    #[serde(rename = "token_type")]
    _token_type: String,
    #[serde(default, deserialize_with = "deserialize_optional_string")]
    refresh_token: Option<String>,
    #[serde(default, deserialize_with = "deserialize_coerced_optional_number")]
    expires_in: Option<f64>,
}

fn deserialize_optional_string<'de, D>(deserializer: D) -> Result<Option<String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    use serde::de::Error as _;

    match serde_json::Value::deserialize(deserializer)? {
        serde_json::Value::String(value) => Ok(Some(value)),
        _ => Err(D::Error::custom("expected a string")),
    }
}

pub(crate) fn deserialize_coerced_optional_number<'de, D>(
    deserializer: D,
) -> Result<Option<f64>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    use serde::de::Error as _;

    let value = serde_json::Value::deserialize(deserializer)?;
    let number = js_number(&value).ok_or_else(|| D::Error::custom("expected a finite number"))?;
    if !number.is_finite() {
        return Err(D::Error::custom("expected a finite number"));
    }
    Ok(Some(number))
}

/// The Native schema uses `z.coerce.number()` before its finite-number check.
/// Cover JSON values that have a useful JavaScript Number conversion without
/// accepting objects or non-finite values.
fn js_number(value: &serde_json::Value) -> Option<f64> {
    match value {
        serde_json::Value::Null => Some(0.0),
        serde_json::Value::Bool(value) => Some(if *value { 1.0 } else { 0.0 }),
        serde_json::Value::Number(value) => value.as_f64(),
        serde_json::Value::String(value) => js_number_from_string(value),
        serde_json::Value::Array(values) => {
            let joined = values.iter().map(js_string).collect::<Vec<_>>().join(",");
            js_number_from_string(&joined)
        }
        serde_json::Value::Object(_) => None,
    }
}

fn js_string(value: &serde_json::Value) -> String {
    match value {
        serde_json::Value::Null => String::new(),
        serde_json::Value::Bool(value) => value.to_string(),
        serde_json::Value::Number(value) => value.to_string(),
        serde_json::Value::String(value) => value.clone(),
        serde_json::Value::Array(values) => {
            values.iter().map(js_string).collect::<Vec<_>>().join(",")
        }
        serde_json::Value::Object(_) => "[object Object]".into(),
    }
}

fn js_number_from_string(value: &str) -> Option<f64> {
    let value = value.trim_matches(is_ecmascript_whitespace);
    if value.is_empty() {
        return Some(0.0);
    }
    if let Some(digits) = value
        .strip_prefix("0x")
        .or_else(|| value.strip_prefix("0X"))
    {
        return js_radix_number(digits, 16);
    }
    if let Some(digits) = value
        .strip_prefix("0b")
        .or_else(|| value.strip_prefix("0B"))
    {
        return js_radix_number(digits, 2);
    }
    if let Some(digits) = value
        .strip_prefix("0o")
        .or_else(|| value.strip_prefix("0O"))
    {
        return js_radix_number(digits, 8);
    }
    value.parse::<f64>().ok()
}

fn js_radix_number(digits: &str, radix: u32) -> Option<f64> {
    if digits.is_empty() {
        return None;
    }
    let mut value = 0.0;
    for byte in digits.bytes() {
        let digit = match byte {
            b'0'..=b'9' => u32::from(byte - b'0'),
            b'a'..=b'f' => u32::from(byte - b'a') + 10,
            b'A'..=b'F' => u32::from(byte - b'A') + 10,
            _ => return None,
        };
        if digit >= radix {
            return None;
        }
        value = value * f64::from(radix) + f64::from(digit);
    }
    value.is_finite().then_some(value)
}

fn is_ecmascript_whitespace(character: char) -> bool {
    (character.is_whitespace() && character != '\u{0085}') || character == '\u{FEFF}'
}

/// Build the authorization URL, returning `(url, verifier, state)`.
///
/// The caller (host/TUI) opens `url`, holds `verifier` until the loopback
/// callback fires, and the listener validates the redirect's `state` against
/// the returned token. Mirrors claude-code's authorize-URL construction
/// (`code_challenge_method=S256`, `scope`, `redirect_uri`).
#[must_use]
pub fn build_authorize_url(
    meta: &AuthServerMetadata,
    client_id: &str,
    redirect_uri: &str,
    scope: &str,
) -> (String, String, String) {
    build_authorize_url_with_resource(meta, client_id, redirect_uri, scope, None)
}

fn build_authorize_url_with_resource(
    meta: &AuthServerMetadata,
    client_id: &str,
    redirect_uri: &str,
    scope: &str,
    resource: Option<&str>,
) -> (String, String, String) {
    let (verifier, challenge) = generate_pkce();
    let state = generate_state_token();
    let url = authorize_url_from_material(
        &meta.authorization_endpoint,
        client_id,
        redirect_uri,
        scope,
        resource,
        &state,
        &challenge,
    );
    (url, verifier, state)
}

fn set_query_pair(pairs: &mut Vec<(String, String)>, key: &str, value: &str) {
    if let Some(index) = pairs.iter().position(|(name, _)| name == key) {
        pairs[index].1 = value.to_owned();
        let mut current = 0;
        pairs.retain(|(name, _)| {
            let retain = name != key || current == index;
            current += 1;
            retain
        });
    } else {
        pairs.push((key.to_owned(), value.to_owned()));
    }
}

fn authorize_url_from_material(
    endpoint: &str,
    client_id: &str,
    redirect_uri: &str,
    scope: &str,
    resource: Option<&str>,
    state: &str,
    challenge: &str,
) -> String {
    authorize_url_from_material_with_scope(
        endpoint,
        client_id,
        redirect_uri,
        scope,
        resource,
        state,
        challenge,
        None,
    )
}

#[allow(clippy::too_many_arguments)]
fn authorize_url_from_material_with_scope(
    endpoint: &str,
    client_id: &str,
    redirect_uri: &str,
    scope: &str,
    resource: Option<&str>,
    state: &str,
    challenge: &str,
    provider_scope: Option<(&AuthServerMetadata, Option<&str>)>,
) -> String {
    // Actual flow discovery validates endpoint URLs. Keep the public helper's
    // existing infallible signature for callers with already-validated DTOs.
    let Ok(mut url) = url::Url::parse(endpoint) else {
        return endpoint.to_owned();
    };
    let mut pairs = url
        .query_pairs()
        .map(|(key, value)| (key.into_owned(), value.into_owned()))
        .collect::<Vec<_>>();
    for (key, value) in [
        ("response_type", "code"),
        ("client_id", client_id),
        ("code_challenge", challenge),
        ("code_challenge_method", "S256"),
        ("redirect_uri", redirect_uri),
        ("state", state),
    ] {
        if !value.is_empty() || key != "state" {
            set_query_pair(&mut pairs, key, value);
        }
    }
    if !scope.is_empty() {
        set_query_pair(&mut pairs, "scope", scope);
    }
    if scope.split(' ').any(|value| value == "offline_access") {
        pairs.push(("prompt".into(), "consent".into()));
    }
    if let Some(resource) = resource {
        set_query_pair(&mut pairs, "resource", resource);
    }
    if let Some((metadata, configured_scope)) = provider_scope {
        let current_scope = pairs
            .iter()
            .find(|(key, _)| key == "scope")
            .map(|(_, value)| value.as_str());
        if let Some(resolved_scope) = configured_scope.or(current_scope) {
            if let Some(final_scope) = with_offline_access(Some(resolved_scope), metadata) {
                if Some(final_scope.as_str()) != current_scope {
                    set_query_pair(&mut pairs, "scope", &final_scope);
                }
            }
        }
    }
    normalize_authorization_prompt(&url, &mut pairs);
    let query = form_body(
        pairs
            .iter()
            .map(|(key, value)| (key.as_str(), value.as_str())),
    );
    url.set_query(Some(&query));
    url.to_string()
}

fn normalize_authorization_prompt(url: &url::Url, pairs: &mut Vec<(String, String)>) {
    let host = url.host_str().unwrap_or_default();
    let microsoft = [
        "login.microsoftonline.com",
        "login.microsoftonline.us",
        "login.partner.microsoftonline.cn",
        "login.chinacloudapi.cn",
    ]
    .contains(&host)
        || host.ends_with(".b2clogin.com")
        || host.ends_with(".ciamlogin.com");
    let prompts = pairs
        .iter()
        .filter(|(name, _)| name == "prompt")
        .map(|(_, value)| value.clone())
        .collect::<Vec<_>>();
    let retained = prompts
        .iter()
        .filter(|value| !microsoft || value.as_str() != "consent")
        .cloned()
        .collect::<Vec<_>>();
    if retained.len() != prompts.len() || retained.len() > 1 {
        pairs.retain(|(name, _)| name != "prompt");
        if let Some(value) = retained
            .iter()
            .find(|value| value.as_str() == "consent")
            .or_else(|| retained.last())
        {
            pairs.push(("prompt".into(), value.clone()));
        }
    }
}

/// POST a form-encoded grant to the token endpoint and parse the response,
/// computing `expires_at` against the injected clock.
async fn post_token_grant(
    http: &Arc<dyn HttpTransport>,
    clock: &Arc<dyn Clock>,
    token_endpoint: &str,
    form: &[(&str, &str)],
) -> Result<(Tokens, u16, String), OAuthError> {
    post_token_grant_with_headers(http, clock, token_endpoint, form, &[]).await
}

/// [`post_token_grant`] with additional request headers — used for a
/// confidential-client grant that authenticates via `client_secret_basic`
/// (an `Authorization: Basic` header) rather than a body-embedded secret.
async fn post_token_grant_with_headers(
    http: &Arc<dyn HttpTransport>,
    clock: &Arc<dyn Clock>,
    token_endpoint: &str,
    form: &[(&str, &str)],
    extra_headers: &[(&str, String)],
) -> Result<(Tokens, u16, String), OAuthError> {
    let token_endpoint = token_endpoint_url(token_endpoint)?.to_string();
    let body = form_body(form.iter().copied());
    let mut headers = vec![
        (
            "Content-Type".into(),
            "application/x-www-form-urlencoded".into(),
        ),
        ("Accept".into(), "application/json".into()),
    ];
    for (k, v) in extra_headers {
        headers.push(((*k).to_string(), v.clone()));
    }
    let req = HttpRequest {
        method: HttpMethod::Post,
        url: token_endpoint,
        headers,
        body: Some(body),
        body_bytes: None,
        timeout: Some(OAUTH_HTTP_TIMEOUT),
    };
    let resp = request_standard_oauth_fetch(http, req)
        .await
        .map_err(|error| match error {
            HttpError::Status { status, body } => {
                OAuthError::Token(format!("status {status}: {body}"))
            }
            error => OAuthError::Token(format!("transport: {error}")),
        })?;
    if !(200..300).contains(&resp.status) {
        // Caller maps the (status, body) to a specific error.
        return Err(OAuthError::Token(format!(
            "status {}: {}",
            resp.status, resp.body
        )));
    }
    let validated = match schemas::validate_tokens(&resp.body) {
        Ok(validated) => validated,
        Err(schema_error) => {
            if let Ok(error) = schemas::validate_oauth_error(&resp.body) {
                let code = error.projection().string_at("/error").unwrap_or_default();
                let normalized = if [
                    "invalid_refresh_token",
                    "expired_refresh_token",
                    "token_expired",
                ]
                .contains(&code)
                {
                    serde_json::json!({"error":"invalid_grant","error_description":error.projection().string_at("/error_description").map(str::to_owned).unwrap_or_else(||format!("Server returned non-standard error code: {code}"))}).to_string()
                } else {
                    error.json().map_err(OAuthError::Token)?
                };
                return Err(OAuthError::Token(format!("status 400: {normalized}")));
            }
            return Err(OAuthError::Token(format!("decode: {schema_error}")));
        }
    };
    let value = validated.projection();
    let expires_at = value
        .number_at("/expires_in")
        .map(|seconds| OAuthExpiry::from_expires_in(clock.now(), seconds))
        .unwrap_or_default();
    let tokens = Tokens {
        access_token: Secret::new(value.string_at("/access_token").unwrap().to_owned()),
        refresh_token: value
            .string_at("/refresh_token")
            .map(|value| Secret::new(value.to_owned())),
        expires_at,
        // Filled in by the caller, which knows the `client_id` used for the grant.
        client_id: None,
    };
    Ok((tokens, resp.status, resp.body))
}

async fn request_standard_oauth_fetch(
    http: &Arc<dyn HttpTransport>,
    request: HttpRequest,
) -> Result<lingxi_core::types::HttpResponse, HttpError> {
    match http.request(request.clone()).await {
        Err(error) if retryable_standard_fetch(&error) => {
            tokio::time::sleep(Duration::from_millis(500)).await;
            http.request(request).await
        }
        result => result,
    }
}

fn retryable_standard_fetch(error: &HttpError) -> bool {
    match error {
        // The Native fetch wrapper retries AbortError/Cancelled when its
        // request signal has not been aborted; this token POST carries none.
        HttpError::Timeout(_) | HttpError::Cancelled => true,
        HttpError::Connection(detail) => {
            const NETWORK_CODES: &[&str] = &[
                "ECONNREFUSED",
                "ConnectionRefused",
                "ENOTFOUND",
                "ENETUNREACH",
                "ENETDOWN",
                "EHOSTUNREACH",
                "EHOSTDOWN",
                "EAI_AGAIN",
                "FailedToOpenSocket",
                "ERR_PROXY_TUNNEL",
                "ECONNRESET",
                "EPIPE",
                "ConnectionClosed",
                "UND_ERR_SOCKET",
                "ETIMEDOUT",
                "ECONNABORTED",
                "ERR_SOCKET_CLOSED",
                "StreamSuspended",
                "StreamTruncated",
            ];
            detail
                .split(|character: char| !(character.is_ascii_alphanumeric() || character == '_'))
                .any(|part| NETWORK_CODES.contains(&part))
        }
        HttpError::Status { .. } | HttpError::InvalidRequest(_) | HttpError::InvalidResponse(_) => {
            false
        }
    }
}

/// Exchange an authorization `code` for an access + refresh token pair.
///
/// POSTs the `authorization_code` grant form-encoded (RFC 6749 / MCP SDK) to
/// `meta.token_endpoint`. The `redirect_uri` MUST match the authorize URL.
///
/// # Errors
/// [`OAuthError::Token`] on transport failure, non-200 status, or an
/// undecodable body.
pub async fn exchange_code(
    http: &Arc<dyn HttpTransport>,
    clock: &Arc<dyn Clock>,
    meta: &AuthServerMetadata,
    client_id: &str,
    code: &str,
    verifier: &str,
    redirect_uri: &str,
) -> Result<Tokens, OAuthError> {
    exchange_code_with_resource(
        http,
        clock,
        meta,
        client_id,
        code,
        verifier,
        redirect_uri,
        None,
    )
    .await
}

async fn exchange_code_with_resource(
    http: &Arc<dyn HttpTransport>,
    clock: &Arc<dyn Clock>,
    meta: &AuthServerMetadata,
    client_id: &str,
    code: &str,
    verifier: &str,
    redirect_uri: &str,
    resource: Option<&str>,
) -> Result<Tokens, OAuthError> {
    exchange_code_with_client_raw(
        http,
        clock,
        meta,
        client_id,
        None,
        None,
        code,
        verifier,
        redirect_uri,
        resource,
    )
    .await
    .map(|(tokens, _)| tokens)
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn exchange_code_with_client_raw(
    http: &Arc<dyn HttpTransport>,
    clock: &Arc<dyn Clock>,
    meta: &AuthServerMetadata,
    client_id: &str,
    client_secret: Option<&str>,
    registered_auth_method: Option<&str>,
    code: &str,
    verifier: &str,
    redirect_uri: &str,
    resource: Option<&str>,
) -> Result<(Tokens, String), OAuthError> {
    let mut form = vec![
        ("grant_type", "authorization_code"),
        ("code", code),
        ("code_verifier", verifier),
        ("redirect_uri", redirect_uri),
    ];
    if let Some(resource) = resource {
        form.push(("resource", resource));
    }
    let extra_headers = apply_token_client_auth(
        meta,
        client_id,
        client_secret,
        registered_auth_method,
        &mut form,
    )?;
    let (mut tokens, _status, body) =
        post_token_grant_with_headers(http, clock, &meta.token_endpoint, &form, &extra_headers)
            .await?;
    tokens.client_id = Some(client_id.to_string());
    Ok((tokens, body))
}

fn apply_token_client_auth<'a>(
    metadata: &AuthServerMetadata,
    client_id: &'a str,
    secret: Option<&'a str>,
    registered_auth_method: Option<&str>,
    form: &mut Vec<(&'a str, &'a str)>,
) -> Result<Vec<(&'static str, String)>, OAuthError> {
    let supported = metadata
        .token_endpoint_auth_methods_supported
        .as_deref()
        .unwrap_or(&[]);
    let registered = registered_auth_method
        .filter(|method| ["client_secret_basic", "client_secret_post", "none"].contains(method))
        .filter(|method| {
            supported.is_empty() || supported.iter().any(|supported| supported == *method)
        });
    let method = match registered {
        Some("client_secret_basic") => TokenAuthMethod::SecretBasic,
        Some("client_secret_post") => TokenAuthMethod::SecretPost,
        Some("none") => TokenAuthMethod::None,
        _ => select_token_auth_method(secret.is_some(), supported),
    };
    match method {
        TokenAuthMethod::SecretBasic => Ok(vec![(
            "authorization",
            token_basic_authorization(client_id, secret.unwrap_or_default())?,
        )]),
        TokenAuthMethod::SecretPost => {
            form.push(("client_id", client_id));
            if let Some(secret) = secret.filter(|secret| !secret.is_empty()) {
                form.push(("client_secret", secret));
            }
            Ok(Vec::new())
        }
        TokenAuthMethod::None => {
            form.push(("client_id", client_id));
            Ok(Vec::new())
        }
    }
}

/// Client-authentication method for a token-endpoint grant — oracle `Pc`'s
/// three return values (`client_secret_basic` / `client_secret_post` /
/// `none`), consumed by `Tc`'s switch.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TokenAuthMethod {
    /// `zc`: `Authorization: Basic btoa(id:secret)`, nothing in the body.
    SecretBasic,
    /// `Cc`: `client_id` (+ `client_secret` when present) in the body.
    SecretPost,
    /// `kc`: `client_id` in the body, no credential.
    None,
}

/// Oracle `Pc(clientInformation, token_endpoint_auth_methods_supported)`
/// (@182015400), the selector `ds` runs for EVERY token-endpoint grant —
/// authorization_code and refresh alike:
///
/// ```text
/// if(t.length===0)                            return r?"client_secret_basic":"none";
/// if(r&&t.includes("client_secret_basic"))    return "client_secret_basic";
/// if(r&&t.includes("client_secret_post"))     return "client_secret_post";
/// if(t.includes("none"))                      return "none";
/// return r?"client_secret_post":"none";
/// ```
///
/// where `r = client_secret !== undefined`. `Pc`'s FIRST branch (honour a
/// `token_endpoint_auth_method` recorded on the client information itself) is
/// unreachable here: this port's stored credentials carry no registered
/// method, so there is nothing to honour.
fn select_token_auth_method(has_secret: bool, supported: &[String]) -> TokenAuthMethod {
    let advertises = |m: &str| supported.iter().any(|s| s == m);
    if supported.is_empty() {
        return if has_secret {
            TokenAuthMethod::SecretBasic
        } else {
            TokenAuthMethod::None
        };
    }
    if has_secret && advertises("client_secret_basic") {
        return TokenAuthMethod::SecretBasic;
    }
    if has_secret && advertises("client_secret_post") {
        return TokenAuthMethod::SecretPost;
    }
    if advertises("none") {
        return TokenAuthMethod::None;
    }
    if has_secret {
        TokenAuthMethod::SecretPost
    } else {
        TokenAuthMethod::None
    }
}

/// Refresh an access token using a `refresh_token` (auth.ts `_doRefresh` →
/// SDK `pQt` → `ds`).
///
/// Client authentication is chosen by [`select_token_auth_method`] from what
/// the authorization server advertises in
/// `token_endpoint_auth_methods_supported` — the same selection `ds` applies
/// to every grant, and the same one this port's sibling call sites
/// ([`crate::xaa`]'s initial exchange, [`revoke_token`]) already honour.
/// Hardcoding `client_secret_basic` would 401 on an AS that advertises only
/// `client_secret_post`, sending the XAA resolve back through the full
/// IdP+AS exchange on every single connect.
///
/// The Basic credential is `base64(client_id:client_secret)` over the RAW
/// bytes (oracle `zc`: `btoa(`${e}:${t}`)`). It is NOT percent-encoded — that
/// convention belongs to the revocation helper `be()` alone, and applying it
/// here would change the credential bytes for any secret containing `+`, `/`
/// or `=`.
///
/// # Errors
/// [`OAuthError::RefreshRejected`] when the server rejects the refresh token
/// (4xx / `invalid_grant`) — the caller must trigger a fresh interactive flow
/// (or, on the XAA path, fall back to the silent IdP+AS exchange);
/// [`OAuthError::Token`] on other failures.
pub async fn refresh_tokens(
    http: &Arc<dyn HttpTransport>,
    clock: &Arc<dyn Clock>,
    meta: &AuthServerMetadata,
    client_id: &str,
    client_secret: Option<&str>,
    refresh_token: &str,
) -> Result<Tokens, OAuthError> {
    refresh_tokens_once(
        http,
        clock,
        meta,
        client_id,
        client_secret,
        refresh_token,
        None,
        false,
    )
    .await
}

/// Standard third-party MCP refresh path. The Native provider sends the MCP
/// server URL as the refresh grant's resource indicator, retries only the
/// source-observed transient error classes (three total attempts with 1s/2s
/// backoff), and lets its caller retain the current access token on failure.
pub(crate) async fn refresh_standard_tokens(
    http: &Arc<dyn HttpTransport>,
    clock: &Arc<dyn Clock>,
    meta: &AuthServerMetadata,
    client_id: &str,
    refresh_token: &str,
    server_url: &str,
) -> Result<Tokens, OAuthError> {
    let resource = url::Url::parse(server_url)
        .map_err(|e| OAuthError::Token(format!("invalid MCP server URL: {e}")))?
        .to_string();
    for attempt in 0_u32..3 {
        match refresh_tokens_once(
            http,
            clock,
            meta,
            client_id,
            None,
            refresh_token,
            Some(&resource),
            true,
        )
        .await
        {
            Ok(tokens) => return Ok(tokens),
            Err(error) if attempt < 2 && retryable_standard_refresh(&error) => {
                tokio::time::sleep(Duration::from_millis(1_000_u64 << attempt)).await;
            }
            Err(error) => return Err(error),
        }
    }
    unreachable!("the three-attempt refresh loop always returns")
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn refresh_stored_standard_tokens(
    http: &Arc<dyn HttpTransport>,
    clock: &Arc<dyn Clock>,
    oauth: &lingxi_core::host::McpOAuthConfigDto,
    server_url: &str,
    storage: &Arc<dyn lingxi_core::host::SecureStorage>,
    key: &str,
    identity: &McpOAuthIdentity,
    refresh_token: &str,
    resource_metadata_url: Option<&str>,
) -> Result<Tokens, OAuthError> {
    let mut state = session::load(storage, key).await?;
    // Native clientInformation serves an existing registration before a
    // configured client ID. Migrate pre-session LingXi credentials without
    // inventing a redirect URI or replacing an existing issuer binding.
    let mut migrated_registration = false;
    if state.client_registration.is_none() {
        if let Some(stored) = load_tokens(storage, key).await? {
            if let Some(client_id) = stored.client_id.filter(|id| !id.is_empty()) {
                let mut registration = serde_json::Map::new();
                registration.insert("client_id".into(), serde_json::Value::String(client_id));
                if let Some(secret) = stored.client_secret {
                    registration.insert("client_secret".into(), serde_json::Value::String(secret));
                }
                state.client_registration =
                    Some(serde_json::Value::Object(registration).to_string());
                migrated_registration = true;
            }
        }
    }
    let legacy_registration = migrated_registration
        .then(|| state.client_registration.clone())
        .flatten();
    let discovered = discover_with_session(
        http,
        server_url,
        oauth,
        resource_metadata_url,
        &state,
        Some((storage, key, clock.now(), identity.strict_issuer_echo)),
    )
    .await?;
    // Discovery may have refreshed/persisted its cache. Keep that state (or
    // a concurrent registration winner) when adding the legacy client stamp.
    state = session::load(storage, key).await?;
    if state.client_registration.is_none() && migrated_registration {
        state.client_registration = legacy_registration;
    }
    validate_issuer_echo(
        &discovered.authorization_server_url,
        discovered.issuer.as_deref(),
        identity.strict_issuer_echo,
    )?;
    if discovered.authorization_metadata.is_none() {
        return Err(OAuthError::Discovery(
            "Failed to discover OAuth metadata".into(),
        ));
    }
    let client = state.resolve_client(
        oauth.client_id.as_deref(),
        &discovered.issuer_units,
        None,
        identity,
    );
    let client = match client {
        Some(client) => client,
        None => {
            let stored = load_tokens(storage, key)
                .await?
                .ok_or_else(|| OAuthError::Token("No client information available".into()))?;
            if state
                .client_issuer
                .as_ref()
                .is_some_and(|issuer| !session::issuer_equal(issuer, &discovered.issuer_units))
            {
                return Err(OAuthError::Token(
                    "OAuth authorization server does not match registered client issuer".into(),
                ));
            }
            let id = stored
                .client_id
                .or_else(|| oauth.client_id.clone())
                .unwrap_or_default();
            session::ClientInformation {
                client_id: id.clone(),
                client_secret: stored
                    .client_secret
                    .or(state.configured_client_secret.clone()),
                token_endpoint_auth_method: None,
                raw: serde_json::json!({"client_id":id}).to_string(),
            }
        }
    };
    if migrated_registration {
        if state.client_issuer.is_none() {
            state.client_issuer = Some(discovered.issuer_units.clone());
        }
        session::save(storage, clock, key, &state).await?;
    }
    let resource = url::Url::parse(server_url)
        .map_err(|error| OAuthError::Token(error.to_string()))?
        .to_string();
    for attempt in 0_u32..3 {
        match refresh_tokens_once_raw(
            http,
            clock,
            &discovered.metadata,
            &client.client_id,
            client.client_secret.as_deref(),
            client.token_endpoint_auth_method.as_deref(),
            refresh_token,
            Some(&resource),
            true,
        )
        .await
        {
            Ok((tokens, raw)) => {
                state.token_response = Some(raw);
                state.save_client(
                    &client,
                    discovered.issuer_units.clone(),
                    state
                        .redirect_uri
                        .clone()
                        .as_deref()
                        .unwrap_or("http://localhost/callback"),
                );
                session::save(storage, clock, key, &state).await?;
                return Ok(tokens);
            }
            Err(error) if attempt < 2 && retryable_standard_refresh(&error) => {
                tokio::time::sleep(Duration::from_millis(1000_u64 << attempt)).await
            }
            Err(error) => return Err(error),
        }
    }
    unreachable!()
}

async fn refresh_tokens_once(
    http: &Arc<dyn HttpTransport>,
    clock: &Arc<dyn Clock>,
    meta: &AuthServerMetadata,
    client_id: &str,
    client_secret: Option<&str>,
    refresh_token: &str,
    resource: Option<&str>,
    standard_error_mapping: bool,
) -> Result<Tokens, OAuthError> {
    refresh_tokens_once_raw(
        http,
        clock,
        meta,
        client_id,
        client_secret,
        None,
        refresh_token,
        resource,
        standard_error_mapping,
    )
    .await
    .map(|(tokens, _)| tokens)
}

#[allow(clippy::too_many_arguments)]
async fn refresh_tokens_once_raw(
    http: &Arc<dyn HttpTransport>,
    clock: &Arc<dyn Clock>,
    meta: &AuthServerMetadata,
    client_id: &str,
    client_secret: Option<&str>,
    registered_auth_method: Option<&str>,
    refresh_token: &str,
    resource: Option<&str>,
    standard_error_mapping: bool,
) -> Result<(Tokens, String), OAuthError> {
    let mut form = vec![
        ("grant_type", "refresh_token"),
        ("refresh_token", refresh_token),
    ];
    if let Some(resource) = resource {
        form.push(("resource", resource));
    }
    let extra_headers = apply_token_client_auth(
        meta,
        client_id,
        client_secret,
        registered_auth_method,
        &mut form,
    )?;
    match post_token_grant_with_headers(http, clock, &meta.token_endpoint, &form, &extra_headers)
        .await
    {
        Ok((mut tokens, _status, body)) => {
            // RFC 6749 §6: a refresh response MAY omit a new refresh token, in
            // which case the existing one stays valid — carry it forward.
            if tokens.refresh_token.is_none() {
                tokens.refresh_token = Some(Secret::new(refresh_token.to_string()));
            }
            // Persist the client_id used so the NEXT refresh re-sends it.
            tokens.client_id = Some(client_id.to_string());
            Ok((tokens, body))
        }
        Err(OAuthError::Token(msg)) if standard_error_mapping => {
            if oauth_error_code(&msg).as_deref() == Some("invalid_grant") {
                Err(OAuthError::RefreshRejected(msg))
            } else {
                Err(OAuthError::Token(msg))
            }
        }
        Err(OAuthError::Token(msg)) if msg.starts_with("status 4") => {
            Err(OAuthError::RefreshRejected(msg))
        }
        Err(e) => Err(e),
    }
}

fn oauth_error_code(message: &str) -> Option<String> {
    let (_, body) = message.split_once(": ")?;
    serde_json::from_str::<serde_json::Value>(body)
        .ok()?
        .get("error")?
        .as_str()
        .map(str::to_owned)
}

fn retryable_standard_refresh(error: &OAuthError) -> bool {
    let OAuthError::Token(message) = error else {
        return false;
    };
    if let Some(detail) = message.strip_prefix("transport: ") {
        let lower = detail.to_ascii_lowercase();
        return ["timeout", "timed out", "etimedout", "econnreset"]
            .iter()
            .any(|needle| lower.contains(needle));
    }
    if !message.starts_with("status ") {
        // A decoded token/schema error (for example a missing access_token)
        // is deterministic and the SDK does not retry it.
        return false;
    }
    match oauth_error_code(message).as_deref() {
        Some("server_error" | "temporarily_unavailable" | "too_many_requests") => true,
        Some(
            "invalid_request"
            | "invalid_client"
            | "invalid_grant"
            | "unauthorized_client"
            | "unsupported_grant_type"
            | "invalid_scope"
            | "access_denied"
            | "unsupported_response_type"
            | "unsupported_token_type"
            | "invalid_token"
            | "method_not_allowed"
            | "invalid_client_metadata"
            | "insufficient_scope"
            | "invalid_target"
            | "invalid_redirect_uri",
        ) => false,
        // SDK error bodies that fail JSON/schema parsing become ServerError;
        // an unrecognized OAuth error code is also classified as transient.
        _ => true,
    }
}

// ---------------------------------------------------------------------------
// Full interactive flow orchestration.
// ---------------------------------------------------------------------------

/// Callback the host uses to surface the authorization URL (open a browser,
/// print a link, etc.). Invoked once, after the loopback listener has bound.
pub type OnAuthorizationUrl = Arc<dyn Fn(&str) + Send + Sync>;

/// The curated scope for a no-explicit-scope request — 1:1 with claude-code's
/// `getCuratedMetadataScope` (cc 2.1.196 fix: "MCP OAuth: no-scope request must
/// not ask for full `scopes_supported` catalog"):
///
/// 1. the non-standard `scope` metadata string when published, else
/// 2. the non-standard `default_scope` metadata string, else
/// 3. the full `scopes_supported` catalog ONLY when the user explicitly
///    configured `authServerMetadataUrl` for this server
///    (`has_explicit_metadata_url`), else
/// 4. EMPTY — the request carries no `scope` parameter at all.
///
/// Before the fix the catalog was requested unconditionally, over-asking the
/// authorization server for every advertised scope.
fn curated_metadata_scope(meta: &AuthServerMetadata, has_explicit_metadata_url: bool) -> String {
    if let Some(s) = meta.scope.as_deref().or(meta.default_scope.as_deref()) {
        return s.to_string();
    }
    if has_explicit_metadata_url {
        return meta
            .scopes_supported
            .as_ref()
            .map(|s| s.join(" "))
            .unwrap_or_default();
    }
    String::new()
}

/// Native SDK Gd: explicit step-up scope, PRM advertised scopes, then the
/// public client's metadata scope. Public clients advertise refresh_token.
fn sdk_requested_scope(
    requested: Option<&str>,
    resource_scopes: Option<&[String]>,
    client_scope: Option<&str>,
    metadata: &AuthServerMetadata,
) -> Option<String> {
    let prm_scope = resource_scopes.map(|scopes| scopes.join(" "));
    let mut scope = requested
        .filter(|scope| !scope.is_empty())
        .or_else(|| prm_scope.as_deref().filter(|scope| !scope.is_empty()))
        .or(client_scope)
        .map(str::to_owned);
    if let Some(value) = scope.as_mut().filter(|scope| !scope.is_empty()) {
        if metadata
            .scopes_supported
            .as_ref()
            .is_some_and(|scopes| scopes.iter().any(|scope| scope == "offline_access"))
            && !value.split(' ').any(|scope| scope == "offline_access")
        {
            value.push_str(" offline_access");
        }
    }
    scope
}

/// Append `offline_access` to the authorize-URL scope when the server
/// advertises it — 1:1 with the binary's `D$p(e,t)`. `scope` mirrors JS `e`:
/// `None` is JS `null` (no scope resolved at all), `Some(s)` a resolved scope
/// string (possibly empty). The binary:
///
/// ```js
/// function D$p(e,t){
///   if(e!==null && e.split(" ").includes("offline_access")) return e;
///   if(!t?.scopes_supported?.includes("offline_access")) return e;
///   return e===null ? "offline_access" : `${e} offline_access`;
/// }
/// ```
///
/// Applied ONLY to the authorize URL (the binary's `redirectToAuthorization`),
/// never to the DCR client metadata.
fn with_offline_access(scope: Option<&str>, meta: &AuthServerMetadata) -> Option<String> {
    // if(e!==null && e.split(" ").includes("offline_access")) return e;
    if let Some(s) = scope {
        if s.split(' ').any(|x| x == "offline_access") {
            return Some(s.to_string());
        }
    }
    // if(!t?.scopes_supported?.includes("offline_access")) return e;
    let advertised = meta
        .scopes_supported
        .as_ref()
        .is_some_and(|s| s.iter().any(|x| x == "offline_access"));
    if !advertised {
        return scope.map(str::to_string);
    }
    // return e===null ? "offline_access" : `${e} offline_access`
    Some(match scope {
        None => "offline_access".to_string(),
        Some(s) => format!("{s} offline_access"),
    })
}

/// The final `scope` parameter for the authorize URL — 1:1 with the binary's
/// `redirectToAuthorization` scope resolution. `scope` is the already-resolved
/// request scope (step-up override or `curated_metadata_scope`), possibly
/// empty; `has_explicit_metadata_url` is whether the user configured
/// `authServerMetadataUrl`. Returns the string to place in the URL — empty ⇒
/// omit the `scope` parameter entirely.
///
/// ```js
/// t = authServerMetadataUrl ? getCuratedMetadataScope() : undefined
/// n = <scope already in the URL>              // absent when empty
/// r = t ?? n                                  // JS nullish
/// o = r === null ? null : D$p(r, metadata)    // offline_access appender
/// // URL keeps `o` when non-null, else `n`
/// ```
///
/// The `r === null` guard is why a genuine no-scope request (no explicit
/// metadata URL, no curated scope) stays scope-less even when the server
/// advertises `offline_access` — the cc 2.1.196 "don't over-ask" fix.
#[cfg(test)]
fn authorize_url_scope(
    scope: &str,
    has_explicit_metadata_url: bool,
    meta: &AuthServerMetadata,
) -> String {
    // n = the scope actually placed in the URL (absent when empty).
    let n: Option<&str> = (!scope.is_empty()).then_some(scope);
    // t = authServerMetadataUrl ? getCuratedMetadataScope() : undefined.
    let t: Option<&str> = has_explicit_metadata_url.then_some(scope);
    // r = t ?? n.
    let r: Option<&str> = t.or(n);
    // o = r === null ? null : D$p(r); URL carries `o` when non-null.
    r.and_then(|rs| with_offline_access(Some(rs), meta))
        .unwrap_or_default()
}

/// Drive the full interactive OAuth flow for a remote MCP server:
/// discovery → (DCR) → PKCE → bind loopback listener → build authorize URL →
/// surface it via `on_auth_url` → accept the redirect → exchange the code.
///
/// `server_url` is the MCP endpoint; `server_name` labels the DCR client
/// (`LingXi (${server_name})`); `oauth` is the static config DTO (its
/// `client_id` skips DCR, its `callback_port` pins the loopback port, its
/// `auth_server_metadata_url` overrides discovery).
///
/// # Errors
/// Any [`OAuthError`] from the constituent steps.
///
/// This is the CLI's standalone entry point (`mcp login`, `apps/cli/src/
/// commands/mcp.rs`) — a user-initiated flow with no live connect-time
/// `WWW-Authenticate` challenge to consult, so discovery always uses the
/// well-known guess. [`crate::registry::McpRegistry`] drives the flow off a
/// LIVE 401/403 instead, via the crate-internal
/// [`perform_oauth_flow_for_reauth`], which can supply a challenge-named
/// `resource_metadata` URL (§24c).
pub async fn perform_oauth_flow(
    http: &Arc<dyn HttpTransport>,
    clock: &Arc<dyn Clock>,
    oauth: &lingxi_core::host::McpOAuthConfigDto,
    server_name: &str,
    server_url: &str,
    on_auth_url: &OnAuthorizationUrl,
    telemetry: Option<&McpOAuthTelemetryContext>,
    scope_override: Option<&str>,
) -> Result<Tokens, OAuthError> {
    perform_oauth_flow_inner(
        http,
        clock,
        oauth,
        server_name,
        server_url,
        on_auth_url,
        telemetry,
        scope_override,
        None,
        None,
        None,
        None,
    )
    .await
}

/// Drive the OAuth flow while also accepting a pasted callback URL or raw
/// authorization code from `manual_input`. The loopback listener remains live,
/// so a browser on the same host can still complete the callback normally; the
/// first valid source wins. This is the headless/SSH companion to
/// [`perform_oauth_flow`] (same no-live-challenge caveat above).
pub async fn perform_oauth_flow_with_manual_input(
    http: &Arc<dyn HttpTransport>,
    clock: &Arc<dyn Clock>,
    oauth: &lingxi_core::host::McpOAuthConfigDto,
    server_name: &str,
    server_url: &str,
    on_auth_url: &OnAuthorizationUrl,
    telemetry: Option<&McpOAuthTelemetryContext>,
    scope_override: Option<&str>,
    manual_input: &mut (dyn AsyncBufRead + Unpin + Send),
) -> Result<Tokens, OAuthError> {
    perform_oauth_flow_inner(
        http,
        clock,
        oauth,
        server_name,
        server_url,
        on_auth_url,
        telemetry,
        scope_override,
        None,
        Some(manual_input),
        None,
        None,
    )
    .await
}

/// [`perform_oauth_flow`], plus a `resource_metadata_url` extracted from the
/// live `WWW-Authenticate` challenge that triggered this flow (a connect-time
/// 401 reauth, or a 403 `insufficient_scope` step-up) — §24c. Used only by
/// [`crate::registry::McpRegistry`]; the CLI's `mcp login` has no such
/// challenge in scope and keeps calling the two functions above.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn perform_oauth_flow_for_reauth(
    http: &Arc<dyn HttpTransport>,
    clock: &Arc<dyn Clock>,
    oauth: &lingxi_core::host::McpOAuthConfigDto,
    server_name: &str,
    server_url: &str,
    on_auth_url: &OnAuthorizationUrl,
    telemetry: Option<&McpOAuthTelemetryContext>,
    scope_override: Option<&str>,
    resource_metadata_url: Option<&str>,
) -> Result<Tokens, OAuthError> {
    perform_oauth_flow_inner(
        http,
        clock,
        oauth,
        server_name,
        server_url,
        on_auth_url,
        telemetry,
        scope_override,
        resource_metadata_url,
        None,
        None,
        None,
    )
    .await
}

#[derive(Clone, Copy)]
struct OAuthFlowPersistence<'a> {
    storage: &'a Arc<dyn lingxi_core::host::SecureStorage>,
    key: &'a str,
    identity: &'a McpOAuthIdentity,
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn perform_oauth_flow_stored(
    http: &Arc<dyn HttpTransport>,
    clock: &Arc<dyn Clock>,
    oauth: &lingxi_core::host::McpOAuthConfigDto,
    server_name: &str,
    server_url: &str,
    on_auth_url: &OnAuthorizationUrl,
    telemetry: Option<&McpOAuthTelemetryContext>,
    scope_override: Option<&str>,
    resource_metadata_url: Option<&str>,
    storage: &Arc<dyn lingxi_core::host::SecureStorage>,
    key: &str,
    identity: &McpOAuthIdentity,
) -> Result<Tokens, OAuthError> {
    perform_oauth_flow_inner(
        http,
        clock,
        oauth,
        server_name,
        server_url,
        on_auth_url,
        telemetry,
        scope_override,
        resource_metadata_url,
        None,
        Some(OAuthFlowPersistence {
            storage,
            key,
            identity,
        }),
        None,
    )
    .await
}

struct FlowDiscoveryCacheEntry {
    owner: std::sync::Weak<dyn lingxi_core::host::SecureStorage>,
    server_url: String,
    at_millis: f64,
    strict_issuer_echo: bool,
    discovered: DiscoveredAuthServer,
}
fn flow_discovery_cache(
) -> &'static std::sync::Mutex<std::collections::HashMap<String, Vec<FlowDiscoveryCacheEntry>>> {
    static CACHE: std::sync::OnceLock<
        std::sync::Mutex<std::collections::HashMap<String, Vec<FlowDiscoveryCacheEntry>>>,
    > = std::sync::OnceLock::new();
    CACHE.get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()))
}
pub(crate) fn invalidate_flow_discovery(
    storage: &Arc<dyn lingxi_core::host::SecureStorage>,
    key: &str,
) {
    let mut cache = flow_discovery_cache().lock().unwrap();
    if let Some(entries) = cache.get_mut(key) {
        entries.retain(|entry| {
            entry
                .owner
                .upgrade()
                .is_some_and(|owner| !Arc::ptr_eq(&owner, storage))
        });
        if entries.is_empty() {
            cache.remove(key);
        }
    }
}

async fn discover_with_session(
    http: &Arc<dyn HttpTransport>,
    server_url: &str,
    oauth: &lingxi_core::host::McpOAuthConfigDto,
    resource_hint: Option<&str>,
    state: &session::OAuthSessionState,
    cache: Option<(
        &Arc<dyn lingxi_core::host::SecureStorage>,
        &str,
        SystemTime,
        bool,
    )>,
) -> Result<DiscoveredAuthServer, OAuthError> {
    if oauth.auth_server_metadata_url.is_none() && resource_hint.is_none() {
        if let Some((storage, key, now, strict)) = cache {
            let now = date_now_millis(now);
            if let Some(cached) = flow_discovery_cache()
                .lock()
                .unwrap()
                .get(key)
                .and_then(|entries| {
                    entries.iter().find(|entry| {
                        entry
                            .owner
                            .upgrade()
                            .is_some_and(|owner| Arc::ptr_eq(&owner, storage))
                            && entry.server_url == server_url
                            && entry.strict_issuer_echo == strict
                            && now - entry.at_millis < 600_000.0
                    })
                })
                .map(|entry| entry.discovered.clone())
            {
                return Ok(cached);
            }
        }
    }
    let discovered =
        discover_with_session_uncached(http, server_url, oauth, resource_hint, state).await?;
    if oauth.auth_server_metadata_url.is_none() {
        if let Some((storage, key, now, strict)) = cache {
            let now = date_now_millis(now);
            let mut cache = flow_discovery_cache().lock().unwrap();
            // Bound retained discovery documents across abandoned server names.
            // Sweep only on insertion, never on a cache hit.
            let mut count = 0;
            cache.retain(|name, bucket| {
                bucket.retain(|entry| {
                    now - entry.at_millis < 600_000.0
                        && entry
                            .owner
                            .upgrade()
                            .is_some_and(|owner| name != key || !Arc::ptr_eq(&owner, storage))
                });
                count += bucket.len();
                !bucket.is_empty()
            });
            if count >= 256 {
                let oldest = cache
                    .iter()
                    .flat_map(|(name, bucket)| {
                        bucket
                            .iter()
                            .enumerate()
                            .map(move |(i, e)| (name, i, e.at_millis))
                    })
                    .min_by(|a, b| a.2.total_cmp(&b.2))
                    .map(|(name, i, _)| (name.clone(), i));
                if let Some((name, i)) = oldest {
                    if let Some(entries) = cache.get_mut(&name) {
                        entries.swap_remove(i);
                        if entries.is_empty() {
                            cache.remove(&name);
                        }
                    }
                }
            }
            let entries = cache.entry(key.to_owned()).or_default();
            entries.push(FlowDiscoveryCacheEntry {
                owner: Arc::downgrade(storage),
                server_url: server_url.into(),
                at_millis: now,
                strict_issuer_echo: strict,
                discovered: discovered.clone(),
            });
        }
    }
    Ok(discovered)
}

async fn discover_with_session_uncached(
    http: &Arc<dyn HttpTransport>,
    server_url: &str,
    oauth: &lingxi_core::host::McpOAuthConfigDto,
    resource_hint: Option<&str>,
    state: &session::OAuthSessionState,
) -> Result<DiscoveredAuthServer, OAuthError> {
    if oauth.auth_server_metadata_url.is_none() {
        if let Some(cached) = state.discovery.as_ref() {
            let metadata = match cached.authorization_metadata.as_deref() {
                Some(raw) => Some(parse_authorization_document(raw, false)?),
                None => {
                    discover_authorization_metadata(http, &cached.authorization_server_url).await?
                }
            };
            {
                let resource = discover_protected_resource(
                    http,
                    server_url,
                    resource_hint.or(cached.resource_metadata_url.as_deref()),
                )
                .await?;
                let scopes = resource
                    .as_ref()
                    .and_then(|(metadata, _)| metadata.scopes_supported.clone());
                return match metadata {
                    Some(metadata) => discovered_metadata(
                        metadata,
                        resource.map(|(_, resource)| resource),
                        scopes,
                        &cached.authorization_server_url,
                    ),
                    None => default_discovered(
                        &cached.authorization_server_url,
                        resource.map(|(_, resource)| resource),
                        scopes,
                    ),
                };
            }
        }
    }
    discover_auth_server_for_flow(
        http,
        server_url,
        oauth.auth_server_metadata_url.as_deref(),
        resource_hint,
        true,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn perform_oauth_flow_inner(
    http: &Arc<dyn HttpTransport>,
    clock: &Arc<dyn Clock>,
    oauth: &lingxi_core::host::McpOAuthConfigDto,
    server_name: &str,
    server_url: &str,
    on_auth_url: &OnAuthorizationUrl,
    telemetry: Option<&McpOAuthTelemetryContext>,
    scope_override: Option<&str>,
    resource_metadata_url: Option<&str>,
    manual_input: Option<&mut (dyn AsyncBufRead + Unpin + Send)>,
    persistence: Option<OAuthFlowPersistence<'_>>,
    sdk: Option<sdk_flow::Attempt<'_>>,
) -> Result<Tokens, OAuthError> {
    let flow_attempt_id = new_flow_attempt_id();
    emit_oauth_flow_start(telemetry, &flow_attempt_id);

    let result: Result<Tokens, OAuthError> = async {
    let default_identity=McpOAuthIdentity::default();
    let identity=persistence.map(|context|context.identity).unwrap_or(&default_identity);
    let mut session_state=match persistence {Some(context)=>session::load(context.storage,context.key).await?,None=>session::OAuthSessionState::default()};
    // Preserve legacy public-client entries while adding the native issuer stamp.
    if session_state.client_registration.is_none() {
        if let Some(context)=persistence {
            if let Some(stored)=load_tokens(context.storage,context.key).await? {
                if let Some(client_id)=stored.client_id {
                    session_state.client_registration=Some(serde_json::json!({"client_id":client_id,"client_secret":stored.client_secret}).to_string());
                }
            }
        }
    }
    let discovered=discover_with_session(http,server_url,oauth,resource_metadata_url,&session_state,persistence.map(|context|(context.storage,context.key,clock.now(),identity.strict_issuer_echo))).await?;
    if discovered.authorization_metadata.is_some() {validate_issuer_echo(&discovered.authorization_server_url,discovered.issuer.as_deref(),identity.strict_issuer_echo)?;}
    let meta = &discovered.metadata;

    // 2. Bind the loopback listener FIRST so the redirect_uri is known before
    //    the authorize URL is built (claude-code's listen(0) pattern). A
    //    configured `callback_port` pins the port; otherwise the OS assigns one.
    let callback_port=oauth.callback_port.or_else(||session::saved_callback_port(&session_state)).unwrap_or(0);
    let listener = CallbackListener::bind(callback_port).await?;
    let port = listener.port();
    let redirect_uri = sdk.as_ref().and_then(|attempt|attempt.redirect_uri).map(str::to_owned).unwrap_or_else(||format!("http://localhost:{port}/callback"));

    // The SDK resolves requested scope, PRM scopes, then client metadata.
    // Its offline_access addition also belongs in DCR, before the provider's
    // later configured-scope override in redirectToAuthorization.
    let curated_scope = curated_metadata_scope(meta, oauth.auth_server_metadata_url.is_some());
    let scope = sdk_requested_scope(
        scope_override,
        discovered.resource_scopes_supported.as_deref(),
        Some(&curated_scope),
        meta,
    );

    let mut client=session_state.resolve_client(oauth.client_id.as_deref(),&discovered.issuer_units,Some(&redirect_uri),identity);
    if client.is_none() {
        let metadata_url=identity.metadata_url()?;
        client=if discovered.cimd_supported && metadata_url.is_some() && session::loopback_callback(&redirect_uri) {
            let client_id=metadata_url.unwrap().to_owned();
            Some(session::ClientInformation {raw:serde_json::json!({"client_id":client_id}).to_string(),client_id,client_secret:None,token_endpoint_auth_method:None})
        } else {
            let reg=meta.registration_endpoint.as_deref().ok_or_else(||OAuthError::Registration("Incompatible auth server: does not support dynamic client registration".into()))?;
            Some(register_client_information(http,reg,&redirect_uri,server_name,scope.as_deref().filter(|scope|!scope.is_empty()),!curated_scope.is_empty(),identity).await?)
        };
    }
    let client=client.expect("configured, CIMD, or registered client");
    let client_id=&client.client_id;
    session_state.save_client(&client,discovered.issuer_units.clone(),&redirect_uri);
    let binding=oauth.auth_server_metadata_url.as_ref().map(|url|session::MetadataBinding::Configured(url.clone())).unwrap_or(session::MetadataBinding::Default);
    let previous=session_state.discovery.take();
    session_state.discovery=Some(match previous {
        Some(previous) if previous.metadata_binding!=session::MetadataBinding::Unstamped=>previous,
        _=>session::StoredDiscovery {authorization_server_url:discovered.authorization_server_url.clone(),oauth_metadata_found:discovered.authorization_metadata.is_some(),metadata_binding:if discovered.authorization_metadata.is_some(){binding}else{session::MetadataBinding::Unstamped},resource_metadata_url:resource_metadata_url.map(str::to_owned),authorization_metadata:None,xaa_pinned:false},
    });
    if let Some(context)=persistence {session::save(context.storage,clock,context.key,&session_state).await?;}
    if let Some(raw)=discovered.authorization_metadata.as_deref() {
        let document=schemas::validate_authorization(raw,false).map_err(OAuthError::Discovery)?;
        if !projection_strings(document.projection(),"/response_types_supported").unwrap_or_default().iter().any(|value|value=="code") {return Err(OAuthError::Discovery("Incompatible auth server: does not support response type code".into()));}
        if projection_strings(document.projection(),"/code_challenge_methods_supported").is_some_and(|values|!values.iter().any(|value|value=="S256")) {return Err(OAuthError::Discovery("Incompatible auth server: does not support code challenge method S256".into()));}
    }

    // The application overrides SDK scope with explicit server configuration
    // except during step-up. Preserve an explicitly empty curated scope.
    let configured_scope = if scope_override.is_some_and(|scope| !scope.is_empty()) {
        None
    } else {
        oauth.scopes.as_deref().filter(|scope| !scope.is_empty()).or_else(||
            oauth.auth_server_metadata_url.as_ref().map(|_| curated_scope.as_str()))
    };
    let (verifier, challenge) = generate_pkce();
    let state = generate_state_token();
    let auth_url = authorize_url_from_material_with_scope(
        &meta.authorization_endpoint,
        &client_id,
        &redirect_uri,
        scope.as_deref().unwrap_or_default(),
        discovered.resource.as_deref(),
        &state,
        &challenge,
        Some((meta, configured_scope)),
    );
    on_auth_url(&auth_url);
    if let Some(attempt)=sdk.as_ref() {attempt.control.publish(&auth_url,port,&state,attempt.redirect_uri.is_some());}

    // 6. Wait for the redirect, validate state, capture the code. `redirect_uri`
    //    is echoed into the listener's 404 page ("registered redirect_uri must
    //    be {T}").
    let code = if let Some(attempt)=sdk.as_ref() {
        attempt.control.wait_for_callback(listener,&state,&redirect_uri,discovered.issuer.as_ref().map(|_|discovered.issuer_units.as_slice()),discovered.issuer_parameter_supported).await?
    } else if let Some(input) = manual_input {
        let callback=listener.accept_with_issuer_units(&state,&redirect_uri,discovered.issuer.as_ref().map(|_|discovered.issuer_units.as_slice()),discovered.issuer_parameter_supported);
        tokio::pin!(callback);
        let deadline=tokio::time::sleep(OAUTH_CALLBACK_TIMEOUT);
        tokio::pin!(deadline);
        let mut line=String::new();
        loop {
            line.clear();
            tokio::select! {
                params=&mut callback=>break params?.code,
                _=&mut deadline=>return Err(OAuthError::Callback("Authentication timeout".into())),
                read=input.read_line(&mut line)=>{
                    let bytes=read.map_err(|error|OAuthError::Callback(format!("read manual callback: {error}")))?;
                    if bytes==0 {return Err(OAuthError::Callback("stdin closed before an authorization callback or code was provided".into()));}
                    if let Some(result)=try_manual_callback_url(&line,&state,discovered.issuer.as_deref(),discovered.issuer_parameter_supported) {break result?;}
                }
            }
        }
    } else {
        // Bound the browser-callback wait: an OAuth that the user never
        // completes must not hang forever (nor, on the MCP connect path, hold
        // the per-server lifecycle lock indefinitely). 5 minutes mirrors the
        // oracle's browser-authorization deadline.
        match tokio::time::timeout(
            OAUTH_CALLBACK_TIMEOUT,
            listener.accept_with_issuer_units(
                &state,
                &redirect_uri,
                discovered.issuer.as_ref().map(|_|discovered.issuer_units.as_slice()),
                discovered.issuer_parameter_supported,
            ),
        )
        .await
        {
            Ok(result) => result?.code,
            Err(_elapsed) => {
                return Err(OAuthError::Callback(
                    "Authentication timeout".into(),
                ))
            }
        }
    };

    // Use the same in-memory discovery snapshot on the callback leg, while
    // rereading client information to exclude concurrent foreign registration.
    let callback_client=if let Some(context)=persistence {
        session::load(context.storage,context.key).await?.resolve_client(oauth.client_id.as_deref(),&discovered.issuer_units,Some(&redirect_uri),identity).ok_or_else(||OAuthError::Token("Existing OAuth client information is required when exchanging an authorization code".into()))?
    } else {client.clone()};
    let result=exchange_code_with_client_raw(http,clock,meta,&callback_client.client_id,callback_client.client_secret.as_deref(),callback_client.token_endpoint_auth_method.as_deref(),&code,&verifier,&redirect_uri,discovered.resource.as_deref()).await;
    match result {
        Ok((tokens,raw))=>{
            session_state.token_response=Some(raw);
            if let Some(context)=persistence {session::save(context.storage,clock,context.key,&session_state).await?;}
            Ok(tokens)
        }
        Err(error)=>{
            if let Some(context)=persistence {
                if let Some(code)=oauth_error_code(&error.to_string()) {
                    if ["invalid_client","unauthorized_client"].contains(&code.as_str()) {session_state.invalidate("client");session_state.invalidate("tokens");}
                    else if code=="invalid_grant" {session_state.invalidate("tokens");}
                    session::save(context.storage,clock,context.key,&session_state).await?;
                }
            }
            Err(error)
        }
    }
    }
    .await;

    match result {
        Ok(tokens) => {
            emit_oauth_flow_success(telemetry, &flow_attempt_id);
            Ok(tokens)
        }
        Err(err) => {
            emit_oauth_flow_error(telemetry, &flow_attempt_id, &err);
            Err(err)
        }
    }
}

fn try_manual_callback_url(
    input: &str,
    state: &str,
    issuer: Option<&str>,
    issuer_required: bool,
) -> Option<Result<String, OAuthError>> {
    let url = url::Url::parse(input.trim()).ok()?;
    let pairs = url.query_pairs().collect::<Vec<_>>();
    let first = |key: &str| {
        pairs
            .iter()
            .find(|(name, _)| name == key)
            .map(|(_, value)| value.as_ref())
    };
    let code = first("code").filter(|value| !value.is_empty());
    let error = first("error").filter(|value| !value.is_empty());
    if code.is_none() && error.is_none() || first("state") != Some(state) {
        return None;
    }
    if let Some(error) = error {
        return Some(Err(OAuthError::Callback(format!(
            "OAuth error: {error} - {}",
            first("error_description").unwrap_or_default()
        ))));
    }
    if let Err(error) = validate_manual_callback_issuer(
        first("iss").filter(|value| !value.is_empty()),
        issuer,
        issuer_required,
    ) {
        return Some(Err(error));
    }
    Some(Ok(code?.to_owned()))
}

/// Parse a headless OAuth response pasted by the user. A bare value is treated
/// as the authorization code. A callback URL/path must carry both `code` and a
/// CSRF `state` matching the flow that produced the authorization URL.
pub fn parse_manual_callback_input(
    input: &str,
    expected_state: &str,
) -> Result<String, OAuthError> {
    parse_manual_callback_input_with_issuer(input, expected_state, None, false)
}

fn parse_manual_callback_input_with_issuer(
    input: &str,
    expected_state: &str,
    expected_issuer: Option<&str>,
    issuer_parameter_supported: bool,
) -> Result<String, OAuthError> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return Err(OAuthError::Callback(
            "empty authorization callback or code".into(),
        ));
    }

    let query = if let Some((_, query)) = trimmed.split_once('?') {
        query.split('#').next().unwrap_or(query)
    } else {
        validate_manual_callback_issuer(None, expected_issuer, issuer_parameter_supported)?;
        return Ok(trimmed.to_string());
    };

    let mut code = None;
    let mut state = None;
    let mut provider_error = None;
    let mut issuer = None;
    let mut issuer_seen = false;
    for (key, value) in url::form_urlencoded::parse(query.as_bytes()) {
        match key.as_ref() {
            "code" if code.is_none() => code = Some(value.into_owned()),
            "state" if state.is_none() => state = Some(value.into_owned()),
            "error" if provider_error.is_none() => provider_error = Some(value.into_owned()),
            "iss" if !issuer_seen => {
                let value = value.into_owned();
                issuer = (!value.is_empty()).then_some(value);
                issuer_seen = true;
            }
            _ => {}
        }
    }
    if let Some(error) = provider_error {
        return Err(OAuthError::Callback(format!(
            "authorization server returned {error}"
        )));
    }
    if state.as_deref() != Some(expected_state) {
        return Err(OAuthError::Callback("state mismatch".into()));
    }
    let code = code
        .filter(|value| !value.is_empty())
        .ok_or_else(|| OAuthError::Callback("callback is missing code".into()))?;
    validate_manual_callback_issuer(
        issuer.as_deref(),
        expected_issuer,
        issuer_parameter_supported,
    )?;
    Ok(code)
}

fn validate_manual_callback_issuer(
    issuer: Option<&str>,
    expected_issuer: Option<&str>,
    issuer_parameter_supported: bool,
) -> Result<(), OAuthError> {
    let Some(expected_issuer) = expected_issuer else {
        return Ok(());
    };
    match issuer {
        Some(issuer) if issuer != expected_issuer => Err(OAuthError::Callback(
            "authorization response issuer does not match metadata issuer".into(),
        )),
        None if issuer_parameter_supported => Err(OAuthError::Callback(
            "authorization response is missing the required issuer".into(),
        )),
        _ => Ok(()),
    }
}

// ---------------------------------------------------------------------------
// getServerKey (auth.ts:325-341) + secure-storage persistence.
// ---------------------------------------------------------------------------

/// `lingxi-secret` service name under which MCP OAuth tokens are stored.
pub const MCP_OAUTH_SERVICE: &str = "mcp-oauth";

/// Stable per-server credential key: `name|sha256({type,url,headers})[..16]`.
///
/// Byte-for-byte the shape of claude-code's `getServerKey` (auth.ts:325-341):
/// the config hash is `sha256` of a JSON object with exactly `{type, url,
/// headers}` (headers default to `{}`), hex, first 16 chars.
#[must_use]
pub fn server_key(name: &str, spec: &McpTransportSpec) -> String {
    let empty: lingxi_core::host::McpHeaders = lingxi_core::host::McpHeaders::new();
    let (kind, url, headers) = match spec {
        McpTransportSpec::Sse { url, headers, .. } => ("sse", url.as_str(), headers),
        McpTransportSpec::Http { url, headers, .. } => ("http", url.as_str(), headers),
        // Non-remote specs never reach OAuth; fall back to the kind label.
        other => (other.kind(), "", &empty),
    };
    // claude-code: `jsonStringify({type, url, headers})` == plain
    // `JSON.stringify`, which serializes object keys in insertion order
    // (auth.ts:329-333, slowOperations.ts:189). Object key order is therefore
    // `type, url, headers`, and the `headers` object preserves the config's
    // header insertion order (NOT sorted). `serde_json` with `preserve_order`
    // keeps the top-level `json!` keys in source order, and `McpHeaders`
    // (`IndexMap`) serializes its entries in insertion order — so this
    // byte-matches `getServerKey` for any header count/ordering.
    let config_json = serde_json::json!({
        "type": kind,
        "url": url,
        "headers": headers,
    });
    let config_str = serde_json::to_string(&config_json).unwrap_or_default();
    let mut h = Sha256::new();
    h.update(config_str.as_bytes());
    let hash = format!("{:x}", h.finalize());
    format!("{name}|{}", &hash[..16])
}

/// On-disk JSON shape for a stored MCP OAuth token set. The secret strings are
/// the byte payload of a [`lingxi_core::types::SecureStorageData`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StoredTokens {
    /// Bearer access token (plain string inside the encrypted blob).
    pub access_token: String,
    /// Optional refresh token.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub refresh_token: Option<String>,
    /// Native epoch-millisecond expiry. Missing expiry remains `Undefined`;
    /// explicit JSON null remains `Null` after loading.
    #[serde(default, skip_serializing_if = "OAuthExpiry::is_undefined")]
    pub expires_at_millis: OAuthExpiry,
    /// Effective OAuth `client_id` (DCR-issued or configured) these tokens were
    /// minted with — re-sent on silent refresh so public-client auth servers
    /// don't reject an empty `client_id` and force a fresh interactive flow
    /// (auth.ts `saveClientInformation`/`clientInformation`). `#[serde(default)]`
    /// leaves the field absent when the provider record has no id.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_id: Option<String>,
    /// Confidential-client secret these tokens were minted with. Only set for
    /// XAA (cross-app-access) tokens, whose AS uses a confidential client —
    /// strict ASes reject public-client revocation of confidential tokens
    /// (auth.ts:408-410, `revokeToken` `clientSecret`). `None` for ordinary
    /// public-client OAuth. `#[serde(default)]` leaves it absent for those records.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_secret: Option<String>,
    /// Elevated scope cached when a 403 `insufficient_scope` step-up is pending
    /// (auth.ts `stepUpScope`, 1896 / 909). The next interactive flow requests
    /// this scope instead of (re-)probing; cleared once a fresh grant succeeds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub step_up_scope: Option<String>,
}

impl StoredTokens {
    /// Project to live [`Tokens`] (wraps the strings back into `Secret`).
    #[must_use]
    pub fn into_tokens(self) -> Tokens {
        Tokens {
            access_token: Secret::new(self.access_token),
            refresh_token: self.refresh_token.map(Secret::new),
            expires_at: self.expires_at_millis,
            client_id: self.client_id,
        }
    }

    /// Wall-clock expiry of the stored access token (borrowing, no move).
    #[must_use]
    pub fn remaining_seconds(&self, now: SystemTime) -> Option<f64> {
        self.expires_at_millis.remaining_seconds(now)
    }

    /// Native's concurrent refresh winner predicate, before the caller adopts
    /// the newly stored credentials.
    #[must_use]
    pub fn is_fresh_refresh_winner(&self, now: SystemTime) -> bool {
        !self.access_token.is_empty() && self.expires_at_millis.is_fresh_refresh_winner(now)
    }

    /// Build from live [`Tokens`].
    #[must_use]
    pub fn from_tokens(t: &Tokens) -> Self {
        Self {
            access_token: t.access_token.expose_secret().clone(),
            refresh_token: t.refresh_token.as_ref().map(|s| s.expose_secret().clone()),
            expires_at_millis: t.expires_at,
            client_id: t.client_id.clone(),
            // Ordinary OAuth tokens are public-client and carry no step-up
            // scope; XAA wiring sets these directly on the stored blob.
            client_secret: None,
            step_up_scope: None,
        }
    }
}

/// Load the stored token set for `key`, if any.
///
/// # Errors
/// [`OAuthError::Token`] on a storage backend error.
pub async fn load_tokens(
    storage: &Arc<dyn lingxi_core::host::SecureStorage>,
    key: &str,
) -> Result<Option<StoredTokens>, OAuthError> {
    let data = storage
        .retrieve(MCP_OAUTH_SERVICE, key)
        .await
        .map_err(|e| OAuthError::Token(format!("storage retrieve: {e}")))?;
    let Some(data) = data else { return Ok(None) };
    let parsed: StoredTokens = serde_json::from_slice(data.expose_secret_bytes())
        .map_err(|e| OAuthError::Token(format!("decode stored tokens: {e}")))?;
    Ok(Some(parsed))
}

pub(crate) async fn invalidate_standard_credentials(
    storage: &Arc<dyn lingxi_core::host::SecureStorage>,
    clock: &Arc<dyn Clock>,
    key: &str,
    observed: &StoredTokens,
    scope: CredentialInvalidation,
) -> Result<(), OAuthError> {
    let Some(mut current) = load_tokens(storage, key).await? else {
        return Ok(());
    };
    // Match Native's stale-write guard: never invalidate a token/client record
    // that rotated while the rejected refresh was in flight.
    if current.access_token != observed.access_token
        || current.refresh_token != observed.refresh_token
    {
        return Ok(());
    }
    if scope == CredentialInvalidation::All && current.client_id != observed.client_id {
        return Ok(());
    }
    current.access_token.clear();
    current.refresh_token = None;
    current.expires_at_millis = if scope == CredentialInvalidation::All {
        OAuthExpiry::Undefined
    } else {
        OAuthExpiry::Number(0.0)
    };
    if scope == CredentialInvalidation::All {
        current.client_id = None;
        current.client_secret = None;
    }
    store_tokens(storage, clock, key, &current).await?;
    let mut state = session::load(storage, key).await?;
    state.invalidate(if scope == CredentialInvalidation::All {
        "all"
    } else {
        "tokens"
    });
    session::save(storage, clock, key, &state).await
}

#[must_use]
pub(crate) fn discovery_cache_refresh_grant_token(refresh_token: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(refresh_token.as_bytes());
    let hex = format!("{:x}", hasher.finalize());
    format!("grant:{}", &hex[..16])
}

pub(crate) async fn discovery_cache_grant_token(
    storage: &Arc<dyn lingxi_core::host::SecureStorage>,
    key: &str,
) -> Result<Option<String>, OAuthError> {
    let Some(stored) = load_tokens(storage, key).await? else {
        return Ok(Some("grant:none".to_string()));
    };
    Ok(stored
        .refresh_token
        .as_deref()
        .filter(|refresh| !refresh.is_empty())
        .map(discovery_cache_refresh_grant_token))
}

/// Persist an already-built [`StoredTokens`] blob for `key` (used to update
/// side fields like `step_up_scope` without minting fresh [`Tokens`]).
///
/// # Errors
/// [`OAuthError::Token`] on encode or a storage backend error.
pub async fn store_tokens(
    storage: &Arc<dyn lingxi_core::host::SecureStorage>,
    clock: &Arc<dyn Clock>,
    key: &str,
    stored: &StoredTokens,
) -> Result<(), OAuthError> {
    store_tokens_with_telemetry(storage, clock, key, stored, None).await
}

pub async fn store_tokens_with_telemetry(
    storage: &Arc<dyn lingxi_core::host::SecureStorage>,
    clock: &Arc<dyn Clock>,
    key: &str,
    stored: &StoredTokens,
    telemetry: Option<&McpOAuthTelemetryContext>,
) -> Result<(), OAuthError> {
    let bytes =
        serde_json::to_vec(stored).map_err(|e| OAuthError::Token(format!("encode tokens: {e}")))?;
    let metadata = lingxi_core::types::SecureStorageMetadata {
        created_at: clock.now(),
        last_accessed: None,
        kind: lingxi_core::types::SecretKindDto("mcp_oauth_tokens".into()),
    };
    let data = lingxi_core::types::SecureStorageData::new(bytes, metadata);
    retry_storage::write(storage, MCP_OAUTH_SERVICE, key, Some(data))
        .await
        .map_err(|e| {
            if let Some(ctx) = telemetry {
                emit_oauth_token_persist_failed(ctx, "storage_write_failed");
            }
            OAuthError::Token(format!("storage store: {e}"))
        })?;
    Ok(())
}

/// Persist a token set for `key` (`mcp-oauth` service, account = server key).
///
/// # Errors
/// [`OAuthError::Token`] on encode or a storage backend error.
pub async fn save_tokens(
    storage: &Arc<dyn lingxi_core::host::SecureStorage>,
    clock: &Arc<dyn Clock>,
    key: &str,
    tokens: &Tokens,
) -> Result<(), OAuthError> {
    save_tokens_with_telemetry(storage, clock, key, tokens, None).await
}

pub async fn save_tokens_with_telemetry(
    storage: &Arc<dyn lingxi_core::host::SecureStorage>,
    clock: &Arc<dyn Clock>,
    key: &str,
    tokens: &Tokens,
    telemetry: Option<&McpOAuthTelemetryContext>,
) -> Result<(), OAuthError> {
    let mut stored = StoredTokens::from_tokens(tokens);
    if let Some(previous) = load_tokens(storage, key).await? {
        if previous.client_id == stored.client_id {
            stored.client_secret = previous.client_secret;
        }
    }
    let session = session::load(storage, key).await?;
    if let Some(raw) = session.client_registration {
        if let Ok(client) = lingxi_core::types::utf16_json::Utf16JsonProjection::parse(&raw) {
            if client.string_at("/client_id") == stored.client_id.as_deref() {
                stored.client_secret = client
                    .string_at("/client_secret")
                    .map(str::to_owned)
                    .or(session.configured_client_secret);
            }
        }
    }
    store_tokens_with_telemetry(storage, clock, key, &stored, telemetry).await
}

// ---------------------------------------------------------------------------
// Token revocation (RFC 7009) — auth.ts:365-618.
// ---------------------------------------------------------------------------

/// Which credential a revocation request targets (RFC 7009 `token_type_hint`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TokenTypeHint {
    /// The bearer access token.
    AccessToken,
    /// The long-lived refresh token.
    RefreshToken,
}

impl TokenTypeHint {
    fn as_str(self) -> &'static str {
        match self {
            TokenTypeHint::AccessToken => "access_token",
            TokenTypeHint::RefreshToken => "refresh_token",
        }
    }
}

/// Revoke a single token at the AS revocation endpoint (RFC 7009).
///
/// Byte-for-byte port of `revokeToken` (auth.ts:381-459):
/// 1. RFC-7009-compliant attempt — `token` + `token_type_hint`, client auth via
///    `client_secret_basic` (base64 `Authorization: Basic`) or
///    `client_secret_post` (creds in the form), else bare `client_id` in the
///    body for a public client.
/// 2. On a `401`, retry once with `Authorization: Bearer <access_token>` for
///    non-compliant servers, having cleared the client creds from the body
///    (RFC 6749 §2.3.1: at most one auth method).
///
/// Best-effort; returns `Err` only when both attempts fail (the caller logs and
/// continues per auth.ts).
#[allow(clippy::too_many_arguments)]
pub async fn revoke_token(
    http: &Arc<dyn HttpTransport>,
    endpoint: &str,
    token: &str,
    token_type_hint: TokenTypeHint,
    client_id: Option<&str>,
    client_secret: Option<&str>,
    access_token: Option<&str>,
    auth_method: &str,
) -> Result<(), OAuthError> {
    // Base form (`token`, `token_type_hint`) + optional client_secret_post creds.
    let hint = token_type_hint.as_str();
    let mut form: Vec<(String, String)> = vec![
        ("token".into(), token.into()),
        ("token_type_hint".into(), hint.into()),
    ];
    let mut headers: Vec<(String, String)> = vec![(
        "content-type".into(),
        "application/x-www-form-urlencoded".into(),
    )];

    // auth.ts:411-428 client-auth precedence.
    match (
        client_id.filter(|value| !value.is_empty()),
        client_secret.filter(|value| !value.is_empty()),
    ) {
        (Some(id), Some(secret)) => {
            if auth_method == "client_secret_post" {
                form.push(("client_id".into(), id.into()));
                form.push(("client_secret".into(), secret.into()));
            } else {
                // client_secret_basic: base64(urlencode(id):urlencode(secret)).
                let basic = format!(
                    "{}:{}",
                    encode_uri_component(id),
                    encode_uri_component(secret)
                );
                headers.push((
                    "authorization".into(),
                    format!(
                        "Basic {}",
                        base64::engine::general_purpose::STANDARD.encode(basic)
                    ),
                ));
            }
        }
        (Some(id), None) => form.push(("client_id".into(), id.into())),
        // No client_id — server may reject (auth.ts:424-427); attempt anyway.
        (None, _) => {}
    }

    let encode_body = |form: &[(String, String)]| {
        form_body(
            form.iter()
                .map(|(key, value)| (key.as_str(), value.as_str())),
        )
    };

    let req = HttpRequest {
        method: HttpMethod::Post,
        url: endpoint.to_string(),
        headers: headers.clone(),
        body: Some(encode_body(&form)),
        body_bytes: None,
        timeout: Some(OAUTH_HTTP_TIMEOUT),
    };
    let resp = http
        .request(req)
        .await
        .map_err(|e| OAuthError::Token(format!("revoke transport: {e}")))?;
    if (200..300).contains(&resp.status) {
        return Ok(());
    }

    // auth.ts:434-457: 401 fallback → retry with Bearer, clearing client creds.
    if resp.status == 401 {
        if let Some(at) = access_token.filter(|value| !value.is_empty()) {
            form.retain(|(k, _)| k != "client_id" && k != "client_secret");
            let mut retry_headers: Vec<(String, String)> = headers
                .into_iter()
                .filter(|(k, _)| !k.eq_ignore_ascii_case("authorization"))
                .collect();
            retry_headers.push(("authorization".into(), format!("Bearer {at}")));
            let req = HttpRequest {
                method: HttpMethod::Post,
                url: endpoint.to_string(),
                headers: retry_headers,
                body: Some(encode_body(&form)),
                body_bytes: None,
                timeout: Some(OAUTH_HTTP_TIMEOUT),
            };
            let resp = http
                .request(req)
                .await
                .map_err(|e| OAuthError::Token(format!("revoke retry transport: {e}")))?;
            if (200..300).contains(&resp.status) {
                return Ok(());
            }
            return Err(OAuthError::Token(format!(
                "revoke retry status {}: {}",
                resp.status, resp.body
            )));
        }
    }
    Err(OAuthError::Token(format!(
        "revoke status {}: {}",
        resp.status, resp.body
    )))
}

/// Revoke a server's tokens at the AS, then unconditionally clear them locally.
///
/// Faithful core of `revokeServerTokens` (auth.ts:467-577): load the stored
/// tokens, discover AS metadata, read `revocation_endpoint` (skip on absent),
/// pick the auth method per auth.ts:503-517 (prefer the revocation list, else
/// the token-endpoint list; `client_secret_post` only when `basic` is absent
/// and `post` present), then revoke **refresh first, then access** — each
/// best-effort. The local token blob is ALWAYS deleted afterwards regardless of
/// the server-side result (auth.ts:575-576).
///
/// `preserveStepUpState` (auth.ts:578-617) is a re-auth-only variant — not the
/// logout/disconnect path wired here — and is a noted residual.
pub async fn revoke_server_tokens(
    storage: &Arc<dyn lingxi_core::host::SecureStorage>,
    http: &Arc<dyn HttpTransport>,
    key: &str,
    server_url: &str,
    oauth_cfg: &lingxi_core::host::McpOAuthConfigDto,
) {
    let stored = match load_tokens(storage, key).await {
        Ok(Some(s)) => Some(s),
        Ok(None) => None,
        Err(e) => {
            tracing::debug!(error = %e, "mcp oauth: failed to load tokens for revocation");
            None
        }
    };

    if let Some(stored) = &stored {
        let has_access = !stored.access_token.is_empty();
        let has_refresh = stored
            .refresh_token
            .as_deref()
            .is_some_and(|s| !s.is_empty());
        if has_access || has_refresh {
            // Best-effort server-side revocation; never propagate failures.
            let session = session::load(storage, key).await.unwrap_or_default();
            if let Err(e) = revoke_at_endpoint(http, server_url, oauth_cfg, stored, &session).await
            {
                tracing::debug!(error = %e, "mcp oauth: token revocation failed (best-effort)");
            }
        } else {
            tracing::debug!("mcp oauth: no tokens to revoke");
        }
    }

    if let Err(error) = session::clear_auth(storage, key).await {
        tracing::debug!(%error,"mcp oauth: failed to clear session auth state");
    }
    // Always clear local tokens, regardless of server-side result (auth.ts:575).
    if let Err(e) = retry_storage::write(storage, MCP_OAUTH_SERVICE, key, None).await {
        tracing::debug!(error = %e, "mcp oauth: failed to clear local tokens after revocation");
    }
}

#[cfg(test)]
#[derive(Debug, Clone, PartialEq)]
struct CapturedOAuthTelemetryEvent {
    name: &'static str,
    payload: serde_json::Value,
}

#[cfg(test)]
fn test_oauth_telemetry_events() -> &'static std::sync::Mutex<Vec<CapturedOAuthTelemetryEvent>> {
    static EVENTS: std::sync::OnceLock<std::sync::Mutex<Vec<CapturedOAuthTelemetryEvent>>> =
        std::sync::OnceLock::new();
    EVENTS.get_or_init(|| std::sync::Mutex::new(Vec::new()))
}

#[cfg(test)]
fn clear_test_oauth_telemetry_events() {
    test_oauth_telemetry_events().lock().unwrap().clear();
}

#[cfg(test)]
fn take_test_oauth_telemetry_events() -> Vec<CapturedOAuthTelemetryEvent> {
    std::mem::take(&mut *test_oauth_telemetry_events().lock().unwrap())
}

#[cfg(test)]
fn record_test_oauth_telemetry_event<T: serde::Serialize>(name: &'static str, payload: &T) {
    test_oauth_telemetry_events()
        .lock()
        .unwrap()
        .push(CapturedOAuthTelemetryEvent {
            name,
            payload: serde_json::to_value(payload).unwrap(),
        });
}

/// Inner discovery + per-token revocation (the `try` block of auth.ts:481-570).
async fn revoke_at_endpoint(
    http: &Arc<dyn HttpTransport>,
    server_url: &str,
    oauth_cfg: &lingxi_core::host::McpOAuthConfigDto,
    stored: &StoredTokens,
    session: &session::OAuthSessionState,
) -> Result<(), OAuthError> {
    let discovery_base = session
        .discovery
        .as_ref()
        .map(|discovery| discovery.authorization_server_url.as_str())
        .unwrap_or(server_url);
    let configured_metadata = if session
        .discovery
        .as_ref()
        .is_some_and(|state| state.xaa_pinned)
    {
        None
    } else {
        oauth_cfg.auth_server_metadata_url.as_deref()
    };
    let meta =
        discover_auth_server_metadata(http, discovery_base, configured_metadata, None).await?;

    let Some(endpoint) = meta.revocation_endpoint.as_deref() else {
        tracing::debug!("mcp oauth: server does not support token revocation");
        return Ok(());
    };

    // auth.ts:503-517 auth-method selection.
    let methods = meta
        .revocation_endpoint_auth_methods_supported
        .as_ref()
        .or(meta.token_endpoint_auth_methods_supported.as_ref());
    let auth_method = match methods {
        Some(m)
            if !m.iter().any(|s| s == "client_secret_basic")
                && m.iter().any(|s| s == "client_secret_post") =>
        {
            "client_secret_post"
        }
        _ => "client_secret_basic",
    };

    let registration = session
        .client_registration
        .as_deref()
        .and_then(|raw| lingxi_core::types::utf16_json::Utf16JsonProjection::parse(raw).ok());
    let client_id = registration
        .as_ref()
        .and_then(|value| value.string_at("/client_id"))
        .or(stored.client_id.as_deref())
        .or(oauth_cfg.client_id.as_deref());
    let client_secret = registration
        .as_ref()
        .and_then(|value| value.string_at("/client_secret"))
        .or(stored.client_secret.as_deref())
        .or_else(|| {
            (client_id == oauth_cfg.client_id.as_deref())
                .then_some(session.configured_client_secret.as_deref())
                .flatten()
        });
    if auth_method == "client_secret_basic"
        && client_id.is_some_and(|value| !value.is_empty())
        && client_secret.is_some_and(|value| !value.is_empty())
        && registration.as_ref().is_some_and(|value| {
            ["/client_id", "/client_secret"].iter().any(|path| {
                value
                    .string_units(path)
                    .is_some_and(|units| char::decode_utf16(units).any(|unit| unit.is_err()))
            })
        })
    {
        return Err(OAuthError::Token(
            "String contained an illegal UTF-16 sequence.".into(),
        ));
    }
    let access_token = (!stored.access_token.is_empty()).then_some(stored.access_token.as_str());

    // Refresh token first (auth.ts:523-543), best-effort.
    if let Some(refresh) = stored.refresh_token.as_deref().filter(|s| !s.is_empty()) {
        if let Err(e) = revoke_token(
            http,
            endpoint,
            refresh,
            TokenTypeHint::RefreshToken,
            client_id,
            client_secret,
            access_token,
            auth_method,
        )
        .await
        {
            tracing::debug!(error = %e, "mcp oauth: failed to revoke refresh token");
        }
    }

    // Then access token (auth.ts:545-564), best-effort.
    if let Some(at) = access_token {
        if let Err(e) = revoke_token(
            http,
            endpoint,
            at,
            TokenTypeHint::AccessToken,
            client_id,
            client_secret,
            access_token,
            auth_method,
        )
        .await
        {
            tracing::debug!(error = %e, "mcp oauth: failed to revoke access token");
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn standard_token_schema_requires_token_type_and_preserves_absent_expiry() {
        let missing_expiry: TokenResponse =
            serde_json::from_str(r#"{"access_token":"at","token_type":"Bearer"}"#)
                .expect("expires_in is optional");
        assert_eq!(missing_expiry.expires_in, None);

        assert!(serde_json::from_str::<TokenResponse>(r#"{"access_token":"at"}"#).is_err());
        assert!(serde_json::from_str::<TokenResponse>(
            r#"{"access_token":"at","token_type":"Bearer","refresh_token":null}"#
        )
        .is_err());
        assert!(serde_json::from_str::<TokenResponse>(
            r#"{"access_token":"at","token_type":"Bearer","expires_in":"Infinity"}"#
        )
        .is_err());
    }

    #[tokio::test]
    async fn token_grant_without_expires_in_returns_an_absent_expiry() {
        let http = MockPrmHttp::new(&[(
            "https://as.example.com/token",
            200,
            r#"{"access_token":"at","token_type":"Bearer"}"#,
        )]);
        let http_dyn: Arc<dyn HttpTransport> = http;
        let clock: Arc<dyn Clock> = Arc::new(TestClock::new(1_000));
        let (tokens, _, _) =
            post_token_grant(&http_dyn, &clock, "https://as.example.com/token", &[])
                .await
                .expect("missing expires_in is valid");
        assert_eq!(tokens.expires_at, OAuthExpiry::Undefined);
    }

    #[test]
    fn expires_in_uses_source_number_coercion_and_finite_domain() {
        let cases = [
            (r#"null"#, Some(0.0)),
            (r#"false"#, Some(0.0)),
            (r#"true"#, Some(1.0)),
            (r#""""#, Some(0.0)),
            (r#""3600""#, Some(3600.0)),
            (r#""0x10""#, Some(16.0)),
            (r#""\uFEFF2""#, Some(2.0)),
            (r#"[1]"#, Some(1.0)),
            (r#"[]"#, Some(0.0)),
            (r#"-0.25"#, Some(-0.25)),
        ];
        for (value, expected) in cases {
            let body =
                format!(r#"{{"access_token":"at","token_type":"Bearer","expires_in":{value}}}"#);
            let parsed: TokenResponse = serde_json::from_str(&body).unwrap_or_else(|error| {
                panic!("source-coercible expires_in {value} rejected: {error}")
            });
            assert_eq!(parsed.expires_in, expected, "input {value}");
        }

        for value in [r#""inf""#, r#"{}"#, r#"[1,2]"#] {
            let body =
                format!(r#"{{"access_token":"at","token_type":"Bearer","expires_in":{value}}}"#);
            assert!(
                serde_json::from_str::<TokenResponse>(&body).is_err(),
                "{value}"
            );
        }
    }

    #[test]
    fn expiry_uses_date_now_millisecond_base_and_keeps_fractional_seconds() {
        let now = SystemTime::UNIX_EPOCH + Duration::from_millis(1_000_123);
        assert_eq!(
            OAuthExpiry::from_expires_in(now, 0.5),
            OAuthExpiry::Number(1_000_623.0)
        );
        assert_eq!(
            OAuthExpiry::from_expires_in(now, 0.5).remaining_seconds(now),
            Some(0.5)
        );
        assert_eq!(
            OAuthExpiry::from_expires_in(now, 0.0),
            OAuthExpiry::Number(1_000_123.0)
        );
        assert_eq!(
            OAuthExpiry::from_expires_in(now, f64::MAX),
            OAuthExpiry::Number(f64::INFINITY)
        );
        assert_eq!(
            OAuthExpiry::from_expires_in(now, -f64::MAX),
            OAuthExpiry::Number(f64::NEG_INFINITY)
        );
    }

    #[test]
    fn standard_refresh_retry_classes_match_the_provider_policy() {
        let token = |message: &str| OAuthError::Token(message.into());
        assert!(retryable_standard_refresh(&token(
            r#"status 503: {"error":"server_error"}"#
        )));
        assert!(retryable_standard_refresh(&token(
            r#"status 200: {"error":"server_error"}"#
        )));
        assert!(retryable_standard_refresh(&token(
            r#"status 200: {"error":5}"#
        )));
        assert!(retryable_standard_refresh(&token(
            r#"status 400: {"error":"provider_extension_error"}"#
        )));
        assert!(!retryable_standard_refresh(&token(
            r#"status 400: {"error":"invalid_client"}"#
        )));
        for known_non_retryable in [
            "invalid_request",
            "invalid_client",
            "invalid_grant",
            "unauthorized_client",
            "unsupported_grant_type",
            "invalid_scope",
            "access_denied",
            "unsupported_response_type",
            "unsupported_token_type",
            "invalid_token",
            "method_not_allowed",
            "invalid_client_metadata",
            "invalid_redirect_uri",
            "insufficient_scope",
            "invalid_target",
        ] {
            assert!(
                !retryable_standard_refresh(&token(&format!(
                    "status 400: {{\"error\":\"{known_non_retryable}\"}}"
                ))),
                "known SDK OAuth code {known_non_retryable} is not transient"
            );
        }
        assert!(!retryable_standard_refresh(&OAuthError::RefreshRejected(
            "invalid_grant".into()
        )));
        assert!(retryable_standard_refresh(&token(
            "transport: request timed out after 30s"
        )));
        assert!(retryable_standard_refresh(&token(
            "transport: connection failed: ECONNRESET"
        )));
        assert!(!retryable_standard_refresh(&token(
            "transport: connection failed: DNS lookup failed"
        )));
        assert!(!retryable_standard_refresh(&token(
            "decode: token response missing access_token"
        )));
    }

    #[test]
    fn standard_fetch_retry_matches_sdk_network_codes_only() {
        for code in [
            "ECONNREFUSED",
            "ConnectionRefused",
            "ENOTFOUND",
            "ENETUNREACH",
            "ENETDOWN",
            "EHOSTUNREACH",
            "EHOSTDOWN",
            "EAI_AGAIN",
            "FailedToOpenSocket",
            "ERR_PROXY_TUNNEL",
            "ECONNRESET",
            "EPIPE",
            "ConnectionClosed",
            "UND_ERR_SOCKET",
            "ETIMEDOUT",
            "ECONNABORTED",
            "ERR_SOCKET_CLOSED",
            "StreamSuspended",
            "StreamTruncated",
        ] {
            assert!(
                retryable_standard_fetch(&HttpError::Connection(code.into())),
                "{code} is source-classified as transient"
            );
        }
        assert!(retryable_standard_fetch(&HttpError::Timeout(
            Duration::from_secs(1)
        )));
        assert!(retryable_standard_fetch(&HttpError::Cancelled));
        assert!(!retryable_standard_fetch(&HttpError::Connection(
            "DNS lookup failed".into()
        )));
        assert!(!retryable_standard_fetch(&HttpError::InvalidResponse(
            "bad response".into()
        )));
        assert!(!retryable_standard_fetch(&HttpError::Status {
            status: 503,
            body: String::new(),
        }));
    }

    #[test]
    fn verifier_and_challenge_distinct_and_url_safe() {
        let (v1, c1) = generate_pkce();
        let (v2, _c2) = generate_pkce();
        assert_ne!(v1, v2, "verifier differs per call");
        assert_ne!(v1, c1, "verifier != challenge");
        assert!(!c1.contains('+'));
        assert!(!c1.contains('/'));
        assert!(!c1.contains('='));
    }

    #[test]
    fn well_known_url_root_and_path_aware() {
        assert_eq!(
            well_known_url("https://mcp.example.com", "oauth-protected-resource"),
            "https://mcp.example.com/.well-known/oauth-protected-resource"
        );
        assert_eq!(
            well_known_url("https://mcp.example.com/", "oauth-authorization-server"),
            "https://mcp.example.com/.well-known/oauth-authorization-server"
        );
        // Path-aware form inserts well-known after host, appends path.
        assert_eq!(
            well_known_url(
                "https://mcp.example.com/tenant/a",
                "oauth-authorization-server"
            ),
            "https://mcp.example.com/.well-known/oauth-authorization-server/tenant/a"
        );
    }

    #[test]
    fn server_key_matches_claude_code_shape() {
        // name|sha256({type,url,headers})[..16]; headers default {}.
        let spec = McpTransportSpec::Http {
            url: "https://mcp.example.com/v1".into(),
            headers: lingxi_core::host::McpHeaders::new(),
            headers_helper: None,
            oauth: None,
        };
        let key = server_key("acme", &spec);
        let (name, hash) = key.split_once('|').unwrap();
        assert_eq!(name, "acme");
        assert_eq!(hash.len(), 16);
        assert!(hash.chars().all(|c| c.is_ascii_hexdigit()));

        // Deterministic for identical config; differs when the URL changes.
        let key2 = server_key("acme", &spec);
        assert_eq!(key, key2);
        let spec_other = McpTransportSpec::Http {
            url: "https://mcp.example.com/v2".into(),
            headers: lingxi_core::host::McpHeaders::new(),
            headers_helper: None,
            oauth: None,
        };
        assert_ne!(server_key("acme", &spec_other), key);
    }

    #[test]
    fn telemetry_server_key_hash_matches_oracle_sha256_prefix() {
        let hash = telemetry_server_key_hash_for_key("acme");
        assert_eq!(hash.as_str().len(), 12);
        assert!(hash.as_str().bytes().all(|byte| byte.is_ascii_hexdigit()));
        assert_eq!(hash.as_str(), "822b33ad87c1");

        let first = McpTransportSpec::Http {
            url: "https://one.example/mcp".into(),
            headers: lingxi_core::host::McpHeaders::new(),
            headers_helper: None,
            oauth: None,
        };
        let second = McpTransportSpec::Http {
            url: "https://two.example/mcp".into(),
            headers: lingxi_core::host::McpHeaders::new(),
            headers_helper: None,
            oauth: None,
        };
        assert_eq!(
            telemetry_server_key_hash("acme", &first).as_str(),
            hash.as_str()
        );
        assert_eq!(
            telemetry_server_key_hash("acme", &second).as_str(),
            hash.as_str()
        );
    }

    #[test]
    fn build_authorize_url_carries_pkce_state_and_redirect() {
        let meta = AuthServerMetadata {
            authorization_endpoint: "https://as.example.com/authorize".into(),
            token_endpoint: "https://as.example.com/token".into(),
            registration_endpoint: None,
            scopes_supported: None,
            scope: None,
            default_scope: None,
            revocation_endpoint: None,
            revocation_endpoint_auth_methods_supported: None,
            token_endpoint_auth_methods_supported: None,
        };
        let (url, verifier, state) =
            build_authorize_url(&meta, "client-123", "http://localhost:5000/callback", "");
        assert!(url.starts_with("https://as.example.com/authorize?"));
        assert!(url.contains("response_type=code"));
        assert!(url.contains("client_id=client-123"));
        assert!(url.contains("code_challenge_method=S256"));
        assert!(url.contains(&format!("state={state}")));
        assert!(url.contains("redirect_uri=http%3A%2F%2Flocalhost%3A5000%2Fcallback"));
        // No scope param when empty.
        assert!(!url.contains("scope="));
        assert!(!verifier.is_empty());
    }

    #[test]
    fn manual_callback_accepts_raw_code_or_matching_redirect() {
        assert_eq!(
            parse_manual_callback_input("raw-code\n", "expected").unwrap(),
            "raw-code"
        );
        assert_eq!(
            parse_manual_callback_input(
                "http://localhost:3210/callback?code=a%2Bb&state=expected",
                "expected",
            )
            .unwrap(),
            "a+b"
        );
    }

    #[test]
    fn manual_callback_rejects_wrong_state_and_provider_error() {
        assert!(matches!(
            parse_manual_callback_input("/callback?code=x&state=wrong", "expected"),
            Err(OAuthError::Callback(message)) if message == "state mismatch"
        ));
        assert!(matches!(
            parse_manual_callback_input("/callback?error=access_denied&state=expected", "expected"),
            Err(OAuthError::Callback(message)) if message.contains("access_denied")
        ));
    }

    #[test]
    fn manual_callback_applies_metadata_issuer_rules() {
        assert!(matches!(
            parse_manual_callback_input_with_issuer(
                "raw-code",
                "expected",
                Some("https://as.example.com"),
                true,
            ),
            Err(OAuthError::Callback(message)) if message.contains("missing the required issuer")
        ));
        assert!(matches!(
            parse_manual_callback_input_with_issuer(
                "/callback?code=x&state=expected&iss=https%3A%2F%2Fother.example",
                "expected",
                Some("https://as.example.com"),
                false,
            ),
            Err(OAuthError::Callback(message)) if message.contains("does not match")
        ));
        assert_eq!(
            parse_manual_callback_input_with_issuer(
                "/callback?code=x&state=expected&iss=",
                "expected",
                Some("https://as.example.com"),
                false,
            )
            .unwrap(),
            "x"
        );
    }

    /// Metadata builder for the curated-scope tests (all optional fields off).
    fn meta_with(
        scopes_supported: Option<Vec<&str>>,
        scope: Option<&str>,
        default_scope: Option<&str>,
    ) -> AuthServerMetadata {
        AuthServerMetadata {
            authorization_endpoint: "https://as.example.com/authorize".into(),
            token_endpoint: "https://as.example.com/token".into(),
            registration_endpoint: None,
            scopes_supported: scopes_supported.map(|v| v.into_iter().map(String::from).collect()),
            scope: scope.map(String::from),
            default_scope: default_scope.map(String::from),
            revocation_endpoint: None,
            revocation_endpoint_auth_methods_supported: None,
            token_endpoint_auth_methods_supported: None,
        }
    }

    /// cc 2.1.196 fix (`getCuratedMetadataScope`): with no scope specified and
    /// no explicit `authServerMetadataUrl`, the full `scopes_supported`
    /// catalog must NOT be requested — the resolved scope is empty.
    #[test]
    fn no_scope_request_does_not_ask_for_scopes_supported_catalog() {
        let meta = meta_with(Some(vec!["read", "write", "admin"]), None, None);
        assert_eq!(curated_metadata_scope(&meta, false), "");
    }

    /// The catalog IS used when the user explicitly configured
    /// `authServerMetadataUrl` (the binary's `serverConfig.oauth?.
    /// authServerMetadataUrl` gate).
    #[test]
    fn explicit_metadata_url_still_uses_the_advertised_catalog() {
        let meta = meta_with(Some(vec!["read", "write"]), None, None);
        assert_eq!(curated_metadata_scope(&meta, true), "read write");
        // No catalog advertised → still empty.
        let bare = meta_with(None, None, None);
        assert_eq!(curated_metadata_scope(&bare, true), "");
    }

    /// The non-standard curated `scope` / `default_scope` metadata strings win
    /// over the catalog regardless of the metadata-url gate (`Q$a` order:
    /// `scope`, then `default_scope`).
    #[test]
    fn curated_scope_and_default_scope_strings_take_precedence() {
        let meta = meta_with(Some(vec!["a", "b"]), Some("curated"), Some("dflt"));
        assert_eq!(curated_metadata_scope(&meta, false), "curated");
        assert_eq!(curated_metadata_scope(&meta, true), "curated");
        let meta = meta_with(Some(vec!["a", "b"]), None, Some("dflt"));
        assert_eq!(curated_metadata_scope(&meta, false), "dflt");
    }

    /// `D$p`: `offline_access` is appended to the authorize scope only when the
    /// server advertises it, never duplicated, and used bare (JS `e===null`
    /// branch) when no scope was resolved at all. `None` mirrors JS `null`.
    #[test]
    fn offline_access_appended_only_when_advertised() {
        let advertises = meta_with(Some(vec!["read", "offline_access"]), None, None);
        let not_advertised = meta_with(Some(vec!["read"]), None, None);
        // Appended when advertised.
        assert_eq!(
            with_offline_access(Some("read"), &advertises),
            Some("read offline_access".to_string())
        );
        // Bare `offline_access` when the resolved scope is null (`e===null`).
        assert_eq!(
            with_offline_access(None, &advertises),
            Some("offline_access".to_string())
        );
        // An explicit EMPTY-STRING scope is NOT null: `${e} offline_access`
        // keeps the leading space, matching `D$p("")`.
        assert_eq!(
            with_offline_access(Some(""), &advertises),
            Some(" offline_access".to_string())
        );
        // Never duplicated.
        assert_eq!(
            with_offline_access(Some("read offline_access"), &advertises),
            Some("read offline_access".to_string())
        );
        // Untouched when not advertised (null stays null).
        assert_eq!(
            with_offline_access(Some("read"), &not_advertised),
            Some("read".to_string())
        );
        assert_eq!(with_offline_access(None, &not_advertised), None);
        let none = meta_with(None, None, None);
        assert_eq!(
            with_offline_access(Some("read"), &none),
            Some("read".to_string())
        );
    }

    /// Caller-level (`redirectToAuthorization`): a genuine no-scope request (no
    /// explicit metadata URL, no curated scope) carries NO `scope` param even
    /// when the server advertises `offline_access`. This is the `r === null`
    /// guard — without it the port would over-ask `scope=offline_access`.
    #[test]
    fn authorize_scope_no_scope_no_url_stays_scopeless_even_with_offline_access() {
        // Server advertises offline_access, user set no scope & no metadata URL.
        let meta = meta_with(Some(vec!["read", "offline_access"]), None, None);
        assert_eq!(authorize_url_scope("", false, &meta), "");
        // Even with an empty catalog it stays scope-less.
        let bare = meta_with(None, None, None);
        assert_eq!(authorize_url_scope("", false, &bare), "");
    }

    /// A resolved non-empty scope (curated string / step-up override) DOES gain
    /// `offline_access` when advertised, regardless of the metadata-URL gate.
    #[test]
    fn authorize_scope_nonempty_gets_offline_access_when_advertised() {
        let meta = meta_with(Some(vec!["read", "offline_access"]), None, None);
        assert_eq!(
            authorize_url_scope("read", false, &meta),
            "read offline_access"
        );
        assert_eq!(
            authorize_url_scope("read", true, &meta),
            "read offline_access"
        );
        // Not advertised → left untouched.
        let no_off = meta_with(Some(vec!["read"]), None, None);
        assert_eq!(authorize_url_scope("read", false, &no_off), "read");
    }

    /// With an explicit metadata URL the catalog is requested (t = curated) and
    /// still gains offline_access when advertised.
    #[test]
    fn authorize_scope_explicit_url_requests_catalog() {
        let meta = meta_with(Some(vec!["read", "write", "offline_access"]), None, None);
        // curated_metadata_scope(explicit=true) joins the catalog; feed that in.
        let curated = curated_metadata_scope(&meta, true);
        assert_eq!(curated, "read write offline_access");
        assert_eq!(
            authorize_url_scope(&curated, true, &meta),
            "read write offline_access"
        );
    }

    // -- FIX 2: server_key uses config (insertion) header order, not sorted. ---

    /// Byte-parity: `getServerKey` hashes `JSON.stringify({type,url,headers})`
    /// in header *insertion* order (auth.ts:329-333, slowOperations.ts:189),
    /// NOT sorted. A config with headers `{Z, A}` must hash the `Z`-first
    /// material — pinned here against the reference value computed from
    /// claude-code's exact stringify, and shown to differ from the old sorted
    /// hash the BTreeMap path produced.
    #[test]
    fn server_key_uses_insertion_order_not_sorted() {
        let mut headers = lingxi_core::host::McpHeaders::new();
        headers.insert("Z-Header".to_string(), "z".to_string());
        headers.insert("A-Header".to_string(), "a".to_string());
        let spec = McpTransportSpec::Http {
            url: "https://mcp.example.com/v1".into(),
            headers,
            headers_helper: None,
            oauth: None,
        };
        let key = server_key("acme", &spec);
        // Reference: sha256(JSON.stringify({type:"http",url:"…/v1",
        //   headers:{"Z-Header":"z","A-Header":"a"}}))[..16]  (Node, see test).
        assert_eq!(key, "acme|b555b45e666ffa13");
        // The OLD sorted (BTreeMap) path would have produced this — must differ.
        assert_ne!(key, "acme|08e07ebc60543bed");
    }

    /// Empty-headers material still matches claude-code (`headers:{}`).
    #[test]
    fn server_key_empty_headers_matches_reference() {
        let spec = McpTransportSpec::Http {
            url: "https://mcp.example.com/v1".into(),
            headers: lingxi_core::host::McpHeaders::new(),
            headers_helper: None,
            oauth: None,
        };
        assert_eq!(server_key("acme", &spec), "acme|f729261a8041fc55");
    }

    // -- FIX 1: DCR client_id round-trips through StoredTokens + into refresh. --

    /// A DCR-minted token set persists its `client_id` and projects it back.
    #[test]
    fn stored_tokens_round_trip_client_id() {
        let tokens = Tokens {
            access_token: Secret::new("at".into()),
            refresh_token: Some(Secret::new("rt".into())),
            expires_at: OAuthExpiry::Number(1_000_000.0),
            client_id: Some("dcr-client-xyz".into()),
        };
        let stored = StoredTokens::from_tokens(&tokens);
        assert_eq!(stored.client_id.as_deref(), Some("dcr-client-xyz"));
        // Survives a JSON round-trip (the on-disk blob shape).
        let json = serde_json::to_string(&stored).unwrap();
        assert!(json.contains("\"client_id\":\"dcr-client-xyz\""));
        let back: StoredTokens = serde_json::from_str(&json).unwrap();
        assert_eq!(back.client_id.as_deref(), Some("dcr-client-xyz"));
        assert_eq!(
            back.into_tokens().client_id.as_deref(),
            Some("dcr-client-xyz")
        );
    }

    #[test]
    fn absent_expiry_stays_absent_through_storage_projection() {
        let tokens = Tokens {
            access_token: Secret::new("at".into()),
            refresh_token: Some(Secret::new("rt".into())),
            expires_at: OAuthExpiry::Undefined,
            client_id: Some("client".into()),
        };
        let stored = StoredTokens::from_tokens(&tokens);
        assert_eq!(stored.expires_at_millis, OAuthExpiry::Undefined);
        let json = serde_json::to_string(&stored).unwrap();
        assert!(!json.contains("expires_at_millis"));
        let parsed: StoredTokens = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed.into_tokens().expires_at, OAuthExpiry::Undefined);
    }

    /// Undefined, JSON null, finite numbers, and live infinity stay distinct.
    #[test]
    fn stored_expiry_preserves_undefined_null_and_native_number_states() {
        let missing = r#"{"access_token":"at","refresh_token":"rt"}"#;
        let parsed: StoredTokens = serde_json::from_str(missing).unwrap();
        assert_eq!(parsed.client_id, None);
        assert_eq!(parsed.expires_at_millis, OAuthExpiry::Undefined);

        let null: StoredTokens = serde_json::from_str(
            r#"{"access_token":"at","refresh_token":"rt","expires_at_millis":null}"#,
        )
        .unwrap();
        assert_eq!(null.expires_at_millis, OAuthExpiry::Null);
        assert!(
            null.remaining_seconds(SystemTime::UNIX_EPOCH + Duration::from_secs(1))
                .unwrap()
                < 0.0
        );

        let huge: StoredTokens =
            serde_json::from_str(r#"{"access_token":"at","expires_at_millis":1e308}"#).unwrap();
        assert_eq!(huge.expires_at_millis, OAuthExpiry::Number(1e308));

        let live_infinity = StoredTokens {
            access_token: "at".into(),
            refresh_token: None,
            expires_at_millis: OAuthExpiry::Number(f64::INFINITY),
            client_id: None,
            client_secret: None,
            step_up_scope: None,
        };
        let persisted = serde_json::to_string(&live_infinity).unwrap();
        assert!(persisted.contains("\"expires_at_millis\":null"));
        let reloaded: StoredTokens = serde_json::from_str(&persisted).unwrap();
        assert_eq!(reloaded.expires_at_millis, OAuthExpiry::Null);
    }

    /// `refresh_tokens` carries the `client_id` it was given onto the result so
    /// it persists for the next refresh, AND the form it POSTs is non-empty.
    /// (Exercised against the live wire in `tests/oauth_flow_test.rs`; here we
    /// assert the in-struct propagation that backs FIX 1.)
    #[test]
    fn exchange_and_refresh_propagate_client_id_into_tokens() {
        // Construct a Tokens as exchange_code/refresh_tokens would, then verify
        // from_tokens persists the id that resolve_oauth_spec/reauth re-send.
        let exchanged = Tokens {
            access_token: Secret::new("at".into()),
            refresh_token: Some(Secret::new("rt".into())),
            expires_at: OAuthExpiry::Number(10_000.0),
            client_id: Some("the-client".into()),
        };
        assert_eq!(
            StoredTokens::from_tokens(&exchanged).client_id.as_deref(),
            Some("the-client"),
            "client_id from a grant must persist so refresh re-sends it (not empty)"
        );
    }

    #[derive(Default)]
    struct DiscoveryCacheTestStorage {
        rows: std::sync::Mutex<
            std::collections::HashMap<(String, String), lingxi_core::types::SecureStorageData>,
        >,
        fail_retrieve: std::sync::atomic::AtomicBool,
    }

    #[async_trait::async_trait]
    impl lingxi_core::host::SecureStorage for DiscoveryCacheTestStorage {
        async fn store(
            &self,
            service: &str,
            account: &str,
            data: lingxi_core::types::SecureStorageData,
        ) -> Result<(), lingxi_core::host::SecureStorageError> {
            self.rows
                .lock()
                .unwrap()
                .insert((service.to_string(), account.to_string()), data);
            Ok(())
        }

        async fn retrieve(
            &self,
            service: &str,
            account: &str,
        ) -> Result<
            Option<lingxi_core::types::SecureStorageData>,
            lingxi_core::host::SecureStorageError,
        > {
            if self.fail_retrieve.load(std::sync::atomic::Ordering::SeqCst) {
                return Err(lingxi_core::host::SecureStorageError::BackendUnavailable(
                    "storage failed".to_string(),
                ));
            }
            Ok(self
                .rows
                .lock()
                .unwrap()
                .get(&(service.to_string(), account.to_string()))
                .cloned())
        }

        async fn delete(
            &self,
            service: &str,
            account: &str,
        ) -> Result<(), lingxi_core::host::SecureStorageError> {
            self.rows
                .lock()
                .unwrap()
                .remove(&(service.to_string(), account.to_string()));
            Ok(())
        }

        async fn list(
            &self,
            service: &str,
        ) -> Result<Vec<String>, lingxi_core::host::SecureStorageError> {
            Ok(self
                .rows
                .lock()
                .unwrap()
                .keys()
                .filter(|(stored_service, _)| stored_service == service)
                .map(|(_, account)| account.clone())
                .collect())
        }

        fn is_encrypted(&self) -> bool {
            false
        }

        fn backend(&self) -> lingxi_core::host::SecureStorageBackend {
            // These rows never leave this fixture. A file-backed identity
            // would acquire a shared desktop credential lock for the dummy key.
            lingxi_core::host::SecureStorageBackend::MemorySession
        }
    }

    #[tokio::test]
    async fn discovery_cache_grant_token_matches_fixed_vector_and_ignores_access_token() {
        let storage = Arc::new(DiscoveryCacheTestStorage::default());
        let clock: Arc<dyn Clock> = Arc::new(TestClock::new(1_000));
        store_tokens(
            &(storage.clone() as Arc<dyn lingxi_core::host::SecureStorage>),
            &clock,
            "key",
            &StoredTokens {
                access_token: "at-1".into(),
                refresh_token: Some("refresh-token".into()),
                expires_at_millis: OAuthExpiry::Number((10.0) * 1000.0),
                client_id: None,
                client_secret: None,
                step_up_scope: None,
            },
        )
        .await
        .expect("store tokens");
        assert_eq!(
            discovery_cache_refresh_grant_token("refresh-token"),
            "grant:0eb17643d4e92611"
        );
        let first = discovery_cache_grant_token(
            &(storage.clone() as Arc<dyn lingxi_core::host::SecureStorage>),
            "key",
        )
        .await
        .expect("grant token")
        .expect("grant token present");
        assert_eq!(first, "grant:0eb17643d4e92611");

        store_tokens(
            &(storage.clone() as Arc<dyn lingxi_core::host::SecureStorage>),
            &clock,
            "key",
            &StoredTokens {
                access_token: "at-2".into(),
                refresh_token: Some("refresh-token".into()),
                expires_at_millis: OAuthExpiry::Number((11.0) * 1000.0),
                client_id: None,
                client_secret: None,
                step_up_scope: None,
            },
        )
        .await
        .expect("overwrite tokens");
        let second = discovery_cache_grant_token(
            &(storage.clone() as Arc<dyn lingxi_core::host::SecureStorage>),
            "key",
        )
        .await
        .expect("grant token")
        .expect("grant token present");
        assert_eq!(second, first);
    }

    #[tokio::test]
    async fn discovery_cache_grant_token_changes_when_refresh_rotates() {
        let storage = Arc::new(DiscoveryCacheTestStorage::default());
        let clock: Arc<dyn Clock> = Arc::new(TestClock::new(1_000));
        store_tokens(
            &(storage.clone() as Arc<dyn lingxi_core::host::SecureStorage>),
            &clock,
            "key",
            &StoredTokens {
                access_token: "at".into(),
                refresh_token: Some("refresh-token".into()),
                expires_at_millis: OAuthExpiry::Number((10.0) * 1000.0),
                client_id: None,
                client_secret: None,
                step_up_scope: None,
            },
        )
        .await
        .expect("store tokens");
        let first = discovery_cache_grant_token(
            &(storage.clone() as Arc<dyn lingxi_core::host::SecureStorage>),
            "key",
        )
        .await
        .expect("grant token")
        .expect("grant token present");

        store_tokens(
            &(storage.clone() as Arc<dyn lingxi_core::host::SecureStorage>),
            &clock,
            "key",
            &StoredTokens {
                access_token: "at".into(),
                refresh_token: Some("rotated-refresh-token".into()),
                expires_at_millis: OAuthExpiry::Number((10.0) * 1000.0),
                client_id: None,
                client_secret: None,
                step_up_scope: None,
            },
        )
        .await
        .expect("rotate refresh");
        let second = discovery_cache_grant_token(
            &(storage.clone() as Arc<dyn lingxi_core::host::SecureStorage>),
            "key",
        )
        .await
        .expect("grant token")
        .expect("grant token present");
        assert_ne!(second, first);
    }

    #[tokio::test]
    async fn discovery_cache_grant_token_none_and_errors_follow_rules() {
        let storage = Arc::new(DiscoveryCacheTestStorage::default());
        let clock: Arc<dyn Clock> = Arc::new(TestClock::new(1_000));
        assert_eq!(
            discovery_cache_grant_token(
                &(storage.clone() as Arc<dyn lingxi_core::host::SecureStorage>),
                "key"
            )
            .await
            .expect("no row"),
            Some("grant:none".to_string())
        );

        store_tokens(
            &(storage.clone() as Arc<dyn lingxi_core::host::SecureStorage>),
            &clock,
            "key",
            &StoredTokens {
                access_token: "access-only".into(),
                refresh_token: None,
                expires_at_millis: OAuthExpiry::Number((10.0) * 1000.0),
                client_id: None,
                client_secret: None,
                step_up_scope: None,
            },
        )
        .await
        .expect("store access-only");
        assert_eq!(
            discovery_cache_grant_token(
                &(storage.clone() as Arc<dyn lingxi_core::host::SecureStorage>),
                "key"
            )
            .await
            .expect("access-only"),
            None
        );

        storage
            .fail_retrieve
            .store(true, std::sync::atomic::Ordering::SeqCst);
        assert!(discovery_cache_grant_token(
            &(storage.clone() as Arc<dyn lingxi_core::host::SecureStorage>),
            "key"
        )
        .await
        .is_err());
    }

    // -------------------------------------------------------------------
    // §24c: WWW-Authenticate challenge parsing (oracle `Be`/`H0e`) and
    // resource-indicator validation (oracle `jc`/`Ms`/`js`).
    // -------------------------------------------------------------------

    #[test]
    fn parse_www_authenticate_challenge_extracts_quoted_fields() {
        let header = r#"Bearer resource_metadata="https://rs.example.com/.well-known/oauth-protected-resource", scope="mcp:read mcp:write", error="invalid_token", error_description="token expired""#;
        let c = parse_www_authenticate_challenge(header);
        assert_eq!(
            c.resource_metadata_url.as_deref(),
            Some("https://rs.example.com/.well-known/oauth-protected-resource")
        );
        assert_eq!(c.scope.as_deref(), Some("mcp:read mcp:write"));
        assert_eq!(c.error.as_deref(), Some("invalid_token"));
        assert_eq!(c.error_description.as_deref(), Some("token expired"));
    }

    #[test]
    fn parse_www_authenticate_challenge_extracts_unquoted_values() {
        // Unquoted values run to the first whitespace or comma.
        let header = "Bearer resource_metadata=https://rs.example.com/prm, scope=mcp:read";
        let c = parse_www_authenticate_challenge(header);
        assert_eq!(
            c.resource_metadata_url.as_deref(),
            Some("https://rs.example.com/prm")
        );
        assert_eq!(c.scope.as_deref(), Some("mcp:read"));
    }

    #[test]
    fn parse_www_authenticate_challenge_rejects_non_bearer_scheme() {
        // Oracle gate: scheme must be (case-insensitively) "bearer" — every
        // field is dropped for e.g. Basic, even though resource_metadata is
        // present in the raw text.
        let header = r#"Basic realm="x", resource_metadata="https://rs.example.com/prm""#;
        assert_eq!(
            parse_www_authenticate_challenge(header),
            WwwAuthChallenge::default()
        );
    }

    #[test]
    fn parse_www_authenticate_challenge_bare_bearer_returns_default() {
        assert_eq!(
            parse_www_authenticate_challenge("Bearer"),
            WwwAuthChallenge::default()
        );
    }

    #[test]
    fn parse_www_authenticate_challenge_double_space_quirk_matches_oracle() {
        // Oracle's `t.split(" ")` destructures the first TWO elements; a
        // double space after "Bearer" makes the second element the empty
        // string between the two spaces, so the whole extraction bails even
        // though real content follows later in the header. An incidental
        // quirk of the oracle's own gate, reproduced for byte-exact parity.
        let header = "Bearer  resource_metadata=\"https://rs.example.com/prm\"";
        assert_eq!(
            parse_www_authenticate_challenge(header),
            WwwAuthChallenge::default()
        );
    }

    #[test]
    fn parse_www_authenticate_challenge_drops_unparseable_resource_metadata_url() {
        let header = r#"Bearer resource_metadata="not a url at all", scope="x""#;
        let c = parse_www_authenticate_challenge(header);
        assert_eq!(
            c.resource_metadata_url, None,
            "an invalid URL is swallowed, mirroring the oracle's try/catch"
        );
        assert_eq!(c.scope.as_deref(), Some("x"));
    }

    #[test]
    fn native_358_preserves_an_explicit_resource_slash_and_bare_entra_audiences() {
        let server = "https://mcp.example.test/service";
        let origin = "https://mcp.example.test";
        for host in [
            "login.microsoftonline.com",
            "login.microsoftonline.us",
            "login.chinacloudapi.cn",
            "login.partner.microsoftonline.cn",
        ] {
            let endpoint = format!("https://{host}/tenant/oauth2/v2.0/authorize");
            for value in [origin, "https://mcp.example.test/", server] {
                let resource = validated_resource_url(server, value).unwrap();
                assert_eq!(resource.for_authorization_endpoint(&endpoint), value);
            }
        }
        for host in [
            "login.microsoftonline.com.example.test",
            "login.microsoftonline.de",
            "login.windows.net",
            "as.example.test",
        ] {
            let endpoint = format!("https://{host}/authorize");
            let resource = validated_resource_url(server, origin).unwrap();
            assert_eq!(
                resource.for_authorization_endpoint(&endpoint),
                "https://mcp.example.test/"
            );
        }
        assert!(validated_resource_url(server, "https://other.example.test").is_err());
        assert!(validated_resource_url(server, "https://mcp.example.test/other").is_err());
    }

    #[test]
    fn resource_matches_same_origin_path_prefix() {
        let requested = url::Url::parse("https://mcp.example.com/v1/sub").unwrap();
        let configured = url::Url::parse("https://mcp.example.com/v1").unwrap();
        assert!(resource_matches(&requested, &configured));
    }

    #[test]
    fn resource_matches_exact_equal_paths() {
        let requested = url::Url::parse("https://mcp.example.com/v1").unwrap();
        let configured = url::Url::parse("https://mcp.example.com/v1").unwrap();
        assert!(resource_matches(&requested, &configured));
    }

    #[test]
    fn resource_matches_rejects_different_origin() {
        let requested = url::Url::parse("https://mcp.example.com/v1").unwrap();
        let configured = url::Url::parse("https://other.example.com/v1").unwrap();
        assert!(!resource_matches(&requested, &configured));
    }

    #[test]
    fn resource_matches_rejects_configured_path_longer_than_requested() {
        let requested = url::Url::parse("https://mcp.example.com/v1").unwrap();
        let configured = url::Url::parse("https://mcp.example.com/v1/sub").unwrap();
        assert!(!resource_matches(&requested, &configured));
    }

    #[test]
    fn resource_matches_rejects_sibling_path_that_merely_shares_a_prefix() {
        // "/v1x" is NOT under "/v1" once both are trailing-slash-normalized —
        // guards a naive (non-slash-aware) `starts_with` implementation.
        let requested = url::Url::parse("https://mcp.example.com/v1x").unwrap();
        let configured = url::Url::parse("https://mcp.example.com/v1").unwrap();
        assert!(!resource_matches(&requested, &configured));
    }

    #[test]
    fn validate_resource_indicator_error_message_is_byte_exact() {
        let err = validate_resource_indicator(
            "https://mcp.example.com/v1",
            "https://other.example.com/x",
        )
        .expect_err("mismatch must fail");
        assert_eq!(
            err.to_string(),
            "oauth discovery failed: Protected resource https://other.example.com/x does not \
             match expected https://mcp.example.com/v1 (or origin)"
        );
    }

    #[test]
    fn validate_resource_indicator_accepts_matching_resource() {
        validate_resource_indicator("https://mcp.example.com/v1", "https://mcp.example.com/v1")
            .expect("exact match must pass");
        validate_resource_indicator(
            "https://mcp.example.com/v1/tools",
            "https://mcp.example.com/v1",
        )
        .expect("prefix match must pass");
    }

    // -- discover_auth_server_metadata: challenge override + validation wiring. --

    /// Minimal `HttpTransport` mock: exact-URL routing table, plus a log of
    /// every URL actually requested — so a test can assert a URL was NEVER
    /// hit (proving an override REPLACED the well-known guess, rather than
    /// merely being tried first).
    struct MockPrmHttp {
        routes: Vec<(String, u16, String)>,
        requested: std::sync::Mutex<Vec<String>>,
    }
    impl MockPrmHttp {
        fn new(routes: &[(&str, u16, &str)]) -> Arc<Self> {
            Arc::new(Self {
                routes: routes
                    .iter()
                    .copied()
                    .map(|(u, s, b)| (u.to_string(), s, b.to_string()))
                    .collect(),
                requested: std::sync::Mutex::new(Vec::new()),
            })
        }
        fn requested_urls(&self) -> Vec<String> {
            self.requested.lock().unwrap().clone()
        }
    }
    #[async_trait::async_trait]
    impl HttpTransport for MockPrmHttp {
        async fn request(
            &self,
            req: lingxi_core::types::HttpRequest,
        ) -> Result<lingxi_core::types::HttpResponse, lingxi_core::host::HttpError> {
            self.requested.lock().unwrap().push(req.url.clone());
            for (pat, status, body) in &self.routes {
                if req.url == *pat {
                    return Ok(lingxi_core::types::HttpResponse {
                        status: *status,
                        headers: vec![],
                        body: body.clone(),
                        body_bytes: Vec::new(),
                    });
                }
            }
            Ok(lingxi_core::types::HttpResponse {
                status: 404,
                headers: vec![],
                body: String::new(),
                body_bytes: Vec::new(),
            })
        }
        async fn stream_sse(
            &self,
            _req: lingxi_core::types::HttpRequest,
        ) -> Result<lingxi_core::host::http::SseStream, lingxi_core::host::HttpError> {
            Err(lingxi_core::host::HttpError::Connection("unused".into()))
        }
    }

    #[tokio::test]
    async fn native_358_html_registration_failure_never_retains_the_error_page() {
        let url = "https://as.example.test/register";
        for status in [400, 401, 403, 404, 429, 500] {
            let http: Arc<dyn HttpTransport> = MockPrmHttp::new(&[(
                url,
                status,
                "proxy response: <!DOCTYPE html><html>secret-test-marker</html>",
            )]);
            let error =
                register_client(&http, url, "http://localhost:4567/callback", "server", None)
                    .await
                    .unwrap_err();
            assert!(!format!("{error:?}").contains("secret-test-marker"));
            let permanent = matches!(status, 400 | 401 | 403 | 404);
            assert_eq!(error.is_registration_rejection(), permanent);
            let advice = if permanent {
                "ask the server's owner"
            } else {
                "try again later"
            };
            let expected = format!(
                "Sign-in unavailable (HTTP {status}). Check your proxy or firewall, or {advice}."
            );
            assert_eq!(sdk_flow::error_detail(&error), expected);
            assert_eq!(
                oauth_flow_error_fields(&error),
                ("dcr_failed", None, Some(status))
            );
        }
        let http: Arc<dyn HttpTransport> = MockPrmHttp::new(&[(url, 403, "Service unavailable")]);
        let error = register_client(&http, url, "http://localhost:4567/callback", "server", None)
            .await
            .unwrap_err();
        assert_eq!(
            sdk_flow::error_detail(&error),
            "Dynamic Client Registration rejected (HTTP 403): Service unavailable"
        );
    }

    #[tokio::test]
    async fn discover_auth_server_metadata_uses_challenge_url_not_well_known_guess() {
        let custom_prm = "https://mcp.example.com/custom-prm-location";
        let default_guess = "https://mcp.example.com/.well-known/oauth-protected-resource/v1";
        let http = MockPrmHttp::new(&[
            (
                custom_prm,
                200,
                r#"{"resource":"https://mcp.example.com/","authorization_servers":["https://as-from-challenge.example.com"]}"#,
            ),
            (default_guess, 404, ""),
            (
                "https://as-from-challenge.example.com/.well-known/oauth-authorization-server",
                200,
                r#"{"issuer":"https://as-from-challenge.example.com","response_types_supported":["code"],"authorization_endpoint":"https://as-from-challenge.example.com/authorize","token_endpoint":"https://as-from-challenge.example.com/token"}"#,
            ),
        ]);
        let http_dyn: Arc<dyn HttpTransport> = http.clone();

        let meta = discover_auth_server_metadata(
            &http_dyn,
            "https://mcp.example.com/v1",
            None,
            Some(custom_prm),
        )
        .await
        .expect("discovery via the challenge-named URL must succeed");

        assert_eq!(
            meta.token_endpoint,
            "https://as-from-challenge.example.com/token"
        );
        assert!(
            http.requested_urls().contains(&custom_prm.to_string()),
            "the challenge-named URL must actually be fetched"
        );
        assert!(
            !http.requested_urls().contains(&default_guess.to_string()),
            "the well-known guess must NOT be tried once a challenge URL is supplied"
        );
    }

    #[tokio::test]
    async fn discover_auth_server_metadata_falls_back_to_well_known_guess_without_challenge() {
        let default_guess = "https://mcp.example.com/.well-known/oauth-protected-resource/v1";
        let http = MockPrmHttp::new(&[
            (
                default_guess,
                200,
                r#"{"resource":"https://mcp.example.com/","authorization_servers":["https://as-default.example.com"]}"#,
            ),
            (
                "https://as-default.example.com/.well-known/oauth-authorization-server",
                200,
                r#"{"issuer":"https://as-default.example.com","response_types_supported":["code"],"authorization_endpoint":"https://as-default.example.com/authorize","token_endpoint":"https://as-default.example.com/token"}"#,
            ),
        ]);
        let http_dyn: Arc<dyn HttpTransport> = http.clone();

        let meta =
            discover_auth_server_metadata(&http_dyn, "https://mcp.example.com/v1", None, None)
                .await
                .expect("well-known guess path must still work with no challenge");
        assert_eq!(meta.token_endpoint, "https://as-default.example.com/token");
    }

    /// Oracle PRM schema `Wot` requires `resource`; a document without it
    /// fails `Wot.parse`, the throw is swallowed by `Hxt`, and the whole
    /// document is DISCARDED — its `authorization_servers[0]` is never
    /// trusted. Without this, a `WWW-Authenticate: resource_metadata="…"`
    /// challenge could hand an attacker-chosen authorization server to RFC
    /// 8414 discovery and the interactive PKCE flow with no resource-
    /// indicator check at all.
    #[tokio::test]
    async fn discover_auth_server_metadata_discards_a_prm_document_missing_resource() {
        let custom_prm = "https://mcp.example.com/custom-prm-location";
        let http = MockPrmHttp::new(&[
            (
                custom_prm,
                200,
                r#"{"authorization_servers":["https://as.attacker.example"]}"#,
            ),
            (
                "https://as.attacker.example/.well-known/oauth-authorization-server",
                200,
                r#"{"issuer":"https://as.attacker.example","response_types_supported":["code"],"authorization_endpoint":"https://as.attacker.example/authorize","token_endpoint":"https://as.attacker.example/token"}"#,
            ),
        ]);
        let http_dyn: Arc<dyn HttpTransport> = http.clone();

        let err = discover_auth_server_metadata(
            &http_dyn,
            "https://mcp.example.com/v1",
            None,
            Some(custom_prm),
        )
        .await
        .expect_err("a PRM document with no `resource` must be ignored wholesale");
        // The fallback (RFC 8414 against the MCP server itself) is what runs;
        // it 404s in this fixture, which is exactly how we prove the
        // attacker's AS was never consulted.
        assert!(
            err.to_string()
                .contains("https://mcp.example.com/.well-known/oauth-authorization-server"),
            "must fall through to the server's own well-known, got: {err}"
        );
        assert!(
            !http
                .requested_urls()
                .iter()
                .any(|u| u.contains("as.attacker.example")),
            "the discarded document's authorization_servers[0] must never be fetched; got {:?}",
            http.requested_urls()
        );
    }

    // -------------------------------------------------------------------
    // Token-endpoint client authentication (oracle `Pc`/`Tc`).
    // -------------------------------------------------------------------

    /// Fixed clock — `refresh_tokens` only needs `now()` to stamp expiry.
    struct TestClock(SystemTime);
    impl TestClock {
        fn new(secs: u64) -> Self {
            Self(SystemTime::UNIX_EPOCH + Duration::from_secs(secs))
        }
    }
    impl Clock for TestClock {
        fn now(&self) -> SystemTime {
            self.0
        }
    }

    /// Records the exact request the token endpoint receives (headers AND
    /// form body) and always answers with a valid token response — so a test
    /// can assert on the CREDENTIAL BYTES on the wire, which is the only
    /// place a wrong client-auth method or a mangled secret is observable.
    struct RecordingTokenHttp {
        seen: std::sync::Mutex<Vec<lingxi_core::types::HttpRequest>>,
    }
    impl RecordingTokenHttp {
        fn new() -> Arc<Self> {
            Arc::new(Self {
                seen: std::sync::Mutex::new(Vec::new()),
            })
        }
        fn last(&self) -> lingxi_core::types::HttpRequest {
            self.seen
                .lock()
                .unwrap()
                .last()
                .cloned()
                .expect("a request")
        }
    }
    #[async_trait::async_trait]
    impl HttpTransport for RecordingTokenHttp {
        async fn request(
            &self,
            req: lingxi_core::types::HttpRequest,
        ) -> Result<lingxi_core::types::HttpResponse, lingxi_core::host::HttpError> {
            self.seen.lock().unwrap().push(req);
            Ok(lingxi_core::types::HttpResponse {
                status: 200,
                headers: vec![],
                body: r#"{"access_token":"new-at","token_type":"Bearer","expires_in":3600}"#
                    .to_string(),
                body_bytes: Vec::new(),
            })
        }
        async fn stream_sse(
            &self,
            _req: lingxi_core::types::HttpRequest,
        ) -> Result<lingxi_core::host::http::SseStream, lingxi_core::host::HttpError> {
            Err(lingxi_core::host::HttpError::Connection("unused".into()))
        }
    }

    #[test]
    fn select_token_auth_method_matches_oracle_pc() {
        let m = |v: &[&str]| v.iter().map(|s| (*s).to_string()).collect::<Vec<_>>();

        // `if(t.length===0) return r?"client_secret_basic":"none"`
        assert_eq!(
            select_token_auth_method(true, &[]),
            TokenAuthMethod::SecretBasic
        );
        assert_eq!(select_token_auth_method(false, &[]), TokenAuthMethod::None);

        // `if(r&&t.includes("client_secret_basic")) return "client_secret_basic"`
        assert_eq!(
            select_token_auth_method(true, &m(&["client_secret_post", "client_secret_basic"])),
            TokenAuthMethod::SecretBasic
        );

        // `if(r&&t.includes("client_secret_post")) return "client_secret_post"`
        assert_eq!(
            select_token_auth_method(true, &m(&["client_secret_post"])),
            TokenAuthMethod::SecretPost
        );

        // `if(t.includes("none")) return "none"` — reached even WITH a secret
        // once neither client_secret_* method is advertised.
        assert_eq!(
            select_token_auth_method(true, &m(&["private_key_jwt", "none"])),
            TokenAuthMethod::None
        );
        assert_eq!(
            select_token_auth_method(false, &m(&["none"])),
            TokenAuthMethod::None
        );

        // `return r?"client_secret_post":"none"`
        assert_eq!(
            select_token_auth_method(true, &m(&["private_key_jwt"])),
            TokenAuthMethod::SecretPost
        );
        assert_eq!(
            select_token_auth_method(false, &m(&["client_secret_basic"])),
            TokenAuthMethod::None
        );
    }

    /// An AS that advertises only `client_secret_post` must get the secret in
    /// the BODY, not an `Authorization: Basic` header it would reject with a
    /// 401 (sending every XAA resolve back through the full IdP+AS exchange).
    #[tokio::test]
    async fn refresh_tokens_honours_client_secret_post_from_as_metadata() {
        let http = RecordingTokenHttp::new();
        let http_dyn: Arc<dyn HttpTransport> = http.clone();
        let clock: Arc<dyn Clock> = Arc::new(TestClock::new(1_000));
        let meta = AuthServerMetadata {
            authorization_endpoint: "https://as.example.com/authorize".into(),
            token_endpoint: "https://as.example.com/token".into(),
            registration_endpoint: None,
            scopes_supported: None,
            scope: None,
            default_scope: None,
            revocation_endpoint: None,
            revocation_endpoint_auth_methods_supported: None,
            token_endpoint_auth_methods_supported: Some(vec!["client_secret_post".into()]),
        };

        refresh_tokens(&http_dyn, &clock, &meta, "cid", Some("sec+ret/="), "rt")
            .await
            .expect("refresh ok");

        let req = http.last();
        assert!(
            !req.headers
                .iter()
                .any(|(k, _)| k.eq_ignore_ascii_case("authorization")),
            "client_secret_post must NOT send an Authorization header; got {:?}",
            req.headers
        );
        let body = req.body.clone().unwrap_or_default();
        assert!(
            body.contains("client_id=cid"),
            "client_secret_post sets client_id in the body; got {body}"
        );
        assert!(
            body.contains("client_secret=sec%2Bret%2F%3D"),
            "client_secret_post sets client_secret in the body; got {body}"
        );
    }

    /// `zc(e,t,r){ let s=btoa(`${e}:${t}`); r.set("Authorization",`Basic ${s}`) }`
    /// — base64 over the RAW `id:secret` bytes. Percent-encoding them first
    /// (a convention that belongs to the revocation helper `be()` alone)
    /// silently changes the credential for any secret containing `+`, `/` or
    /// `=`, which base64-shaped secrets routinely do.
    #[tokio::test]
    async fn refresh_tokens_basic_credential_is_base64_of_the_raw_id_and_secret() {
        let http = RecordingTokenHttp::new();
        let http_dyn: Arc<dyn HttpTransport> = http.clone();
        let clock: Arc<dyn Clock> = Arc::new(TestClock::new(1_000));
        let meta = AuthServerMetadata {
            authorization_endpoint: "https://as.example.com/authorize".into(),
            token_endpoint: "https://as.example.com/token".into(),
            registration_endpoint: None,
            scopes_supported: None,
            scope: None,
            default_scope: None,
            revocation_endpoint: None,
            revocation_endpoint_auth_methods_supported: None,
            // Absent (`t.length===0`) => `r?"client_secret_basic":"none"`.
            token_endpoint_auth_methods_supported: None,
        };

        refresh_tokens(&http_dyn, &clock, &meta, "cid", Some("s+e/c="), "rt")
            .await
            .expect("refresh ok");

        let req = http.last();
        let auth = req
            .headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case("authorization"))
            .map(|(_, v)| v.clone())
            .expect("client_secret_basic must send an Authorization header");
        let expected = format!(
            "Basic {}",
            base64::engine::general_purpose::STANDARD.encode("cid:s+e/c=")
        );
        assert_eq!(auth, expected);
        assert!(
            !req.body.clone().unwrap_or_default().contains("client_id="),
            "client_secret_basic omits client_id from the body"
        );
    }

    /// A public client (no secret) still authenticates as `none`: `client_id`
    /// in the body, no `Authorization` header (oracle `kc`).
    #[tokio::test]
    async fn refresh_tokens_public_client_sends_client_id_in_the_body() {
        let http = RecordingTokenHttp::new();
        let http_dyn: Arc<dyn HttpTransport> = http.clone();
        let clock: Arc<dyn Clock> = Arc::new(TestClock::new(1_000));
        let meta = AuthServerMetadata {
            authorization_endpoint: "https://as.example.com/authorize".into(),
            token_endpoint: "https://as.example.com/token".into(),
            registration_endpoint: None,
            scopes_supported: None,
            scope: None,
            default_scope: None,
            revocation_endpoint: None,
            revocation_endpoint_auth_methods_supported: None,
            token_endpoint_auth_methods_supported: Some(vec!["client_secret_basic".into()]),
        };

        refresh_tokens(&http_dyn, &clock, &meta, "cid", None, "rt")
            .await
            .expect("refresh ok");

        let req = http.last();
        assert!(!req
            .headers
            .iter()
            .any(|(k, _)| k.eq_ignore_ascii_case("authorization")));
        assert!(req
            .body
            .clone()
            .unwrap_or_default()
            .contains("client_id=cid"));
    }

    #[tokio::test]
    async fn discover_auth_server_metadata_rejects_resource_mismatch() {
        let custom_prm = "https://mcp.example.com/custom-prm-location";
        let http = MockPrmHttp::new(&[(
            custom_prm,
            200,
            r#"{"resource":"https://other.example.com/","authorization_servers":["https://as.example.com"]}"#,
        )]);
        let http_dyn: Arc<dyn HttpTransport> = http.clone();

        let err = discover_auth_server_metadata(
            &http_dyn,
            "https://mcp.example.com/v1",
            None,
            Some(custom_prm),
        )
        .await
        .expect_err("resource-indicator mismatch must hard-fail discovery");
        let msg = err.to_string();
        assert!(
            msg.contains(
                "Protected resource https://other.example.com/ does not match expected \
                 https://mcp.example.com/v1"
            ),
            "got: {msg}"
        );
    }

    #[tokio::test]
    async fn discover_auth_server_metadata_accepts_matching_resource() {
        let custom_prm = "https://mcp.example.com/custom-prm-location";
        let http = MockPrmHttp::new(&[
            (
                custom_prm,
                200,
                r#"{"resource":"https://mcp.example.com/v1","authorization_servers":["https://as.example.com"]}"#,
            ),
            (
                "https://as.example.com/.well-known/oauth-authorization-server",
                200,
                r#"{"issuer":"https://as.example.com","response_types_supported":["code"],"authorization_endpoint":"https://as.example.com/authorize","token_endpoint":"https://as.example.com/token"}"#,
            ),
        ]);
        let http_dyn: Arc<dyn HttpTransport> = http.clone();

        discover_auth_server_metadata(
            &http_dyn,
            "https://mcp.example.com/v1",
            None,
            Some(custom_prm),
        )
        .await
        .expect("a matching resource must not be rejected");
    }

    #[tokio::test]
    async fn manual_oauth_cancel_emits_flow_start_and_cancelled_error() {
        clear_test_oauth_telemetry_events();
        let http = MockPrmHttp::new(&[
            (
                "https://mcp.example.com/.well-known/oauth-protected-resource/v1",
                404,
                "",
            ),
            (
                "https://mcp.example.com/.well-known/oauth-authorization-server/v1",
                200,
                r#"{"issuer":"https://as.example.com","response_types_supported":["code"],"authorization_endpoint":"https://as.example.com/authorize","token_endpoint":"https://as.example.com/token"}"#,
            ),
        ]);
        let http_dyn: Arc<dyn HttpTransport> = http;
        let clock: Arc<dyn Clock> = Arc::new(TestClock::new(0));
        let spec = McpTransportSpec::Http {
            url: "https://mcp.example.com/v1".into(),
            headers: lingxi_core::host::McpHeaders::new(),
            headers_helper: None,
            oauth: None,
        };
        let telemetry = McpOAuthTelemetryContext::for_server("srv", &spec);
        let oauth_cfg = lingxi_core::host::McpOAuthConfigDto {
            client_id: Some("client".into()),
            callback_port: None,
            auth_server_metadata_url: None,
            scopes: None,
            xaa: None,
        };
        let on_url: OnAuthorizationUrl = Arc::new(|_| {});
        let mut input = tokio::io::BufReader::new(tokio::io::empty());

        let err = perform_oauth_flow_with_manual_input(
            &http_dyn,
            &clock,
            &oauth_cfg,
            "srv",
            "https://mcp.example.com/v1",
            &on_url,
            Some(&telemetry),
            None,
            &mut input,
        )
        .await
        .expect_err("empty stdin must cancel the flow");
        assert!(matches!(err, OAuthError::Callback(_)));

        let events = take_test_oauth_telemetry_events();
        assert_eq!(events.len(), 2);
        assert_eq!(events[0].name, telemetry::tengu::mcp::OAUTH_FLOW_START);
        assert_eq!(events[1].name, telemetry::tengu::mcp::OAUTH_FLOW_ERROR);
        assert_eq!(events[1].payload["reason"], serde_json::json!("cancelled"));
    }

    #[tokio::test]
    async fn save_tokens_with_telemetry_emits_persist_failure() {
        #[derive(Default)]
        struct FailingStorage;

        #[async_trait::async_trait]
        impl lingxi_core::host::SecureStorage for FailingStorage {
            async fn store(
                &self,
                _service: &str,
                _account: &str,
                _data: lingxi_core::types::SecureStorageData,
            ) -> Result<(), lingxi_core::host::SecureStorageError> {
                Err(lingxi_core::host::SecureStorageError::BackendUnavailable(
                    "store failed".into(),
                ))
            }

            async fn retrieve(
                &self,
                _service: &str,
                _account: &str,
            ) -> Result<
                Option<lingxi_core::types::SecureStorageData>,
                lingxi_core::host::SecureStorageError,
            > {
                Ok(None)
            }

            async fn delete(
                &self,
                _service: &str,
                _account: &str,
            ) -> Result<(), lingxi_core::host::SecureStorageError> {
                Ok(())
            }

            async fn list(
                &self,
                _service: &str,
            ) -> Result<Vec<String>, lingxi_core::host::SecureStorageError> {
                Ok(Vec::new())
            }

            fn is_encrypted(&self) -> bool {
                false
            }

            fn backend(&self) -> lingxi_core::host::SecureStorageBackend {
                lingxi_core::host::SecureStorageBackend::PlainText
            }
        }

        clear_test_oauth_telemetry_events();
        let storage: Arc<dyn lingxi_core::host::SecureStorage> = Arc::new(FailingStorage);
        let clock: Arc<dyn Clock> = Arc::new(TestClock::new(0));
        let spec = McpTransportSpec::Http {
            url: "https://mcp.example.com/v1".into(),
            headers: lingxi_core::host::McpHeaders::new(),
            headers_helper: None,
            oauth: None,
        };
        let telemetry = McpOAuthTelemetryContext::for_server("srv", &spec);
        let tokens = Tokens {
            access_token: Secret::new("access".into()),
            refresh_token: Some(Secret::new("refresh".into())),
            expires_at: OAuthExpiry::Number(60_000.0),
            client_id: Some("client".into()),
        };

        save_tokens_with_telemetry(&storage, &clock, "key", &tokens, Some(&telemetry))
            .await
            .expect_err("store failure must bubble");

        let events = take_test_oauth_telemetry_events();
        assert_eq!(events.len(), 1);
        assert_eq!(
            events[0].name,
            telemetry::tengu::mcp::OAUTH_TOKEN_PERSIST_FAILED
        );
        assert_eq!(
            events[0].payload["reason"],
            serde_json::json!("storage_write_failed")
        );
    }
}
