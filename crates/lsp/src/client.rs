//! `LspClient` — typed JSON-RPC wrapper around a `jsonrpc::Connection`.
//!
//! Mirrors claude-code's `LSPClient` (`claude-code/src/services/lsp/LSPClient.ts`)
//! in shape: typed `initialize`, Source-native `request` for arbitrary LSP
//! methods, fire-and-forget `notify`, and a `shutdown` sequence that issues
//! the canonical LSP `shutdown` request + `exit` notification.
//!
//! The `Connection` itself is produced by the platform layer (it owns the
//! child process and the stdio pipes); the client does not spawn anything.

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use jsonrpc::{Connection, ConnectionError, JsonPayload};
use lingxi_core::host::{LspError, LspServerConfig};
use lingxi_core::types::utf16_json::Utf16JsonProjection;
use lsp_types::{
    InitializeResult, ServerCapabilities, TextDocumentSyncCapability, TextDocumentSyncKind,
};
use serde_json::json;
use tokio::sync::RwLock;
use tracing::{debug, warn};

const CONTENT_MODIFIED: i64 = -32801;
const CONTENT_MODIFIED_RETRIES: u32 = 3;
const CONTENT_MODIFIED_BASE_DELAY_MS: u64 = 500;
/// Scoped to the LSP handshake. Other tools have independent parity baselines.
const LSP_CLIENT_VERSION: &str = "2.1.358";

/// Typed client over a JSON-RPC connection to one LSP server.
pub struct LspClient {
    /// Human-readable server name used in tool errors and tracing.
    name: String,
    /// Registry instance key when one plugin runs in multiple workspaces.
    tracker_key: Option<String>,
    /// JSON-RPC plumbing — handles framing, routing, notifications.
    connection: Arc<Connection>,
    /// Server capabilities populated after `initialize` succeeds.
    capabilities: RwLock<Option<ServerCapabilities>>,
}

impl LspClient {
    /// Build a new client around an already-established `Connection`.
    ///
    /// The connection must have been started (its reader/writer tasks
    /// spawned). The client takes shared ownership and uses it for the
    /// lifetime of the LSP server.
    #[must_use]
    pub fn new(name: String, connection: Connection) -> Self {
        Self {
            name,
            tracker_key: None,
            connection: Arc::new(connection),
            capabilities: RwLock::new(None),
        }
    }

    /// Construct an `LspClient` from an already-shared `Arc<Connection>`.
    #[must_use]
    pub fn with_shared(name: String, connection: Arc<Connection>) -> Self {
        Self {
            name,
            tracker_key: None,
            connection,
            capabilities: RwLock::new(None),
        }
    }

    /// Borrow the underlying JSON-RPC connection (used by `passive_feedback`
    /// to subscribe to notifications).
    #[must_use]
    pub fn connection(&self) -> Arc<Connection> {
        Arc::clone(&self.connection)
    }

    /// LSP server name as advertised by its plugin.
    #[must_use]
    pub fn name(&self) -> &str {
        &self.name
    }

    #[must_use]
    pub(crate) fn with_tracker_key(mut self, key: String) -> Self {
        self.tracker_key = Some(key);
        self
    }

    pub(crate) fn tracker_key(&self) -> &str {
        self.tracker_key.as_deref().unwrap_or_else(|| self.name())
    }

    /// Latest cached capabilities; `None` until `initialize` succeeds.
    pub async fn capabilities(&self) -> Option<ServerCapabilities> {
        self.capabilities.read().await.clone()
    }

    /// Register inbound handlers before the initialize handshake. Some servers
    /// request dynamic registration even when support was advertised as false.
    pub async fn register_workspace_configuration(&self, settings: Option<Utf16JsonProjection>) {
        self.connection
            .register_handler(
                "workspace/configuration",
                Arc::new(WorkspaceConfigurationHandler { settings }),
            )
            .await;
        for method in ["client/registerCapability", "client/unregisterCapability"] {
            self.connection
                .register_handler(method, Arc::new(IgnoreDynamicRegistration))
                .await;
        }
    }

