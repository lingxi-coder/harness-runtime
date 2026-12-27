//! LSP requests shared by the model-facing tool and direct Rust callers.
//!
//! Claude Code 2.1.358 validates 1-based safe integer positions, synchronizes
//! the selected document (including for workspace searches), and returns the
//! raw response to the formatter. Call hierarchy requests may stop after
//! preparation, which has a different empty message from an empty call list.

use crate::client::LspClient;
use crate::open_file_tracker::{DocumentSync, OpenFileTracker};
use crate::path_mapper::LspDocumentPath;
use jsonrpc::JsonPayload;
use lingxi_core::host::LspServerConfig;
use lingxi_core::types::utf16_json::Utf16JsonProjection;
use lsp_types::{Position, Url};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::borrow::Cow;
use std::path::Path;
use std::path::PathBuf;
use thiserror::Error;
use tokio::fs;

/// Upper bound on LSP-eligible file size (10 MB). Matches claude-code's
/// `MAX_LSP_FILE_SIZE_BYTES = 10_000_000` constant verbatim.
pub const MAX_LSP_FILE_SIZE_BYTES: u64 = 10_000_000;

/// Largest positive integer accepted by the tool schema (Number.MAX_SAFE_INTEGER).
pub const MAX_LSP_POSITION: u64 = 9_007_199_254_740_991;

/// The nine model operations and the direct client’s completion operation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum LspOperation {
    /// `textDocument/definition`.
    GoToDefinition,
    /// `textDocument/references`.
    FindReferences,
    /// `textDocument/hover`.
    Hover,
    /// `textDocument/completion` (M4-07 additive).
    Completion,
    /// `textDocument/documentSymbol`.
    DocumentSymbol,
    /// `workspace/symbol`.
    WorkspaceSymbol,
    /// `textDocument/implementation`.
    GoToImplementation,
    /// `textDocument/prepareCallHierarchy`.
    PrepareCallHierarchy,
    /// `callHierarchy/incomingCalls` (two-step round-trip).
    IncomingCalls,
    /// `callHierarchy/outgoingCalls` (two-step round-trip).
    OutgoingCalls,
}

/// Wrapped result from one operation.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LspOperationResult {
    /// Operation that produced this result.
    pub operation: LspOperation,
    /// File the operation was performed on (URI string form; empty for
    /// workspace-symbol).
    pub file_uri: String,
    /// Raw JSON `result`, retaining arbitrary LSP strings as exact UTF-16.
    #[serde(with = "lingxi_core::types::utf16_json::raw_json_serde")]
    pub raw: Utf16JsonProjection,
}

