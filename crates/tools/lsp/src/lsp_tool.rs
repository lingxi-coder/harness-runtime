//! Model-facing LSP tool. The request and result fixtures exercise Claude Code
//! 2.1.358's nine operations. Keep server strings as UTF-16 projections through
//! filtering, formatting, and the structured and model-facing output paths.

mod input;

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Instant;

use async_trait::async_trait;
use lingxi_core::types::utf16_json::{JsonValueView, Utf16JsonProjection};
use lsp::registry::LspRegistry;
use lsp::tool_operations as ops;
use lsp::Url;
use once_cell::sync::Lazy;
use permission::result::PermissionMetadata;
use permission::{PermissionDecisionReason, PermissionResult};
use serde_json::{json, Value};
use telemetry::sink::{AnalyticsValue, LogEventMetadata};
use telemetry::tengu::tool::{LSP_COMPLETED, LSP_FAILED, LSP_STARTED};
use telemetry::AnalyticsBus;

use tool_api::context::ToolUseContext;
use tool_api::progress::ToolProgressSender;
use tool_api::tool_trait::{
    generated_builtin_schema, DescriptionOptions, InterruptBehavior, PromptOptions, Tool,
    ToolCallResult, ToolError, ToolInputRepairMetadata, ToolInputRepairSchema,
    ToolInputSchemaProvenance, ToolStaticContext, ValidationError,
};

// -- Wire identifier locks (spec §7 line 695) --------------------------------

/// Registry name for the LSP tool (the Rust struct keeps the
/// `LSPTool` identifier).
pub const LSP_TOOL_NAME: &str = "LSP";

/// Operation literal (`textDocument/definition`).
pub const LSP_OPERATION_GO_TO_DEFINITION: &str = "goToDefinition";
/// Operation literal (`textDocument/references`).
pub const LSP_OPERATION_FIND_REFERENCES: &str = "findReferences";
/// Operation literal (`textDocument/hover`).
pub const LSP_OPERATION_HOVER: &str = "hover";
/// Operation literal (`textDocument/documentSymbol`).
pub const LSP_OPERATION_DOCUMENT_SYMBOL: &str = "documentSymbol";
/// Operation literal (`workspace/symbol`).
pub const LSP_OPERATION_WORKSPACE_SYMBOL: &str = "workspaceSymbol";
/// Operation literal (`textDocument/implementation`).
pub const LSP_OPERATION_GO_TO_IMPLEMENTATION: &str = "goToImplementation";
/// Operation literal (`textDocument/prepareCallHierarchy`).
pub const LSP_OPERATION_PREPARE_CALL_HIERARCHY: &str = "prepareCallHierarchy";
/// Operation literal (`callHierarchy/incomingCalls`).
pub const LSP_OPERATION_INCOMING_CALLS: &str = "incomingCalls";
/// Operation literal (`callHierarchy/outgoingCalls`).
pub const LSP_OPERATION_OUTGOING_CALLS: &str = "outgoingCalls";

/// All nine operations in the locked surface order (`LSPTool.ts:62-72`).
pub const LSP_OPERATIONS_LOCKED: [&str; 9] = [
    LSP_OPERATION_GO_TO_DEFINITION,
    LSP_OPERATION_FIND_REFERENCES,
    LSP_OPERATION_HOVER,
    LSP_OPERATION_DOCUMENT_SYMBOL,
    LSP_OPERATION_WORKSPACE_SYMBOL,
    LSP_OPERATION_GO_TO_IMPLEMENTATION,
    LSP_OPERATION_PREPARE_CALL_HIERARCHY,
    LSP_OPERATION_INCOMING_CALLS,
    LSP_OPERATION_OUTGOING_CALLS,
];

/// Model-facing description captured from the 2.1.358 tool definition.
pub const LSP_TOOL_DESCRIPTION: &str = "Interact with Language Server Protocol (LSP) servers to get code intelligence features.\n\
\n\
Supported operations:\n\
- goToDefinition: Find where a symbol is defined\n\
- findReferences: Find all references to a symbol, its declaration included\n\
- hover: Get hover information (documentation, type info) for a symbol\n\
- documentSymbol: Get all symbols (functions, classes, variables) in a document\n\
- workspaceSymbol: Search for symbols matching a query across the entire workspace\n\
- goToImplementation: Find implementations of an interface or abstract method\n\
- prepareCallHierarchy: Get call hierarchy item at a position (functions/methods)\n\
- incomingCalls: Find all functions/methods that call the function at a position\n\
- outgoingCalls: Find all functions/methods called by the function at a position\n\
\n\
All operations require:\n\
- filePath: The file to operate on\n\
- line: The line number (1-based, as shown in editors)\n\
- character: The character offset (1-based, as shown in editors)\n\
\n\
The workspaceSymbol operation also takes:\n\
- query: The symbol name or partial name to search for. Always provide it \u{2014} most language servers return no results for an empty query.\n\
\n\
Note: LSP servers must be configured for the file type. If no server is available, an error will be returned.";

/// Defensive fallback for direct Rust calls that bypass the schema gate.
pub const LSP_POSITION_ERROR: &str = "LSP position must be 1-based (line >= 1, character >= 1)";

// -- Helpers -----------------------------------------------------------------

fn pii(s: &str) -> AnalyticsValue {
    use telemetry::pii::PiiTagged;
    AnalyticsValue::String(PiiTagged::assert_pii_tagged_column(s.to_string()).into_inner())
}
fn verified_int(n: u64) -> AnalyticsValue {
    AnalyticsValue::Int(n as i64)
}
fn verified_str(s: &str) -> AnalyticsValue {
    use telemetry::pii::Verified;
    AnalyticsValue::String(Verified::assert_safe(s.to_string()).into_inner())
}

async fn emit(bus: &Arc<AnalyticsBus>, event: &'static str, fields: &[(&str, AnalyticsValue)]) {
    let mut md: LogEventMetadata = HashMap::new();
    for (k, v) in fields {
        md.insert((*k).into(), v.clone());
    }
    bus.log_event(event, md).await;
}

fn allow_lsp() -> PermissionResult {
    PermissionResult::Allow {
        reason: PermissionDecisionReason::Other {
            reason: "LSP read-only operation".into(),
        },
        updated_input: None,
        update_destination: None,
        metadata: PermissionMetadata::default(),
    }
}

// -- Path expansion (`utils/path.ts:expandPath`) -----------------------------

/// User home directory — the `os.homedir()` equivalent. `tool-lsp` does not
/// depend on the `dirs` crate, so we resolve via the conventional env vars
/// (`HOME` on posix, `USERPROFILE` on Windows).
fn home_dir() -> PathBuf {
    std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map_or_else(PathBuf::new, PathBuf::from)
}

#[cfg(test)]
fn current_cwd() -> PathBuf {
    std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."))
}

/// The graceful "file too large" message from `LSPTool.ts:268`. The size is
/// reported in MB via `Math.ceil(size / 1_000_000)` — NOT in bytes.
fn file_too_large_message(size: u64) -> String {
    let mb = size.div_ceil(1_000_000);
    format!("File too large for LSP analysis ({mb}MB exceeds 10MB limit)")
}

#[cfg(test)]
fn validate_file_path(file_path: &str) -> Result<(), ValidationError> {
    validate_file_path_source(&file_path.into(), &current_cwd())
}

fn validation_error_with_source_path(
    prefix: &str,
    file_path: &Utf16JsonProjection,
    suffix: &str,
) -> ValidationError {
    let mut units = prefix.encode_utf16().collect::<Vec<_>>();
    units.extend(file_path.string_units("").unwrap_or_default());
    units.extend(suffix.encode_utf16());
    ValidationError(
        Utf16JsonProjection::root_string(String::from_utf16_lossy(&units), units)
            .expect("message display is derived from exact input units"),
    )
}

fn validate_file_path_source(
    file_path: &Utf16JsonProjection,
    cwd: &Path,
) -> Result<(), ValidationError> {
    let path_units = file_path.string_units("").unwrap_or_default();
    let path_text = String::from_utf16(&path_units).map_err(|_| {
        validation_error_with_source_path(
            "Path cannot be represented by this host: ",
            file_path,
            "",
        )
    })?;
    let absolute_path = expand_path_in(&path_text, cwd);
    let display = absolute_path.to_string_lossy();
    if display.starts_with("\\\\") || display.starts_with("//") {
        return Ok(());
    }
    match std::fs::metadata(&absolute_path) {
        Ok(stats) if stats.is_file() => Ok(()),
        Ok(_) => Err(validation_error_with_source_path(
            "Path is not a file: ",
            file_path,
            "",
        )),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Err(
            validation_error_with_source_path("File does not exist: ", file_path, ""),
        ),
        Err(error) => Err(validation_error_with_source_path(
            "Cannot access file: ",
            file_path,
            &format!(". {error}"),
        )),
    }
}

#[cfg(test)]
fn expand_path(path: &str) -> PathBuf {
    expand_path_in(path, &current_cwd())
}

/// Resolve dot segments lexically, before asking the filesystem. The
/// intermediate directories need not exist and symlinks are not followed.
fn expand_path_in(path: &str, cwd: &Path) -> PathBuf {
    let path = path.trim_matches(|c: char| c == '\u{feff}' || (c.is_whitespace() && c != '\u{85}'));
    if path.starts_with("//") || path.starts_with(r"\\") {
        return PathBuf::from(path);
    }
    let expanded = if path == "~" {
        home_dir()
    } else if let Some(rest) = path.strip_prefix("~/") {
        home_dir().join(rest.trim_start_matches('/'))
    } else {
        cwd.join(path)
    };
    let mut resolved = PathBuf::new();
    for component in expanded.components() {
        match component {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                resolved.pop();
            }
            part => resolved.push(part),
        }
    }
    resolved
}

// -- gitignore filtering (`LSPTool.ts:336-374`, `filterGitIgnoredLocations`) --