    /// Perform the LSP `initialize` handshake.
    ///
    /// Sends an `initialize` request followed by the `initialized`
    /// notification per LSP 3.17 spec. Caches the returned
    /// `ServerCapabilities` for later inspection.
    ///
    /// # Errors
    /// Returns [`LspError::Transport`] when the request cannot be delivered,
    /// or [`LspError::ServerError`] when the server returns a JSON-RPC error.
    pub async fn initialize(
        &self,
        root_uri: &str,
        config: &LspServerConfig,
    ) -> Result<ServerCapabilities, LspError> {
        let parsed_root = lsp_types::Url::parse(root_uri)
            .map_err(|e| LspError::Transport(format!("invalid root_uri: {e}")))?;
        let root_path = parsed_root
            .to_file_path()
            .map_err(|()| LspError::Transport(format!("root_uri is not a file URL: {root_uri}")))?;
        let workspace_name = root_path
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or_default();
        let params = json!({
            "processId": std::process::id(),
            "clientInfo": {
                "name": branding::PRODUCT_NAME,
                "version": LSP_CLIENT_VERSION,
            },
            "initializationOptions": {},
            "workspaceFolders": [{
                "uri": root_uri,
                "name": workspace_name,
            }],
            "rootPath": path_wire_string(&root_path),
            "rootUri": root_uri,
            "capabilities": {
                "workspace": {
                    "configuration": config.settings.is_some(),
                    "workspaceFolders": false,
                    "didChangeWatchedFiles": { "dynamicRegistration": false },
                },
                "textDocument": {
                    "synchronization": {
                        "dynamicRegistration": false,
                        "willSave": false,
                        "willSaveWaitUntil": false,
                        "didSave": true,
                    },
                    "publishDiagnostics": {
                        "relatedInformation": true,
                        "tagSupport": { "valueSet": [1, 2] },
                        "versionSupport": false,
                        "codeDescriptionSupport": true,
                        "dataSupport": false,
                    },
                    "hover": {
                        "dynamicRegistration": false,
                        "contentFormat": ["markdown", "plaintext"],
                    },
                    "definition": {
                        "dynamicRegistration": false,
                        "linkSupport": true,
                    },
                    "references": { "dynamicRegistration": false },
                    "documentSymbol": {
                        "dynamicRegistration": false,
                        "hierarchicalDocumentSymbolSupport": true,
                    },
                    "callHierarchy": { "dynamicRegistration": false },
                },
                "general": { "positionEncodings": ["utf-16"] },
            },
        });

        let mut params = Utf16JsonProjection::from_serde_value(&params)
            .map_err(|error| LspError::Transport(format!("project initialize params: {error}")))?;
        params
            .replace_pointer_projection(
                "/initializationOptions",
                config
                    .initialization_options
                    .clone()
                    .unwrap_or_else(empty_object_projection),
            )
            .map_err(|error| {
                LspError::Transport(format!("project initialization options: {error}"))
            })?;
        let params_json = params.to_json_string().map_err(|error| {
            LspError::Transport(format!("serialize initialize params: {error}"))
        })?;
        let result_json = if let Some(timeout_ms) = config.startup_timeout {
            self.connection
                .call_raw_json_with_timeout(
                    "initialize",
                    params_json,
                    Duration::from_millis(timeout_ms),
                )
                .await
        } else {
            self.connection
                .call_raw_json_unbounded("initialize", params_json)
                .await
        }
        .map_err(|e| self.map_connection_error("initialize", e))?;
        let result: InitializeResult = serde_json::from_str(&result_json)
            .map_err(|e| LspError::Transport(format!("decode initialize result: {e}")))?;

        // Cache capabilities then send the `initialized` notification.
        *self.capabilities.write().await = Some(result.capabilities.clone());
        self.notify("initialized", empty_object_projection())
            .await?;
        if let Some(settings) = &config.settings {
            self.notify_did_change_configuration_best_effort(settings)
                .await;
        }
        debug!(
            target: "lingxi_lsp::client",
            server = %self.name,
            "initialize complete"
        );
        Ok(result.capabilities)
    }