/// Failures the operations can produce.
#[derive(Debug, Clone, Error)]
pub enum LspOperationError {
    /// A coordinate fell outside the tool’s positive safe integer range.
    #[error("position must be 1-based (line and character >= 1); got line={line}, character={character}")]
    InvalidPosition {
        /// Caller-supplied 1-based line (recorded as i64 so we can echo
        /// values such as `0` that fail the `>= 1` precondition).
        line: i64,
        /// Caller-supplied 1-based character.
        character: i64,
    },
    /// File path could not be canonicalized into a `file://` URL.
    #[error("invalid file path: {0}")]
    InvalidPath(String),
    /// File does not exist or cannot be stat-ed.
    #[error("file io: {0}")]
    Io(String),
    /// File exceeds [`MAX_LSP_FILE_SIZE_BYTES`].
    #[error("file too large for LSP analysis ({size}B exceeds {limit}B limit)")]
    FileTooLarge {
        /// Actual size of the rejected file in bytes.
        size: u64,
        /// The constant ceiling — [`MAX_LSP_FILE_SIZE_BYTES`].
        limit: u64,
    },
    /// Retained for direct API compatibility. Tool reads replace invalid UTF-8.
    #[error("file is not valid utf-8: {0}")]
    NotUtf8(String),
    /// Underlying LSP transport / server error.
    #[error("{0}")]
    Lsp(#[from] lingxi_core::host::LspError),
}

fn generated_params<T: Serialize>(params: T) -> Result<Utf16JsonProjection, LspOperationError> {
    let json = serde_json::to_string(&params).map_err(|error| {
        LspOperationError::Lsp(lingxi_core::host::LspError::Transport(format!(
            "serialize LSP operation params: {error}"
        )))
    })?;
    Utf16JsonProjection::parse(&json).map_err(|error| {
        LspOperationError::Lsp(lingxi_core::host::LspError::Transport(format!(
            "project LSP operation params: {error}"
        )))
    })
}

fn generated_json_payload<T: Serialize>(params: &T) -> Result<JsonPayload, LspOperationError> {
    JsonPayload::from_serializable(params).map_err(|error| {
        LspOperationError::Lsp(lingxi_core::host::LspError::Transport(format!(
            "serialize generated LSP notification params: {error}"
        )))
    })
}

fn source_object(
    fields: Vec<(String, Utf16JsonProjection)>,
) -> Result<Utf16JsonProjection, LspOperationError> {
    Utf16JsonProjection::object(fields).map_err(|error| {
        LspOperationError::Lsp(lingxi_core::host::LspError::Transport(format!(
            "project LSP operation params: {error}"
        )))
    })
}

fn first_hierarchy_item(raw: &Utf16JsonProjection) -> Option<Utf16JsonProjection> {
    let root = raw.at_pointer("")?;
    // The model tool discards non-object entries before choosing an item.
    // Forward the complete source object, including opaque server data.
    let index = (0..root.array_len()?).find(|&index| {
        root.get_index(index)
            .is_some_and(|entry| entry.object_entries().is_some())
    })?;
    raw.subprojection(&format!("/{index}")).ok()
}

fn empty_array_projection() -> Utf16JsonProjection {
    Utf16JsonProjection::parse("[]").expect("static empty array is valid JSON")
}

fn validate_position(line: u64, character: u64) -> Result<(), LspOperationError> {
    if !(1..=MAX_LSP_POSITION).contains(&line) || !(1..=MAX_LSP_POSITION).contains(&character) {
        return Err(LspOperationError::InvalidPosition {
            line: i64::try_from(line).unwrap_or(i64::MAX),
            character: i64::try_from(character).unwrap_or(i64::MAX),
        });
    }
    Ok(())
}

/// Convert a 1-based UI position to a 0-based LSP position for typed callers.
///
/// # Errors
/// Returns [`LspOperationError::InvalidPosition`] for zero coordinates.
pub fn position_from_one_based(line: u32, character: u32) -> Result<Position, LspOperationError> {
    validate_position(line.into(), character.into())?;
    Ok(Position {
        line: line - 1,
        character: character - 1,
    })
}

/// Build a `file://` URL from an absolute path.
pub fn uri_from_path(path: &Path) -> Result<Url, LspOperationError> {
    Url::from_file_path(path).map_err(|()| {
        LspOperationError::InvalidPath(format!("cannot build file:// URL from {}", path.display()))
    })
}

#[doc(hidden)]
pub trait LspDocumentArg {
    fn as_document_path(&self) -> Result<Cow<'_, LspDocumentPath>, LspOperationError>;
}

impl LspDocumentArg for LspDocumentPath {
    fn as_document_path(&self) -> Result<Cow<'_, LspDocumentPath>, LspOperationError> {
        Ok(Cow::Borrowed(self))
    }
}

impl LspDocumentArg for Path {
    fn as_document_path(&self) -> Result<Cow<'_, LspDocumentPath>, LspOperationError> {
        Ok(Cow::Owned(identity_document_path(self)?))
    }
}

impl LspDocumentArg for PathBuf {
    fn as_document_path(&self) -> Result<Cow<'_, LspDocumentPath>, LspOperationError> {
        self.as_path().as_document_path()
    }
}