/// Percent-decode a `file://` path body, mirroring `decodeURIComponent`.
/// Returns `None` on malformed input so the caller can fall back to the raw
/// (un-decoded) path, exactly as the TS `try/catch` does.
fn percent_decode(s: &str) -> Option<String> {
    let bytes = s.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            if i + 2 >= bytes.len() {
                return None;
            }
            let hi = (bytes[i + 1] as char).to_digit(16)?;
            let lo = (bytes[i + 2] as char).to_digit(16)?;
            out.push(u8::try_from(hi * 16 + lo).ok()?);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

/// Extract a filesystem path from a `file://` URI, decoding percent-encoded
/// characters. Mirrors `LSPTool.ts:uriToFilePath`.
fn uri_to_file_path(uri: &str) -> String {
    let mut file_path = uri.strip_prefix("file://").unwrap_or(uri).to_string();
    // On Windows, file:///C:/path becomes /C:/path — strip the leading slash.
    let b = file_path.as_bytes();
    if b.len() >= 3 && b[0] == b'/' && b[1].is_ascii_alphabetic() && b[2] == b':' {
        file_path = file_path[1..].to_string();
    }
    percent_decode(&file_path).unwrap_or(file_path)
}

fn pointer_child(parent: &str, child: &str) -> String {
    let escaped = child.replace('~', "~0").replace('/', "~1");
    format!("{parent}/{escaped}")
}

fn rewrite_server_uris_to_host_source(
    value: &mut Utf16JsonProjection,
    registry: &LspRegistry,
) -> Result<(), lingxi_core::host::LspError> {
    let mut pending = vec![String::new()];
    let mut rewrites = Vec::<(String, Vec<u16>)>::new();
    while let Some(pointer) = pending.pop() {
        let Some(view) = value.at_pointer(&pointer) else {
            continue;
        };
        if let Some(entries) = view.object_entries() {
            for entry in entries {
                let Ok(key) = String::from_utf16(entry.code_units) else {
                    continue;
                };
                let child_pointer = pointer_child(&pointer, &key);
                if matches!(key.as_str(), "uri" | "targetUri") {
                    let Some(uri_text) = view_string(Some(entry.value)) else {
                        continue;
                    };
                    if let Ok(uri) = Url::parse(&uri_text) {
                        if let Some(host_uri) = registry.host_uri_for_server_uri(&uri)? {
                            rewrites.push((
                                child_pointer,
                                host_uri.to_string().encode_utf16().collect(),
                            ));
                        }
                    }
                } else if entry.value.object_entries().is_some()
                    || entry.value.array_len().is_some()
                {
                    pending.push(child_pointer);
                }
            }
        } else if let Some(length) = view.array_len() {
            for index in (0..length).rev() {
                pending.push(format!("{pointer}/{index}"));
            }
        }
    }
    for (pointer, units) in rewrites {
        value
            .set_string_units(&pointer, &units)
            .map_err(|error| lingxi_core::host::LspError::Transport(error.to_string()))?;
    }
    Ok(())
}

/// Run `git check-ignore <paths...>` in `cwd`. Returns the stdout only when
/// git exits 0 (≥1 path ignored). Exit 1 (none ignored) and 128 (not a repo)
/// yield `None`. Matches `execFileNoThrowWithCwd('git', ['check-ignore', …])`.
fn run_git_check_ignore(paths: &[String], cwd: &Path) -> Option<String> {
    let output = std::process::Command::new("git")
        .arg("check-ignore")
        .arg("--")
        .args(paths)
        .current_dir(cwd)
        .output()
        .ok()?;
    if output.status.code() == Some(0) {
        Some(String::from_utf8_lossy(&output.stdout).into_owned())
    } else {
        None
    }
}

/// Compute the set of URIs whose backing file is gitignored, batching the
/// `git check-ignore` calls (50 paths per invocation) exactly like
/// `filterGitIgnoredLocations`.
fn ignored_uri_set(uris: &[&str], cwd: &Path) -> HashSet<String> {
    let mut ignored_uris: HashSet<String> = HashSet::new();
    // Unique URI -> filesystem path.
    let mut uri_to_path: Vec<(String, String)> = Vec::new();
    let mut seen_uri: HashSet<&str> = HashSet::new();
    for &uri in uris {
        if !uri.is_empty() && seen_uri.insert(uri) {
            uri_to_path.push((uri.to_string(), uri_to_file_path(uri)));
        }
    }
    // Unique paths (preserve first-seen order).
    let mut unique_paths: Vec<String> = Vec::new();
    let mut seen_path: HashSet<&str> = HashSet::new();
    for (_, p) in &uri_to_path {
        if seen_path.insert(p.as_str()) {
            unique_paths.push(p.clone());
        }
    }
    if unique_paths.is_empty() {
        return ignored_uris;
    }
    // Batch-check paths; collect the absolute paths git reports as ignored.
    let mut ignored_paths: HashSet<String> = HashSet::new();
    for batch in unique_paths.chunks(50) {
        if let Some(stdout) = run_git_check_ignore(batch, cwd) {
            for line in stdout.split('\n') {
                let trimmed = line.trim();
                if !trimmed.is_empty() {
                    ignored_paths.insert(trimmed.to_string());
                }
            }
        }
    }
    if ignored_paths.is_empty() {
        return ignored_uris;
    }
    for (uri, p) in uri_to_path {
        if ignored_paths.contains(&p) {
            ignored_uris.insert(uri);
        }
    }
    ignored_uris
}

fn filter_gitignored_results_source(
    operation: &str,
    raw: Utf16JsonProjection,
    cwd: &Path,
) -> Utf16JsonProjection {
    let is_location_op = matches!(
        operation,
        "findReferences" | "goToDefinition" | "goToImplementation" | "workspaceSymbol"
    );
    if !is_location_op {
        return raw;
    }
    let Some(items) = result_items(&raw) else {
        return raw;
    };
    let is_workspace_symbol = operation == "workspaceSymbol";
    let uris = items
        .iter()
        .filter_map(|item| {
            if is_workspace_symbol {
                symbol_location_uri_source(*item)
            } else {
                location_uri_source(*item)
            }
        })
        .collect::<Vec<_>>();
    let ignored = ignored_uri_set(&uris.iter().map(String::as_str).collect::<Vec<_>>(), cwd);
    if ignored.is_empty() {
        return raw;
    }
    let filtered = items
        .iter()
        .enumerate()
        .filter_map(|(index, item)| {
            let uri = if is_workspace_symbol {
                symbol_location_uri_source(*item)
            } else {
                location_uri_source(*item)
            };
            if uri.is_none_or(|uri| !ignored.contains(&uri)) {
                raw.subprojection(&format!("/{index}")).ok()
            } else {
                None
            }
        })
        .collect::<Vec<_>>();
    Utf16JsonProjection::array(filtered).expect("filtered source array has valid child projections")
}

// -- Result formatting (`LSPTool.ts:636 formatResult` + `formatters.ts`) ------

// Empty-result messages, byte-exact from `formatters.ts`.
const NO_DEFINITION: &str = "No definition found. This may occur if the cursor is not on a symbol, or if the definition is in an external library not indexed by the LSP server.";
const NO_IMPLEMENTATION: &str = "No implementation found. This may occur if the cursor is not on a symbol, if it has no implementation, or if the implementation is in an external library not indexed by the LSP server.";
const NO_REFERENCES: &str = "No references found. This may occur if the cursor is not on a symbol, if it has no usages, or if the LSP server has not fully indexed the workspace.";
const NO_HOVER: &str = "No hover information available. This may occur if the cursor is not on a symbol, or if the LSP server has not fully indexed the file.";
const NO_DOCUMENT_SYMBOLS: &str = "No symbols found in document. This may occur if the file is empty, not supported by the LSP server, or if the server has not fully indexed the file.";
const NO_WORKSPACE_SYMBOLS: &str = "No symbols found in workspace. This may occur if the workspace is empty, or if the LSP server has not finished indexing the project.";
const NO_CALL_HIERARCHY_ITEM: &str = "No call hierarchy item found at this position";
const NO_INCOMING_CALLS: &str = "No incoming calls found. This may occur if nothing calls this function, or if the LSP server has not fully indexed the workspace.";
const NO_OUTGOING_CALLS: &str = "No outgoing calls found. This may occur if this function calls nothing, or if the LSP server has not fully indexed the workspace.";

/// `stringUtils.ts:plural` — singular for `n == 1`, else `word + "s"`.
fn plural(n: usize, word: &str) -> String {
    if n == 1 {
        word.to_string()
    } else {
        format!("{word}s")
    }
}

/// UTF-16 code-unit length, matching JavaScript's `String.prototype.length`
/// (used by `formatUri` for the relative-vs-absolute length comparison).
fn utf16_len(s: &str) -> usize {
    s.encode_utf16().count()
}

/// Posix `path.relative(from, to)` for normalized absolute paths. Both inputs
/// are absolute (cwd from `getCwd()` / file paths from `file://` URIs), so the
/// segment-prefix algorithm reproduces Node's `posix.relative` output.
fn path_relative(from: &str, to: &str) -> String {
    fn segments(p: &str) -> Vec<&str> {
        let mut out: Vec<&str> = Vec::new();
        for seg in p.split('/') {
            match seg {
                "" | "." => {}
                ".." => {
                    out.pop();
                }
                s => out.push(s),
            }
        }
        out
    }
    let f = segments(from);
    let t = segments(to);
    let mut i = 0;
    while i < f.len() && i < t.len() && f[i] == t[i] {
        i += 1;
    }
    let mut parts: Vec<&str> = vec![".."; f.len() - i];
    parts.extend_from_slice(&t[i..]);
    parts.join("/")
}

/// `formatters.ts:formatUri` — render a URI as a relative path against `cwd`
/// when that is shorter and does not climb past `../..`; otherwise the
/// absolute file path. A missing/empty URI renders `<unknown location>`.
fn format_uri(uri: Option<&str>, cwd: &Path) -> String {
    let Some(uri) = uri.filter(|u| !u.is_empty()) else {
        return "<unknown location>".to_string();
    };
    let file_path = uri_to_file_path(uri);
    let cwd_str = cwd.to_string_lossy();
    if !cwd_str.is_empty() {
        // Node path.relative resolves a non-file URI as a relative string,
        // including collapsing a scheme's repeated slashes.
        let target = if file_path.starts_with('/') {
            std::borrow::Cow::Borrowed(file_path.as_str())
        } else {
            std::borrow::Cow::Owned(format!("{cwd_str}/{file_path}"))
        };
        let relative_path = path_relative(&cwd_str, &target).replace('\\', "/");
        if utf16_len(&relative_path) < utf16_len(&file_path) && !relative_path.starts_with("../../")
        {
            return relative_path;
        }
    }
    file_path.replace('\\', "/")
}

fn format_definition_result_source(
    implementation: bool,
    result: &Utf16JsonProjection,
    cwd: &Path,
) -> Utf16JsonProjection {
    let (empty, prefix, label) = if implementation {
        (NO_IMPLEMENTATION, "Implemented in ", "implementation")
    } else {
        (NO_DEFINITION, "Defined in ", "definition")
    };
    let Some(root) = result.at_pointer("") else {
        return empty.into();
    };
    if root.is_null() {
        return empty.into();
    }
    let candidates = if let Some(items) = result_items(result) {
        items
    } else {
        vec![root]
    };
    let valid = candidates
        .into_iter()
        .filter(|item| location_uri_source(*item).is_some_and(|uri| !uri.is_empty()))
        .collect::<Vec<_>>();
    if valid.is_empty() {
        return empty.into();
    }
    let mut text = ModelText::default();
    if valid.len() == 1 {
        text.text(prefix);
        text.text(&format_location_source(valid[0], cwd));
    } else {
        text.text(&format!("Found {} {label}s:\n", valid.len()));
        for (index, item) in valid.iter().enumerate() {
            if index > 0 {
                text.text("\n");
            }
            text.text("  ");
            text.text(&format_location_source(*item, cwd));
        }
    }
    text.finish()
}

fn format_find_references_result_source(
    result: &Utf16JsonProjection,
    cwd: &Path,
) -> Utf16JsonProjection {
    let Some(items) = result_items(result) else {
        return NO_REFERENCES.into();
    };
    let valid = items
        .into_iter()
        .filter(|item| property_string(*item, "uri").is_some_and(|uri| !uri.is_empty()))
        .collect::<Vec<_>>();
    if valid.is_empty() {
        return NO_REFERENCES.into();
    }
    let mut text = ModelText::default();
    if valid.len() == 1 {
        text.text("Found 1 reference:\n  ");
        text.text(&format_location_source(valid[0], cwd));
        return text.finish();
    }
    let by_file = group_by_file_source(&valid, |item| {
        Some(format_uri(property_string(item, "uri").as_deref(), cwd))
    });
    text.text(&format!(
        "Found {} references across {} {}:",
        valid.len(),
        by_file.len(),
        plural(by_file.len(), "file")
    ));
    for (file_path, locations) in &by_file {
        text.text(&format!("\n\n{file_path}:"));
        for location in locations {
            let (line, character) = range_start_source(location.get_property("range"));
            text.text(&format!("\n  Line {}:{}", line, character));
        }
    }
    text.finish()
}

fn markup_text_units(contents: Option<JsonValueView<'_>>) -> Vec<u16> {
    let Some(contents) = contents else {
        return Vec::new();
    };
    if let Some(items) = view_items(Some(contents)) {
        let mut output = Vec::new();
        for (index, item) in items.iter().copied().enumerate() {
            if index > 0 {
                output.extend("\n\n".encode_utf16());
            }
            if let Some(units) = item.code_units() {
                output.extend_from_slice(units);
            } else if let Some(units) = property_string_units(item, "value") {
                output.extend(units);
            }
        }
        return output;
    }
    view_string_units(Some(contents))
        .or_else(|| property_string_units(contents, "value"))
        .unwrap_or_else(|| "undefined".encode_utf16().collect())
}

fn format_hover_result_source(result: &Utf16JsonProjection) -> Utf16JsonProjection {
    let Some(root) = result.at_pointer("") else {
        return NO_HOVER.into();
    };
    let Some(contents) = root.get_property("contents").filter(|v| truthy(*v)) else {
        return NO_HOVER.into();
    };
    let contents = markup_text_units(Some(contents));
    if let Some(range) = root.get_property("range").filter(|range| !range.is_null()) {
        let (line, character) = range_start_source(Some(range));
        let mut text = ModelText::default();
        text.text(&format!("Hover info at {}:{}:\n\n", line, character));
        text.units(&contents);
        return text.finish();
    }
    source_from_units(contents)
}

fn count_symbols_source(items: &[JsonValueView<'_>]) -> u64 {
    let mut count = items.len() as u64;
    let mut pending = items.to_vec();
    while let Some(symbol) = pending.pop() {
        if let Some(children) = view_items(symbol.get_property("children")) {
            count = count.saturating_add(children.len() as u64);
            pending.extend(children);
        }
    }
    count
}

fn format_document_symbol_result_source(
    result: &Utf16JsonProjection,
    cwd: &Path,
) -> Utf16JsonProjection {
    let Some(symbols) = result_items(result) else {
        return NO_DOCUMENT_SYMBOLS.into();
    };
    let Some(first) = symbols.first().copied() else {
        return NO_DOCUMENT_SYMBOLS.into();
    };
    if first.get_property("location").is_some() {
        return format_workspace_symbol_result_source(result, cwd);
    }
    let mut text = ModelText::default();
    text.text("Document symbols:");
    let mut pending = symbols
        .into_iter()
        .rev()
        .map(|symbol| (symbol, 0_usize))
        .collect::<Vec<_>>();
    while let Some((symbol, indent)) = pending.pop() {
        text.text("\n");
        text.text(&"  ".repeat(indent));
        text.units(&name_units(symbol));
        text.text(&format!(" ({})", symbol_kind_to_string_source(symbol)));
        if let Some(detail) = truthy_property_units(symbol, "detail") {
            text.text(" ");
            text.units(&detail);
        }
        let line = symbol_line(symbol);
        text.text(&format!(" - Line {}", line));
        if let Some(children) = view_items(symbol.get_property("children")) {
            pending.extend(children.into_iter().rev().map(|child| (child, indent + 1)));
        }
    }
    text.finish()
}

fn format_workspace_symbol_result_source(
    result: &Utf16JsonProjection,
    cwd: &Path,
) -> Utf16JsonProjection {
    let Some(items) = result_items(result) else {
        return NO_WORKSPACE_SYMBOLS.into();
    };
    let valid = items
        .into_iter()
        .filter(|symbol| symbol_location_uri_source(*symbol).is_some_and(|uri| !uri.is_empty()))
        .collect::<Vec<_>>();
    if valid.is_empty() {
        return NO_WORKSPACE_SYMBOLS.into();
    }
    let by_file = group_by_file_source(&valid, |symbol| {
        Some(format_uri(
            symbol_location_uri_source(symbol).as_deref(),
            cwd,
        ))
    });
    let mut text = ModelText::default();
    text.text(&format!(
        "Found {} {} in workspace:",
        valid.len(),
        plural(valid.len(), "symbol")
    ));
    for (file_path, symbols) in &by_file {
        text.text(&format!("\n\n{file_path}:"));
        for symbol in symbols {
            let location = symbol.get_property("location").expect("filtered location");
            let (line, _) = range_start_source(location.get_property("range"));
            text.text("\n  ");
            text.units(&name_units(*symbol));
            text.text(&format!(
                " ({}) - Line {}",
                symbol_kind_to_string_source(*symbol),
                line
            ));
            if let Some(container) = truthy_property_units(*symbol, "containerName") {
                text.text(" in ");
                text.units(&container);
            }
        }
    }
    text.finish()
}

fn format_call_hierarchy_item_source(item: JsonValueView<'_>, cwd: &Path) -> Utf16JsonProjection {
    let kind = symbol_kind_to_string_source(item);
    let Some(uri) = property_string(item, "uri").filter(|uri| !uri.is_empty()) else {
        let mut text = ModelText::default();
        text.units(&name_units(item));
        text.text(&format!(" ({kind}) - <unknown location>"));
        return text.finish();
    };
    let file_path = format_uri(Some(&uri), cwd);
    let line = symbol_line(item);
    let mut text = ModelText::default();
    text.units(&name_units(item));
    text.text(&format!(" ({kind}) - {file_path}:{}", line));
    if let Some(detail) = truthy_property_units(item, "detail") {
        text.text(" [");
        text.units(&detail);
        text.text("]");
    }
    text.finish()
}

fn format_prepare_call_hierarchy_result_source(
    result: &Utf16JsonProjection,
    cwd: &Path,
) -> Utf16JsonProjection {
    let Some(items) = result_items(result) else {
        return NO_CALL_HIERARCHY_ITEM.into();
    };
    if items.is_empty() {
        return NO_CALL_HIERARCHY_ITEM.into();
    }
    let mut text = ModelText::default();
    if items.len() == 1 {
        text.text("Call hierarchy item: ");
        text.source(&format_call_hierarchy_item_source(items[0], cwd));
    } else {
        text.text(&format!("Found {} call hierarchy items:", items.len()));
        for item in items {
            text.text("\n  ");
            text.source(&format_call_hierarchy_item_source(item, cwd));
        }
    }
    text.finish()
}

fn call_sites_source(call: JsonValueView<'_>) -> Option<String> {
    let ranges = view_items(call.get_property("fromRanges"))?;
    if ranges.is_empty() {
        return None;
    }
    Some(
        ranges
            .iter()
            .map(|range| {
                let (line, character) = range_start_source(Some(*range));
                format!("{}:{}", line, character)
            })
            .collect::<Vec<_>>()
            .join(", "),
    )
}

fn format_calls_source(
    result: &Utf16JsonProjection,
    cwd: &Path,
    incoming: bool,
) -> Utf16JsonProjection {
    let empty_message = if incoming {
        NO_INCOMING_CALLS
    } else {
        NO_OUTGOING_CALLS
    };
    let Some(calls) = result_items(result) else {
        return empty_message.into();
    };
    if calls.is_empty() {
        return empty_message.into();
    }
    let direction = if incoming { "incoming" } else { "outgoing" };
    let field = if incoming { "from" } else { "to" };
    let suffix = if incoming { "calls at" } else { "called from" };
    let by_file = group_by_file_source(&calls, |call| {
        let item = call.get_property(field).filter(|v| truthy(*v))?;
        Some(format_uri(property_string(item, "uri").as_deref(), cwd))
    });
    let mut text = ModelText::default();
    text.text(&format!(
        "Found {} {direction} {}:",
        calls.len(),
        plural(calls.len(), "call")
    ));
    for (file_path, group) in &by_file {
        text.text(&format!("\n\n{file_path}:"));
        for call in group {
            let Some(item) = call.get_property(field) else {
                continue;
            };
            let line = symbol_line(item);
            text.text("\n  ");
            text.units(&name_units(item));
            text.text(&format!(
                " ({}) - Line {}",
                symbol_kind_to_string_source(item),
                line
            ));
            if let Some(sites) = call_sites_source(*call) {
                text.text(&format!(" [{suffix}: {sites}]"));
            }
        }
    }
    text.finish()
}

fn truthy(value: JsonValueView<'_>) -> bool {
    !value.is_null()
        && value.code_units() != Some(&[][..])
        && value.as_bool() != Some(false)
        && value.as_number() != Some(0.0)
}

const WRONG_KIND: &str = "the language server sent an answer of the wrong kind";

/// Malformed responses are presented as ordinary LSP results with no counts.
/// These diagnostics are visible to the model, including the runtime wording.
fn response_problem(operation: &str, root: JsonValueView<'_>) -> Option<&'static str> {
    if operation == "hover" {
        let contents = root
            .get_property("contents")
            .filter(|value| truthy(*value))?;
        if contents.as_number().is_some() {
            return Some("a number is not an Object.");
        }
        if view_items(Some(contents)).is_some_and(|items| items.iter().any(|v| v.is_null())) {
            return Some("null is not an object (evaluating 'null.value')");
        }
    }
    if matches!(operation, "incomingCalls" | "outgoingCalls") {
        let incoming = operation == "incomingCalls";
        for call in view_items(Some(root))? {
            let Some(side) = call
                .get_property(if incoming { "from" } else { "to" })
                .filter(|v| truthy(*v))
            else {
                continue;
            };
            if side
                .get_property("uri")
                .is_some_and(|uri| truthy(uri) && uri.code_units().is_none())
            {
                return Some("g.startsWith is not a function. (In 'g.startsWith()', 'g.startsWith' is undefined)");
            }
            if call
                .get_property("fromRanges")
                .and_then(|ranges| ranges.code_units())
                .is_some_and(|s| !s.is_empty())
            {
                return Some(if incoming {
                    "A.fromRanges.map is not a function. (In 'A.fromRanges.map()', 'A.fromRanges.map' is undefined)"
                } else {
                    "P.fromRanges.map is not a function. (In 'P.fromRanges.map()', 'P.fromRanges.map' is undefined)"
                });
            }
        }
    }
    None
}

/// The protocol permits null for a miss. A single location is allowed only
/// for definition/implementation. For lists the CLI discards non-object
/// entries before formatting, counting or explaining git exclusions.
fn render_server_reply(
    operation: &str,
    render_as: &str,
    file_path: &Utf16JsonProjection,
    raw: Utf16JsonProjection,
    cwd: &Path,
) -> ToolCallResult {
    let error = |reason: &str| {
        lsp_tool_result(
            operation,
            file_path,
            format!("Error performing {operation}: {reason}").into(),
            None,
        )
    };
    let root = raw.at_pointer("").expect("server result has a root");
    let raw = if !truthy(root) {
        Utf16JsonProjection::parse("null").expect("null is valid JSON")
    } else if let Some(n) = root.array_len() {
        let objects = filter_objects(raw);
        if n != 0 && objects.at_pointer("").and_then(|v| v.array_len()) == Some(0) {
            return error(WRONG_KIND);
        }
        objects
    } else {
        let valid = match render_as {
            "hover" => root.object_entries().is_some(),
            "goToDefinition" | "goToImplementation" => {
                location_uri_source(root).is_some_and(|uri| !uri.is_empty())
            }
            _ => false,
        };
        if !valid {
            return error(WRONG_KIND);
        }
        raw
    };
    if let Some(reason) = raw
        .at_pointer("")
        .and_then(|root| response_problem(render_as, root))
    {
        return error(reason);
    }
    let length = |value: &Utf16JsonProjection| {
        value
            .at_pointer("")
            .and_then(|v| v.array_len())
            .unwrap_or(0)
    };
    let original_len = length(&raw);
    let filtered = filter_gitignored_results_source(render_as, raw, cwd);
    let omitted = original_len - length(&filtered);
    let (mut formatted, count, files) = format_result_source(render_as, &filtered, cwd);
    if omitted > 0 {
        let mut text = ModelText::default();
        if count > 0 {
            text.source(&formatted);
            text.text("\n\n");
        }
        text.text(&format!(
            "Left out: {omitted} {} in files that git ignores.",
            plural(omitted, "result")
        ));
        if count == 0 {
            text.text(" Nothing was found elsewhere.");
        }
        formatted = text.finish();
    }
    lsp_tool_result(operation, file_path, formatted, Some((count, files)))
}

fn filter_objects(raw: Utf16JsonProjection) -> Utf16JsonProjection {
    let items = result_items(&raw).expect("array checked by caller");
    if items.iter().all(|value| value.object_entries().is_some()) {
        return raw;
    }
    let objects = items
        .iter()
        .enumerate()
        .filter(|(_, item)| item.object_entries().is_some())
        .map(|(index, _)| {
            raw.subprojection(&format!("/{index}"))
                .expect("existing element")
        })
        .collect();
    Utf16JsonProjection::array(objects).expect("filtered objects are valid JSON")
}

fn format_result_source(
    operation: &str,
    result: &Utf16JsonProjection,
    cwd: &Path,
) -> (Utf16JsonProjection, u64, u64) {
    match operation {
        "goToDefinition" | "goToImplementation" => {
            let items = if let Some(items) = result_items(result) {
                items
            } else {
                result.at_pointer("").into_iter().collect()
            };
            let uris = items
                .iter()
                .filter_map(|item| location_uri_source(*item))
                .filter(|uri| !uri.is_empty())
                .collect::<Vec<_>>();
            let count = uris.len() as u64;
            let files = unique_uri_count_source(uris.iter().map(String::as_str));
            (
                format_definition_result_source(operation == "goToImplementation", result, cwd),
                count,
                files,
            )
        }
        "findReferences" => {
            let uris = result_items(result)
                .unwrap_or_default()
                .into_iter()
                .filter_map(|item| property_string(item, "uri"))
                .filter(|uri| !uri.is_empty())
                .collect::<Vec<_>>();
            let count = uris.len() as u64;
            let files = unique_uri_count_source(uris.iter().map(String::as_str));
            (
                format_find_references_result_source(result, cwd),
                count,
                files,
            )
        }
        "hover" => {
            let present = result.at_pointer("").is_some_and(|root| !root.is_null());
            let count = u64::from(present);
            (format_hover_result_source(result), count, count)
        }
        "documentSymbol" => {
            let symbols = result_items(result).unwrap_or_default();
            let symbol_information = symbols
                .first()
                .is_some_and(|symbol| symbol.get_property("location").is_some());
            let count = if symbol_information {
                symbols.len() as u64
            } else {
                count_symbols_source(&symbols)
            };
            let files = u64::from(!symbols.is_empty());
            (
                format_document_symbol_result_source(result, cwd),
                count,
                files,
            )
        }
        "workspaceSymbol" => {
            let uris = result_items(result)
                .unwrap_or_default()
                .into_iter()
                .filter_map(symbol_location_uri_source)
                .filter(|uri| !uri.is_empty())
                .collect::<Vec<_>>();
            let count = uris.len() as u64;
            let files = unique_uri_count_source(uris.iter().map(String::as_str));
            (
                format_workspace_symbol_result_source(result, cwd),
                count,
                files,
            )
        }
        "prepareCallHierarchy" => {
            let items = result_items(result).unwrap_or_default();
            let uris = items
                .iter()
                .filter_map(|item| property_string(*item, "uri"))
                .filter(|uri| !uri.is_empty())
                .collect::<Vec<_>>();
            let files = unique_uri_count_source(uris.iter().map(String::as_str));
            (
                format_prepare_call_hierarchy_result_source(result, cwd),
                items.len() as u64,
                files,
            )
        }
        "incomingCalls" | "outgoingCalls" => {
            let calls = result_items(result).unwrap_or_default();
            let field = if operation == "incomingCalls" {
                "from"
            } else {
                "to"
            };
            let uris = calls
                .iter()
                .filter_map(|call| call.get_property(field))
                .filter_map(|item| property_string(item, "uri"))
                .filter(|uri| !uri.is_empty())
                .collect::<Vec<_>>();
            let files = unique_uri_count_source(uris.iter().map(String::as_str));
            (
                format_calls_source(result, cwd, operation == "incomingCalls"),
                calls.len() as u64,
                files,
            )
        }
        _ => (result.to_json_string().unwrap_or_default().into(), 0, 0),
    }
}

#[derive(Default)]
struct ModelText(Vec<u16>);

impl ModelText {
    fn text(&mut self, value: &str) {
        self.0.extend(value.encode_utf16());
    }

    fn units(&mut self, value: &[u16]) {
        self.0.extend_from_slice(value);
    }

    fn source(&mut self, value: &Utf16JsonProjection) {
        if let Some(value) = value.string_units("") {
            self.units(&value);
        }
    }

    fn finish(self) -> Utf16JsonProjection {
        Utf16JsonProjection::root_string(String::from_utf16_lossy(&self.0), self.0)
            .expect("display form is derived from the retained UTF-16 units")
    }
}

fn source_from_units(units: Vec<u16>) -> Utf16JsonProjection {
    Utf16JsonProjection::root_string(String::from_utf16_lossy(&units), units)
        .expect("display form is derived from the retained UTF-16 units")
}

fn view_string_units(value: Option<JsonValueView<'_>>) -> Option<Vec<u16>> {
    value?.code_units().map(<[u16]>::to_vec)
}

fn view_string(value: Option<JsonValueView<'_>>) -> Option<String> {
    String::from_utf16(&view_string_units(value)?).ok()
}

fn property_string_units(value: JsonValueView<'_>, key: &str) -> Option<Vec<u16>> {
    view_string_units(value.get_property(key))
}

fn property_string(value: JsonValueView<'_>, key: &str) -> Option<String> {
    view_string(value.get_property(key))
}

fn property_i64(value: JsonValueView<'_>, key: &str) -> Option<i64> {
    view_i64(value.get_property(key))
}

fn view_i64(value: Option<JsonValueView<'_>>) -> Option<i64> {
    let number = value?.as_number()?;
    (number.is_finite()
        && number.fract() == 0.0
        && number >= i64::MIN as f64
        && number <= i64::MAX as f64)
        .then_some(number as i64)
}

fn view_items<'a>(value: Option<JsonValueView<'a>>) -> Option<Vec<JsonValueView<'a>>> {
    let value = value?;
    let length = value.array_len()?;
    Some(
        (0..length)
            .filter_map(|index| value.get_index(index))
            .collect(),
    )
}

fn result_items<'a>(result: &'a Utf16JsonProjection) -> Option<Vec<JsonValueView<'a>>> {
    view_items(result.at_pointer(""))
}