    /// Issue a JSON-RPC request and retain the peer's raw result as Source.
    ///
    /// `method` is the LSP method name (e.g. `"textDocument/hover"`).
    /// `params` and the response remain flat projections, so arbitrary LSP
    /// strings never pass through `serde_json::Value` or Rust `String`.
    ///
    /// # Errors
    /// Returns [`LspError::Transport`] on transport failure or serialization
    /// errors, and [`LspError::ServerError`] when the server returns a
    /// JSON-RPC error response.
    pub async fn request(
        &self,
        method: &str,
        params: Utf16JsonProjection,
    ) -> Result<Utf16JsonProjection, LspError> {
        let params_json = params
            .to_json_string()
            .map_err(|error| LspError::Transport(format!("serialize {method} params: {error}")))?;
        let mut attempt = 0;
        let result_json = loop {
            match self
                .connection
                .call_raw_json(method, params_json.clone())
                .await
            {
                Ok(json) => break json,
                Err(ConnectionError::Router(jsonrpc::router::RouterError::Remote(remote)))
                    if remote.code == CONTENT_MODIFIED && attempt < CONTENT_MODIFIED_RETRIES =>
                {
                    let delay_ms = CONTENT_MODIFIED_BASE_DELAY_MS << attempt;
                    attempt += 1;
                    debug!(
                        target: "lingxi_lsp::client",
                        server = %self.name,
                        method,
                        delay_ms,
                        attempt,
                        max_attempts = CONTENT_MODIFIED_RETRIES,
                        "ContentModified; retrying LSP request"
                    );
                    tokio::time::sleep(Duration::from_millis(delay_ms)).await;
                }
                Err(error) => return Err(self.map_connection_error(method, error)),
            }
        };
        Utf16JsonProjection::parse(&result_json)
            .map_err(|error| LspError::Transport(format!("decode {method} result: {error}")))
    }

    /// Issue a JSON-RPC notification (fire-and-forget).
    ///
    /// Kept `async` for symmetry with [`Self::request`] / [`Self::shutdown`]
    /// — callers can `.await` notify alongside request calls without
    /// branching their code paths, and the signature is forward-compatible
    /// if the underlying router ever needs to await backpressure.
    ///
    /// # Errors
    /// Returns [`LspError::Transport`] on parameter serialization or delivery
    /// failure.
    #[allow(clippy::unused_async)]
    pub async fn notify(&self, method: &str, params: Utf16JsonProjection) -> Result<(), LspError> {
        let params_json = params
            .to_json_string()
            .map_err(|error| LspError::Transport(format!("serialize {method} notify: {error}")))?;
        let params = JsonPayload::parse(params_json)
            .map_err(|error| LspError::Transport(format!("serialize {method} notify: {error}")))?;
        self.connection
            .notify(method, params)
            .map_err(|error| self.map_notification_error(method, &error))
    }

    /// LSP shutdown sequence — `shutdown` request followed by `exit`
    /// notification, per LSP 3.17 `§Lifecycle Messages`.
    ///
    /// Some servers don't respond cleanly to `shutdown`; we log those
    /// failures and let the transport layer tear the process down instead of
    /// sending a misleading `exit` after the protocol failed.
    ///
    /// # Errors
    /// Returns request / decode errors directly. After a successful `shutdown`
    /// response, failure to deliver `exit` also propagates.
    pub async fn shutdown(&self) -> Result<(), LspError> {
        self.shutdown_with_timeout(None).await
    }

    /// Claude Code-compatible shutdown with an optional server-configured
    /// deadline.
    pub async fn shutdown_with_timeout(&self, timeout_ms: Option<u64>) -> Result<(), LspError> {
        let request = async {
            let raw = self
                .connection
                .call_without_params("shutdown", timeout_ms.map(Duration::from_millis))
                .await
                .map_err(|error| self.map_connection_error("shutdown", error))?;
            Utf16JsonProjection::parse(&raw)
                .map_err(|error| LspError::Transport(format!("decode shutdown result: {error}")))
        };
        match request.await {
            Ok(_) => {
                debug!(
                    target: "lingxi_lsp::client",
                    server = %self.name,
                    "shutdown ack"
                );
                self.connection
                    .notify_without_params("exit")
                    .map_err(|error| self.map_notification_error("exit", &error))
            }
            Err(error) => {
                warn!(
                    target: "lingxi_lsp::client",
                    server = %self.name,
                    error = %error,
                    "shutdown errored; skipping exit"
                );
                Err(error)
            }
        }
    }