fn identity_document_path(path: &Path) -> Result<LspDocumentPath, LspOperationError> {
    Ok(LspDocumentPath {
        host_path: path.to_path_buf(),
        server_path: path.to_path_buf(),
        uri: uri_from_path(path)?,
    })
}

/// Look up the LSP `languageId` for `file_path` from `server_config`. Falls
/// back to `"plaintext"` (claude-code default) when the extension is
/// unknown.
#[must_use]
pub fn language_id_for(server_config: &LspServerConfig, file_path: &Path) -> String {
    let ext_with_dot = file_path
        .extension()
        .and_then(|os| os.to_str())
        .map(|s| format!(".{}", s.to_lowercase()))
        .unwrap_or_default();
    server_config
        .extension_to_language
        .get(&ext_with_dot)
        .cloned()
        .unwrap_or_else(|| "plaintext".to_string())
}

/// Synchronize `file_path` from disk before a direct LSP operation.
async fn ensure_did_open(
    client: &LspClient,
    tracker: &OpenFileTracker,
    config: &LspServerConfig,
    document: &LspDocumentPath,
) -> Result<(), LspOperationError> {
    let meta = fs::metadata(&document.host_path).await.map_err(|e| {
        LspOperationError::Io(format!("stat {}: {}", document.host_path.display(), e))
    })?;
    let size = meta.len();
    if size > MAX_LSP_FILE_SIZE_BYTES {
        return Err(LspOperationError::FileTooLarge {
            size,
            limit: MAX_LSP_FILE_SIZE_BYTES,
        });
    }
    let bytes = fs::read(&document.host_path).await.map_err(|e| {
        LspOperationError::Io(format!("read {}: {}", document.host_path.display(), e))
    })?;
    // Node’s UTF-8 file reads replace invalid sequences before didOpen.
    let text = String::from_utf8_lossy(&bytes);
    sync_document_text(client, tracker, config, document, &text, false)
        .await
        .map(|_| ())
}

/// Synchronize already-available UTF-8 text with one LSP server.
///
/// The shared tracker chooses `didOpen`, full-text `didChange` + `didSave`, or
/// no notification for byte-identical content. This is reused by direct LSP
/// operations and by successful Edit/Write calls.
pub(crate) async fn sync_document_text(
    client: &LspClient,
    tracker: &OpenFileTracker,
    config: &LspServerConfig,
    document: &LspDocumentPath,
    text: &str,
    saved_to_disk: bool,
) -> Result<DocumentSync, LspOperationError> {
    let language_id = language_id_for(config, &document.server_path);
    let _sync_guard = tracker.lock_sync().await;
    let connection = client.connection();
    let tracker_key = client.tracker_key();
    tracker
        .register_connection(tracker_key, connection.clone())
        .await;
    if !tracker.is_active_connection(tracker_key, &connection).await {
        return Err(LspOperationError::Lsp(
            lingxi_core::host::LspError::Unavailable,
        ));
    }

    let sync = tracker
        .plan_sync(tracker_key, document.uri.clone(), text)
        .await;
    match &sync {
        DocumentSync::Open { version, evicted } => {
            client
                .notify(
                    "textDocument/didOpen",
                    generated_params(json!({
                        "textDocument": {
                            "uri": document.uri,
                            "languageId": language_id,
                            "version": version,
                            "text": text,
                        }
                    }))?,
                )
                .await?;
            for (server_name, evicted_uri) in evicted {
                let owner = if server_name == tracker_key {
                    Some(connection.clone())
                } else {
                    tracker.connection_for_server(server_name).await
                };
                if let Some(owner) = owner {
                    let params =
                        generated_json_payload(&json!({ "textDocument": { "uri": evicted_uri } }))?;
                    if let Err(error) = owner.notify("textDocument/didClose", params) {
                        tracing::warn!(
                            target: "lingxi_lsp::client",
                            server = %server_name,
                            %error,
                            "LSP didClose notification failed; continuing"
                        );
                    }
                }
            }
        }
        DocumentSync::Change { version } => {
            client
                .notify(
                    "textDocument/didChange",
                    generated_params(json!({
                        "textDocument": { "uri": document.uri, "version": version },
                        "contentChanges": [{ "text": text }],
                    }))?,
                )
                .await?;
        }
        DocumentSync::Unchanged => {}
    }
    // The CLI sends didSave even for the first edit of a closed file. An
    // ordinary first query opens the document without claiming a save.
    if saved_to_disk || matches!(sync, DocumentSync::Change { .. }) {
        client
            .notify(
                "textDocument/didSave",
                generated_params(json!({ "textDocument": { "uri": document.uri } }))?,
            )
            .await?;
    }
    Ok(sync)
}