fn location_uri_source(item: JsonValueView<'_>) -> Option<String> {
    let uri = if item.get_property("targetUri").is_some() {
        item.get_property("targetUri")
    } else {
        item.get_property("uri")
    };
    view_string(uri)
}

fn symbol_location_uri_source(item: JsonValueView<'_>) -> Option<String> {
    property_string(item.get_property("location")?, "uri")
}

fn to_location_source(item: JsonValueView<'_>) -> (Option<String>, Option<JsonValueView<'_>>) {
    if item.get_property("targetUri").is_some() {
        let range = item
            .get_property("targetSelectionRange")
            .filter(|range| range.get_property("start").is_some_and(truthy))
            .or_else(|| item.get_property("targetRange"));
        (view_string(item.get_property("targetUri")), range)
    } else {
        (property_string(item, "uri"), item.get_property("range"))
    }
}

/// Missing coordinates have no implied first line or column.
fn range_start_source(range: Option<JsonValueView<'_>>) -> (String, String) {
    let start = range.and_then(|value| value.get_property("start"));
    let coordinate = |key| {
        start
            .and_then(|value| value.get_property(key)?.as_number())
            .map_or_else(|| "?".to_owned(), |n| (n + 1.0).to_string())
    };
    (coordinate("line"), coordinate("character"))
}