    fn map_connection_error(&self, method: &str, err: ConnectionError) -> LspError {
        use jsonrpc::router::RouterError;
        match err {
            ConnectionError::Router(RouterError::Timeout(duration)) if method == "initialize" => {
                LspError::Transport(format!(
                    "LSP server '{}' timed out after {}ms during initialization. If it needs longer, raise startupTimeout in the plugin's LSP config.",
                    self.name,
                    duration.as_millis()
                ))
            }
            ConnectionError::Router(RouterError::Timeout(duration)) if method == "shutdown" => {
                LspError::Transport(format!(
                    "LSP server '{}' timed out after {}ms during shutdown",
                    self.name,
                    duration.as_millis()
                ))
            }
            ConnectionError::Router(RouterError::Remote(remote)) => {
                // Lifecycle errors retain the server's original message.
                // Only requests on a running server get the method prefix.
                let mut code_units = Vec::new();
                if !matches!(method, "initialize" | "shutdown") {
                    let prefix = format!("LSP request '{method}' failed for server '{}': ", self.name);
                    code_units.extend(prefix.encode_utf16());
                }
                code_units.extend_from_slice(remote.message.code_units());
                LspError::ServerError(
                    Utf16JsonProjection::root_string(
                        String::from_utf16_lossy(&code_units),
                        code_units,
                    )
                    .expect("display form derives from the exact server error units"),
                )
            }
            other => LspError::Transport(format!(
                "LSP request '{method}' failed for server '{}': {other}",
                self.name
            )),
        }
    }

    fn map_notification_error(&self, method: &str, err: &ConnectionError) -> LspError {
        LspError::Transport(format!(
            "LSP notification '{method}' failed for server '{}': {err}",
            self.name
        ))
    }

    async fn notify_did_change_configuration_best_effort(&self, settings: &Utf16JsonProjection) {
        let params = Utf16JsonProjection::object(vec![("settings".to_string(), settings.clone())]);
        let Ok(params) = params else {
            return;
        };
        if let Err(error) = self
            .notify("workspace/didChangeConfiguration", params)
            .await
        {
            warn!(
                target: "lingxi_lsp::client",
                server = %self.name,
                method = "workspace/didChangeConfiguration",
                error = %error,
                "LSP notification failed; continuing"
            );
        }
    }
}

fn empty_object_projection() -> Utf16JsonProjection {
    Utf16JsonProjection::parse("{}").expect("static empty JSON object is valid")
}

