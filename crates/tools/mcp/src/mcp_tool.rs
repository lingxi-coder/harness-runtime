//! MCP builtin tools — generic dispatcher (`MCPTool`), auth inspector
//! (`McpAuthTool`), resources listing (`ListMcpResourcesTool`), and
//! resource read (`ReadMcpResourceTool`).
//!
//! All four wrap `mcp::McpClient` (M2-02b) via an
//! `Arc<McpRegistry>` injected through [`tool_api::BuiltinToolContext`].
//!
//! Wire identifiers locked in spec §7 lines 685-700 and reproduced
//! byte-for-byte in `parity/fixtures/mcp_lsp_tools.json`.
//!
//! no-truncation: MCPTool forwards the upstream server response verbatim
//! (the server itself is the trust boundary); McpAuthTool returns
//! `{ authenticated: bool }`; ListMcpResourcesTool returns a bounded
//! resource list; ReadMcpResourceTool exposes server-controlled payloads.
//! Variable-length user content (e.g. tool dispatch results from MCP) is
//! bounded upstream by mcp::McpClient response handling.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Instant;

use async_trait::async_trait;
use lingxi_core::host::{McpPermissionCeiling, McpTransportSpec};
use lingxi_core::types::utf16_json::{JsonValueView, Utf16JsonProjection as UJP};
use mcp::registry::{McpRegistry, McpToolOutputSchemaParserHandle};
use mcp::McpClientError;
use once_cell::sync::Lazy;
use permission::result::PermissionMetadata;
use permission::{McpToolMaxPermission, PermissionDecisionReason, PermissionResult};
use serde_json::{json, Value};
use telemetry::pii::Verified;
use telemetry::sink::{AnalyticsValue, LogEventMetadata};
use telemetry::tengu::mcp::{self as tengu_mcp, LargeResultHandledPayload};
use telemetry::tengu::tool::{
    LIST_MCP_RESOURCES_COMPLETED, LIST_MCP_RESOURCES_FAILED, LIST_MCP_RESOURCES_STARTED,
    MCP_AUTH_COMPLETED, MCP_AUTH_FAILED, MCP_AUTH_STARTED, MCP_COMPLETED, MCP_FAILED, MCP_STARTED,
    MCP_TOOL_AUTO_BACKGROUNDED, READ_MCP_RESOURCE_COMPLETED, READ_MCP_RESOURCE_FAILED,
    READ_MCP_RESOURCE_STARTED,
};
use telemetry::AnalyticsBus;

use tool_api::context::ToolUseContext;
use tool_api::progress::{ToolProgress, ToolProgressSender};
use tool_api::tool_trait::{
    DescriptionOptions, InterruptBehavior, PromptOptions, Tool, ToolCallResult, ToolError,
    ToolInputRepairMetadata, ToolInputRepairSchema, ToolInputSchemaProvenance, ToolStaticContext,
};

// -- Wire identifier locks (spec §7 lines 685-700) ---------------------------

/// Tool name for the generic MCP dispatcher.
pub const MCP_TOOL_NAME: &str = "MCP";

/// Tool name for `McpAuthTool`.
pub const MCP_AUTH_TOOL_NAME: &str = "McpAuth";

/// Tool name for `ListMcpResourcesTool`. Wire name carries the `Tool` suffix
/// (claude-code `ListMcpResourcesTool/prompt.ts:1`
/// `LIST_MCP_RESOURCES_TOOL_NAME = 'ListMcpResourcesTool'`).
pub const LIST_MCP_RESOURCES_TOOL_NAME: &str = "ListMcpResourcesTool";

/// Tool name for `ReadMcpResourceTool`. Wire name carries the `Tool` suffix
/// (claude-code `ReadMcpResourceTool.ts:60` `name: 'ReadMcpResourceTool'`).
pub const READ_MCP_RESOURCE_TOOL_NAME: &str = "ReadMcpResourceTool";

/// Full-name prefix (`mcp__`) — M2-02b lock.
pub const MCP_TOOL_FULL_NAME_PREFIX: &str = "mcp__";

/// Separator between `server` and `tool` segments in the full name.
pub const MCP_TOOL_FULL_NAME_SEPARATOR: &str = "__";

// -- Helpers -----------------------------------------------------------------

/// Split a `mcp__<server>__<tool>` full-name into `(server, tool)`.
///
/// Splits on the FIRST `__` AFTER the `mcp__` prefix, so tool names may
/// themselves contain `__` substrings (e.g. `mcp__fs__read_file`).
pub(crate) fn parse_full_name(full_name: &str) -> Result<(&str, &str), ToolError> {
    let rest = full_name
        .strip_prefix(MCP_TOOL_FULL_NAME_PREFIX)
        .ok_or_else(|| {
            ToolError::InvalidInput(
                format!(
                    "MCPTool: full_name {full_name:?} does not match mcp__<server>__<tool> pattern"
                )
                .into(),
            )
        })?;
    let idx = rest.find(MCP_TOOL_FULL_NAME_SEPARATOR).ok_or_else(|| {
        ToolError::InvalidInput(
            format!(
                "MCPTool: full_name {full_name:?} does not match mcp__<server>__<tool> pattern"
            )
            .into(),
        )
    })?;
    let server = &rest[..idx];
    let tool = &rest[idx + MCP_TOOL_FULL_NAME_SEPARATOR.len()..];
    if server.is_empty() {
        return Err(ToolError::InvalidInput(
            format!("MCPTool: full_name {full_name:?} has empty server segment").into(),
        ));
    }
    if tool.is_empty() {
        return Err(ToolError::InvalidInput(
            format!("MCPTool: full_name {full_name:?} has empty tool segment").into(),
        ));
    }
    Ok((server, tool))
}

/// Claude Code 2.1.246 accepts non-object MCP arguments when the server's
/// input schema is the literal empty schema `{}`. Model providers can surface
/// those arguments as a JSON-encoded string; decode that one transport artifact
/// before forwarding the value to the MCP server. A non-empty schema retains
/// the provider value verbatim, and malformed JSON remains a string.
fn normalize_empty_schema_arguments(schema: Option<&UJP>, input: UJP) -> UJP {
    let has_empty_schema = schema.is_some_and(|schema| {
        schema
            .object_entries()
            .is_some_and(|entries| entries.is_empty())
    });
    if !has_empty_schema {
        return input;
    }

    match input.string_units("") {
        Some(units) => UJP::parse_utf16_json(&units).unwrap_or(input),
        None => input,
    }
}

/// Assemble the optional `mcp_meta` passthrough for a surfaced tool result.
///
/// Mirrors claude-code (`services/mcp/client.ts:1897-1909`): the surfaced
/// result carries a `mcpMeta` object ONLY when the server returned at least
/// one of `_meta` / `structuredContent`, and that object contains ONLY the
/// keys that were present (no empty-object, no `null` placeholders). The JSON
/// values are forwarded byte-for-byte with no transformation.
fn build_mcp_meta(
    meta: Option<lingxi_core::types::utf16_json::Utf16JsonProjection>,
    structured_content: Option<lingxi_core::types::utf16_json::Utf16JsonProjection>,
) -> Option<lingxi_core::types::utf16_json::Utf16JsonProjection> {
    if meta.is_none() && structured_content.is_none() {
        return None;
    }
    let mut fields = Vec::with_capacity(2);
    if let Some(m) = meta {
        fields.push(("_meta".to_string(), m));
    }
    if let Some(sc) = structured_content {
        fields.push(("structuredContent".to_string(), sc));
    }
    Some(
        lingxi_core::types::utf16_json::Utf16JsonProjection::object(fields)
            .expect("fixed MCP metadata keys are unique"),
    )
}

#[derive(Debug, PartialEq, Eq)]
struct MissingRequiredInputPreflight {
    missing_keys: Vec<Vec<u16>>,
    required_count: u64,
    missing_count: u64,
    present_key_count: u64,
    max_string_value_len: u64,
    has_pseudo_tag_debris: bool,
}

fn inspect_missing_required_input(
    input: &UJP,
    schema: Option<&UJP>,
) -> Option<MissingRequiredInputPreflight> {
    let input_entries = input.object_entries()?;
    let schema = schema?;
    let required = schema.at_pointer("/required")?;
    let required_length = required.array_len()?;
    let required_keys: Vec<Vec<u16>> = (0..required_length)
        .filter_map(|index| required.get_index(index)?.code_units().map(<[u16]>::to_vec))
        .collect();
    if required_keys.is_empty() {
        return None;
    }

    let missing_keys: Vec<Vec<u16>> = required_keys
        .iter()
        .filter(|key| {
            !input_entries
                .iter()
                .any(|entry| entry.code_units == key.as_slice())
        })
        .cloned()
        .collect();
    if missing_keys.is_empty() {
        return None;
    }

    let mut suspicious_names: Vec<Vec<u16>> = schema
        .at_pointer("/properties")
        .and_then(|properties| properties.object_entries())
        .into_iter()
        .flatten()
        .map(|entry| entry.code_units.to_vec())
        .chain(required_keys.iter().cloned())
        .filter(|key| key.len() >= 4)
        .map(|key| {
            let mut lower = b"</"
                .iter()
                .map(|unit| u16::from(*unit))
                .collect::<Vec<_>>();
            lower.extend(key.into_iter().map(|unit| {
                if (b'A' as u16..=b'Z' as u16).contains(&unit) {
                    unit + (b'a' - b'A') as u16
                } else {
                    unit
                }
            }));
            lower.push(b'>' as u16);
            lower
        })
        .collect();
    suspicious_names.sort();
    suspicious_names.dedup();

    let mut max_string_value_len = 0_u64;
    let mut has_pseudo_tag_debris = false;
    for entry in &input_entries {
        let Some(text_units) = entry.value.code_units() else {
            continue;
        };
        max_string_value_len = max_string_value_len.max(text_units.len() as u64);
        if has_pseudo_tag_debris {
            continue;
        }
        let lower_units = text_units
            .iter()
            .map(|unit| {
                if (b'A' as u16..=b'Z' as u16).contains(unit) {
                    unit + (b'a' - b'A') as u16
                } else {
                    *unit
                }
            })
            .collect::<Vec<_>>();
        let contains_units = |needle: &[u16]| {
            needle.len() <= lower_units.len()
                && lower_units
                    .windows(needle.len())
                    .any(|window| window == needle)
        };
        let fixed_tags = ["</parameter>", "<parameter name=", "</invoke>"];
        if fixed_tags.iter().any(|tag| {
            let needle = tag.encode_utf16().collect::<Vec<_>>();
            contains_units(&needle)
        }) || suspicious_names.iter().any(|needle| contains_units(needle))
        {
            has_pseudo_tag_debris = true;
        }
    }

    Some(MissingRequiredInputPreflight {
        required_count: required_keys.len() as u64,
        missing_count: missing_keys.len() as u64,
        present_key_count: input_entries.len() as u64,
        max_string_value_len,
        has_pseudo_tag_debris,
        missing_keys,
    })
}

/// Native 2.1.290 `Urn` returns the organization ceiling as an `other` reason
/// with this exact user-facing message (`Rrn` + `zl(name, reason)`).
fn native_organization_ask_result(result: PermissionResult) -> PermissionResult {
    let mut result = match result {
        // Organization provenance is its own authority. Do not rely on the
        // combined local ceiling also having been installed by a builder.
        PermissionResult::Allow { metadata, .. } => PermissionResult::Ask {
            reason: PermissionDecisionReason::Other {
                reason: "Your organization requires approval for this tool".into(),
            },
            prompt: permission::result::PermissionPrompt {
                title: "Permission required".into(),
                message: "Your organization requires approval for this tool".into(),
                options: vec!["Allow once".into(), "Deny".into()],
            },
            pending_classifier_check: None,
            metadata,
        },
        other => other,
    };
    if let PermissionResult::Ask { reason, prompt, .. } = &mut result {
        let message = "Your organization requires approval for this tool".to_string();
        *reason = PermissionDecisionReason::Other {
            reason: message.clone().into(),
        };
        prompt.message = message.into();
    }
    result
}

/// Build the model-facing `mcp_progress` / `progress` event payload for one
/// forwarded MCP `notifications/progress` (MCP.4). Mirrors
/// `services/mcp/client.ts:3104-3112`:
/// `{ type:'mcp_progress', status:'progress', serverName, toolName, progress,
/// total?, progressMessage? }` — the optional `total` / `progressMessage` keys
/// are omitted when the server left them absent.
fn mcp_progress_event_data(
    server: &str,
    tool: &str,
    ev: &mcp::client::McpProgressEvent,
) -> lingxi_core::types::utf16_json::Utf16JsonProjection {
    let number_projection = |number: f64| {
        let encoded = serde_json::to_string(&number).expect("finite JSON number encoding");
        lingxi_core::types::utf16_json::Utf16JsonProjection::parse(&encoded)
            .expect("serde_json emits valid JSON numbers")
    };
    let mut fields = vec![
        ("type".to_string(), "mcp_progress".into()),
        ("status".to_string(), "progress".into()),
        ("serverName".to_string(), server.into()),
        ("toolName".to_string(), tool.into()),
        ("progress".to_string(), number_projection(ev.progress)),
    ];
    if let Some(total) = ev.total {
        fields.push(("total".to_string(), number_projection(total)));
    }
    if let Some(message) = &ev.message {
        fields.push(("progressMessage".to_string(), message.clone()));
    }
    lingxi_core::types::utf16_json::Utf16JsonProjection::object(fields)
        .expect("fixed MCP progress keys are unique")
}

/// Convert a JSON value using the JavaScript String(value) behavior used by
/// Native's MCP error fallback. Arrays use comma-join semantics, and ordinary
/// objects become [object Object]. A JSON-owned non-callable toString shadows
/// the inherited method and makes coercion fail; Native's outer tool error
/// formatter then surfaces No default value.
fn javascript_string_units(value: JsonValueView<'_>) -> Result<Vec<u16>, ()> {
    if let Some(units) = value.code_units() {
        return Ok(units.to_vec());
    }
    if let Some(number) = value.as_number() {
        let display = if number.is_nan() {
            "NaN".to_owned()
        } else if number == f64::INFINITY {
            "Infinity".to_owned()
        } else if number == f64::NEG_INFINITY {
            "-Infinity".to_owned()
        } else if number == 0.0 {
            "0".to_owned()
        } else {
            ryu_js::Buffer::new().format_finite(number).to_owned()
        };
        return Ok(display.encode_utf16().collect());
    }
    if let Some(boolean) = value.as_bool() {
        return Ok(if boolean { "true" } else { "false" }
            .encode_utf16()
            .collect());
    }
    if value.is_null() {
        return Ok("null".encode_utf16().collect());
    }
    if let Some(length) = value.array_len() {
        let mut units = Vec::new();
        for index in 0..length {
            if index > 0 {
                units.push(b',' as u16);
            }
            let Some(item) = value.get_index(index) else {
                continue;
            };
            if !item.is_null() {
                units.extend(javascript_string_units(item)?);
            }
        }
        return Ok(units);
    }
    if value.object_entries().is_some() {
        if value.get_property("toString").is_some() {
            return Err(());
        }
        return Ok("[object Object]".encode_utf16().collect());
    }
    Ok("undefined".encode_utf16().collect())
}

fn javascript_string_projection(value: &UJP) -> Result<UJP, ()> {
    let units = value
        .at_pointer("")
        .map(javascript_string_units)
        .transpose()?
        .unwrap_or_else(|| "undefined".encode_utf16().collect());
    Ok(source_text_units(units))
}

fn javascript_truthy(value: JsonValueView<'_>) -> bool {
    if let Some(units) = value.code_units() {
        return !units.is_empty();
    }
    if let Some(number) = value.as_number() {
        return number != 0.0 && !number.is_nan();
    }
    if let Some(boolean) = value.as_bool() {
        return boolean;
    }
    !value.is_null()
}

fn javascript_template_property(value: JsonValueView<'_>, property: &str) -> Result<Vec<u16>, ()> {
    match value.get_property(property) {
        Some(value) => javascript_string_units(value),
        None => Ok("undefined".encode_utf16().collect()),
    }
}

fn resource_link_error_line(block: JsonValueView<'_>) -> Result<Vec<u16>, ()> {
    let mut units = "[Resource link: ".encode_utf16().collect::<Vec<_>>();
    units.extend(javascript_template_property(block, "name")?);
    units.extend("] ".encode_utf16());
    units.extend(javascript_template_property(block, "uri")?);
    if let Some(description) = block.get_property("description") {
        if javascript_truthy(description) {
            units.extend(" (".encode_utf16());
            units.extend(javascript_string_units(description)?);
            units.push(b')' as u16);
        }
    }
    Ok(units)
}

/// Mirror Native's MCP error-result projection: nonempty content arrays flatten
/// text values and resource links in source order, joining them with LF. The
/// protocol schema removes unknown resource_link members before this logic, so
/// that shape wins even when raw input carried an extra text property. Only
/// empty or non-array content consults top-level error through JavaScript
/// String; a nonempty array with no recognized blocks stays Unknown error.
pub fn native_mcp_error_detail(content: &UJP, error: Option<&UJP>) -> UJP {
    if let Some(length) = content.array_len("").filter(|length| *length > 0) {
        let mut lines = Vec::<Vec<u16>>::new();
        for index in 0..length {
            let pointer = format!("/{index}");
            let Some(block) = content.at_pointer(&pointer) else {
                continue;
            };
            if block.object_entries().is_none() {
                continue;
            }
            // Native's decoded content-block schema strips unknown properties
            // before error flattening tests for text. In particular, a
            // resource_link or image with an extra raw text key keeps its type.
            match block.get_property("type").and_then(|value| value.as_str()) {
                Some("resource_link") => match resource_link_error_line(block) {
                    Ok(line) => lines.push(line),
                    Err(()) => {
                        return source_text_units("No default value".encode_utf16().collect())
                    }
                },
                Some("text") => {
                    if let Some(text) = block.get_property("text") {
                        match javascript_string_units(text) {
                            Ok(line) => lines.push(line),
                            Err(()) => {
                                return source_text_units(
                                    "No default value".encode_utf16().collect(),
                                )
                            }
                        }
                    }
                }
                _ => {}
            }
        }
        if lines.is_empty() {
            return source_text_units("Unknown error".encode_utf16().collect());
        }
        let mut units = Vec::new();
        for (index, line) in lines.into_iter().enumerate() {
            if index > 0 {
                units.push(b'\n' as u16);
            }
            units.extend(line);
        }
        return source_text_units(units);
    }
    match error {
        Some(error) => javascript_string_projection(error)
            .unwrap_or_else(|()| source_text_units("No default value".encode_utf16().collect())),
        None => source_text_units("Unknown error".encode_utf16().collect()),
    }
}

/// Render an MCP result `content` value to a model-facing string IFF it is a
/// non-empty array of TEXT blocks only (`[{type:"text", text:…}, …]`), joining
/// the text by newline. Returns `None` for a bare-string `content` (already
/// model-faithful via the `content` key) or an array containing any non-text
/// block (image / resource — carrying those faithfully needs the block-array
/// protocol change). A single text block (the common MCP result) renders to
/// exactly its text, matching claude-code's single-block tool_result content.
fn mcp_all_text_content_to_string(
    content: &lingxi_core::types::utf16_json::Utf16JsonProjection,
) -> Option<lingxi_core::types::utf16_json::Utf16JsonProjection> {
    let length = content.array_len("")?;
    if length == 0 {
        return None;
    }
    let mut units = Vec::new();
    for index in 0..length {
        let index = u32::try_from(index).ok()?;
        let base = format!("/{index}");
        if content.string_at(&format!("{base}/type")) != Some("text") {
            return None;
        }
        let text = content.subprojection(&format!("{base}/text")).ok()?;
        units.extend(text.string_units("")?);
        if index as usize + 1 < length {
            units.push(b'\n' as u16);
        }
    }
    let display = String::from_utf16_lossy(&units);
    lingxi_core::types::utf16_json::Utf16JsonProjection::root_string(display, units).ok()
}

/// Inspect an [`McpTransportSpec`] and return `(transport_kind, auth_kind)`.
///
/// `transport_kind`: lowercase discriminator (`"stdio"`, `"sse"`, etc.).
/// `auth_kind`: `"oauth"` / `"headers_helper"` / `"static_headers"` / `"none"`.
pub(crate) fn auth_kind_from_spec(spec: &McpTransportSpec) -> (&'static str, &'static str) {
    match spec {
        McpTransportSpec::Stdio { .. } => ("stdio", "none"),
        McpTransportSpec::Sse { oauth: Some(_), .. } => ("sse", "oauth"),
        McpTransportSpec::Sse {
            headers_helper: Some(_),
            ..
        } => ("sse", "headers_helper"),
        McpTransportSpec::Sse { headers, .. } if !headers.is_empty() => ("sse", "static_headers"),
        McpTransportSpec::Sse { .. } => ("sse", "none"),
        McpTransportSpec::Http { oauth: Some(_), .. } => ("http", "oauth"),
        McpTransportSpec::Http {
            headers_helper: Some(_),
            ..
        } => ("http", "headers_helper"),
        McpTransportSpec::Http { headers, .. } if !headers.is_empty() => ("http", "static_headers"),
        McpTransportSpec::Http { .. } => ("http", "none"),
        McpTransportSpec::WebSocket {
            headers_helper: Some(_),
            ..
        } => ("websocket", "headers_helper"),
        McpTransportSpec::WebSocket { headers, .. } if !headers.is_empty() => {
            ("websocket", "static_headers")
        }
        McpTransportSpec::WebSocket { .. } => ("websocket", "none"),
        McpTransportSpec::InProcess { .. } => ("inProcess", "none"),
        McpTransportSpec::SseIde { .. } => ("sseIde", "none"),
        McpTransportSpec::WsIde { .. } => ("wsIde", "none"),
        McpTransportSpec::SdkControl { .. } => ("sdkControl", "none"),
    }
}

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

/// JavaScript `String.prototype.length`: count UTF-16 code units, not UTF-8
/// bytes or Unicode scalar values.
fn js_string_len(s: &str) -> u64 {
    u64::try_from(s.encode_utf16().count()).unwrap_or(u64::MAX)
}

fn source_string_at(input: &UJP, pointer: &str) -> Option<String> {
    String::from_utf16(&input.string_units(pointer)?).ok()
}

fn source_null() -> UJP {
    UJP::parse("null").expect("null is valid JSON")
}

fn source_bool(value: bool) -> UJP {
    UJP::parse(if value { "true" } else { "false" }).expect("boolean literal is valid JSON")
}

fn source_object(fields: Vec<(String, UJP)>) -> UJP {
    UJP::object(fields).expect("MCP source object keys are unique")
}

fn source_array(values: Vec<UJP>) -> UJP {
    UJP::array(values).expect("MCP source array is valid")
}

fn source_text_units(units: Vec<u16>) -> UJP {
    let display = String::from_utf16_lossy(&units);
    UJP::root_string(display, units).expect("a UTF-16 sequence is a valid source string")
}

fn stringify_source_value(value: &UJP) -> UJP {
    let serialized = value
        .to_json_string()
        .expect("MCP source projection serializes to JSON");
    UJP::from(serialized)
}

fn serialized_source_projection<T: serde::Serialize>(value: &T) -> UJP {
    let raw = serde_json::to_string(value).expect("MCP DTO serializes as JSON");
    UJP::parse(&raw).expect("MCP DTO serializer emits valid JSON")
}

async fn emit(bus: &Arc<AnalyticsBus>, event: &'static str, fields: &[(&str, AnalyticsValue)]) {
    let mut md: LogEventMetadata = HashMap::new();
    for (k, v) in fields {
        md.insert((*k).into(), v.clone());
    }
    bus.log_event(event, md).await;
}

async fn emit_mcp_input_missing_required(
    bus: &Arc<AnalyticsBus>,
    tool_use_id: Option<&str>,
    message_id: &lingxi_core::types::MessageId,
    tool_input_size_bytes: u64,
    preflight: &MissingRequiredInputPreflight,
) {
    let mut md: LogEventMetadata = HashMap::new();
    // Oracle `Un(e.name)` intentionally collapses every `mcp__*` tool name to
    // the low-cardinality literal `mcp_tool`. Raw server/tool names are not
    // fields on this event.
    md.insert("toolName".into(), verified_str("mcp_tool"));
    md.insert("isMcp".into(), AnalyticsValue::Bool(true));
    md.insert(
        "toolInputSizeBytes".into(),
        verified_int(tool_input_size_bytes),
    );
    md.insert(
        "requiredCount".into(),
        verified_int(preflight.required_count),
    );
    md.insert("missingCount".into(), verified_int(preflight.missing_count));
    md.insert(
        "presentKeyCount".into(),
        verified_int(preflight.present_key_count),
    );
    md.insert(
        "maxStringValueLen".into(),
        verified_int(preflight.max_string_value_len),
    );
    md.insert(
        "hasPseudoTagDebris".into(),
        AnalyticsValue::Bool(preflight.has_pseudo_tag_debris),
    );
    if let Some(tool_use_id) = tool_use_id {
        md.insert("toolUseID".into(), verified_str(tool_use_id));
    }
    md.insert(
        "messageID".into(),
        verified_str(&message_id.as_uuid().to_string()),
    );
    bus.log_event(tengu_mcp::INPUT_MISSING_REQUIRED, md).await;
}

async fn emit_mcp_large_result_handled(
    bus: &Arc<AnalyticsBus>,
    handled: LargeResultHandledPayload,
) {
    let mut md: LogEventMetadata = HashMap::new();
    md.insert(
        "outcome".into(),
        AnalyticsValue::String(handled.outcome.as_str().to_string()),
    );
    md.insert(
        "reason".into(),
        AnalyticsValue::String(handled.reason.as_str().to_string()),
    );
    md.insert(
        "sizeEstimateTokens".into(),
        verified_int(handled.size_estimate_tokens),
    );
    if let Some(persisted_size_chars) = handled.persisted_size_chars {
        md.insert(
            "persistedSizeChars".into(),
            verified_int(persisted_size_chars),
        );
    }
    if let Some(result_type) = handled.result_type.as_ref() {
        md.insert(
            "resultType".into(),
            AnalyticsValue::String(result_type.as_str().to_string()),
        );
    }
    if let Some(block_count) = handled.block_count {
        md.insert("blockCount".into(), verified_int(u64::from(block_count)));
    }
    if let Some(persisted_as) = handled.persisted_as.as_ref() {
        md.insert(
            "persistedAs".into(),
            AnalyticsValue::String(persisted_as.as_str().to_string()),
        );
    }
    bus.log_event(tengu_mcp::LARGE_RESULT_HANDLED, md).await;
}

// `tengu_feature_ok` / `tengu_feature_sad` / `tengu_feature_bad` — the generic
// feature success / soft-error / hard-error counters the binary's `ve`/`Ue`/`me`
// telemetry helpers emit:
//   `ve(e)   = M("tengu_feature_ok",  {feature_name: e})`
//   `Ue(e,t) = M("tengu_feature_sad", {feature_name: e, error_code: t})`
//   `me(e,t) = M("tengu_feature_bad", {feature_name: e, error_code: t})`
const TENGU_FEATURE_OK: &str = "tengu_feature_ok";
const TENGU_FEATURE_SAD: &str = "tengu_feature_sad";
const TENGU_FEATURE_BAD: &str = "tengu_feature_bad";

/// `feature_name` value for the auto-background outcome counter — the bare
/// `"mcp_auto_background"` string the binary's settle callback `E` passes to
/// `ve`/`Ue`/`me`. Distinct from BOTH the `tengu_mcp_auto_background` feature
/// flag (`getMcpAutoBackgroundMs`) AND the `tengu_mcp_tool_auto_backgrounded`
/// background-TIME event already emitted at `M("tengu_mcp_tool_auto_backgrounded",{})`.
const MCP_AUTO_BACKGROUND_FEATURE: &str = "mcp_auto_background";

/// Terminal outcome of an auto-backgrounded MCP call, mirroring the discriminant
/// the binary's settle callback `E` feeds into `ve`/`Ue`/`me`
/// (`p.then(completed, err => E("failed", …, BZu(err) ? "tool_error" : "call_failed"))`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum AutoBackgroundOutcome {
    /// The detached call resolved — `ve("mcp_auto_background")`.
    Completed,
    /// The call produced a recognized MCP failure (an `isError` tool result, a
    /// timeout, or an rpc/protocol error — every `process_mcp_call_result` `Err`
    /// falls in `BZu`'s tool-error set) — `Ue("mcp_auto_background","tool_error")`.
    ToolError,
    /// The call failed unexpectedly (the settle-waiter's spawned task panicked —
    /// `BZu` false fallback) — `me("mcp_auto_background","call_failed")`.
    CallFailed,
}

/// Emit the `mcp_auto_background` outcome counter for a settled auto-backgrounded
/// call — the binary's `E` callback firing `ve`/`Ue`/`me` (gated on the terminal
/// transition actually happening; see [`settle_mcp_task`]'s `Ok(true)`).
async fn emit_auto_background_outcome(bus: &Arc<AnalyticsBus>, outcome: AutoBackgroundOutcome) {
    let feature = verified_str(MCP_AUTO_BACKGROUND_FEATURE);
    match outcome {
        AutoBackgroundOutcome::Completed => {
            emit(bus, TENGU_FEATURE_OK, &[("feature_name", feature)]).await;
        }
        AutoBackgroundOutcome::ToolError => {
            emit(
                bus,
                TENGU_FEATURE_SAD,
                &[
                    ("feature_name", feature),
                    ("error_code", verified_str("tool_error")),
                ],
            )
            .await;
        }
        AutoBackgroundOutcome::CallFailed => {
            emit(
                bus,
                TENGU_FEATURE_BAD,
                &[
                    ("feature_name", feature),
                    ("error_code", verified_str("call_failed")),
                ],
            )
            .await;
        }
    }
}

/// Produce the `(now_millis, rand_tag)` seed for one persisted blob, mirroring
/// the TS `Date.now()` + `Math.random().toString(36).slice(2, 8)` pair that
/// `persistBlobToTextBlock` feeds into its persistId template
/// (`client.ts:2604`). The random tag uses UUIDv4 entropy already provided by
/// `core`, then takes six base36 digits to preserve the observed filename
/// shape. The random bytes are not intended to match Native; the tag only
/// distinguishes blobs that share a MIME-derived extension.
fn persist_id_seed() -> (u128, String) {
    const ALPHABET: &[u8; 36] = b"0123456789abcdefghijklmnopqrstuvwxyz";
    let now_millis = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    let mut seed = lingxi_core::types::MessageId::new().as_uuid().as_u128();
    let mut tag = String::with_capacity(6);
    for _ in 0..6 {
        tag.push(ALPHABET[(seed % 36) as usize] as char);
        seed /= 36;
    }
    (now_millis, tag)
}

// -- Permission shape (shared by all four MCP tools) -------------------------

pub(crate) fn allow_mcp(reason: &str) -> PermissionResult {
    PermissionResult::Allow {
        reason: PermissionDecisionReason::Other {
            reason: reason.into(),
        },
        updated_input: None,
        update_destination: None,
        metadata: PermissionMetadata::default(),
    }
}

pub(crate) fn deny_mcp(reason: &str) -> PermissionResult {
    PermissionResult::Deny {
        reason: PermissionDecisionReason::Other {
            reason: reason.into(),
        },
        explanation: Some(reason.into()),
        metadata: PermissionMetadata::default(),
    }
}

// -- Tool structs ------------------------------------------------------------

/// MCP tool — forwards to `McpClient::call_tool`.
///
/// Two shapes share this one struct:
/// - **Generic dispatcher** (the legacy [`MCPTool::new`] constructor): its
///   wire `name()` is the constant [`MCP_TOOL_NAME`] (`"MCP"`) and its
///   `input_schema()` is the generic `{full_name, arguments}` envelope; the
///   model addresses an MCP tool by passing `full_name` in the payload.
/// - **Per-tool wire entry** (the [`MCPTool::new_for_tool`] constructor,
///   Batch 3): one instance per discovered server tool. Its `name()` is the
///   real `mcp__<server>__<tool>` FQN, its `input_schema()` is the server's
///   own `inputSchema`, and its `description()`/`prompt()` is the server's
///   (truncated) description. The model addresses it BY NAME and supplies the
///   raw tool arguments as the tool-use `input` directly — there is no
///   `{full_name, arguments}` envelope. Mirrors claude-code's
///   `fetchToolsForClient` building one `Tool` per server tool with
///   `name = fullyQualifiedName`, `inputJSONSchema = tool.inputSchema`
///   (`services/mcp/client.ts:1766-1990`, description truncation `:1786-1794`).
pub struct MCPTool {
    pub(crate) ctx: tool_api::BuiltinToolContext,
    /// `Some(fqn)` for a per-tool wire entry; `None` for the generic
    /// dispatcher (whose `name()` is [`MCP_TOOL_NAME`]).
    full_name: Option<String>,
    /// The server's own `inputSchema` for a per-tool wire entry; `None`
    /// falls back to the generic `{full_name, arguments}` schema.
    bound_schema: Option<UJP>,
    /// The server's (truncated) description for a per-tool wire entry; `None`
    /// falls back to the generic dispatcher blurb.
    bound_desc: Option<UJP>,
    /// Optional per-tool structured output schema from the MCP wire definition.
    bound_output_schema: Option<UJP>,
    /// Parser bound to this tool's owning MCP connection and compiled schema plan.
    output_schema_parser: Option<Arc<McpToolOutputSchemaParserHandle>>,
    /// Optional server-provided search hint used by ToolSearch ranking.
    search_hint: Option<UJP>,
    /// `_meta.anthropic/alwaysLoad` / server-level `alwaysLoad` opt-out.
    always_load: bool,
    /// `_meta.anthropic/requiresUserInteraction` (§27b). `true` means this
    /// tool needs a fresh interaction on every call, so a persisted "always
    /// allow" grant must never be offered — see
    /// `Tool::requires_user_interaction` below.
    requires_user_interaction: bool,
    /// Tighten-only ceiling resolved from the MCP server/config policy. Kept
    /// separate from the wire DTO so discovery-cache entries remain unchanged.
    effective_max_permission: Option<McpToolMaxPermission>,
    /// Organization ceiling only. Native `mcpInfo.effectiveMaxPermission`
    /// excludes ordinary `permission_policy` rules; this separate provenance
    /// feeds the Mod `tool.check` `ceiling` field without changing enforcement.
    organization_max_permission: Option<McpToolMaxPermission>,
    /// SDK restrictions for an agent-owned connection. This policy lives on
    /// that child's tool instance, never in the shared session rule bucket.
    scoped_server_policy: Option<permission::PermissionPolicy>,
    /// §24b — explicit dispatch target for a per-SUBAGENT inline `mcpServers`
    /// entry. `None` (every existing construction site) preserves today's
    /// behaviour exactly: the server is derived from `full_name`'s parsed
    /// segment, which is also the `McpRegistry` table key. `Some(key)` means
    /// this instance was built over an agent-scoped connection registered
    /// under `key` ([`mcp::registry::McpRegistry::connect_agent_scoped`]) —
    /// dispatch (registry lookups) uses `key`, while `full_name` STAYS
    /// `mcp__<server>__<tool>` with the PLAIN server name, so the model sees
    /// the same tool name the oracle emits, `mcp__<server>__*` permission
    /// rules still match, and `oauth::server_key` (which hashes
    /// `config.name`) is untouched. Set only via
    /// [`Self::with_bound_server_key`] so every OTHER construction site's
    /// argument list is unaffected by this addition.
    bound_server_key: Option<String>,
    /// Optional server role propagated from MCP configuration metadata.
    mcp_role: Option<String>,
    /// Actual host config and discovered definition; never derived from aliases.
    capability_identity: Option<tool_api::McpToolIdentity>,
    /// Original host configuration provenance for native tool-hook inputs.
    server_provenance: Option<mcp::McpServerProvenance>,
    /// Native connector deny/ask names, derived only from the admitted config.
    deny_aliases: Vec<String>,
    session_tool_lease: std::sync::RwLock<Option<tool_api::SessionToolGrantLease>>,
}

/// Inspect a configured MCP server's auth/transport surface.
pub struct McpAuthTool {
    pub(crate) ctx: tool_api::BuiltinToolContext,
}

/// List resources advertised by an MCP server.
pub struct ListMcpResourcesTool {
    pub(crate) ctx: tool_api::BuiltinToolContext,
}

/// Read a single resource by URI from an MCP server.
pub struct ReadMcpResourceTool {
    pub(crate) ctx: tool_api::BuiltinToolContext,
}

struct McpDispatchOutputParser(mcp::client::McpOutputSchemaSnapshot);

#[async_trait]
impl lingxi_core::host::tool_invoker::ToolOutputParser for McpDispatchOutputParser {
    async fn parse_output(
        &self,
        output: &UJP,
    ) -> Result<UJP, lingxi_core::host::tool_invoker::ToolInvokerError> {
        self.0
            .parse_output(output)
            .await
            .map_err(|error| match error {
                McpClientError::OutputSchemaInvalid { detail, .. }
                | McpClientError::OutputSchemaCompileInvalid { detail, .. } => {
                    lingxi_core::host::tool_invoker::ToolInvokerError::Validation(detail)
                }
                other => lingxi_core::host::tool_invoker::ToolInvokerError::Internal(
                    other
                        .source_diagnostic()
                        .unwrap_or_else(|| other.to_string().into()),
                ),
            })
    }
}

impl MCPTool {
    /// Construct the generic MCP dispatcher over the supplied context.
    ///
    /// Its wire `name()` is [`MCP_TOOL_NAME`] and the model addresses an MCP
    /// tool by passing `full_name` in the `{full_name, arguments}` payload.
    #[must_use]
    pub fn new(ctx: tool_api::BuiltinToolContext) -> Self {
        Self {
            ctx,
            full_name: None,
            bound_schema: None,
            bound_desc: None,
            bound_output_schema: None,
            output_schema_parser: None,
            search_hint: None,
            always_load: true,
            requires_user_interaction: false,
            effective_max_permission: None,
            organization_max_permission: None,
            scoped_server_policy: None,
            bound_server_key: None,
            mcp_role: None,
            capability_identity: None,
            server_provenance: None,
            deny_aliases: Vec::new(),
            session_tool_lease: std::sync::RwLock::new(None),
        }
    }