fn symbol_line(item: JsonValueView<'_>) -> String {
    let range = item
        .get_property("selectionRange")
        .filter(|range| range.get_property("start").is_some_and(truthy))
        .or_else(|| item.get_property("range"));
    range_start_source(range).0
}

fn format_location_source(item: JsonValueView<'_>, cwd: &Path) -> String {
    let (uri, range) = to_location_source(item);
    let (line, character) = range_start_source(range);
    format!("{}:{}:{}", format_uri(uri.as_deref(), cwd), line, character)
}

fn truthy_property_units(value: JsonValueView<'_>, key: &str) -> Option<Vec<u16>> {
    property_string_units(value, key).filter(|units| !units.is_empty())
}

fn name_units(value: JsonValueView<'_>) -> Vec<u16> {
    property_string_units(value, "name").unwrap_or_else(|| {
        let missing = if value
            .get_property("name")
            .is_some_and(|name| name.is_null())
        {
            "null"
        } else {
            "undefined"
        };
        missing.encode_utf16().collect()
    })
}

fn unique_uri_count_source<'a>(uris: impl Iterator<Item = &'a str>) -> u64 {
    uris.collect::<HashSet<&str>>().len() as u64
}

fn group_by_file_source<'a>(
    items: &[JsonValueView<'a>],
    key: impl Fn(JsonValueView<'a>) -> Option<String>,
) -> Vec<(String, Vec<JsonValueView<'a>>)> {
    let mut order = Vec::new();
    let mut positions = HashMap::<String, usize>::new();
    let mut groups = Vec::<Vec<JsonValueView<'a>>>::new();
    for item in items.iter().copied() {
        let Some(file) = key(item) else { continue };
        let index = match positions.get(&file).copied() {
            Some(index) => index,
            None => {
                let index = groups.len();
                positions.insert(file.clone(), index);
                order.push(file);
                groups.push(Vec::new());
                index
            }
        };
        groups[index].push(item);
    }
    order.into_iter().zip(groups).collect()
}

fn symbol_kind_to_string_source(item: JsonValueView<'_>) -> &'static str {
    match property_i64(item, "kind") {
        Some(1) => "File",
        Some(2) => "Module",
        Some(3) => "Namespace",
        Some(4) => "Package",
        Some(5) => "Class",
        Some(6) => "Method",
        Some(7) => "Property",
        Some(8) => "Field",
        Some(9) => "Constructor",
        Some(10) => "Enum",
        Some(11) => "Interface",
        Some(12) => "Function",
        Some(13) => "Variable",
        Some(14) => "Constant",
        Some(15) => "String",
        Some(16) => "Number",
        Some(17) => "Boolean",
        Some(18) => "Array",
        Some(19) => "Object",
        Some(20) => "Key",
        Some(21) => "Null",
        Some(22) => "EnumMember",
        Some(23) => "Struct",
        Some(24) => "Event",
        Some(25) => "Operator",
        Some(26) => "TypeParameter",
        _ => "Unknown",
    }
}

// -- Tool struct -------------------------------------------------------------

/// Builtin tool for the nine operations in the public schema.
pub struct LSPTool {
    pub(crate) ctx: tool_api::BuiltinToolContext,
    /// Optional shared live-cwd cell (claude-code `getCwd()`/`Ct()`). When
    /// injected (desktop), relative `filePath` expansion and the gitignore-filter
    /// root follow the post-`cd` directory; when absent (mobile/tests) they fall
    /// back to the session workspace.
    live_cwd: Option<tool_api::LiveCwdCell>,
}

impl LSPTool {
    /// Construct a new [`LSPTool`] over the supplied context.
    #[must_use]
    pub fn new(ctx: tool_api::BuiltinToolContext) -> Self {
        Self {
            ctx,
            live_cwd: None,
        }
    }

    /// Inject the shared live-cwd cell (builder; default is `None`). The desktop
    /// composition root passes the SAME cell the `BashTool` writes on a `cd`.
    #[must_use]
    pub fn with_live_cwd(mut self, cell: tool_api::LiveCwdCell) -> Self {
        self.live_cwd = Some(cell);
        self
    }

    /// The effective live cwd: the injected cell's value if present, else the
    /// session cwd when the host has no separate shell cwd.
    fn cwd_now(&self) -> PathBuf {
        self.live_cwd
            .as_ref()
            .map_or_else(|| self.ctx.cwd(), |c| c.lock().unwrap().clone())
    }

    fn lsp_registry(&self) -> Option<&Arc<LspRegistry>> {
        self.ctx.lsp_registry.as_ref()
    }

    fn input_file_path(input: &Utf16JsonProjection) -> Option<Utf16JsonProjection> {
        ["/filePath", "/file_path"].into_iter().find_map(|pointer| {
            input
                .string_units(pointer)
                .and_then(|_| input.subprojection(pointer).ok())
        })
    }

    fn input_file_path_text(input: &Utf16JsonProjection) -> Option<String> {
        String::from_utf16(&Self::input_file_path(input)?.string_units("")?).ok()
    }
}

static LSP_TOOL_SCHEMA_VALUE: Lazy<Value> = Lazy::new(|| {
    // Preserve the property and keyword insertion order of the wire schema.
    json!({
        "$schema": "https://json-schema.org/draft/2020-12/schema",
        "type": "object",
        "properties": {
            "operation": { "description": "The LSP operation to perform", "type": "string", "enum": LSP_OPERATIONS_LOCKED },
            "filePath": { "description": "The absolute or relative path to the file", "type": "string" },
            "line": { "description": "The line number (1-based, as shown in editors)", "type": "integer", "exclusiveMinimum": 0, "maximum": ops::MAX_LSP_POSITION },
            "character": { "description": "The character offset (1-based, as shown in editors)", "type": "integer", "exclusiveMinimum": 0, "maximum": ops::MAX_LSP_POSITION },
            "query": { "description": "The symbol name or partial name to search for (workspaceSymbol only). Most language servers return no results for an empty query, so always provide it when using workspaceSymbol.", "type": "string" }
        },
        "required": ["operation", "filePath", "line", "character"],
        "additionalProperties": false
    })
});

static LSP_TOOL_SCHEMA: Lazy<Utf16JsonProjection> =
    Lazy::new(|| generated_builtin_schema(&LSP_TOOL_SCHEMA_VALUE));

#[async_trait]
impl Tool for LSPTool {
    fn name(&self) -> &str {
        LSP_TOOL_NAME
    }
    fn search_hint(&self) -> Option<Utf16JsonProjection> {
        Some("code intelligence (definitions, references, symbols, hover)".into())
    }
    fn input_schema(&self) -> &Utf16JsonProjection {
        &LSP_TOOL_SCHEMA
    }
    fn native_input_validation(&self) -> bool {
        true
    }

    fn parse_native_input(
        &self,
        input: &Utf16JsonProjection,
    ) -> Option<Result<Utf16JsonProjection, tool_api::native_schema::NativeSchemaError>> {
        Some(input::parse(input))
    }

    fn input_repair_metadata(&self) -> ToolInputRepairMetadata {
        ToolInputRepairMetadata::Known {
            schema: ToolInputRepairSchema::Advertised,
            schema_provenance: ToolInputSchemaProvenance::GeneratedBuiltin,
            exempt_top_level_keys: None,
        }
    }
    fn is_enabled(&self, _: &ToolStaticContext) -> bool {
        self.lsp_registry()
            .is_some_and(|registry| registry.is_tool_available())
    }
    fn should_defer(&self) -> bool {
        true
    }

    fn is_lsp(&self) -> bool {
        true
    }
    fn max_result_size_chars(&self) -> usize {
        // claude-code `maxOutputChars: 1e5` for the LSP tool.
        100_000
    }
    fn is_concurrency_safe(&self, _: &Utf16JsonProjection) -> bool {
        true
    }
    fn is_read_only(&self, _: &Utf16JsonProjection) -> bool {
        true
    }
    fn is_destructive(&self, _: &Utf16JsonProjection) -> bool {
        false
    }
    fn is_open_world(&self, _: &Utf16JsonProjection) -> bool {
        false
    }
    fn interrupt_behavior(&self, _: &Utf16JsonProjection) -> InterruptBehavior {
        InterruptBehavior::Cancel
    }

    fn get_path(&self, input: &Utf16JsonProjection) -> Option<PathBuf> {
        // `LSPTool.ts:152-154` `getPath({ filePath }) => expandPath(filePath)`,
        // where `expandPath` resolves relatives against the live `getCwd()`.
        let file_path = Self::input_file_path_text(input)?;
        Some(expand_path_in(&file_path, &self.cwd_now()))
    }

    /// Port of `LSPTool.ts:155-209` `validateInput`: confirm the (expanded)
    /// path exists and is a regular file. Byte-exact TS messages.
    async fn validate_input(
        &self,
        input: &Utf16JsonProjection,
        _ctx: &ToolUseContext,
    ) -> Result<(), ValidationError> {
        let Some(file_path) = Self::input_file_path(input) else {
            return Err(ValidationError(
                "LSPTool: missing or non-string filePath".into(),
            ));
        };
        validate_file_path_source(&file_path, &self.cwd_now())
    }

    async fn check_permissions(
        &self,
        _: &Utf16JsonProjection,
        _: &ToolUseContext,
    ) -> PermissionResult {
        allow_lsp()
    }

    async fn description(&self, _: &Utf16JsonProjection, _: &DescriptionOptions) -> String {
        LSP_TOOL_DESCRIPTION.into()
    }
    async fn prompt(&self, _: &PromptOptions) -> Utf16JsonProjection {
        LSP_TOOL_DESCRIPTION.into()
    }

    async fn call(
        &self,
        input: Utf16JsonProjection,
        _ctx: ToolUseContext,
        _progress: ToolProgressSender,
    ) -> Result<ToolCallResult, ToolError> {
        let started = Instant::now();
        let operation = input
            .get_property("operation")
            .and_then(|value| value.code_units())
            .and_then(|units| String::from_utf16(units).ok())
            .ok_or_else(|| {
                ToolError::InvalidInput("LSPTool: missing or non-string operation".into())
            })?
            .to_string();
        // claude-code dispatches by `filePath` and resolves the server itself —
        // there is NO model-supplied `server_name`.
        let file_path_source = Self::input_file_path(&input).ok_or_else(|| {
            ToolError::InvalidInput("LSPTool: missing or non-string filePath".into())
        })?;
        let file_path_units = file_path_source
            .string_units("")
            .expect("filePath source is a string");
        let file_path = String::from_utf16(&file_path_units).map_err(|_| {
            ToolError::InvalidInput(
                validation_error_with_source_path(
                    "Path cannot be represented by this host: ",
                    &file_path_source,
                    "",
                )
                .0,
            )
        })?;
        // `workspaceSymbol` query (optional; ignored by the other operations).
        let query = input
            .get_property("query")
            .filter(|value| value.code_units().is_some())
            .and_then(|_| input.subprojection("/query").ok());
        let line = input
            .number_at("/line")
            .filter(|number| {
                number.is_finite()
                    && (0.0..=ops::MAX_LSP_POSITION as f64).contains(number)
                    && number.fract() == 0.0
            })
            .ok_or_else(|| ToolError::InvalidInput("LSPTool: missing or non-integer line".into()))?
            as u64;
        let character = input
            .number_at("/character")
            .filter(|number| {
                number.is_finite()
                    && (0.0..=ops::MAX_LSP_POSITION as f64).contains(number)
                    && number.fract() == 0.0
            })
            .ok_or_else(|| {
                ToolError::InvalidInput("LSPTool: missing or non-integer character".into())
            })? as u64;

        // 1-based position guard — emits no STARTED to keep paired events.
        if line < 1 || character < 1 {
            return Err(ToolError::InvalidInput(LSP_POSITION_ERROR.into()));
        }

        let op = serde_json::from_value::<ops::LspOperation>(Value::String(operation.clone()))
            .ok()
            .filter(|op| !matches!(op, ops::LspOperation::Completion))
            .ok_or_else(|| {
                ToolError::InvalidInput(
                    format!(
                        "LSPTool: unknown operation {operation:?}; allowed: {}",
                        LSP_OPERATIONS_LOCKED.join(", ")
                    )
                    .into(),
                )
            })?;

        let bus = &self.ctx.bus;
        emit(
            bus,
            LSP_STARTED,
            &[
                ("_PROTO_operation", pii(&operation)),
                ("_PROTO_file_path", pii(&file_path)),
                ("line", verified_int(line)),
                ("character", verified_int(character)),
            ],
        )
        .await;

        let registry = match self.lsp_registry() {
            Some(r) => r,
            None => {
                emit(
                    bus,
                    LSP_FAILED,
                    &[
                        ("_PROTO_file_path", pii(&file_path)),
                        ("error_kind", verified_str("registry_unconfigured")),
                    ],
                )
                .await;
                return Ok(lsp_tool_result(
                    &operation,
                    &file_path_source,
                    "LSP server manager not initialized. This may indicate a startup issue.".into(),
                    None,
                ));
            }
        };

        // `LSPTool.ts:225` `expandPath(input.filePath)` — tilde / relative path
        // resolution (against the live `getCwd()`) before the file is routed
        // to a server or opened.
        let live_cwd = self.cwd_now();
        let expanded = expand_path_in(&file_path, &live_cwd);
        let path = expanded.as_path();
        // `getCwd()` for the gitignore filter (`LSPTool.ts:226`) — live cwd.
        let cwd = live_cwd;
        if let Some(reason) = registry.block_reason(path) {
            return Ok(lsp_tool_result(
                &operation,
                &file_path_source,
                reason.into(),
                None,
            ));
        }
        let document = match registry.document_path_for_host_path(path, &cwd) {
            Ok(document) => document,
            Err(error) => {
                return Ok(lsp_tool_result(
                    &operation,
                    &file_path_source,
                    lsp_error_result_text(&operation, &error),
                    None,
                ));
            }
        };

        // Resolve (and start, if needed) the server responsible for this file —
        // claude-code routes by filePath, never a model-supplied server name.
        // A file with no configured server yields the documented "no server
        // available" error.
        let (server_name, client, config) = match registry
            .ensure_client_for_file_in_workspace(path, &cwd)
            .await
        {
            Ok(triple) => triple,
            Err(lingxi_core::host::LspError::Unavailable) => {
                let extension = path
                    .extension()
                    .and_then(|extension| extension.to_str())
                    .map(|extension| format!(".{extension}"))
                    .unwrap_or_default();
                return Ok(lsp_tool_result(
                    &operation,
                    &file_path_source,
                    format!("No LSP server available for file type: {extension}").into(),
                    None,
                ));
            }
            Err(e) => {
                emit(
                    bus,
                    LSP_FAILED,
                    &[
                        ("_PROTO_file_path", pii(&file_path)),
                        ("error_kind", verified_str("no_server_for_file")),
                    ],
                )
                .await;
                return Ok(lsp_tool_result(
                    &operation,
                    &file_path_source,
                    lsp_error_result_text(&operation, &e),
                    None,
                ));
            }
        };

        let tracker = registry.open_file_tracker();

        let res = ops::tool_request(
            &client, &tracker, &config, &document, op, line, character, query,
        )
        .await;

        match res {
            Ok(r) => {
                emit(
                    bus,
                    LSP_COMPLETED,
                    &[
                        ("_PROTO_operation", pii(&operation)),
                        ("_PROTO_server_name", pii(&server_name)),
                        (
                            "duration_ms",
                            verified_int(started.elapsed().as_millis() as u64),
                        ),
                    ],
                )
                .await;
                let mut raw = r.raw;
                // Guest paths are mapped before gitignore checks and display.
                let _ = rewrite_server_uris_to_host_source(&mut raw, registry.as_ref());
                let render_as = if r.operation == ops::LspOperation::PrepareCallHierarchy {
                    LSP_OPERATION_PREPARE_CALL_HIERARCHY
                } else {
                    &operation
                };
                Ok(render_server_reply(
                    &operation,
                    render_as,
                    &file_path_source,
                    raw,
                    &cwd,
                ))
            }
            // `LSPTool.ts:265-272` — a file over the 10 MB cap is NOT an error;
            // it returns a graceful success whose `result` states the size in
            // MB (`Math.ceil(size / 1_000_000)`), not a hard byte error.
            Err(ops::LspOperationError::FileTooLarge { size, .. }) => {
                emit(
                    bus,
                    LSP_COMPLETED,
                    &[
                        ("_PROTO_operation", pii(&operation)),
                        ("_PROTO_server_name", pii(&server_name)),
                        (
                            "duration_ms",
                            verified_int(started.elapsed().as_millis() as u64),
                        ),
                    ],
                )
                .await;
                // `LSPTool.ts:265-272` — `Output` carries the message as
                // `result`; the model sees it via `model_content` (no
                // `resultCount`/`fileCount`, matching the TS `Output`).
                let result = file_too_large_message(size).into();
                Ok(lsp_tool_result(&operation, &file_path_source, result, None))
            }
            Err(e) => {
                emit(
                    bus,
                    LSP_FAILED,
                    &[
                        ("_PROTO_operation", pii(&operation)),
                        ("_PROTO_server_name", pii(&server_name)),
                        ("error_kind", verified_str("operation")),
                    ],
                )
                .await;
                Ok(lsp_tool_result(
                    &operation,
                    &file_path_source,
                    lsp_operation_error_result_text(&operation, &e),
                    None,
                ))
            }
        }
    }
}

fn lsp_tool_result(
    operation: &str,
    file_path: &Utf16JsonProjection,
    result: Utf16JsonProjection,
    counts: Option<(u64, u64)>,
) -> ToolCallResult {
    let mut data = vec![
        (
            "operation".to_string(),
            Utf16JsonProjection::from(operation),
        ),
        ("result".to_string(), result.clone()),
        ("filePath".to_string(), file_path.clone()),
    ];
    if let Some((result_count, file_count)) = counts {
        data.push((
            "resultCount".to_string(),
            Utf16JsonProjection::parse(&result_count.to_string())
                .expect("generated result count is valid JSON"),
        ));
        data.push((
            "fileCount".to_string(),
            Utf16JsonProjection::parse(&file_count.to_string())
                .expect("generated file count is valid JSON"),
        ));
    }
    let data = Utf16JsonProjection::object(data).expect("LSP tool output object is valid");
    let model_content = if result
        .string_at("")
        .is_some_and(|text| text.trim().is_empty())
    {
        "(LSP completed with no output)".into()
    } else {
        result
    };
    ToolCallResult {
        data,
        model_content: Some(model_content),
        new_messages: vec![],
        context_modifier: None,
        is_error: false,
        mcp_meta: None,
        subagent_hooks_fired: false,
    }
}

fn lsp_error_result_text(
    operation: &str,
    error: &lingxi_core::host::LspError,
) -> Utf16JsonProjection {
    let mut text = ModelText::default();
    text.text(&format!("Error performing {operation}: "));
    match error {
        lingxi_core::host::LspError::ServerError(message) => text.source(message),
        other => text.text(&other.to_string()),
    }
    text.finish()
}

fn lsp_operation_error_result_text(
    operation: &str,
    error: &ops::LspOperationError,
) -> Utf16JsonProjection {
    if let ops::LspOperationError::Lsp(error) = error {
        return lsp_error_result_text(operation, error);
    }
    let mut text = ModelText::default();
    text.text(&format!("Error performing {operation}: {}", error));
    text.finish()
}

#[cfg(test)]
mod tests {
    use super::*;
    use async_trait::async_trait;
    use jsonrpc::Connection;
    use lingxi_core::types::McpConnectionId;
    use serde_json::Value;

    fn generated_input(value: &Value) -> Utf16JsonProjection {
        Utf16JsonProjection::from_serde_value(value).expect("generated LSP test input")
    }

    // Exercise the same projection-based code as Tool::call. A second Value
    // formatter used to hide differences (e.g. a missing blank line).
    fn format_result(operation: &str, result: &Value, cwd: &Path) -> (String, u64, u64) {
        let (text, count, files) = format_result_source(operation, &generated_input(result), cwd);
        (text.string_at("").unwrap().to_owned(), count, files)
    }

    fn filter_gitignored_results(operation: &str, raw: Value, cwd: &Path) -> Value {
        let filtered = filter_gitignored_results_source(operation, generated_input(&raw), cwd);
        serde_json::from_str(&filtered.to_json_string().unwrap()).unwrap()
    }

    #[test]
    fn lsp_name_locked() {
        assert_eq!(LSP_TOOL_NAME, "LSP");
    }

    #[test]
    fn output_shape_and_key_order_match_claude_code_2_1_358() {
        let result = lsp_tool_result(
            "hover",
            &"src/lib.rs".into(),
            "details".into(),
            Some((1, 1)),
        );
        assert_eq!(
            result.data.to_json_string().unwrap(),
            r#"{"operation":"hover","result":"details","filePath":"src/lib.rs","resultCount":1,"fileCount":1}"#
        );
        assert_eq!(
            result
                .model_content
                .as_ref()
                .and_then(|value| value.string_at("")),
            Some("details")
        );
    }

    #[test]
    fn public_schema_does_not_add_a_port_only_file_path_constraint() {
        let properties = LSP_TOOL_SCHEMA.get_property("properties").unwrap();
        let file_path = properties.get_property("filePath").unwrap();
        assert!(file_path.get_property("minLength").is_none());
    }

    #[test]
    fn source_hover_formatter_retains_unpaired_model_text() {
        let result = Utf16JsonProjection::parse(r#"{"contents":"hover\ud800"}"#).unwrap();
        let (formatted, count, files) = format_result_source("hover", &result, &cwd());
        let units = formatted.string_units("").unwrap();
        assert!(units
            .windows(2)
            .any(|window| window == [b'r' as u16, 0xd800]));
        assert_eq!((count, files), (1, 1));
    }

    #[test]
    fn source_tool_result_preserves_exact_model_text_and_path() {
        let result = lsp_tool_result(
            "hover",
            &Utf16JsonProjection::root_string(
                "src/�.rs".to_string(),
                vec![
                    b's' as u16,
                    b'r' as u16,
                    b'c' as u16,
                    b'/' as u16,
                    0xd800,
                    b'.' as u16,
                    b'r' as u16,
                    b's' as u16,
                ],
            )
            .unwrap(),
            Utf16JsonProjection::root_string("x�".to_string(), vec![b'x' as u16, 0xd800]).unwrap(),
            None,
        );
        assert_eq!(result.data.string_units("/filePath").unwrap()[4], 0xd800);
        assert_eq!(
            result.model_content.unwrap().string_units("").unwrap(),
            vec![b'x' as u16, 0xd800]
        );
    }

    #[test]
    fn source_file_path_with_unpaired_unit_is_rejected_at_host_boundary() {
        let file_path = Utf16JsonProjection::root_string(
            "src/�.rs".to_string(),
            vec![
                b's' as u16,
                b'r' as u16,
                b'c' as u16,
                b'/' as u16,
                0xd800,
                b'.' as u16,
                b'r' as u16,
                b's' as u16,
            ],
        )
        .unwrap();

        let error = validate_file_path_source(&file_path, &cwd()).unwrap_err();
        assert!(error
            .0
            .string_at("")
            .unwrap()
            .starts_with("Path cannot be represented by this host: src/"));
        assert!(error
            .0
            .string_units("")
            .unwrap()
            .windows(1)
            .any(|unit| unit == [0xd800]));
    }

    #[test]
    fn source_lsp_server_error_reaches_model_result_without_replacement() {
        let message_units = "server said "
            .encode_utf16()
            .chain([0xd800])
            .collect::<Vec<_>>();
        let message = Utf16JsonProjection::root_string(
            String::from_utf16_lossy(&message_units),
            message_units.clone(),
        )
        .unwrap();
        let error = ops::LspOperationError::Lsp(lingxi_core::host::LspError::ServerError(message));
        let model_text = lsp_operation_error_result_text("hover", &error);
        let mut expected = "Error performing hover: "
            .encode_utf16()
            .collect::<Vec<_>>();
        expected.extend_from_slice(&message_units);
        assert_eq!(model_text.string_units(""), Some(expected.clone()));

        let result = lsp_tool_result("hover", &"src/a.rs".into(), model_text, None);
        assert_eq!(
            result.model_content.unwrap().string_units(""),
            Some(expected.clone())
        );
        assert_eq!(result.data.string_units("/result"), Some(expected));
    }

    #[test]
    fn lsp_operations_locked_array_matches_constants() {
        // Locked to the TS surface order (`LSPTool.ts:62-72`).
        assert_eq!(
            LSP_OPERATIONS_LOCKED,
            [
                "goToDefinition",
                "findReferences",
                "hover",
                "documentSymbol",
                "workspaceSymbol",
                "goToImplementation",
                "prepareCallHierarchy",
                "incomingCalls",
                "outgoingCalls"
            ]
        );
        assert_eq!(LSP_OPERATION_GO_TO_DEFINITION, "goToDefinition");
        assert_eq!(LSP_OPERATION_FIND_REFERENCES, "findReferences");
        assert_eq!(LSP_OPERATION_HOVER, "hover");
        assert_eq!(LSP_OPERATION_DOCUMENT_SYMBOL, "documentSymbol");
        assert_eq!(LSP_OPERATION_WORKSPACE_SYMBOL, "workspaceSymbol");
        assert_eq!(LSP_OPERATION_GO_TO_IMPLEMENTATION, "goToImplementation");
        assert_eq!(LSP_OPERATION_PREPARE_CALL_HIERARCHY, "prepareCallHierarchy");
        assert_eq!(LSP_OPERATION_INCOMING_CALLS, "incomingCalls");
        assert_eq!(LSP_OPERATION_OUTGOING_CALLS, "outgoingCalls");
    }

    #[test]
    fn lsp_position_error_byte_locked() {
        assert_eq!(
            LSP_POSITION_ERROR,
            "LSP position must be 1-based (line >= 1, character >= 1)"
        );
    }

    #[test]
    fn lsp_server_not_running_template() {
        let s = format!("LSP server '{}' is not running", "rust-analyzer");
        assert_eq!(s, "LSP server 'rust-analyzer' is not running");
    }

    // -- LSP.1: too-large file → graceful MB success message -----------------

    #[test]
    fn file_too_large_message_reports_mb_byte_exact() {
        // 20 MB exactly → 20MB; matches `Math.ceil(20_000_000 / 1_000_000)`.
        assert_eq!(
            file_too_large_message(20_000_000),
            "File too large for LSP analysis (20MB exceeds 10MB limit)"
        );
        // One byte over 10 MB → ceil(10.000001) = 11MB (NOT bytes).
        assert_eq!(
            file_too_large_message(10_000_001),
            "File too large for LSP analysis (11MB exceeds 10MB limit)"
        );
        // 15.5 MB → ceil = 16MB.
        assert_eq!(
            file_too_large_message(15_500_000),
            "File too large for LSP analysis (16MB exceeds 10MB limit)"
        );
    }

    // -- LSP.2: validate_input existence / not-a-file ------------------------

    #[test]
    fn validate_input_missing_file_message_byte_exact() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("nope.rs");
        let p = missing.to_string_lossy().into_owned();
        let err = validate_file_path(&p).unwrap_err();
        let expected = format!("File does not exist: {p}");
        assert_eq!(err.0.string_at(""), Some(expected.as_str()));
    }

    #[test]
    fn validate_input_directory_is_not_a_file_message_byte_exact() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().to_string_lossy().into_owned();
        let err = validate_file_path(&p).unwrap_err();
        let expected = format!("Path is not a file: {p}");
        assert_eq!(err.0.string_at(""), Some(expected.as_str()));
    }

    #[test]
    fn validate_input_regular_file_ok() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("ok.rs");
        std::fs::write(&file, b"fn main() {}").unwrap();
        let p = file.to_string_lossy().into_owned();
        assert!(validate_file_path(&p).is_ok());
    }

    // -- LSP.3: tilde / relative path expansion ------------------------------

    #[test]
    fn expand_path_tilde_forms() {
        assert_eq!(expand_path("~"), home_dir());
        assert_eq!(expand_path("~/foo/bar"), home_dir().join("foo/bar"));
    }

    #[test]
    fn expand_path_absolute_unchanged() {
        assert_eq!(
            expand_path("/abs/path/file.rs"),
            PathBuf::from("/abs/path/file.rs")
        );
    }

    #[test]
    fn expand_path_relative_resolves_against_cwd() {
        let got = expand_path("rel/dir/file.rs");
        assert!(got.is_absolute());
        assert_eq!(got, current_cwd().join("rel/dir/file.rs"));
    }

    #[test]
    fn uri_to_file_path_decodes_percent_encoding() {
        assert_eq!(uri_to_file_path("file:///tmp/a%20b/c.rs"), "/tmp/a b/c.rs");
        // Malformed percent escape → fall back to the un-decoded body.
        assert_eq!(uri_to_file_path("file:///tmp/x%2"), "/tmp/x%2");
    }

    // -- LSP.4: gitignore filtering ------------------------------------------

    fn file_uri(p: &std::path::Path) -> String {
        format!("file://{}", p.to_string_lossy())
    }

    #[derive(Debug)]
    struct TestPathMapper;

    struct DummyTransport(Option<Arc<Connection>>);

    mod replay;

    #[async_trait]
    impl lingxi_core::host::LspTransport for DummyTransport {
        async fn start_server(
            &self,
            _config: &lingxi_core::host::LspServerConfig,
        ) -> Result<lingxi_core::host::LspRawConnection, lingxi_core::host::LspError> {
            Ok(lingxi_core::host::LspRawConnection {
                connection_id: McpConnectionId::new(),
            })
        }

        async fn initialize(
            &self,
            _conn: &lingxi_core::host::LspRawConnection,
            _root_uri: &str,
        ) -> Result<lingxi_core::host::LspServerCapabilities, lingxi_core::host::LspError> {
            Ok(lingxi_core::host::LspServerCapabilities {
                text_document_sync: Some("full".into()),
                completion: false,
                hover: true,
                definition: true,
                references: true,
                diagnostics: false,
                symbols: true,
                formatting: false,
                rename: false,
                code_action: false,
            })
        }

        async fn connection(
            &self,
            _conn_id: McpConnectionId,
        ) -> Result<Arc<Connection>, lingxi_core::host::LspError> {
            self.0
                .clone()
                .ok_or(lingxi_core::host::LspError::Unavailable)
        }

        async fn request(
            &self,
            _connection: &lingxi_core::host::LspRawConnection,
            _method: &str,
            _params: Utf16JsonProjection,
        ) -> Result<Utf16JsonProjection, lingxi_core::host::LspError> {
            Err(lingxi_core::host::LspError::Unavailable)
        }

        async fn notify(
            &self,
            _connection: &lingxi_core::host::LspRawConnection,
            _method: &str,
            _params: Utf16JsonProjection,
        ) -> Result<(), lingxi_core::host::LspError> {
            Err(lingxi_core::host::LspError::Unavailable)
        }

        async fn shutdown(
            &self,
            _connection_id: McpConnectionId,
        ) -> Result<(), lingxi_core::host::LspError> {
            Ok(())
        }

        async fn terminate(
            &self,
            _connection_id: McpConnectionId,
        ) -> Result<(), lingxi_core::host::LspError> {
            Ok(())
        }

        async fn is_alive(&self, _connection_id: McpConnectionId) -> bool {
            self.0.is_some()
        }

        fn is_available(&self) -> bool {
            true
        }
    }

    impl lsp::LspPathMapper for TestPathMapper {
        fn map_host_path(
            &self,
            path: &Path,
            _workspace_cwd: &Path,
        ) -> Result<lsp::LspDocumentPath, lingxi_core::host::LspError> {
            let uri = self.uri_for_host_path(path)?;
            Ok(lsp::LspDocumentPath {
                host_path: path.to_path_buf(),
                server_path: path.to_path_buf(),
                uri,
            })
        }

        fn workspace_root_for(
            &self,
            workspace_cwd: &Path,
        ) -> Result<PathBuf, lingxi_core::host::LspError> {
            Ok(workspace_cwd.to_path_buf())
        }

        fn uri_for_host_path(&self, path: &Path) -> Result<Url, lingxi_core::host::LspError> {
            Url::from_file_path(path).map_err(|()| {
                lingxi_core::host::LspError::Transport(format!(
                    "cannot convert path to file URI: {}",
                    path.display()
                ))
            })
        }

        fn host_path_for_uri(
            &self,
            uri: &Url,
        ) -> Result<Option<PathBuf>, lingxi_core::host::LspError> {
            let Ok(path) = uri.to_file_path() else {
                return Ok(None);
            };
            Ok(Some(PathBuf::from(
                path.to_string_lossy().replace("/guest/", "/host/"),
            )))
        }
    }

    #[test]
    fn rewrite_server_uris_maps_guest_paths_back_to_host() {
        let registry = LspRegistry::new(Arc::new(DummyTransport(None)))
            .with_path_mapper(Arc::new(TestPathMapper));
        let mut raw = json!({
            "uri": "file:///guest/app/main.jsx",
            "targetUri": "file:///guest/app/impl.jsx",
            "nested": { "uri": "file:///guest/lib/util.js" }
        });

        let mut source = generated_input(&raw);
        rewrite_server_uris_to_host_source(&mut source, &registry).expect("rewrite");
        raw = serde_json::from_str(&source.to_json_string().unwrap()).unwrap();

        assert_eq!(raw["uri"], "file:///host/app/main.jsx");
        assert_eq!(raw["targetUri"], "file:///host/app/impl.jsx");
        assert_eq!(raw["nested"]["uri"], "file:///host/lib/util.js");
    }

    #[test]
    fn filter_gitignored_drops_ignored_locations() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        // Real git repo so `git check-ignore` resolves.
        let git = |args: &[&str]| {
            std::process::Command::new("git")
                .args(args)
                .current_dir(root)
                .output()
                .unwrap();
        };
        git(&["init", "-q"]);
        std::fs::write(root.join(".gitignore"), b"ignored/\n").unwrap();
        std::fs::create_dir(root.join("ignored")).unwrap();
        std::fs::write(root.join("ignored/secret.rs"), b"x").unwrap();
        std::fs::write(root.join("keep.rs"), b"y").unwrap();

        let kept = file_uri(&root.join("keep.rs"));
        let dropped = file_uri(&root.join("ignored/secret.rs"));
        let raw = json!([
            { "uri": kept, "range": {} },
            { "uri": dropped, "range": {} },
        ]);

        let out = filter_gitignored_results("findReferences", raw, root);
        let arr = out.as_array().unwrap();
        assert_eq!(arr.len(), 1, "ignored location should be filtered out");
        assert_eq!(arr[0]["uri"].as_str().unwrap(), kept);
    }

    #[test]
    fn filter_gitignored_workspace_symbol_uses_location_uri() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::process::Command::new("git")
            .args(["init", "-q"])
            .current_dir(root)
            .output()
            .unwrap();
        std::fs::write(root.join(".gitignore"), b"target/\n").unwrap();
        std::fs::create_dir(root.join("target")).unwrap();
        std::fs::write(root.join("target/gen.rs"), b"x").unwrap();
        std::fs::write(root.join("src.rs"), b"y").unwrap();

        let kept = file_uri(&root.join("src.rs"));
        let dropped = file_uri(&root.join("target/gen.rs"));
        let raw = json!([
            { "name": "A", "location": { "uri": kept, "range": {} } },
            { "name": "B", "location": { "uri": dropped, "range": {} } },
        ]);

        let out = filter_gitignored_results("workspaceSymbol", raw, root);
        let arr = out.as_array().unwrap();
        assert_eq!(arr.len(), 1);
        assert_eq!(arr[0]["name"].as_str().unwrap(), "A");
    }

    #[test]
    fn filter_gitignored_ignores_non_location_ops_and_non_arrays() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        // hover (not a location op) — returned verbatim.
        let hover = json!({ "contents": "doc" });
        assert_eq!(
            filter_gitignored_results("hover", hover.clone(), root),
            hover
        );
        // goToDefinition single (non-array) Location — TS only filters arrays.
        let single = json!({ "uri": "file:///whatever.rs", "range": {} });
        assert_eq!(
            filter_gitignored_results("goToDefinition", single.clone(), root),
            single
        );
    }

    #[test]
    fn filter_gitignored_keeps_all_when_nothing_ignored() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::process::Command::new("git")
            .args(["init", "-q"])
            .current_dir(root)
            .output()
            .unwrap();
        std::fs::write(root.join("a.rs"), b"x").unwrap();
        std::fs::write(root.join("b.rs"), b"y").unwrap();
        let raw = json!([
            { "uri": file_uri(&root.join("a.rs")), "range": {} },
            { "uri": file_uri(&root.join("b.rs")), "range": {} },
        ]);
        let out = filter_gitignored_results("goToImplementation", raw.clone(), root);
        assert_eq!(out, raw);
    }

    #[test]
    fn filter_gitignored_location_link_uses_target_uri() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::process::Command::new("git")
            .args(["init", "-q"])
            .current_dir(root)
            .output()
            .unwrap();
        std::fs::write(root.join(".gitignore"), b"dist/\n").unwrap();
        std::fs::create_dir(root.join("dist")).unwrap();
        std::fs::write(root.join("dist/out.rs"), b"x").unwrap();
        std::fs::write(root.join("in.rs"), b"y").unwrap();

        let kept = file_uri(&root.join("in.rs"));
        let dropped = file_uri(&root.join("dist/out.rs"));
        // LocationLink shape: `targetUri` rather than `uri`.
        let raw = json!([
            { "targetUri": kept, "targetRange": {} },
            { "targetUri": dropped, "targetRange": {} },
        ]);
        let out = filter_gitignored_results("goToDefinition", raw, root);
        let arr = out.as_array().unwrap();
        assert_eq!(arr.len(), 1);
        assert_eq!(arr[0]["targetUri"].as_str().unwrap(), kept);
    }

    // -- LSP.5: result formatting (byte-exact, with-results + empty cases) ---

    fn cwd() -> PathBuf {
        PathBuf::from("/home/user/project")
    }

    fn loc(rel: &str, line: i64, character: i64) -> Value {
        json!({
            "uri": format!("file:///home/user/project/{rel}"),
            "range": { "start": { "line": line, "character": character },
                       "end": { "line": line, "character": character } },
        })
    }

    #[test]
    fn format_uri_renders_relative_when_shorter() {
        // file:// → percent-decoded → relative to cwd, shorter and not ../..
        assert_eq!(
            format_uri(Some("file:///home/user/project/src/main.rs"), &cwd()),
            "src/main.rs"
        );
        // Missing/empty URI → defensive backstop string.
        assert_eq!(format_uri(None, &cwd()), "<unknown location>");
        assert_eq!(format_uri(Some(""), &cwd()), "<unknown location>");
    }

    #[test]
    fn format_uri_keeps_absolute_when_relative_climbs_two_levels() {
        // ../../ outside cwd → keep the absolute path.
        assert_eq!(format_uri(Some("file:///etc/hosts"), &cwd()), "/etc/hosts");
    }

    #[test]
    fn go_to_definition_single_and_empty_and_multi() {
        // Single Location.
        let single = loc("src/main.rs", 9, 4);
        let (s, rc, fc) = format_result("goToDefinition", &single, &cwd());
        assert_eq!(s, "Defined in src/main.rs:10:5");
        assert_eq!((rc, fc), (1, 1));

        // Empty array → no-definition message.
        let (e, rc, fc) = format_result("goToDefinition", &json!([]), &cwd());
        assert_eq!(e, NO_DEFINITION);
        assert_eq!((rc, fc), (0, 0));

        // Multiple definitions.
        let multi = json!([loc("src/a.rs", 0, 0), loc("src/b.rs", 1, 2)]);
        let (m, rc, fc) = format_result("goToImplementation", &multi, &cwd());
        assert_eq!(
            m,
            "Found 2 implementations:\n  src/a.rs:1:1\n  src/b.rs:2:3"
        );
        assert_eq!((rc, fc), (2, 2));
    }

    #[test]
    fn go_to_definition_location_link_uses_target_selection_range() {
        let link = json!([{
            "targetUri": "file:///home/user/project/src/x.rs",
            "targetRange": { "start": { "line": 0, "character": 0 } },
            "targetSelectionRange": { "start": { "line": 41, "character": 7 } },
        }]);
        let (s, _, _) = format_result("goToDefinition", &link, &cwd());
        assert_eq!(s, "Defined in src/x.rs:42:8");
    }

    #[test]
    fn find_references_one_grouped_and_empty() {
        let one = json!([loc("src/main.rs", 9, 4)]);
        let (s, rc, fc) = format_result("findReferences", &one, &cwd());
        assert_eq!(s, "Found 1 reference:\n  src/main.rs:10:5");
        assert_eq!((rc, fc), (1, 1));

        let grouped = json!([loc("a.rs", 0, 0), loc("a.rs", 4, 2), loc("b.rs", 1, 1)]);
        let (g, rc, fc) = format_result("findReferences", &grouped, &cwd());
        assert_eq!(
            g,
            "Found 3 references across 2 files:\n\na.rs:\n  Line 1:1\n  Line 5:3\n\nb.rs:\n  Line 2:2"
        );
        assert_eq!((rc, fc), (3, 2));

        let (e, rc, fc) = format_result("findReferences", &json!([]), &cwd());
        assert_eq!(e, NO_REFERENCES);
        assert_eq!((rc, fc), (0, 0));
    }

    #[test]
    fn hover_with_range_markup_and_null() {
        let hover = json!({
            "contents": { "kind": "markdown", "value": "fn foo() -> ()" },
            "range": { "start": { "line": 9, "character": 4 } },
        });
        let (s, rc, fc) = format_result("hover", &hover, &cwd());
        assert_eq!(s, "Hover info at 10:5:\n\nfn foo() -> ()");
        assert_eq!((rc, fc), (1, 1));

        // Array contents joined by blank lines; no range → bare content.
        let arr = json!({ "contents": ["line one", { "value": "line two" }] });
        let (a, _, _) = format_result("hover", &arr, &cwd());
        assert_eq!(a, "line one\n\nline two");

        let (e, rc, fc) = format_result("hover", &Value::Null, &cwd());
        assert_eq!(e, NO_HOVER);
        assert_eq!((rc, fc), (0, 0));
    }

    #[test]
    fn document_symbol_hierarchy_and_empty() {
        let symbols = json!([{
            "name": "Foo",
            "kind": 5,
            "range": { "start": { "line": 0, "character": 0 } },
            "children": [{
                "name": "bar",
                "kind": 6,
                "detail": "() -> ()",
                "range": { "start": { "line": 2, "character": 4 } },
            }],
        }]);
        let (s, rc, fc) = format_result("documentSymbol", &symbols, &cwd());
        assert_eq!(
            s,
            "Document symbols:\nFoo (Class) - Line 1\n  bar (Method) () -> () - Line 3"
        );
        // Counts nested children: Foo + bar = 2; one file.
        assert_eq!((rc, fc), (2, 1));

        let (e, rc, fc) = format_result("documentSymbol", &json!([]), &cwd());
        assert_eq!(e, NO_DOCUMENT_SYMBOLS);
        assert_eq!((rc, fc), (0, 0));
    }

    #[test]
    fn document_symbol_information_delegates_to_workspace() {
        // A `SymbolInformation[]` payload (has `location`) renders like the
        // workspace-symbol formatter.
        let symbols = json!([{
            "name": "Foo",
            "kind": 5,
            "location": loc("src/lib.rs", 0, 0),
        }]);
        let (s, _, _) = format_result("documentSymbol", &symbols, &cwd());
        assert_eq!(
            s,
            "Found 1 symbol in workspace:\n\nsrc/lib.rs:\n  Foo (Class) - Line 1"
        );
    }

    #[test]
    fn workspace_symbol_with_container_plural_and_empty() {
        let symbols = json!([
            { "name": "Foo", "kind": 5, "location": loc("src/lib.rs", 0, 0), "containerName": "mod" },
            { "name": "bar", "kind": 12, "location": loc("src/lib.rs", 9, 0) },
        ]);
        let (s, rc, fc) = format_result("workspaceSymbol", &symbols, &cwd());
        assert_eq!(
            s,
            "Found 2 symbols in workspace:\n\nsrc/lib.rs:\n  Foo (Class) - Line 1 in mod\n  bar (Function) - Line 10"
        );
        assert_eq!((rc, fc), (2, 1));

        let (e, rc, fc) = format_result("workspaceSymbol", &json!([]), &cwd());
        assert_eq!(e, NO_WORKSPACE_SYMBOLS);
        assert_eq!((rc, fc), (0, 0));
    }

    #[test]
    fn prepare_call_hierarchy_single_multi_and_empty() {
        let single = json!([{
            "name": "foo",
            "kind": 12,
            "uri": "file:///home/user/project/src/main.rs",
            "range": { "start": { "line": 9, "character": 0 } },
            "detail": "fn foo()",
        }]);
        let (s, rc, fc) = format_result("prepareCallHierarchy", &single, &cwd());
        assert_eq!(
            s,
            "Call hierarchy item: foo (Function) - src/main.rs:10 [fn foo()]"
        );
        assert_eq!((rc, fc), (1, 1));

        let multi = json!([
            { "name": "a", "kind": 12, "uri": "file:///home/user/project/src/a.rs",
              "range": { "start": { "line": 0, "character": 0 } } },
            { "name": "b", "kind": 6, "uri": "file:///home/user/project/src/b.rs",
              "range": { "start": { "line": 4, "character": 0 } } },
        ]);
        let (m, rc, fc) = format_result("prepareCallHierarchy", &multi, &cwd());
        assert_eq!(
            m,
            "Found 2 call hierarchy items:\n  a (Function) - src/a.rs:1\n  b (Method) - src/b.rs:5"
        );
        assert_eq!((rc, fc), (2, 2));

        let (e, rc, fc) = format_result("prepareCallHierarchy", &json!([]), &cwd());
        assert_eq!(e, NO_CALL_HIERARCHY_ITEM);
        assert_eq!((rc, fc), (0, 0));
    }

    #[test]
    fn incoming_calls_with_sites_and_empty() {
        let calls = json!([{
            "from": {
                "name": "caller",
                "kind": 12,
                "uri": "file:///home/user/project/src/a.rs",
                "range": { "start": { "line": 4, "character": 0 } },
            },
            "fromRanges": [
                { "start": { "line": 5, "character": 8 } },
                { "start": { "line": 9, "character": 2 } },
            ],
        }]);
        let (s, rc, fc) = format_result("incomingCalls", &calls, &cwd());
        assert_eq!(
            s,
            "Found 1 incoming call:\n\nsrc/a.rs:\n  caller (Function) - Line 5 [calls at: 6:9, 10:3]"
        );
        assert_eq!((rc, fc), (1, 1));

        let (e, rc, fc) = format_result("incomingCalls", &json!([]), &cwd());
        assert_eq!(e, NO_INCOMING_CALLS);
        assert_eq!((rc, fc), (0, 0));
    }

    #[test]
    fn outgoing_calls_with_sites_and_empty() {
        let calls = json!([{
            "to": {
                "name": "callee",
                "kind": 6,
                "uri": "file:///home/user/project/src/b.rs",
                "range": { "start": { "line": 0, "character": 0 } },
            },
            "fromRanges": [{ "start": { "line": 1, "character": 0 } }],
        }]);
        let (s, rc, fc) = format_result("outgoingCalls", &calls, &cwd());
        assert_eq!(
            s,
            "Found 1 outgoing call:\n\nsrc/b.rs:\n  callee (Method) - Line 1 [called from: 2:1]"
        );
        assert_eq!((rc, fc), (1, 1));

        let (e, rc, fc) = format_result("outgoingCalls", &json!([]), &cwd());
        assert_eq!(e, NO_OUTGOING_CALLS);
        assert_eq!((rc, fc), (0, 0));
    }

    #[test]
    fn call_hierarchy_item_unknown_location_when_uri_missing() {
        let item = json!({ "name": "ghost", "kind": 12 });
        assert_eq!(
            format_result("prepareCallHierarchy", &json!([item]), &cwd()).0,
            "Call hierarchy item: ghost (Function) - <unknown location>"
        );
    }

    #[test]
    fn plural_matches_ts_string_utils() {
        assert_eq!(plural(1, "symbol"), "symbol");
        assert_eq!(plural(0, "symbol"), "symbols");
        assert_eq!(plural(3, "call"), "calls");
    }

    #[test]
    fn lsp_unknown_operation_template() {
        // `completion` is no longer a tool operation (TS LSPTool has no
        // completion op) — it is now rejected as unknown.
        let op = "completion";
        let s = format!(
            "LSPTool: unknown operation {op:?}; allowed: goToDefinition, findReferences, hover, documentSymbol, workspaceSymbol, goToImplementation, prepareCallHierarchy, incomingCalls, outgoingCalls"
        );
        assert_eq!(
            s,
            "LSPTool: unknown operation \"completion\"; allowed: goToDefinition, findReferences, hover, documentSymbol, workspaceSymbol, goToImplementation, prepareCallHierarchy, incomingCalls, outgoingCalls"
        );
    }

    // ── P2-08: relative-path expansion follows the live cwd ──────────────────

    #[test]
    fn expand_path_in_resolves_relative_against_the_given_cwd() {
        assert_eq!(
            expand_path_in(" missing/../src/./file.rs ", Path::new("/work")),
            PathBuf::from("/work/src/file.rs")
        );
        // A relative path resolves against the supplied cwd (the live getCwd()),
        // not the process cwd.
        assert_eq!(
            expand_path_in("rel/f.rs", Path::new("/live/cwd")),
            PathBuf::from("/live/cwd/rel/f.rs")
        );
        // The empty path yields the cwd itself.
        assert_eq!(
            expand_path_in("", Path::new("/live/cwd")),
            PathBuf::from("/live/cwd")
        );
        // Absolute + `~` forms ignore the cwd (unchanged by the parametrization).
        assert_eq!(
            expand_path_in("/abs/x.rs", Path::new("/live/cwd")),
            PathBuf::from("/abs/x.rs")
        );
        assert_eq!(expand_path_in("~", Path::new("/live/cwd")), home_dir());
    }

    #[test]
    fn injected_live_cwd_cell_drives_get_path() {
        // A tool built `with_live_cwd(cell)` expands a relative `filePath` against
        // the cell — so a Bash `cd` moves the LSP tool's relative-path root, 1:1
        // with claude-code's live `Ct()`.
        let ctx = tool_api::test_support::ctx_for_file_tools(
            tool_api::test_support::make_dummy_fs(),
            std::sync::Arc::new(AnalyticsBus::new()),
            vec![PathBuf::from("/workspace")],
        );
        let cell = std::sync::Arc::new(std::sync::Mutex::new(PathBuf::from("/live/cwd")));
        let tool = LSPTool::new(ctx).with_live_cwd(cell);
        assert_eq!(
            tool.get_path(&generated_input(
                &serde_json::json!({ "filePath": "rel/x.rs" })
            )),
            Some(PathBuf::from("/live/cwd/rel/x.rs"))
        );
        assert_eq!(
            tool.get_path(&generated_input(
                &serde_json::json!({ "file_path": "legacy/x.rs" })
            )),
            Some(PathBuf::from("/live/cwd/legacy/x.rs"))
        );
    }

    #[tokio::test]
    async fn validate_input_accepts_schema_file_path_field() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("src.rs");
        std::fs::write(&file, "fn main() {}\n").unwrap();

        let ctx = tool_api::test_support::ctx_for_file_tools(
            tool_api::test_support::make_dummy_fs(),
            std::sync::Arc::new(AnalyticsBus::new()),
            vec![dir.path().to_path_buf()],
        );
        let tool = LSPTool::new(ctx);
        let use_ctx = tool_api::test_support::fresh_ctx();
        assert!(tool
            .validate_input(
                &generated_input(&serde_json::json!({ "filePath": file.to_string_lossy() })),
                &use_ctx
            )
            .await
            .is_ok());
        assert!(tool
            .validate_input(
                &generated_input(&serde_json::json!({ "file_path": file.to_string_lossy() })),
                &use_ctx
            )
            .await
            .is_ok());
    }
}