fn path_wire_string(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

/// Stable label for the server's advertised text-document synchronization
/// mode, preserving `none`/`full`/`incremental` instead of collapsing every
/// capability to full sync.
#[must_use]
pub fn text_document_sync_label(capability: Option<&TextDocumentSyncCapability>) -> Option<String> {
    let kind = match capability? {
        TextDocumentSyncCapability::Kind(kind) => Some(*kind),
        TextDocumentSyncCapability::Options(options) => options.change,
    }?;
    Some(
        if kind == TextDocumentSyncKind::NONE {
            "none"
        } else if kind == TextDocumentSyncKind::FULL {
            "full"
        } else if kind == TextDocumentSyncKind::INCREMENTAL {
            "incremental"
        } else {
            "unknown"
        }
        .to_string(),
    )
}

/// Claude Code 2.1.358 acknowledges these requests without starting watchers.
struct IgnoreDynamicRegistration;

#[async_trait::async_trait]
impl jsonrpc::InboundHandler for IgnoreDynamicRegistration {
    async fn handle(&self, request: jsonrpc::Request) -> jsonrpc::Response {
        jsonrpc::Response::success(request.id, ())
    }
}

struct WorkspaceConfigurationHandler {
    settings: Option<Utf16JsonProjection>,
}

#[async_trait::async_trait]
impl jsonrpc::InboundHandler for WorkspaceConfigurationHandler {
    async fn handle(&self, request: jsonrpc::Request) -> jsonrpc::Response {
        let params = request
            .params
            .as_ref()
            .and_then(|params| Utf16JsonProjection::parse(params.as_json()).ok());
        let values = match self.configuration_items(params.as_ref()) {
            Ok(items) => Utf16JsonProjection::array(items).expect("valid configuration response"),
            Err(reason) => {
                return jsonrpc::Response::error(
                    Some(request.id),
                    jsonrpc::ResponseError {
                        code: jsonrpc::INTERNAL_ERROR,
                        message: format!(
                            "Request workspace/configuration failed with message: {reason}"
                        )
                        .into(),
                        data: None,
                    },
                );
            }
        };
        let result_json = values
            .to_json_string()
            .expect("a validated projection serializes as JSON");
        jsonrpc::Response::success_raw_json(request.id, result_json)
            .expect("a validated projection is valid JSON")
    }
}

impl WorkspaceConfigurationHandler {
    /// Preserve the request-level errors observed on the 2.1.358 wire. An
    /// invalid section must never silently return the entire settings object.
    fn configuration_items(
        &self,
        params: Option<&Utf16JsonProjection>,
    ) -> Result<Vec<Utf16JsonProjection>, &'static str> {
        let root = params.and_then(|params| params.at_pointer(""));
        if root.is_some_and(|value| value.is_null()) {
            return Err("null is not an object (evaluating 'null.items')");
        }
        let items = root
            .and_then(|value| value.get_property("items"))
            .ok_or("undefined is not an object (evaluating 'undefined.map')")?;
        if items.is_null() {
            return Err("null is not an object (evaluating 'null.map')");
        }
        let count = items.array_len().ok_or(
            "X.items.map is not a function. (In 'X.items.map()', 'X.items.map' is undefined)",
        )?;
        (0..count)
            .map(|index| {
                let item = items.get_index(index).expect("index within items array");
                if item.is_null() {
                    return Err("null is not an object (evaluating 'null.section')");
                }
                let Some(section) = item.get_property("section") else {
                    return Ok(configuration_section(self.settings.as_ref(), None));
                };
                if self.settings.is_none() {
                    return Ok(null_projection());
                }
                if section.is_null() {
                    return Err("null is not an object (evaluating 'null.split')");
                }
                let units = section
                    .code_units()
                    .ok_or("E.split is not a function. (In 'E.split()', 'E.split' is undefined)")?;
                Ok(configuration_section(self.settings.as_ref(), Some(units)))
            })
            .collect()
    }
}

fn configuration_section(
    settings: Option<&Utf16JsonProjection>,
    section: Option<&[u16]>,
) -> Utf16JsonProjection {
    let Some(current) = settings else {
        return null_projection();
    };
    let Some(section) = section.filter(|section| !section.is_empty()) else {
        return current.clone();
    };
    let mut pointer = Vec::new();
    for part in section.split(|unit| *unit == u16::from(b'.')) {
        pointer.push(u16::from(b'/'));
        for unit in part {
            match unit {
                0x007e => pointer.extend([u16::from(b'~'), u16::from(b'0')]),
                0x002f => pointer.extend([u16::from(b'~'), u16::from(b'1')]),
                _ => pointer.push(*unit),
            }
        }
    }
    current
        .subprojection_units(&pointer)
        .unwrap_or_else(|_| null_projection())
}

fn null_projection() -> Utf16JsonProjection {
    Utf16JsonProjection::parse("null").expect("static JSON null is valid")
}

#[cfg(test)]
mod tests {
    use super::*;
    use jsonrpc::{Id, InboundHandler as _, JsonPayload, Request};
    use tokio::io::duplex;

    #[tokio::test]
    async fn workspace_tracker_key_never_leaks_into_server_errors() {
        let (client_io, _peer) = duplex(1024);
        let (reader, writer) = tokio::io::split(client_io);
        let client = LspClient::new(
            "plugin:test:server".into(),
            Connection::new_lsp(reader, writer),
        );
        assert_eq!(client.tracker_key(), client.name());
        let client = client.with_tracker_key("plugin:test:server@/tmp/project".into());
        assert_eq!(client.tracker_key(), "plugin:test:server@/tmp/project");
        let error = client.map_connection_error(
            "textDocument/hover",
            jsonrpc::router::RouterError::Remote(jsonrpc::ResponseError {
                code: -32603,
                message: "fixture error".into(),
                data: None,
            })
            .into(),
        );
        let LspError::ServerError(message) = error else {
            panic!("expected server error");
        };
        assert_eq!(
            message.string_at(""),
            Some("LSP request 'textDocument/hover' failed for server 'plugin:test:server': fixture error")
        );
    }