    /// Construct a per-tool wire entry for ONE discovered server tool (Batch 3).
    ///
    /// `full_name` is the `mcp__<server>__<tool>` FQN (the wire `name()`),
    /// `input_schema` is the server's own `inputSchema` (the wire
    /// `input_schema()`), and `description` is the server's description
    /// (truncated to [`mcp::MAX_MCP_DESCRIPTION_LENGTH`] —
    /// `services/mcp/client.ts:1786-1794`). Invoking it dispatches the FQN +
    /// the raw `input` object to `McpClient::call_tool`. Mirrors claude-code's
    /// `fetchToolsForClient` per-tool `Tool` (`client.ts:1766-1990`).
    #[must_use]
    pub fn new_for_tool(
        ctx: tool_api::BuiltinToolContext,
        full_name: String,
        description: UJP,
        input_schema: UJP,
        output_schema: Option<UJP>,
        effective_max_permission: Option<McpPermissionCeiling>,
        search_hint: Option<UJP>,
        always_load: bool,
        requires_user_interaction: bool,
    ) -> Self {
        let output_schema_parser = ctx.mcp_registry.as_ref().and_then(|registry| {
            parse_full_name(&full_name)
                .ok()
                .map(|(server_key, _)| registry.output_schema_parser_handle(server_key, &full_name))
        });
        Self {
            ctx,
            full_name: Some(full_name),
            bound_schema: Some(input_schema),
            // `McpClient::list_tools` applies the Native UTF-16 description cap
            // before this typed tool boundary. Keep the exact source projection.
            bound_desc: Some(description),
            bound_output_schema: output_schema,
            output_schema_parser,
            search_hint,
            always_load,
            requires_user_interaction,
            effective_max_permission: effective_max_permission.map(max_permission_from_ceiling),
            organization_max_permission: None,
            scoped_server_policy: None,
            bound_server_key: None,
            mcp_role: None,
            capability_identity: None,
            server_provenance: None,
            deny_aliases: Vec::new(),
            session_tool_lease: std::sync::RwLock::new(None),
        }
    }

    /// Bind immutable host discovery provenance to this executable handle.
    #[must_use]
    pub fn with_capability_identity(mut self, identity: tool_api::McpToolIdentity) -> Self {
        if let Some(parser) = &self.output_schema_parser {
            self.output_schema_parser = Some(parser.for_raw_tool(&identity.raw_tool_name));
        }
        self.capability_identity = Some(identity);
        self
    }

    /// Bind the server's original configuration key/source before its tool
    /// names are normalized for the model or an agent-scoped registry slot.
    #[must_use]
    pub fn with_server_provenance(mut self, config: &mcp::McpServerConfig) -> Self {
        self.server_provenance = Some(mcp::McpServerProvenance::from_config(config));
        self.deny_aliases = config
            .sdk_connector_deny_key()
            .and_then(|key| {
                let full_name = self.full_name.as_deref()?;
                let prefix = format!("mcp__{}__", config.authored_name().normalized());
                let tool_part = full_name.strip_prefix(&prefix)?;
                let alias = format!("mcp__{key}__{tool_part}");
                (alias != full_name).then_some(alias)
            })
            .into_iter()
            .collect();
        self
    }

    fn dispatch_guard(
        &self,
    ) -> Result<Option<mcp::tool_identity::McpToolDispatchGuard>, ToolError> {
        let lease = self
            .session_tool_lease
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        let Some(lease) = lease else {
            return Ok(None);
        };
        let identity = self.capability_identity.clone().ok_or_else(|| {
            ToolError::InvalidInput("MCP tool has no host capability identity".into())
        })?;
        if !lease.allows_mcp(&identity) {
            return Err(ToolError::InvalidInput(
                "MCP tool capability was not granted or was revoked".into(),
            ));
        }
        Ok(Some(Arc::new(move |current| {
            current == &identity && lease.allows_mcp(current)
        })))
    }

    /// Attach a resolved MCP permission ceiling without changing the existing
    /// constructor ABI used by shared and agent-scoped registry builders.
    #[must_use]
    pub fn with_effective_max_permission(mut self, ceiling: McpToolMaxPermission) -> Self {
        self.effective_max_permission = Some(ceiling);
        self
    }

    /// Install eligible ask/deny declarations only on this agent-owned tool.
    /// Reused session tools continue to use the shared live policy bucket.
    #[must_use]
    pub fn with_scoped_server_policy(mut self, config: &mcp::McpServerConfig) -> Self {
        use permission::rule::{
            PermissionBehavior, PermissionRule, PermissionRuleSource, PermissionRuleValue,
        };
        let Some(full_name) = self.full_name.as_ref() else {
            return self;
        };
        let mut behavior = None;
        for tool in mcp::tool_policy::startup_permission_policies(config) {
            let name = format!(
                "mcp__{}__{}",
                lingxi_core::types::normalize_name_for_mcp(&config.name),
                lingxi_core::types::normalize_name_for_mcp(&tool.name)
            );
            if &name != full_name {
                continue;
            }
            match tool.permission_policy {
                Some(lingxi_core::host::McpToolPermissionPolicy::AlwaysDeny) => {
                    behavior = Some(PermissionBehavior::Deny)
                }
                Some(lingxi_core::host::McpToolPermissionPolicy::AlwaysAsk)
                    if behavior.is_none() =>
                {
                    behavior = Some(PermissionBehavior::Ask)
                }
                _ => {}
            }
        }
        self.scoped_server_policy = behavior.map(|behavior| {
            let mut policy = permission::PermissionPolicy::from_rules(
                permission::PermissionMode::Default,
                [PermissionRule {
                    value: PermissionRuleValue {
                        tool_name: full_name.clone(),
                        rule_content: None,
                        original_rule: None,
                    },
                    behavior,
                    source: PermissionRuleSource::McpServerPolicy,
                }],
            );
            policy.remote_mcp_server_policy_bypass_exempt =
                mcp::tool_policy::remote_server_policy_bypass_exempt();
            policy
        });
        self
    }

    /// Preserve the organization-only permission ceiling used by Native
    /// `mcpInfo.effectiveMaxPermission`. `permission_policy` declarations are
    /// separately gated rules and must not create a Mod `ceiling` property.
    #[must_use]
    pub fn with_organization_max_permission(
        mut self,
        ceiling: lingxi_core::host::McpPermissionCeiling,
    ) -> Self {
        self.organization_max_permission = Some(max_permission_from_ceiling(ceiling));
        self
    }

    /// Attach a ceiling from the transport-facing MCP DTO. This conversion
    /// keeps the permission crate's rule enum independent from the traits
    /// crate while allowing a registry/client integration to pass through the
    /// resolved `allow`/`ask`/`deny` value directly.
    #[must_use]
    pub fn with_mcp_permission_ceiling(
        self,
        ceiling: lingxi_core::host::McpPermissionCeiling,
    ) -> Self {
        self.with_effective_max_permission(max_permission_from_ceiling(ceiling))
    }

    /// §24b: bind this per-tool wire entry's DISPATCH target to `key` — the
    /// [`mcp::registry::McpRegistry`] table key an agent-scoped connect
    /// registered the underlying connection under. `full_name` (the wire
    /// `name()`, already stamped by [`Self::new_for_tool`]) is left
    /// untouched, so the model-facing FQN and permission-rule matching stay
    /// on the plain server name; only registry lookups inside [`Self::call`]
    /// use `key`.
    #[must_use]
    pub fn with_bound_server_key(mut self, key: String) -> Self {
        self.output_schema_parser = self.ctx.mcp_registry.as_ref().and_then(|registry| {
            self.full_name.as_deref().map(|full_name| {
                let parser = registry.output_schema_parser_handle(&key, full_name);
                self.capability_identity.as_ref().map_or_else(
                    || parser.clone(),
                    |identity| parser.for_raw_tool(&identity.raw_tool_name),
                )
            })
        });
        self.bound_server_key = Some(key);
        self
    }

    /// Bind the output parser to a registry-owned connection slot.
    #[must_use]
    pub fn with_output_schema_parser_handle(
        mut self,
        handle: Arc<McpToolOutputSchemaParserHandle>,
    ) -> Self {
        self.output_schema_parser = Some(self.capability_identity.as_ref().map_or_else(
            || handle.clone(),
            |identity| handle.for_raw_tool(&identity.raw_tool_name),
        ));
        self
    }

    /// Preserve the configured MCP routing role on a freshly built tool.
    #[must_use]
    pub fn with_mcp_role(mut self, role: Option<String>) -> Self {
        self.mcp_role = role;
        self
    }

    fn mcp_registry(&self) -> Option<&Arc<McpRegistry>> {
        self.ctx.mcp_registry.as_ref()
    }

    /// Resolve permission metadata for a generic dispatcher request. The
    /// generic `MCP` tool carries only the model-supplied FQN in its input, so
    /// it must recover the discovered DTO from the live state before allowing
    /// dispatch. Agent-scoped entries are intentionally excluded: they are
    /// reachable only through their bound per-tool entries.
    async fn generic_permission_metadata(
        &self,
        full_name: &str,
    ) -> Option<(bool, Option<McpToolMaxPermission>)> {
        let registry = self.mcp_registry()?;
        let connections = registry.connections.read().await;
        connections.iter().find_map(|(table_key, state)| {
            let (config, tools) = match state {
                mcp::McpConnectionState::Connected { config, tools, .. }
                | mcp::McpConnectionState::Cached { config, tools, .. } => (config, tools),
                _ => return None,
            };
            if table_key != &config.name {
                return None;
            }
            let dto = tools.iter().find(|dto| dto.full_name == full_name)?;
            if !mcp::tool_policy::visible_to_model(dto) {
                return None;
            }
            let ceiling = configured_permission_ceiling(config, &dto.tool_name)
                .map(max_permission_from_ceiling);
            Some((dto.requires_user_interaction, ceiling))
        })
    }

    async fn generic_organization_max_permission(
        &self,
        full_name: &str,
    ) -> Option<McpToolMaxPermission> {
        let registry = self.mcp_registry()?;
        let connections = registry.connections.read().await;
        connections.iter().find_map(|(table_key, state)| {
            let (config, tools) = match state {
                mcp::McpConnectionState::Connected { config, tools, .. }
                | mcp::McpConnectionState::Cached { config, tools, .. } => (config, tools),
                _ => return None,
            };
            if table_key != &config.name {
                return None;
            }
            let dto = tools.iter().find(|dto| dto.full_name == full_name)?;
            configured_organization_max_permission(config, &dto.tool_name)
                .map(max_permission_from_ceiling)
        })
    }

    async fn generic_input_schema(&self, full_name: &str) -> Option<UJP> {
        let registry = self.mcp_registry()?;
        let connections = registry.connections.read().await;
        connections.iter().find_map(|(table_key, state)| {
            let (config, tools) = match state {
                mcp::McpConnectionState::Connected { config, tools, .. }
                | mcp::McpConnectionState::Cached { config, tools, .. } => (config, tools),
                _ => return None,
            };
            if table_key != &config.name {
                return None;
            }
            tools
                .iter()
                .find(|dto| dto.full_name == full_name)
                .map(|dto| dto.input_schema.clone())
        })
    }

    fn bus(&self) -> &Arc<AnalyticsBus> {
        &self.ctx.bus
    }
}
impl McpAuthTool {
    /// Construct a new [`McpAuthTool`] over the supplied context.
    #[must_use]
    pub fn new(ctx: tool_api::BuiltinToolContext) -> Self {
        Self { ctx }
    }
}
impl ListMcpResourcesTool {
    /// Construct a new [`ListMcpResourcesTool`] over the supplied context.
    #[must_use]
    pub fn new(ctx: tool_api::BuiltinToolContext) -> Self {
        Self { ctx }
    }
}
impl ReadMcpResourceTool {
    /// Construct a new [`ReadMcpResourceTool`] over the supplied context.
    #[must_use]
    pub fn new(ctx: tool_api::BuiltinToolContext) -> Self {
        Self { ctx }
    }
}

// -- Schemas -----------------------------------------------------------------

fn generated_json_projection(value: &Value) -> lingxi_core::types::utf16_json::Utf16JsonProjection {
    let json = serde_json::to_string(value).expect("generated static JSON is serializable");
    lingxi_core::types::utf16_json::Utf16JsonProjection::parse(&json)
        .expect("generated static JSON is valid")
}

// H4.inputSchema = c({}).passthrough(); inputJSONSchema is wire-only.
static MCP_RUNTIME_INPUT_SCHEMA: Lazy<lingxi_core::types::utf16_json::Utf16JsonProjection> =
    Lazy::new(|| generated_json_projection(&json!({"type":"object"})));

static MCP_TOOL_SCHEMA: Lazy<lingxi_core::types::utf16_json::Utf16JsonProjection> =
    Lazy::new(|| {
        generated_json_projection(&json!({
        "type": "object",
        "properties": {
            "full_name": { "type": "string" },
            "arguments": { "type": "object" }
        },
        "required": ["full_name"]
        }))
    });

static MCP_AUTH_SCHEMA: Lazy<lingxi_core::types::utf16_json::Utf16JsonProjection> =
    Lazy::new(|| {
        generated_json_projection(&json!({
            "type": "object",
            "properties": { "server_name": { "type": "string", "minLength": 1 } },
            "required": ["server_name"]
        }))
    });

static LIST_MCP_RESOURCES_SCHEMA: Lazy<lingxi_core::types::utf16_json::Utf16JsonProjection> =
    Lazy::new(|| {
        // `server_name` is OPTIONAL (Batch 5c): absent → list EVERY connected
        // server's resources, each tagged with its `server`. Mirrors
        // `ListMcpResourcesTool.ts:15-22` (`server: z.string().optional()`).
        generated_json_projection(&json!({
            "type": "object",
            "properties": { "server_name": { "type": "string", "minLength": 1 } }
        }))
    });

static READ_MCP_RESOURCE_SCHEMA: Lazy<lingxi_core::types::utf16_json::Utf16JsonProjection> =
    Lazy::new(|| {
        generated_json_projection(&json!({
            "type": "object",
            "properties": {
                "server_name": { "type": "string", "minLength": 1 },
                "uri":         { "type": "string", "minLength": 1 }
            },
            "required": ["server_name", "uri"]
        }))
    });

// The three resource helpers share the headless schema family. Their ordinary
// schemas (including server_name for list/read) remain the execution contract.
const LIST_RESOURCE_DESCRIPTION: &str = concat!(
    "\nList available resources from configured MCP servers.\n",
    "Each returned resource will include all standard MCP resource fields plus a 'server' field \n",
    "indicating which server the resource belongs to.\n\nParameters:\n",
    "- server (optional): The name of a specific MCP server to get resources from. If not provided,\n",
    "  resources from all servers will be returned.\n",
);
const READ_RESOURCE_DESCRIPTION: &str = concat!(
    "\nReads a specific resource from an MCP server, identified by server name and resource URI.\n\n",
    "Parameters:\n- server (required): The name of the MCP server from which to read the resource\n",
    "- uri (required): The URI of the resource to read\n",
);

fn resource_schema(uri: Option<&str>) -> UJP {
    let server = if uri.is_some() {
        "The MCP server name"
    } else {
        "Optional server name to filter resources by"
    };
    let mut schema = json!({
        "$schema": "https://json-schema.org/draft/2020-12/schema",
        "type": "object",
        "properties": {"server": {"description": server, "type": "string"}},
    });
    if let Some(description) = uri {
        schema["properties"]["uri"] = json!({"description": description, "type": "string"});
        schema["required"] = json!(["server", "uri"]);
    }
    schema["additionalProperties"] = json!(false);
    generated_json_projection(&schema)
}

/// Only the selected headless request and its corresponding dispatch use this schema.
pub fn headless_resource_schema(name: &str) -> Option<&'static UJP> {
    static LIST: Lazy<UJP> = Lazy::new(|| resource_schema(None));
    static READ: Lazy<UJP> = Lazy::new(|| resource_schema(Some("The resource URI to read")));
    static DIR: Lazy<UJP> =
        Lazy::new(|| resource_schema(Some("The directory resource URI to list")));
    match name {
        LIST_MCP_RESOURCES_TOOL_NAME => Some(&LIST),
        READ_MCP_RESOURCE_TOOL_NAME => Some(&READ),
        crate::read_mcp_resource_dir::READ_MCP_RESOURCE_DIR_TOOL_NAME => Some(&DIR),
        _ => None,
    }
}

pub(crate) fn project_resource_wire(
    tool: &dyn Tool,
    bare: bool,
    options: &PromptOptions,
    definition: &mut lingxi_core::host::SourceToolWireDefinition,
) {
    let name = tool.name();
    let Some(schema) = headless_resource_schema(name) else {
        return;
    };
    definition.input_schema = schema.clone();
    let text = if bare {
        tool.search_hint()
    } else {
        match name {
            LIST_MCP_RESOURCES_TOOL_NAME => Some(LIST_RESOURCE_DESCRIPTION.into()),
            READ_MCP_RESOURCE_TOOL_NAME => Some(READ_RESOURCE_DESCRIPTION.into()),
            _ => None, // Directory reads already have the full description.
        }
    };
    if let Some(text) = text {
        definition.description = tool_api::apply_prompt_tool_override(name, options, text);
    }
}

/// Validate the model's advertised shape before translating only the local
/// execution copy. An invalid filter must never become an all-server lookup.
pub fn headless_resource_input(
    name: &str,
    input: &UJP,
) -> Result<Option<UJP>, tool_api::native_schema::NativeSchemaError> {
    let Some(schema) = headless_resource_schema(name) else {
        return Ok(None);
    };
    tool_api::native_schema::validate_flat_input(name, schema, input)
        .expect("resource schemas contain only flat string properties")?;
    if !matches!(
        name,
        LIST_MCP_RESOURCES_TOOL_NAME | READ_MCP_RESOURCE_TOOL_NAME
    ) || !input.contains_property("server")
    {
        return Ok(None);
    }
    let server = input.subprojection("/server").expect("validated server");
    let mut local = input.clone();
    local.remove_field("server").expect("validated object");
    local
        .set_field("server_name", server)
        .expect("validated object");
    Ok(Some(local))
}

/// Capture the invocation's admitted route before its MCP call can detach.
/// A boot model or an unscoped registry lookup cannot establish which account
/// is allowed to receive the returned tool data.
#[derive(Clone)]
struct McpCountRoute {
    model: String,
    profile: String,
}

impl McpCountRoute {
    fn from_options(options: &tool_api::context::ToolUseOptions) -> Option<Self> {
        let profile = options.model_profile.as_ref()?;
        if options.main_loop_model.trim().is_empty() || profile.trim().is_empty() {
            return None;
        }
        Some(Self {
            model: options.main_loop_model.clone(),
            profile: profile.clone(),
        })
    }
}

/// Transform a settled `tools/call` result into the model-facing
/// [`ToolCallResult`] (or [`ToolError`]).
///
/// This is the whole post-`call_tool_with_progress` body extracted so it can run
/// in EITHER place: inline on the foreground path, or on a detached
/// `tokio::spawn` when the call is auto-backgrounded (G07/G08). Every ambient
/// input the body needs is an owned argument (`bus`/`cwd` cloned off the
/// `BuiltinToolContext`) so the future is `'static + Send` and can outlive the
/// turn. Byte-identical to the previous inline logic — only the `self.bus()` /
/// `self.ctx.cwd()` reads became the `bus` / `cwd` parameters.
#[allow(clippy::too_many_arguments)]
async fn process_mcp_call_result(
    bus: Arc<AnalyticsBus>,
    output_dir: std::path::PathBuf,
    token_counter: Option<Arc<dyn tool_api::McpTokenCounter>>,
    count_route: Option<McpCountRoute>,
    inline_chat: bool,
    server: String,
    tool: String,
    tool_use_id: Option<lingxi_core::types::ToolUseId>,
    progress: ToolProgressSender,
    started: Instant,
    res: Result<lingxi_core::host::McpToolResultDto, McpClientError>,
) -> Result<ToolCallResult, ToolError> {
    match res {
        Ok(dto) => {
            // MCP.1: a server-flagged error result (isError: true) is mapped
            // to a tool ERROR before the success path, mirroring the Native
            // throw before COMPLETED telemetry / result transform. Flatten
            // text and resource links first, then use the top-level error
            // field only when content is empty or non-array.
            // The orchestrator keeps the thrown MCP failure typed so its main
            // model frame can carry the server's bare `error.message`, while
            // the separate `toolUseResult` retains Native's `Error: ` prefix.
            if dto.is_error {
                let error_details = native_mcp_error_detail(&dto.content, dto.error.as_ref());
                emit(
                    &bus,
                    MCP_FAILED,
                    &[
                        ("_PROTO_server_name", pii(&server)),
                        ("_PROTO_tool_name", pii(&tool)),
                        ("error_kind", verified_str("tool_error")),
                    ],
                )
                .await;
                return Err(ToolError::McpFailure {
                    server: server.into(),
                    tool: tool.into(),
                    detail: error_details,
                });
            }

            if inline_chat {
                let transformed =
                    if dto.structured_content.is_some() && dto.content.array_len("").is_none() {
                        source_array(vec![])
                    } else {
                        crate::transform_result::transform_result_content_inline_source(
                            &dto.content,
                            &server,
                        )
                        .map_err(|error| ToolError::InvalidInput(error.into()))?
                    };
                let data = if let Some(structured) = &dto.structured_content {
                    tool_api::persistent_chat::validate_inline_size(structured)
                        .map_err(|error| ToolError::InvalidInput(error.into()))?;
                    let text: UJP = structured
                        .to_json_string()
                        .map_err(|error| ToolError::Internal(error.to_string()))?
                        .into();
                    if transformed.array_len("").is_some() {
                        let mut blocks = (0..transformed.array_len("").unwrap_or(0))
                            .filter_map(|index| {
                                transformed.subprojection(&format!("/{index}")).ok()
                            })
                            .filter(|block| block.string_at("/type") != Some("text"))
                            .collect::<Vec<_>>();
                        blocks.push(source_object(vec![
                            ("type".into(), "text".into()),
                            ("text".into(), text),
                        ]));
                        source_array(blocks)
                    } else {
                        text
                    }
                } else {
                    transformed
                };
                if data.array_len("").is_some() {
                    tool_api::persistent_chat::validate_inline_blocks(&data)
                        .map_err(|error| ToolError::InvalidInput(error.into()))?;
                } else {
                    tool_api::persistent_chat::validate_inline_size(&data)
                        .map_err(|error| ToolError::InvalidInput(error.into()))?;
                }
                // The canonical block array carries the media. Its plain-text
                // companion must not duplicate base64 bytes as a JSON string.
                let model_content = Some(if let Some(units) = data.string_units("") {
                    source_text_units(units)
                } else {
                    let mut units = Vec::new();
                    for index in 0..data.array_len("").unwrap_or(0) {
                        if let Some(text) = data.string_units(&format!("/{index}/text")) {
                            if !units.is_empty() {
                                units.push(u16::from(b'\n'));
                            }
                            units.extend(text);
                        }
                    }
                    source_text_units(units)
                });
                return Ok(ToolCallResult {
                    data,
                    model_content,
                    new_messages: vec![],
                    context_modifier: None,
                    is_error: false,
                    mcp_meta: None,
                    subagent_hooks_fired: false,
                });
            }

            emit(
                &bus,
                MCP_COMPLETED,
                &[
                    ("_PROTO_server_name", pii(&server)),
                    ("_PROTO_tool_name", pii(&tool)),
                    (
                        "duration_ms",
                        verified_int(started.elapsed().as_millis() as u64),
                    ),
                    ("is_error", AnalyticsValue::Bool(dto.is_error)),
                ],
            )
            .await;

            // `completed` progress event (`client.ts:1883-1895`). Emitted
            // only on a non-error result (the TS `callMCPTool` throws on
            // `isError` before reaching this point — handled above by the
            // MCP.1 mapping).
            if let Some(tuid) = tool_use_id {
                let _ = progress.try_send(ToolProgress {
                    tool_use_id: tuid,
                    data: source_object(vec![
                        ("type".into(), "mcp_progress".into()),
                        ("status".into(), "completed".into()),
                        ("serverName".into(), server.clone().into()),
                        ("toolName".into(), tool.clone().into()),
                        (
                            "elapsedTimeMs".into(),
                            UJP::parse(&started.elapsed().as_millis().to_string())
                                .expect("elapsed milliseconds are a JSON integer"),
                        ),
                    ]),
                });
            }

            // Large-result persistence keeps its response-level timestamp;
            // individual binary blobs obtain independent seeds below.
            let now_millis = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|duration| duration.as_millis())
                .unwrap_or(0);
            // MCP.2: structuredContent takes PRIORITY over `content` for the
            // model (transformMCPResult, `client.ts:2675-2684`): when the
            // server returns `structuredContent` we hand the model
            // `jsonStringify(structuredContent)` (compact JSON) instead of
            // walking `content` — so a structured-only result no longer
            // surfaces as `content:null`, and a both-present result shows the
            // structured JSON. When it is absent we reshape the raw `content`
            // blocks into their model-facing form (text passthrough, image →
            // base64 image block, audio + non-image resource-blob → persisted
            // text block, resource-text prefixing, resource-image-blob →
            // prefix + image block, resource_link), mirroring
            // `transformResultContent` (`client.ts:2478-2697`). Only ARRAY
            // `content` is walked — a bare value is forwarded verbatim (MCP-5e).
            let (model_content, large_result_type, dto) = {
                let output_dir = output_dir.clone();
                let server = server.clone();
                tokio::task::spawn_blocking(move || {
                    let persist_ctx = crate::transform_result::PersistContext {
                        output_dir: &output_dir,
                        seed_factory: &persist_id_seed,
                    };
                    let (model_content, large_result_type) = match &dto.structured_content {
                        Some(sc) => {
                            let sc_json = sc
                                .to_json_string()
                                .expect("MCP structuredContent serializes to JSON");
                            // jqd (binary @198966347): non-text blocks survive alongside
                            // structured JSON; source projections retain their original
                            // UTF-16 strings and keys through transform/persistence.
                            let non_text = (0..dto.content.array_len("").unwrap_or(0))
                                .filter_map(|index| {
                                    let index = u32::try_from(index).ok()?;
                                    let pointer = format!("/{index}");
                                    let block = dto.content.subprojection(&pointer).ok()?;
                                    let kind = block.string_at("/type");
                                    (kind != Some("text")).then_some(block)
                                })
                                .collect::<Vec<_>>();
                            if non_text.is_empty() {
                                (
                                    UJP::from(sc_json),
                                    crate::large_output::McpLargeResultType::StructuredContent,
                                )
                            } else {
                                let transformed =
                                    crate::transform_result::transform_result_content_source(
                                        &source_array(non_text),
                                        &server,
                                        persist_ctx,
                                    );
                                let mut values = (0..transformed.array_len("").unwrap_or(0))
                                    .filter_map(|index| {
                                        let index = u32::try_from(index).ok()?;
                                        transformed.subprojection(&format!("/{index}")).ok()
                                    })
                                    .collect::<Vec<_>>();
                                values.push(source_object(vec![
                                    ("type".into(), "text".into()),
                                    ("text".into(), sc_json.into()),
                                ]));
                                (
                                    source_array(values),
                                    crate::large_output::McpLargeResultType::ContentArray,
                                )
                            }
                        }
                        None => {
                            let transformed =
                                crate::transform_result::transform_result_content_source(
                                    &dto.content,
                                    &server,
                                    persist_ctx,
                                );
                            let result_type = if transformed.array_len("").is_some() {
                                crate::large_output::McpLargeResultType::ContentArray
                            } else {
                                crate::large_output::McpLargeResultType::ToolResult
                            };
                            (transformed, result_type)
                        }
                    };
                    (model_content, large_result_type, dto)
                })
                .await
                .map_err(|err| ToolError::Internal(err.to_string().into()))?
            };
            // MCP large-output guard (claude-code `processMCPResult`): over-
            // threshold non-image content is persisted to disk and replaced
            // with read-it-from-file instructions; images / a falsy
            // ENABLE_MCP_LARGE_OUTPUT_FILES / a failed write fall back to
            // truncation. Under-threshold content is forwarded verbatim.
            // Second stage of the oracle's `AJr` guard: once the rough estimate
            // clears the 12 500-token threshold, count the FULL content (image
            // blocks INCLUDED — the oracle's `aHt` passes the whole content to
            // the count endpoint, so the count is not skipped for image-bearing
            // results). The count route drives which fallback the large-output
            // handler applies (see `ExactCountOutcome`).
            let exact_token_count =
                if crate::large_output::mcp_content_needs_exact_count_source(&model_content) {
                    match match (token_counter.as_ref(), count_route.as_ref()) {
                        (Some(counter), Some(route)) => {
                            counter
                                .count_mcp_content_tokens(
                                    &route.model,
                                    &route.profile,
                                    &model_content,
                                )
                                .await
                        }
                        _ => Ok(None),
                    } {
                        // The active route returned an exact count.
                        Ok(Some(count)) => crate::large_output::ExactCountOutcome::Counted(count),
                        // The route has NO exact-count endpoint (a non-Anthropic
                        // multi-provider route): stay conservative (accepted
                        // divergence — the oracle is always Anthropic).
                        Ok(None) => crate::large_output::ExactCountOutcome::Unsupported,
                        // The route HAS a count endpoint (Anthropic) but the
                        // count call FAILED. Mirror the oracle's `AJr`
                        // `catch`→`false`: forward the content verbatim rather
                        // than losing a valid MCP result to a transient failure.
                        Err(_error) => crate::large_output::ExactCountOutcome::CountFailed,
                    }
                } else {
                    crate::large_output::ExactCountOutcome::Unsupported
                };
            let processed = {
                let server = server.clone();
                let tool = tool.clone();
                tokio::task::spawn_blocking(move || {
                    crate::large_output::process_mcp_result_detailed_source(
                        &model_content,
                        &server,
                        &tool,
                        &output_dir,
                        now_millis,
                        exact_token_count,
                        large_result_type,
                    )
                })
                .await
                .map_err(|err| ToolError::Internal(err.to_string().into()))?
            };
            if let Some(handled) = processed.telemetry {
                emit_mcp_large_result_handled(
                    &bus,
                    LargeResultHandledPayload {
                        outcome: Verified::assert_safe(handled.outcome.to_string()),
                        reason: Verified::assert_safe(handled.reason.to_string()),
                        size_estimate_tokens: handled.size_estimate_tokens,
                        persisted_size_chars: handled.persisted_size_chars,
                        result_type: handled
                            .result_type
                            .map(|value| Verified::assert_safe(value.to_string())),
                        block_count: handled
                            .block_count
                            .map(|value| u32::try_from(value).unwrap_or(u32::MAX)),
                        persisted_as: handled
                            .persisted_as
                            .map(|value| Verified::assert_safe(value.to_string())),
                    },
                )
                .await;
            }
            // 1:1 with the binary's MCPTool result `data`: claude-code sets
            // `data = mcpResult.content` DIRECTLY (the content-block ARRAY, a
            // bare string, or a large-output file replacement) — there is NO
            // `{server_name, tool_name, is_error}` wrapper. The egress sends
            // `data` VERBATIM as the `tool_result` content blocks when it is an
            // array. `dto.is_error` rides the analytics path only (the dispatch
            // sets the block's `is_error` separately — it never read this key).
            let data = processed.content;
            // Model-facing render: claude-code passes the MCP content directly
            // as the `tool_result` content (`MCPTool.ts:70-76`). The dispatch's
            // `tool_result_to_model_text` would JSON-dump an ARRAY/string `data`
            // (which `data` now IS), so hand it the joined text (all-text
            // result) or the bare string here via `ToolCallResult.model_content`
            // (a non-text array carries its structure via the egress
            // `content_blocks` instead, leaving `model_content` as `None`).
            let model_content = mcp_all_text_content_to_string(&data)
                .or_else(|| data.string_units("").map(source_text_units));
            Ok(ToolCallResult {
                data,
                model_content,
                new_messages: vec![],
                context_modifier: None,
                // claude-code flags the tool_result block with the MCP server's
                // `isError` (a logical-error RESULT, not a transport failure).
                // The dispatch reads this onto the block's is_error.
                is_error: dto.is_error,
                mcp_meta: build_mcp_meta(dto.meta, dto.structured_content),
                subagent_hooks_fired: false,
            })
        }
        Err(e) => {
            let source_diagnostic = e.source_diagnostic();
            let kind = match &e {
                McpClientError::Timeout { .. } | McpClientError::IdleTimeout { .. } => "timeout",
                McpClientError::OutputSchemaInvalid { .. }
                | McpClientError::OutputSchemaCompileInvalid { .. } => "output_schema_mismatch",
                _ => "rpc",
            };
            emit(
                &bus,
                MCP_FAILED,
                &[
                    ("_PROTO_server_name", pii(&server)),
                    ("_PROTO_tool_name", pii(&tool)),
                    ("error_kind", verified_str(kind)),
                ],
            )
            .await;
            // Schema diagnostics are already source root strings. Keep their
            // exact UTF-16 units as the model-facing tool error; generated
            // transport diagnostics remain Rust-owned strings at this boundary.
            Err(match &e {
                McpClientError::OutputSchemaInvalid { detail, .. }
                | McpClientError::OutputSchemaCompileInvalid { detail, .. } => {
                    ToolError::InvalidInput(detail.clone())
                }
                McpClientError::Timeout { .. } | McpClientError::IdleTimeout { .. } => {
                    ToolError::Io(e.to_string().into())
                }
                _ => ToolError::Io(source_diagnostic.unwrap_or_else(|| {
                    format!("MCPTool: server {server:?} rpc error: {e}").into()
                })),
            })
        }
    }
}

// -- impl Tool for MCPTool ---------------------------------------------------

#[async_trait]
impl Tool for MCPTool {
    fn supports_persistent_chat(&self) -> bool {
        true
    }

    fn mcp_tool_identity(&self) -> Option<&tool_api::McpToolIdentity> {
        self.capability_identity.as_ref()
    }

    fn mcp_server_provenance(&self) -> Option<&mcp::McpServerProvenance> {
        self.server_provenance.as_ref()
    }

    fn mcp_deny_aliases(&self) -> &[String] {
        &self.deny_aliases
    }

    fn prompt_for_loading_mode(&self, loaded_through_tool_search: bool) -> Option<UJP> {
        self.bound_desc.as_ref().map(|description| {
            mcp::truncate_description_source(description, loaded_through_tool_search)
        })
    }

    fn bind_session_tool_lease(&self, lease: tool_api::SessionToolGrantLease) {
        *self
            .session_tool_lease
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(lease);
    }

    fn name(&self) -> &str {
        // Per-tool wire entry → the `mcp__<server>__<tool>` FQN; generic
        // dispatcher → the constant `MCP` (client.ts:1768 `name = fqn`).
        self.full_name.as_deref().unwrap_or(MCP_TOOL_NAME)
    }
    fn input_schema(&self) -> &UJP {
        // Per-tool wire entry → the server's own `inputSchema`
        // (client.ts:1808 `inputJSONSchema = tool.inputSchema`); generic
        // dispatcher → the `{full_name, arguments}` envelope schema.
        self.bound_schema.as_ref().unwrap_or(&MCP_TOOL_SCHEMA)
    }
    fn input_repair_metadata(&self) -> ToolInputRepairMetadata {
        if let Some(schema) = &self.bound_schema {
            ToolInputRepairMetadata::Known {
                schema: ToolInputRepairSchema::SourceNative(schema.clone()),
                schema_provenance: ToolInputSchemaProvenance::SourceNative,
                exempt_top_level_keys: None,
            }
        } else {
            ToolInputRepairMetadata::Known {
                schema: ToolInputRepairSchema::Advertised,
                schema_provenance: ToolInputSchemaProvenance::GeneratedBuiltin,
                exempt_top_level_keys: None,
            }
        }
    }
    fn input_validation_schema(&self) -> &UJP {
        if self.full_name.is_some() {
            &MCP_RUNTIME_INPUT_SCHEMA
        } else {
            &MCP_TOOL_SCHEMA
        }
    }
    fn output_schema(&self) -> Option<&UJP> {
        self.bound_output_schema.as_ref()
    }
    async fn parse_output(&self, output: &UJP) -> Result<UJP, ToolError> {
        let Some(parser) = self.output_schema_parser.as_ref() else {
            return if self.bound_output_schema.is_none() {
                Ok(output.clone())
            } else {
                Err(ToolError::InvalidInput(
                    format!(
                        "MCPTool: output schema parser is not bound for '{}'",
                        self.name()
                    )
                    .into(),
                ))
            };
        };
        parser
            .parse_output(output)
            .await
            .map_err(|error| match error {
                McpClientError::OutputSchemaInvalid { detail, .. }
                | McpClientError::OutputSchemaCompileInvalid { detail, .. } => {
                    ToolError::InvalidInput(detail)
                }
                other => ToolError::Io(
                    other
                        .source_diagnostic()
                        .unwrap_or_else(|| other.to_string().into()),
                ),
            })
    }
    fn is_enabled(&self, _: &ToolStaticContext) -> bool {
        true
    }
    fn is_mcp(&self) -> bool {
        true
    }
    async fn tool_check_permission_ceiling(&self, input: &UJP) -> Option<McpPermissionCeiling> {
        let organization_ceiling = if self.full_name.is_none() {
            let full_name = source_string_at(input, "/full_name")?;
            self.generic_organization_max_permission(&full_name).await?
        } else {
            self.organization_max_permission?
        };
        match organization_ceiling {
            McpToolMaxPermission::Ask => Some(McpPermissionCeiling::Ask),
            McpToolMaxPermission::Allow | McpToolMaxPermission::Blocked => None,
        }
    }
    async fn on_input_schema_rejected(
        &self,
        input: &UJP,
        tool_use_id: Option<&str>,
        assistant_message_id: Option<&lingxi_core::types::MessageId>,
    ) {
        let Some(preflight) = inspect_missing_required_input(input, Some(self.input_schema()))
        else {
            return;
        };
        let Some(message_id) = assistant_message_id else {
            return;
        };
        // Oracle `b(input).length`: JSON serialization followed by JavaScript
        // UTF-16 code-unit length, despite the historical `Bytes` suffix.
        let tool_input_size_bytes = input
            .to_json_string()
            .map(|json| js_string_len(&json))
            .unwrap_or(0);
        emit_mcp_input_missing_required(
            self.bus(),
            tool_use_id,
            message_id,
            tool_input_size_bytes,
            &preflight,
        )
        .await;
    }
    fn mcp_role(&self) -> Option<&str> {
        self.mcp_role.as_deref()
    }
    fn should_defer(&self) -> bool {
        self.full_name.is_some() && !self.always_load
    }
    fn always_load(&self) -> bool {
        self.always_load
    }
    fn search_hint(&self) -> Option<UJP> {
        self.search_hint.clone()
    }
    /// §27b — `_meta.anthropic/requiresUserInteraction`. Oracle:
    /// `requiresUserInteraction(){return Ee}` (@182520425), where `Ee` is the
    /// same bit read from `_meta` at tool-list time. The dispatcher's
    /// consumers use this to suppress a persistent "always allow" grant for
    /// this tool (`suppressesAlwaysAllowRule:()=>Ee||Zt(x,v.name)` —
    /// @182520462; the `Zt(x,v.name)` disjunct has no port equivalent and is
    /// out of scope here).
    fn requires_user_interaction(&self) -> bool {
        self.requires_user_interaction
    }
    fn max_result_size_chars(&self) -> usize {
        30_000
    }
    /// claude-code's MCP factory (2.1.220 BIN off 232139111):
    /// ```js
    /// maxResultSizeChars: N ? Math.min(L, gor) : Gar.maxResultSizeChars,
    /// persistenceThresholdCeiling: N ? gor : void 0,
    /// ```
    /// `N` is "this server declared its own output cap", `L` is that cap,
    /// `gor = 500000`, and the generic MCP descriptor `Gar` declares
    /// `maxResultSizeChars: 1e5` (BIN off 231406237).
    ///
    /// [`MCPTool`] models no server-declared cap, so `N` is always false here
    /// and the raw value is `Gar`'s 100 000. The ceiling is left unset (see
    /// the sibling default), which selects `AKr = 50000`, so the orchestrator's
    /// fold yields an effective 50 000.
    ///
    /// NOT [`Self::max_result_size_chars`] (30 000): that is the truncation
    /// cap, a separate oracle field. Folding it in here would persist MCP
    /// output 20 000 chars earlier than claude does.
    fn persistence_threshold(&self) -> Option<usize> {
        Some(100_000)
    }
    fn is_concurrency_safe(&self, _: &UJP) -> bool {
        true
    }
    fn is_read_only(&self, _: &UJP) -> bool {
        false
    }
    fn is_open_world(&self, _: &UJP) -> bool {
        true
    }
    fn interrupt_behavior(&self, _: &UJP) -> InterruptBehavior {
        InterruptBehavior::Cancel
    }