/// Dispatch a validated model operation. The tool schema admits integers
/// larger than a typed LSP `Position` can represent, so keep both coordinates
/// as `u64` until they have been serialized. References include declarations.
///
/// A missing hierarchy item returns the preparation result so callers can
/// distinguish it from a successful second request returning no calls.
///
/// # Errors
/// Invalid coordinates, file I/O, size limits, or an LSP error.
pub async fn tool_request(
    client: &LspClient,
    tracker: &OpenFileTracker,
    config: &LspServerConfig,
    document: &LspDocumentPath,
    operation: LspOperation,
    line: u64,
    character: u64,
    query: Option<Utf16JsonProjection>,
) -> Result<LspOperationResult, LspOperationError> {
    validate_position(line, character)?;
    ensure_did_open(client, tracker, config, document).await?;
    if operation == LspOperation::WorkspaceSymbol {
        return workspace_symbol(client, query).await;
    }
    send_document_request(client, &document.uri, operation, line, character, true).await
}

// Direct callers can opt out of declarations and expect an empty call list
// when preparation found no item. Keep that API separate from tool formatting.
async fn direct_request<D: LspDocumentArg + ?Sized>(
    client: &LspClient,
    tracker: &OpenFileTracker,
    config: &LspServerConfig,
    document: &D,
    operation: LspOperation,
    line: u32,
    character: u32,
    include_declaration: bool,
) -> Result<LspOperationResult, LspOperationError> {
    let document = document.as_document_path()?;
    let (line, character) = (u64::from(line), u64::from(character));
    validate_position(line, character)?;
    ensure_did_open(client, tracker, config, &document).await?;
    let mut result = send_document_request(
        client,
        &document.uri,
        operation,
        line,
        character,
        include_declaration,
    )
    .await?;
    if result.operation != operation {
        result.operation = operation;
        result.raw = empty_array_projection();
    }
    Ok(result)
}

async fn send_document_request(
    client: &LspClient,
    uri: &Url,
    operation: LspOperation,
    line: u64,
    character: u64,
    include_declaration: bool,
) -> Result<LspOperationResult, LspOperationError> {
    use LspOperation::{
        Completion, DocumentSymbol, FindReferences, GoToDefinition, GoToImplementation, Hover,
        IncomingCalls, OutgoingCalls, PrepareCallHierarchy, WorkspaceSymbol,
    };
    let method = match operation {
        GoToDefinition => "textDocument/definition",
        FindReferences => "textDocument/references",
        Hover => "textDocument/hover",
        Completion => "textDocument/completion",
        DocumentSymbol => "textDocument/documentSymbol",
        GoToImplementation => "textDocument/implementation",
        PrepareCallHierarchy | IncomingCalls | OutgoingCalls => "textDocument/prepareCallHierarchy",
        WorkspaceSymbol => unreachable!("workspace searches have no textDocument parameter"),
    };
    let mut params = json!({"textDocument": {"uri": uri}});
    if operation != DocumentSymbol {
        params["position"] = json!({"line": line - 1, "character": character - 1});
    }
    if operation == FindReferences {
        params["context"] = json!({"includeDeclaration": include_declaration});
    }
    let mut result = LspOperationResult {
        operation,
        file_uri: uri.to_string(),
        raw: client.request(method, generated_params(params)?).await?,
    };
    let follow_up = match operation {
        IncomingCalls => "callHierarchy/incomingCalls",
        OutgoingCalls => "callHierarchy/outgoingCalls",
        _ => return Ok(result),
    };
    let Some(item) = first_hierarchy_item(&result.raw) else {
        result.operation = PrepareCallHierarchy;
        return Ok(result);
    };
    let params = source_object(vec![("item".to_string(), item)])?;
    result.raw = client.request(follow_up, params).await?;
    Ok(result)
}