    #[tokio::test]
    async fn workspace_configuration_reads_raw_params_without_value_ingress() {
        let handler = WorkspaceConfigurationHandler {
            settings: Some(
                Utf16JsonProjection::parse(r#"{ "servers": { "timeout": 100 } }"#).unwrap(),
            ),
        };
        let response = handler
            .handle(Request::new(
                "workspace/configuration",
                Some(
                    JsonPayload::parse(
                        r#"{"items":[{"section":"servers.timeout"},{}, {"section":"\ud800"},{"section":""}]}"#,
                    )
                    .unwrap(),
                ),
                Id::Number(1),
            ))
            .await;
        assert_eq!(
            response.result.unwrap().as_json(),
            "[100,{\"servers\":{\"timeout\":100}},null,{\"servers\":{\"timeout\":100}}]"
        );
    }

    #[tokio::test]
    async fn invalid_configuration_request_has_one_error_instead_of_partial_settings() {
        let handler = WorkspaceConfigurationHandler {
            settings: Some(Utf16JsonProjection::parse(r#"{"servers":{"timeout":100}}"#).unwrap()),
        };
        for (params, reason) in [
            ("null", "null is not an object (evaluating 'null.items')"),
            (
                "{}",
                "undefined is not an object (evaluating 'undefined.map')",
            ),
            (
                r#"{"items":null}"#,
                "null is not an object (evaluating 'null.map')",
            ),
            (
                r#"{"items":false}"#,
                "X.items.map is not a function. (In 'X.items.map()', 'X.items.map' is undefined)",
            ),
            (
                r#"{"items":[null]}"#,
                "null is not an object (evaluating 'null.section')",
            ),
            (
                r#"{"items":[{"section":null}]}"#,
                "null is not an object (evaluating 'null.split')",
            ),
            (
                r#"{"items":[{},{"section":false}]}"#,
                "E.split is not a function. (In 'E.split()', 'E.split' is undefined)",
            ),
        ] {
            let response = handler
                .handle(Request::new(
                    "workspace/configuration",
                    Some(JsonPayload::parse(params).unwrap()),
                    Id::Number(77),
                ))
                .await;
            assert!(response.result.is_none());
            let error = response.error.unwrap();
            assert_eq!(error.code, -32603);
            assert_eq!(
                error.message.display(),
                format!("Request workspace/configuration failed with message: {reason}")
            );
        }
        let no_settings = WorkspaceConfigurationHandler { settings: None };
        let response = no_settings
            .handle(Request::new(
                "workspace/configuration",
                Some(
                    JsonPayload::parse(r#"{"items":[{},{"section":false},{"section":null}]}"#)
                        .unwrap(),
                ),
                Id::Number(77),
            ))
            .await;
        assert_eq!(response.result.unwrap().as_json(), "[null,null,null]");
    }

    #[tokio::test]
    async fn workspace_configuration_returns_source_settings_without_value_projection() {
        let handler = WorkspaceConfigurationHandler {
            settings: Some(Utf16JsonProjection::parse(r#"{"\ud800":"\ud800"}"#).unwrap()),
        };
        let response = handler
            .handle(Request::new(
                "workspace/configuration",
                Some(JsonPayload::parse(r#"{"items":[{"section":"\ud800"}]}"#).unwrap()),
                Id::Number(1),
            ))
            .await;

        assert_eq!(response.result.unwrap().as_json(), r#"["\ud800"]"#);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn did_change_configuration_remains_best_effort() {
        let (client_io, _peer_io) = duplex(1024);
        let (client_read, client_write) = tokio::io::split(client_io);
        let connection = Connection::new_lsp(client_read, client_write);
        let client = LspClient::new("test-server".to_string(), connection);
        client.connection().close();

        let error = client
            .notify(
                "workspace/didChangeConfiguration",
                Utf16JsonProjection::parse(r#"{"settings":{}}"#).unwrap(),
            )
            .await
            .expect_err("ordinary notifications should surface delivery errors");
        assert!(
            matches!(error, LspError::Transport(ref message) if message.contains("workspace/didChangeConfiguration")),
            "expected didChangeConfiguration notify error, got {error:?}"
        );

        client
            .notify_did_change_configuration_best_effort(
                &Utf16JsonProjection::parse(r#"{"test-server":true}"#).unwrap(),
            )
            .await;
    }
}