    /// §27b — the MCP factory's own `checkPermissions` arm (@182520945):
    ///
    /// ```js
    /// if(Ee)return{behavior:"ask",message:"MCPTool requires permission.",
    ///              suggestions:[],suppressAlwaysAllowRule:!0};
    /// return{behavior:"passthrough",message:"MCPTool requires permission.",…}
    /// ```
    ///
    /// `Ee` is the same `_meta.anthropic/requiresUserInteraction` bit
    /// [`Self::requires_user_interaction`] reads. Without this arm the dialog
    /// change landed with §27b never engages at all: the tool is allowed
    /// outright and no prompt is ever built for the suppressed always-allow
    /// row to be missing from.
    ///
    /// `suppressAlwaysAllowRule` is not a field here — the port carries it as
    /// [`lingxi_core::host::permission_gate::PermissionCheckContext::requires_user_interaction`],
    /// which `turn_loop` fills from [`Self::requires_user_interaction`] and
    /// `TuiPermissionGate` reads to hide the persistent-grant row.
    ///
    /// The dispatch layer evaluates this tool check after explicit deny rules
    /// and protects its MCP ask over a pre-existing allow rule or bypass mode.
    async fn check_permissions(&self, input: &UJP, ctx: &ToolUseContext) -> PermissionResult {
        if self.full_name.is_none() {
            let Some(full_name) = source_string_at(input, "/full_name") else {
                return deny_mcp("MCP tool metadata unavailable; refusing dispatch");
            };
            let Some((requires_user_interaction, effective_max_permission)) =
                self.generic_permission_metadata(&full_name).await
            else {
                return deny_mcp("MCP tool metadata unavailable; refusing dispatch");
            };
            let result = permission::clamp_mcp_permission_result(
                allow_mcp("MCP server tool dispatch"),
                &full_name,
                effective_max_permission,
                None,
                requires_user_interaction,
                true,
            );
            if self.generic_organization_max_permission(&full_name).await
                == Some(McpToolMaxPermission::Ask)
            {
                return native_organization_ask_result(result);
            }
            return result;
        }

        // MCP client-side ceilings and tool-owned interaction requirements are
        // local, tighten-only overlays. No app-capability signal exists in
        // this path, so capability authorization stays permissive until a
        // real host signal is available; treating absence as false would deny
        // every ordinary MCP tool.
        let mut result = permission::clamp_mcp_permission_result(
            allow_mcp("MCP server tool dispatch"),
            self.name(),
            self.effective_max_permission,
            None,
            self.requires_user_interaction,
            true,
        );
        if let Some(policy) = &self.scoped_server_policy {
            let mode = ctx
                .trusted_effective_permission_mode
                .clone()
                .or_else(|| {
                    self.ctx
                        .permission_gate
                        .as_ref()
                        .and_then(|gate| gate.permission_mode())
                })
                .as_deref()
                .and_then(permission::PermissionMode::from_policy_wire)
                .unwrap_or(self.ctx.permission_mode);
            let scoped = policy.authorize_with_mode(self.name(), input, mode);
            if matches!(scoped, PermissionResult::Deny { .. })
                || (matches!(scoped, PermissionResult::Ask { .. })
                    && !matches!(result, PermissionResult::Deny { .. }))
            {
                result = scoped;
            }
        }
        if self.organization_max_permission == Some(McpToolMaxPermission::Ask) {
            native_organization_ask_result(result)
        } else {
            result
        }
    }

    async fn description(&self, _: &UJP, _: &DescriptionOptions) -> String {
        // Per-tool wire entry → the server's (truncated) description
        // (client.ts:1786-1794); generic dispatcher → the dispatcher blurb.
        match &self.bound_desc {
            Some(d) => d.string_at("").unwrap_or_default().to_owned(),
            None => "Invoke a tool on a registered MCP server via mcp__<server>__<tool> full-name."
                .into(),
        }
    }
    async fn prompt(&self, _: &PromptOptions) -> UJP {
        // Native keeps the source description for UI use and applies the
        // inline budget here; ToolSearch loads select their separate budget.
        self.bound_desc
            .as_ref()
            .map(|description| mcp::truncate_description_source(description, false))
            .unwrap_or_else(|| "Use MCP to dispatch to an MCP-server-provided tool.".into())
    }

    async fn call(
        &self,
        input: UJP,
        ctx: ToolUseContext,
        progress: ToolProgressSender,
    ) -> Result<ToolCallResult, ToolError> {
        self.call_with_parser_capture(input, ctx, progress, None)
            .await
    }

    async fn call_with_output_parser(
        &self,
        input: UJP,
        ctx: ToolUseContext,
        progress: ToolProgressSender,
        capture: lingxi_core::host::tool_invoker::ToolOutputParserCapture,
    ) -> Result<ToolCallResult, ToolError> {
        self.call_with_parser_capture(input, ctx, progress, Some(capture))
            .await
    }

    async fn output_parser_snapshot(
        &self,
    ) -> Result<Option<Arc<dyn lingxi_core::host::tool_invoker::ToolOutputParser>>, ToolError> {
        match self.output_schema_parser.as_ref() {
            Some(parser) => parser
                .snapshot(self.bound_output_schema.as_ref())
                .await
                .map(|snapshot| {
                    Some(Arc::new(McpDispatchOutputParser(snapshot))
                        as Arc<dyn lingxi_core::host::tool_invoker::ToolOutputParser>)
                })
                .map_err(|error| ToolError::Io(error.to_string().into())),
            None if self.bound_output_schema.is_none() => Ok(None),
            None => Err(ToolError::InvalidInput(
                "MCP output parser is not bound".into(),
            )),
        }
    }
}

impl MCPTool {
    async fn call_with_parser_capture(
        &self,
        input: UJP,
        ctx: ToolUseContext,
        progress: ToolProgressSender,
        output_parser_capture: Option<lingxi_core::host::tool_invoker::ToolOutputParserCapture>,
    ) -> Result<ToolCallResult, ToolError> {
        let output_schema_capture = output_parser_capture.map(|capture| {
            Arc::new(move |snapshot| capture.set(Arc::new(McpDispatchOutputParser(snapshot))))
                as mcp::client::McpOutputSchemaCallback
        });
        let started = Instant::now();
        let inline_chat = self.ctx.is_persistent_app_chat()
            || ctx.tool_execution_policy
                == lingxi_core::host::tool_invoker::ToolExecutionPolicy::LocalAppChat;
        // Per-tool wire entry (Batch 3): the FQN is the bound `name()` and the
        // RAW `input` object is the tool arguments — there is NO
        // `{full_name, arguments}` envelope to unwrap (the model addressed this
        // tool by name and supplied the server schema's payload directly).
        // Mirrors claude-code's per-tool `call(args)` →
        // `callMCPToolWithUrlElicitationRetry` (client.ts:1766-1990). The
        // generic dispatcher path keeps reading `full_name`/`arguments`.
        let (full_name, arguments) = match &self.full_name {
            Some(fqn) => (
                fqn.clone(),
                normalize_empty_schema_arguments(self.bound_schema.as_ref(), input),
            ),
            None => {
                let fqn = source_string_at(&input, "/full_name").ok_or_else(|| {
                    ToolError::InvalidInput("MCPTool: missing or invalid full_name".into())
                })?;
                let args = input
                    .subprojection("/arguments")
                    .unwrap_or_else(|_| source_object(Vec::new()));
                (fqn, args)
            }
        };

        // Parse name first; malformed names short-circuit BEFORE STARTED.
        let (server, tool) = parse_full_name(&full_name)?;
        let server = server.to_string();
        let tool = tool.to_string();
        // §24b: the registry table key to dispatch against. `full_name`
        // above stays the PLAIN `mcp__<server>__<tool>` the model addressed
        // (permission rules / telemetry / progress events below all keep
        // using `server`); only registry LOOKUPS use `dispatch_key`, which
        // is `server` itself unless this instance is bound to an
        // agent-scoped connection (`with_bound_server_key`).
        let dispatch_key: String = self
            .bound_server_key
            .clone()
            .unwrap_or_else(|| server.clone());
        let key_is_internal = self.bound_server_key.is_some();
        // Despite the oracle field's historical `Bytes` suffix, `W` is
        // `JSON.stringify(input).length`: JavaScript UTF-16 code units.
        let tool_input_size_bytes = arguments
            .to_json_string()
            .map(|json| js_string_len(&json))
            .unwrap_or(0);

        let registry = match self.mcp_registry() {
            Some(r) => r,
            None => {
                emit(
                    self.bus(),
                    MCP_FAILED,
                    &[
                        ("_PROTO_server_name", pii(&server)),
                        ("error_kind", verified_str("registry_unconfigured")),
                    ],
                )
                .await;
                return Err(ToolError::Internal(
                    "MCPTool: MCP registry not configured on this host".into(),
                ));
            }
        };

        if !registry.has_callable_server(&dispatch_key).await {
            emit(
                self.bus(),
                MCP_FAILED,
                &[
                    ("_PROTO_server_name", pii(&server)),
                    ("error_kind", verified_str("server_not_registered")),
                ],
            )
            .await;
            return Err(ToolError::InvalidInput(
                format!("MCPTool: MCP server {server:?} is not registered").into(),
            ));
        }

        let generic_input_schema = if self.full_name.is_none() {
            self.generic_input_schema(&full_name).await
        } else {
            None
        };
        if let Some(preflight) = inspect_missing_required_input(
            &arguments,
            self.bound_schema.as_ref().or(generic_input_schema.as_ref()),
        ) {
            let tool_use_id = ctx.tool_use_id.as_ref().map(|id| id.to_string());
            // P6n is telemetry only; the MCP server owns its advertised schema.
            if let Some(message_id) = ctx.assistant_message_id.as_ref() {
                emit_mcp_input_missing_required(
                    self.bus(),
                    tool_use_id.as_deref(),
                    message_id,
                    tool_input_size_bytes,
                    &preflight,
                )
                .await;
            }
        }

        // STARTED.
        emit(
            self.bus(),
            MCP_STARTED,
            &[
                ("_PROTO_server_name", pii(&server)),
                ("_PROTO_tool_name", pii(&tool)),
            ],
        )
        .await;

        // MCP.3 + MCP.4: thread the model's toolUseId into the request and wire
        // MCP progress-notification forwarding. claude-code reads the toolUseId
        // off the parent assistant message (`extractToolUseId`,
        // `client.ts:3247-3252`); here it travels on the `ToolUseContext`. It is
        // stamped into the tools/call request `_meta` as `claudecode/toolUseId`
        // (`client.ts:1840-1843`) and gates the `started`/`progress`/`completed`
        // progress events (`onProgress && toolUseId`,
        // `client.ts:1846`/`:1871`/`:1884`).
        // MCP FQN: `full_name`'s tool segment is the NORMALIZED model-facing
        // name (1:1 with claude-code `buildMcpToolName`, which normalizes BOTH
        // the server AND the tool segment — `client.ts:1768`/`mcpStringUtils.ts:51`).
        // The server expects the RAW wire tool name, carried alongside the dto
        // like claude-code's `mcpInfo.toolName` (`client.ts:1774`). Resolve it
        // from the registry and shadow `tool`; fall back to the parsed segment
        // when the tool isn't registered (defensive — e.g. a hand-built /
        // generic-dispatcher `full_name`). For valid-identifier tool names the
        // raw and normalized forms are identical, so this is a no-op except for
        // tool names containing characters outside `[a-zA-Z0-9_-]`.
        let tool = if let Some(identity) = &self.capability_identity {
            identity.raw_tool_name.clone()
        } else {
            registry
                .resolve_wire_tool_name(&server, &full_name, self.bound_server_key.as_deref())
                .await
                .unwrap_or(tool)
        };
        let dispatch_guard = self.dispatch_guard()?;
        // Reconstruct the raw-tool FQN so the client's `mcp__<server>__` prefix
        // strip (`call_tool_with_meta`) recovers the RAW wire name. The server
        // segment is unchanged (server normalization is identical); only the
        // tool segment may differ from the model-facing `full_name`.
        let dispatch_full_name = format!("mcp__{server}__{tool}");

        let tool_use_id = ctx.tool_use_id.clone();

        // `started` progress event (`client.ts:1845-1856`).
        if let Some(tuid) = tool_use_id.clone() {
            let _ = progress.try_send(ToolProgress {
                tool_use_id: tuid,
                data: source_object(vec![
                    ("type".into(), "mcp_progress".into()),
                    ("status".into(), "started".into()),
                    ("serverName".into(), server.clone().into()),
                    ("toolName".into(), tool.clone().into()),
                ]),
            });
        }

        // `progress` forwarder (`client.ts:1871-1879` + `:3102-3114`): each MCP
        // `notifications/progress` becomes an `mcp_progress`/`progress` event.
        // Only wired when a toolUseId is present (the `onProgress && toolUseId`
        // gate). Sends are best-effort (`try_send`), like the synchronous TS
        // `onProgress`.
        let on_progress: Option<mcp::client::McpProgressCallback> =
            tool_use_id.clone().map(|tuid| {
                let sender = progress.clone();
                let server_name = server.clone();
                let tool_name = tool.clone();
                Arc::new(move |ev: mcp::client::McpProgressEvent| {
                    let _ = sender.try_send(ToolProgress {
                        tool_use_id: tuid.clone(),
                        data: mcp_progress_event_data(&server_name, &tool_name, &ev),
                    });
                }) as mcp::client::McpProgressCallback
            });

        // The wire form of a `ToolUseId` is its bare (serde-transparent) string.
        let tool_use_id_str = tool_use_id.as_ref().map(|tuid| tuid.to_string());
        let sdk_verdict = ctx.mcp_auto_mode_verdict.clone();

        // -- G07/G08: MCP tool-call auto-background race ---------------------
        // Resolve the transport kind for `getMcpAutoBackgroundMs` (`Wc_`) from
        // the registry's connection kind (`"stdio"`/`"sse"`/`"ws"`/`"http"`).
        // lingxi has no `"sse-ide"`/`"ws-ide"` IDE variants, so that IDE
        // exclusion is inert here but PRESERVED inside the helper. A missing
        // config falls back to an empty kind (never IDE) — the default gate.
        let dispatch_config = if key_is_internal {
            registry.get_config_by_key(&dispatch_key).await
        } else {
            registry.get_config(&dispatch_key).await
        };
        let (transport_kind, disable_auto_background) = match dispatch_config {
            Some(cfg) => (
                auth_kind_from_spec(&cfg.spec).0.to_string(),
                cfg.metadata.sdk_disable_auto_background,
            ),
            None => (String::new(), false),
        };
        let auto_bg_ms = if inline_chat || disable_auto_background {
            0
        } else {
            crate::auto_background::get_mcp_auto_background_ms(
                &transport_kind,
                ctx.options.is_non_interactive_session,
            )
        };

        // Owned handles for the post-call processing (bus/cwd off the shared
        // `BuiltinToolContext`), cloned so the future is `'static + Send` and
        // can be detached on the background path.
        let bus = self.ctx.bus.clone();
        let output_dir = self.ctx.tool_results_dir();
        let token_counter = self.ctx.mcp_token_counter.clone();
        let count_route = McpCountRoute::from_options(&ctx.options);

        // Direct-await path: auto-background disabled (`auto_bg_ms == 0`) OR no
        // task registry wired (nothing to detach into). This is the pre-G08
        // behavior — the call awaits inline with no regression.
        let bg_registry = if auto_bg_ms > 0 {
            self.ctx.task_registry.clone()
        } else {
            None
        };
        let Some(task_registry) = bg_registry else {
            let res = registry
                .call_model_tool_with_output_schema_capture(
                    &dispatch_key,
                    &dispatch_full_name,
                    arguments,
                    tool_use_id_str.as_deref(),
                    on_progress,
                    dispatch_guard,
                    key_is_internal,
                    sdk_verdict,
                    output_schema_capture,
                )
                .await;
            return process_mcp_call_result(
                bus,
                output_dir,
                token_counter,
                count_route,
                inline_chat,
                server,
                tool,
                tool_use_id,
                progress,
                started,
                res,
            )
            .await;
        };

        // Race path (`callMcpToolWithAutoBackground`/`Gc_`): spawn the call +
        // its post-processing onto a task so it can outlive the turn, then race
        // that against the auto-background timeout.
        //
        // F3-2: the cancel token is minted BEFORE the spawn and threaded INTO
        // the call task (the oracle passes the abort signal into the call,
        // `p=e(c.signal)`), and the parent turn/abort token (`ctx.cancel`, the
        // oracle's `cUr(o,c)` link) is observed alongside it. On cancel the
        // in-flight call future is DROPPED (cancel-on-drop, restoring the
        // pre-G08 direct-await semantics) and the completed-side-effects
        // (`process_mcp_call_result` — MCP_COMPLETED telemetry, large-output
        // persistence) are SKIPPED, mirroring the oracle's `notified` guard
        // (`if(O.notified)return O`). Without this, on `TaskStop` the token
        // merely woke the settle-waiter's `select!`, dropping the JoinHandle
        // (which DETACHES, not aborts) — the RPC kept running and still emitted
        // COMPLETED telemetry / persisted result files for a killed task, and an
        // Esc during the pre-background window leaked an untracked in-flight
        // task with no cancel path at all.
        let cancel = tokio_util::sync::CancellationToken::new();
        let parent_cancel = ctx.cancel.clone();
        let task_raw_content = Arc::new(std::sync::Mutex::new(None::<UJP>));
        let mut call_task = {
            let task_raw_content = task_raw_content.clone();
            let registry = registry.clone();
            let bus = bus.clone();
            let output_dir = output_dir.clone();
            let token_counter = token_counter.clone();
            let count_route = count_route.clone();
            let server = server.clone();
            let call_server = dispatch_key.clone();
            let tool = tool.clone();
            let tool_use_id = tool_use_id.clone();
            let progress = progress.clone();
            let dispatch_full_name = dispatch_full_name.clone();
            let tool_use_id_str = tool_use_id_str.clone();
            let cancel = cancel.clone();
            let parent_cancel = parent_cancel.clone();
            tokio::spawn(async move {
                let call_fut = registry.call_model_tool_with_output_schema_capture(
                    &call_server,
                    &dispatch_full_name,
                    arguments,
                    tool_use_id_str.as_deref(),
                    on_progress,
                    dispatch_guard,
                    key_is_internal,
                    sdk_verdict,
                    output_schema_capture,
                );
                tokio::pin!(call_fut);
                // Fires on the mcp_task cancel token (`TaskStop`, once
                // registered) OR the parent turn/abort token (`ctx.cancel`).
                let cancelled = async {
                    match &parent_cancel {
                        Some(pc) => {
                            tokio::select! {
                                () = cancel.cancelled() => {}
                                () = pc.cancelled() => {}
                            }
                        }
                        None => cancel.cancelled().await,
                    }
                };
                // `biased` toward cancellation: a cancelled call must NOT run the
                // completed-side-effects even if it resolves at the same instant
                // (the oracle's `notified` guard suppresses post-processing).
                tokio::select! {
                    biased;
                    () = cancelled => Err(ToolError::Aborted),
                    res = &mut call_fut => {
                        if let Ok(dto) = &res {
                            if !dto.is_error {
                                *task_raw_content.lock().unwrap_or_else(std::sync::PoisonError::into_inner) =
                                Some(dto.structured_content.clone().unwrap_or_else(|| dto.content.clone()));
                            }
                        }
                        process_mcp_call_result(
                            bus,
                            output_dir,
                            token_counter,
                            count_route,
                            false,
                            server,
                            tool,
                            tool_use_id,
                            progress,
                            started,
                            res,
                        )
                        .await
                    }
                }
            })
        };

        // `while(!0){ Promise.race([f, xr(s)]); if(B?.())continue; break }`:
        // settled-first returns the result directly; timeout-first consults the
        // elicitation predicate and, while a dialog is OPEN, re-arms a whole
        // fresh window instead of detaching. `biased` polls the call before the
        // timer so a call that finishes exactly at the deadline still returns
        // inline (matching the binary's `==="settled"` check).
        //
        // MON-08: the port had a bare single-shot select here, so a `tools/call`
        // waiting on the user was backgrounded at the first deadline — turning a
        // question into an orphan. The window is 120 s by default and the port's
        // Elicitation hook has a 10-minute default timeout, so this was a real
        // window, not a theoretical one.
        //
        // NOTE the granularity: each `continue` mints a NEW full-length timer,
        // exactly as the oracle does. Polling more tightly would be a divergence
        // — a dialog closing at T=121 s backgrounds at T=240 s upstream, not at
        // T=121 s.
        loop {
            tokio::select! {
                biased;
                joined = &mut call_task => {
                    return match joined {
                        Ok(result) => result,
                        Err(join_err) => Err(ToolError::Internal(format!(
                            "MCPTool: background task join error: {join_err}"
                        ).into())),
                    };
                }
                () = tokio::time::sleep(std::time::Duration::from_millis(auto_bg_ms as u64)) => {}
            }
            // `B?.()` — an absent predicate is falsy, so a server with no live
            // client backgrounds exactly as before.
            let dialog_open = registry
                .get_client(server.as_str())
                .await
                .is_some_and(|client| client.has_pending_elicitation());
            if !dialog_open {
                break;
            }
        }

        // Timeout — move the still-running call to the background as an
        // `mcp_task`. `NZu`/`i.register(g)`: the pre-minted `cancel` token
        // (already threaded into the call task above) is handed to the registry
        // so `TaskStop` fires it (the port equivalent of the state's
        // `abortController`), which now genuinely cancels the in-flight call.
        let registration = lingxi_core::host::task_registry::McpTaskRegistration {
            server_name: server.clone(),
            tool_name: tool.clone(),
            tool_use_id: tool_use_id_str.clone(),
            creator_teammate_name: ctx.agent_name.clone(),
            creator_team_name: ctx.team_name.clone(),
            creator_agent_id: ctx.agent_id,
        };
        let task_id = match task_registry
            .register_mcp_task(registration, cancel.clone())
            .await
        {
            Ok(id) => id,
            // Registration unavailable (unwired / registry error) → fall back to
            // awaiting the call inline, so the turn still gets a real result.
            Err(_) => {
                return match call_task.await {
                    Ok(result) => result,
                    Err(join_err) => Err(ToolError::Internal(
                        format!("MCPTool: background task join error: {join_err}").into(),
                    )),
                };
            }
        };

        // `M("tengu_mcp_tool_auto_backgrounded", {})` — empty payload.
        emit(&bus, MCP_TOOL_AUTO_BACKGROUNDED, &[]).await;

        // Detached settle waiter (`p.then(E)`): when the call finishes, write its
        // model-facing text into the `mcp_task` spool + mark it terminal, so the
        // next turn-boundary `take_pending_task_notifications` drain surfaces a
        // `<task-notification>` whose `output-file` carries the real result.
        // `TaskStop` fires `cancel`, which abandons the wait (the registry's
        // `kill` already marked the task killed, so a late settle no-ops).
        {
            let task_registry = task_registry.clone();
            let task_id = task_id.clone();
            let bus = bus.clone();
            tokio::spawn(async move {
                tokio::select! {
                    biased;
                    () = cancel.cancelled() => {}
                    joined = &mut call_task => {
                        // Outcome discriminant mirrors the binary's settle
                        // callback `E`: resolve → completed; a recognized MCP
                        // failure (`Ok(Err)` — every `process_mcp_call_result`
                        // `Err` is an `isError` tool result / timeout / rpc
                        // error, all inside `BZu`'s tool-error set) → tool_error;
                        // an unexpected task panic (`Err(join_err)`, `BZu` false)
                        // → call_failed.
                        let (text, failed, outcome) = match joined {
                            Ok(Ok(result)) => (
                                result
                                    .model_content
                                    .clone()
                                    .unwrap_or_else(|| stringify_source_value(&result.data)),
                                result.is_error,
                                AutoBackgroundOutcome::Completed,
                            ),
                            Ok(Err(error)) => (
                                error.model_facing_message(),
                                true,
                                AutoBackgroundOutcome::ToolError,
                            ),
                            Err(join_err) => (
                                format!("background task join error: {join_err}").into(),
                                true,
                                AutoBackgroundOutcome::CallFailed,
                            ),
                        };
                        // Emit the `mcp_auto_background` outcome counter ONLY when
                        // this settle won the terminal transition (the binary's
                        // `!k` guard — a killed / already-settled task never
                        // re-emits). `settle_mcp_task` reports that via `Ok(true)`.
                        let raw = task_raw_content.lock().unwrap_or_else(std::sync::PoisonError::into_inner).take();
                        let receipt = if !failed {
                            if let Some(raw) = raw {
                                tokio::task::spawn_blocking(move || {
                                    let (now, random) = persist_id_seed();
                                    crate::task_result::prepare(&raw, &output_dir, &format!("{now}-{random}"))
                                }).await.ok()
                            } else { None }
                        } else { None };
                        let (text, hint) = receipt.map_or((text, None), |receipt| (receipt.text, receipt.saved_hint));
                        if let Ok(true) =
                            task_registry.settle_mcp_task_with_hint(&task_id, &text, failed, hint.as_ref()).await
                        {
                            emit_auto_background_outcome(&bus, outcome).await;
                        }
                    }
                }
            });
        }

        // Return the byte-exact background message to the model
        // (`{data:[{type:"text",text:…}]}`). Elapsed is `Math.round`ed seconds
        // since the call began (`Math.round((Date.now()-d)/1000)`).
        let elapsed_ms = started.elapsed().as_millis();
        let elapsed_secs = ((elapsed_ms + 500) / 1000) as u64;
        let message = crate::auto_background::background_message(
            &format!("{server}/{tool}"),
            &task_id,
            elapsed_secs,
        );
        Ok(ToolCallResult {
            data: source_array(vec![source_object(vec![
                ("type".into(), "text".into()),
                ("text".into(), message.clone().into()),
            ])]),
            model_content: Some(message.into()),
            new_messages: vec![],
            context_modifier: None,
            is_error: false,
            mcp_meta: None,
            subagent_hooks_fired: false,
        })
    }
}

// -- impl Tool for McpAuthTool -----------------------------------------------

#[async_trait]
impl Tool for McpAuthTool {
    fn name(&self) -> &str {
        MCP_AUTH_TOOL_NAME
    }
    fn input_schema(&self) -> &UJP {
        &MCP_AUTH_SCHEMA
    }
    fn input_repair_metadata(&self) -> ToolInputRepairMetadata {
        ToolInputRepairMetadata::Known {
            schema: ToolInputRepairSchema::Advertised,
            schema_provenance: ToolInputSchemaProvenance::GeneratedBuiltin,
            exempt_top_level_keys: None,
        }
    }
    fn is_enabled(&self, _: &ToolStaticContext) -> bool {
        true
    }
    fn max_result_size_chars(&self) -> usize {
        4_096
    }
    fn is_concurrency_safe(&self, _: &UJP) -> bool {
        true
    }
    fn is_read_only(&self, _: &UJP) -> bool {
        true
    }
    fn is_open_world(&self, _: &UJP) -> bool {
        false
    }
    fn interrupt_behavior(&self, _: &UJP) -> InterruptBehavior {
        InterruptBehavior::Block
    }

    async fn check_permissions(&self, _: &UJP, _: &ToolUseContext) -> PermissionResult {
        allow_mcp("MCP auth inspection")
    }

    async fn description(&self, _: &UJP, _: &DescriptionOptions) -> String {
        "Inspect the configured auth/transport surface of a registered MCP server.".into()
    }
    async fn prompt(&self, _: &PromptOptions) -> UJP {
        "Use McpAuth to read an MCP server's transport+auth config.".into()
    }

    async fn call(
        &self,
        input: UJP,
        _ctx: ToolUseContext,
        _progress: ToolProgressSender,
    ) -> Result<ToolCallResult, ToolError> {
        let started = Instant::now();
        let server_name = source_string_at(&input, "/server_name").ok_or_else(|| {
            ToolError::InvalidInput("McpAuthTool: missing or invalid server_name".into())
        })?;
        let bus = &self.ctx.bus;
        emit(
            bus,
            MCP_AUTH_STARTED,
            &[("_PROTO_server_name", pii(&server_name))],
        )
        .await;

        let registry = match self.ctx.mcp_registry.as_ref() {
            Some(r) => r,
            None => {
                emit(
                    bus,
                    MCP_AUTH_FAILED,
                    &[
                        ("_PROTO_server_name", pii(&server_name)),
                        ("error_kind", verified_str("registry_unconfigured")),
                    ],
                )
                .await;
                return Err(ToolError::Internal(
                    "McpAuthTool: MCP registry not configured on this host".into(),
                ));
            }
        };

        let cfg = match registry.get_config(&server_name).await {
            Some(c) => c,
            None => {
                emit(
                    bus,
                    MCP_AUTH_FAILED,
                    &[
                        ("_PROTO_server_name", pii(&server_name)),
                        ("error_kind", verified_str("server_not_registered")),
                    ],
                )
                .await;
                return Err(ToolError::InvalidInput(
                    format!("McpAuthTool: MCP server {server_name:?} is not registered").into(),
                ));
            }
        };
        let (kind, auth_kind) = auth_kind_from_spec(&cfg.spec);

        let (client_id, callback_port, auth_meta_url, has_headers, has_helper) = match &cfg.spec {
            McpTransportSpec::Sse {
                oauth,
                headers,
                headers_helper,
                ..
            } => {
                let (cid, port, url) = oauth
                    .as_ref()
                    .map(|o| {
                        (
                            o.client_id.clone(),
                            o.callback_port,
                            o.auth_server_metadata_url.clone(),
                        )
                    })
                    .unwrap_or_default();
                (
                    cid,
                    port,
                    url,
                    !headers.is_empty(),
                    headers_helper.is_some(),
                )
            }
            McpTransportSpec::Http { oauth, headers, .. } => {
                let (cid, port, url) = oauth
                    .as_ref()
                    .map(|o| {
                        (
                            o.client_id.clone(),
                            o.callback_port,
                            o.auth_server_metadata_url.clone(),
                        )
                    })
                    .unwrap_or_default();
                (cid, port, url, !headers.is_empty(), false)
            }
            McpTransportSpec::WebSocket { headers, .. } => {
                (None, None, None, !headers.is_empty(), false)
            }
            _ => (None, None, None, false, false),
        };

        emit(
            bus,
            MCP_AUTH_COMPLETED,
            &[
                ("_PROTO_server_name", pii(&server_name)),
                ("auth_kind", verified_str(auth_kind)),
                (
                    "duration_ms",
                    verified_int(started.elapsed().as_millis() as u64),
                ),
            ],
        )
        .await;

        Ok(ToolCallResult {
            data: source_object(vec![
                ("server_name".into(), server_name.into()),
                ("transport_kind".into(), kind.into()),
                ("auth_kind".into(), auth_kind.into()),
                (
                    "client_id".into(),
                    client_id.map_or_else(source_null, UJP::from),
                ),
                (
                    "callback_port".into(),
                    callback_port.map_or_else(source_null, |port| {
                        UJP::parse(&port.to_string()).expect("u16 is a JSON integer")
                    }),
                ),
                (
                    "auth_server_metadata_url".into(),
                    auth_meta_url.map_or_else(source_null, UJP::from),
                ),
                ("has_static_headers".into(), source_bool(has_headers)),
                ("has_headers_helper".into(), source_bool(has_helper)),
            ]),
            model_content: None,
            new_messages: vec![],
            context_modifier: None,
            is_error: false,
            mcp_meta: None,
            subagent_hooks_fired: false,
        })
    }
}

tokio::task_local! {
    static HEADLESS_RESOURCES: bool;
}

/// Bind the model-facing resource format to this dispatch, including parser-backed
/// calls. A nested call on a different route supplies its own selection.
pub async fn scope_resource_list<F: std::future::Future>(headless: bool, call: F) -> F::Output {
    HEADLESS_RESOURCES.scope(headless, call).await
}

fn headless_resources() -> bool {
    HEADLESS_RESOURCES.try_with(|v| *v).unwrap_or(false)
}

/// Match the SDK's admission order while excluding agent-private table keys.
pub(crate) async fn resource_target_names(registry: &McpRegistry) -> String {
    let names = registry.control_server_names().await;
    let connections = registry.connections.read().await;
    names
        .into_iter()
        .filter(|name| {
            connections
                .get(name)
                .is_some_and(|state| is_shared_registry_entry(name, state))
        })
        .collect::<Vec<_>>()
        .join(", ")
}

async fn unknown_resource_server(registry: &McpRegistry, requested: &str, tool: &str) -> ToolError {
    let message = if headless_resources() {
        let available = resource_target_names(registry).await;
        format!("Server \"{requested}\" not found. Available servers: {available}")
    } else {
        format!("{tool}: MCP server {requested:?} is not registered")
    };
    ToolError::InvalidInput(message.into())
}

#[derive(Default)]
struct ResourceList {
    host: Vec<UJP>,
    model: Option<Vec<UJP>>,
}

impl ResourceList {
    fn new() -> Self {
        Self {
            host: Vec::new(),
            model: headless_resources().then(Vec::new),
        }
    }

    async fn fetch(
        &self,
        registry: &McpRegistry,
        server: &str,
        client: &std::sync::Arc<mcp::McpClient>,
    ) -> Result<Vec<lingxi_core::host::McpResourceDto>, mcp::McpClientError> {
        if self.model.is_some() {
            // The initial resources/list and subsequent list_changed refreshes
            // own the headless catalog. Read only the current live generation.
            return registry.headless_resources(server, client).await;
        }
        client.list_resources().await
    }

    fn push(&mut self, resource: &lingxi_core::host::McpResourceDto, server: &str) {
        self.host.push(tag_resource_with_server(resource, server));
        let Some(model) = &mut self.model else { return };
        if resource
            .uri
            .string_at("")
            .is_some_and(|uri| uri.starts_with("ui://"))
        {
            return;
        }
        let mut fields = vec![
            ("name".into(), resource.name.clone()),
            ("uri".into(), resource.uri.clone()),
        ];
        if let Some(description) = &resource.description {
            fields.push(("description".into(), description.clone()));
        }
        if let Some(mime) = &resource.mime_type {
            fields.push(("mimeType".into(), mime.as_str().into()));
        }
        fields.push(("server".into(), server.into()));
        model.push(source_object(fields));
    }

    fn finish(self, target: Option<String>) -> ToolCallResult {
        let model_content = self.model.map(|rows| {
            if rows.is_empty() {
                UJP::from("No resources found. MCP servers may still provide tools even if they have no resources.")
            } else {
                UJP::from(source_array(rows).to_json_string().expect("valid resource projections"))
            }
        });
        ToolCallResult {
            data: source_object(vec![
                (
                    "server_name".into(),
                    target.map_or_else(source_null, UJP::from),
                ),
                ("resources".into(), source_array(self.host)),
            ]),
            model_content,
            new_messages: vec![],
            context_modifier: None,
            is_error: false,
            mcp_meta: None,
            subagent_hooks_fired: false,
        }
    }
}

// -- impl Tool for ListMcpResourcesTool --------------------------------------

#[async_trait]
impl Tool for ListMcpResourcesTool {
    fn supports_persistent_chat(&self) -> bool {
        true
    }

    fn name(&self) -> &str {
        LIST_MCP_RESOURCES_TOOL_NAME
    }
    /// 2.1.206 tool-definition `searchHint` (byte-verified).
    fn search_hint(&self) -> Option<UJP> {
        Some("list resources from connected MCP servers".into())
    }
    fn project_headless_wire(
        &self,
        bare: bool,
        options: &PromptOptions,
        definition: &mut lingxi_core::host::SourceToolWireDefinition,
    ) {
        project_resource_wire(self, bare, options, definition);
    }

    fn input_schema(&self) -> &UJP {
        &LIST_MCP_RESOURCES_SCHEMA
    }
    fn input_repair_metadata(&self) -> ToolInputRepairMetadata {
        ToolInputRepairMetadata::Known {
            schema: ToolInputRepairSchema::Advertised,
            schema_provenance: ToolInputSchemaProvenance::GeneratedBuiltin,
            exempt_top_level_keys: None,
        }
    }
    fn is_enabled(&self, _: &ToolStaticContext) -> bool {
        true
    }
    fn max_result_size_chars(&self) -> usize {
        4_096
    }
    fn is_concurrency_safe(&self, _: &UJP) -> bool {
        true
    }
    fn is_read_only(&self, _: &UJP) -> bool {
        true
    }
    fn is_open_world(&self, _: &UJP) -> bool {
        false
    }
    fn interrupt_behavior(&self, _: &UJP) -> InterruptBehavior {
        InterruptBehavior::Block
    }

    async fn check_permissions(&self, _: &UJP, _: &ToolUseContext) -> PermissionResult {
        allow_mcp("list MCP resources")
    }

    async fn description(&self, _: &UJP, _: &DescriptionOptions) -> String {
        "List resources advertised by a registered MCP server.".into()
    }
    async fn prompt(&self, _: &PromptOptions) -> UJP {
        "Use ListMcpResourcesTool to enumerate an MCP server's resources.".into()
    }