/// `workspace/symbol` with a fuzzy query (empty string returns everything;
/// matches claude-code's default).
///
/// This low-level request has no document. The model-facing [`tool_request`]
/// synchronizes its file before calling this function.
///
/// # Errors
/// JSON-RPC transport / server errors only.
pub async fn workspace_symbol(
    client: &LspClient,
    query: Option<Utf16JsonProjection>,
) -> Result<LspOperationResult, LspOperationError> {
    let params = source_object(vec![(
        "query".to_string(),
        query.unwrap_or_else(|| Utf16JsonProjection::from("")),
    )])?;
    let raw = client.request("workspace/symbol", params).await?;
    Ok(LspOperationResult {
        operation: LspOperation::WorkspaceSymbol,
        file_uri: String::new(),
        raw,
    })
}

/// `textDocument/hover` at a 1-based position.
///
/// # Errors
/// See [`tool_request`].
pub async fn hover<D: LspDocumentArg + ?Sized>(
    client: &LspClient,
    tracker: &OpenFileTracker,
    config: &LspServerConfig,
    document: &D,
    line: u32,
    character: u32,
) -> Result<LspOperationResult, LspOperationError> {
    direct_request(
        client,
        tracker,
        config,
        document,
        LspOperation::Hover,
        line,
        character,
        true,
    )
    .await
}

/// `textDocument/definition` at a 1-based position.
///
/// # Errors
/// See [`tool_request`].
pub async fn go_to_definition<D: LspDocumentArg + ?Sized>(
    client: &LspClient,
    tracker: &OpenFileTracker,
    config: &LspServerConfig,
    document: &D,
    line: u32,
    character: u32,
) -> Result<LspOperationResult, LspOperationError> {
    direct_request(
        client,
        tracker,
        config,
        document,
        LspOperation::GoToDefinition,
        line,
        character,
        true,
    )
    .await
}

/// `textDocument/references` at a 1-based position.
///
/// # Errors
/// See [`tool_request`].
pub async fn find_references<D: LspDocumentArg + ?Sized>(
    client: &LspClient,
    tracker: &OpenFileTracker,
    config: &LspServerConfig,
    document: &D,
    line: u32,
    character: u32,
    include_declaration: bool,
) -> Result<LspOperationResult, LspOperationError> {
    direct_request(
        client,
        tracker,
        config,
        document,
        LspOperation::FindReferences,
        line,
        character,
        include_declaration,
    )
    .await
}

/// `textDocument/completion` at a 1-based position.
///
/// # Errors
/// See [`tool_request`].
pub async fn completion<D: LspDocumentArg + ?Sized>(
    client: &LspClient,
    tracker: &OpenFileTracker,
    config: &LspServerConfig,
    document: &D,
    line: u32,
    character: u32,
) -> Result<LspOperationResult, LspOperationError> {
    direct_request(
        client,
        tracker,
        config,
        document,
        LspOperation::Completion,
        line,
        character,
        true,
    )
    .await
}

/// `textDocument/documentSymbol` for the whole document.
///
/// # Errors
/// See [`tool_request`].
pub async fn document_symbol<D: LspDocumentArg + ?Sized>(
    client: &LspClient,
    tracker: &OpenFileTracker,
    config: &LspServerConfig,
    document: &D,
) -> Result<LspOperationResult, LspOperationError> {
    direct_request(
        client,
        tracker,
        config,
        document,
        LspOperation::DocumentSymbol,
        1,
        1,
        true,
    )
    .await
}

/// `textDocument/implementation` at a 1-based position.
///
/// # Errors
/// See [`tool_request`].
pub async fn go_to_implementation<D: LspDocumentArg + ?Sized>(
    client: &LspClient,
    tracker: &OpenFileTracker,
    config: &LspServerConfig,
    document: &D,
    line: u32,
    character: u32,
) -> Result<LspOperationResult, LspOperationError> {
    direct_request(
        client,
        tracker,
        config,
        document,
        LspOperation::GoToImplementation,
        line,
        character,
        true,
    )
    .await
}

/// `textDocument/prepareCallHierarchy` at a 1-based position.
///
/// # Errors
/// See [`tool_request`].
pub async fn prepare_call_hierarchy<D: LspDocumentArg + ?Sized>(
    client: &LspClient,
    tracker: &OpenFileTracker,
    config: &LspServerConfig,
    document: &D,
    line: u32,
    character: u32,
) -> Result<LspOperationResult, LspOperationError> {
    direct_request(
        client,
        tracker,
        config,
        document,
        LspOperation::PrepareCallHierarchy,
        line,
        character,
        true,
    )
    .await
}

/// `callHierarchy/incomingCalls` at a 1-based position.
/// Uses the first prepared item. An empty preparation returns an empty list.
///
/// # Errors
/// See [`tool_request`].
pub async fn incoming_calls<D: LspDocumentArg + ?Sized>(
    client: &LspClient,
    tracker: &OpenFileTracker,
    config: &LspServerConfig,
    document: &D,
    line: u32,
    character: u32,
) -> Result<LspOperationResult, LspOperationError> {
    direct_request(
        client,
        tracker,
        config,
        document,
        LspOperation::IncomingCalls,
        line,
        character,
        true,
    )
    .await
}

/// `callHierarchy/outgoingCalls` at a 1-based position.
/// Uses the first prepared item. An empty preparation returns an empty list.
///
/// # Errors
/// See [`tool_request`].
pub async fn outgoing_calls<D: LspDocumentArg + ?Sized>(
    client: &LspClient,
    tracker: &OpenFileTracker,
    config: &LspServerConfig,
    document: &D,
    line: u32,
    character: u32,
) -> Result<LspOperationResult, LspOperationError> {
    direct_request(
        client,
        tracker,
        config,
        document,
        LspOperation::OutgoingCalls,
        line,
        character,
        true,
    )
    .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use jsonrpc::Connection;
    use tokio::io::duplex;

    #[tokio::test]
    async fn document_sync_tracks_each_workspace_instance_of_the_same_plugin() {
        let tracker = OpenFileTracker::new();
        let config = LspServerConfig::default();
        let file = tempfile::NamedTempFile::new().unwrap();
        let document = identity_document_path(file.path()).unwrap();
        let mut peers = Vec::new();
        for key in ["plugin:test:server@one", "plugin:test:server@two"] {
            let (io, peer) = duplex(4096);
            peers.push(peer);
            let (read, write) = tokio::io::split(io);
            let client = LspClient::new(
                "plugin:test:server".into(),
                Connection::new_lsp(read, write),
            )
            .with_tracker_key(key.into());
            tracker.activate_server(key, client.connection()).await;
            let sync = sync_document_text(&client, &tracker, &config, &document, "source", false)
                .await
                .unwrap();
            assert!(matches!(sync, DocumentSync::Open { .. }));
            assert!(tracker.is_open(key, &document.uri).await);
            assert!(!tracker.is_open(client.name(), &document.uri).await);
        }
    }
}