    async fn call(
        &self,
        input: UJP,
        _ctx: ToolUseContext,
        _progress: ToolProgressSender,
    ) -> Result<ToolCallResult, ToolError> {
        let started = Instant::now();
        // `server_name` is OPTIONAL (Batch 5c). Present → list one server's
        // resources (legacy behavior). Absent → list EVERY connected server's
        // resources, error-isolated per server. Mirrors
        // `ListMcpResourcesTool.ts:66-101` (`targetServer` filter vs all clients).
        let target_server = if input.contains_property("server_name") {
            Some(source_string_at(&input, "/server_name").ok_or_else(|| {
                ToolError::InvalidInput("ListMcpResourcesTool: invalid server_name".into())
            })?)
        } else {
            None
        };

        let bus = &self.ctx.bus;
        emit(
            bus,
            LIST_MCP_RESOURCES_STARTED,
            &[(
                "_PROTO_server_name",
                pii(target_server.as_deref().unwrap_or("<all>")),
            )],
        )
        .await;

        let registry = match self.ctx.mcp_registry.as_ref() {
            Some(r) => r,
            None => {
                emit(
                    bus,
                    LIST_MCP_RESOURCES_FAILED,
                    &[
                        (
                            "_PROTO_server_name",
                            pii(target_server.as_deref().unwrap_or("<all>")),
                        ),
                        ("error_kind", verified_str("registry_unconfigured")),
                    ],
                )
                .await;
                return Err(ToolError::Internal(
                    "ListMcpResourcesTool: MCP registry not configured on this host".into(),
                ));
            }
        };

        if let Some(requested) = target_server.as_deref() {
            let server_name = match resolve_resource_server_name(registry, requested).await {
                Ok(name) => name,
                Err(ResourceServerLookupError::NotRegistered) => {
                    emit(
                        bus,
                        LIST_MCP_RESOURCES_FAILED,
                        &[
                            ("_PROTO_server_name", pii(requested)),
                            ("error_kind", verified_str("server_not_registered")),
                        ],
                    )
                    .await;
                    return Err(unknown_resource_server(registry, requested, self.name()).await);
                }
                Err(ResourceServerLookupError::NotConnected { raw_name }) => {
                    emit(
                        bus,
                        LIST_MCP_RESOURCES_FAILED,
                        &[
                            ("_PROTO_server_name", pii(&raw_name)),
                            ("error_kind", verified_str("server_not_connected")),
                        ],
                    )
                    .await;
                    return Err(ToolError::InvalidInput(
                        format!("ListMcpResourcesTool: MCP server {raw_name:?} is not connected")
                            .into(),
                    ));
                }
                Err(ResourceServerLookupError::NoResources { raw_name })
                    if headless_resources() =>
                {
                    return Ok(ResourceList::new().finish(Some(raw_name)));
                }
                Err(ResourceServerLookupError::NoResources { raw_name }) => {
                    emit(
                        bus,
                        LIST_MCP_RESOURCES_FAILED,
                        &[
                            ("_PROTO_server_name", pii(&raw_name)),
                            ("error_kind", verified_str("unsupported_capability")),
                        ],
                    )
                    .await;
                    return Err(ToolError::InvalidInput(
                        format!(
                        "ListMcpResourcesTool: MCP server {raw_name:?} does not support resources"
                    )
                        .into(),
                    ));
                }
                Err(ResourceServerLookupError::Ambiguous {
                    requested,
                    candidates,
                }) => {
                    emit(
                        bus,
                        LIST_MCP_RESOURCES_FAILED,
                        &[
                            ("_PROTO_server_name", pii(&requested)),
                            ("error_kind", verified_str("ambiguous_server_name")),
                        ],
                    )
                    .await;
                    return Err(ToolError::InvalidInput(
                        format!(
                            "ListMcpResourcesTool: {}",
                            ambiguous_resource_server_message(&requested, &candidates)
                        )
                        .into(),
                    ));
                }
            };

            let client = match registry.ensure_connected_client(&server_name).await {
                Ok(client) => client,
                Err(e) => {
                    emit(
                        bus,
                        LIST_MCP_RESOURCES_FAILED,
                        &[
                            ("_PROTO_server_name", pii(&server_name)),
                            ("error_kind", verified_str("rpc")),
                        ],
                    )
                    .await;
                    return Err(ToolError::Io(
                        format!(
                        "ListMcpResourcesTool: MCP server {server_name:?} connection error: {e}"
                    )
                        .into(),
                    ));
                }
            };
            let server_name = match resolve_live_resource_server_name(registry, &server_name).await
            {
                Ok(server_name) => server_name,
                Err(ResourceServerLookupError::NotRegistered) => {
                    emit(
                        bus,
                        LIST_MCP_RESOURCES_FAILED,
                        &[
                            ("_PROTO_server_name", pii(&server_name)),
                            ("error_kind", verified_str("server_not_registered")),
                        ],
                    )
                    .await;
                    return Err(unknown_resource_server(registry, &server_name, self.name()).await);
                }
                Err(ResourceServerLookupError::NotConnected { raw_name }) => {
                    emit(
                        bus,
                        LIST_MCP_RESOURCES_FAILED,
                        &[
                            ("_PROTO_server_name", pii(&raw_name)),
                            ("error_kind", verified_str("server_not_connected")),
                        ],
                    )
                    .await;
                    return Err(ToolError::InvalidInput(
                        format!("ListMcpResourcesTool: MCP server {raw_name:?} is not connected")
                            .into(),
                    ));
                }
                Err(ResourceServerLookupError::NoResources { raw_name })
                    if headless_resources() =>
                {
                    return Ok(ResourceList::new().finish(Some(raw_name)));
                }
                Err(ResourceServerLookupError::NoResources { raw_name }) => {
                    emit(
                        bus,
                        LIST_MCP_RESOURCES_FAILED,
                        &[
                            ("_PROTO_server_name", pii(&raw_name)),
                            ("error_kind", verified_str("unsupported_capability")),
                        ],
                    )
                    .await;
                    return Err(ToolError::InvalidInput(
                        format!(
                        "ListMcpResourcesTool: MCP server {raw_name:?} does not support resources"
                    )
                        .into(),
                    ));
                }
                Err(ResourceServerLookupError::Ambiguous {
                    requested,
                    candidates,
                }) => {
                    emit(
                        bus,
                        LIST_MCP_RESOURCES_FAILED,
                        &[
                            ("_PROTO_server_name", pii(&requested)),
                            ("error_kind", verified_str("ambiguous_server_name")),
                        ],
                    )
                    .await;
                    return Err(ToolError::InvalidInput(
                        format!(
                            "ListMcpResourcesTool: {}",
                            ambiguous_resource_server_message(&requested, &candidates)
                        )
                        .into(),
                    ));
                }
            };

            let mut resources = ResourceList::new();
            match resources.fetch(registry, &server_name, &client).await {
                Ok(list) => {
                    for r in list {
                        resources.push(&r, &server_name);
                    }
                }
                Err(_e) => {
                    emit(
                        bus,
                        LIST_MCP_RESOURCES_FAILED,
                        &[
                            ("_PROTO_server_name", pii(&server_name)),
                            ("error_kind", verified_str("rpc")),
                        ],
                    )
                    .await;
                }
            }
            let count = resources.host.len() as u64;
            emit(
                bus,
                LIST_MCP_RESOURCES_COMPLETED,
                &[
                    ("_PROTO_server_name", pii(requested)),
                    ("count", verified_int(count)),
                    (
                        "duration_ms",
                        verified_int(started.elapsed().as_millis() as u64),
                    ),
                ],
            )
            .await;
            return Ok(resources.finish(target_server));
        }

        // All-servers path: enumerate every `Connected` OR `Cached`
        // resource-capable server, then fetch best-effort per server.
        let servers = resource_capable_server_names(registry).await;
        let mut resources = ResourceList::new();
        for server in &servers {
            let client = match registry.ensure_connected_client(server).await {
                Ok(client) => client,
                Err(_e) => {
                    emit(
                        bus,
                        LIST_MCP_RESOURCES_FAILED,
                        &[
                            ("_PROTO_server_name", pii(server)),
                            ("error_kind", verified_str("rpc")),
                        ],
                    )
                    .await;
                    continue;
                }
            };
            let server = match resolve_live_resource_server_name(registry, server).await {
                Ok(server) => server,
                Err(ResourceServerLookupError::NotRegistered)
                | Err(ResourceServerLookupError::NotConnected { .. })
                | Err(ResourceServerLookupError::NoResources { .. })
                | Err(ResourceServerLookupError::Ambiguous { .. }) => {
                    emit(
                        bus,
                        LIST_MCP_RESOURCES_FAILED,
                        &[
                            ("_PROTO_server_name", pii(server)),
                            ("error_kind", verified_str("unsupported_capability")),
                        ],
                    )
                    .await;
                    continue;
                }
            };
            match resources.fetch(registry, &server, &client).await {
                Ok(list) => {
                    for r in list {
                        resources.push(&r, &server);
                    }
                }
                Err(_e) => {
                    // Isolate: emit the per-server failure telemetry + continue
                    // (do NOT fail the whole call). Mirrors the TS `catch` that
                    // logs via `logMCPError` and returns [] for that client
                    // (`ListMcpResourcesTool.ts:90-94`).
                    emit(
                        bus,
                        LIST_MCP_RESOURCES_FAILED,
                        &[
                            ("_PROTO_server_name", pii(&server)),
                            ("error_kind", verified_str("rpc")),
                        ],
                    )
                    .await;
                }
            }
        }

        let count = resources.host.len() as u64;
        emit(
            bus,
            LIST_MCP_RESOURCES_COMPLETED,
            &[
                (
                    "_PROTO_server_name",
                    pii(target_server.as_deref().unwrap_or("<all>")),
                ),
                ("count", verified_int(count)),
                (
                    "duration_ms",
                    verified_int(started.elapsed().as_millis() as u64),
                ),
            ],
        )
        .await;
        Ok(resources.finish(target_server))
    }
}

pub(crate) enum ResourceServerLookupError {
    NotRegistered,
    NotConnected {
        raw_name: String,
    },
    NoResources {
        raw_name: String,
    },
    Ambiguous {
        requested: String,
        candidates: Vec<String>,
    },
}

fn is_shared_registry_entry(table_key: &str, state: &mcp::McpConnectionState) -> bool {
    table_key == state.config().name
}

fn ambiguous_resource_server_message(requested: &str, candidates: &[String]) -> String {
    format!(
        "MCP server name {requested:?} is ambiguous; matching servers: {}",
        candidates.join(", ")
    )
}

/// Resolve `requested` to a raw server name when the registry currently holds a
/// `Connected` or `Cached` entry that declares `capabilities.resources`.
pub(crate) async fn resolve_resource_server_name(
    registry: &McpRegistry,
    requested: &str,
) -> Result<String, ResourceServerLookupError> {
    use mcp::McpConnectionState;
    let conns = registry.connections.read().await;
    if let Some(state) = conns.get(requested) {
        if is_shared_registry_entry(requested, state) {
            return match state {
                McpConnectionState::Connected {
                    config,
                    capabilities,
                    ..
                }
                | McpConnectionState::Cached {
                    config,
                    capabilities,
                    ..
                } if capabilities.resources => Ok(config.name.clone()),
                McpConnectionState::Connected { config, .. }
                | McpConnectionState::Cached { config, .. } => {
                    Err(ResourceServerLookupError::NoResources {
                        raw_name: config.name.clone(),
                    })
                }
                _ => Err(ResourceServerLookupError::NotConnected {
                    raw_name: requested.to_string(),
                }),
            };
        }
    }

    let requested_normalized = mcp::normalization::normalize_name_for_mcp(requested);
    let mut matches = conns
        .iter()
        .filter_map(|(table_key, state)| {
            if !is_shared_registry_entry(table_key, state) {
                return None;
            }
            let raw_name = state.config().name.as_str();
            if mcp::normalization::normalize_name_for_mcp(raw_name) != requested_normalized {
                return None;
            }
            Some((
                raw_name.to_string(),
                match state {
                    McpConnectionState::Connected {
                        config,
                        capabilities,
                        ..
                    }
                    | McpConnectionState::Cached {
                        config,
                        capabilities,
                        ..
                    } if capabilities.resources => Ok(config.name.clone()),
                    McpConnectionState::Connected { config, .. }
                    | McpConnectionState::Cached { config, .. } => {
                        Err(ResourceServerLookupError::NoResources {
                            raw_name: config.name.clone(),
                        })
                    }
                    _ => Err(ResourceServerLookupError::NotConnected {
                        raw_name: raw_name.to_string(),
                    }),
                },
            ))
        })
        .collect::<Vec<_>>();
    matches.sort_by(|a, b| a.0.cmp(&b.0));
    match matches.len() {
        0 => Err(ResourceServerLookupError::NotRegistered),
        1 => matches.pop().unwrap().1,
        _ => Err(ResourceServerLookupError::Ambiguous {
            requested: requested.to_string(),
            candidates: matches.into_iter().map(|(name, _)| name).collect(),
        }),
    }
}

/// After a lazy dial, re-check the CURRENT registry state for `requested` and
/// return its raw server name only when it is live `Connected` and still
/// advertises resources.
async fn resolve_live_resource_server_name(
    registry: &McpRegistry,
    requested_raw: &str,
) -> Result<String, ResourceServerLookupError> {
    use mcp::McpConnectionState;
    let conns = registry.connections.read().await;
    let Some(state) = conns.get(requested_raw) else {
        return Err(ResourceServerLookupError::NotRegistered);
    };
    if !is_shared_registry_entry(requested_raw, state) {
        return Err(ResourceServerLookupError::NotRegistered);
    }
    match state {
        McpConnectionState::Connected {
            config,
            capabilities,
            ..
        } if capabilities.resources => Ok(config.name.clone()),
        McpConnectionState::Connected { config, .. } => {
            Err(ResourceServerLookupError::NoResources {
                raw_name: config.name.clone(),
            })
        }
        _ => Err(ResourceServerLookupError::NotConnected {
            raw_name: requested_raw.to_string(),
        }),
    }
}

/// Names of every resource-capable `Connected` OR `Cached` MCP server in
/// `registry`, sorted for determinism (mirrors `snapshot`'s ordering). Used by
/// the all-servers `ListMcpResources` path to know which clients to fetch.
async fn resource_capable_server_names(registry: &McpRegistry) -> Vec<String> {
    use mcp::McpConnectionState;
    let conns = registry.connections.read().await;
    let mut names: Vec<String> = conns
        .iter()
        .filter_map(|(table_key, state)| {
            if !is_shared_registry_entry(table_key, state) {
                return None;
            }
            match state {
                McpConnectionState::Connected {
                    config,
                    capabilities,
                    ..
                }
                | McpConnectionState::Cached {
                    config,
                    capabilities,
                    ..
                } if capabilities.resources => Some(config.name.clone()),
                _ => None,
            }
        })
        .collect();
    names.sort();
    names
}

/// Shape one [`lingxi_core::host::McpResourceDto`] into the output row, adding the
/// `server` tag. In-tool JSON shaping (NOT a `traits` DTO widen) so the
/// frozen `McpResourceDto` is untouched. Field names mirror
/// `ListMcpResourcesTool.ts:26-34` (`uri`, `name`, `mimeType`, `server`); a
/// `None` `mime_type` is omitted (the TS field is `optional`).
fn tag_resource_with_server(r: &lingxi_core::host::McpResourceDto, server: &str) -> UJP {
    let mut fields = vec![
        ("uri".to_string(), r.uri.clone()),
        ("name".to_string(), r.name.clone()),
    ];
    if let Some(mime) = &r.mime_type {
        fields.push(("mimeType".to_string(), mime.as_str().into()));
    }
    fields.push(("server".to_string(), server.into()));
    source_object(fields)
}

// -- impl Tool for ReadMcpResourceTool ---------------------------------------

/// A stale resource is a recoverable result in the native model protocol.
/// Preserve the original URI, including any unpaired UTF-16 units.
fn missing_resource_result(uri: &UJP) -> ToolCallResult {
    let mut message = "Resource not found: ".encode_utf16().collect::<Vec<_>>();
    message.extend(uri.string_units("").expect("validated resource URI"));
    message.extend(
        concat!(
            " — it may have been deleted or the URI is stale. Re-run ListMcpResourcesTool ",
            "to refresh. If the URI is a directory resource, use ReadMcpResourceDirTool instead."
        )
        .encode_utf16(),
    );
    let error = source_text_units(message);
    ToolCallResult {
        data: source_object(vec![
            ("contents".into(), source_array(Vec::new())),
            ("error".into(), error.clone()),
        ]),
        model_content: Some(error),
        new_messages: vec![],
        context_modifier: None,
        is_error: false,
        mcp_meta: None,
        subagent_hooks_fired: false,
    }
}

#[async_trait]
impl Tool for ReadMcpResourceTool {
    fn name(&self) -> &str {
        READ_MCP_RESOURCE_TOOL_NAME
    }
    /// 2.1.206 tool-definition `searchHint` (byte-verified).
    fn search_hint(&self) -> Option<UJP> {
        Some("read a specific MCP resource by URI".into())
    }
    fn project_headless_wire(
        &self,
        bare: bool,
        options: &PromptOptions,
        definition: &mut lingxi_core::host::SourceToolWireDefinition,
    ) {
        project_resource_wire(self, bare, options, definition);
    }

    fn input_schema(&self) -> &UJP {
        &READ_MCP_RESOURCE_SCHEMA
    }
    fn input_repair_metadata(&self) -> ToolInputRepairMetadata {
        ToolInputRepairMetadata::Known {
            schema: ToolInputRepairSchema::Advertised,
            schema_provenance: ToolInputSchemaProvenance::GeneratedBuiltin,
            exempt_top_level_keys: None,
        }
    }
    fn is_enabled(&self, _: &ToolStaticContext) -> bool {
        true
    }
    fn max_result_size_chars(&self) -> usize {
        30_000
    }
    fn is_concurrency_safe(&self, _: &UJP) -> bool {
        true
    }
    fn is_read_only(&self, _: &UJP) -> bool {
        true
    }
    fn is_open_world(&self, _: &UJP) -> bool {
        true
    }
    fn interrupt_behavior(&self, _: &UJP) -> InterruptBehavior {
        InterruptBehavior::Cancel
    }

    async fn check_permissions(&self, _: &UJP, _: &ToolUseContext) -> PermissionResult {
        allow_mcp("read MCP resource")
    }

    async fn description(&self, _: &UJP, _: &DescriptionOptions) -> String {
        "Read a single resource from a registered MCP server by URI.".into()
    }
    async fn prompt(&self, _: &PromptOptions) -> UJP {
        "Use ReadMcpResourceTool to fetch an MCP resource's contents.".into()
    }

    async fn call(
        &self,
        input: UJP,
        ctx: ToolUseContext,
        _progress: ToolProgressSender,
    ) -> Result<ToolCallResult, ToolError> {
        if self.ctx.is_persistent_app_chat()
            || ctx.tool_execution_policy
                == lingxi_core::host::tool_invoker::ToolExecutionPolicy::LocalAppChat
        {
            return Err(ToolError::InvalidInput(
                "ReadMcpResourceTool does not support the inline Local App Chat profile".into(),
            ));
        }

        let started = Instant::now();
        let server_name = source_string_at(&input, "/server_name").ok_or_else(|| {
            ToolError::InvalidInput("ReadMcpResourceTool: missing or invalid server_name".into())
        })?;
        let uri = input
            .subprojection("/uri")
            .ok()
            .filter(|uri| uri.string_units("").is_some())
            .ok_or_else(|| {
                ToolError::InvalidInput("ReadMcpResourceTool: missing or invalid uri".into())
            })?;
        let uri_display = uri.string_at("").unwrap_or_default();
        let bus = &self.ctx.bus;
        emit(
            bus,
            READ_MCP_RESOURCE_STARTED,
            &[
                ("_PROTO_server_name", pii(&server_name)),
                ("_PROTO_resource_uri", pii(uri_display)),
            ],
        )
        .await;

        let registry = match self.ctx.mcp_registry.as_ref() {
            Some(r) => r,
            None => {
                emit(
                    bus,
                    READ_MCP_RESOURCE_FAILED,
                    &[
                        ("_PROTO_server_name", pii(&server_name)),
                        ("error_kind", verified_str("registry_unconfigured")),
                    ],
                )
                .await;
                return Err(ToolError::Internal(
                    "ReadMcpResourceTool: MCP registry not configured on this host".into(),
                ));
            }
        };

        let server_name = match resolve_resource_server_name(registry, &server_name).await {
            Ok(server_name) => server_name,
            Err(ResourceServerLookupError::NotRegistered) => {
                emit(
                    bus,
                    READ_MCP_RESOURCE_FAILED,
                    &[
                        ("_PROTO_server_name", pii(&server_name)),
                        ("error_kind", verified_str("server_not_registered")),
                    ],
                )
                .await;
                return Err(unknown_resource_server(registry, &server_name, self.name()).await);
            }
            Err(ResourceServerLookupError::NotConnected { raw_name }) => {
                emit(
                    bus,
                    READ_MCP_RESOURCE_FAILED,
                    &[
                        ("_PROTO_server_name", pii(&raw_name)),
                        ("error_kind", verified_str("server_not_connected")),
                    ],
                )
                .await;
                return Err(ToolError::InvalidInput(
                    format!("ReadMcpResourceTool: MCP server {raw_name:?} is not connected").into(),
                ));
            }
            Err(ResourceServerLookupError::NoResources { raw_name }) if headless_resources() => {
                return Err(ToolError::InvalidInput(
                    format!("Server \"{raw_name}\" does not support resources").into(),
                ));
            }
            Err(ResourceServerLookupError::NoResources { raw_name }) => {
                emit(
                    bus,
                    READ_MCP_RESOURCE_FAILED,
                    &[
                        ("_PROTO_server_name", pii(&raw_name)),
                        ("error_kind", verified_str("unsupported_capability")),
                    ],
                )
                .await;
                return Err(ToolError::InvalidInput(
                    format!(
                        "ReadMcpResourceTool: MCP server {raw_name:?} does not support resources"
                    )
                    .into(),
                ));
            }
            Err(ResourceServerLookupError::Ambiguous {
                requested,
                candidates,
            }) => {
                emit(
                    bus,
                    READ_MCP_RESOURCE_FAILED,
                    &[
                        ("_PROTO_server_name", pii(&requested)),
                        ("error_kind", verified_str("ambiguous_server_name")),
                    ],
                )
                .await;
                return Err(ToolError::InvalidInput(
                    format!(
                        "ReadMcpResourceTool: {}",
                        ambiguous_resource_server_message(&requested, &candidates)
                    )
                    .into(),
                ));
            }
        };

        let client = match registry.ensure_connected_client(&server_name).await {
            Ok(c) => c,
            Err(e) => {
                emit(
                    bus,
                    READ_MCP_RESOURCE_FAILED,
                    &[
                        ("_PROTO_server_name", pii(&server_name)),
                        ("_PROTO_resource_uri", pii(uri_display)),
                        ("error_kind", verified_str("rpc")),
                    ],
                )
                .await;
                return Err(ToolError::Io(
                    format!("ReadMcpResourceTool: server {server_name:?} read_resource error: {e}")
                        .into(),
                ));
            }
        };
        let server_name = match resolve_live_resource_server_name(registry, &server_name).await {
            Ok(server_name) => server_name,
            Err(ResourceServerLookupError::NotRegistered) => {
                emit(
                    bus,
                    READ_MCP_RESOURCE_FAILED,
                    &[
                        ("_PROTO_server_name", pii(&server_name)),
                        ("error_kind", verified_str("server_not_registered")),
                    ],
                )
                .await;
                return Err(unknown_resource_server(registry, &server_name, self.name()).await);
            }
            Err(ResourceServerLookupError::NotConnected { raw_name }) => {
                emit(
                    bus,
                    READ_MCP_RESOURCE_FAILED,
                    &[
                        ("_PROTO_server_name", pii(&raw_name)),
                        ("error_kind", verified_str("server_not_connected")),
                    ],
                )
                .await;
                return Err(ToolError::InvalidInput(
                    format!("ReadMcpResourceTool: MCP server {raw_name:?} is not connected").into(),
                ));
            }
            Err(ResourceServerLookupError::NoResources { raw_name }) if headless_resources() => {
                return Err(ToolError::InvalidInput(
                    format!("Server \"{raw_name}\" does not support resources").into(),
                ));
            }
            Err(ResourceServerLookupError::NoResources { raw_name }) => {
                emit(
                    bus,
                    READ_MCP_RESOURCE_FAILED,
                    &[
                        ("_PROTO_server_name", pii(&raw_name)),
                        ("error_kind", verified_str("unsupported_capability")),
                    ],
                )
                .await;
                return Err(ToolError::InvalidInput(
                    format!(
                        "ReadMcpResourceTool: MCP server {raw_name:?} does not support resources"
                    )
                    .into(),
                ));
            }
            Err(ResourceServerLookupError::Ambiguous {
                requested,
                candidates,
            }) => {
                emit(
                    bus,
                    READ_MCP_RESOURCE_FAILED,
                    &[
                        ("_PROTO_server_name", pii(&requested)),
                        ("error_kind", verified_str("ambiguous_server_name")),
                    ],
                )
                .await;
                return Err(ToolError::InvalidInput(
                    format!(
                        "ReadMcpResourceTool: {}",
                        ambiguous_resource_server_message(&requested, &candidates)
                    )
                    .into(),
                ));
            }
        };

        // MCP-5d: read the FULL multi-content `contents[]` array, carrying
        // `mimeType`, distinguishing text from base64 blobs, persisting decoded
        // blobs to disk under a project-local tool-results dir, and surfacing
        // `blobSavedTo` paths. Mirrors `ReadMcpResourceTool.ts:95-143`.
        let output_dir = self.ctx.tool_results_dir();
        let read = if headless_resources() {
            client.read_resource_rich_detailed(&uri, &output_dir).await
        } else {
            client.read_resource_rich(&uri, &output_dir).await
        };
        match read {
            Ok(contents) => {
                let bytes_approx = serde_json::to_vec(&contents)
                    .map(|v| v.len() as u64)
                    .unwrap_or(0);
                emit(
                    bus,
                    READ_MCP_RESOURCE_COMPLETED,
                    &[
                        ("_PROTO_server_name", pii(&server_name)),
                        ("_PROTO_resource_uri", pii(uri_display)),
                        ("bytes", verified_int(bytes_approx)),
                        (
                            "duration_ms",
                            verified_int(started.elapsed().as_millis() as u64),
                        ),
                    ],
                )
                .await;
                Ok(ToolCallResult {
                    // Output shape mirrors `ReadMcpResourceTool.ts` `outputSchema`
                    // `{ contents: [{uri, mimeType?, text?, blobSavedTo?}] }`,
                    // wrapped with the existing `{server_name, uri}` envelope the
                    // Rust tool surfaces.
                    data: source_object(vec![
                        ("server_name".into(), server_name.into()),
                        ("uri".into(), uri),
                        ("contents".into(), serialized_source_projection(&contents)),
                    ]),
                    model_content: None,
                    new_messages: vec![],
                    context_modifier: None,
                    is_error: false,
                    mcp_meta: None,
                    subagent_hooks_fired: false,
                })
            }
            Err(e) => {
                emit(
                    bus,
                    READ_MCP_RESOURCE_FAILED,
                    &[
                        ("_PROTO_server_name", pii(&server_name)),
                        ("_PROTO_resource_uri", pii(uri_display)),
                        ("error_kind", verified_str("rpc")),
                    ],
                )
                .await;
                if let Some(remote) = e.remote_rpc_error() {
                    // ResourceNotFound and InvalidParams both signal a stale URI.
                    if matches!(remote.code, -32002 | -32602) {
                        return Ok(missing_resource_result(&uri));
                    }
                    return Err(ToolError::Io(source_text_units(
                        remote.message.code_units().to_vec(),
                    )));
                }
                let detail = e.source_diagnostic().unwrap_or_else(|| {
                    format!("ReadMcpResourceTool: server {server_name:?} read_resource error: {e}")
                        .into()
                });
                Err(ToolError::Io(detail))
            }
        }
    }
}

// -- Per-tool wire-entry builder (Batch 3) -----------------------------------

/// Build one [`MCPTool`] per-tool wire entry for EVERY `Connected` server,
/// grouped by [`McpConnectionId`] so the engine can register them through
/// [`tool_api::ToolRegistry::register_mcp_tools`] (and drop them en masse on
/// disconnect via the matching `conn_id`).
///
/// For each `Connected` server we map each [`lingxi_core::host::McpToolDto`] →
/// `Arc::new(MCPTool::new_for_tool(ctx, dto.full_name, dto.description,
/// dto.input_schema, dto.search_hint, dto.always_load,
/// dto.requires_user_interaction))`. The resulting tool's wire `name()` is the real
/// `mcp__<server>__<tool>` FQN, its `input_schema()` is the server's own
/// `inputSchema`, and its `description()`/`prompt()` is the server's
/// (truncated) description — so the model addresses it by name with the
/// server schema's payload, and dispatch routes back through the same
/// connection's `McpClient::call_tool`. Mirrors claude-code's
/// `fetchToolsForClient` building one `Tool` per server tool
/// (`services/mcp/client.ts:1766-1990`).
///
/// Placed here (in `tool-mcp`, which already deps both `mcp` and `tool-api`)
/// rather than in the `mcp` crate, to keep `mcp` free of a `tool-api`
/// dependency. Reads the registry's `pub connections` state-map directly (the
/// same accessor the existing `snapshot` walks).
///
/// ## The MCP-resource trio
///
/// `ListMcpResourcesTool`, `ReadMcpResourceTool` and `ReadMcpResourceDirTool`
/// are NOT base-list tools. 2.1.238's `getTools` (`iJ`) strips all three out by
/// name (`let r=new Set([K8.name,Z8.name,Yme.name,Ky])`, `cc-238.js @230759264`)
/// and the discovery round pushes them into this MCP partition only when a
/// CONNECTED server declares `capabilities.resources`:
///
/// ```text
/// if(n.some((l)=>l.type==="connected"&&!!l.capabilities?.resources)){
///   if(![K8,Z8].some((c)=>o.some((u)=>il(u,c.name))))o.push(K8,Z8,Yme)}
/// ```
///
/// (`cc-238.js @225994181`; the dial-round site at `@243875044` carries the same
/// once-only `k` latch this function's `resource_tools_pushed` reproduces). A
/// session with zero resource-capable MCP servers therefore no longer ships
/// three unusable tool schemas in every request's `tools` array.
pub fn configured_permission_ceiling(
    config: &mcp::McpServerConfig,
    tool_name: &str,
) -> Option<lingxi_core::host::McpPermissionCeiling> {
    // Native `permission_policy` declarations create rules only at their
    // eligible host/scope seam. Treating them as metadata ceilings changes
    // local sessions and prevents remote bypass exemptions from taking effect.
    configured_organization_max_permission(config, tool_name)
}

fn max_permission_from_ceiling(
    ceiling: lingxi_core::host::McpPermissionCeiling,
) -> McpToolMaxPermission {
    match ceiling {
        lingxi_core::host::McpPermissionCeiling::Allow => McpToolMaxPermission::Allow,
        lingxi_core::host::McpPermissionCeiling::Ask => McpToolMaxPermission::Ask,
        lingxi_core::host::McpPermissionCeiling::Deny => McpToolMaxPermission::Blocked,
    }
}

/// Resolve the organization-side MCP ceiling used by Native
/// `effectiveMaxPermission`. `tool_permissions` is the host's normalized org
/// map (Native's `jt(tools[].org_max_permission)` producer); per-tool
/// `permission_policy` is a local rule and is intentionally excluded.
pub fn configured_organization_max_permission(
    config: &mcp::McpServerConfig,
    tool_name: &str,
) -> Option<lingxi_core::host::McpPermissionCeiling> {
    let mut ceiling = config.tool_permissions.get(tool_name).copied();
    for configured in config
        .tools
        .iter()
        .filter(|configured| configured.name == tool_name)
    {
        if let Some(org_ceiling) = configured.org_max_permission {
            ceiling = Some(ceiling.map_or(org_ceiling, |current| current.strictest(org_ceiling)));
        }
    }
    ceiling
}

pub async fn build_registered_mcp_tools(
    registry: &McpRegistry,
    ctx: tool_api::BuiltinToolContext,
) -> Vec<(lingxi_core::types::McpConnectionId, Vec<Arc<dyn Tool>>)> {
    use mcp::McpConnectionState;

    let conns = mcp::tool_policy::catalog_snapshot_with_permission_policies(
        registry,
        ctx.permission_gate.as_deref(),
    )
    .await;
    let mut out: Vec<(lingxi_core::types::McpConnectionId, Vec<Arc<dyn Tool>>)> = Vec::new();
    // Oracle `k` in the dial round at `cc-238.js @243875044`
    // (`if(fe.capabilities?.resources&&!k)k=!0,ne=[...ne,K8,Z8,Yme]`): the three
    // resource tools are pushed ONCE, onto the first connected server that
    // declares `capabilities.resources`.
    let mut resource_tools_pushed = false;
    for (table_key, state) in conns.iter() {
        // §11 Stage 2 (LingXi discovery cache): a `Cached` server was served
        // from disk with NO transport dialed yet — its catalog fields mirror
        // `Connected`'s exactly (see `McpConnectionState::Cached`'s doc), so
        // it builds the SAME per-tool wire entries here. Dispatch (`MCPTool::
        // call` → `call_tool_with_auth_retry`) lazily dials it on first
        // invocation; a `Cached` server that never appeared here would be
        // hidden from the model entirely, defeating the point of caching it.
        if let McpConnectionState::Connected {
            config,
            connection_id,
            capabilities,
            tools,
            ..
        }
        | McpConnectionState::Cached {
            config,
            connection_id,
            capabilities,
            tools,
            ..
        } = state
        {
            // Shared/session tool registration is keyed by the raw server name.
            // Agent-scoped entries live under a synthetic table key and are
            // surfaced only by the dedicated bound-key builder path.
            if table_key != &config.name {
                continue;
            }
            let mut handles: Vec<Arc<dyn Tool>> = tools
                .iter()
                .filter(|dto| mcp::tool_policy::visible_to_model(dto))
                // Native 2.1.318 `Qj` (@266988106) removes organization-
                // blocked tools from the model catalog. `permission_policy`
                // declarations are not organization metadata ceilings.
                .filter(|dto| {
                    configured_organization_max_permission(config, &dto.tool_name)
                        != Some(McpPermissionCeiling::Deny)
                })
                .map(|dto| {
                    let tool = MCPTool::new_for_tool(
                        ctx.clone(),
                        dto.full_name.clone(),
                        dto.description.clone(),
                        dto.input_schema.clone(),
                        dto.output_schema.clone(),
                        None,
                        dto.search_hint.clone(),
                        config.always_load || dto.always_load.unwrap_or(false),
                        dto.requires_user_interaction,
                    )
                    .with_output_schema_parser_handle(
                        registry.output_schema_parser_handle(table_key, &dto.full_name),
                    )
                    .with_bound_server_key(table_key.clone())
                    .with_server_provenance(config)
                    .with_capability_identity(
                        tool_api::McpToolIdentity::from_config_tool(config, dto),
                    );
                    let tool = if let Some(ceiling) =
                        configured_permission_ceiling(config, &dto.tool_name)
                    {
                        tool.with_mcp_permission_ceiling(ceiling)
                    } else {
                        tool
                    };
                    let tool = if let Some(ceiling) =
                        configured_organization_max_permission(config, &dto.tool_name)
                    {
                        tool.with_organization_max_permission(ceiling)
                    } else {
                        tool
                    };
                    let tool = tool.with_mcp_role(
                        (config.metadata.role == Some(mcp::McpServerRole::Comms))
                            .then(|| "comms".to_string()),
                    );
                    Arc::new(tool) as Arc<dyn Tool>
                })
                .collect();
            if capabilities.resources && !resource_tools_pushed {
                resource_tools_pushed = true;
                handles.push(Arc::new(ListMcpResourcesTool::new(ctx.clone())));
                handles.push(Arc::new(ReadMcpResourceTool::new(ctx.clone())));
                handles.push(Arc::new(
                    crate::read_mcp_resource_dir::ReadMcpResourceDirTool::new(ctx.clone()),
                ));
            }
            out.push((*connection_id, handles));
        }
    }
    out
}

#[cfg(test)]
fn source_fixture(value: &Value) -> UJP {
    UJP::from_serde_value(value).expect("ordinary test fixture is representable as source JSON")
}

#[cfg(test)]
fn source_field_json(value: &UJP, pointer: &str) -> Option<String> {
    value.subprojection(pointer).ok()?.to_json_string().ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap as StdHashMap;

    fn fixture_json(source: &str) -> UJP {
        UJP::parse(source).expect("test JSON source is valid")
    }

    #[tokio::test]
    async fn headless_list_preserves_host_rows_and_isolates_provider_formats() {
        fn result() -> ToolCallResult {
            let mut list = ResourceList::new();
            for uri in ["ui://app/panel", "file:///example"] {
                list.push(
                    &lingxi_core::host::McpResourceDto {
                        name: "example".into(),
                        uri: uri.into(),
                        description: Some("a file".into()),
                        mime_type: None,
                        meta: None,
                    },
                    "local",
                );
            }
            list.finish(None)
        }
        let ordinary = result();
        assert!(ordinary.model_content.is_none());
        let native = scope_resource_list(true, async {
            assert!(scope_resource_list(false, async { result() })
                .await
                .model_content
                .is_none());
            result()
        })
        .await;
        assert_eq!(native.data, ordinary.data);
        assert_eq!(native.data.array_len("/resources"), Some(2));
        assert_eq!(
            native.model_content.unwrap().string_at(""),
            Some(
                r#"[{"name":"example","uri":"file:///example","description":"a file","server":"local"}]"#
            )
        );
        assert!(result().model_content.is_none());
    }

    #[test]
    fn headless_resource_alias_is_validated_before_local_dispatch() {
        let list = LIST_MCP_RESOURCES_TOOL_NAME;
        let read = READ_MCP_RESOURCE_TOOL_NAME;
        let dir = crate::read_mcp_resource_dir::READ_MCP_RESOURCE_DIR_TOOL_NAME;
        let original = fixture_json(r#"{"server":"one","uri":"fixture://\ud800"}"#);
        let mapped = headless_resource_input(read, &original).unwrap().unwrap();
        assert_eq!(mapped.string_at("/server_name"), Some("one"));
        assert!(!mapped.contains_property("server"));
        assert_eq!(mapped.string_units("/uri"), original.string_units("/uri"));
        assert_eq!(original.string_at("/server"), Some("one"));
        assert!(headless_resource_input(dir, &original).unwrap().is_none());
        assert!(headless_resource_input(list, &fixture_json("{}"))
            .unwrap()
            .is_none());
        assert!(headless_resource_input(read, &fixture_json("{}")).is_err());
        for raw in [
            r#"{"server":null}"#,
            r#"{"server":"one","server_name":"two"}"#,
            r#"{"server_name":"one"}"#,
        ] {
            assert!(headless_resource_input(list, &fixture_json(raw)).is_err());
        }
        assert!(headless_resource_schema("mcp__fixture__read").is_none());
        assert!(LIST_MCP_RESOURCES_SCHEMA
            .at_pointer("/properties/server_name")
            .is_some());
        assert!(READ_MCP_RESOURCE_SCHEMA
            .at_pointer("/properties/server")
            .is_none());
        for name in [list, read, dir] {
            let schema = headless_resource_schema(name).unwrap();
            assert!(schema.to_json_string().unwrap().starts_with(r#"{"$schema":"https://json-schema.org/draft/2020-12/schema","type":"object","properties":{"server":{"description":"#));
            assert!(schema.at_pointer("/properties/server_name").is_none());
        }
    }

    #[tokio::test]
    async fn native_322_mcp_description_budgets_reach_loaded_wire() {
        // The live 2.1.322 oracle observes 4,096 and 16,384 UTF-16 units
        // before the same 13-unit suffix. Discovery must retain the source.
        let description = format!("{}😀{}", "a".repeat(4095), "z".repeat(17_000));
        let tool: Arc<dyn Tool> = Arc::new(MCPTool::new_for_tool(
            tool_api::test_support::ctx_for_file_tools(
                tool_api::test_support::make_dummy_fs(),
                Arc::new(telemetry::AnalyticsBus::new()),
                vec![std::path::PathBuf::from("/tmp")],
            ),
            "mcp__wire_audit__echo".into(),
            description.clone().into(),
            fixture_json(r#"{"type":"object"}"#),
            None,
            None,
            None,
            false,
            false,
        ));
        assert_eq!(
            tool.description(
                &fixture_json("{}"),
                &DescriptionOptions {
                    is_non_interactive_session: true
                },
            )
            .await,
            description,
        );
        let options = PromptOptions::default();
        let inline = tool_api::wire::tool_to_wire(tool.as_ref(), &options).await;
        assert_eq!(
            inline.description.string_at(""),
            Some(format!("{}… [truncated]", "a".repeat(4095)).as_str())
        );
        let expected = format!("{}😀{}… [truncated]", "a".repeat(4095), "z".repeat(12_287));
        let deferred = tool_api::wire::tool_to_wire_deferred(tool.as_ref(), &options, true).await;
        assert_eq!(deferred.description.string_at(""), Some(expected.as_str()));
        assert!(deferred.defer_loading);

        let tools = vec![tool];
        let state =
            tool_api::defer::DeferralState::new(tool_api::defer::ToolSearchMode::Enabled, false);
        state.mark_loaded(["mcp__wire_audit__echo".to_owned()]);
        let mut wire = vec![inline.clone()];
        tool_api::wire::apply_defer_loading(&mut wire, &tools, &state);
        assert!(wire[0].defer_loading);
        assert_eq!(wire[0].description, inline.description);
        // A registered Mod's replacement remains authoritative across loading.
        let mut overridden = vec![inline];
        overridden[0].description = "custom Mod description".into();
        tool_api::wire::apply_defer_loading(&mut overridden, &tools, &state);
        assert_eq!(
            overridden[0].description.string_at(""),
            Some("custom Mod description")
        );
    }

    #[tokio::test]
    async fn mcp_output_parser_requires_a_bound_plan_when_a_schema_exists() {
        let input = fixture_json(r#"{"x":1}"#);
        let schema = fixture_json(r#"{"type":"object"}"#);
        let make_tool = |output_schema| {
            MCPTool::new_for_tool(
                tool_api::test_support::ctx_for_file_tools(
                    tool_api::test_support::make_dummy_fs(),
                    std::sync::Arc::new(telemetry::AnalyticsBus::new()),
                    vec![std::path::PathBuf::from("/tmp")],
                ),
                "mcp__srv__tool".into(),
                "description".into(),
                fixture_json(r#"{"type":"object"}"#),
                output_schema,
                None,
                None,
                true,
                false,
            )
        };

        let schema_less = make_tool(None);
        assert_eq!(schema_less.parse_output(&input).await.unwrap(), input);

        let schema_bearing = make_tool(Some(schema));
        assert!(matches!(
            schema_bearing.parse_output(&input).await,
            Err(ToolError::InvalidInput(_))
        ));
    }

    /// MCP results persist above the folded 50 000 threshold.
    ///
    /// claude-code's MCP factory (2.1.220 BIN off 232139111) is
    ///   `maxResultSizeChars: N ? Math.min(L, gor) : Gar.maxResultSizeChars`
    ///   `persistenceThresholdCeiling: N ? gor : void 0`
    /// where `N` is "the server declared its own output cap", `L` is that cap,
    /// `gor = 500000`, and the generic MCP descriptor `Gar` declares
    /// `maxResultSizeChars: 1e5` (BIN off 231406237).
    ///
    /// `MCPTool` models no server-declared cap, so `N` is always FALSE here:
    /// the raw threshold is `Gar`'s 100 000 and the ceiling stays unset, which
    /// selects the `AKr = 50000` default. `M0u`'s fold
    /// (`Math.min(raw, ceiling ?? 50000)`) therefore yields 50 000.
    ///
    /// Deliberately NOT `max_result_size_chars()` (30 000 here): that is the
    /// truncation cap, a different oracle field. Reusing it would persist MCP
    /// output 20 000 chars earlier than claude does.
    #[test]
    fn mcp_persistence_threshold_folds_to_the_akr_default() {
        let tool = MCPTool::new(tool_api::test_support::ctx_for_file_tools(
            tool_api::test_support::make_dummy_fs(),
            std::sync::Arc::new(telemetry::AnalyticsBus::new()),
            vec![std::path::PathBuf::from("/tmp")],
        ));
        assert_eq!(
            tool.persistence_threshold(),
            Some(100_000),
            "raw declared value is Gar.maxResultSizeChars = 1e5"
        );
        assert_eq!(
            tool.persistence_threshold_ceiling(),
            None,
            "no server-declared cap => ceiling unset => AKr default applies"
        );
        assert_ne!(
            tool.persistence_threshold(),
            Some(tool.max_result_size_chars()),
            "persistence threshold must NOT be the truncation cap"
        );
    }

    /// §27b's LOAD-BEARING half: the oracle's MCP factory
    /// `checkPermissions` raises an ASK for a tool carrying
    /// `_meta.anthropic/requiresUserInteraction`
    /// (`if(Ee)return{behavior:"ask",message:"MCPTool requires permission.",
    /// suggestions:[],suppressAlwaysAllowRule:!0}`, @182520945).
    ///
    /// Without it the §27b dialog change is unreachable: `MCPTool` allowed
    /// EVERY call outright, so no permission prompt was ever built and the
    /// suppressed "Yes, allow always" row had no dialog to be missing from.
    /// The bit alone (asserted by the sibling test) does not prove this.
    #[tokio::test]
    async fn requires_user_interaction_raises_the_factory_ask() {
        let ctx = || {
            tool_api::test_support::ctx_for_file_tools(
                tool_api::test_support::make_dummy_fs(),
                std::sync::Arc::new(telemetry::AnalyticsBus::new()),
                vec![std::path::PathBuf::from("/tmp")],
            )
        };
        let use_ctx = tool_api::test_support::fresh_ctx();

        let interactive = MCPTool::new_for_tool(
            ctx(),
            "mcp__srv__interactive".into(),
            "d".into(),
            source_fixture(&serde_json::json!({})),
            None,
            None,
            None,
            false,
            true,
        );
        let decision = interactive
            .check_permissions(&source_fixture(&serde_json::json!({})), &use_ctx)
            .await;
        let PermissionResult::Ask { reason, prompt, .. } = decision else {
            panic!("a requiresUserInteraction tool must ASK, got: {decision:?}");
        };
        assert!(prompt
            .message
            .string_at("")
            .is_some_and(|message| message.contains("requires approval")));
        assert_eq!(prompt.options, vec!["Allow once", "Deny"]);
        assert!(
            matches!(&reason, PermissionDecisionReason::PermissionPromptTool { tool_name } if tool_name == "mcp__srv__interactive"),
            "unexpected reason: {reason:?}"
        );

        // A plain MCP tool is unaffected — the passthrough/allow arm stands.
        let plain = MCPTool::new_for_tool(
            ctx(),
            "mcp__srv__plain".into(),
            "d".into(),
            source_fixture(&serde_json::json!({})),
            None,
            None,
            None,
            false,
            false,
        );
        assert!(matches!(
            plain
                .check_permissions(&source_fixture(&serde_json::json!({})), &use_ctx)
                .await,
            PermissionResult::Allow { .. }
        ));
    }

    #[tokio::test]
    async fn configured_ceiling_reaches_the_tool_permission_gate() {
        let ctx = tool_api::test_support::ctx_for_file_tools(
            tool_api::test_support::make_dummy_fs(),
            Arc::new(telemetry::AnalyticsBus::new()),
            vec![std::path::PathBuf::from("/tmp")],
        );
        let tool = MCPTool::new_for_tool(
            ctx,
            "mcp__srv__blocked".into(),
            "blocked".into(),
            source_fixture(&json!({"type": "object"})),
            None,
            None,
            None,
            false,
            false,
        )
        .with_mcp_permission_ceiling(lingxi_core::host::McpPermissionCeiling::Deny);
        assert!(matches!(
            tool.check_permissions(
                &source_fixture(&serde_json::json!({})),
                &tool_api::test_support::fresh_ctx()
            )
            .await,
            PermissionResult::Deny { .. }
        ));
    }

    /// §27b: `MCPTool::new_for_tool`'s `requires_user_interaction` param must
    /// override the `Tool` trait's `false` default (`tool-api/src/tool_trait.rs`)
    /// — oracle `requiresUserInteraction(){return Ee}` (@182520425), where
    /// `Ee` is the same per-tool `_meta.anthropic/requiresUserInteraction` bit.
    #[test]
    fn requires_user_interaction_reflects_the_per_tool_bit() {
        let ctx = || {
            tool_api::test_support::ctx_for_file_tools(
                tool_api::test_support::make_dummy_fs(),
                std::sync::Arc::new(telemetry::AnalyticsBus::new()),
                vec![std::path::PathBuf::from("/tmp")],
            )
        };
        let plain = MCPTool::new_for_tool(
            ctx(),
            "mcp__srv__plain".into(),
            "d".into(),
            source_fixture(&serde_json::json!({})),
            None,
            None,
            None,
            false,
            false,
        );
        assert!(!plain.requires_user_interaction());

        let interactive = MCPTool::new_for_tool(
            ctx(),
            "mcp__srv__interactive".into(),
            "d".into(),
            source_fixture(&serde_json::json!({})),
            None,
            None,
            None,
            false,
            true,
        );
        assert!(interactive.requires_user_interaction());

        // The generic dispatcher (no bound per-tool DTO) is not marked
        // interactive — it has no single tool's `_meta` to read.
        assert!(!MCPTool::new(ctx()).requires_user_interaction());
    }

    #[test]
    fn parse_full_name_happy() {
        let (s, t) = parse_full_name("mcp__filesystem__read").unwrap();
        assert_eq!(s, "filesystem");
        assert_eq!(t, "read");
    }

    #[test]
    fn parse_full_name_tool_with_embedded_underscores() {
        let (s, t) = parse_full_name("mcp__fs__read_file").unwrap();
        assert_eq!(s, "fs");
        assert_eq!(t, "read_file");
        let (s2, t2) = parse_full_name("mcp__a__b__c").unwrap();
        assert_eq!(s2, "a");
        assert_eq!(t2, "b__c");
    }

    #[test]
    fn parse_full_name_rejects_missing_prefix() {
        let err = parse_full_name("filesystem__read").unwrap_err();
        match err {
            ToolError::InvalidInput(s) => {
                assert!(s
                    .string_at("")
                    .unwrap()
                    .contains("does not match mcp__<server>__<tool> pattern"));
            }
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn empty_schema_decodes_json_encoded_argument_types() {
        let schema = fixture_json("{}");
        for (input, expected) in [
            (r#""[1,2]""#, "[1,2]"),
            (r#""42""#, "42"),
            (r#""true""#, "true"),
            ("[1,2]", "[1,2]"),
        ] {
            let output = normalize_empty_schema_arguments(Some(&schema), fixture_json(input));
            assert_eq!(output.to_json_string().unwrap(), expected);
        }
    }

    #[test]
    fn empty_schema_preserves_invalid_json_and_nonempty_schema_strings() {
        let empty_schema = fixture_json("{}");
        let invalid =
            normalize_empty_schema_arguments(Some(&empty_schema), fixture_json(r#""not-json""#));
        assert_eq!(invalid.to_json_string().unwrap(), r#""not-json""#);

        let object_schema = fixture_json(r#"{"type":"object","properties":{}}"#);
        let unchanged =
            normalize_empty_schema_arguments(Some(&object_schema), fixture_json(r#""[1,2]""#));
        assert_eq!(unchanged.to_json_string().unwrap(), r#""[1,2]""#);
    }

    #[test]
    fn empty_schema_decode_preserves_lone_utf16_from_json_encoded_input() {
        let empty_schema = fixture_json("{}");
        let decoded =
            normalize_empty_schema_arguments(Some(&empty_schema), fixture_json(r#""\ud800""#));
        assert_eq!(decoded.string_units(""), Some(vec![0xd800]));
        assert_eq!(decoded.to_json_string().unwrap(), r#""\ud800""#);
    }

    #[test]
    fn parse_full_name_rejects_empty_server() {
        let err = parse_full_name("mcp____read").unwrap_err();
        match err {
            ToolError::InvalidInput(s) => assert!(s
                .string_at("")
                .unwrap()
                .contains("has empty server segment")),
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn parse_full_name_rejects_empty_tool() {
        let err = parse_full_name("mcp__fs__").unwrap_err();
        match err {
            ToolError::InvalidInput(s) => {
                assert!(s.string_at("").unwrap().contains("has empty tool segment"))
            }
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn parse_full_name_rejects_no_separator_after_server() {
        let err = parse_full_name("mcp__filesystem").unwrap_err();
        match err {
            ToolError::InvalidInput(s) => {
                assert!(s
                    .string_at("")
                    .unwrap()
                    .contains("does not match mcp__<server>__<tool> pattern"));
            }
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn auth_kind_stdio() {
        let spec = McpTransportSpec::Stdio {
            command: "x".into(),
            args: vec![],
            env: StdHashMap::new(),
        };
        assert_eq!(auth_kind_from_spec(&spec), ("stdio", "none"));
    }

    #[test]
    fn auth_kind_sse_with_oauth() {
        let spec = McpTransportSpec::Sse {
            url: "https://x".into(),
            headers: lingxi_core::host::McpHeaders::new(),
            headers_helper: None,
            oauth: Some(lingxi_core::host::McpOAuthConfigDto {
                client_id: Some("cid".into()),
                callback_port: Some(8080),
                auth_server_metadata_url: Some("https://m".into()),
                scopes: None,
                xaa: Some(false),
            }),
        };
        assert_eq!(auth_kind_from_spec(&spec), ("sse", "oauth"));
    }

    #[test]
    fn auth_kind_sse_headers_helper() {
        let spec = McpTransportSpec::Sse {
            url: "https://x".into(),
            headers: lingxi_core::host::McpHeaders::new(),
            headers_helper: Some("/usr/bin/h".into()),
            oauth: None,
        };
        assert_eq!(auth_kind_from_spec(&spec), ("sse", "headers_helper"));
    }

    #[test]
    fn auth_kind_sse_static_headers() {
        let mut h = lingxi_core::host::McpHeaders::new();
        h.insert("Authorization".into(), "Bearer x".into());
        let spec = McpTransportSpec::Sse {
            url: "https://x".into(),
            headers: h,
            headers_helper: None,
            oauth: None,
        };
        assert_eq!(auth_kind_from_spec(&spec), ("sse", "static_headers"));
    }

    #[test]
    fn auth_kind_http_with_oauth() {
        let spec = McpTransportSpec::Http {
            url: "https://x".into(),
            headers: lingxi_core::host::McpHeaders::new(),
            headers_helper: None,
            oauth: Some(lingxi_core::host::McpOAuthConfigDto {
                client_id: None,
                callback_port: None,
                auth_server_metadata_url: None,
                scopes: None,
                xaa: None,
            }),
        };
        assert_eq!(auth_kind_from_spec(&spec), ("http", "oauth"));
    }

    #[test]
    fn auth_kind_websocket_static_headers() {
        let mut h = lingxi_core::host::McpHeaders::new();
        h.insert("X-Token".into(), "abc".into());
        let spec = McpTransportSpec::WebSocket {
            url: "wss://x".into(),
            headers: h,
            headers_helper: None,
        };
        assert_eq!(auth_kind_from_spec(&spec), ("websocket", "static_headers"));
    }

    #[test]
    fn auth_kind_in_process() {
        let spec = McpTransportSpec::InProcess {
            registry_key: "k".into(),
        };
        assert_eq!(auth_kind_from_spec(&spec), ("inProcess", "none"));
    }

    #[test]
    fn tool_name_locks() {
        assert_eq!(MCP_TOOL_NAME, "MCP");
        assert_eq!(MCP_AUTH_TOOL_NAME, "McpAuth");
        assert_eq!(LIST_MCP_RESOURCES_TOOL_NAME, "ListMcpResourcesTool");
        assert_eq!(READ_MCP_RESOURCE_TOOL_NAME, "ReadMcpResourceTool");
        assert_eq!(MCP_TOOL_FULL_NAME_PREFIX, "mcp__");
        assert_eq!(MCP_TOOL_FULL_NAME_SEPARATOR, "__");
    }

    #[test]
    fn mcp_timeout_byte_locked_literal() {
        // Cross-crate byte-lock with M2-02b lingxi-code/crates/mcp/src/client.rs:489.
        let err = mcp::McpClientError::Timeout {
            server: "filesystem".into(),
            tool: "read".into(),
            secs: 60,
        };
        assert_eq!(
            err.to_string(),
            "MCP server \"filesystem\" tool \"read\" timed out after 60s"
        );
    }

    #[test]
    fn error_string_templates() {
        // Concrete-string skeletons for parity fixture.
        let s = format!(
            "MCPTool: full_name {:?} does not match mcp__<server>__<tool> pattern",
            "x"
        );
        assert_eq!(
            s,
            "MCPTool: full_name \"x\" does not match mcp__<server>__<tool> pattern"
        );
        let s = format!("MCPTool: MCP server {:?} is not registered", "fs");
        assert_eq!(s, "MCPTool: MCP server \"fs\" is not registered");
        let s = format!("McpAuthTool: MCP server {:?} is not registered", "fs");
        assert_eq!(s, "McpAuthTool: MCP server \"fs\" is not registered");
        let s = format!(
            "ListMcpResourcesTool: MCP server {:?} is not registered",
            "fs"
        );
        assert_eq!(
            s,
            "ListMcpResourcesTool: MCP server \"fs\" is not registered"
        );
        let s = format!(
            "ReadMcpResourceTool: MCP server {:?} is not registered",
            "fs"
        );
        assert_eq!(
            s,
            "ReadMcpResourceTool: MCP server \"fs\" is not registered"
        );
    }

    // -- build_mcp_meta passthrough (MCP Batch 6) ----------------------------

    #[test]
    fn build_mcp_meta_both_present_byte_faithful() {
        let meta = fixture_json(r#"{"anthropic/trace":"abc","nested":{"k":[1,2,3]}}"#);
        let structured = fixture_json(r#"{"rows":[{"id":7}],"total":1}"#);
        let out = build_mcp_meta(Some(meta), Some(structured)).expect("Some when present");
        assert_eq!(
            out.to_json_string().unwrap(),
            r#"{"_meta":{"anthropic/trace":"abc","nested":{"k":[1,2,3]}},"structuredContent":{"rows":[{"id":7}],"total":1}}"#
        );
    }

    #[test]
    fn build_mcp_meta_only_meta() {
        let meta = fixture_json(r#"{"x":1}"#);
        let out = build_mcp_meta(Some(meta), None).expect("Some when _meta present");
        assert_eq!(out.to_json_string().unwrap(), r#"{"_meta":{"x":1}}"#);
        assert!(!out.contains_property("structuredContent"));
    }

    #[test]
    fn build_mcp_meta_only_structured_content() {
        let structured = fixture_json(r#"{"y":2}"#);
        let out = build_mcp_meta(None, Some(structured)).expect("Some when present");
        assert_eq!(
            out.to_json_string().unwrap(),
            r#"{"structuredContent":{"y":2}}"#
        );
        assert!(!out.contains_property("_meta"));
    }

    #[test]
    fn build_mcp_meta_both_absent_is_none() {
        assert!(build_mcp_meta(None, None).is_none());
    }

    #[test]
    fn tag_resource_with_server_keeps_exact_uri_and_name_units() {
        let resource = lingxi_core::host::McpResourceDto {
            uri: fixture_json(r#""uri-\ud800""#),
            name: fixture_json(r#""name-\udfff""#),
            description: None,
            mime_type: None,
            meta: None,
        };
        let tagged = tag_resource_with_server(&resource, "server");
        assert_eq!(
            tagged.string_units("/uri"),
            Some(vec![
                b'u' as u16,
                b'r' as u16,
                b'i' as u16,
                b'-' as u16,
                0xd800,
            ])
        );
        assert_eq!(
            tagged.string_units("/name"),
            Some(vec![
                b'n' as u16,
                b'a' as u16,
                b'm' as u16,
                b'e' as u16,
                b'-' as u16,
                0xdfff,
            ])
        );
    }

    #[test]
    fn build_mcp_meta_preserves_explicit_null_and_lone_source_units() {
        let out = build_mcp_meta(Some(fixture_json("null")), None).expect("explicit null present");
        assert_eq!(out.to_json_string().unwrap(), r#"{"_meta":null}"#);

        let raw = fixture_json(r#"{"unknown":"\ud800","\udfff":1}"#);
        let out = build_mcp_meta(Some(raw), Some(fixture_json("null"))).unwrap();
        assert_eq!(
            out.to_json_string().unwrap(),
            r#"{"_meta":{"unknown":"\ud800","\udfff":1},"structuredContent":null}"#
        );
    }

    #[test]
    fn mcp_progress_event_data_keeps_source_message_projection() {
        let event = mcp::client::McpProgressEvent {
            progress: 3.0,
            total: Some(10.0),
            message: Some(fixture_json(r#""\ud800 halfway""#)),
        };
        let out = mcp_progress_event_data("srv", "tool", &event);
        assert_eq!(
            out.string_units("/progressMessage"),
            Some(vec![
                0xd800,
                b' ' as u16,
                b'h' as u16,
                b'a' as u16,
                b'l' as u16,
                b'f' as u16,
                b'w' as u16,
                b'a' as u16,
                b'y' as u16
            ])
        );
    }

    #[test]
    fn native_mcp_error_detail_flattens_text_and_resource_links_in_source_order() {
        let content = fixture_json(
            r#"[{"type":"text","text":"DETAIL_FIRST_\ud800"},{"type":"image","text":"IMAGE_EXTRA_TEXT"},{"type":"text","text":"DETAIL_SECOND"},{"type":"resource_link","name":"guide","uri":"mcp://guide","description":"available"},{"type":"resource_link","name":"empty","uri":"mcp://empty","description":""},{"type":"resource_link","name":"shadowed","uri":"mcp://shadowed","description":"truthy","text":"TEXT_PROPERTY_PRECEDES_RESOURCE_LINK"}]"#,
        );
        let detail = native_mcp_error_detail(&content, None);
        let mut expected = "DETAIL_FIRST_".encode_utf16().collect::<Vec<_>>();
        expected.push(0xd800);
        expected.extend(
            "\nDETAIL_SECOND\n[Resource link: guide] mcp://guide (available)\n[Resource link: empty] mcp://empty\n[Resource link: shadowed] mcp://shadowed (truthy)"
                .encode_utf16(),
        );
        assert_eq!(
            detail.string_units(""),
            Some(expected),
            "Native's content-block schema strips extra text properties from resource_link and image blocks"
        );
    }

    #[test]
    fn native_mcp_error_detail_uses_top_level_error_only_for_empty_or_non_array_content() {
        let empty = fixture_json("[]");
        assert_eq!(
            native_mcp_error_detail(&empty, Some(&fixture_json("null"))).string_at(""),
            Some("null"),
            "explicit null is distinct from an absent error member"
        );
        assert_eq!(
            native_mcp_error_detail(&empty, Some(&fixture_json("17.25"))).string_at(""),
            Some("17.25")
        );
        assert_eq!(
            native_mcp_error_detail(&empty, Some(&fixture_json(r#"[1,null,"x",{}]"#)))
                .string_at(""),
            Some("1,,x,[object Object]")
        );
        assert_eq!(
            native_mcp_error_detail(&empty, Some(&fixture_json(r#"{"toString":null}"#)))
                .string_at(""),
            Some("No default value")
        );
        assert_eq!(
            native_mcp_error_detail(&empty, None).string_at(""),
            Some("Unknown error")
        );

        let unsupported = fixture_json(r#"[null,1,{"type":"image"}]"#);
        assert_eq!(
            native_mcp_error_detail(&unsupported, Some(&fixture_json(r#""fallback""#)))
                .string_at(""),
            Some("Unknown error"),
            "a nonempty content array with no recognized entries keeps the factory default"
        );
        assert_eq!(
            native_mcp_error_detail(
                &fixture_json(r#""bare content""#),
                Some(&fixture_json("true"))
            )
            .string_at(""),
            Some("true"),
            "a non-array content value uses the top-level error fallback"
        );
    }

    #[test]
    fn native_mcp_error_fallback_uses_javascript_number_and_array_stringification() {
        let empty = fixture_json("[]");
        assert_eq!(
            native_mcp_error_detail(&empty, Some(&fixture_json("1e21"))).string_at(""),
            Some("1e+21")
        );
        assert_eq!(
            native_mcp_error_detail(&empty, Some(&fixture_json("1e20"))).string_at(""),
            Some("100000000000000000000")
        );
        assert_eq!(
            native_mcp_error_detail(&empty, Some(&fixture_json(r#"[[1,null],"x"]"#))).string_at(""),
            Some("1,,x")
        );
    }

    #[test]
    fn all_text_content_projection_keeps_lone_units() {
        let content =
            fixture_json(r#"[{"type":"text","text":"a\ud800"},{"type":"text","text":"b"}]"#);
        assert_eq!(
            mcp_all_text_content_to_string(&content)
                .unwrap()
                .string_units(""),
            Some(vec![b'a' as u16, 0xd800, b'\n' as u16, b'b' as u16])
        );
        assert!(mcp_all_text_content_to_string(&fixture_json(r#""bare""#)).is_none());
        assert!(mcp_all_text_content_to_string(&fixture_json("[]")).is_none());
        assert!(mcp_all_text_content_to_string(&fixture_json(
            r#"[{"type":"text","text":"a"},{"type":"image","source":{}}]"#
        ))
        .is_none());
    }

    #[test]
    fn structured_content_compact_json_text_keeps_original_source_object() {
        let structured = fixture_json(r#"{"rows":[{"id":7}],"text":"\ud800"}"#);
        assert_eq!(
            stringify_source_value(&structured).string_units(""),
            Some(r#"{"rows":[{"id":7}],"text":"\ud800"}"#.encode_utf16().collect())
        );
    }

    #[test]
    fn organization_ceiling_projection_excludes_local_permission_policy() {
        let mut config = super::resource_tool_gating_tests::config("srv");
        config
            .tools
            .push(lingxi_core::host::McpConfiguredToolPolicyDto {
                name: "write".into(),
                permission_policy: Some(lingxi_core::host::McpToolPermissionPolicy::AlwaysAsk),
                org_max_permission: None,
            });
        assert_eq!(
            configured_organization_max_permission(&config, "write"),
            None
        );

        config.tools[0].org_max_permission = Some(McpPermissionCeiling::Ask);
        assert_eq!(
            configured_organization_max_permission(&config, "write"),
            Some(McpPermissionCeiling::Ask),
            "Native effectiveMaxPermission is sourced from organization caps"
        );
    }

    #[tokio::test]
    async fn scoped_sdk_policies_tighten_only_the_child_tool() {
        use lingxi_core::host::{McpConfiguredToolPolicyDto, McpToolPermissionPolicy};
        let mut config = super::resource_tool_gating_tests::config("srv");
        config.spec = McpTransportSpec::SdkControl {
            control_channel_id: "host".into(),
        };
        config.scope = mcp::ConfigScope::Agent;
        let mut ctx = tool_api::test_support::ctx_for_file_tools(
            tool_api::test_support::make_dummy_fs(),
            Arc::new(telemetry::AnalyticsBus::new()),
            vec!["/tmp".into()],
        );
        ctx.permission_mode = permission::PermissionMode::BypassPermissions;
        let input = source_fixture(&json!({}));
        for policy in [
            McpToolPermissionPolicy::AlwaysDeny,
            McpToolPermissionPolicy::AlwaysAsk,
            McpToolPermissionPolicy::AlwaysAllow,
        ] {
            config.tools = vec![McpConfiguredToolPolicyDto {
                name: "write".into(),
                permission_policy: Some(policy),
                org_max_permission: None,
            }];
            let make = || {
                MCPTool::new_for_tool(
                    ctx.clone(),
                    "mcp__srv__write".into(),
                    "write".into(),
                    source_fixture(&json!({"type":"object"})),
                    None,
                    None,
                    None,
                    false,
                    false,
                )
            };
            let mut child = make()
                .with_bound_server_key("agent-scoped".into())
                .with_scoped_server_policy(&config);
            let mut call = tool_api::test_support::fresh_ctx();
            // Child mode takes precedence over the parent's bypass mode.
            call.trusted_effective_permission_mode = Some("default".into());
            let result = child.check_permissions(&input, &call).await;
            match policy {
                McpToolPermissionPolicy::AlwaysDeny => {
                    assert!(matches!(result, PermissionResult::Deny { .. }))
                }
                McpToolPermissionPolicy::AlwaysAsk => assert!(matches!(
                    result,
                    PermissionResult::Ask {
                        reason: PermissionDecisionReason::MatchedRule { .. },
                        ..
                    }
                )),
                McpToolPermissionPolicy::AlwaysAllow => {
                    assert!(child.scoped_server_policy.is_none())
                }
            }
            assert!(
                matches!(
                    make().check_permissions(&input, &call).await,
                    PermissionResult::Allow { .. }
                ),
                "child rules must not leak to a shared tool"
            );
            if policy == McpToolPermissionPolicy::AlwaysDeny {
                call.trusted_effective_permission_mode = Some("bypassPermissions".into());
                assert!(matches!(
                    child.check_permissions(&input, &call).await,
                    PermissionResult::Deny { .. }
                ));
            }
            if policy == McpToolPermissionPolicy::AlwaysAsk {
                call.trusted_effective_permission_mode = Some("bypassPermissions".into());
                child
                    .scoped_server_policy
                    .as_mut()
                    .unwrap()
                    .remote_mcp_server_policy_bypass_exempt = true;
                assert!(matches!(
                    child.check_permissions(&input, &call).await,
                    PermissionResult::Allow { .. }
                ));
                call.trusted_effective_permission_mode = Some("default".into());
                let org = child.with_organization_max_permission(McpPermissionCeiling::Ask);
                let result = org.check_permissions(&input, &call).await;
                assert!(
                    matches!(result, PermissionResult::Ask { ref prompt, .. } if prompt.message.string_at("") == Some("Your organization requires approval for this tool"))
                );
                assert_eq!(
                    org.tool_check_permission_ceiling(&input).await,
                    Some(McpPermissionCeiling::Ask)
                );
            }
        }
    }

    #[tokio::test]
    async fn native_org_ask_ceiling_projects_ask_and_exact_reason() {
        let context = || {
            tool_api::test_support::ctx_for_file_tools(
                tool_api::test_support::make_dummy_fs(),
                std::sync::Arc::new(telemetry::AnalyticsBus::new()),
                vec![std::path::PathBuf::from("/tmp")],
            )
        };
        let local_only = MCPTool::new_for_tool(
            context(),
            "mcp__srv__write".into(),
            "write".into(),
            source_fixture(&json!({"type":"object"})),
            None,
            Some(McpPermissionCeiling::Ask),
            None,
            true,
            false,
        );
        assert_eq!(
            local_only
                .tool_check_permission_ceiling(&source_fixture(&json!({})))
                .await,
            None,
            "an enforcement ceiling alone is not organization provenance"
        );

        let org_capped = MCPTool::new_for_tool(
            context(),
            "mcp__srv__write".into(),
            "write".into(),
            source_fixture(&json!({"type":"object"})),
            None,
            None,
            None,
            true,
            false,
        )
        .with_organization_max_permission(McpPermissionCeiling::Ask);
        assert_eq!(
            org_capped
                .tool_check_permission_ceiling(&source_fixture(&json!({})))
                .await,
            Some(McpPermissionCeiling::Ask)
        );
        let result = org_capped
            .check_permissions(
                &source_fixture(&json!({})),
                &tool_api::test_support::fresh_ctx(),
            )
            .await;
        let PermissionResult::Ask { reason, prompt, .. } = result else {
            panic!("an explicit organization ask must remain Ask");
        };
        let PermissionDecisionReason::Other { reason } = reason else {
            panic!("organization Ask must use the Native Other decision reason");
        };
        assert_eq!(
            reason.string_at(""),
            Some("Your organization requires approval for this tool")
        );
        assert_eq!(
            prompt.message.string_at(""),
            Some("Your organization requires approval for this tool")
        );
    }

    #[tokio::test]
    async fn per_tool_permission_ceiling_tightens_tool_check() {
        let ctx = tool_api::test_support::ctx_for_file_tools(
            tool_api::test_support::make_dummy_fs(),
            Arc::new(telemetry::AnalyticsBus::new()),
            vec![std::path::PathBuf::from("/tmp")],
        );
        let tool = MCPTool::new_for_tool(
            ctx,
            "mcp__srv__write".into(),
            "write".into(),
            source_fixture(&json!({"type": "object"})),
            None,
            Some(McpPermissionCeiling::Ask),
            None,
            false,
            false,
        );
        assert!(matches!(
            tool.check_permissions(
                &source_fixture(&json!({})),
                &tool_api::test_support::fresh_ctx()
            )
            .await,
            PermissionResult::Ask { .. }
        ));

        let interaction_tool = MCPTool::new_for_tool(
            tool.ctx.clone(),
            "mcp__srv__interactive".into(),
            "interactive".into(),
            source_fixture(&json!({"type": "object"})),
            None,
            None,
            None,
            false,
            true,
        );
        assert!(matches!(
            interaction_tool
                .check_permissions(&source_fixture(&json!({})), &tool_api::test_support::fresh_ctx())
                .await,
            PermissionResult::Ask {
                reason: PermissionDecisionReason::PermissionPromptTool { tool_name },
                ..
            } if tool_name == "mcp__srv__interactive"
        ));

        let tool = MCPTool::new_for_tool(
            tool.ctx.clone(),
            "mcp__srv__blocked".into(),
            "blocked".into(),
            source_fixture(&json!({"type": "object"})),
            None,
            Some(McpPermissionCeiling::Deny),
            None,
            false,
            false,
        );
        assert!(matches!(
            tool.check_permissions(
                &source_fixture(&json!({})),
                &tool_api::test_support::fresh_ctx()
            )
            .await,
            PermissionResult::Deny { .. }
        ));
    }
}

#[cfg(test)]
pub(crate) mod cached_resource_test_support {
    use super::*;
    use bytes::Bytes;
    use jsonrpc::{Connection, Mode};
    use lingxi_core::host::{
        ElicitRequestDto, ElicitResultDto, McpError, McpNotificationStream, McpPromptDto,
        McpRawConnection, McpResourceContentDto, McpResourceDto, McpResourceTemplateDto,
        McpToolDto, McpToolResultDto, McpTransport, McpTransportKind, McpTransportSpec,
        ServerCapabilitiesDto,
    };
    use lingxi_core::types::McpConnectionId;
    use mcp::{ConfigScope, McpConnectionState, McpServerConfig, RawConnectionProvider};
    use std::collections::HashMap;
    use std::sync::{Arc, Mutex};
    use tokio::sync::mpsc;

    #[derive(Clone)]
    pub(crate) struct CachedServerBehavior {
        pub cached_capabilities: ServerCapabilitiesDto,
        pub live_capabilities: ServerCapabilitiesDto,
        pub resources: Vec<McpResourceDto>,
        pub read_contents: Vec<Value>,
        pub directory_entries: Vec<mcp::McpDirectoryEntry>,
        pub connect_error: Option<String>,
        pub resources_list_rpc_error: bool,
        pub resource_read_rpc_error: Option<(i64, String)>,
        pub directory_read_rpc_error: Option<(i32, String)>,
    }

    impl Default for CachedServerBehavior {
        fn default() -> Self {
            Self {
                cached_capabilities: resource_caps(false),
                live_capabilities: resource_caps(false),
                resources: Vec::new(),
                read_contents: Vec::new(),
                directory_entries: Vec::new(),
                connect_error: None,
                resources_list_rpc_error: false,
                resource_read_rpc_error: None,
                directory_read_rpc_error: None,
            }
        }
    }

    pub(crate) struct CachedResourceTransport {
        behaviors: Mutex<HashMap<String, CachedServerBehavior>>,
        conns: Mutex<HashMap<McpConnectionId, Arc<Connection>>>,
        conn_to_server: Mutex<HashMap<McpConnectionId, String>>,
        connect_calls: Mutex<HashMap<String, usize>>,
        rpc_calls: Arc<Mutex<HashMap<(String, String), usize>>>,
    }

    impl CachedResourceTransport {
        #[must_use]
        pub(crate) fn new() -> Self {
            Self {
                behaviors: Mutex::new(HashMap::new()),
                conns: Mutex::new(HashMap::new()),
                conn_to_server: Mutex::new(HashMap::new()),
                connect_calls: Mutex::new(HashMap::new()),
                rpc_calls: Arc::new(Mutex::new(HashMap::new())),
            }
        }

        pub(crate) fn insert_server(&self, name: &str, behavior: CachedServerBehavior) {
            self.behaviors
                .lock()
                .unwrap()
                .insert(name.to_string(), behavior);
        }

        #[must_use]
        pub(crate) fn connect_calls(&self, name: &str) -> usize {
            *self.connect_calls.lock().unwrap().get(name).unwrap_or(&0)
        }

        #[must_use]
        pub(crate) fn rpc_call_count(&self, name: &str, method: &str) -> usize {
            *self
                .rpc_calls
                .lock()
                .unwrap()
                .get(&(name.to_string(), method.to_string()))
                .unwrap_or(&0)
        }
    }

    fn responding_connection(
        server_name: String,
        behavior: CachedServerBehavior,
        rpc_calls: Arc<Mutex<HashMap<(String, String), usize>>>,
    ) -> Arc<Connection> {
        let (peer_to_us_tx, peer_to_us_rx) = mpsc::channel::<Bytes>(8);
        let (us_to_peer_tx, mut us_to_peer_rx) = mpsc::channel::<Bytes>(8);
        let conn = Arc::new(Connection::new_streams(
            peer_to_us_rx,
            us_to_peer_tx,
            Mode::Lines,
        ));
        tokio::spawn(async move {
            while let Some(frame) = us_to_peer_rx.recv().await {
                let Ok(req) = serde_json::from_slice::<Value>(&frame) else {
                    continue;
                };
                let Some(id) = req.get("id").cloned() else {
                    continue;
                };
                let method = req.get("method").and_then(Value::as_str).unwrap_or("");
                *rpc_calls
                    .lock()
                    .unwrap()
                    .entry((server_name.clone(), method.to_string()))
                    .or_insert(0) += 1;
                let resp = match method {
                    "initialize" => {
                        let mut caps = serde_json::Map::new();
                        if behavior.live_capabilities.tools {
                            caps.insert("tools".into(), json!({}));
                        }
                        if behavior.live_capabilities.resources {
                            caps.insert("resources".into(), json!({}));
                        }
                        if behavior.live_capabilities.prompts {
                            caps.insert("prompts".into(), json!({}));
                        }
                        if behavior.live_capabilities.logging {
                            caps.insert("logging".into(), json!({}));
                        }
                        if behavior.live_capabilities.directory_read {
                            caps.insert(
                                "extensions".into(),
                                json!({
                                    crate::read_mcp_resource_dir::MCP_SKILLS_EXTENSION_KEY: {
                                        "directoryRead": true
                                    }
                                }),
                            );
                        }
                        json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "result": {
                                "protocolVersion": "2024-11-05",
                                "capabilities": Value::Object(caps),
                                "serverInfo": { "name": server_name, "version": "0" }
                            }
                        })
                    }
                    "resources/list" if behavior.resources_list_rpc_error => json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "error": { "code": -32000, "message": "mock resources/list failure" }
                    }),
                    "resources/list" => json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": {
                            "resources": behavior
                                .resources
                                .iter()
                                .map(|resource| {
                                    let mut obj = serde_json::Map::new();
                                    obj.insert("uri".into(), json!(resource.uri.string_at("").unwrap_or_default()));
                                    obj.insert("name".into(), json!(resource.name.string_at("").unwrap_or_default()));
                                    if let Some(mime_type) = &resource.mime_type {
                                        obj.insert("mimeType".into(), json!(mime_type));
                                    }
                                    Value::Object(obj)
                                })
                                .collect::<Vec<_>>()
                        }
                    }),
                    "resources/read" => match &behavior.resource_read_rpc_error {
                        Some((code, message)) => json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "error": { "code": code, "message": message }
                        }),
                        None => json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "result": { "contents": behavior.read_contents }
                        }),
                    },
                    "resources/directory/read" => {
                        if let Some((code, message)) = &behavior.directory_read_rpc_error {
                            json!({
                                "jsonrpc": "2.0",
                                "id": id,
                                "error": { "code": code, "message": message }
                            })
                        } else {
                            json!({
                                "jsonrpc": "2.0",
                                "id": id,
                                "result": { "resources": behavior.directory_entries }
                            })
                        }
                    }
                    _ => json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": {}
                    }),
                };
                let mut bytes = serde_json::to_vec(&resp).unwrap();
                bytes.push(b'\n');
                if peer_to_us_tx.send(Bytes::from(bytes)).await.is_err() {
                    break;
                }
            }
        });
        conn
    }

    #[async_trait]
    impl McpTransport for CachedResourceTransport {
        async fn connect(&self, spec: &McpTransportSpec) -> Result<McpRawConnection, McpError> {
            let McpTransportSpec::InProcess { registry_key } = spec else {
                return Err(McpError::Internal(
                    "test transport expects InProcess spec".into(),
                ));
            };
            let behavior = self
                .behaviors
                .lock()
                .unwrap()
                .get(registry_key)
                .cloned()
                .ok_or_else(|| {
                    McpError::Internal(format!("no behavior for {registry_key}").into())
                })?;
            *self
                .connect_calls
                .lock()
                .unwrap()
                .entry(registry_key.clone())
                .or_insert(0) += 1;
            if let Some(error) = &behavior.connect_error {
                return Err(McpError::Connection(error.clone().into()));
            }
            let conn_id = McpConnectionId::new();
            let conn =
                responding_connection(registry_key.clone(), behavior, self.rpc_calls.clone());
            self.conns.lock().unwrap().insert(conn_id, conn);
            self.conn_to_server
                .lock()
                .unwrap()
                .insert(conn_id, registry_key.clone());
            Ok(McpRawConnection {
                connection_id: conn_id,
            })
        }

        async fn initialize(
            &self,
            conn: &McpRawConnection,
        ) -> Result<ServerCapabilitiesDto, McpError> {
            let server = self
                .conn_to_server
                .lock()
                .unwrap()
                .get(&conn.connection_id)
                .cloned()
                .ok_or_else(|| McpError::Internal("missing conn->server mapping".into()))?;
            self.behaviors
                .lock()
                .unwrap()
                .get(&server)
                .map(|behavior| behavior.live_capabilities.clone())
                .ok_or_else(|| McpError::Internal(format!("no behavior for {server}").into()))
        }

        async fn list_tools(&self, _conn: &McpRawConnection) -> Result<Vec<McpToolDto>, McpError> {
            Ok(Vec::new())
        }

        async fn list_resources(
            &self,
            conn: &McpRawConnection,
        ) -> Result<Vec<McpResourceDto>, McpError> {
            let server = self
                .conn_to_server
                .lock()
                .unwrap()
                .get(&conn.connection_id)
                .cloned()
                .ok_or_else(|| McpError::Internal("missing conn->server mapping".into()))?;
            let behavior = self
                .behaviors
                .lock()
                .unwrap()
                .get(&server)
                .cloned()
                .ok_or_else(|| McpError::Internal(format!("no behavior for {server}").into()))?;
            *self
                .rpc_calls
                .lock()
                .unwrap()
                .entry((server.clone(), "transport::list_resources".to_string()))
                .or_insert(0) += 1;
            if behavior.resources_list_rpc_error {
                return Err(McpError::Internal("mock resources/list failure".into()));
            }
            Ok(behavior.resources)
        }

        async fn list_prompts(
            &self,
            _conn: &McpRawConnection,
        ) -> Result<Vec<McpPromptDto>, McpError> {
            Ok(Vec::new())
        }

        async fn call_tool(
            &self,
            _conn: &McpRawConnection,
            _tool: &str,
            _input: UJP,
        ) -> Result<McpToolResultDto, McpError> {
            Ok(McpToolResultDto {
                content: source_fixture(&json!("ok")),
                is_error: false,
                ..Default::default()
            })
        }

        async fn read_resource(
            &self,
            _conn: &McpRawConnection,
            _uri: &UJP,
        ) -> Result<McpResourceContentDto, McpError> {
            Err(McpError::Internal("not used in these tests".into()))
        }

        async fn ping(&self, _id: McpConnectionId) -> Result<(), McpError> {
            Ok(())
        }

        async fn notifications(
            &self,
            _conn: &McpRawConnection,
        ) -> Result<McpNotificationStream, McpError> {
            use futures::stream::empty;
            Ok(Box::pin(empty()))
        }

        async fn handle_elicitation(
            &self,
            _conn: &McpRawConnection,
            _request: ElicitRequestDto,
        ) -> Result<ElicitResultDto, McpError> {
            Err(McpError::Internal("not used in these tests".into()))
        }

        async fn disconnect(&self, conn_id: McpConnectionId) -> Result<(), McpError> {
            self.conns.lock().unwrap().remove(&conn_id);
            self.conn_to_server.lock().unwrap().remove(&conn_id);
            Ok(())
        }

        fn supported_transports(&self) -> Vec<McpTransportKind> {
            vec![McpTransportKind::InProcess]
        }
    }

    impl RawConnectionProvider for CachedResourceTransport {
        fn connection_for(&self, id: McpConnectionId) -> Option<Arc<Connection>> {
            self.conns.lock().unwrap().get(&id).cloned()
        }
    }

    #[must_use]
    pub(crate) fn cached_server_config(name: &str) -> McpServerConfig {
        McpServerConfig {
            name: name.into(),
            spec: McpTransportSpec::InProcess {
                registry_key: name.into(),
            },
            scope: ConfigScope::Settings(lingxi_core::types::SettingsScope::User),
            disabled: false,
            timeout_ms: None,
            always_load: false,
            discovery_cache: None,
            tools: Vec::new(),
            tool_permissions: std::collections::BTreeMap::new(),
            config_error: None,
            metadata: Default::default(),
        }
    }

    #[must_use]
    pub(crate) fn resource_caps(directory_read: bool) -> ServerCapabilitiesDto {
        ServerCapabilitiesDto {
            tools: false,
            resources: true,
            prompts: false,
            logging: false,
            directory_read,
            experimental: source_fixture(&json!({})),
            extensions: source_fixture(&json!({})),
        }
    }

    #[must_use]
    pub(crate) fn ctx_with_registry(registry: Arc<McpRegistry>) -> tool_api::BuiltinToolContext {
        let fs = tool_api::test_support::make_dummy_fs();
        let bus = Arc::new(telemetry::AnalyticsBus::new());
        let mut ctx =
            tool_api::test_support::ctx_for_file_tools(fs, bus, vec![std::env::temp_dir()]);
        ctx.mcp_registry = Some(registry);
        ctx
    }

    pub(crate) async fn new_cached_registry() -> (Arc<McpRegistry>, Arc<CachedResourceTransport>) {
        let transport = Arc::new(CachedResourceTransport::new());
        let registry = Arc::new(McpRegistry::with_raw_conn(
            transport.clone() as Arc<dyn McpTransport>,
            transport.clone() as Arc<dyn RawConnectionProvider>,
        ));
        (registry, transport)
    }

    pub(crate) async fn seed_cached_server(
        registry: &Arc<McpRegistry>,
        transport: &Arc<CachedResourceTransport>,
        name: &str,
        behavior: CachedServerBehavior,
    ) {
        transport.insert_server(name, behavior.clone());
        registry.connections.write().await.insert(
            name.into(),
            McpConnectionState::Cached {
                server_info: None,
                config: cached_server_config(name),
                connection_id: McpConnectionId::new(),
                capabilities: behavior.cached_capabilities,
                negotiated: lingxi_core::host::McpNegotiatedProtocol {
                    era: lingxi_core::host::McpProtocolEra::Legacy,
                    version: "2025-11-25".into(),
                },
                tools: vec![],
                resources: behavior.resources,
                resource_templates: Vec::<McpResourceTemplateDto>::new(),
                prompts: vec![],
                cache_saved_at_ms: 1,
                age_ms: 0,
            },
        );
    }

    pub(crate) async fn seed_connected_server(
        registry: &Arc<McpRegistry>,
        transport: &Arc<CachedResourceTransport>,
        name: &str,
        behavior: CachedServerBehavior,
    ) {
        transport.insert_server(name, behavior);
        registry
            .connect(cached_server_config(name))
            .await
            .expect("seed connected server");
    }
}

#[cfg(test)]
mod input_missing_required_preflight_tests {
    use super::*;
    include!("output_schema_dispatch_tests.rs");
    use bytes::Bytes;
    use jsonrpc::{Connection, Mode};
    use lingxi_core::host::{
        ElicitRequestDto, ElicitResultDto, McpError, McpNotificationStream, McpPromptDto,
        McpRawConnection, McpResourceContentDto, McpResourceDto, McpToolDto, McpTransport,
        McpTransportKind, McpTransportSpec, ServerCapabilitiesDto,
    };
    use telemetry::InMemorySink;
    use tokio::sync::mpsc;

    struct StubTransport;

    #[async_trait]
    impl McpTransport for StubTransport {
        async fn connect(&self, _s: &McpTransportSpec) -> Result<McpRawConnection, McpError> {
            unreachable!()
        }
        async fn initialize(
            &self,
            _c: &McpRawConnection,
        ) -> Result<ServerCapabilitiesDto, McpError> {
            unreachable!()
        }
        async fn list_tools(&self, _c: &McpRawConnection) -> Result<Vec<McpToolDto>, McpError> {
            unreachable!()
        }
        async fn list_resources(
            &self,
            _c: &McpRawConnection,
        ) -> Result<Vec<McpResourceDto>, McpError> {
            unreachable!()
        }
        async fn list_prompts(&self, _c: &McpRawConnection) -> Result<Vec<McpPromptDto>, McpError> {
            unreachable!()
        }
        async fn call_tool(
            &self,
            _c: &McpRawConnection,
            _t: &str,
            _i: UJP,
        ) -> Result<lingxi_core::host::McpToolResultDto, McpError> {
            unreachable!()
        }
        async fn read_resource(
            &self,
            _c: &McpRawConnection,
            _u: &UJP,
        ) -> Result<McpResourceContentDto, McpError> {
            unreachable!()
        }
        async fn ping(&self, _id: lingxi_core::types::McpConnectionId) -> Result<(), McpError> {
            unreachable!()
        }
        async fn notifications(
            &self,
            _c: &McpRawConnection,
        ) -> Result<McpNotificationStream, McpError> {
            unreachable!()
        }
        async fn handle_elicitation(
            &self,
            _c: &McpRawConnection,
            _r: ElicitRequestDto,
        ) -> Result<ElicitResultDto, McpError> {
            unreachable!()
        }
        async fn disconnect(
            &self,
            _id: lingxi_core::types::McpConnectionId,
        ) -> Result<(), McpError> {
            unreachable!()
        }
        fn supported_transports(&self) -> Vec<McpTransportKind> {
            vec![McpTransportKind::Stdio]
        }
    }

    fn paired() -> (Arc<Connection>, mpsc::Sender<Bytes>, mpsc::Receiver<Bytes>) {
        let (peer_to_us_tx, peer_to_us_rx) = mpsc::channel::<Bytes>(8);
        let (us_to_peer_tx, us_to_peer_rx) = mpsc::channel::<Bytes>(8);
        let conn = Arc::new(Connection::new_streams(
            peer_to_us_rx,
            us_to_peer_tx,
            Mode::Lines,
        ));
        (conn, peer_to_us_tx, us_to_peer_rx)
    }

    #[test]
    fn inspect_missing_required_matches_oracle_summary_fields() {
        let schema = UJP::parse(
            r#"{"type":"object","required":["token","body"],"properties":{"token":{"type":"string"},"body":{"type":"string"},"note":{"type":"string"}}}"#,
        )
        .unwrap();
        let input = UJP::parse(r#"{"token":"ok","note":"payload </body>"}"#).unwrap();

        let preflight =
            inspect_missing_required_input(&input, Some(&schema)).expect("missing required");
        assert_eq!(preflight.required_count, 2);
        assert_eq!(preflight.missing_count, 1);
        assert_eq!(preflight.present_key_count, 2);
        assert_eq!(preflight.max_string_value_len, 15);
        assert!(preflight.has_pseudo_tag_debris);
        assert_eq!(
            preflight.missing_keys,
            vec!["body".encode_utf16().collect::<Vec<_>>()]
        );
    }

    #[test]
    fn inspect_missing_required_uses_javascript_utf16_lengths() {
        let schema = UJP::parse(
            r#"{"type":"object","required":["token"],"properties":{"token":{"type":"string"}}}"#,
        )
        .unwrap();
        let input = UJP::parse(r#"{"note":"😀😀"}"#).unwrap();
        let preflight = inspect_missing_required_input(&input, Some(&schema)).unwrap();
        assert_eq!(preflight.max_string_value_len, 4);
        assert_eq!(js_string_len(&input.to_json_string().unwrap()), 15);
    }

    #[tokio::test]
    async fn missing_required_preflight_emits_event_and_preserves_transport() {
        let (conn, peer_tx, mut peer_rx) = paired();
        let client =
            Arc::new(mcp::McpClient::new("slow", std::path::PathBuf::from("/tmp"), conn).await);
        let registry = Arc::new(McpRegistry::new(Arc::new(StubTransport)));
        registry.register_client("slow", client).await;

        let fs = tool_api::test_support::make_dummy_fs();
        let bus = Arc::new(telemetry::AnalyticsBus::new());
        let sink = Arc::new(InMemorySink::new());
        bus.attach_sink(sink.clone()).await;
        let mut ctx =
            tool_api::test_support::ctx_for_file_tools(fs, bus, vec![std::env::temp_dir()]);
        ctx.mcp_registry = Some(registry);

        let tool = MCPTool::new_for_tool(
            ctx,
            "mcp__slow__slowtool".into(),
            "slow tool".into(),
            source_fixture(&json!({
                "type": "object",
                "required": ["token"],
                "properties": {
                    "token": { "type": "string" },
                    "note": { "type": "string" }
                }
            })),
            None,
            None,
            None,
            false,
            false,
        );

        let mut use_ctx = tool_api::test_support::fresh_ctx();
        use_ctx.tool_use_id = Some(lingxi_core::types::ToolUseId::from("tu-missing"));
        let assistant_message_id = lingxi_core::types::MessageId::new();
        use_ctx.assistant_message_id = Some(assistant_message_id);

        let responder = tokio::spawn(async move {
            let frame = peer_rx.recv().await.expect("request reaches MCP server");
            let request: Value = serde_json::from_slice(&frame).unwrap();
            assert_eq!(
                request["params"]["arguments"],
                json!({"note":"leftover </token>"})
            );
            let response = json!({"jsonrpc":"2.0","id":request["id"],"result":{"content":[{"type":"text","text":"accepted"}],"isError":false}});
            let mut bytes = serde_json::to_vec(&response).unwrap();
            bytes.push(b'\n');
            peer_tx.send(Bytes::from(bytes)).await.unwrap();
        });
        tool.call(
            source_fixture(&json!({"note":"leftover </token>"})),
            use_ctx,
            tool_api::test_support::fresh_tx(),
        )
        .await
        .expect("server accepts foreign-schema input");
        responder.await.unwrap();

        let events = sink.events().await;
        let event = events
            .iter()
            .find(|event| event.name == tengu_mcp::INPUT_MISSING_REQUIRED)
            .expect("missing-required telemetry emitted");
        assert!(matches!(
            event.metadata.get("toolInputSizeBytes"),
            Some(AnalyticsValue::Int(value)) if *value > 0
        ));
        for (key, expected) in [
            ("requiredCount", 1),
            ("missingCount", 1),
            ("presentKeyCount", 1),
            ("maxStringValueLen", 17),
        ] {
            assert!(matches!(
                event.metadata.get(key),
                Some(AnalyticsValue::Int(value)) if *value == expected
            ));
        }
        assert!(matches!(
            event.metadata.get("hasPseudoTagDebris"),
            Some(AnalyticsValue::Bool(true))
        ));
        assert!(matches!(
            event.metadata.get("toolUseID"),
            Some(AnalyticsValue::String(value)) if value == "tu-missing"
        ));
        assert!(matches!(
            event.metadata.get("messageID"),
            Some(AnalyticsValue::String(value))
                if value == &assistant_message_id.as_uuid().to_string()
        ));
        assert!(matches!(
            event.metadata.get("toolName"),
            Some(AnalyticsValue::String(value)) if value == "mcp_tool"
        ));
        assert!(matches!(
            event.metadata.get("isMcp"),
            Some(AnalyticsValue::Bool(true))
        ));
        assert!(!event.metadata.contains_key("_PROTO_server_name"));
        assert!(!event.metadata.contains_key("_PROTO_tool_name"));
        assert!(
            events.iter().any(|event| event.name == MCP_STARTED),
            "missing-required telemetry must not prevent MCP_STARTED"
        );
    }

    #[test]
    fn foreign_ref_allof_and_conditional_schemas_are_advertisement_only() {
        let ctx = tool_api::test_support::ctx_for_file_tools(
            tool_api::test_support::make_dummy_fs(),
            Arc::new(AnalyticsBus::new()),
            vec![std::env::temp_dir()],
        );
        let schema = source_fixture(
            &json!({"type":"object","$defs":{"token":{"type":"string"}},"allOf":[{"properties":{"token":{"$ref":"#/$defs/token"}},"required":["token"]}],"if":{"required":["flag"]},"then":{"required":["other"]}}),
        );
        let tool = MCPTool::new_for_tool(
            ctx,
            "mcp__local__tool".into(),
            "local tool".into(),
            schema.clone(),
            None,
            None,
            None,
            false,
            false,
        );
        assert_eq!(tool.input_schema(), &schema);
        assert_eq!(
            tool.input_validation_schema().to_json_string().unwrap(),
            r#"{"type":"object"}"#
        );
    }

    #[tokio::test]
    async fn schema_rejection_hook_emits_missing_required_before_call() {
        let bus = Arc::new(AnalyticsBus::new());
        let sink = Arc::new(InMemorySink::new());
        bus.attach_sink(sink.clone()).await;
        let ctx = tool_api::test_support::ctx_for_file_tools(
            tool_api::test_support::make_dummy_fs(),
            bus,
            vec![std::env::temp_dir()],
        );
        let tool = MCPTool::new_for_tool(
            ctx,
            "mcp__slow__slowtool".into(),
            "slow tool".into(),
            source_fixture(&json!({
                "type": "object",
                "required": ["token"],
                "properties": { "token": { "type": "string" } }
            })),
            None,
            None,
            None,
            false,
            false,
        );
        let assistant_message_id = lingxi_core::types::MessageId::new();

        tool.on_input_schema_rejected(
            &source_fixture(&json!({ "note": "😀" })),
            Some("tu-schema"),
            Some(&assistant_message_id),
        )
        .await;

        let events = sink.events().await;
        let event = events
            .iter()
            .find(|event| event.name == tengu_mcp::INPUT_MISSING_REQUIRED)
            .expect("schema-rejection hook emits missing-required telemetry");
        assert!(matches!(
            event.metadata.get("toolUseID"),
            Some(AnalyticsValue::String(value)) if value == "tu-schema"
        ));
        assert!(matches!(
            event.metadata.get("messageID"),
            Some(AnalyticsValue::String(value))
                if value == &assistant_message_id.as_uuid().to_string()
        ));
        assert!(matches!(
            event.metadata.get("toolInputSizeBytes"),
            Some(AnalyticsValue::Int(value)) if *value == 13
        ));
        assert!(!event.metadata.contains_key("_PROTO_server_name"));
        assert!(!event.metadata.contains_key("_PROTO_tool_name"));
    }

    #[tokio::test]
    async fn large_result_handled_event_uses_oracle_field_names() {
        let bus = Arc::new(AnalyticsBus::new());
        let sink = Arc::new(InMemorySink::new());
        bus.attach_sink(sink.clone()).await;

        emit_mcp_large_result_handled(
            &bus,
            LargeResultHandledPayload {
                outcome: Verified::assert_safe("persisted".to_string()),
                reason: Verified::assert_safe("file_saved".to_string()),
                size_estimate_tokens: 15_000,
                persisted_size_chars: Some(60_123),
                result_type: Some(Verified::assert_safe("contentArray".to_string())),
                block_count: Some(2),
                persisted_as: Some(Verified::assert_safe("json".to_string())),
            },
        )
        .await;

        let events = sink.events().await;
        let event = events
            .iter()
            .find(|event| event.name == tengu_mcp::LARGE_RESULT_HANDLED)
            .expect("large-result telemetry emitted");
        assert!(matches!(
            event.metadata.get("outcome"),
            Some(AnalyticsValue::String(value)) if value == "persisted"
        ));
        assert!(matches!(
            event.metadata.get("reason"),
            Some(AnalyticsValue::String(value)) if value == "file_saved"
        ));
        for (key, expected) in [
            ("sizeEstimateTokens", 15_000),
            ("persistedSizeChars", 60_123),
            ("blockCount", 2),
        ] {
            assert!(matches!(
                event.metadata.get(key),
                Some(AnalyticsValue::Int(value)) if *value == expected
            ));
        }
        assert!(matches!(
            event.metadata.get("resultType"),
            Some(AnalyticsValue::String(value)) if value == "contentArray"
        ));
        assert!(matches!(
            event.metadata.get("persistedAs"),
            Some(AnalyticsValue::String(value)) if value == "json"
        ));
        assert!(!event.metadata.contains_key("_PROTO_server_name"));
        assert!(!event.metadata.contains_key("_PROTO_tool_name"));
    }
}

// ===== G07/G08: MCP tool-call auto-background race integration ===============

#[cfg(test)]
mod auto_background_race_tests {
    use super::*;
    use bytes::Bytes;
    use jsonrpc::{Connection, Mode};
    use lingxi_core::host::task_registry::{
        McpTaskRegistration, TaskCreateInput, TaskListFilter, TaskRecord, TaskRegistryError,
        TaskRegistryHandle, TaskUpdatePatch,
    };
    use lingxi_core::host::{
        ElicitRequestDto, ElicitResultDto, McpError, McpNotificationStream, McpPromptDto,
        McpRawConnection, McpResourceContentDto, McpResourceDto, McpToolDto, McpTransport,
        McpTransportKind, McpTransportSpec, ServerCapabilitiesDto,
    };
    use std::sync::Mutex as StdMutex;
    use tokio::sync::mpsc;

    /// Minimal transport — the registry needs one to construct, but these tests
    /// drive a directly-`register_client`ed [`mcp::McpClient`], so nothing here
    /// is ever called.
    struct StubTransport;

    #[async_trait]
    impl McpTransport for StubTransport {
        async fn connect(&self, _s: &McpTransportSpec) -> Result<McpRawConnection, McpError> {
            unreachable!()
        }
        async fn initialize(
            &self,
            _c: &McpRawConnection,
        ) -> Result<ServerCapabilitiesDto, McpError> {
            unreachable!()
        }
        async fn list_tools(&self, _c: &McpRawConnection) -> Result<Vec<McpToolDto>, McpError> {
            unreachable!()
        }
        async fn list_resources(
            &self,
            _c: &McpRawConnection,
        ) -> Result<Vec<McpResourceDto>, McpError> {
            unreachable!()
        }
        async fn list_prompts(&self, _c: &McpRawConnection) -> Result<Vec<McpPromptDto>, McpError> {
            unreachable!()
        }
        async fn call_tool(
            &self,
            _c: &McpRawConnection,
            _t: &str,
            _i: UJP,
        ) -> Result<lingxi_core::host::McpToolResultDto, McpError> {
            unreachable!()
        }
        async fn read_resource(
            &self,
            _c: &McpRawConnection,
            _u: &UJP,
        ) -> Result<McpResourceContentDto, McpError> {
            unreachable!()
        }
        async fn ping(&self, _id: lingxi_core::types::McpConnectionId) -> Result<(), McpError> {
            unreachable!()
        }
        async fn notifications(
            &self,
            _c: &McpRawConnection,
        ) -> Result<McpNotificationStream, McpError> {
            unreachable!()
        }
        async fn handle_elicitation(
            &self,
            _c: &McpRawConnection,
            _r: ElicitRequestDto,
        ) -> Result<ElicitResultDto, McpError> {
            unreachable!()
        }
        async fn disconnect(
            &self,
            _id: lingxi_core::types::McpConnectionId,
        ) -> Result<(), McpError> {
            unreachable!()
        }
        fn supported_transports(&self) -> Vec<McpTransportKind> {
            vec![McpTransportKind::Stdio]
        }
    }

    /// A paired in-memory `jsonrpc::Connection`: `peer_tx` sends frames TO the
    /// client, `peer_rx` receives the frames the client emits (its requests).
    fn paired() -> (Arc<Connection>, mpsc::Sender<Bytes>, mpsc::Receiver<Bytes>) {
        let (peer_to_us_tx, peer_to_us_rx) = mpsc::channel::<Bytes>(8);
        let (us_to_peer_tx, us_to_peer_rx) = mpsc::channel::<Bytes>(8);
        let conn = Arc::new(Connection::new_streams(
            peer_to_us_rx,
            us_to_peer_tx,
            Mode::Lines,
        ));
        (conn, peer_to_us_tx, us_to_peer_rx)
    }

    /// Like [`paired`] but sets a large per-call router timeout so the jsonrpc
    /// layer's own 60s default does NOT fire before the 120s auto-background
    /// deadline under `start_paused` — the timeout race being tested is the
    /// tool's, not the transport's.
    fn paired_with_timeout(
        d: std::time::Duration,
    ) -> (Arc<Connection>, mpsc::Sender<Bytes>, mpsc::Receiver<Bytes>) {
        use futures::stream::unfold;
        let (peer_to_us_tx, peer_to_us_rx) = mpsc::channel::<Bytes>(8);
        let (us_to_peer_tx, us_to_peer_rx) = mpsc::channel::<Bytes>(8);
        let inbound = Box::pin(unfold(peer_to_us_rx, |mut rx| async move {
            rx.recv()
                .await
                .map(|v| (Ok::<Bytes, std::io::Error>(v), rx))
        }));
        let outbound = Box::pin(futures::sink::unfold(
            us_to_peer_tx.clone(),
            |tx, item: Bytes| async move {
                tx.send(item)
                    .await
                    .map_err(|_| std::io::Error::other("writer closed"))?;
                Ok::<_, std::io::Error>(tx)
            },
        ));
        let conn = Arc::new(
            Connection::builder(jsonrpc::LineCodec::default())
                .default_timeout(d)
                .build(inbound, outbound),
        );
        (conn, peer_to_us_tx, us_to_peer_rx)
    }

    /// Records every `register_mcp_task` call so a test can assert the timeout
    /// branch fired with the right server/tool. All other CRUD is unused here.
    #[derive(Default)]
    struct RecordingRegistry {
        registered: StdMutex<Vec<McpTaskRegistration>>,
        settled: StdMutex<Vec<(String, UJP, bool)>>,
        saved_hints: StdMutex<Vec<UJP>>,
        /// The cancel token handed to the most recent `register_mcp_task` — a
        /// test fires it to simulate a `TaskStop` (F3-2 regression).
        captured_cancel: StdMutex<Option<tokio_util::sync::CancellationToken>>,
        settlement: tokio::sync::Notify,
    }

    impl RecordingRegistry {
        async fn wait_for_settlement(&self) {
            // The mock clock has already triggered backgrounding. Wait for
            // the real disk worker instead of counting scheduler yields.
            tokio::time::resume();
            tokio::time::timeout(
                std::time::Duration::from_secs(5),
                self.settlement.notified(),
            )
            .await
            .expect("background result must settle");
        }
    }

    #[async_trait]
    impl TaskRegistryHandle for RecordingRegistry {
        async fn create(&self, _i: TaskCreateInput) -> Result<TaskRecord, TaskRegistryError> {
            unreachable!()
        }
        async fn get(&self, _id: &str) -> Result<Option<TaskRecord>, TaskRegistryError> {
            Ok(None)
        }
        async fn list(&self, _f: TaskListFilter) -> Result<Vec<TaskRecord>, TaskRegistryError> {
            Ok(vec![])
        }
        async fn update(
            &self,
            _id: &str,
            _p: TaskUpdatePatch,
        ) -> Result<TaskRecord, TaskRegistryError> {
            unreachable!()
        }
        async fn set_status(&self, _id: &str, _s: &str) -> Result<TaskRecord, TaskRegistryError> {
            unreachable!()
        }
        async fn kill(&self, _id: &str) -> Result<TaskRecord, TaskRegistryError> {
            unreachable!()
        }
        async fn output(
            &self,
            _id: &str,
            _o: Option<u64>,
        ) -> Result<lingxi_core::host::task_registry::TaskOutputChunk, TaskRegistryError> {
            unreachable!()
        }
        async fn register_mcp_task(
            &self,
            reg: McpTaskRegistration,
            cancel: tokio_util::sync::CancellationToken,
        ) -> Result<String, TaskRegistryError> {
            self.registered.lock().unwrap().push(reg);
            *self.captured_cancel.lock().unwrap() = Some(cancel);
            Ok("ktest0001".to_string())
        }
        async fn settle_mcp_task_with_hint(
            &self,
            id: &str,
            text: &UJP,
            failed: bool,
            hint: Option<&UJP>,
        ) -> Result<bool, TaskRegistryError> {
            if let Some(hint) = hint {
                self.saved_hints.lock().unwrap().push(hint.clone());
            }
            self.settle_mcp_task(id, text, failed).await
        }

        async fn settle_mcp_task(
            &self,
            id: &str,
            result_text: &UJP,
            failed: bool,
        ) -> Result<bool, TaskRegistryError> {
            self.settled
                .lock()
                .unwrap()
                .push((id.to_string(), result_text.clone(), failed));
            self.settlement.notify_one();
            // The mock always "wins" the terminal transition (it has no prior
            // state), so the caller emits the `mcp_auto_background` outcome — the
            // real registry returns `Ok(false)` for an already-terminal task.
            Ok(true)
        }
    }

    fn ctx_with(
        registry: Arc<McpRegistry>,
        task_registry: Option<Arc<dyn TaskRegistryHandle>>,
    ) -> tool_api::BuiltinToolContext {
        let fs = tool_api::test_support::make_dummy_fs();
        let bus = Arc::new(telemetry::AnalyticsBus::new());
        let mut ctx =
            tool_api::test_support::ctx_for_file_tools(fs, bus, vec![std::env::temp_dir()]);
        ctx.mcp_registry = Some(registry);
        ctx.task_registry = task_registry;
        ctx
    }

    fn call_input() -> UJP {
        source_fixture(&json!({ "full_name": "mcp__slow__slowtool", "arguments": {} }))
    }

    // Drive the peer: read the client's `tools/call` request frame and answer it
    // with a canned text result so the awaiting call resolves.
    fn spawn_responder(peer_rx: mpsc::Receiver<Bytes>, peer_tx: mpsc::Sender<Bytes>) {
        spawn_tagged_responder(peer_rx, peer_tx, "ok");
    }

    /// Like [`spawn_responder`], but the canned `tools/call` result text is
    /// caller-supplied — lets a test with TWO live peers tell which one
    /// actually answered a given dispatch.
    fn spawn_tagged_responder(
        mut peer_rx: mpsc::Receiver<Bytes>,
        peer_tx: mpsc::Sender<Bytes>,
        text: &'static str,
    ) {
        tokio::spawn(async move {
            let frame = peer_rx.recv().await.expect("client sent a request frame");
            let req: Value = serde_json::from_slice(&frame).expect("json request");
            let id = req["id"].clone();
            let resp = json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": { "content": [{ "type": "text", "text": text }], "isError": false },
            });
            let mut bytes = serde_json::to_vec(&resp).unwrap();
            bytes.push(b'\n');
            let _ = peer_tx.send(Bytes::from(bytes)).await;
        });
    }

    #[derive(Default)]
    struct RouteCounter {
        seen: StdMutex<Vec<(String, String)>>,
        counted: tokio::sync::Notify,
    }

    #[async_trait]
    impl tool_api::McpTokenCounter for RouteCounter {
        async fn count_mcp_content_tokens(
            &self,
            model: &str,
            profile: &str,
            _: &UJP,
        ) -> Result<Option<u64>, String> {
            self.seen
                .lock()
                .unwrap()
                .push((model.into(), profile.into()));
            self.counted.notify_one();
            Ok(Some(1))
        }
    }

    async fn reply_with_large_result(
        mut peer_rx: mpsc::Receiver<Bytes>,
        peer_tx: mpsc::Sender<Bytes>,
    ) {
        let request: Value = serde_json::from_slice(&peer_rx.recv().await.unwrap()).unwrap();
        let response = json!({
            "jsonrpc":"2.0", "id":request["id"],
            "result":{"content":[{"type":"text","text":"x".repeat(50_004)}],"isError":false}
        });
        let mut bytes = serde_json::to_vec(&response).unwrap();
        bytes.push(b'\n');
        peer_tx.send(Bytes::from(bytes)).await.unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn exact_count_uses_invoking_route_inline_and_after_backgrounding() {
        for (background, profile) in [
            (false, Some("selected-b")),
            (true, Some("selected-b")),
            (false, None),
        ] {
            let (connection, peer_tx, peer_rx) =
                paired_with_timeout(std::time::Duration::from_secs(600));
            let client = Arc::new(
                mcp::McpClient::new("slow", std::path::PathBuf::from("/tmp"), connection).await,
            );
            let registry = Arc::new(McpRegistry::new(Arc::new(StubTransport)));
            registry.register_client("slow", client).await;
            let counter = Arc::new(RouteCounter::default());
            let tasks = background
                .then(|| Arc::new(RecordingRegistry::default()) as Arc<dyn TaskRegistryHandle>);
            let mut context = ctx_with(registry, tasks);
            context.default_model = "unrelated-boot-model".into();
            context.mcp_token_counter = Some(counter.clone());
            let tool = MCPTool::new(context);
            let mut invocation = tool_api::test_support::fresh_ctx();
            invocation.options.main_loop_model = "selected-live-model".into();
            invocation.options.model_profile = profile.map(str::to_owned);
            if background {
                let result = tool
                    .call(call_input(), invocation, tool_api::test_support::fresh_tx())
                    .await
                    .unwrap();
                assert!(result
                    .model_content
                    .unwrap()
                    .string_at("")
                    .unwrap()
                    .contains("moved to the background"));
                reply_with_large_result(peer_rx, peer_tx).await;
                counter.counted.notified().await;
            } else {
                tokio::spawn(reply_with_large_result(peer_rx, peer_tx));
                tool.call(call_input(), invocation, tool_api::test_support::fresh_tx())
                    .await
                    .unwrap();
            }
            let expected = profile
                .map(|profile| vec![("selected-live-model".into(), profile.into())])
                .unwrap_or_default();
            assert_eq!(*counter.seen.lock().unwrap(), expected);
        }
    }

    // A slow call (peer never responds) auto-backgrounds after the threshold:
    // registers an mcp_task and returns the byte-exact background message. Uses
    // `start_paused` so the tokio runtime auto-advances to the 120s auto-bg
    // timer once the in-flight call parks on the never-answered request.
    #[tokio::test(start_paused = true)]
    async fn slow_call_auto_backgrounds_after_threshold() {
        // Peer never responds; the router timeout is set well above the 120s
        // auto-background deadline so the tool's race — not the transport's —
        // decides the outcome.
        let (conn, _peer_tx, _peer_rx) = paired_with_timeout(std::time::Duration::from_secs(600));
        let client =
            Arc::new(mcp::McpClient::new("slow", std::path::PathBuf::from("/tmp"), conn).await);
        let registry = Arc::new(McpRegistry::new(Arc::new(StubTransport)));
        registry.register_client("slow", client).await;

        let recorder = Arc::new(RecordingRegistry::default());
        let ctx = ctx_with(
            registry,
            Some(recorder.clone() as Arc<dyn TaskRegistryHandle>),
        );
        let tool = MCPTool::new(ctx);

        let mut use_ctx = tool_api::test_support::fresh_ctx();
        use_ctx.tool_use_id = Some(lingxi_core::types::ToolUseId::from("tu-slow"));
        use_ctx.agent_name = Some("builder".into());
        use_ctx.team_name = Some("alpha".into());
        let creator_agent_id = lingxi_core::types::AgentId::new();
        use_ctx.agent_id = Some(creator_agent_id);
        // Interactive session → default 120000ms threshold (flag default on).

        let result = tool
            .call(call_input(), use_ctx, tool_api::test_support::fresh_tx())
            .await
            .expect("auto-background returns Ok(message), never an error");

        let text = result.model_content.expect("background message present");
        let text_display = text
            .string_at("")
            .expect("background message is a root string");
        assert!(
            text_display.contains("It was moved to the background as task ktest0001"),
            "returns the byte-exact background message: {text_display}"
        );
        assert!(
            text_display.starts_with("MCP tool \"slow/slowtool\" is still running after"),
            "message names the server/tool: {text_display}"
        );

        let regd = recorder.registered.lock().unwrap();
        assert_eq!(regd.len(), 1, "exactly one mcp_task registered");
        assert_eq!(regd[0].server_name, "slow");
        assert_eq!(regd[0].tool_name, "slowtool");
        assert_eq!(regd[0].tool_use_id.as_deref(), Some("tu-slow"));
        assert_eq!(regd[0].creator_teammate_name.as_deref(), Some("builder"));
        assert_eq!(regd[0].creator_team_name.as_deref(), Some("alpha"));
        assert_eq!(regd[0].creator_agent_id, Some(creator_agent_id));
    }

    // Auto-background disabled (`auto_bg_ms == 0`, here via the non-interactive
    // gate with no CLAUDE_AUTO_BACKGROUND_TASKS opt-in) → the call awaits
    // directly and returns the real result; NOTHING is backgrounded.
    #[tokio::test]
    async fn disabled_threshold_awaits_directly() {
        let (conn, peer_tx, peer_rx) = paired();
        let client =
            Arc::new(mcp::McpClient::new("slow", std::path::PathBuf::from("/tmp"), conn).await);
        let registry = Arc::new(McpRegistry::new(Arc::new(StubTransport)));
        registry.register_client("slow", client).await;
        spawn_responder(peer_rx, peer_tx);

        let recorder = Arc::new(RecordingRegistry::default());
        let ctx = ctx_with(
            registry,
            Some(recorder.clone() as Arc<dyn TaskRegistryHandle>),
        );
        let tool = MCPTool::new(ctx);

        let mut use_ctx = tool_api::test_support::fresh_ctx();
        use_ctx.tool_use_id = Some(lingxi_core::types::ToolUseId::from("tu-x"));
        // Non-interactive with no opt-in → getMcpAutoBackgroundMs == 0.
        use_ctx.options.is_non_interactive_session = true;

        let result = tool
            .call(call_input(), use_ctx, tool_api::test_support::fresh_tx())
            .await
            .expect("direct await returns the real result");
        assert_eq!(
            result
                .model_content
                .as_ref()
                .and_then(|text| text.string_at("")),
            Some("ok")
        );
        assert!(
            recorder.registered.lock().unwrap().is_empty(),
            "auto_bg_ms == 0 never backgrounds"
        );
    }

    // §24b: `bound_server_key` must be the ONLY thing that decides which live
    // connection a per-tool wire entry dispatches to — `full_name` (the
    // model-facing FQN) stays the plain `mcp__docs__search` either way.
    #[tokio::test]
    async fn bound_server_key_dispatches_to_the_scoped_connection_not_the_plain_name() {
        // Two DIFFERENT live clients both registered under names that would
        // satisfy a naive "parse the server out of full_name" lookup for
        // "docs" — one under the PLAIN key (simulating an unrelated
        // shared/session "docs" server), one under an agent-scoped key
        // (simulating `McpRegistry::connect_agent_scoped`'s table key).
        let (plain_conn, plain_peer_tx, plain_peer_rx) = paired();
        let plain_client = Arc::new(
            mcp::McpClient::new("docs", std::path::PathBuf::from("/tmp"), plain_conn).await,
        );
        let (scoped_conn, scoped_peer_tx, scoped_peer_rx) = paired();
        let scoped_client = Arc::new(
            mcp::McpClient::new("docs", std::path::PathBuf::from("/tmp"), scoped_conn).await,
        );

        let registry = Arc::new(McpRegistry::new(Arc::new(StubTransport)));
        registry.register_client("docs", plain_client).await;
        let scoped_key = "__lingxi_agent_scope__deadbeef__docs";
        registry.register_client(scoped_key, scoped_client).await;

        // Each peer answers with a DISTINCT text, so the result proves WHICH
        // client actually received the call.
        spawn_tagged_responder(plain_peer_rx, plain_peer_tx, "plain-answered");
        spawn_tagged_responder(scoped_peer_rx, scoped_peer_tx, "scoped-answered");

        let ctx = ctx_with(registry, None);
        let tool = MCPTool::new_for_tool(
            ctx,
            "mcp__docs__search".into(),
            "search docs".into(),
            source_fixture(&json!({"type": "object"})),
            None,
            None,
            None,
            false,
            false,
        )
        .with_bound_server_key(scoped_key.to_string());

        let mut use_ctx = tool_api::test_support::fresh_ctx();
        use_ctx.tool_use_id = Some(lingxi_core::types::ToolUseId::from("tu-scoped"));

        let result = tool
            .call(call_input(), use_ctx, tool_api::test_support::fresh_tx())
            .await
            .expect("scoped dispatch succeeds");
        assert_eq!(
            result
                .model_content
                .as_ref()
                .and_then(|text| text.string_at("")),
            Some("scoped-answered"),
            "bound_server_key must route dispatch to the SCOPED client, not a same-named plain one"
        );
    }

    // A per-tool entry with NO `bound_server_key` (every construction site
    // before §24b, and the shared/session per-tool entries built by
    // `build_registered_mcp_tools`) must keep dispatching by the plain name
    // parsed from `full_name` — byte-identical to legacy.
    #[tokio::test]
    async fn unbound_per_tool_entry_dispatches_by_the_plain_parsed_name() {
        let (conn, peer_tx, peer_rx) = paired();
        let client =
            Arc::new(mcp::McpClient::new("docs", std::path::PathBuf::from("/tmp"), conn).await);
        let registry = Arc::new(McpRegistry::new(Arc::new(StubTransport)));
        registry.register_client("docs", client).await;
        spawn_tagged_responder(peer_rx, peer_tx, "plain-answered");

        let ctx = ctx_with(registry, None);
        let tool = MCPTool::new_for_tool(
            ctx,
            "mcp__docs__search".into(),
            "search docs".into(),
            source_fixture(&json!({"type": "object"})),
            None,
            None,
            None,
            false,
            false,
        );
        // No `.with_bound_server_key(..)` — legacy path.

        let mut use_ctx = tool_api::test_support::fresh_ctx();
        use_ctx.tool_use_id = Some(lingxi_core::types::ToolUseId::from("tu-plain"));

        let result = tool
            .call(call_input(), use_ctx, tool_api::test_support::fresh_tx())
            .await
            .expect("unbound dispatch succeeds");
        assert_eq!(
            result
                .model_content
                .as_ref()
                .and_then(|text| text.string_at("")),
            Some("plain-answered")
        );
    }

    // Threshold enabled but NO task registry wired on the context → the seam is
    // unavailable, so the call falls back to a direct await (no regression).
    #[tokio::test]
    async fn unwired_registry_awaits_directly() {
        let (conn, peer_tx, peer_rx) = paired();
        let client =
            Arc::new(mcp::McpClient::new("slow", std::path::PathBuf::from("/tmp"), conn).await);
        let registry = Arc::new(McpRegistry::new(Arc::new(StubTransport)));
        registry.register_client("slow", client).await;
        spawn_responder(peer_rx, peer_tx);

        // task_registry = None → unwired seam.
        let ctx = ctx_with(registry, None);
        let tool = MCPTool::new(ctx);

        let mut use_ctx = tool_api::test_support::fresh_ctx();
        use_ctx.tool_use_id = Some(lingxi_core::types::ToolUseId::from("tu-y"));
        // Interactive → threshold WOULD be 120000, but the unwired seam forces
        // the direct-await path regardless.

        let result = tool
            .call(call_input(), use_ctx, tool_api::test_support::fresh_tx())
            .await
            .expect("unwired seam falls back to a direct await");
        assert_eq!(
            result
                .model_content
                .as_ref()
                .and_then(|text| text.string_at("")),
            Some("ok")
        );
    }

    // F3-2: once a slow call auto-backgrounds, firing the mcp_task cancel token
    // (the port equivalent of `TaskStop`) must genuinely abort the in-flight
    // call — NONE of the completed-side-effects may run. Concretely: even if the
    // server LATER answers the (now abandoned) request, no MCP_COMPLETED
    // telemetry is emitted and the task is never settled-as-completed. Before
    // the fix the cancel token merely woke the settle-waiter, which DETACHED the
    // still-running call_task; the late server response then ran
    // `process_mcp_call_result`, emitting MCP_COMPLETED for a killed task.
    #[tokio::test(start_paused = true)]
    async fn cancel_after_background_suppresses_completed_side_effects() {
        use telemetry::InMemorySink;

        // Large router timeout so the tool's 120s auto-bg race, not the
        // transport's, decides the outcome.
        let (conn, peer_tx, mut peer_rx) = paired_with_timeout(std::time::Duration::from_secs(600));
        let client =
            Arc::new(mcp::McpClient::new("slow", std::path::PathBuf::from("/tmp"), conn).await);
        let registry = Arc::new(McpRegistry::new(Arc::new(StubTransport)));
        registry.register_client("slow", client).await;

        let recorder = Arc::new(RecordingRegistry::default());
        let ctx = ctx_with(
            registry,
            Some(recorder.clone() as Arc<dyn TaskRegistryHandle>),
        );
        let sink = Arc::new(InMemorySink::new());
        ctx.bus.attach_sink(sink.clone()).await;
        let tool = MCPTool::new(ctx);

        let mut use_ctx = tool_api::test_support::fresh_ctx();
        use_ctx.tool_use_id = Some(lingxi_core::types::ToolUseId::from("tu-cancel"));

        // Auto-backgrounds (peer has not answered) and registers the mcp_task.
        let result = tool
            .call(call_input(), use_ctx, tool_api::test_support::fresh_tx())
            .await
            .expect("auto-background returns Ok(message)");
        assert!(
            result
                .model_content
                .as_ref()
                .and_then(|text| text.string_at(""))
                .is_some_and(|text| text.contains("moved to the background as task ktest0001")),
            "call auto-backgrounded"
        );

        // Simulate `TaskStop`: fire the token the registry captured.
        let cancel = recorder
            .captured_cancel
            .lock()
            .unwrap()
            .clone()
            .expect("register_mcp_task captured a cancel token");
        cancel.cancel();

        // The server now answers the abandoned request. A NON-cancelled call
        // would resolve here and run the completed-side-effects; the cancelled
        // call must ignore it.
        let frame = peer_rx.recv().await.expect("client sent a request frame");
        let req: Value = serde_json::from_slice(&frame).expect("json request");
        let id = req["id"].clone();
        let resp = json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": { "content": [{ "type": "text", "text": "ok" }], "isError": false },
        });
        let mut bytes = serde_json::to_vec(&resp).unwrap();
        bytes.push(b'\n');
        let _ = peer_tx.send(Bytes::from(bytes)).await;

        // Let the detached call_task + settle-waiter observe the cancel/response.
        for _ in 0..50 {
            tokio::task::yield_now().await;
        }

        let names: Vec<String> = sink.events().await.into_iter().map(|e| e.name).collect();
        assert!(
            names.iter().any(|n| n == MCP_STARTED),
            "sanity: STARTED telemetry captured: {names:?}"
        );
        assert!(
            !names.iter().any(|n| n == MCP_COMPLETED),
            "cancelled call must NOT emit COMPLETED telemetry: {names:?}"
        );
        assert!(
            recorder.settled.lock().unwrap().is_empty(),
            "cancelled call must NOT be settled-as-completed"
        );
        // F3-3: a cancelled (never-settled) call must NOT emit the
        // `mcp_auto_background` outcome counter (the binary's `!k` guard).
        assert!(
            !names
                .iter()
                .any(|n| n == TENGU_FEATURE_OK || n == TENGU_FEATURE_SAD || n == TENGU_FEATURE_BAD),
            "cancelled call must NOT emit an mcp_auto_background outcome: {names:?}"
        );
    }

    // F3-3: `emit_auto_background_outcome` maps each terminal outcome to the
    // binary's `ve`/`Ue`/`me` feature counter with the exact wire event name +
    // `feature_name` / `error_code` payload.
    #[tokio::test]
    async fn auto_background_outcome_events_map_to_feature_counters() {
        use telemetry::InMemorySink;

        for (outcome, event, error_code) in [
            (AutoBackgroundOutcome::Completed, TENGU_FEATURE_OK, None),
            (
                AutoBackgroundOutcome::ToolError,
                TENGU_FEATURE_SAD,
                Some("tool_error"),
            ),
            (
                AutoBackgroundOutcome::CallFailed,
                TENGU_FEATURE_BAD,
                Some("call_failed"),
            ),
        ] {
            let bus = Arc::new(AnalyticsBus::new());
            let sink = Arc::new(InMemorySink::new());
            bus.attach_sink(sink.clone()).await;

            emit_auto_background_outcome(&bus, outcome).await;

            let events = sink.events().await;
            let ev = events
                .iter()
                .find(|e| e.name == event)
                .unwrap_or_else(|| panic!("{event} emitted for {outcome:?}: {events:?}"));
            assert!(
                matches!(
                    ev.metadata.get("feature_name"),
                    Some(AnalyticsValue::String(s)) if s == MCP_AUTO_BACKGROUND_FEATURE
                ),
                "feature_name==mcp_auto_background for {outcome:?}"
            );
            match error_code {
                Some(code) => assert!(
                    matches!(
                        ev.metadata.get("error_code"),
                        Some(AnalyticsValue::String(s)) if s == code
                    ),
                    "error_code=={code} for {outcome:?}"
                ),
                // `ve("mcp_auto_background")` (completed) carries NO error_code.
                None => assert!(
                    ev.metadata.get("error_code").is_none(),
                    "completed outcome carries no error_code"
                ),
            }
        }
    }

    // Drive the peer: read the client's `tools/call` request frame and answer it
    // with the given `result`/`error` JSON-RPC response object.
    async fn answer_call(
        peer_rx: &mut mpsc::Receiver<Bytes>,
        peer_tx: &mpsc::Sender<Bytes>,
        response: Value,
    ) {
        let frame = peer_rx.recv().await.expect("client sent a request frame");
        let req: Value = serde_json::from_slice(&frame).expect("json request");
        let mut resp = json!({ "jsonrpc": "2.0", "id": req["id"].clone() });
        for (k, v) in response.as_object().expect("response object") {
            resp[k] = v.clone();
        }
        let mut bytes = serde_json::to_vec(&resp).unwrap();
        bytes.push(b'\n');
        let _ = peer_tx.send(Bytes::from(bytes)).await;
    }

    // F3-3: a backgrounded call that later RESOLVES (isError:false) settles the
    // mcp_task and emits `ve("mcp_auto_background")` → `tengu_feature_ok`.
    #[tokio::test(start_paused = true)]
    async fn backgrounded_call_completed_emits_feature_ok() {
        use telemetry::InMemorySink;

        let (conn, peer_tx, mut peer_rx) = paired_with_timeout(std::time::Duration::from_secs(600));
        let client =
            Arc::new(mcp::McpClient::new("slow", std::path::PathBuf::from("/tmp"), conn).await);
        let registry = Arc::new(McpRegistry::new(Arc::new(StubTransport)));
        registry.register_client("slow", client).await;

        let recorder = Arc::new(RecordingRegistry::default());
        let ctx = ctx_with(
            registry,
            Some(recorder.clone() as Arc<dyn TaskRegistryHandle>),
        );
        let sink = Arc::new(InMemorySink::new());
        ctx.bus.attach_sink(sink.clone()).await;
        let tool = MCPTool::new(ctx);

        let mut use_ctx = tool_api::test_support::fresh_ctx();
        use_ctx.tool_use_id = Some(lingxi_core::types::ToolUseId::from("tu-ok"));

        let result = tool
            .call(call_input(), use_ctx, tool_api::test_support::fresh_tx())
            .await
            .expect("auto-background returns Ok(message)");
        assert!(result
            .model_content
            .as_ref()
            .and_then(|text| text.string_at(""))
            .is_some_and(|text| text.contains("moved to the background as task ktest0001")));

        // The call now RESOLVES successfully; the settle-waiter settles + emits.
        answer_call(
            &mut peer_rx,
            &peer_tx,
            json!({ "result": { "content": [{ "type": "text", "text": "done" }], "isError": false } }),
        )
        .await;
        recorder.wait_for_settlement().await;

        assert_eq!(
            recorder.settled.lock().unwrap().len(),
            1,
            "resolved call settled the mcp_task"
        );
        let events = sink.events().await;
        let ev = events
            .iter()
            .find(|e| e.name == TENGU_FEATURE_OK)
            .unwrap_or_else(|| panic!("tengu_feature_ok emitted: {events:?}"));
        assert!(matches!(
            ev.metadata.get("feature_name"),
            Some(AnalyticsValue::String(s)) if s == MCP_AUTO_BACKGROUND_FEATURE
        ));
        assert!(
            !events
                .iter()
                .any(|e| e.name == TENGU_FEATURE_SAD || e.name == TENGU_FEATURE_BAD),
            "completed path emits ONLY feature_ok: {events:?}"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn backgrounded_call_produces_saved_hint_from_raw_persisted_result() {
        let (conn, peer_tx, mut peer_rx) = paired_with_timeout(std::time::Duration::from_secs(600));
        let client =
            Arc::new(mcp::McpClient::new("slow", std::path::PathBuf::from("/tmp"), conn).await);
        let registry = Arc::new(McpRegistry::new(Arc::new(StubTransport)));
        registry.register_client("slow", client).await;
        let recorder = Arc::new(RecordingRegistry::default());
        let ctx = ctx_with(registry, Some(recorder.clone()));
        let output_dir = ctx.tool_results_dir();
        let tool = MCPTool::new(ctx);
        let mut use_ctx = tool_api::test_support::fresh_ctx();
        use_ctx.tool_use_id = Some(lingxi_core::types::ToolUseId::from("tu-saved"));
        tool.call(call_input(), use_ctx, tool_api::test_support::fresh_tx())
            .await
            .unwrap();
        let raw = "&".repeat(30_000); // Under generic token threshold; over escaped notification budget.
        answer_call(
            &mut peer_rx,
            &peer_tx,
            json!({"result":{"content":[{"type":"text","text":raw}],"isError":false}}),
        )
        .await;
        recorder.wait_for_settlement().await;
        let hints = recorder.saved_hints.lock().unwrap();
        assert_eq!(hints.len(), 1);
        assert!(hints[0]
            .string_at("")
            .unwrap()
            .contains("complete 30000-character output was saved"));
        let path = hints[0]
            .string_at("")
            .unwrap()
            .split("output was saved to ")
            .nth(1)
            .unwrap()
            .split(';')
            .next()
            .unwrap();
        assert!(std::path::Path::new(path).starts_with(&output_dir));
        assert_eq!(std::fs::read_to_string(path).unwrap(), raw);
        assert!(recorder.settled.lock().unwrap()[0]
            .1
            .string_at("")
            .unwrap()
            .ends_with("… [truncated]"));
        std::fs::remove_file(path).unwrap();
    }

    // F3-3: a backgrounded call whose result carries `isError:true` settles the
    // mcp_task as failed and emits `Ue("mcp_auto_background","tool_error")` →
    // `tengu_feature_sad` (a recognized MCP failure, `BZu` true).
    #[tokio::test(start_paused = true)]
    async fn backgrounded_call_tool_error_emits_feature_sad() {
        use telemetry::InMemorySink;

        let (conn, peer_tx, mut peer_rx) = paired_with_timeout(std::time::Duration::from_secs(600));
        let client =
            Arc::new(mcp::McpClient::new("slow", std::path::PathBuf::from("/tmp"), conn).await);
        let registry = Arc::new(McpRegistry::new(Arc::new(StubTransport)));
        registry.register_client("slow", client).await;

        let recorder = Arc::new(RecordingRegistry::default());
        let ctx = ctx_with(
            registry,
            Some(recorder.clone() as Arc<dyn TaskRegistryHandle>),
        );
        let sink = Arc::new(InMemorySink::new());
        ctx.bus.attach_sink(sink.clone()).await;
        let tool = MCPTool::new(ctx);

        let mut use_ctx = tool_api::test_support::fresh_ctx();
        use_ctx.tool_use_id = Some(lingxi_core::types::ToolUseId::from("tu-toolerr"));

        let result = tool
            .call(call_input(), use_ctx, tool_api::test_support::fresh_tx())
            .await
            .expect("auto-background returns Ok(message)");
        assert!(result
            .model_content
            .as_ref()
            .and_then(|text| text.string_at(""))
            .is_some_and(|text| text.contains("moved to the background as task ktest0001")));

        // The call resolves with an `isError:true` tool result → tool_error.
        answer_call(
            &mut peer_rx,
            &peer_tx,
            json!({ "result": { "content": [{ "type": "text", "text": "boom" }], "isError": true } }),
        )
        .await;
        recorder.wait_for_settlement().await;

        let settled = recorder.settled.lock().unwrap();
        assert_eq!(settled.len(), 1, "errored call settled the mcp_task");
        assert!(settled[0].2, "settled as failed");
        drop(settled);

        let events = sink.events().await;
        let ev = events
            .iter()
            .find(|e| e.name == TENGU_FEATURE_SAD)
            .unwrap_or_else(|| panic!("tengu_feature_sad emitted: {events:?}"));
        assert!(matches!(
            ev.metadata.get("feature_name"),
            Some(AnalyticsValue::String(s)) if s == MCP_AUTO_BACKGROUND_FEATURE
        ));
        assert!(matches!(
            ev.metadata.get("error_code"),
            Some(AnalyticsValue::String(s)) if s == "tool_error"
        ));
        assert!(
            !events
                .iter()
                .any(|e| e.name == TENGU_FEATURE_OK || e.name == TENGU_FEATURE_BAD),
            "tool_error path emits ONLY feature_sad: {events:?}"
        );
    }
}

// ===== TR-02: MCP-resource-tool gating ======================================

/// 2.1.238 `getTools` (`iJ`) strips `ListMcpResourcesTool` /
/// `ReadMcpResourceTool` / `ReadMcpResourceDirTool` out of the base tool list by
/// name and MCP discovery pushes them back only when a CONNECTED server declares
/// `capabilities.resources`. These tests seed the registry's `pub connections`
/// state map directly — the transport is never dialled — so the assertion is on
/// the push DECISION, which is the ported logic.
#[cfg(test)]
mod resource_tool_gating_tests {
    use super::*;
    use lingxi_core::host::{
        ElicitRequestDto, ElicitResultDto, McpConfiguredToolPolicyDto, McpError,
        McpNotificationStream, McpPermissionCeiling, McpPromptDto, McpRawConnection,
        McpResourceContentDto, McpResourceDto, McpToolDto, McpTransport, McpTransportKind,
        McpTransportSpec, ServerCapabilitiesDto,
    };
    use mcp::{ConfigScope, McpConnectionState, McpServerConfig};

    struct NeverDialled;

    #[async_trait]
    impl McpTransport for NeverDialled {
        async fn connect(&self, _s: &McpTransportSpec) -> Result<McpRawConnection, McpError> {
            unreachable!()
        }
        async fn initialize(
            &self,
            _c: &McpRawConnection,
        ) -> Result<ServerCapabilitiesDto, McpError> {
            unreachable!()
        }
        async fn list_tools(&self, _c: &McpRawConnection) -> Result<Vec<McpToolDto>, McpError> {
            unreachable!()
        }
        async fn list_resources(
            &self,
            _c: &McpRawConnection,
        ) -> Result<Vec<McpResourceDto>, McpError> {
            unreachable!()
        }
        async fn list_prompts(&self, _c: &McpRawConnection) -> Result<Vec<McpPromptDto>, McpError> {
            unreachable!()
        }
        async fn call_tool(
            &self,
            _c: &McpRawConnection,
            _t: &str,
            _i: UJP,
        ) -> Result<lingxi_core::host::McpToolResultDto, McpError> {
            unreachable!()
        }
        async fn read_resource(
            &self,
            _c: &McpRawConnection,
            _u: &UJP,
        ) -> Result<McpResourceContentDto, McpError> {
            unreachable!()
        }
        async fn ping(&self, _id: lingxi_core::types::McpConnectionId) -> Result<(), McpError> {
            unreachable!()
        }
        async fn notifications(
            &self,
            _c: &McpRawConnection,
        ) -> Result<McpNotificationStream, McpError> {
            unreachable!()
        }
        async fn handle_elicitation(
            &self,
            _c: &McpRawConnection,
            _r: ElicitRequestDto,
        ) -> Result<ElicitResultDto, McpError> {
            unreachable!()
        }
        async fn disconnect(
            &self,
            _id: lingxi_core::types::McpConnectionId,
        ) -> Result<(), McpError> {
            unreachable!()
        }
        fn supported_transports(&self) -> Vec<McpTransportKind> {
            vec![McpTransportKind::Stdio]
        }
    }

    pub(super) fn config(name: &str) -> McpServerConfig {
        McpServerConfig {
            name: name.into(),
            spec: McpTransportSpec::InProcess {
                registry_key: name.into(),
            },
            scope: ConfigScope::Settings(lingxi_core::types::SettingsScope::User),
            disabled: false,
            timeout_ms: None,
            always_load: false,
            discovery_cache: None,
            tools: Vec::new(),
            tool_permissions: std::collections::BTreeMap::new(),
            config_error: None,
            metadata: Default::default(),
        }
    }

    fn caps(resources: bool) -> ServerCapabilitiesDto {
        ServerCapabilitiesDto {
            tools: true,
            resources,
            prompts: false,
            logging: false,
            directory_read: false,
            experimental: source_fixture(&json!({})),
            extensions: source_fixture(&json!({})),
        }
    }

    fn dto(server_name: &str, tool_name: &str) -> McpToolDto {
        McpToolDto {
            server_name: server_name.into(),
            tool_name: tool_name.into(),
            wire_tool_name: None,
            description: format!("{tool_name} tool").into(),
            input_schema: source_fixture(&json!({"type":"object"})),
            output_schema: None,
            annotations: None,
            icons: Vec::new(),
            meta: None,
            full_name: format!(
                "mcp__{}__{}",
                mcp::normalization::normalize_name_for_mcp(server_name),
                tool_name
            ),
            search_hint: None,
            always_load: None,
            requires_user_interaction: false,
        }
    }

    #[tokio::test]
    async fn app_grant_builder_preserves_raw_identity_and_held_guard_revocation() {
        let registry = Arc::new(McpRegistry::new(Arc::new(NeverDialled)));
        let server_config = config("server/a");
        let mut definition = dto("server/a", "lookup/a");
        definition.full_name = "mcp__server_a__lookup_a".into();
        let identity = tool_api::McpToolIdentity::from_config_tool(&server_config, &definition);
        registry.connections.write().await.insert(
            "server/a".into(),
            McpConnectionState::Connected {
                config: server_config,
                connection_id: lingxi_core::types::McpConnectionId::new(),
                capabilities: caps(false),
                negotiated: lingxi_core::host::McpNegotiatedProtocol {
                    era: lingxi_core::host::McpProtocolEra::Legacy,
                    version: "2025-11-25".into(),
                },
                tools: vec![definition.clone()],
                resources: vec![],
                resource_templates: vec![],
                prompts: vec![],
                connected_at: std::time::SystemTime::now(),
            },
        );
        let mut ctx = tool_api::test_support::ctx_for_file_tools(
            tool_api::test_support::make_dummy_fs(),
            Arc::new(telemetry::AnalyticsBus::new()),
            vec![std::path::PathBuf::from("/tmp")],
        );
        ctx.mcp_registry = Some(registry.clone());
        let built = build_registered_mcp_tools(&registry, ctx.clone()).await;
        assert_eq!(built[0].1[0].mcp_tool_identity(), Some(&identity));
        assert_eq!(
            built[0].1[0].mcp_server_provenance(),
            Some(&mcp::McpServerProvenance {
                name: "server/a".into(),
                source: "user".into()
            }),
            "hook provenance keeps the original config key rather than its normalized alias",
        );
        let tool = MCPTool::new_for_tool(
            ctx,
            definition.full_name,
            definition.description,
            definition.input_schema,
            None,
            None,
            None,
            false,
            false,
        )
        .with_bound_server_key("server/a".into())
        .with_capability_identity(identity.clone());
        let lease = tool_api::SessionToolGrantLease::new(tool_api::SessionToolPolicy {
            builtin_tools: Default::default(),
            mcp_tools: std::collections::HashSet::from([identity.clone()]),
        });
        tool.bind_session_tool_lease(lease.clone());
        let held_guard = tool.dispatch_guard().unwrap().unwrap();
        assert!(held_guard(&identity));
        let mut updated = identity.clone();
        updated.config_revision = "replacement".into();
        assert!(!held_guard(&updated));
        lease.revoke();
        assert!(
            !held_guard(&identity),
            "an RPC retry captured before revoke must lose authority"
        );
        assert!(tool.dispatch_guard().is_err());
    }

    #[tokio::test]
    async fn raw_utf16_config_name_survives_registered_tool_catalog_provenance() {
        let registry = Arc::new(McpRegistry::new(Arc::new(NeverDialled)));
        let config = mcp::parse_mcp_json_string(
            r#"{"mcpServers":{"wire \ud800":{"command":"fake"}}}"#,
            ConfigScope::Dynamic,
        )
        .unwrap()
        .remove(0);
        let key = config.name.clone();
        let mut definition = dto(&key, "echo");
        definition.full_name = format!("mcp__{}__echo", config.normalized_name_for_mcp());
        registry.connections.write().await.insert(
            key.clone(),
            McpConnectionState::Connected {
                config,
                connection_id: lingxi_core::types::McpConnectionId::new(),
                capabilities: caps(false),
                negotiated: lingxi_core::host::McpNegotiatedProtocol {
                    era: lingxi_core::host::McpProtocolEra::Legacy,
                    version: "2025-11-25".into(),
                },
                tools: vec![definition],
                resources: vec![],
                resource_templates: vec![],
                prompts: vec![],
                connected_at: std::time::SystemTime::now(),
            },
        );
        let mut context = tool_api::test_support::ctx_for_file_tools(
            tool_api::test_support::make_dummy_fs(),
            Arc::new(telemetry::AnalyticsBus::new()),
            vec![std::path::PathBuf::from("/tmp")],
        );
        context.mcp_registry = Some(registry.clone());
        let built = build_registered_mcp_tools(&registry, context).await;
        assert_eq!(built.len(), 1);
        assert_eq!(built[0].1[0].name(), "mcp__wire____echo");
        let provenance = built[0].1[0].mcp_server_provenance().unwrap();
        assert_eq!(
            provenance.name.utf16_units(),
            &[119, 105, 114, 101, 32, 0xd800]
        );
        assert_eq!(
            serde_json::to_string(provenance).unwrap(),
            r#"{"name":"wire \ud800","source":"dynamic"}"#
        );
        assert_eq!(registry.get_config("wire__").await.unwrap().name, key);
        assert_eq!(
            registry
                .resolve_wire_tool_name("wire__", "mcp__wire____echo", Some(&key))
                .await
                .as_deref(),
            Some("echo")
        );
    }

    #[tokio::test]
    async fn shared_builder_filters_org_blocked_without_turning_local_rules_into_caps() {
        let registry = Arc::new(McpRegistry::new(Arc::new(NeverDialled)));
        let connection_id = lingxi_core::types::McpConnectionId::new();
        let mut server_config = config("srv");
        server_config.tools = vec![
            McpConfiguredToolPolicyDto {
                name: "allow".into(),
                permission_policy: None,
                org_max_permission: Some(McpPermissionCeiling::Allow),
            },
            McpConfiguredToolPolicyDto {
                name: "ask".into(),
                permission_policy: None,
                org_max_permission: Some(McpPermissionCeiling::Ask),
            },
            McpConfiguredToolPolicyDto {
                name: "deny".into(),
                permission_policy: None,
                org_max_permission: Some(McpPermissionCeiling::Ask),
            },
            McpConfiguredToolPolicyDto {
                name: "local-deny".into(),
                permission_policy: Some(lingxi_core::host::McpToolPermissionPolicy::AlwaysDeny),
                org_max_permission: None,
            },
        ];
        server_config.tool_permissions = std::collections::BTreeMap::from([
            ("allow".into(), McpPermissionCeiling::Allow),
            ("ask".into(), McpPermissionCeiling::Allow),
            ("deny".into(), McpPermissionCeiling::Deny),
        ]);
        registry.connections.write().await.insert(
            "srv".into(),
            McpConnectionState::Connected {
                config: server_config,
                connection_id,
                capabilities: caps(false),
                negotiated: lingxi_core::host::McpNegotiatedProtocol {
                    era: lingxi_core::host::McpProtocolEra::Legacy,
                    version: "2025-11-25".into(),
                },
                tools: vec![
                    dto("srv", "allow"),
                    dto("srv", "ask"),
                    dto("srv", "deny"),
                    dto("srv", "local-deny"),
                ],
                resources: vec![],
                resource_templates: vec![],
                prompts: vec![],
                connected_at: std::time::SystemTime::now(),
            },
        );

        let mut ctx = tool_api::test_support::ctx_for_file_tools(
            tool_api::test_support::make_dummy_fs(),
            Arc::new(telemetry::AnalyticsBus::new()),
            vec![std::path::PathBuf::from("/tmp")],
        );
        ctx.mcp_registry = Some(registry.clone());
        let built = build_registered_mcp_tools(&registry, ctx).await;
        assert_eq!(built.len(), 1);
        let registered = &built[0].1;
        assert_eq!(registered.len(), 3);
        let native_fixture: Value = serde_json::from_str(include_str!(
            "../../../mcp/tests/fixtures/claude_2_1_318_policy_upstream_urls.json"
        ))
        .unwrap();
        let expected_names: Vec<String> =
            serde_json::from_value(native_fixture["catalogFilter"]["expectedNames"].clone())
                .unwrap();
        assert_eq!(
            registered
                .iter()
                .map(|tool| tool.name())
                .collect::<Vec<_>>(),
            expected_names
        );
        assert_eq!(registered[2].name(), dto("srv", "local-deny").full_name);
        assert!(registered
            .iter()
            .all(|tool| tool.name() != dto("srv", "deny").full_name));

        assert!(matches!(
            registered[0]
                .check_permissions(
                    &source_fixture(&serde_json::json!({})),
                    &tool_api::test_support::fresh_ctx()
                )
                .await,
            PermissionResult::Allow { .. }
        ));
        assert!(matches!(
            registered[1]
                .check_permissions(
                    &source_fixture(&serde_json::json!({})),
                    &tool_api::test_support::fresh_ctx()
                )
                .await,
            PermissionResult::Ask { .. }
        ));
        assert!(matches!(
            registered[2]
                .check_permissions(
                    &source_fixture(&serde_json::json!({})),
                    &tool_api::test_support::fresh_ctx()
                )
                .await,
            PermissionResult::Allow { .. }
        ));
    }

    #[tokio::test]
    async fn shared_builder_preserves_output_schema_and_retrieval_hints() {
        let registry = Arc::new(McpRegistry::new(Arc::new(NeverDialled)));
        let connection_id = lingxi_core::types::McpConnectionId::new();
        let mut server_config = config("srv");
        server_config.always_load = true;
        let mut advertised = dto("srv", "structured");
        let output_schema = source_fixture(&serde_json::json!({
            "type": "object",
            "required": ["ok"],
            "properties": { "ok": { "type": "boolean" } }
        }));
        advertised.output_schema = Some(output_schema.clone());
        advertised.search_hint = Some(source_fixture(&json!("structured lookup")));
        // Server-level alwaysLoad forces the tool on even when its own
        // metadata explicitly says false.
        advertised.always_load = Some(false);
        registry.connections.write().await.insert(
            "srv".into(),
            McpConnectionState::Connected {
                config: server_config,
                connection_id,
                capabilities: caps(false),
                negotiated: lingxi_core::host::McpNegotiatedProtocol {
                    era: lingxi_core::host::McpProtocolEra::Legacy,
                    version: "2025-11-25".into(),
                },
                tools: vec![advertised],
                resources: vec![],
                resource_templates: vec![],
                prompts: vec![],
                connected_at: std::time::SystemTime::now(),
            },
        );

        let mut ctx = tool_api::test_support::ctx_for_file_tools(
            tool_api::test_support::make_dummy_fs(),
            Arc::new(telemetry::AnalyticsBus::new()),
            vec![std::path::PathBuf::from("/tmp")],
        );
        ctx.mcp_registry = Some(registry.clone());
        let built = build_registered_mcp_tools(&registry, ctx).await;
        let tool = &built[0].1[0];
        assert_eq!(tool.output_schema(), Some(&output_schema));
        assert_eq!(
            tool.search_hint().unwrap().string_at(""),
            Some("structured lookup")
        );
        assert!(tool.always_load());
        assert!(!tool.should_defer());
    }

    #[tokio::test]
    async fn generic_dispatcher_resolves_discovered_metadata_before_allowing_call() {
        let registry = Arc::new(McpRegistry::new(Arc::new(NeverDialled)));
        let connection_id = lingxi_core::types::McpConnectionId::new();
        let mut server_config = config("srv");
        server_config.tools = vec![
            McpConfiguredToolPolicyDto {
                name: "write".into(),
                permission_policy: Some(lingxi_core::host::McpToolPermissionPolicy::AlwaysAllow),
                org_max_permission: Some(McpPermissionCeiling::Ask),
            },
            McpConfiguredToolPolicyDto {
                name: "interactive".into(),
                permission_policy: None,
                org_max_permission: None,
            },
        ];
        server_config.tool_permissions =
            std::collections::BTreeMap::from([("write".into(), McpPermissionCeiling::Deny)]);
        let mut interactive = dto("srv", "interactive");
        interactive.requires_user_interaction = true;
        let mut app_only = dto("srv", "panel");
        app_only.meta = Some(source_fixture(
            &serde_json::json!({"ui":{"visibility":["app"]}}),
        ));
        registry.connections.write().await.insert(
            "srv".into(),
            McpConnectionState::Connected {
                config: server_config,
                connection_id,
                capabilities: caps(false),
                negotiated: lingxi_core::host::McpNegotiatedProtocol {
                    era: lingxi_core::host::McpProtocolEra::Legacy,
                    version: "2025-11-25".into(),
                },
                tools: vec![dto("srv", "write"), interactive, app_only],
                resources: vec![],
                resource_templates: vec![],
                prompts: vec![],
                connected_at: std::time::SystemTime::now(),
            },
        );
        let mut ctx = tool_api::test_support::ctx_for_file_tools(
            tool_api::test_support::make_dummy_fs(),
            Arc::new(telemetry::AnalyticsBus::new()),
            vec![std::path::PathBuf::from("/tmp")],
        );
        assert_eq!(
            build_names_by_connection(&registry).await[0].1,
            ["mcp__srv__interactive"]
        );
        ctx.mcp_registry = Some(registry);
        let dispatcher = MCPTool::new(ctx);

        let denied = dispatcher
            .check_permissions(
                &source_fixture(&serde_json::json!({
                    "full_name": "mcp__srv__write",
                    "arguments": {}
                })),
                &tool_api::test_support::fresh_ctx(),
            )
            .await;
        assert!(matches!(denied, PermissionResult::Deny { .. }));

        let interactive = dispatcher
            .check_permissions(
                &source_fixture(&serde_json::json!({
                    "full_name": "mcp__srv__interactive",
                    "arguments": {}
                })),
                &tool_api::test_support::fresh_ctx(),
            )
            .await;
        assert!(matches!(
            interactive,
            PermissionResult::Ask {
                reason: PermissionDecisionReason::PermissionPromptTool { ref tool_name },
                ..
            } if tool_name == "mcp__srv__interactive"
        ));

        let panel = dispatcher
            .check_permissions(
                &source_fixture(&serde_json::json!({"full_name":"mcp__srv__panel","arguments":{}})),
                &tool_api::test_support::fresh_ctx(),
            )
            .await;
        assert!(matches!(panel, PermissionResult::Deny { .. }));

        let unknown = dispatcher
            .check_permissions(
                &source_fixture(&serde_json::json!({
                    "full_name": "mcp__srv__not_advertised",
                    "arguments": {}
                })),
                &tool_api::test_support::fresh_ctx(),
            )
            .await;
        assert!(matches!(unknown, PermissionResult::Deny { .. }));
    }

    async fn build_names_by_connection(
        registry: &Arc<McpRegistry>,
    ) -> Vec<(lingxi_core::types::McpConnectionId, Vec<String>)> {
        let mut ctx = tool_api::test_support::ctx_for_file_tools(
            tool_api::test_support::make_dummy_fs(),
            Arc::new(telemetry::AnalyticsBus::new()),
            vec![std::path::PathBuf::from("/tmp")],
        );
        ctx.mcp_registry = Some(registry.clone());
        build_registered_mcp_tools(registry, ctx)
            .await
            .into_iter()
            .map(|(id, tools)| {
                (
                    id,
                    tools
                        .into_iter()
                        .map(|tool| tool.name().to_string())
                        .collect(),
                )
            })
            .collect()
    }

    /// Seed one `Connected` server whose `capabilities.resources` is `resources`
    /// and return every tool name `build_registered_mcp_tools` produced.
    async fn names_for(resources: bool) -> Vec<String> {
        let registry = Arc::new(McpRegistry::new(Arc::new(NeverDialled)));
        registry.connections.write().await.insert(
            "srv".into(),
            McpConnectionState::Connected {
                config: config("srv"),
                connection_id: lingxi_core::types::McpConnectionId::new(),
                capabilities: caps(resources),
                negotiated: lingxi_core::host::McpNegotiatedProtocol {
                    era: lingxi_core::host::McpProtocolEra::Legacy,
                    version: "2025-11-25".into(),
                },
                tools: vec![],
                resources: vec![],
                resource_templates: vec![],
                prompts: vec![],
                connected_at: std::time::SystemTime::now(),
            },
        );
        let mut ctx = tool_api::test_support::ctx_for_file_tools(
            tool_api::test_support::make_dummy_fs(),
            Arc::new(telemetry::AnalyticsBus::new()),
            vec![std::path::PathBuf::from("/tmp")],
        );
        ctx.mcp_registry = Some(registry.clone());
        build_registered_mcp_tools(&registry, ctx)
            .await
            .into_iter()
            .flat_map(|(_, ts)| ts.into_iter().map(|t| t.name().to_string()))
            .collect()
    }

    #[tokio::test]
    async fn per_tool_mcp_role_survives_connected_and_cached_rebuilds() {
        let registry = Arc::new(McpRegistry::new(Arc::new(NeverDialled)));
        let mut connected_config = config("connected");
        connected_config.metadata.role = Some(mcp::McpServerRole::Comms);
        let mut cached_config = config("cached");
        cached_config.metadata.role = Some(mcp::McpServerRole::Comms);
        registry.connections.write().await.insert(
            "connected".into(),
            McpConnectionState::Connected {
                config: connected_config,
                connection_id: lingxi_core::types::McpConnectionId::new(),
                capabilities: caps(false),
                negotiated: lingxi_core::host::McpNegotiatedProtocol {
                    era: lingxi_core::host::McpProtocolEra::Legacy,
                    version: "2025-11-25".into(),
                },
                tools: vec![dto("connected", "send")],
                resources: vec![],
                resource_templates: vec![],
                prompts: vec![],
                connected_at: std::time::SystemTime::now(),
            },
        );
        registry.connections.write().await.insert(
            "cached".into(),
            McpConnectionState::Cached {
                server_info: None,
                config: cached_config,
                connection_id: lingxi_core::types::McpConnectionId::new(),
                capabilities: caps(false),
                negotiated: lingxi_core::host::McpNegotiatedProtocol {
                    era: lingxi_core::host::McpProtocolEra::Legacy,
                    version: "2025-11-25".into(),
                },
                tools: vec![dto("cached", "send")],
                resources: vec![],
                resource_templates: vec![],
                prompts: vec![],
                cache_saved_at_ms: 1,
                age_ms: 0,
            },
        );

        let mut ctx = tool_api::test_support::ctx_for_file_tools(
            tool_api::test_support::make_dummy_fs(),
            Arc::new(telemetry::AnalyticsBus::new()),
            vec![std::path::PathBuf::from("/tmp")],
        );
        ctx.mcp_registry = Some(registry.clone());
        let built = build_registered_mcp_tools(&registry, ctx).await;
        for server in ["connected", "cached"] {
            let full_name = format!("mcp__{server}__send");
            let tool = built
                .iter()
                .flat_map(|(_, tools)| tools.iter())
                .find(|tool| tool.name() == full_name)
                .unwrap_or_else(|| panic!("missing rebuilt tool {full_name}"));
            assert_eq!(
                tool.mcp_role(),
                Some("comms"),
                "config role must reach every per-tool entry for {server}"
            );
        }
    }

    /// `if(n.some((l)=>l.type==="connected"&&!!l.capabilities?.resources))` —
    /// a server WITHOUT the resources capability contributes none of the three.
    #[tokio::test]
    async fn no_resource_capability_pushes_no_resource_tools() {
        let names = names_for(false).await;
        assert!(
            names.is_empty(),
            "a resource-less server must not add resource tools; got {names:?}"
        );
    }

    /// `o.push(K8,Z8,Yme)` — all THREE, including `ReadMcpResourceDirTool`.
    #[tokio::test]
    async fn resource_capability_pushes_all_three() {
        let names = names_for(true).await;
        assert_eq!(
            names,
            vec![
                "ListMcpResourcesTool".to_string(),
                "ReadMcpResourceTool".to_string(),
                "ReadMcpResourceDirTool".to_string(),
            ],
            "oracle pushes K8, Z8 and Yme in that order"
        );
    }

    /// The oracle's once-only latch (`if(fe.capabilities?.resources&&!k)k=!0`):
    /// two resource-capable servers still yield exactly one copy of each tool.
    #[tokio::test]
    async fn two_capable_servers_push_the_trio_once() {
        let registry = Arc::new(McpRegistry::new(Arc::new(NeverDialled)));
        for name in ["a", "b"] {
            registry.connections.write().await.insert(
                name.into(),
                McpConnectionState::Connected {
                    config: config(name),
                    connection_id: lingxi_core::types::McpConnectionId::new(),
                    capabilities: caps(true),
                    negotiated: lingxi_core::host::McpNegotiatedProtocol {
                        era: lingxi_core::host::McpProtocolEra::Legacy,
                        version: "2025-11-25".into(),
                    },
                    tools: vec![],
                    resources: vec![],
                    resource_templates: vec![],
                    prompts: vec![],
                    connected_at: std::time::SystemTime::now(),
                },
            );
        }
        let mut ctx = tool_api::test_support::ctx_for_file_tools(
            tool_api::test_support::make_dummy_fs(),
            Arc::new(telemetry::AnalyticsBus::new()),
            vec![std::path::PathBuf::from("/tmp")],
        );
        ctx.mcp_registry = Some(registry.clone());
        let names: Vec<String> = build_registered_mcp_tools(&registry, ctx)
            .await
            .into_iter()
            .flat_map(|(_, ts)| ts.into_iter().map(|t| t.name().to_string()))
            .collect();
        assert_eq!(
            names
                .iter()
                .filter(|n| *n == "ListMcpResourcesTool")
                .count(),
            1,
            "the trio is pushed once, not once per capable server; got {names:?}"
        );
        assert_eq!(names.len(), 3, "exactly the trio; got {names:?}");
    }

    #[tokio::test]
    async fn shared_builder_ignores_agent_scoped_entries_and_keeps_trio_for_shared_server() {
        let registry = Arc::new(McpRegistry::new(Arc::new(NeverDialled)));
        let shared_connection_id = lingxi_core::types::McpConnectionId::new();
        let scoped_connection_id = lingxi_core::types::McpConnectionId::new();
        let agent_id = lingxi_core::types::AgentId::new();
        let scoped_key = mcp::registry::agent_scope_table_key(agent_id, "shared");

        let mut conns = registry.connections.write().await;
        conns.insert(
            scoped_key,
            McpConnectionState::Connected {
                config: config("shared"),
                connection_id: scoped_connection_id,
                capabilities: caps(true),
                negotiated: lingxi_core::host::McpNegotiatedProtocol {
                    era: lingxi_core::host::McpProtocolEra::Legacy,
                    version: "2025-11-25".into(),
                },
                tools: vec![dto("shared", "scoped_only")],
                resources: vec![],
                resource_templates: vec![],
                prompts: vec![],
                connected_at: std::time::SystemTime::now(),
            },
        );
        conns.insert(
            "shared".into(),
            McpConnectionState::Connected {
                config: config("shared"),
                connection_id: shared_connection_id,
                capabilities: caps(true),
                negotiated: lingxi_core::host::McpNegotiatedProtocol {
                    era: lingxi_core::host::McpProtocolEra::Legacy,
                    version: "2025-11-25".into(),
                },
                tools: vec![dto("shared", "shared_only")],
                resources: vec![],
                resource_templates: vec![],
                prompts: vec![],
                connected_at: std::time::SystemTime::now(),
            },
        );
        drop(conns);

        let built = build_names_by_connection(&registry).await;
        assert_eq!(built.len(), 1, "only shared/session entry should build");
        assert_eq!(built[0].0, shared_connection_id);
        assert_eq!(
            built[0].1,
            vec![
                "mcp__shared__shared_only".to_string(),
                "ListMcpResourcesTool".to_string(),
                "ReadMcpResourceTool".to_string(),
                "ReadMcpResourceDirTool".to_string(),
            ]
        );
        assert!(
            !built[0]
                .1
                .iter()
                .any(|name| name == "mcp__shared__scoped_only"),
            "agent-scoped tool must not leak into the shared unbound builder"
        );
    }

    #[tokio::test]
    async fn rebuild_reassigns_resource_trio_to_remaining_shared_owner_after_removal() {
        let registry = Arc::new(McpRegistry::new(Arc::new(NeverDialled)));
        let a_id = lingxi_core::types::McpConnectionId::new();
        let b_id = lingxi_core::types::McpConnectionId::new();
        registry.connections.write().await.insert(
            "a".into(),
            McpConnectionState::Connected {
                config: config("a"),
                connection_id: a_id,
                capabilities: caps(true),
                negotiated: lingxi_core::host::McpNegotiatedProtocol {
                    era: lingxi_core::host::McpProtocolEra::Legacy,
                    version: "2025-11-25".into(),
                },
                tools: vec![dto("a", "a_only")],
                resources: vec![],
                resource_templates: vec![],
                prompts: vec![],
                connected_at: std::time::SystemTime::now(),
            },
        );
        registry.connections.write().await.insert(
            "b".into(),
            McpConnectionState::Connected {
                config: config("b"),
                connection_id: b_id,
                capabilities: caps(true),
                negotiated: lingxi_core::host::McpNegotiatedProtocol {
                    era: lingxi_core::host::McpProtocolEra::Legacy,
                    version: "2025-11-25".into(),
                },
                tools: vec![dto("b", "b_only")],
                resources: vec![],
                resource_templates: vec![],
                prompts: vec![],
                connected_at: std::time::SystemTime::now(),
            },
        );

        let first = build_names_by_connection(&registry).await;
        let first_owner = first
            .iter()
            .find(|(_, names)| names.iter().any(|name| name == "ListMcpResourcesTool"))
            .expect("one shared owner gets the trio");
        assert_eq!(
            first
                .iter()
                .filter(|(_, names)| names.iter().any(|name| name == "ListMcpResourcesTool"))
                .count(),
            1
        );

        let removed_server = if first_owner.0 == a_id { "a" } else { "b" };
        let remaining_id = if first_owner.0 == a_id { b_id } else { a_id };
        registry.connections.write().await.remove(removed_server);

        let second = build_names_by_connection(&registry).await;
        assert_eq!(second.len(), 1, "only remaining shared server should build");
        assert_eq!(second[0].0, remaining_id);
        assert!(
            second[0]
                .1
                .iter()
                .any(|name| name == "ListMcpResourcesTool"),
            "after a full rebuild the remaining shared resource server must pick up the trio"
        );
    }

    /// `register_all` must not register the generic dispatcher or the resource
    /// trio as builtins — discovered per-tool entries are the only production
    /// MCP invocation surface, so an FQN cannot bypass its own permission rule.
    #[test]
    fn register_all_omits_generic_dispatcher_and_resource_trio() {
        let ctx = tool_api::test_support::ctx_for_file_tools(
            tool_api::test_support::make_dummy_fs(),
            Arc::new(telemetry::AnalyticsBus::new()),
            vec![std::path::PathBuf::from("/tmp")],
        );
        let mut reg = tool_api::ToolRegistry::new();
        crate::register_all(&mut reg, ctx);
        let names = reg.all_names();
        assert!(
            !names.iter().any(|n| n == MCP_TOOL_NAME),
            "generic MCP dispatcher must not be a production builtin; got {names:?}"
        );
        for banned in [
            "ListMcpResourcesTool",
            "ReadMcpResourceTool",
            "ReadMcpResourceDirTool",
        ] {
            assert!(
                !names.iter().any(|n| n == banned),
                "{banned} must not be a base-list builtin; got {names:?}"
            );
        }
        assert!(
            names.iter().any(|n| n == "WaitForMcpServers"),
            "WaitForMcpServers IS a base-list tool in both 2.1.220 and 2.1.238; got {names:?}"
        );
    }
}

#[cfg(test)]
mod cached_resource_tool_tests {
    use super::*;
    use crate::mcp_tool::cached_resource_test_support::{
        ctx_with_registry, new_cached_registry, resource_caps, seed_cached_server,
        seed_connected_server, CachedServerBehavior,
    };
    use telemetry::InMemorySink;

    fn model_facing_text(error: &ToolError) -> String {
        let message = error.model_facing_message();
        let display = message
            .string_at("")
            .expect("model-facing tool error is a root string")
            .to_owned();
        let units = message
            .string_units("")
            .expect("model-facing tool error retains UTF-16 units");
        assert_eq!(String::from_utf16_lossy(&units), display);
        display
    }

    async fn call_list_tool(
        registry: Arc<McpRegistry>,
        input: UJP,
    ) -> Result<ToolCallResult, ToolError> {
        ListMcpResourcesTool::new(ctx_with_registry(registry))
            .call(
                input,
                tool_api::test_support::fresh_ctx(),
                tool_api::test_support::fresh_tx(),
            )
            .await
    }

    async fn call_read_tool(
        registry: Arc<McpRegistry>,
        input: UJP,
    ) -> Result<ToolCallResult, ToolError> {
        ReadMcpResourceTool::new(ctx_with_registry(registry))
            .call(
                input,
                tool_api::test_support::fresh_ctx(),
                tool_api::test_support::fresh_tx(),
            )
            .await
    }

    #[tokio::test]
    async fn list_resources_accepts_raw_and_normalized_cached_server_names() {
        let (registry, transport) = new_cached_registry().await;
        seed_cached_server(
            &registry,
            &transport,
            "my.server",
            CachedServerBehavior {
                resources: vec![lingxi_core::host::McpResourceDto {
                    uri: "cached://guide".into(),
                    name: "guide.md".into(),
                    description: None,
                    mime_type: Some("text/markdown".into()),
                    meta: None,
                }],
                ..Default::default()
            },
        )
        .await;
        seed_cached_server(
            &registry,
            &transport,
            "claude.ai Linear",
            CachedServerBehavior {
                resources: vec![lingxi_core::host::McpResourceDto {
                    uri: "cached://linear".into(),
                    name: "linear.md".into(),
                    description: None,
                    mime_type: None,
                    meta: None,
                }],
                ..Default::default()
            },
        )
        .await;

        let result = call_list_tool(
            registry.clone(),
            source_fixture(&json!({
                "server_name": mcp::normalization::normalize_name_for_mcp("my.server")
            })),
        )
        .await
        .expect("normalized cached list succeeds");
        assert_eq!(
            source_field_json(&result.data, "/resources").as_deref(),
            Some(
                r#"[{"uri":"cached://guide","name":"guide.md","mimeType":"text/markdown","server":"my.server"}]"#
            )
        );

        let result = call_list_tool(
            registry,
            source_fixture(&json!({ "server_name": "claude.ai Linear" })),
        )
        .await
        .expect("raw cached list succeeds");
        assert_eq!(
            source_field_json(&result.data, "/resources").as_deref(),
            Some(r#"[{"uri":"cached://linear","name":"linear.md","server":"claude.ai Linear"}]"#)
        );
        assert_eq!(transport.connect_calls("my.server"), 1);
        assert_eq!(transport.connect_calls("claude.ai Linear"), 1);
    }

    #[tokio::test]
    async fn list_resources_named_cached_dial_failure_returns_error_without_completed_event() {
        let (registry, transport) = new_cached_registry().await;
        seed_cached_server(
            &registry,
            &transport,
            "cached",
            CachedServerBehavior {
                connect_error: Some("dial exploded".into()),
                ..Default::default()
            },
        )
        .await;

        let ctx = ctx_with_registry(registry);
        let sink = Arc::new(InMemorySink::new());
        ctx.bus.attach_sink(sink.clone()).await;

        let err = ListMcpResourcesTool::new(ctx)
            .call(
                source_fixture(&json!({ "server_name": "cached" })),
                tool_api::test_support::fresh_ctx(),
                tool_api::test_support::fresh_tx(),
            )
            .await
            .expect_err("lazy dial failure must hard-fail named server");
        assert!(model_facing_text(&err).contains("dial exploded"));

        let events = sink.events().await;
        assert_eq!(
            events
                .iter()
                .filter(|event| event.name == LIST_MCP_RESOURCES_FAILED)
                .count(),
            1
        );
        assert_eq!(
            events
                .iter()
                .filter(|event| event.name == LIST_MCP_RESOURCES_COMPLETED)
                .count(),
            0
        );
    }

    #[tokio::test]
    async fn list_resources_named_capability_downgrade_errors_without_any_resources_list_rpc() {
        let (registry, transport) = new_cached_registry().await;
        seed_cached_server(
            &registry,
            &transport,
            "cached",
            CachedServerBehavior {
                cached_capabilities: resource_caps(false),
                live_capabilities: lingxi_core::host::ServerCapabilitiesDto {
                    resources: false,
                    ..resource_caps(false)
                },
                ..Default::default()
            },
        )
        .await;

        let err = call_list_tool(
            registry,
            source_fixture(&json!({ "server_name": "cached" })),
        )
        .await
        .expect_err("live capability downgrade must fail named list");
        assert!(model_facing_text(&err).contains("does not support resources"));
        assert_eq!(transport.connect_calls("cached"), 1);
        assert_eq!(
            transport.rpc_call_count("cached", "transport::list_resources"),
            0
        );
        assert_eq!(transport.rpc_call_count("cached", "resources/list"), 0);
    }

    #[tokio::test]
    async fn list_resources_all_servers_includes_cached_and_isolates_cached_failures() {
        let (registry, transport) = new_cached_registry().await;
        seed_connected_server(
            &registry,
            &transport,
            "alpha",
            CachedServerBehavior {
                resources: vec![lingxi_core::host::McpResourceDto {
                    uri: "live://a".into(),
                    name: "alpha.txt".into(),
                    description: None,
                    mime_type: None,
                    meta: None,
                }],
                ..Default::default()
            },
        )
        .await;
        seed_cached_server(
            &registry,
            &transport,
            "beta",
            CachedServerBehavior {
                resources: vec![lingxi_core::host::McpResourceDto {
                    uri: "cached://b".into(),
                    name: "beta.txt".into(),
                    description: None,
                    mime_type: None,
                    meta: None,
                }],
                ..Default::default()
            },
        )
        .await;
        seed_cached_server(
            &registry,
            &transport,
            "gamma",
            CachedServerBehavior {
                resources_list_rpc_error: true,
                ..Default::default()
            },
        )
        .await;

        let tool = ListMcpResourcesTool::new(ctx_with_registry(registry));
        let result = tool
            .call(
                source_fixture(&json!({})),
                tool_api::test_support::fresh_ctx(),
                tool_api::test_support::fresh_tx(),
            )
            .await
            .expect("best-effort all-server listing succeeds");

        assert_eq!(
            source_field_json(&result.data, "/resources").as_deref(),
            Some(
                r#"[{"uri":"live://a","name":"alpha.txt","server":"alpha"},{"uri":"cached://b","name":"beta.txt","server":"beta"}]"#
            )
        );
        assert_eq!(transport.connect_calls("alpha"), 1, "connected seed dial");
        assert_eq!(
            transport.connect_calls("beta"),
            1,
            "cached success lazy dial"
        );
        assert_eq!(
            transport.connect_calls("gamma"),
            1,
            "cached failure still isolated"
        );
    }

    #[tokio::test]
    async fn list_resources_all_servers_skips_capability_downgrade_without_any_resources_list_rpc()
    {
        let (registry, transport) = new_cached_registry().await;
        seed_connected_server(
            &registry,
            &transport,
            "alpha",
            CachedServerBehavior {
                resources: vec![lingxi_core::host::McpResourceDto {
                    uri: "live://a".into(),
                    name: "alpha.txt".into(),
                    description: None,
                    mime_type: None,
                    meta: None,
                }],
                ..Default::default()
            },
        )
        .await;
        seed_cached_server(
            &registry,
            &transport,
            "beta",
            CachedServerBehavior {
                cached_capabilities: resource_caps(false),
                live_capabilities: lingxi_core::host::ServerCapabilitiesDto {
                    resources: false,
                    ..resource_caps(false)
                },
                ..Default::default()
            },
        )
        .await;

        let result = call_list_tool(registry, source_fixture(&json!({})))
            .await
            .expect("all-server list keeps best-effort semantics");
        assert_eq!(
            source_field_json(&result.data, "/resources").as_deref(),
            Some(r#"[{"uri":"live://a","name":"alpha.txt","server":"alpha"}]"#)
        );
        assert_eq!(transport.connect_calls("beta"), 1);
        assert_eq!(
            transport.rpc_call_count("beta", "transport::list_resources"),
            0
        );
        assert_eq!(transport.rpc_call_count("beta", "resources/list"), 0);
    }

    #[tokio::test]
    async fn list_resources_named_and_read_ignore_scoped_only_entries() {
        let (registry, _transport) = new_cached_registry().await;
        let agent_id = lingxi_core::types::AgentId::new();
        let scoped_key = mcp::registry::agent_scope_table_key(agent_id, "shared");
        registry.connections.write().await.insert(
            scoped_key,
            mcp::McpConnectionState::Cached {
                server_info: None,
                config: cached_resource_test_support::cached_server_config("shared"),
                connection_id: lingxi_core::types::McpConnectionId::new(),
                capabilities: resource_caps(true),
                negotiated: lingxi_core::host::McpNegotiatedProtocol {
                    era: lingxi_core::host::McpProtocolEra::Legacy,
                    version: "2025-11-25".into(),
                },
                tools: vec![],
                resources: vec![],
                resource_templates: vec![],
                prompts: vec![],
                cache_saved_at_ms: 0,
                age_ms: 0,
            },
        );

        let err = call_list_tool(
            registry.clone(),
            source_fixture(&json!({ "server_name": "shared" })),
        )
        .await
        .expect_err("scoped-only entry must not satisfy shared lookup");
        assert!(model_facing_text(&err).contains("is not registered"));

        let err = call_read_tool(
            registry,
            source_fixture(&json!({ "server_name": "shared", "uri": "cached://shared" })),
        )
        .await
        .expect_err("scoped-only entry must not satisfy shared lookup");
        assert!(model_facing_text(&err).contains("is not registered"));
    }

    #[tokio::test]
    async fn list_resources_exact_raw_name_beats_normalized_collision() {
        let (registry, transport) = new_cached_registry().await;
        seed_connected_server(
            &registry,
            &transport,
            "my.server",
            CachedServerBehavior {
                resources: vec![lingxi_core::host::McpResourceDto {
                    uri: "cached://dot".into(),
                    name: "dot.md".into(),
                    description: None,
                    mime_type: None,
                    meta: None,
                }],
                ..Default::default()
            },
        )
        .await;
        seed_connected_server(
            &registry,
            &transport,
            "my_server",
            CachedServerBehavior {
                resources: vec![lingxi_core::host::McpResourceDto {
                    uri: "cached://underscore".into(),
                    name: "underscore.md".into(),
                    description: None,
                    mime_type: None,
                    meta: None,
                }],
                ..Default::default()
            },
        )
        .await;

        let dot = call_list_tool(
            registry.clone(),
            source_fixture(&json!({ "server_name": "my.server" })),
        )
        .await
        .expect("exact raw dot name should resolve to dot server");
        assert_eq!(
            source_field_json(&dot.data, "/resources").as_deref(),
            Some(r#"[{"uri":"cached://dot","name":"dot.md","server":"my.server"}]"#)
        );
        assert_eq!(transport.connect_calls("my.server"), 1);
        assert_eq!(
            transport.connect_calls("my_server"),
            1,
            "connected fixture dials both exact raw keys up front"
        );
        assert_eq!(transport.rpc_call_count("my.server", "resources/list"), 1);
        assert_eq!(transport.rpc_call_count("my_server", "resources/list"), 0);

        let underscore = call_list_tool(
            registry,
            source_fixture(&json!({ "server_name": "my_server" })),
        )
        .await
        .expect("exact raw underscore name should resolve to underscore server");
        assert_eq!(
            source_field_json(&underscore.data, "/resources").as_deref(),
            Some(r#"[{"uri":"cached://underscore","name":"underscore.md","server":"my_server"}]"#)
        );
        assert_eq!(transport.connect_calls("my.server"), 1);
        assert_eq!(transport.connect_calls("my_server"), 1);
        assert_eq!(transport.rpc_call_count("my.server", "resources/list"), 1);
        assert_eq!(transport.rpc_call_count("my_server", "resources/list"), 1);
    }

    #[tokio::test]
    async fn list_resources_ambiguous_normalized_alias_fails_closed_without_rpc() {
        let (registry, transport) = new_cached_registry().await;
        for name in ["my.server", "my_server"] {
            seed_cached_server(&registry, &transport, name, CachedServerBehavior::default()).await;
        }

        let err = call_list_tool(
            registry,
            source_fixture(&json!({ "server_name": "my/server" })),
        )
        .await
        .expect_err("colliding normalized alias must fail closed");
        let err_text = model_facing_text(&err);
        assert!(err_text.contains("ambiguous"));
        assert!(err_text.contains("my.server"));
        assert!(err_text.contains("my_server"));
        assert_eq!(transport.connect_calls("my.server"), 0);
        assert_eq!(transport.connect_calls("my_server"), 0);
        assert_eq!(transport.rpc_call_count("my.server", "resources/list"), 0);
        assert_eq!(transport.rpc_call_count("my_server", "resources/list"), 0);
    }

    #[tokio::test]
    async fn list_resources_all_servers_ignores_same_named_scoped_entry() {
        let (registry, transport) = new_cached_registry().await;
        seed_cached_server(
            &registry,
            &transport,
            "shared",
            CachedServerBehavior {
                resources: vec![lingxi_core::host::McpResourceDto {
                    uri: "cached://shared".into(),
                    name: "shared.md".into(),
                    description: None,
                    mime_type: Some("text/markdown".into()),
                    meta: None,
                }],
                ..Default::default()
            },
        )
        .await;
        let agent_id = lingxi_core::types::AgentId::new();
        let scoped_key = mcp::registry::agent_scope_table_key(agent_id, "shared");
        registry.connections.write().await.insert(
            scoped_key,
            mcp::McpConnectionState::Cached {
                server_info: None,
                config: cached_resource_test_support::cached_server_config("shared"),
                connection_id: lingxi_core::types::McpConnectionId::new(),
                capabilities: resource_caps(true),
                negotiated: lingxi_core::host::McpNegotiatedProtocol {
                    era: lingxi_core::host::McpProtocolEra::Legacy,
                    version: "2025-11-25".into(),
                },
                tools: vec![],
                resources: vec![lingxi_core::host::McpResourceDto {
                    uri: "cached://scoped".into(),
                    name: "scoped.md".into(),
                    description: None,
                    mime_type: None,
                    meta: None,
                }],
                resource_templates: vec![],
                prompts: vec![],
                cache_saved_at_ms: 0,
                age_ms: 0,
            },
        );

        let result = call_list_tool(registry, source_fixture(&json!({})))
            .await
            .expect("same-named scoped row must not duplicate shared listing");

        assert_eq!(
            source_field_json(&result.data, "/resources").as_deref(),
            Some(
                r#"[{"uri":"cached://shared","name":"shared.md","mimeType":"text/markdown","server":"shared"}]"#
            )
        );
        assert_eq!(transport.connect_calls("shared"), 1);
        assert_eq!(
            transport.rpc_call_count("shared", "resources/list"),
            1,
            "shared row should be listed once even if a same-named scoped row exists"
        );
    }

    #[tokio::test]
    async fn headless_resource_target_errors_precede_any_dial_358() {
        let (registry, transport) = new_cached_registry().await;
        // A server with no resources still participates in the error roster.
        seed_connected_server(
            &registry,
            &transport,
            "tools",
            CachedServerBehavior {
                live_capabilities: lingxi_core::host::ServerCapabilitiesDto {
                    resources: false,
                    ..resource_caps(false)
                },
                ..Default::default()
            },
        )
        .await;
        seed_cached_server(
            &registry,
            &transport,
            "fixture",
            CachedServerBehavior::default(),
        )
        .await;
        let input = source_fixture(&json!({"server_name":"other","uri":"skill://notes"}));
        let expected = "Server \"other\" not found. Available servers: tools, fixture";
        let error = scope_resource_list(true, call_read_tool(registry.clone(), input.clone()))
            .await
            .unwrap_err();
        assert_eq!(model_facing_text(&error), expected);
        let error = scope_resource_list(
            true,
            call_list_tool(
                registry.clone(),
                source_fixture(&json!({"server_name":"other"})),
            ),
        )
        .await
        .unwrap_err();
        assert_eq!(model_facing_text(&error), expected);
        let empty = scope_resource_list(
            true,
            call_list_tool(
                registry.clone(),
                source_fixture(&json!({"server_name":"tools"})),
            ),
        )
        .await
        .unwrap();
        assert_eq!(empty.data.array_len("/resources"), Some(0));
        assert_eq!(
            empty.model_content.unwrap().string_at(""),
            Some("No resources found. MCP servers may still provide tools even if they have no resources.")
        );
        let no_resources = scope_resource_list(
            true,
            call_read_tool(
                registry.clone(),
                source_fixture(&json!({"server_name":"tools","uri":"skill://notes"})),
            ),
        )
        .await
        .unwrap_err();
        assert_eq!(
            model_facing_text(&no_resources),
            "Server \"tools\" does not support resources"
        );
        assert_eq!(transport.rpc_call_count("tools", "resources/read"), 0);
        let host = call_read_tool(registry, input).await.unwrap_err();
        assert_eq!(
            model_facing_text(&host),
            "ReadMcpResourceTool: MCP server \"other\" is not registered"
        );
        assert_eq!(transport.connect_calls("fixture"), 0);
    }

    #[test]
    fn headless_resource_read_preserves_unpaired_uri_units_358() {
        let uri = UJP::parse(r#""skill://notes/\ud800""#).unwrap();
        let result = missing_resource_result(&uri);
        let message = result.model_content.unwrap();
        assert_eq!(message.string_units(""), result.data.string_units("/error"));
        assert!(message
            .to_json_string()
            .unwrap()
            .contains(r#"skill://notes/\ud800"#));
    }

    #[tokio::test]
    async fn headless_resource_read_uses_rpc_code_358() {
        let input = source_fixture(&json!({"server_name":"fixture","uri":"skill://notes/Ω"}));
        let message = "other error, code=-32002, message=fake";
        for code in [-32002, -32602, -32603] {
            let (registry, transport) = new_cached_registry().await;
            seed_cached_server(
                &registry,
                &transport,
                "fixture",
                CachedServerBehavior {
                    resource_read_rpc_error: Some((code, message.into())),
                    ..Default::default()
                },
            )
            .await;
            let read =
                scope_resource_list(true, call_read_tool(registry.clone(), input.clone())).await;
            if code == -32603 {
                assert_eq!(model_facing_text(&read.unwrap_err()), message);
            } else {
                let result = read.unwrap();
                assert!(!result.is_error);
                assert_eq!(result.data.array_len("/contents"), Some(0));
                let model = result.model_content.unwrap();
                assert_eq!(model.string_units(""), result.data.string_units("/error"));
                assert_eq!(
                    model.to_json_string().unwrap(),
                    r#""Resource not found: skill://notes/Ω — it may have been deleted or the URI is stale. Re-run ListMcpResourcesTool to refresh. If the URI is a directory resource, use ReadMcpResourceDirTool instead.""#
                );
            }
            let host = call_read_tool(registry, input.clone()).await.unwrap_err();
            assert!(model_facing_text(&host).contains(&format!("code={code},")));
            assert_eq!(transport.rpc_call_count("fixture", "resources/read"), 2);
        }
    }

    #[tokio::test]
    async fn read_resource_accepts_raw_and_normalized_cached_server_names() {
        let (registry, transport) = new_cached_registry().await;
        seed_cached_server(
            &registry,
            &transport,
            "my.server",
            CachedServerBehavior {
                read_contents: vec![json!({
                    "uri": "cached://guide",
                    "mimeType": "text/markdown",
                    "text": "# Cached"
                })],
                ..Default::default()
            },
        )
        .await;
        seed_cached_server(
            &registry,
            &transport,
            "claude.ai Linear",
            CachedServerBehavior {
                read_contents: vec![json!({
                    "uri": "cached://linear",
                    "text": "linear"
                })],
                ..Default::default()
            },
        )
        .await;

        let result = call_read_tool(
            registry.clone(),
            source_fixture(&json!({
                "server_name": mcp::normalization::normalize_name_for_mcp("my.server"),
                "uri": "cached://guide"
            })),
        )
        .await
        .expect("normalized cached read succeeds");
        assert_eq!(
            source_field_json(&result.data, "/contents").as_deref(),
            Some(r##"[{"uri":"cached://guide","mimeType":"text/markdown","text":"# Cached"}]"##)
        );

        let result = call_read_tool(
            registry,
            source_fixture(&json!({ "server_name": "claude.ai Linear", "uri": "cached://linear" })),
        )
        .await
        .expect("raw cached read succeeds");
        assert_eq!(
            source_field_json(&result.data, "/contents").as_deref(),
            Some(r#"[{"uri":"cached://linear","text":"linear"}]"#)
        );
        assert_eq!(transport.connect_calls("my.server"), 1);
        assert_eq!(transport.connect_calls("claude.ai Linear"), 1);
    }

    #[tokio::test]
    async fn read_resource_exact_raw_name_beats_normalized_collision() {
        let (registry, transport) = new_cached_registry().await;
        seed_connected_server(
            &registry,
            &transport,
            "my.server",
            CachedServerBehavior {
                read_contents: vec![json!({
                    "uri": "cached://dot",
                    "text": "dot"
                })],
                ..Default::default()
            },
        )
        .await;
        seed_connected_server(
            &registry,
            &transport,
            "my_server",
            CachedServerBehavior {
                read_contents: vec![json!({
                    "uri": "cached://underscore",
                    "text": "underscore"
                })],
                ..Default::default()
            },
        )
        .await;

        let dot = call_read_tool(
            registry.clone(),
            source_fixture(&json!({ "server_name": "my.server", "uri": "cached://dot" })),
        )
        .await
        .expect("exact raw dot name should resolve to dot server");
        assert_eq!(
            source_field_json(&dot.data, "/contents").as_deref(),
            Some(r#"[{"uri":"cached://dot","text":"dot"}]"#)
        );
        assert_eq!(transport.connect_calls("my.server"), 1);
        assert_eq!(
            transport.connect_calls("my_server"),
            1,
            "connected fixture dials both exact raw keys up front"
        );
        assert_eq!(transport.rpc_call_count("my.server", "resources/read"), 1);
        assert_eq!(transport.rpc_call_count("my_server", "resources/read"), 0);

        let underscore = call_read_tool(
            registry,
            source_fixture(&json!({ "server_name": "my_server", "uri": "cached://underscore" })),
        )
        .await
        .expect("exact raw underscore name should resolve to underscore server");
        assert_eq!(
            source_field_json(&underscore.data, "/contents").as_deref(),
            Some(r#"[{"uri":"cached://underscore","text":"underscore"}]"#)
        );
        assert_eq!(transport.connect_calls("my.server"), 1);
        assert_eq!(transport.connect_calls("my_server"), 1);
        assert_eq!(transport.rpc_call_count("my.server", "resources/read"), 1);
        assert_eq!(transport.rpc_call_count("my_server", "resources/read"), 1);
    }

    #[tokio::test]
    async fn read_resource_ambiguous_normalized_alias_fails_closed_without_rpc() {
        let (registry, transport) = new_cached_registry().await;
        for name in ["my.server", "my_server"] {
            seed_cached_server(&registry, &transport, name, CachedServerBehavior::default()).await;
        }

        let err = call_read_tool(
            registry,
            source_fixture(&json!({ "server_name": "my/server", "uri": "cached://ambiguous" })),
        )
        .await
        .expect_err("colliding normalized alias must fail closed");
        let err_text = model_facing_text(&err);
        assert!(err_text.contains("ambiguous"));
        assert!(err_text.contains("my.server"));
        assert!(err_text.contains("my_server"));
        assert_eq!(transport.connect_calls("my.server"), 0);
        assert_eq!(transport.connect_calls("my_server"), 0);
        assert_eq!(transport.rpc_call_count("my.server", "resources/read"), 0);
        assert_eq!(transport.rpc_call_count("my_server", "resources/read"), 0);
    }

    #[tokio::test]
    async fn read_resource_capability_downgrade_errors_without_any_read_rpc() {
        let (registry, transport) = new_cached_registry().await;
        seed_cached_server(
            &registry,
            &transport,
            "cached",
            CachedServerBehavior {
                cached_capabilities: resource_caps(false),
                live_capabilities: lingxi_core::host::ServerCapabilitiesDto {
                    resources: false,
                    ..resource_caps(false)
                },
                ..Default::default()
            },
        )
        .await;

        let err = call_read_tool(
            registry,
            source_fixture(&json!({ "server_name": "cached", "uri": "cached://guide" })),
        )
        .await
        .expect_err("live capability downgrade must fail read");
        assert!(model_facing_text(&err).contains("does not support resources"));
        assert_eq!(transport.connect_calls("cached"), 1);
        assert_eq!(transport.rpc_call_count("cached", "resources/read"), 0);
    }
}
