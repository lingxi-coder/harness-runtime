//! `McpClient` wrapping `jsonrpc::Connection`.
//!
//! Full RPC body (initialize, tools/list, tools/call, prompts/list,
//! prompts/get, resources/list, resources/read, ping) lands in M2-02b
//! Tasks 6-12. This file currently exposes only the struct shell + error
//! enum so the public surface in `lib.rs` resolves.

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use thiserror::Error;
use tokio::sync::RwLock;

use futures_util::stream::unfold;
use lingxi_core::host::json_schema_validator::{
    CompiledJsonSchema, JsonSchemaValidation, JsonSchemaValidator, SchemaCompileError,
    SchemaProfile,
};
use lingxi_core::host::mcp_result::{
    connection_error_diagnostic, drive_modern_request, result_error_diagnostic, JsonrpcMcpResultIo,
    McpInputRequiredOptions, McpResultError, McpResultProgress,
};
use lingxi_core::host::{
    McpConfiguredToolPolicyDto, McpNegotiatedProtocol, McpNotificationDto, McpNotificationStream,
    McpPermissionCeiling, McpPromptDto, McpProtocolEra, McpResourceContentDto, McpResourceDto,
    McpToolDto, McpToolResultDto, McpTransportKind, ServerCapabilitiesDto,
};
use lingxi_core::types::utf16_json::Utf16JsonProjection;
use serde::{Deserialize, Serialize};

type JsonProjection = Utf16JsonProjection;

struct ProgressForwarderGuard(Option<tokio::task::JoinHandle<()>>);
impl Drop for ProgressForwarderGuard {
    fn drop(&mut self) {
        if let Some(handle) = self.0.take() {
            handle.abort();
        }
    }
}

struct SdkPingHandler;
#[async_trait::async_trait]
impl jsonrpc::InboundHandler for SdkPingHandler {
    async fn handle(&self, request: jsonrpc::Request) -> jsonrpc::Response {
        jsonrpc::Response::success(request.id, serde_json::json!({}))
    }
}

use crate::connection::McpDroppedToolRecord;
use crate::hook_dispatch::HookDispatcher;
use crate::inbound::{new_shared_roots, ElicitationCreateHandler, RootsListHandler, SharedRoots};
use crate::initialize_params::InitializeParams;

fn emit_list_paginated(
    method: &'static str,
    page_count: Option<usize>,
    item_count: usize,
    outcome: &'static str,
    source: Option<&'static str>,
) {
    let payload = telemetry::tengu::mcp::ListPaginatedPayload {
        method: telemetry::Verified::assert_safe(method.to_string()),
        page_count: page_count.map(|count| u32::try_from(count).unwrap_or(u32::MAX)),
        item_count: u32::try_from(item_count).unwrap_or(u32::MAX),
        outcome: telemetry::Verified::assert_safe(outcome.to_string()),
        source: source.map(|value| telemetry::Verified::assert_safe(value.to_string())),
    };
    tracing::info!(
        event = telemetry::tengu::mcp::LIST_PAGINATED,
        method = payload.method.as_str(),
        pageCount = payload.page_count,
        itemCount = payload.item_count,
        outcome = payload.outcome.as_str(),
        source = payload.source.as_ref().map(telemetry::Verified::as_str),
    );
    let mut attrs = BTreeMap::from([
        (
            "method".to_string(),
            telemetry::otel::AttrValue::from(payload.method.as_str().to_string()),
        ),
        (
            "itemCount".to_string(),
            telemetry::otel::AttrValue::from(i64::from(payload.item_count)),
        ),
        (
            "outcome".to_string(),
            telemetry::otel::AttrValue::from(payload.outcome.as_str().to_string()),
        ),
    ]);
    if let Some(page_count) = payload.page_count {
        attrs.insert(
            "pageCount".to_string(),
            telemetry::otel::AttrValue::from(i64::from(page_count)),
        );
    }
    if let Some(source) = payload.source.as_ref() {
        attrs.insert(
            "source".to_string(),
            telemetry::otel::AttrValue::from(source.as_str().to_string()),
        );
    }
    telemetry::otel::emit_named_log_event(telemetry::tengu::mcp::LIST_PAGINATED, &attrs);
}

fn pagination_cursor_identity(cursor: &Utf16JsonProjection) -> Vec<u16> {
    cursor
        .string_units("")
        .expect("decoded MCP pagination cursor is a string")
}

const MCP_LIST_RETRY_DELAYS: [std::time::Duration; 3] = [
    std::time::Duration::from_millis(250),
    std::time::Duration::from_millis(500),
    std::time::Duration::from_millis(1_000),
];

fn source_string(text: &str) -> Utf16JsonProjection {
    Utf16JsonProjection::root_string(text.to_owned(), text.encode_utf16().collect())
        .expect("Rust string is representable as a source projection")
}

fn empty_source_string() -> Utf16JsonProjection {
    source_string("")
}

fn source_string_units(units: Vec<u16>) -> Utf16JsonProjection {
    Utf16JsonProjection::root_string(String::from_utf16_lossy(&units), units)
        .expect("display form is derived from exact UTF-16 units")
}

fn jsonrpc_method_is(method: &jsonrpc::JsonRpcString, expected: &str) -> bool {
    method
        .code_units()
        .iter()
        .copied()
        .eq(expected.encode_utf16())
}

fn concat_source_strings(parts: &[&Utf16JsonProjection]) -> Utf16JsonProjection {
    let units = parts
        .iter()
        .flat_map(|part| part.string_units("").unwrap_or_default())
        .collect();
    source_string_units(units)
}

pub(crate) fn prepend_source_text(
    prefix: &str,
    source: &Utf16JsonProjection,
) -> Utf16JsonProjection {
    let mut units = prefix.encode_utf16().collect::<Vec<_>>();
    units.extend(source.string_units("").unwrap_or_default());
    source_string_units(units)
}

fn truncate_source_description_at_limit(
    source: &Utf16JsonProjection,
    limit: usize,
) -> Utf16JsonProjection {
    let Some(mut units) = source.string_units("") else {
        return source.clone();
    };
    if units.len() <= limit {
        return source.clone();
    }
    let mut end = limit;
    if end > 0 && (0xD800..=0xDBFF).contains(&units[end - 1]) {
        end -= 1;
    }
    units.truncate(end);
    units.extend("… [truncated]".encode_utf16());
    source_string_units(units)
}

pub(crate) fn truncate_source_description(source: &Utf16JsonProjection) -> Utf16JsonProjection {
    truncate_description_source(source, false)
}

/// Apply the Claude Code 2.1.322 UTF-16 description budget. Deferred MCP
/// descriptions retain 16,384 units; ordinary descriptions and server
/// instructions retain 4,096. A valid host override applies to both.
#[must_use]
pub fn truncate_description_source(
    source: &Utf16JsonProjection,
    deferred: bool,
) -> Utf16JsonProjection {
    let key = format!("{}MAX_MCP_DESCRIPTION_LENGTH", branding::ENV_PREFIX);
    let limit = description_length_limit_from_env(std::env::var(key).ok().as_deref(), deferred);
    truncate_source_description_at_limit(source, limit)
}

fn deserialize_required_source_string<'de, D>(
    deserializer: D,
) -> Result<Utf16JsonProjection, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let source = lingxi_core::types::utf16_json::raw_json_serde::deserialize(deserializer)?;
    if source.string_units("").is_some() {
        Ok(source)
    } else {
        Err(serde::de::Error::custom("MCP field must be a JSON string"))
    }
}

fn deserialize_optional_source_string<'de, D>(
    deserializer: D,
) -> Result<Option<Utf16JsonProjection>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let source = lingxi_core::types::utf16_json::raw_json_serde::deserialize_option(deserializer)?;
    match source {
        None => Ok(None),
        Some(source) if source.at_pointer("").is_some_and(|value| value.is_null()) => Ok(None),
        Some(source) if source.string_units("").is_some() => Ok(Some(source)),
        Some(_) => Err(serde::de::Error::custom(
            "MCP field must be a string or null",
        )),
    }
}

fn source_object() -> Utf16JsonProjection {
    Utf16JsonProjection::parse("{}").expect("constant empty object is valid JSON")
}

fn source_member(source: &Utf16JsonProjection, key: &str) -> Option<Utf16JsonProjection> {
    source
        .subprojection_property_units(&key.encode_utf16().collect::<Vec<_>>())
        .ok()
}

fn source_null() -> Utf16JsonProjection {
    Utf16JsonProjection::parse("null").expect("constant null is valid JSON")
}

fn null_projection() -> Utf16JsonProjection {
    Utf16JsonProjection::parse("null").expect("null JSON")
}

/// Discover the initial catalog using the same cursor, retry and telemetry
/// rules as a live refresh. The platform still owns the raw DTO decoder.
/// A failed later page must never publish a prefix of the catalog.
pub async fn list_transport_catalog<T>(
    connection: Arc<jsonrpc::Connection>,
    protocol: Option<McpNegotiatedProtocol>,
    elicitation: lingxi_core::host::McpElicitationMode,
    method: &'static str,
    decode: fn(&str) -> Result<Vec<T>, serde_json::Error>,
) -> Result<Vec<T>, lingxi_core::host::McpError> {
    if !matches!(
        method,
        "tools/list" | "prompts/list" | "resources/list" | "resources/templates/list"
    ) {
        return Err(lingxi_core::host::McpError::Internal(
            "Expected a catalog method".into(),
        ));
    }
    let endpoint = CatalogEndpoint {
        connection: &connection,
        protocol: protocol.as_ref(),
        elicitation,
        timeout: Some(connection.default_request_timeout()),
    };
    list_catalog_pages(method, endpoint, |source, raw| {
        let cursor = decode_next_cursor(source.subprojection("/nextCursor").ok())?;
        // The modern driver and the legacy tools/list decoder can both
        // normalize catalog entries before the transport sees them.
        let encoded;
        let json = match raw {
            Some(original) => original,
            None => {
                encoded = source
                    .to_json_string()
                    .map_err(|error| McpClientError::Deserialize(error.to_string().into()))?;
                &encoded
            }
        };
        let items =
            decode(json).map_err(|error| McpClientError::Deserialize(error.to_string().into()))?;
        Ok((items, cursor))
    })
    .await
    .map_err(|error| match error {
        McpClientError::Result(McpResultError::Sdk(error)) => {
            lingxi_core::host::McpError::Result(error)
        }
        error => lingxi_core::host::McpError::Internal(
            error
                .source_diagnostic()
                .unwrap_or_else(|| error.to_string().into()),
        ),
    })
}

struct CatalogEndpoint<'a> {
    connection: &'a Arc<jsonrpc::Connection>,
    protocol: Option<&'a McpNegotiatedProtocol>,
    elicitation: lingxi_core::host::McpElicitationMode,
    timeout: Option<std::time::Duration>,
}

impl CatalogEndpoint<'_> {
    fn modern(&self) -> Option<&McpNegotiatedProtocol> {
        self.protocol.filter(|p| p.era == McpProtocolEra::Modern)
    }

    async fn page(
        &self,
        method: &str,
        mut params: JsonProjection,
        abandoned: &mut Vec<lingxi_core::host::mcp_result::RpcCallCancellationGuard>,
    ) -> Result<(JsonProjection, Option<String>), McpResultError> {
        if let Some(protocol) = self.modern() {
            params
                .set_field("_meta", modern_meta(&protocol.version, self.elicitation))
                .expect("catalog parameters are objects");
            return drive_modern_request(
                &JsonrpcMcpResultIo {
                    connection: self.connection.clone(),
                    client_capabilities: lingxi_core::host::mcp_client_capabilities(
                        self.elicitation,
                    ),
                },
                method,
                params,
                McpInputRequiredOptions::default(),
            )
            .await
            .map(|page| (page, None));
        }

        let source = params
            .to_json_string()
            .expect("catalog parameters are JSON");
        let call = self
            .connection
            .start_call_raw_json_unbounded(method, source)?;
        let id = call.id().clone();
        // A live refresh has a single deadline across pages and retries.
        // If its owner drops this future, release the server-side request too.
        let mut pending = self.timeout.is_none().then(|| {
            lingxi_core::host::mcp_result::RpcCallCancellationGuard::new(
                self.connection.clone(),
                id.clone(),
                Some("Catalog request cancelled".into()),
            )
        });
        let reply = match self.timeout {
            Some(timeout) => tokio::time::timeout(timeout, call.wait_raw_json())
                .await
                .unwrap_or(Err(jsonrpc::RouterError::Timeout(timeout))),
            None => call.wait_raw_json().await,
        };
        if let Some(guard) = pending.as_mut() {
            guard.disarm();
        }
        // A non-resumable HTTP stream ended before it answered. Release
        // the abandoned server request once its replacement has settled,
        // even on cancellation. Only the router supplies the request id.
        if matches!(&reply, Err(jsonrpc::RouterError::Remote(remote))
            if incomplete_list_stream(remote))
        {
            abandoned.push(
                lingxi_core::host::mcp_result::RpcCallCancellationGuard::new(
                    self.connection.clone(),
                    id,
                    Some("AbortError: The operation was aborted.".into()),
                ),
            );
        }
        let result = reply.map_err(jsonrpc::ConnectionError::Router)?;
        JsonProjection::parse(&result)
            .map(|mut page| {
                if method == "tools/list" {
                    lingxi_core::host::mcp_result::normalize_catalog_tools(
                        &mut page,
                        McpProtocolEra::Legacy,
                    );
                    (page, None)
                } else {
                    (page, Some(result))
                }
            })
            .map_err(|error| {
                lingxi_core::host::mcp_result::McpSdkError::new(
                    "INVALID_RESULT",
                    error.to_string(),
                    None,
                )
                .into()
            })
    }
}

fn incomplete_list_stream(error: &jsonrpc::ResponseError) -> bool {
    error.code == -32_001
        && error.data.as_ref().is_some_and(|data| {
            JsonProjection::parse(data.as_json()).is_ok_and(|data| {
                data.string_at("/nativeFailure") == Some("incomplete-list-stream")
            })
        })
}

async fn list_catalog_pages<T>(
    method: &'static str,
    endpoint: CatalogEndpoint<'_>,
    decode: impl Fn(
        &JsonProjection,
        Option<&str>,
    ) -> Result<(Vec<T>, Option<JsonProjection>), McpClientError>,
) -> Result<Vec<T>, McpClientError> {
    // Claude Code's modern `client.listTools()` path reports one aggregate
    // event, while legacy tools plus every prompts/resources traversal use
    // the page-level helper. The distinction is observable: aggregate
    // success is emitted even for one page and omits `pageCount`.
    let aggregate_tools = method == "tools/list" && endpoint.modern().is_some();
    let mut abandoned = Vec::new();
    let mut emitted_error = false;
    let mut retry_index = 0_usize;
    'retry: loop {
        let mut items = Vec::new();
        let mut cursor: Option<JsonProjection> = None;
        let mut sent_cursor_identities = BTreeSet::new();
        let mut page_count = 0_usize;
        loop {
            if let Some(cursor) = cursor.as_ref() {
                sent_cursor_identities.insert(pagination_cursor_identity(cursor));
            }
            let mut fields = Vec::new();
            if let Some(cursor) = cursor.clone() {
                fields.push(("cursor".to_owned(), cursor));
            }
            let params = Utf16JsonProjection::object(fields)
                .expect("paginated MCP request fields are unique");
            let (source, raw) = match endpoint.page(method, params, &mut abandoned).await {
                Ok(value) => value,
                Err(error) => {
                    if !aggregate_tools && page_count > 0 && !emitted_error {
                        emit_list_paginated(
                            method,
                            Some(page_count),
                            items.len(),
                            "error",
                            Some("pages"),
                        );
                        emitted_error = true;
                    }
                    if matches!(&error, McpResultError::Connection(rpc) if retryable_list_connection_error(rpc))
                    {
                        if let Some(delay) = MCP_LIST_RETRY_DELAYS.get(retry_index).copied() {
                            retry_index += 1;
                            tracing::debug!(
                                target: "lingxi_mcp::client",
                                method,
                                delay_ms = delay.as_millis(),
                                "{method} failed ({error}); retrying",
                            );
                            tokio::time::sleep(delay).await;
                            continue 'retry;
                        }
                    }
                    return Err(mcp_client_error_from_result(error));
                }
            };

            // The oracle increments pageCount immediately after a response
            // arrives, before schema decoding. A malformed second page is
            // therefore reported as pageCount=2 with only page-one items.
            page_count += 1;
            let (page_items, next_cursor) = match decode(&source, raw.as_deref()) {
                Ok(page) => page,
                Err(error) => {
                    if !aggregate_tools && !emitted_error {
                        emit_list_paginated(
                            method,
                            Some(page_count),
                            items.len(),
                            "error",
                            Some("pages"),
                        );
                    }
                    return Err(error);
                }
            };
            let repeated_cursor = next_cursor.as_ref().is_some_and(|next| {
                sent_cursor_identities.contains(&pagination_cursor_identity(next))
            });
            items.extend(page_items);
            cursor = next_cursor;

            let capped = cursor.is_some() && !repeated_cursor && page_count >= MAX_MCP_LIST_PAGES;
            if cursor.is_none() || repeated_cursor || capped {
                if aggregate_tools {
                    if capped {
                        emit_list_paginated(method, None, 0, "capped", Some("aggregate"));
                        return Err(McpClientError::Rpc(
                            format!("{method} pagination exceeded {MAX_MCP_LIST_PAGES} pages")
                                .into(),
                        ));
                    }
                    emit_list_paginated(method, None, items.len(), "complete", Some("aggregate"));
                    return Ok(items);
                }
                // Ordinary one-page success is intentionally silent. The
                // oracle reports this `pages` source only after traversing
                // multiple pages; its aggregate tools helper is separate.
                if page_count > 1 {
                    emit_list_paginated(
                        method,
                        Some(page_count),
                        items.len(),
                        if capped { "capped" } else { "complete" },
                        Some("pages"),
                    );
                }
                if capped {
                    tracing::warn!(
                        target: "lingxi_mcp::client",
                        "{method}: stopped at {} pages with more pending",
                        MAX_MCP_LIST_PAGES,
                    );
                }
                return Ok(items);
            }
        }
    }
}

fn retryable_list_connection_error(error: &jsonrpc::ConnectionError) -> bool {
    if let jsonrpc::ConnectionError::Router(jsonrpc::RouterError::Remote(remote)) = error {
        if let Some(data) = remote
            .data
            .as_ref()
            .and_then(|d| JsonProjection::parse(d.as_json()).ok())
        {
            if let Some(status) = data.number_at("/httpStatus") {
                if (400.0..500.0).contains(&status) {
                    return false;
                }
            }
            if data.string_at("/nativeFailure") == Some("transport")
                || incomplete_list_stream(remote)
            {
                return true;
            }
        }
    }
    if let Some(status) = error
        .to_string()
        .split("MCP_HTTP_STATUS=")
        .nth(1)
        .and_then(|metadata| metadata.split(';').next())
        .and_then(|status| status.parse::<u16>().ok())
    {
        return !(400..500).contains(&status);
    }
    match error {
        jsonrpc::ConnectionError::Router(jsonrpc::RouterError::Remote(remote)) => {
            !matches!(remote.code, -32_001 | -32_602 | -32_601 | -32_600)
                && !(400..500).contains(&remote.code)
        }
        jsonrpc::ConnectionError::Router(
            jsonrpc::RouterError::Timeout(_) | jsonrpc::RouterError::Deserialize(_),
        ) => false,
        jsonrpc::ConnectionError::Router(
            jsonrpc::RouterError::WriterClosed
            | jsonrpc::RouterError::WrongResponseId { .. }
            | jsonrpc::RouterError::Serialize(_),
        )
        | jsonrpc::ConnectionError::Codec(_)
        | jsonrpc::ConnectionError::Broker(_) => true,
    }
}

/// Claude Code 2.1.322 ordinary MCP description/instruction UTF-16 budget.
pub const MAX_MCP_DESCRIPTION_LENGTH: usize = 4096;
/// Description budget used when a tool is loaded through MCP tool search.
pub const MAX_DEFERRED_MCP_DESCRIPTION_LENGTH: usize = 16_384;

fn mcp_description_length_limit() -> usize {
    let key = format!("{}MAX_MCP_DESCRIPTION_LENGTH", branding::ENV_PREFIX);
    mcp_description_length_limit_from_env(std::env::var(key).ok().as_deref())
}

fn mcp_description_length_limit_from_env(value: Option<&str>) -> usize {
    description_length_limit_from_env(value, false)
}

fn description_length_limit_from_env(value: Option<&str>, deferred: bool) -> usize {
    let parsed = value.and_then(|value| {
        let value = value.trim_matches(|character| {
            matches!(character,
                '\u{0009}'..='\u{000d}' | ' ' | '\u{00a0}' | '\u{1680}'
                    | '\u{2000}'..='\u{200a}' | '\u{2028}' | '\u{2029}' | '\u{202f}'
                    | '\u{205f}' | '\u{3000}' | '\u{feff}'
            )
        });
        let digits = value.strip_prefix('+').unwrap_or(value);
        if digits.is_empty() || !digits.bytes().all(|byte| byte.is_ascii_digit()) {
            return None;
        }
        // The oracle's typed env table uses int({ min: 1, digitsOnly: true }).
        // A finite positive limit larger than usize never truncates any Rust
        // string, so saturate it rather than reverting to the default cap.
        let number = digits.parse::<f64>().ok()?;
        if !number.is_finite() || number < 1.0 {
            return None;
        }
        Some(digits.parse::<usize>().unwrap_or(usize::MAX))
    });
    parsed.unwrap_or(if deferred {
        MAX_DEFERRED_MCP_DESCRIPTION_LENGTH
    } else {
        MAX_MCP_DESCRIPTION_LENGTH
    })
}

/// Truncate using the configured UTF-16 code-unit budget, preserving complete
/// Unicode scalar values. Claude Code 2.1.286 `Yr`/`re` drops a high surrogate
/// at the cut and appends the exact `"… [truncated]"` suffix outside the budget.
/// Returns a borrowed `Cow` when no truncation is required.
#[must_use]
pub fn truncate_description(text: &str) -> Cow<'_, str> {
    truncate_description_at_limit(text, mcp_description_length_limit())
}

fn truncate_description_at_limit(text: &str, limit: usize) -> Cow<'_, str> {
    let mut remaining = limit;
    for (offset, character) in text.char_indices() {
        let units = character.len_utf16();
        if units > remaining {
            return Cow::Owned(format!("{}… [truncated]", &text[..offset]));
        }
        remaining -= units;
    }
    Cow::Borrowed(text)
}

#[cfg(test)]
mod description_truncation_tests {
    use super::*;

    #[test]
    fn descriptions_322_match_native_json_bytes() {
        let fixture: serde_json::Value =
            serde_json::from_str(include_str!("../tests/fixtures/mcp_2_1_322.json"))
                .expect("native MCP fixture");
        for case in fixture["descriptionCases"].as_array().expect("cases") {
            let pattern: Vec<u16> = case["inputUnits"]
                .as_array()
                .unwrap()
                .iter()
                .map(|unit| u16::try_from(unit.as_u64().unwrap()).unwrap())
                .collect();
            let units = pattern.repeat(usize::try_from(case["repeat"].as_u64().unwrap()).unwrap());
            let source = source_string_units(units);
            let env = case["envLimit"].as_u64().map(|value| value.to_string());
            let limit = description_length_limit_from_env(
                env.as_deref(),
                case["deferred"].as_bool().unwrap(),
            );
            assert_eq!(limit as u64, case["expectedLimit"].as_u64().unwrap());
            let actual = truncate_source_description_at_limit(&source, limit);
            assert_eq!(
                actual.to_json_string().unwrap(),
                case["expectedJson"].as_str().unwrap(),
                "limit={limit} input={:?}",
                case["inputUnits"],
            );
        }
    }

    #[test]
    fn description_limit_matches_typed_positive_integer_env() {
        for value in [
            None,
            Some(""),
            Some("0"),
            Some("-1"),
            Some("1.5"),
            Some("2e3"),
            Some("12chars"),
        ] {
            assert_eq!(
                mcp_description_length_limit_from_env(value),
                MAX_MCP_DESCRIPTION_LENGTH,
                "{value:?}"
            );
        }
        for (value, expected) in [
            ("1", 1),
            ("  +4  ", 4),
            ("\u{feff}+4\u{00a0}", 4),
            ("0002", 2),
            ("8192", 8192),
        ] {
            assert_eq!(mcp_description_length_limit_from_env(Some(value)), expected);
        }
        assert_eq!(
            mcp_description_length_limit_from_env(Some("18446744073709551616")),
            usize::MAX
        );
        assert_eq!(
            mcp_description_length_limit_from_env(Some(&"9".repeat(400))),
            MAX_MCP_DESCRIPTION_LENGTH
        );
    }

    #[test]
    fn description_truncation_counts_utf16_and_drops_a_split_surrogate_pair() {
        for (text, limit, expected) in [
            ("a😀b", 1, "a… [truncated]"),
            ("a😀b", 2, "a… [truncated]"),
            ("a😀b", 3, "a😀… [truncated]"),
            ("a😀b", 4, "a😀b"),
            ("😀", 1, "… [truncated]"),
            ("e\u{301}好", 2, "e\u{301}… [truncated]"),
            ("", 0, ""),
        ] {
            assert_eq!(truncate_description_at_limit(text, limit), expected);
        }
        let text = "😀".repeat(1025);
        assert_eq!(
            truncate_description_at_limit(&text, 2048),
            format!("{}… [truncated]", "😀".repeat(1024))
        );
    }

    #[test]
    fn description_truncation_preserves_boundary_and_larger_override() {
        let text = "a".repeat(4096);
        assert!(matches!(
            truncate_description_at_limit(&text, 4096),
            Cow::Borrowed(_)
        ));
        assert_eq!(
            truncate_description_at_limit(&text, 2048),
            format!("{}… [truncated]", "a".repeat(2048))
        );
        assert!(matches!(
            truncate_description_at_limit("é😀", 3),
            Cow::Borrowed(_)
        ));
    }
}

/// Strip dangerous Unicode categories from a single string — a 1:1 port of
/// the TypeScript `partiallySanitizeUnicode` from `utils/sanitization.ts`.
///
/// Defends against ASCII Smuggling / Hidden Prompt Injection (HackerOne
/// #3086545): invisible Unicode characters (Tag characters, zero-width
/// joiners, format controls, private-use areas) can be injected by a
/// malicious MCP server into tool names/descriptions where they are
/// invisible to users but visible to the model.
///
/// Steps (mirrors TS exactly):
/// 1. Apply Unicode NFC normalization (Rust `unicode-normalization` NFC;
///    TS uses NFKC — NFKC strips more ligatures/widths but for the
///    dangerous categories removed next, NFC and NFKC are equivalent).
/// 2. Remove `\p{Cf}` (format controls), `\p{Co}` (private-use), `\p{Cn}`
///    (unassigned/noncharacters) — covers the whole dangerous set; matches
///    the TS `[\p{Cf}\p{Co}\p{Cn}]` /gu regex.
/// 3. Apply explicit fallback ranges in case property-class matching misses
///    edge cases (mirrors TS `.replace(...)` chain):
///    - U+200B–U+200F zero-width spaces / LTR-RTL marks
///    - U+202A–U+202E directional formatting
///    - U+2066–U+2069 directional isolates
///    - U+FEFF byte-order mark
///    - U+E000–U+F8FF Basic Multilingual Plane private-use area
/// 4. Repeat until stable (≤10 iterations), then return. TS crashes on
///    10-iteration overflow; here we just return the partially-sanitized
///    string (safe degradation — the caller does not need to crash).
#[must_use]
pub fn partially_sanitize_unicode(input: &str) -> String {
    use unicode_normalization::UnicodeNormalization;
    let mut current = input.nfc().collect::<String>();
    let mut previous = String::new();
    let mut iterations = 0u8;
    const MAX_ITER: u8 = 10;

    while current != previous && iterations < MAX_ITER {
        previous = current.clone();
        // Filter chars belonging to dangerous Unicode general categories.
        // unicode_normalization does not expose category lookups, so we use
        // the `unicode-general-category` crate via the `char_is_dangerous`
        // helper below.
        current = current.chars().filter(|c| !char_is_dangerous(*c)).collect();
        // Explicit fallback ranges (mirrors TS method 2).
        current = current
            .chars()
            .filter(|&c| {
                !matches!(c,
                    '\u{200B}'..='\u{200F}' // zero-width spaces, LTR/RTL marks
                    | '\u{202A}'..='\u{202E}' // directional formatting
                    | '\u{2066}'..='\u{2069}' // directional isolates
                    | '\u{FEFF}'              // byte-order mark
                    | '\u{E000}'..='\u{F8FF}' // BMP private-use area
                )
            })
            .collect();
        iterations += 1;
    }
    current
}

/// Returns `true` when `c` belongs to a dangerous Unicode general category
/// that `partiallySanitizeUnicode` strips: Cf (format controls), Co
/// (private-use), or Cn (unassigned/noncharacters).
///
/// Implemented without an external crate by checking the known code-point
/// ranges for each category, which are stable per Unicode standard.
fn char_is_dangerous(c: char) -> bool {
    let cp = c as u32;
    // Cn (unassigned noncharacters): U+FDD0–U+FDEF and the per-plane
    // noncharacters U+xFFFE / U+xFFFF.
    let is_noncharacter =
        matches!(cp, 0xFDD0..=0xFDEF) || (cp & 0xFFFF) == 0xFFFE || (cp & 0xFFFF) == 0xFFFF;
    // Co (private-use): BMP U+E000–U+F8FF, plane-15 U+F0000–U+FFFFF,
    // plane-16 U+100000–U+10FFFF.
    let is_private_use = matches!(cp, 0xE000..=0xF8FF | 0xF0000..=0xFFFFF | 0x100000..=0x10FFFF);
    // Cf (format controls): a stable enumerated set. Key members:
    // soft-hyphen, directional controls, joiners, tags, variation selectors,
    // interlinear annotation, Arabic/Hebrew specials, etc.
    // We list the contiguous blocks; isolated Cf characters inside blocks
    // already handled by the explicit fallback ranges below are included for
    // completeness (double-removal is harmless).
    let is_format = matches!(
        cp,
        0x00AD        // SOFT HYPHEN
        | 0x0600..=0x0605 // Arabic number signs
        | 0x061C        // Arabic Letter Mark
        | 0x06DD        // Arabic End of Ayah
        | 0x070F        // Syriac Abbreviation Mark
        | 0x0890..=0x0891 // Arabic pound/piastre
        | 0x08E2        // Arabic disputed end of ayah
        | 0x180E        // Mongolian vowel separator
        | 0x200B..=0x200F // zero-width + LTR/RTL
        | 0x202A..=0x202E // directional formatting
        | 0x2060..=0x2064 // word joiner + invisible
        | 0x2066..=0x206F // directionality + deprecated
        | 0xFEFF        // BOM / ZWNBSP
        | 0xFFF9..=0xFFFB // interlinear annotation
        | 0x110BD       // Kaithi number sign
        | 0x110CD       // Kaithi number sign above
        | 0x13430..=0x1343F // Egyptian Hieroglyph formatting
        | 0x1BCA0..=0x1BCA3 // Shorthand format controls
        | 0x1D173..=0x1D17A // Musical symbol begin/end
        | 0xE0001        // Language tag
        | 0xE0020..=0xE007F // Tags block
    );
    is_noncharacter || is_private_use || is_format
}

/// Recursively sanitize all string values in a `serde_json::Value`, 1:1 with
/// the TypeScript `recursivelySanitizeUnicode` from `utils/sanitization.ts`.
///
/// * Strings → [`partially_sanitize_unicode`]
/// * Arrays → element-wise recursion
/// * Objects → key + value recursion
/// * Primitives (number, bool, null) → unchanged
#[must_use]
pub fn recursively_sanitize_unicode(value: serde_json::Value) -> serde_json::Value {
    match value {
        serde_json::Value::String(s) => serde_json::Value::String(partially_sanitize_unicode(&s)),
        serde_json::Value::Array(arr) => {
            serde_json::Value::Array(arr.into_iter().map(recursively_sanitize_unicode).collect())
        }
        serde_json::Value::Object(obj) => {
            let sanitized = obj
                .into_iter()
                .map(|(k, v)| {
                    let k2 = partially_sanitize_unicode(&k);
                    (k2, recursively_sanitize_unicode(v))
                })
                .collect();
            serde_json::Value::Object(sanitized)
        }
        other => other, // numbers, booleans, null — unchanged
    }
}

/// Parsed body of an MCP `initialize` response.
///
/// `capabilities` is left as a raw JSON value because the wire shape uses
/// per-feature *objects* (e.g. `"tools": {}`) but the trait DTO only
/// surfaces booleans. The conversion happens in [`decode_server_capabilities`].
#[derive(Debug, Deserialize)]
struct InitializeResponse {
    #[serde(
        default = "source_null",
        with = "lingxi_core::types::utf16_json::raw_json_serde"
    )]
    capabilities: Utf16JsonProjection,
    /// Server-provided free-form instructions appended to the system prompt.
    /// Truncated to [`MAX_MCP_DESCRIPTION_LENGTH`] on receipt (matches
    /// `claude-code/src/services/mcp/client.ts:1163-1166`).
    #[serde(
        default,
        deserialize_with = "lingxi_core::types::utf16_json::raw_json_serde::deserialize_option"
    )]
    instructions: Option<JsonProjection>,
}

/// Decode the server's capability JSON object into the trait DTO.
///
/// MCP servers send capability *objects* (e.g. `"tools": {}`); the DTO
/// collapses the common wire shape down to booleans. Presence of the key
/// (even with an empty object value) is treated as `true`. The one strict
/// extension bit currently lifted into the DTO is
/// `io.modelcontextprotocol/skills.directoryRead`.
fn decode_server_capabilities(raw: &Utf16JsonProjection) -> ServerCapabilitiesDto {
    let has = |key: &str| raw.get_property(key).is_some();
    let directory_read = raw
        .get_property("extensions")
        .and_then(|value| value.get_property("io.modelcontextprotocol/skills"))
        .and_then(|value| value.get_property("directoryRead"))
        .and_then(|value| value.as_bool())
        == Some(true);
    let experimental = source_member(raw, "experimental")
        .filter(|value| {
            value
                .at_pointer("")
                .and_then(|view| view.object_entries())
                .is_some()
        })
        .unwrap_or_else(source_object);
    let extensions = source_member(raw, "extensions")
        .filter(|value| {
            value
                .at_pointer("")
                .and_then(|view| view.object_entries())
                .is_some()
        })
        .unwrap_or_else(source_object);
    ServerCapabilitiesDto {
        tools: has("tools"),
        resources: has("resources"),
        prompts: has("prompts"),
        logging: has("logging"),
        directory_read,
        experimental,
        extensions,
    }
}

pub(crate) fn modern_meta(
    version: &str,
    elicitation: lingxi_core::host::McpElicitationMode,
) -> Utf16JsonProjection {
    Utf16JsonProjection::object(vec![
        (
            "io.modelcontextprotocol/protocolVersion".into(),
            source_string(version),
        ),
        (
            "io.modelcontextprotocol/clientInfo".into(),
            Utf16JsonProjection::object(vec![
                ("name".into(), source_string(crate::CLIENT_NAME)),
                ("title".into(), source_string(crate::CLIENT_TITLE)),
                ("version".into(), source_string(env!("CARGO_PKG_VERSION"))),
                (
                    "description".into(),
                    source_string("An agentic coding tool"),
                ),
                ("websiteUrl".into(), source_string(crate::MCP_WEBSITE_URL)),
            ])
            .expect("fixed MCP client info fields are unique"),
        ),
        (
            "io.modelcontextprotocol/clientCapabilities".into(),
            lingxi_core::host::mcp_client_capabilities(elicitation),
        ),
    ])
    .expect("fixed MCP metadata fields are unique")
}

fn modern_request_requires_meta(method: &str) -> bool {
    matches!(
        method,
        "tools/list"
            | "tools/call"
            | "subscriptions/listen"
            | "completion/complete"
            | "prompts/list"
            | "prompts/get"
            | "resources/list"
            | "resources/read"
            | "resources/templates/list"
            | "resources/directory/read"
    )
}

fn modern_request_requires_result_type(method: &str) -> bool {
    modern_request_requires_meta(method)
}

/// Async MCP client built on top of a [`jsonrpc::Connection`].
///
/// One instance per server connection; owns its `Connection` and inbound
/// handler registrations.
pub struct McpClient {
    /// Validity belongs to this connection generation, including empty lists.
    pub(crate) resources_invalid: std::sync::atomic::AtomicBool,
    /// Same frozen capability authority used by the owning connection attempt.
    elicitation: lingxi_core::host::McpElicitationCapabilities,
    /// claude-code `transportErrorState.pendingElicitations` — how many
    /// elicitations this connection has OPEN right now. Shared with the
    /// registered `elicitation/create` handler, which owns the increment and
    /// the decrement-on-drop; see [`Self::has_pending_elicitation`].
    elicitation_pending: Arc<AtomicUsize>,
    /// Logical server name (used in tool full-names and error messages).
    server_name: String,
    /// Absolute cwd advertised to the server via `roots/list`.
    #[allow(dead_code)] // read indirectly via the registered RootsListHandler
    cwd: PathBuf,
    /// Underlying JSON-RPC connection produced by the platform transport.
    #[allow(dead_code)] // wired further in Tasks 9-12 (tools/list, ...)
    connection: Arc<jsonrpc::Connection>,
    /// Server capabilities snapshot from the `initialize` response.
    server_capabilities: RwLock<Option<ServerCapabilitiesDto>>,
    /// The RAW `capabilities` object from the `initialize` response, kept
    /// alongside the decoded [`ServerCapabilitiesDto`].
    ///
    /// [`decode_server_capabilities`] now carries the strict
    /// `directory_read` bit into [`ServerCapabilitiesDto`], so the production
    /// directory-listing path no longer depends on this raw cache. The raw
    /// object is still kept for direct-client initialize semantics, precise
    /// extension reads beyond the DTO surface, and byte-faithful tests.
    raw_server_capabilities: RwLock<Option<Utf16JsonProjection>>,
    /// Server-provided instructions string from the `initialize` response,
    /// truncated to [`MAX_MCP_DESCRIPTION_LENGTH`] chars on receipt
    /// (matches claude-code `client.ts:1163-1166`).
    server_instructions: RwLock<Option<JsonProjection>>,
    /// Per-server `tools/call` timeout (ms) from the resolved
    /// [`crate::McpServerConfig::timeout_ms`]; fed to [`mcp_tool_timeout_for`]
    /// (`BHs`). `None` = fall back to the `MCP_TOOL_TIMEOUT` env / default.
    config_timeout_ms: Option<u64>,
    /// Server-level `alwaysLoad` ([`crate::McpServerConfig::always_load`]): when
    /// `true`, every tool this client lists is marked `always_load` so it is
    /// never deferred behind tool search.
    config_always_load: bool,
    /// Config-side per-tool declarations used to resolve permission policy.
    config_tools: Vec<McpConfiguredToolPolicyDto>,
    /// Effective host/org ceilings keyed by raw upstream tool name.
    config_tool_permissions: BTreeMap<String, McpPermissionCeiling>,
    /// Strictest ceiling computed for the most recent tools/list response.
    /// Kept out of `McpToolDto` to preserve the discovery-cache wire shape.
    effective_permission_ceilings: std::sync::RwLock<BTreeMap<String, McpPermissionCeiling>>,
    /// Schema decisions that removed tools from the most recent tools/list
    /// result. The registry scopes this snapshot to the connection generation.
    dropped_tools: RwLock<Vec<McpDroppedToolRecord>>,
    /// One connection-owned MCP output-schema session, plus the compiled
    /// plans from the latest `tools/list` response.
    output_schema_validator: Option<Arc<dyn JsonSchemaValidator>>,
    output_schema_plans: RwLock<McpOutputSchemaCatalog>,
    /// Wire names from the current catalog, indexed by canonical and
    /// display-based call identifiers. Never reconstructed from replacement text.
    wire_tool_names: RwLock<HashMap<String, Utf16JsonProjection>>,
    authored_server_name: Utf16JsonProjection,
    /// Transport kind of the underlying connection, feeding the `GLd` idle-timeout
    /// resolver ([`mcp_tool_idle_timeout_for`]): stdio → 30 min default, remote →
    /// 5 min, in-process (IDE/SDK) → no idle timeout. Defaults to
    /// [`McpTransportKind::Stdio`] (claude-code's `e?.type ?? "stdio"`) until the
    /// registry sets the real kind via [`Self::with_transport_kind`].
    transport_kind: McpTransportKind,
    /// The server's connection URL, when it has one (`None` for `stdio`).
    /// Feeds the §20a per-server schema-normalization gate
    /// ([`crate::tool_schema::decide_tool_schema`]) the same way
    /// `protocol_negotiation.rs`'s denylist gate consults a server's URL.
    /// Defaults to `None` (byte-identical to omitting [`Self::with_server_url`]
    /// entirely) until a caller threads the resolved
    /// [`crate::McpTransportSpec`]'s URL through — no production call site
    /// does yet; see the §20a batch report.
    server_url: Option<String>,
    /// Protocol result envelope selected by the transport handshake.
    negotiated: McpNegotiatedProtocol,
    oauth_credential: Option<crate::oauth::retry_storage::OAuthCredentialIdentity>,
}

#[derive(Debug, Clone)]
enum OutputSchemaCompileFailure {
    Invalid(Utf16JsonProjection),
    MissingTool,
}

/// Host-only handoff invoked immediately before a physical tool RPC.
pub type McpOutputSchemaCallback = Arc<dyn Fn(McpOutputSchemaSnapshot) + Send + Sync>;

/// Immutable validation decision captured for one tool dispatch, including a
/// deterministic compilation failure or the absence of an output schema.
/// Keeping this handle alive retains its catalog's compiled-plan lease.
#[derive(Clone)]
pub struct McpOutputSchemaSnapshot {
    full_name: String,
    plan: Option<Result<Arc<dyn CompiledJsonSchema>, OutputSchemaCompileFailure>>,
}

#[derive(Default)]
pub(crate) struct McpOutputSchemaCatalog {
    // Keep catalog rows distinct: different raw tool names can normalize to
    // the same model-facing FQN. Compilation still shares one ordered session.
    rows: Vec<McpOutputSchemaSnapshot>,
    by_model_name: HashMap<String, usize>,
    by_raw_tool_name: HashMap<String, usize>,
    initialized: bool,
}

impl McpOutputSchemaCatalog {
    pub(crate) fn snapshot(
        &self,
        full_name: &str,
        raw_tool_name: Option<&str>,
    ) -> Option<McpOutputSchemaSnapshot> {
        let row = match raw_tool_name {
            Some(raw) => self.by_raw_tool_name.get(raw),
            None => self.by_model_name.get(full_name),
        }?;
        let snapshot = &self.rows[*row];
        (snapshot.full_name == full_name).then(|| snapshot.clone())
    }
}

impl McpOutputSchemaSnapshot {
    pub(crate) async fn compile_catalog(
        tools: &[McpToolDto],
        validator: Option<&Arc<dyn JsonSchemaValidator>>,
    ) -> Result<McpOutputSchemaCatalog, McpClientError> {
        let session = if tools.iter().any(|tool| tool.output_schema.is_some()) {
            Some(
                validator
                    .ok_or_else(|| {
                        McpClientError::Rpc("MCP output schema validator is unavailable".into())
                    })?
                    .new_session(SchemaProfile::McpOutputSchema2020),
            )
        } else {
            None
        };
        let mut catalog = McpOutputSchemaCatalog {
            initialized: true,
            ..McpOutputSchemaCatalog::default()
        };
        catalog.rows.reserve(tools.len());
        for tool in tools {
            let plan = if let Some(schema) = &tool.output_schema {
                Some(
                    match session
                        .as_ref()
                        .expect("schema session")
                        .compile(schema)
                        .await
                    {
                        Ok(plan) => Ok(plan),
                        Err(SchemaCompileError::InvalidSchema(detail)) => {
                            Err(OutputSchemaCompileFailure::Invalid(detail))
                        }
                        Err(SchemaCompileError::Worker(detail)) => {
                            return Err(McpClientError::Rpc(detail.into()))
                        }
                    },
                )
            } else {
                None
            };
            let row = catalog.rows.len();
            catalog
                .by_model_name
                .entry(tool.full_name.clone())
                .or_insert(row);
            catalog
                .by_raw_tool_name
                .entry(tool.tool_name.clone())
                .or_insert(row);
            catalog.rows.push(Self {
                full_name: tool.full_name.clone(),
                plan,
            });
        }
        Ok(catalog)
    }

    pub(crate) async fn compile(
        full_name: &str,
        schema: Option<&Utf16JsonProjection>,
        validator: Option<&Arc<dyn JsonSchemaValidator>>,
    ) -> Result<Self, McpClientError> {
        let plan = if let Some(schema) = schema {
            let validator = validator.ok_or_else(|| {
                McpClientError::Rpc("MCP output schema validator is unavailable".into())
            })?;
            let session = validator.new_session(SchemaProfile::McpOutputSchema2020);
            Some(match session.compile(schema).await {
                Ok(plan) => Ok(plan),
                Err(SchemaCompileError::InvalidSchema(detail)) => {
                    Err(OutputSchemaCompileFailure::Invalid(detail))
                }
                Err(SchemaCompileError::Worker(detail)) => {
                    return Err(McpClientError::Rpc(detail.into()))
                }
            })
        } else {
            None
        };
        Ok(Self {
            full_name: full_name.to_owned(),
            plan,
        })
    }

    /// Validate with the dispatch-time decision without consulting a live catalog.
    pub async fn parse_output(
        &self,
        output: &Utf16JsonProjection,
    ) -> Result<Utf16JsonProjection, McpClientError> {
        self.ensure_catalog_tool()?;
        let Some(plan) = self.plan.as_ref() else {
            return Ok(output.clone());
        };
        let full_name = &self.full_name;
        let plan = plan.as_ref().map_err(|error| match error {
            OutputSchemaCompileFailure::Invalid(detail) => {
                McpClientError::OutputSchemaCompileInvalid {
                    full_name: full_name.clone(),
                    detail: detail.clone(),
                }
            }
            OutputSchemaCompileFailure::MissingTool => self.missing_tool_error(),
        })?;
        match plan.validate(output).await.map_err(|error| {
            McpClientError::Rpc(
                format!("MCP output schema validation failed for {full_name}: {error}").into(),
            )
        })? {
            JsonSchemaValidation::Valid => Ok(output.clone()),
            JsonSchemaValidation::Invalid { detail, keywords } => {
                Err(McpClientError::OutputSchemaInvalid {
                    full_name: full_name.clone(),
                    detail,
                    keywords,
                })
            }
        }
    }

    fn missing_tool_error(&self) -> McpClientError {
        McpClientError::Rpc(
            format!(
                "MCP live catalog no longer contains tool {}",
                self.full_name
            )
            .into(),
        )
    }

    fn ensure_catalog_tool(&self) -> Result<(), McpClientError> {
        if matches!(
            self.plan,
            Some(Err(OutputSchemaCompileFailure::MissingTool))
        ) {
            Err(self.missing_tool_error())
        } else {
            Ok(())
        }
    }

    async fn validate_result(
        &self,
        mut result: McpToolResultDto,
    ) -> Result<McpToolResultDto, McpClientError> {
        self.ensure_catalog_tool()?;
        if let Some(output) = result.structured_content.as_ref() {
            result.structured_content = Some(self.parse_output(output).await?);
        }
        Ok(result)
    }
}

impl McpClient {
    /// Subscribe to notifications from this live server connection.
    ///
    /// The subscription owns a fresh JSON-RPC broadcast receiver, so each
    /// caller receives an independent stream and dropping it cannot affect
    /// the client or any other subscriber. A lagged receiver emits a synthetic
    /// list-changed notification so callers immediately reconcile against the
    /// authoritative catalog instead of waiting for another server push.
    #[must_use]
    pub fn subscribe_notifications(&self) -> McpNotificationStream {
        let receiver = self.connection.notifications();
        let stream = unfold(receiver, |mut receiver| async move {
            match receiver.recv().await {
                Ok(notification) => Some((
                    McpNotificationDto {
                        method: source_string_units(notification.method.code_units().to_vec()),
                        params: notification.params.map_or_else(source_null, |params| {
                            Utf16JsonProjection::parse(params.as_json())
                                .expect("JSON-RPC notification params are valid source JSON")
                        }),
                    },
                    receiver,
                )),
                // A slow subscriber may have missed the only catalog
                // invalidation in a burst. Force an authoritative resource
                // reconciliation instead of waiting indefinitely for a
                // later notification that may never arrive.
                Err(tokio::sync::broadcast::error::RecvError::Lagged(skipped)) => Some((
                    McpNotificationDto {
                        method: source_string("notifications/resources/list_changed"),
                        params: Utf16JsonProjection::from_serde_value(
                            &serde_json::json!({ "lagged": skipped }),
                        )
                        .expect("fixed lagged notification is JSON"),
                    },
                    receiver,
                )),
                // Closing the connection naturally ends this subscription.
                Err(tokio::sync::broadcast::error::RecvError::Closed) => None,
            }
        });
        Box::pin(stream)
    }

    /// Build a new client wrapping a JSON-RPC `Connection`.
    ///
    /// Registers two inbound request handlers required by the
    /// roots and form/URL elicitation capability advertisement:
    ///
    /// * `roots/list` -> [`RootsListHandler`] returning `file://<cwd>`.
    /// * `elicitation/create` -> [`ElicitationCreateHandler`] returning
    ///   `{"action":"cancel"}` (default-deny until the host UI replaces it).
    ///
    /// The platform-side caller is responsible for resolving `cwd` to an
    /// absolute path before passing it here (typically via
    /// `std::env::current_dir()`).
    ///
    /// Async because `jsonrpc::Connection::register_handler` is async
    /// (the dispatcher map is behind an async `RwLock`). The plan's pseudo-
    /// signature was synchronous; the real M2-02a API requires `.await`.
    pub async fn new(
        server_name: impl Into<String>,
        cwd: PathBuf,
        connection: Arc<jsonrpc::Connection>,
    ) -> Self {
        Self::with_hook_dispatcher(server_name, cwd, connection, None).await
    }

    /// SDK-hosted connections advertise no roots or elicitation capabilities.
    /// Leave those handlers unregistered while preserving generic ping and
    /// the ordinary constructors' platform capability handlers.
    pub async fn new_sdk_hosted(
        server_name: impl Into<String>,
        cwd: PathBuf,
        connection: Arc<jsonrpc::Connection>,
    ) -> Self {
        connection
            .register_handler("ping", Arc::new(SdkPingHandler))
            .await;
        Self::with_roots_and_handlers(
            server_name,
            cwd,
            new_shared_roots(Vec::new()),
            connection,
            None,
            false,
        )
        .await
        .with_transport_kind(McpTransportKind::SdkControl)
    }

    /// Like [`Self::new`], but wires an optional [`HookDispatcher`] into the
    /// registered [`ElicitationCreateHandler`] so an incoming
    /// `elicitation/create` can consult the `Elicitation` hook.
    ///
    /// `dispatcher == None` is byte-identical to [`Self::new`]: the handler
    /// keeps its default `{"action":"cancel"}` behavior. `Some(_)` enables the
    /// hook fire-and-resolve path (claude-code `runElicitationHooks`).
    ///
    /// Advertises ONLY `cwd` on `roots/list` (no additional working dirs) —
    /// use [`Self::with_roots`] to also advertise `--add-dir` / settings
    /// `additionalDirectories` roots.
    pub async fn with_hook_dispatcher(
        server_name: impl Into<String>,
        cwd: PathBuf,
        connection: Arc<jsonrpc::Connection>,
        dispatcher: Option<Arc<dyn HookDispatcher>>,
    ) -> Self {
        Self::with_roots(
            server_name,
            cwd,
            new_shared_roots(Vec::new()),
            connection,
            dispatcher,
        )
        .await
    }

    /// Like [`Self::with_hook_dispatcher`], but also advertises the session's
    /// LIVE additional working directories alongside `cwd` on `roots/list`
    /// (settings `additionalDirectories` union CLI `--add-dir`, plus any
    /// runtime `/add-dir`).
    ///
    /// `additional_roots` is a shared [`SharedRoots`] cell, NOT a snapshot: the
    /// registered [`RootsListHandler`] reads it fresh on every `roots/list`, so
    /// a directory pushed into the cell at runtime (paired with
    /// [`Self::send_roots_list_changed`]) is reflected without a reconnect.
    ///
    /// Matches claude-code 2.1.207 `r1d()`, which returns `roots/list` as
    /// `[cwd, ...additionalWorkingDirectories]` deduped by file URL. Passing an
    /// empty cell is byte-identical to [`Self::with_hook_dispatcher`].
    pub async fn with_roots(
        server_name: impl Into<String>,
        cwd: PathBuf,
        additional_roots: SharedRoots,
        connection: Arc<jsonrpc::Connection>,
        dispatcher: Option<Arc<dyn HookDispatcher>>,
    ) -> Self {
        Self::with_roots_and_handlers(
            server_name,
            cwd,
            additional_roots,
            connection,
            dispatcher,
            true,
        )
        .await
    }

    async fn with_roots_and_handlers(
        server_name: impl Into<String>,
        cwd: PathBuf,
        additional_roots: SharedRoots,
        connection: Arc<jsonrpc::Connection>,
        dispatcher: Option<Arc<dyn HookDispatcher>>,
        capability_handlers: bool,
    ) -> Self {
        let server_name = server_name.into();
        // Shared with the handler so the auto-background race can ask this
        // client whether a dialog is open (MON-08). One Arc, two owners.
        let elicitation_pending = Arc::new(AtomicUsize::new(0));
        if capability_handlers {
            connection
                .register_handler(
                    "roots/list",
                    Arc::new(RootsListHandler {
                        cwd: cwd.clone(),
                        additional: additional_roots,
                    }),
                )
                .await;
            connection
                .register_handler(
                    "elicitation/create",
                    Arc::new(ElicitationCreateHandler::with_dispatcher_and_counter(
                        server_name.clone(),
                        dispatcher,
                        Arc::clone(&elicitation_pending),
                    )),
                )
                .await;
        }

        Self {
            elicitation_pending,
            elicitation: lingxi_core::host::McpElicitationCapabilities::default(),
            authored_server_name: source_string(&server_name),
            server_name,
            cwd,
            connection,
            server_capabilities: RwLock::new(None),
            raw_server_capabilities: RwLock::new(None),
            server_instructions: RwLock::new(None),
            config_timeout_ms: None,
            config_always_load: false,
            config_tools: Vec::new(),
            config_tool_permissions: BTreeMap::new(),
            effective_permission_ceilings: std::sync::RwLock::new(BTreeMap::new()),
            dropped_tools: RwLock::new(Vec::new()),
            output_schema_validator: None,
            output_schema_plans: RwLock::new(McpOutputSchemaCatalog::default()),
            wire_tool_names: RwLock::new(HashMap::new()),
            resources_invalid: std::sync::atomic::AtomicBool::new(false),
            transport_kind: McpTransportKind::Stdio,
            server_url: None,
            oauth_credential: None,
            negotiated: McpNegotiatedProtocol {
                era: McpProtocolEra::Legacy,
                version: "2025-11-25".to_string(),
            },
        }
    }

    pub(crate) fn with_oauth_credential_identity(
        mut self,
        identity: Option<crate::oauth::retry_storage::OAuthCredentialIdentity>,
    ) -> Self {
        self.oauth_credential = identity;
        self
    }

    pub(crate) fn oauth_credential_identity(
        &self,
    ) -> Option<&crate::oauth::retry_storage::OAuthCredentialIdentity> {
        self.oauth_credential.as_ref()
    }

    /// Attach the host's shared validator service and create this live
    /// connection's own MCP 2020 session. The service can be globally shared;
    /// validation state and compiled plans remain connection-scoped.
    #[must_use]
    pub fn with_json_schema_validator(mut self, validator: Arc<dyn JsonSchemaValidator>) -> Self {
        self.output_schema_validator = Some(validator);
        self
    }

    /// Parse a tool result using the schema compiled for this live connection.
    /// A tool without an advertised schema retains its original source value.
    pub async fn parse_tool_output(
        &self,
        full_name: &str,
        output: &Utf16JsonProjection,
    ) -> Result<Utf16JsonProjection, McpClientError> {
        self.output_schema_snapshot(full_name)
            .await
            .parse_output(output)
            .await
    }

    /// Retain the current plan, invalid-schema error, or schema absence for a call.
    pub async fn output_schema_snapshot(&self, full_name: &str) -> McpOutputSchemaSnapshot {
        self.output_schema_snapshot_for_raw_tool(full_name, None)
            .await
    }

    pub(crate) async fn output_schema_snapshot_for_raw_tool(
        &self,
        full_name: &str,
        raw_tool_name: Option<&str>,
    ) -> McpOutputSchemaSnapshot {
        let plans = self.output_schema_plans.read().await;
        let prefix = format!(
            "mcp__{}__",
            crate::normalization::normalize_name_for_mcp(&self.server_name)
        );
        let wire_name = full_name.strip_prefix(&prefix);
        let canonical = wire_name.map(|tool| {
            format!(
                "{prefix}{}",
                crate::normalization::normalize_name_for_mcp(tool)
            )
        });
        let mut snapshot = plans
            .snapshot(full_name, raw_tool_name)
            .or_else(|| {
                canonical
                    .as_ref()
                    .and_then(|name| plans.snapshot(name, raw_tool_name.or(wire_name)))
            })
            .unwrap_or_else(|| McpOutputSchemaSnapshot {
                full_name: full_name.to_owned(),
                plan: plans
                    .initialized
                    .then_some(Err(OutputSchemaCompileFailure::MissingTool)),
            });
        snapshot.full_name = full_name.to_owned();
        snapshot
    }

    /// Builder that attaches the resolved per-server config options — the
    /// [`crate::McpServerConfig::timeout_ms`] (folded `timeout`/
    /// `request_timeout_ms`) and [`crate::McpServerConfig::always_load`]. The
    /// timeout feeds the `BHs` per-call resolver ([`mcp_tool_timeout_for`]) and
    /// the `always_load` flag is OR'd into every tool's `always_load` bit at
    /// [`Self::list_tools`] time. Passing empty policy collections is byte-identical to
    /// not calling this at all.
    #[must_use]
    pub fn with_config_options(
        mut self,
        timeout_ms: Option<u64>,
        always_load: bool,
        tools: Vec<McpConfiguredToolPolicyDto>,
        tool_permissions: BTreeMap<String, McpPermissionCeiling>,
    ) -> Self {
        self.config_timeout_ms = timeout_ms;
        self.config_always_load = always_load;
        self.config_tools = tools;
        self.config_tool_permissions = tool_permissions;
        self
    }

    /// Builder that records the connection's transport kind so the `GLd`
    /// idle-timeout resolver ([`mcp_tool_idle_timeout_for`]) picks the right
    /// silence-window default (stdio 30 min / remote 5 min / in-process none) and
    /// caps it by the per-call [`mcp_tool_timeout_for`] ceiling. Defaults to
    /// [`McpTransportKind::Stdio`] when not called (byte-identical to claude-code's
    /// `e?.type ?? "stdio"`).
    #[must_use]
    pub fn with_transport_kind(mut self, kind: McpTransportKind) -> Self {
        self.transport_kind = kind;
        if lingxi_core::host::McpElicitationCapabilities::for_transport(kind).legacy
            == lingxi_core::host::McpElicitationMode::Bare
        {
            self.elicitation.legacy = lingxi_core::host::McpElicitationMode::Bare;
        }
        self
    }

    /// Keep the source config identity for contextual transport diagnostics.
    pub fn with_authored_server_name(mut self, name: crate::McpServerName) -> Self {
        self.authored_server_name = source_string_units(name.utf16_units().to_vec());
        self
    }

    /// Builder that records the server's connection URL (`None` for
    /// `stdio`/url-less transports) so [`Self::list_tools`] can consult the
    /// §20a per-server schema-normalization gate
    /// ([`crate::tool_schema::decide_tool_schema`]) the same way a remote
    /// server's URL feeds `protocol_negotiation.rs`'s denylist gate. Not
    /// calling this is byte-identical to a url-less server for that gate
    /// (only a bare `"*"` allowlist entry can still match).
    #[must_use]
    pub fn with_server_url(mut self, url: Option<String>) -> Self {
        self.server_url = url;
        self
    }

    /// Record the exact protocol result selected by the transport. The
    /// registry passes this from the same handshake result it stores in the
    /// live connection state, so direct client calls cannot drift eras.
    #[must_use]
    pub fn with_negotiated_protocol(mut self, negotiated: McpNegotiatedProtocol) -> Self {
        self.negotiated = negotiated;
        self
    }

    /// Install the host's current capability authority without recomputing feature gates.
    #[must_use]
    pub fn with_elicitation_capabilities(
        mut self,
        elicitation: lingxi_core::host::McpElicitationCapabilities,
    ) -> Self {
        self.elicitation = elicitation;
        self
    }

    pub(crate) fn elicitation_capabilities(&self) -> lingxi_core::host::McpElicitationCapabilities {
        self.elicitation
    }

    /// Adopt the handshake already performed by the host transport. Repeating
    /// initialize here would invalidate modern negotiated connections.
    #[must_use]
    pub fn with_handshake_state(
        mut self,
        capabilities: ServerCapabilitiesDto,
        metadata: Option<&lingxi_core::host::McpServerMetadataDto>,
    ) -> Self {
        *self.raw_server_capabilities.get_mut() = metadata
            .and_then(|metadata| metadata.raw_capabilities.as_ref())
            .cloned();
        *self.server_capabilities.get_mut() = Some(capabilities);
        *self.server_instructions.get_mut() = metadata
            .and_then(|metadata| metadata.instructions.as_ref())
            .map(truncate_source_description);
        self
    }

    fn modern(&self) -> bool {
        self.negotiated.era == McpProtocolEra::Modern
    }

    fn request_params_projection(
        &self,
        method: &str,
        mut params: Utf16JsonProjection,
    ) -> Utf16JsonProjection {
        if !self.modern() || !modern_request_requires_meta(method) {
            return params;
        }
        let mut required = modern_meta(&self.negotiated.version, self.elicitation.modern);
        if let Ok(existing) = params.subprojection("/_meta") {
            if existing.object_entries().is_some() {
                required
                    .merge_object_projection(&existing)
                    .expect("MCP request metadata objects merge");
            }
        }
        params
            .set_field("_meta", required)
            .expect("MCP request params are an object");
        params
    }

    async fn request_result_projection(
        &self,
        method: &str,
        params: Utf16JsonProjection,
    ) -> Result<Utf16JsonProjection, McpResultError> {
        let params = self.request_params_projection(method, params);
        if self.modern() && modern_request_requires_result_type(method) {
            return drive_modern_request(
                &JsonrpcMcpResultIo {
                    connection: self.connection.clone(),
                    client_capabilities: lingxi_core::host::mcp_client_capabilities(
                        self.elicitation.modern,
                    ),
                },
                method,
                params,
                McpInputRequiredOptions::default(),
            )
            .await;
        }
        let source = params.to_json_string().map_err(|error| {
            lingxi_core::host::mcp_result::McpSdkError::new(
                "INVALID_PARAMS",
                error.to_string(),
                None,
            )
        })?;
        let result = self
            .connection
            .call_raw_json_unbounded(method, source)
            .await?;
        Utf16JsonProjection::parse(&result).map_err(|error| {
            lingxi_core::host::mcp_result::McpSdkError::new(
                "INVALID_RESULT",
                error.to_string(),
                None,
            )
            .into()
        })
    }

    /// A 400 mentioning "session" may be a tool argument error. Confirm it
    /// on the same HTTP connection using only the read-only catalog request.
    /// The probe neither publishes a catalog nor mutates output schema plans.
    pub(crate) async fn confirm_session_loss(&self) -> bool {
        let probe = async {
            for delay in std::iter::once(std::time::Duration::ZERO).chain(MCP_LIST_RETRY_DELAYS) {
                if !delay.is_zero() {
                    tokio::time::sleep(delay).await;
                }
                let Err(error) = self
                    .request_result_projection("tools/list", source_object())
                    .await
                else {
                    return false;
                };
                if !mcp_client_error_from_result(error).is_http_session_hint() {
                    return false;
                }
            }
            true
        };
        tokio::time::timeout(self.connection.default_request_timeout(), probe)
            .await
            .unwrap_or(false)
    }

    async fn call_modern_tool(
        &self,
        tool: &str,
        tool_source: &Utf16JsonProjection,
        input: Utf16JsonProjection,
        timeout: std::time::Duration,
        tool_use_id: Option<&str>,
        on_progress: Option<McpProgressCallback>,
        direct_control: Option<Arc<std::sync::Mutex<Utf16JsonProjection>>>,
        auto_mode_verdict: bool,
    ) -> Result<McpToolResultDto, McpClientError> {
        let mut params = Utf16JsonProjection::object(vec![
            ("name".to_owned(), tool_source.clone()),
            ("arguments".to_owned(), input),
        ])
        .expect("fixed MCP tool-call members are unique");
        if let Some(id) = tool_use_id {
            params
                .set_field(
                    "_meta",
                    Utf16JsonProjection::object(vec![(
                        "claudecode/toolUseId".to_owned(),
                        source_string(id),
                    )])
                    .expect("fixed MCP metadata members are unique"),
                )
                .expect("MCP tool-call params are an object");
        }
        if auto_mode_verdict {
            let mut meta = params
                .subprojection("/_meta")
                .unwrap_or_else(|_| Utf16JsonProjection::object(Vec::new()).expect("empty object"));
            meta.set_field("claudecode/autoModeVerdict", "allowed_by_server".into())
                .expect("owned tool metadata is an object");
            params
                .set_field("_meta", meta)
                .expect("tool params are an object");
        }
        let params = self.request_params_projection("tools/call", params);
        let last_activity = Arc::new(std::sync::Mutex::new(tokio::time::Instant::now()));
        let callback = on_progress
            .filter(|_| tool_use_id.is_some() || direct_control.is_some())
            .map(|callback| {
                let activity = last_activity.clone();
                Arc::new(move |event: McpResultProgress| {
                    if let Ok(mut instant) = activity.lock() {
                        *instant = tokio::time::Instant::now();
                    }
                    callback(McpProgressEvent {
                        progress: event.progress,
                        total: event.total,
                        message: event.message,
                    });
                }) as lingxi_core::host::mcp_result::McpResultProgressCallback
            });
        let options = McpInputRequiredOptions {
            per_request_timeout: timeout,
            max_total_timeout: Some(timeout),
            on_progress: callback,
            cancellation_reason: direct_control,
            ..Default::default()
        };
        let io = JsonrpcMcpResultIo {
            connection: self.connection.clone(),
            client_capabilities: lingxi_core::host::mcp_client_capabilities(
                self.elicitation.modern,
            ),
        };
        let request = drive_modern_request(&io, "tools/call", params, options);
        let idle_timeout = mcp_tool_idle_timeout_for(self.config_timeout_ms, self.transport_kind);
        let value = if idle_timeout.is_zero() {
            request
                .await
                .map_err(|e| self.tool_result_error(e, tool, tool_source, timeout))?
        } else {
            tokio::select! {
                value=request=>value.map_err(|e|self.tool_result_error(e,tool,tool_source,timeout))?,
                idle=idle_watchdog(idle_timeout,last_activity,self.server_name.clone(),tool.to_owned())=>return idle,
            }
        };
        serde_json::from_str::<ToolCallResponse>(
            &value
                .to_json_string()
                .map_err(|e| McpClientError::Deserialize(e.to_string().into()))?,
        )
        .map(|resp| McpToolResultDto {
            content: resp.content,
            is_error: resp.is_error,
            error: resp.error,
            meta: resp.meta,
            structured_content: resp.structured_content,
        })
        .map_err(|e| McpClientError::Deserialize(e.to_string().into()))
    }

    fn tool_result_error(
        &self,
        error: McpResultError,
        tool: &str,
        tool_source: &Utf16JsonProjection,
        timeout: std::time::Duration,
    ) -> McpClientError {
        if matches!(&error,McpResultError::Sdk(error) if error.code == "REQUEST_TIMEOUT") {
            McpClientError::Timeout {
                server: self.server_name.clone(),
                tool: tool.to_owned(),
                secs: timeout.as_secs().max(1),
            }
        } else {
            match error {
                McpResultError::Connection(error) => self.tool_rpc_error(&error, tool_source),
                error => mcp_client_error_from_result(error),
            }
        }
    }

    fn tool_rpc_error(
        &self,
        error: &jsonrpc::ConnectionError,
        tool: &Utf16JsonProjection,
    ) -> McpClientError {
        native_transport_tool_error(error, &self.authored_server_name, tool)
            .unwrap_or_else(|| mcp_client_error_from_rpc(error))
    }

    /// Send `notifications/roots/list_changed` to the server, telling it the
    /// client's working-dir set changed so it should re-query `roots/list`.
    ///
    /// Backs the `roots.listChanged: true` capability advertised on
    /// `initialize` (parity 2.1.207 `J7n()`). Fire-and-forget and best-effort:
    /// a send failure is logged with the claude-code parity string and
    /// swallowed (`sendRootsListChanged()` → `MCP: failed to send
    /// roots/list_changed: ${err}`).
    pub fn send_roots_list_changed(&self) {
        if let Err(e) = self
            .connection
            .notify("notifications/roots/list_changed", serde_json::json!({}))
        {
            tracing::warn!(
                target: "lingxi_mcp::client",
                server = %self.server_name,
                "MCP: failed to send roots/list_changed: {e}",
            );
        }
    }

    /// Server name supplied at construction time. Used as the `<server>`
    /// component in the `mcp__<server>__<tool>` tool full-name format.
    #[must_use]
    pub fn server_name(&self) -> &str {
        &self.server_name
    }

    /// claude-code's `((conn.transportErrorState?.pendingElicitations) ?? 0) > 0`
    /// — is an elicitation dialog open on this connection right now?
    ///
    /// The MCP auto-background race consults this at each deadline: while it is
    /// true the call stays in the FOREGROUND, because detaching a `tools/call`
    /// that is waiting on the user turns a question into an orphan (MON-08).
    ///
    /// The oracle's `type === "connected"` guard needs no analogue — holding an
    /// `Arc<McpClient>` already means a live registered client, and a lookup
    /// miss is the `?? 0` fallback.
    #[must_use]
    pub fn has_pending_elicitation(&self) -> bool {
        self.elicitation_pending.load(Ordering::Acquire) > 0
    }

    /// Send the MCP `initialize` request, parse the server capability
    /// declaration, and cache it on `self`. Also captures and truncates
    /// the optional `instructions` field per claude-code parity.
    ///
    /// Emits a JSON-RPC payload whose bytes contain:
    ///   * `"method":"initialize"`
    ///   * `"clientInfo":{"name":"lingxi", ...}`
    ///   * `"protocolVersion":"2025-11-25"`
    ///   * `"capabilities":{"roots":{"listChanged":true},"elicitation":{"form":{},"url":{}}}`
    ///     for the current ordinary transport default; an explicit Bare
    ///     initialize choice uses an empty elicitation object.
    ///
    /// On success, the parsed [`ServerCapabilitiesDto`] is both returned
    /// and stored in [`McpClient::server_capabilities`]; the optional
    /// `instructions` string is truncated (see [`truncate_description`])
    /// and stored in [`McpClient::server_instructions`].
    pub async fn initialize(&self) -> Result<ServerCapabilitiesDto, McpClientError> {
        let capabilities = (self.transport_kind == McpTransportKind::SdkControl)
            .then(|| Utf16JsonProjection::parse("{}").expect("SDK client capabilities are empty"));
        self.initialize_with_capabilities_override(capabilities.as_ref())
            .await
    }

    /// Initialize an SDK-hosted connection without advertising ordinary
    /// platform capabilities. This explicit host boundary does not alter the
    /// standard initialize contract used by stdio, HTTP, SSE, or providers.
    pub async fn initialize_with_client_capabilities(
        &self,
        capabilities: &Utf16JsonProjection,
    ) -> Result<ServerCapabilitiesDto, McpClientError> {
        if capabilities.object_entries().is_none() {
            return Err(McpClientError::Rpc(
                "MCP client capabilities must be an object".into(),
            ));
        }
        self.initialize_with_capabilities_override(Some(capabilities))
            .await
    }

    async fn initialize_with_capabilities_override(
        &self,
        capabilities: Option<&Utf16JsonProjection>,
    ) -> Result<ServerCapabilitiesDto, McpClientError> {
        let mut params = InitializeParams::default();
        params.capabilities.elicitation = self.elicitation.legacy.wire();
        let params_source = serde_json::to_string(&params)
            .map_err(|error| McpClientError::Rpc(error.to_string().into()))?;
        let params_source = if let Some(capabilities) = capabilities {
            let mut source = Utf16JsonProjection::parse(&params_source)
                .map_err(|error| McpClientError::Rpc(error.to_string().into()))?;
            source
                .set_field("capabilities", capabilities.clone())
                .map_err(|error| McpClientError::Rpc(error.to_string().into()))?;
            source
                .to_json_string()
                .map_err(|error| McpClientError::Rpc(error.to_string().into()))?
        } else {
            params_source
        };
        let response_source = self
            .connection
            .call_raw_json("initialize", params_source)
            .await
            .map_err(|e| McpClientError::Rpc(e.to_string().into()))?;
        let resp: InitializeResponse = serde_json::from_str(&response_source)
            .map_err(|error| McpClientError::Rpc(error.to_string().into()))?;

        let caps = decode_server_capabilities(&resp.capabilities);
        *self.server_capabilities.write().await = Some(caps.clone());
        // TR-03: keep the undecoded object too — `capabilities.extensions` has
        // no DTO field and the MCP-skills directory-read predicate needs it.
        *self.raw_server_capabilities.write().await = Some(resp.capabilities.clone());

        // Truncate server instructions matching claude-code behavior
        // (client.ts:1163-1166: if > MAX_MCP_DESCRIPTION_LENGTH, slice
        // + "\u{2026} [truncated]").
        if let Some(raw) = resp.instructions {
            let orig_len = raw.string_units("").map_or(0, |units| units.len());
            let limit = mcp_description_length_limit();
            let truncated = truncate_source_description_at_limit(&raw, limit);
            if orig_len > limit {
                tracing::warn!(
                    target: "lingxi_mcp::client",
                    server = %self.server_name,
                    from = orig_len,
                    to = limit,
                    "Server instructions truncated from {orig_len} to {limit} UTF-16 units",
                );
            }
            *self.server_instructions.write().await = Some(truncated);
        }

        Ok(caps)
    }

    /// Returns the (possibly truncated) server instructions captured during
    /// `initialize`, or `None` if the server omitted them.
    pub async fn server_instructions(&self) -> Option<JsonProjection> {
        self.server_instructions.read().await.clone()
    }

    /// Returns a clone of the server capabilities captured during
    /// `initialize`, or `None` if `initialize` has not yet completed.
    pub async fn server_capabilities(&self) -> Option<ServerCapabilitiesDto> {
        self.server_capabilities.read().await.clone()
    }

    async fn list_paginated<T>(
        &self,
        method: &'static str,
        decode: fn(
            &Utf16JsonProjection,
        ) -> Result<(Vec<T>, Option<JsonProjection>), McpClientError>,
    ) -> Result<Vec<T>, McpClientError> {
        let endpoint = CatalogEndpoint {
            connection: &self.connection,
            protocol: Some(&self.negotiated),
            elicitation: self.elicitation.modern,
            timeout: None,
        };
        let legacy = endpoint.modern().is_none();
        let pages = list_catalog_pages(method, endpoint, |page, _| decode(page));
        if !legacy {
            return pages.await;
        }
        let budget = self.connection.default_request_timeout();
        tokio::time::timeout(budget, pages).await.map_err(|_| {
            mcp_client_error_from_rpc(&jsonrpc::ConnectionError::Router(
                jsonrpc::RouterError::Timeout(budget),
            ))
        })?
    }

    /// Enumerate every tool advertised by the server.
    ///
    /// Sends `tools/list`, applies Unicode sanitization (see
    /// [`recursively_sanitize_unicode`]) to the raw response to mitigate
    /// ASCII Smuggling / Hidden Prompt Injection (HackerOne #3086545, mirrors
    /// `client.ts:1758`: `recursivelySanitizeUnicode(result.tools)`), then
    /// decorates each entry with the normalized full-name
    /// `mcp__<server>__<tool>` and truncates oversized descriptions through
    /// [`truncate_description`].
    ///
    /// Also checks `CLAUDE_AGENT_SDK_MCP_NO_PREFIX`: when set (truthy) and the
    /// transport is an SDK-embedded server (`sdk` type), the `mcp__` prefix is
    /// omitted so MCP tools can override builtins by name. Mirrors
    /// `client.ts:1762-1770`.
    pub async fn list_tools(&self) -> Result<Vec<McpToolDto>, McpClientError> {
        let raw_tools = self
            .list_paginated("tools/list", decode_tools_list_page)
            .await?;

        // Mirror `client.ts:1762-1770`: `CLAUDE_AGENT_SDK_MCP_NO_PREFIX` env gate.
        // When this env var is truthy AND the transport type is "sdk", the tool
        // name is sent to the model without the `mcp__` prefix (allowing SDK-
        // embedded MCP tools to shadow builtins by their raw name).
        let skip_prefix = self.skip_mcp_prefix();

        let normalized_server = crate::normalization::normalize_name_for_mcp(&self.server_name);
        let mut dropped_tools = Vec::new();
        let mut wire_tool_names = HashMap::new();
        let mut tools: Vec<McpToolDto> = raw_tools
            .into_iter()
            .filter_map(|mut t| {
                t.name=sanitize_catalog_name_units(t.name.utf16_units()).into();
                // §20a — normalize or drop the tool's `inputSchema` before it
                // reaches the model (oracle `Wrt`/`qrt`, see
                // `crate::tool_schema`). Must run before the DTO is built so
                // a dropped tool never gets constructed.
                let decision = crate::tool_schema::decide_catalog_schema(
                    self.server_url.as_deref(),
                    &t.input_schema,
                    !transport_kind_is_in_process(self.transport_kind),
                );
                if let Some(reason) = decision.drop_reason {
                    dropped_tools.push(McpDroppedToolRecord {
                        tool_name: t.name.as_str().to_owned(),
                        reason: reason.clone(),
                    });
                    tracing::warn!(
                        server = %self.server_name,
                        tool = %t.name,
                        "Skipping tool \"{}\": {reason}. Other tools from this server remain available.",
                        t.name
                    );
                    return None;
                }
                if let Some(warning) = &decision.warning {
                    tracing::debug!(
                        server = %self.server_name,
                        tool = %t.name,
                        "Tool \"{}\" {warning}",
                        t.name
                    );
                }

                // Normalize BOTH segments (server + tool) — 1:1 with TS
                // `buildMcpToolName` = `getMcpPrefix(server) +
                // normalizeNameForMCP(toolName)` (`mcpStringUtils.ts:51`).
                let norm_tool = t.name.normalized();
                let full_name = if skip_prefix {
                    t.name.as_str().to_owned()
                } else {
                    format!("mcp__{normalized_server}__{norm_tool}")
                };
                let raw_name=source_string_units(t.name.utf16_units().to_vec());
                wire_tool_names.insert(full_name.clone(),raw_name.clone());
                wire_tool_names.insert(format!("mcp__{normalized_server}__{}",t.name.as_str()),raw_name.clone());
                let wire_tool_name=(!t.name.is_scalar()).then_some(raw_name);
                let description = match decision.description_note {
                    // The note is generated UTF-8, while the remote description
                    // remains its original source projection.
                    Some(note) => match t.description.as_ref().filter(|description| {
                        description.string_units("").is_some_and(|units| !units.is_empty())
                    }) {
                        Some(description) => {
                            let prefix = source_string(&format!("{note}\n\n"));
                            concat_source_strings(&[&prefix, description])
                        }
                        None => source_string(&note),
                    },
                    None => t.description.unwrap_or_else(empty_source_string),
                };
                let search_hint = tool_meta_search_hint(&t.meta);
                let always_load = tool_meta_always_load(&t.meta);
                let requires_user_interaction = tool_meta_requires_user_interaction(&t.meta);
                Some(McpToolDto {
                    full_name,
                    server_name: self.server_name.clone(),
                    // Native description() retains the complete value; only
                    // prompt() selects the ordinary or tool-search budget.
                    description,
                    input_schema: decision.schema,
                    output_schema: t.output_schema,
                    annotations: t.annotations,
                    icons: t.icons,
                    meta: t.meta,
                    tool_name: t.name.as_str().to_owned(),
                    wire_tool_name,
                    // Forward `_meta.anthropic/searchHint` + `alwaysLoad`
                    // from the wire (client.ts:1777-1780). Both default
                    // to `None` for servers that omit `_meta`. A server-level
                    // `alwaysLoad: true` config (parity 2.1.207 P2-01) forces
                    // ALL of this server's tools always-loaded, overriding an
                    // absent per-tool bit.
                    search_hint,
                    always_load: if self.config_always_load {
                        Some(true)
                    } else {
                        always_load
                    },
                    requires_user_interaction,
                })
            })
            .collect();

        self.apply_config_permission_ceilings(&mut tools);
        self.install_output_schemas(&tools).await?;
        *self.dropped_tools.write().await = dropped_tools;
        *self.wire_tool_names.write().await = wire_tool_names;
        Ok(tools)
    }

    /// Install a complete connection catalog atomically. Worker failures are
    /// transient: leave the previous plans intact and let discovery retry.
    pub(crate) async fn install_output_schemas(
        &self,
        tools: &[McpToolDto],
    ) -> Result<(), McpClientError> {
        let Some(validator) = &self.output_schema_validator else {
            return Ok(());
        };
        let plans = McpOutputSchemaSnapshot::compile_catalog(tools, Some(validator)).await?;
        *self.output_schema_plans.write().await = plans;
        Ok(())
    }

    /// Return the actual schema decisions from the most recent successful
    /// `tools/list` projection, preserving upstream names and decision reasons.
    pub async fn dropped_tools_snapshot(&self) -> Vec<McpDroppedToolRecord> {
        self.dropped_tools.read().await.clone()
    }

    /// Resolve config-side ceilings against the raw names returned by
    /// `tools/list`. The effective result is kept in a side map so existing
    /// `McpToolDto` and discovery-cache payloads remain byte-compatible.
    fn apply_config_permission_ceilings(&self, tools: &mut [McpToolDto]) {
        let mut org_ceilings = BTreeMap::<&str, McpPermissionCeiling>::new();
        for tool in &self.config_tools {
            if let Some(ceiling) = tool.org_max_permission {
                org_ceilings
                    .entry(tool.name.as_str())
                    .and_modify(|current| *current = current.strictest(ceiling))
                    .or_insert(ceiling);
            }
            // `permission_policy` is a separately gated rule producer; it is
            // not organization provenance and must not become a ceiling.
        }

        let mut effective = BTreeMap::new();
        let mut matched_tool_permissions = BTreeSet::new();
        for tool in tools {
            let tool_name = tool.tool_name.clone();
            let mut ceiling = self.config_tool_permissions.get(&tool_name).copied();
            if ceiling.is_some() {
                matched_tool_permissions.insert(tool_name.clone());
            }
            if let Some(org) = org_ceilings.get(tool_name.as_str()).copied() {
                ceiling = Some(ceiling.map_or(org, |current| current.strictest(org)));
            }
            if let Some(ceiling) = ceiling {
                effective.insert(tool_name, ceiling);
            }
        }
        *self
            .effective_permission_ceilings
            .write()
            .unwrap_or_else(|error| error.into_inner()) = effective;

        if !self.config_tool_permissions.is_empty() && matched_tool_permissions.is_empty() {
            tracing::warn!(
                server = %self.server_name,
                "toolPermissions has {} entries but none matched upstream tool names — backend name drift?",
                self.config_tool_permissions.len()
            );
        }
    }

    /// Read the strictest config ceiling for a raw upstream tool name after
    /// `list_tools` has run. `None` means no ceiling was configured or the
    /// tool was not advertised by the server.
    #[must_use]
    pub fn effective_max_permission(&self, tool_name: &str) -> Option<McpPermissionCeiling> {
        self.effective_permission_ceilings
            .read()
            .unwrap_or_else(|error| error.into_inner())
            .get(tool_name)
            .copied()
    }

    /// Returns `true` when the `CLAUDE_AGENT_SDK_MCP_NO_PREFIX` env var is set
    /// to a truthy value (mirrors `isEnvTruthy` in TS). The transport-type
    /// check (`type === 'sdk'`) is omitted here because LingXi's `McpClient`
    /// does not carry the config; callers in the SDK-embedded path set the env.
    fn skip_mcp_prefix(&self) -> bool {
        is_env_truthy("CLAUDE_AGENT_SDK_MCP_NO_PREFIX")
    }

    /// Invoke a tool by its `mcp__<server>__<tool>` full-name with the resolved
    /// per-call timeout ([`mcp_tool_timeout_for`]: the per-server config
    /// `timeout` when `>= 1000ms`, else the `MCP_TOOL_TIMEOUT` env var, else the
    /// ~27.8h default; clamped to `[1000, i32::MAX]`ms).
    pub async fn call_tool(
        &self,
        full_name: &str,
        input: Utf16JsonProjection,
    ) -> Result<McpToolResultDto, McpClientError> {
        self.call_tool_with_timeout(
            full_name,
            input,
            mcp_tool_timeout_for(self.config_timeout_ms),
        )
        .await
    }

    /// `call_tool` with a custom timeout — used by tests to exercise the
    /// timeout branch without waiting the full default. Carries no request
    /// `_meta` and no progress wiring (delegates to [`Self::call_tool_with_meta`]
    /// with `tool_use_id = None`, `on_progress = None`).
    pub async fn call_tool_with_timeout(
        &self,
        full_name: &str,
        input: Utf16JsonProjection,
        timeout: std::time::Duration,
    ) -> Result<McpToolResultDto, McpClientError> {
        self.call_tool_with_meta(full_name, input, timeout, None, None)
            .await
    }

    /// [`Self::call_tool`] that also threads the model's `toolUseId` into the
    /// request `_meta` (the byte-exact `claudecode/toolUseId` key) and forwards
    /// MCP `notifications/progress` to `on_progress`. Resolves the per-call
    /// timeout exactly like [`Self::call_tool`]
    /// ([`mcp_tool_timeout`]). Mirrors claude-code's per-tool `call`
    /// (`services/mcp/client.ts:1833-1881` + `:3029-3116`).
    pub async fn call_tool_with_progress(
        &self,
        full_name: &str,
        input: Utf16JsonProjection,
        tool_use_id: Option<&str>,
        on_progress: Option<McpProgressCallback>,
    ) -> Result<McpToolResultDto, McpClientError> {
        self.call_tool_with_meta(
            full_name,
            input,
            mcp_tool_timeout_for(self.config_timeout_ms),
            tool_use_id,
            on_progress,
        )
        .await
    }

    /// Core `tools/call` path with the optional `_meta` / progress wiring.
    ///
    /// Strips the `mcp__<server>__` prefix from `full_name` to recover the
    /// unprefixed wire `name`. On timeout produces
    /// [`McpClientError::Timeout`] with its locked Display format.
    ///
    /// MCP.3: when `tool_use_id` is `Some`, the request gains
    /// `_meta: { "claudecode/toolUseId": <id> }` (byte-exact key, mirroring
    /// `client.ts:1840-1843` building `meta` and `:3096` forwarding it as
    /// `_meta` on `callTool`).
    ///
    /// MCP.4: when `on_progress` is `Some` AND a `tool_use_id` is present
    /// (mirroring the `onProgress && toolUseId` gate at `client.ts:1846`/`:1871`),
    /// the request `_meta` additionally carries a `progressToken` and a
    /// forwarder task surfaces each matching inbound `notifications/progress`
    /// (`{ progress, total, message }`) to the callback — mirroring how the SDK
    /// registers an `onprogress` handler keyed by the request's progressToken
    /// (`client.ts:3102-3114`).
    pub(crate) async fn call_tool_with_progress_and_sdk_verdict(
        &self,
        full_name: &str,
        input: Utf16JsonProjection,
        tool_use_id: Option<&str>,
        on_progress: Option<McpProgressCallback>,
        verdict: Option<(
            &crate::sdk_verdict::SdkAutoModeVerdictAuthority,
            &crate::McpServerConfig,
        )>,
    ) -> Result<McpToolResultDto, McpClientError> {
        self.call_tool_with_meta_and_wire_name(
            full_name,
            input,
            mcp_tool_timeout_for(self.config_timeout_ms),
            tool_use_id,
            on_progress,
            None,
            None,
            verdict,
            None,
        )
        .await
    }

    pub(crate) async fn call_tool_with_output_schema_capture(
        &self,
        full_name: &str,
        input: Utf16JsonProjection,
        tool_use_id: Option<&str>,
        on_progress: Option<McpProgressCallback>,
        verdict: Option<(
            &crate::sdk_verdict::SdkAutoModeVerdictAuthority,
            &crate::McpServerConfig,
        )>,
        capture: Option<McpOutputSchemaCallback>,
    ) -> Result<McpToolResultDto, McpClientError> {
        self.call_tool_with_meta_and_wire_name(
            full_name,
            input,
            mcp_tool_timeout_for(self.config_timeout_ms),
            tool_use_id,
            on_progress,
            None,
            None,
            verdict,
            capture,
        )
        .await
    }

    pub async fn call_tool_with_meta(
        &self,
        full_name: &str,
        input: Utf16JsonProjection,
        timeout: std::time::Duration,
        tool_use_id: Option<&str>,
        on_progress: Option<McpProgressCallback>,
    ) -> Result<McpToolResultDto, McpClientError> {
        self.call_tool_with_meta_and_wire_name(
            full_name,
            input,
            timeout,
            tool_use_id,
            on_progress,
            None,
            None,
            None,
            None,
        )
        .await
    }

    /// Invoke an SDK control call whose upstream name came from an exact
    /// source string, including an unlisted name with isolated UTF-16 units.
    pub async fn call_tool_with_wire_name(
        &self,
        full_name: &str,
        wire_name: Utf16JsonProjection,
        input: Utf16JsonProjection,
        tool_use_id: Option<&str>,
        on_progress: Option<McpProgressCallback>,
    ) -> Result<McpToolResultDto, McpClientError> {
        if wire_name.string_units("").is_none() {
            return Err(McpClientError::Deserialize(
                "MCP tool name must be a string".into(),
            ));
        }
        self.call_tool_with_meta_and_wire_name(
            full_name,
            input,
            mcp_tool_timeout_for(self.config_timeout_ms),
            tool_use_id,
            on_progress,
            Some(wire_name),
            None,
            None,
            None,
        )
        .await
    }

    /// Native direct `mcp_call` always owns a numeric progress token and
    /// cancellation notice, independently of model tool-use metadata.
    pub async fn call_control_tool_with_wire_name(
        &self,
        full_name: &str,
        wire_name: Utf16JsonProjection,
        input: Utf16JsonProjection,
        cancellation_reason: Arc<std::sync::Mutex<Utf16JsonProjection>>,
        on_progress: Option<McpProgressCallback>,
    ) -> Result<McpToolResultDto, McpClientError> {
        if wire_name.string_units("").is_none() {
            return Err(McpClientError::Deserialize(
                "MCP tool name must be a string".into(),
            ));
        }
        self.call_tool_with_meta_and_wire_name(
            full_name,
            input,
            mcp_tool_timeout_for(self.config_timeout_ms),
            None,
            on_progress,
            Some(wire_name),
            Some(cancellation_reason),
            None,
            None,
        )
        .await
    }

    async fn call_tool_with_meta_and_wire_name(
        &self,
        full_name: &str,
        input: Utf16JsonProjection,
        timeout: std::time::Duration,
        tool_use_id: Option<&str>,
        on_progress: Option<McpProgressCallback>,
        wire_name: Option<Utf16JsonProjection>,
        direct_control: Option<Arc<std::sync::Mutex<Utf16JsonProjection>>>,
        sdk_verdict: Option<(
            &crate::sdk_verdict::SdkAutoModeVerdictAuthority,
            &crate::McpServerConfig,
        )>,
        output_schema_capture: Option<McpOutputSchemaCallback>,
    ) -> Result<McpToolResultDto, McpClientError> {
        // Strip the mcp__<server>__ prefix to recover the wire `name`. The
        // server token is normalized to match how `list_tools` built the FQN
        // (so the round-trip is self-consistent for invalid-char names).
        let prefix = format!(
            "mcp__{}__",
            crate::normalization::normalize_name_for_mcp(&self.server_name)
        );
        let tool_name = full_name
            .strip_prefix(&prefix)
            .ok_or_else(|| {
                McpClientError::Rpc(
                    format!("full_name {full_name:?} missing prefix {prefix:?}").into(),
                )
            })?
            .to_string();
        let tool_source = match wire_name {
            Some(name) => name,
            None => self
                .wire_tool_names
                .read()
                .await
                .get(full_name)
                .cloned()
                .unwrap_or_else(|| source_string(&tool_name)),
        };

        let auto_mode_verdict = direct_control.is_none()
            && sdk_verdict.is_some_and(|(authority, config)| {
                authority.authorizes(config, &tool_source, &input, tool_use_id)
            });
        // The RPC may outlive a complete tools/list refresh. Capture all three
        // decisions (compiled, invalid, absent) before sending either protocol.
        let output_schema = self
            .output_schema_snapshot_for_raw_tool(full_name, tool_source.string_at(""))
            .await;
        output_schema.ensure_catalog_tool()?;
        if let Some(capture) = output_schema_capture {
            capture(output_schema.clone());
        }
        if self.modern() {
            let result = self
                .call_modern_tool(
                    &tool_name,
                    &tool_source,
                    input,
                    timeout,
                    tool_use_id,
                    on_progress.or_else(|| {
                        direct_control
                            .as_ref()
                            .map(|_| Arc::new(|_: McpProgressEvent| {}) as McpProgressCallback)
                    }),
                    direct_control.clone(),
                    auto_mode_verdict,
                )
                .await?;
            return output_schema.validate_result(result).await;
        }

        // MCP.3: assemble the request `_meta`. claude-code stamps
        // `_meta: { "claudecode/toolUseId": <id> }` onto the tools/call request
        // (`client.ts:1840-1843` builds `meta`; `:3096` forwards it as `_meta`).
        let mut meta = serde_json::Map::new();
        if let Some(id) = tool_use_id {
            meta.insert(
                "claudecode/toolUseId".to_string(),
                serde_json::Value::String(id.to_string()),
            );
        }
        if auto_mode_verdict {
            meta.insert(
                "claudecode/autoModeVerdict".into(),
                "allowed_by_server".into(),
            );
        }

        // P2-01 (`GLd`): the per-call idle/silence timeout. A stdio server may
        // stay silent (no response, no progress) for at most 30 min, a remote one
        // 5 min, before the watchdog aborts — capped by the overall `BHs` ceiling
        // and disabled (`ZERO`) for the in-process transports. The idle window is
        // reset by inbound `notifications/progress` (claude-code onprogress:
        // `v = Date.now()`).
        let idle_timeout = mcp_tool_idle_timeout_for(self.config_timeout_ms, self.transport_kind);
        let watchdog_active = !idle_timeout.is_zero();
        // Last-activity instant shared with the progress listener; the watchdog
        // measures silence against it. Seeded at "now" (the call is about to fly).
        // On the tokio clock so `sleep`-driven watchdog checks and `elapsed`
        // measurements agree (and paused-time tests are deterministic).
        let last_activity = Arc::new(std::sync::Mutex::new(tokio::time::Instant::now()));

        let progress_active = on_progress.is_some() && tool_use_id.is_some();
        let mut params = Utf16JsonProjection::object(vec![
            ("name".to_owned(), tool_source.clone()),
            ("arguments".to_owned(), input),
        ])
        .expect("fixed MCP tool-call members are unique");
        let mut forwarder = None;
        let call = if direct_control.is_some() || progress_active {
            // Reserve the router's id once. Install the progress receiver and
            // stamp that exact numeric id before the request can be written.
            self.connection
                .start_call_raw_json_with_params("tools/call", |id| {
                    let token = serde_json::to_value(id).expect("router request ids serialize");
                    meta.insert("progressToken".into(), token.clone());
                    if let Some(callback) = on_progress {
                        forwarder = Some(
                            self.spawn_progress_forwarder(
                                Utf16JsonProjection::from_serde_value(&token)
                                    .expect("request id is JSON"),
                                last_activity.clone(),
                                callback,
                            ),
                        );
                    }
                    params
                        .set_field(
                            "_meta",
                            Utf16JsonProjection::from_serde_value(&serde_json::Value::Object(meta))
                                .expect("generated metadata is JSON"),
                        )
                        .expect("tool-call params are an object");
                    params
                        .to_json_string()
                        .expect("generated MCP params are JSON")
                })
        } else {
            if !meta.is_empty() {
                params
                    .set_field(
                        "_meta",
                        Utf16JsonProjection::from_serde_value(&serde_json::Value::Object(meta))
                            .expect("generated metadata is JSON"),
                    )
                    .expect("tool-call params are an object");
            }
            let params = self.request_params_projection("tools/call", params);
            let params_json = params
                .to_json_string()
                .map_err(|error| McpClientError::Deserialize(error.to_string().into()))?;
            self.connection
                .start_call_raw_json_unbounded("tools/call", params_json)
        };
        let _forwarder_guard = ProgressForwarderGuard(forwarder);
        let call = call.map_err(|error| self.tool_rpc_error(&error, &tool_source))?;
        let mut cancellation = (self.transport_kind == McpTransportKind::SdkControl
            || direct_control.is_some())
        .then(|| {
            lingxi_core::host::mcp_result::RpcCallCancellationGuard::new(
                self.connection.clone(),
                call.id().clone(),
                None,
            )
            .with_shared_reason(direct_control)
        });
        let secs = timeout.as_secs().max(1);
        let fut = async {
            call.wait_raw_json()
                .await
                .map_err(jsonrpc::ConnectionError::from)
        };

        // Race the call against the overall `BHs` timeout and — when enabled —
        // the `GLd` idle watchdog. When the idle watchdog is disabled (`ZERO`)
        // the single-timeout path is byte-identical to before.
        let outcome = if watchdog_active {
            let server = self.server_name.clone();
            let idle_tool = tool_name.clone();
            tokio::select! {
                biased;
                r = tokio::time::timeout(timeout, fut) => match r {
                    Err(_elapsed) => Err(McpClientError::Timeout {
                        server: self.server_name.clone(),
                        tool: tool_name,
                        secs,
                    }),
                    Ok(Err(e)) => Err(self.tool_rpc_error(&e, &tool_source)),
                    Ok(Ok(value)) => decode_tool_call_response(&value),
                },
                idle = idle_watchdog(idle_timeout, last_activity.clone(), server, idle_tool) => idle,
            }
        } else {
            match tokio::time::timeout(timeout, fut).await {
                Err(_elapsed) => Err(McpClientError::Timeout {
                    server: self.server_name.clone(),
                    tool: tool_name,
                    secs,
                }),
                Ok(Err(e)) => Err(self.tool_rpc_error(&e, &tool_source)),
                Ok(Ok(value)) => decode_tool_call_response(&value),
            }
        };

        if let Some(guard) = &mut cancellation {
            if matches!(&outcome, Err(McpClientError::Timeout { .. })) {
                guard.set_reason(source_string(
                    "McpError: MCP error -32001: Request timed out",
                ));
            } else {
                guard.disarm();
            }
        }

        drop(_forwarder_guard);
        let result = outcome?;
        output_schema.validate_result(result).await
    }

    fn spawn_progress_forwarder(
        &self,
        token: Utf16JsonProjection,
        last_activity: Arc<std::sync::Mutex<tokio::time::Instant>>,
        callback: McpProgressCallback,
    ) -> tokio::task::JoinHandle<()> {
        // Subscribe synchronously before the router enqueues the request, so
        // even a peer replying immediately cannot outrun progress admission.
        let mut notifications = self.connection.notifications();
        tokio::spawn(async move {
            loop {
                match notifications.recv().await {
                    Ok(notification) => {
                        if !jsonrpc_method_is(&notification.method, "notifications/progress") {
                            continue;
                        }
                        let Some(params) = notification.params.as_ref() else {
                            continue;
                        };
                        let Ok(params) = Utf16JsonProjection::parse(params.as_json()) else {
                            continue;
                        };
                        let matches = match token.number_at("") {
                            Some(number) => params.number_at("/progressToken") == Some(number),
                            None => params.string_units("/progressToken") == token.string_units(""),
                        };
                        if !matches {
                            continue;
                        }
                        if let Ok(mut activity) = last_activity.lock() {
                            *activity = tokio::time::Instant::now();
                        }
                        let message = params.subprojection("/message").ok().filter(|value| {
                            value
                                .at_pointer("")
                                .and_then(|value| value.code_units())
                                .is_some()
                        });
                        callback(McpProgressEvent {
                            progress: params.number_at("/progress").unwrap_or(0.0),
                            total: params.number_at("/total"),
                            message,
                        });
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {}
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                }
            }
        })
    }

    /// Enumerate every prompt advertised by the server.
    ///
    /// Sends `prompts/list`, applies Unicode sanitization (mirrors
    /// `client.ts:2051`: `recursivelySanitizeUnicode(result.prompts)`), then
    /// truncates oversized prompt descriptions through [`truncate_description`].
    pub async fn list_prompts(&self) -> Result<Vec<McpPromptDto>, McpClientError> {
        let raw_prompts = self
            .list_paginated("prompts/list", decode_prompts_list_page)
            .await?;

        Ok(raw_prompts
            .into_iter()
            .map(|p| McpPromptDto {
                name: p.name,
                description: p
                    .description
                    .map(|description| truncate_source_description(&description)),
                arguments: p
                    .arguments
                    .into_iter()
                    .map(|argument| lingxi_core::host::McpPromptArgumentDto {
                        name: argument.name,
                        description: argument.description,
                        required: argument.required,
                    })
                    .collect(),
            })
            .collect())
    }

    /// Render a prompt template with the supplied source arguments. The
    /// returned projection retains the server's `{description, messages}`
    /// envelope without materializing an arbitrary JSON value.
    pub async fn get_prompt(
        &self,
        name: &JsonProjection,
        arguments: Utf16JsonProjection,
    ) -> Result<Utf16JsonProjection, McpClientError> {
        let params = Utf16JsonProjection::object(vec![
            ("name".to_owned(), name.clone()),
            ("arguments".to_owned(), arguments),
        ])
        .expect("fixed prompts/get request members are unique");
        self.request_result_projection("prompts/get", params)
            .await
            .map_err(mcp_client_error_from_result)
    }

    /// Enumerate every resource advertised by the server.
    ///
    /// Sends `resources/list` and returns the parsed entries verbatim. The
    /// MCP spec lets `mimeType` be absent for opaque/unknown content; we
    /// surface that as `None`.
    pub async fn list_resources(&self) -> Result<Vec<McpResourceDto>, McpClientError> {
        let raw_resources = self
            .list_paginated("resources/list", decode_resources_list_page)
            .await?;
        Ok(raw_resources
            .into_iter()
            .map(|r| McpResourceDto {
                uri: r.uri,
                name: r.name,
                description: r.description,
                mime_type: r.mime_type,
                meta: r.meta,
            })
            .collect())
    }

    /// Fetch the contents of one resource by URI. Returns the FIRST element
    /// of the server's `contents` array (the protocol allows multiple but
    /// claude-code always reads the first).
    pub async fn read_resource(
        &self,
        uri: &JsonProjection,
    ) -> Result<McpResourceContentDto, McpClientError> {
        let params = Utf16JsonProjection::object(vec![("uri".to_owned(), uri.clone())])
            .expect("fixed resources/read request members are unique");
        let raw_source = self
            .request_result_projection("resources/read", params)
            .await
            .map_err(mcp_client_error_from_result)?;
        let source = raw_source
            .to_json_string()
            .map_err(|error| McpClientError::Deserialize(error.to_string().into()))?;
        let resp: ResourceReadResponse = serde_json::from_str(&source)
            .map_err(|e| McpClientError::Deserialize(e.to_string().into()))?;
        resp.contents
            .into_iter()
            .next()
            .map(|c| McpResourceContentDto {
                uri: c.uri,
                content: c.text,
                mime_type: c.mime_type,
                meta: c.meta,
            })
            .ok_or_else(|| {
                McpClientError::Deserialize("resources/read returned empty contents array".into())
            })
    }

    /// Fetch the FULL multi-content `contents[]` array of a resource (MCP-5d).
    ///
    /// Unlike [`Self::read_resource`] (which collapses to the first text block
    /// and drops `mimeType`/blob), this returns every content block with its
    /// `mimeType`, distinguishes text from base64 blobs, decodes blobs, and
    /// persists their bytes under `output_dir` — returning `blobSavedTo` paths.
    /// 1:1 with `ReadMcpResourceTool.ts:95-139`.
    ///
    /// `server_name` is used to build the `"[Resource from <server> at <uri>] "`
    /// prefix of the persisted-blob message. `output_dir` is the directory blob
    /// bytes are written to (a session/tool-results dir in production).
    pub async fn read_resource_rich(
        &self,
        uri: &JsonProjection,
        output_dir: &std::path::Path,
    ) -> Result<Vec<lingxi_core::host::McpResourceContentsRich>, McpClientError> {
        self.read_resource_rich_detailed(uri, output_dir)
            .await
            .map_err(|error| match error {
                McpClientError::Result(result) => mcp_client_error_from_result(result),
                other => other,
            })
    }

    /// As [`Self::read_resource_rich`], retaining the peer's JSON-RPC code
    /// and exact message for consumers that distinguish missing resources.
    pub async fn read_resource_rich_detailed(
        &self,
        uri: &JsonProjection,
        output_dir: &std::path::Path,
    ) -> Result<Vec<lingxi_core::host::McpResourceContentsRich>, McpClientError> {
        let params = Utf16JsonProjection::object(vec![("uri".to_owned(), uri.clone())])
            .expect("fixed resources/read request members are unique");
        let raw_source = self
            .request_result_projection("resources/read", params)
            .await?;
        let source = raw_source
            .to_json_string()
            .map_err(|error| McpClientError::Deserialize(error.to_string().into()))?;
        let resp: ResourceReadRichResponse = serde_json::from_str(&source)
            .map_err(|e| McpClientError::Deserialize(e.to_string().into()))?;
        let raw: Vec<crate::mcp_output_storage::RawResourceContent> = resp
            .contents
            .into_iter()
            .map(|c| crate::mcp_output_storage::RawResourceContent {
                // Echo the request URI when the server omits one (parity with
                // the posix transport).
                uri: c.uri.unwrap_or_else(|| uri.clone()),
                mime_type: c.mime_type,
                meta: c.meta,
                text: c.text,
                blob: c.blob,
            })
            .collect();
        let (now_millis, rand_tag) = persist_id_seed();
        let server = self.server_name.clone();
        let directory = output_dir.to_owned();
        tokio::task::spawn_blocking(move || {
            crate::mcp_output_storage::map_resource_contents(
                raw, &server, &directory, now_millis, &rand_tag,
            )
        })
        .await
        .map_err(|err| McpClientError::Rpc(err.to_string().into()))
    }

    /// The RAW `capabilities` object captured during `initialize`, or `None`
    /// if `initialize` has not completed. See [`Self::raw_server_capabilities`]
    /// — the decoded [`ServerCapabilitiesDto`] drops `extensions`, which the
    /// MCP-skills directory-read predicate needs.
    pub async fn server_capabilities_raw(&self) -> Option<Utf16JsonProjection> {
        self.raw_server_capabilities.read().await.clone()
    }

    /// Paginated `resources/directory/read` — the port of 2.1.238's
    /// `readMcpDirectory` (`Cpv`, oracle @289723766):
    ///
    /// ```js
    /// async function Cpv(e,t){
    ///   if(!FSf(e.capabilities))throw Error("readMcpDirectory called on a server without directoryRead capability");
    ///   let r=[],n,o=0;
    ///   do{ let i;
    ///       try{ i=await ug(e.client).request({method:"resources/directory/read",params:{uri:t,...n&&{cursor:n}}},F5e,{timeout:uC()}) }
    ///       catch(s){ if(o===0||!(s instanceof Jy&&s.code===Qp.InvalidParams))throw s;
    ///                 return It(e.name,`resources/directory/read ${t}: page ${o+1} returned InvalidParams on cursor; returning ${r.length} entries from prior pages`),r }
    ///       r.push(...i.resources),n=i.nextCursor,o++
    ///   }while(n&&o<NSf);
    ///   if(n)It(e.name,`resources/directory/read ${t}: stopped at ${NSf} pages with more pending`);
    ///   return r}
    /// var NSf=20;
    /// ```
    ///
    /// Three details are load-bearing and preserved verbatim:
    /// * `cursor` is OMITTED from `params` on the first page (`...n&&{cursor:n}`),
    ///   not sent as `null`.
    /// * An `InvalidParams` (-32602) failure is tolerated ONLY after page 1 —
    ///   it means the server rejected the cursor, and the pages already
    ///   collected are returned instead of erroring. Any other code, or an
    ///   InvalidParams on the FIRST page, propagates.
    /// * The page loop is hard-capped at [`MAX_MCP_DIRECTORY_PAGES`]; a cursor
    ///   still pending at the cap is logged and the partial listing returned.
    ///
    /// The capability precondition is the CALLER's (`ReadMcpResourceDirTool`
    /// checks `serverDeclaresDirectoryRead` and returns the model-facing
    /// "does not support directory listing." message before reaching here), so
    /// this method does not re-derive it.
    pub async fn read_mcp_directory(
        &self,
        uri: &JsonProjection,
    ) -> Result<Vec<McpDirectoryEntry>, McpClientError> {
        let mut out: Vec<McpDirectoryEntry> = Vec::new();
        let mut cursor: Option<JsonProjection> = None;
        let mut page: usize = 0;
        loop {
            let mut fields = vec![("uri".to_owned(), uri.clone())];
            if let Some(cursor) = cursor.clone() {
                fields.push(("cursor".to_owned(), cursor));
            }
            let params =
                Utf16JsonProjection::object(fields).expect("directory request fields are unique");
            let raw_source = match self
                .request_result_projection("resources/directory/read", params)
                .await
            {
                Ok(source) => source,
                Err(e) => {
                    if page > 0
                        && matches!(&e, McpResultError::Connection(rpc) if is_invalid_params(rpc))
                    {
                        tracing::warn!(
                            target: "lingxi_mcp::client",
                            server = %self.server_name,
                            "resources/directory/read {}: page {} returned InvalidParams on cursor; returning {} entries from prior pages",
                            uri.to_json_string().unwrap_or_else(|_| "<invalid-uri>".into()),
                            page + 1,
                            out.len(),
                        );
                        return Ok(out);
                    }
                    return Err(McpClientError::Rpc(result_error_diagnostic(&e)));
                }
            };
            let source = raw_source
                .to_json_string()
                .map_err(|error| McpClientError::Deserialize(error.to_string().into()))?;
            let resp: DirectoryReadResponse = serde_json::from_str(&source)
                .map_err(|e| McpClientError::Deserialize(e.to_string().into()))?;
            out.extend(resp.resources);
            cursor = decode_next_cursor(resp.next_cursor)?;
            page += 1;
            if cursor.is_none() || page >= MAX_MCP_DIRECTORY_PAGES {
                break;
            }
        }
        if cursor.is_some() {
            tracing::warn!(
                target: "lingxi_mcp::client",
                server = %self.server_name,
                "resources/directory/read {}: stopped at {} pages with more pending",
                uri.to_json_string().unwrap_or_else(|_| "<invalid-uri>".into()),
                MAX_MCP_DIRECTORY_PAGES,
            );
        }
        Ok(out)
    }

    /// Liveness probe — JSON-RPC `ping` with no params; success on any
    /// non-error response. The health checker uses this to detect dead
    /// servers without forcing a full `tools/list` roundtrip.
    pub async fn ping(&self) -> Result<(), McpClientError> {
        let params = Utf16JsonProjection::parse("null").expect("null JSON");
        let source = self
            .request_result_projection("ping", params)
            .await
            .map_err(mcp_client_error_from_result)?;
        source
            .to_json_string()
            .map_err(|error| McpClientError::Deserialize(error.to_string().into()))?;
        Ok(())
    }
}

/// One MCP progress update forwarded from a `notifications/progress` received
/// during an in-flight `tools/call` (MCP.4). Mirrors the SDK `onprogress`
/// payload (`{ progress, total, message }`, `services/mcp/client.ts:3109-3111`).
#[derive(Debug, Clone, PartialEq)]
pub struct McpProgressEvent {
    /// Monotonic progress amount reported by the server.
    pub progress: f64,
    /// Optional total against which `progress` advances.
    pub total: Option<f64>,
    /// Optional human-readable status message.
    pub message: Option<Utf16JsonProjection>,
}

/// Callback invoked for each forwarded MCP progress notification (MCP.4).
/// Cloneable and `Send + Sync` so it can be moved into the broadcast-forwarder
/// task that [`McpClient::call_tool_with_meta`] spawns.
pub type McpProgressCallback = Arc<dyn Fn(McpProgressEvent) + Send + Sync>;

/// Wire-level shape of a `prompts/list` response body.
#[derive(Debug, Deserialize)]
struct PromptsListResponse {
    #[serde(
        rename = "nextCursor",
        default,
        deserialize_with = "lingxi_core::types::utf16_json::raw_json_serde::deserialize_option"
    )]
    next_cursor: Option<JsonProjection>,
    #[serde(default)]
    prompts: Vec<RawPrompt>,
}

/// Wire-level shape for one prompt entry inside `prompts/list`.
#[derive(Debug, Deserialize)]
struct RawPrompt {
    #[serde(deserialize_with = "deserialize_required_source_string")]
    name: JsonProjection,
    #[serde(default, deserialize_with = "deserialize_optional_source_string")]
    description: Option<JsonProjection>,
    #[serde(default)]
    arguments: Vec<RawPromptArgument>,
}

/// Wire-level shape for one prompt argument.
#[derive(Debug, Deserialize)]
struct RawPromptArgument {
    #[serde(deserialize_with = "deserialize_required_source_string")]
    name: JsonProjection,
    #[serde(default, deserialize_with = "deserialize_optional_source_string")]
    description: Option<JsonProjection>,
    #[serde(default)]
    required: bool,
}

/// Wire-level shape of a `resources/list` response body.
#[derive(Debug, Deserialize)]
struct ResourcesListResponse {
    #[serde(
        rename = "nextCursor",
        default,
        deserialize_with = "lingxi_core::types::utf16_json::raw_json_serde::deserialize_option"
    )]
    next_cursor: Option<JsonProjection>,
    #[serde(default)]
    resources: Vec<RawResource>,
}

/// Hard cap on paginated ordinary list methods (`tools/list`, `prompts/list`,
/// `resources/list`). A pending cursor past this point logs and returns the
/// partial aggregate rather than looping forever on a bad server.
pub const MAX_MCP_LIST_PAGES: usize = 20;

/// Wire-level shape for one resource entry inside `resources/list`.
#[derive(Debug, Deserialize)]
struct RawResource {
    #[serde(deserialize_with = "deserialize_required_source_string")]
    uri: JsonProjection,
    #[serde(
        default = "empty_source_string",
        deserialize_with = "deserialize_required_source_string"
    )]
    name: JsonProjection,
    #[serde(default, deserialize_with = "deserialize_optional_source_string")]
    description: Option<JsonProjection>,
    #[serde(rename = "mimeType", default)]
    mime_type: Option<String>,
    #[serde(
        rename = "_meta",
        default,
        deserialize_with = "lingxi_core::types::utf16_json::raw_json_serde::deserialize_option"
    )]
    meta: Option<JsonProjection>,
}

/// TR-03 `NSf` (oracle @289724681) — the hard page cap on a paginated
/// `resources/directory/read`. A cursor still pending at this page count is
/// logged and the partial listing returned.
pub const MAX_MCP_DIRECTORY_PAGES: usize = 20;

/// One direct child of a directory resource, as returned by
/// `resources/directory/read` (oracle schema `F5e = H5e.extend({resources:$d(CQe)})`,
/// @287151819 — the paginated-result base plus a resource array).
///
/// Subdirectories are distinguished by `mime_type == "inode/directory"`
/// (oracle `JBn`).
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct McpDirectoryEntry {
    /// Child resource URI — the value to pass back as `uri` to descend.
    #[serde(with = "lingxi_core::types::utf16_json::raw_json_serde")]
    pub uri: JsonProjection,
    /// Child resource name.
    #[serde(
        default = "empty_source_string",
        with = "lingxi_core::types::utf16_json::raw_json_serde"
    )]
    pub name: JsonProjection,
    /// Child MIME type; absent when the server omits it (the oracle maps
    /// `c.mimeType!==void 0 ? qG(c.mimeType) : void 0`, i.e. an omitted type
    /// stays omitted rather than becoming `""`).
    #[serde(
        rename = "mimeType",
        default,
        skip_serializing_if = "Option::is_none",
        serialize_with = "lingxi_core::types::utf16_json::raw_json_serde::serialize_option",
        deserialize_with = "lingxi_core::types::utf16_json::raw_json_serde::deserialize_option"
    )]
    pub mime_type: Option<JsonProjection>,
}

/// Wire-level shape of one `resources/directory/read` page.
#[derive(Debug, Deserialize)]
struct DirectoryReadResponse {
    #[serde(default)]
    resources: Vec<McpDirectoryEntry>,
    /// Opaque continuation token; `None`/absent ends the pagination loop.
    #[serde(
        rename = "nextCursor",
        default,
        deserialize_with = "lingxi_core::types::utf16_json::raw_json_serde::deserialize_option"
    )]
    next_cursor: Option<JsonProjection>,
}

/// `s instanceof Jy && s.code === Qp.InvalidParams` — the oracle's tolerated
/// mid-pagination failure. JSON-RPC `InvalidParams` is -32602.
fn is_invalid_params(e: &jsonrpc::ConnectionError) -> bool {
    matches!(
        e,
        jsonrpc::ConnectionError::Router(jsonrpc::RouterError::Remote(r))
            if r.code == JSONRPC_INVALID_PARAMS
    )
}

/// JSON-RPC reserved error code for `InvalidParams` (`Qp.InvalidParams`).
const JSONRPC_INVALID_PARAMS: i64 = -32602;

/// Wire-level shape of a `resources/read` response body.
#[derive(Debug, Deserialize)]
struct ResourceReadResponse {
    contents: Vec<RawResourceContent>,
}

/// Wire-level shape for one element of the `contents` array in `resources/read`.
#[derive(Debug, Deserialize)]
struct RawResourceContent {
    #[serde(deserialize_with = "deserialize_required_source_string")]
    uri: JsonProjection,
    #[serde(
        default = "empty_source_string",
        deserialize_with = "deserialize_required_source_string"
    )]
    text: JsonProjection,
    #[serde(rename = "mimeType", default)]
    mime_type: Option<String>,
    #[serde(
        rename = "_meta",
        default,
        deserialize_with = "lingxi_core::types::utf16_json::raw_json_serde::deserialize_option"
    )]
    meta: Option<JsonProjection>,
}

/// Wire-level shape of a `resources/read` response for the MCP-5d rich path.
/// Separate from [`ResourceReadResponse`] so the legacy single-content path is
/// untouched: here every field is optional so a text block, a blob block, or an
/// opaque block all deserialize.
#[derive(Debug, Deserialize)]
struct ResourceReadRichResponse {
    #[serde(default)]
    contents: Vec<RawResourceContentRich>,
}

/// Wire-level shape for one `contents[]` element on the rich path.
#[derive(Debug, Deserialize)]
struct RawResourceContentRich {
    #[serde(default, deserialize_with = "deserialize_optional_source_string")]
    uri: Option<JsonProjection>,
    #[serde(rename = "mimeType", default)]
    mime_type: Option<String>,
    #[serde(
        rename = "_meta",
        default,
        deserialize_with = "lingxi_core::types::utf16_json::raw_json_serde::deserialize_option"
    )]
    meta: Option<JsonProjection>,
    #[serde(default, deserialize_with = "deserialize_optional_source_string")]
    text: Option<JsonProjection>,
    #[serde(default)]
    blob: Option<String>,
}

/// Produce the `(now_millis, rand_tag)` seed for a blob `persistId`, mirroring
/// the TS `Date.now()` + `Math.random().toString(36).slice(2, 8)` pair
/// (`ReadMcpResourceTool.ts:114`). The exact value is non-load-bearing (it only
/// has to be unique per block); only the *template shape* is locked.
fn persist_id_seed() -> (u128, String) {
    // 6 lowercase-alphanumeric chars derived from a coarse nanosecond mix —
    // avoids pulling in an RNG crate while staying collision-resistant enough
    // for per-block filenames.
    const ALPHABET: &[u8; 36] = b"0123456789abcdefghijklmnopqrstuvwxyz";
    let now_millis = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    let mut seed = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| u64::from(d.subsec_nanos()))
        .unwrap_or(0)
        .wrapping_mul(6_364_136_223_846_793_005)
        .wrapping_add(1_442_695_040_888_963_407);
    let mut tag = String::with_capacity(6);
    for _ in 0..6 {
        tag.push(ALPHABET[(seed % 36) as usize] as char);
        seed /= 36;
    }
    (now_millis, tag)
}

/// Default per-call timeout for `tools/call` — 1:1 with claude-code's
/// `DEFAULT_MCP_TOOL_TIMEOUT_MS = 100_000_000` (~27.8h, "effectively infinite";
/// `client.ts:208-211`). Overridable per call via the `MCP_TOOL_TIMEOUT` env
/// var; see [`mcp_tool_timeout`]. (The previous 60s value was a fidelity bug:
/// it spuriously timed out legitimately long-running MCP tools that claude-code
/// lets run.)
pub const DEFAULT_CALL_TOOL_TIMEOUT_MS: u64 = 100_000_000;

/// [`DEFAULT_CALL_TOOL_TIMEOUT_MS`] as a [`std::time::Duration`].
pub const DEFAULT_CALL_TOOL_TIMEOUT: std::time::Duration =
    std::time::Duration::from_millis(DEFAULT_CALL_TOOL_TIMEOUT_MS);

/// Lower clamp for a resolved `tools/call` timeout — `Math.max(n, 1000)` in
/// claude-code's `BHs`.
const MCP_TOOL_TIMEOUT_MIN_MS: u64 = 1_000;
/// Upper clamp for a resolved `tools/call` timeout — claude-code's `WLd`
/// (`2_147_483_647`, i.e. `i32::MAX` ms, the largest value `setTimeout`
/// accepts without truncation).
const MCP_TOOL_TIMEOUT_MAX_MS: u64 = 2_147_483_647;

/// Resolve the per-call `tools/call` timeout with NO per-server config value —
/// equivalent to `mcp_tool_timeout_for(None)`. Used by call sites that lack a
/// resolved server config (e.g. the low-level platform transport).
#[must_use]
pub fn mcp_tool_timeout() -> std::time::Duration {
    mcp_tool_timeout_for(None)
}

/// Resolve the per-call `tools/call` timeout, honouring an optional per-server
/// config `timeout` — a 1:1 port of claude-code `BHs` (`client.ts`):
///
/// ```js
/// function BHs(e){
///   let t=parseInt(process.env.MCP_TOOL_TIMEOUT||"",10),
///       n=(e?.timeout!==void 0 && e.timeout>=1000 ? e.timeout : void 0)
///         ?? (t>0 ? t : void 0) ?? 1e8;
///   return Math.min(Math.max(n,1000), 2147483647)
/// }
/// ```
///
/// Precedence: the config timeout wins **only when `>= 1000ms`**; otherwise the
/// `MCP_TOOL_TIMEOUT` env var (when it parses `> 0`); otherwise the
/// [`DEFAULT_CALL_TOOL_TIMEOUT_MS`] (`1e8`) default. The chosen value is then
/// clamped to `[1000, 2_147_483_647]` ms.
#[must_use]
pub fn mcp_tool_timeout_for(config_timeout_ms: Option<u64>) -> std::time::Duration {
    resolve_tool_timeout_bhs(
        config_timeout_ms,
        std::env::var("MCP_TOOL_TIMEOUT").ok().as_deref(),
    )
}

/// Pure core of [`mcp_tool_timeout_for`] (config + env injected for
/// testability); see that function for the `BHs` reference.
fn resolve_tool_timeout_bhs(
    config_timeout_ms: Option<u64>,
    env_value: Option<&str>,
) -> std::time::Duration {
    let n = config_timeout_ms
        .filter(|&ms| ms >= MCP_TOOL_TIMEOUT_MIN_MS)
        .or_else(|| {
            env_value
                .and_then(parse_int_base10_prefix)
                .filter(|&ms| ms > 0)
        })
        .unwrap_or(DEFAULT_CALL_TOOL_TIMEOUT_MS);
    std::time::Duration::from_millis(n.clamp(MCP_TOOL_TIMEOUT_MIN_MS, MCP_TOOL_TIMEOUT_MAX_MS))
}

/// Env-only shim retained for the existing test surface: equivalent to
/// `resolve_tool_timeout_bhs(None, env_value)`.
#[cfg(test)]
fn resolve_tool_timeout(env_value: Option<&str>) -> std::time::Duration {
    resolve_tool_timeout_bhs(None, env_value)
}

/// Default `tools/call` **idle** timeout for a stdio server — claude-code
/// `RMy = 1_800_000` (30 min). The idle timeout aborts a call after this many
/// ms of *silence* (no response and no `notifications/progress`), independent of
/// the overall [`mcp_tool_timeout_for`] ceiling.
const MCP_TOOL_IDLE_TIMEOUT_STDIO_MS: u64 = 1_800_000;
/// Default `tools/call` idle timeout for a *remote* (sse/http/ws) server —
/// claude-code `AMy = 300_000` (5 min).
const MCP_TOOL_IDLE_TIMEOUT_REMOTE_MS: u64 = 300_000;

/// Cadence at which the idle watchdog samples the silence deadline — claude-code
/// arms its silence check on a `setInterval(..., 30000)`, so the *effective*
/// idle-abort granularity is 30s (the first sample can only fire one interval
/// in). Mirrored here as the watchdog's poll interval.
const MCP_TOOL_IDLE_CHECK_INTERVAL: std::time::Duration = std::time::Duration::from_secs(30);

/// Idle/silence watchdog for a single `tools/call`. Samples `last_activity`
/// every [`MCP_TOOL_IDLE_CHECK_INTERVAL`]; once the silence since the last
/// inbound `notifications/progress` (or the call start) exceeds `idle_timeout`,
/// resolves to [`McpClientError::IdleTimeout`]. Only ever resolves to `Err`
/// (never `Ok`) — it is one arm of the `tools/call` race in
/// [`McpClient::call_tool_with_meta`]; when the call responds first this future
/// is dropped. Mirrors claude-code's silence check inside the 30s watchdog
/// `setInterval` (abort with the `"MCP tool idle timeout"` `Bn`).
async fn idle_watchdog(
    idle_timeout: std::time::Duration,
    last_activity: Arc<std::sync::Mutex<tokio::time::Instant>>,
    server: String,
    tool: String,
) -> Result<McpToolResultDto, McpClientError> {
    loop {
        tokio::time::sleep(MCP_TOOL_IDLE_CHECK_INTERVAL).await;
        let elapsed = last_activity
            .lock()
            .map(|a| a.elapsed())
            .unwrap_or_default();
        // `Date.now() - v > b` — strictly greater, matching the `GLd` watchdog.
        if elapsed > idle_timeout {
            return Err(McpClientError::IdleTimeout {
                server,
                tool,
                // `B = Math.floor((Date.now() - v) / 1000)`.
                secs: elapsed.as_secs(),
            });
        }
    }
}

/// Resolve the per-call **idle** timeout — a 1:1 port of claude-code `GLd`
/// (`services/mcp/client.ts`):
///
/// ```js
/// function GLd(e){
///   let t=e?.type??"stdio";
///   if(xMy.has(t))return 0;                       // xMy = {"sse-ide","ws-ide","sdk"}
///   let r=be.CLAUDE_CODE_MCP_TOOL_IDLE_TIMEOUT ?? (t==="stdio"?RMy:AMy);
///   if(r<=0)return 0;                             // env 0 (or negative) disables
///   let n=e?.timeout!==void 0 && e.timeout>=1000 ? e.timeout : 0;
///   return Math.min(Math.max(r,n,1000), BHs(e))   // capped by the per-call ceiling
/// }
/// ```
///
/// Returns `0` when the idle timeout is disabled: for the in-process transports
/// (`SseIde`/`SdkControl`/`InProcess`, mirroring `xMy`), or when
/// `CLAUDE_CODE_MCP_TOOL_IDLE_TIMEOUT` parses to `<= 0`. Otherwise the resolved
/// idle window is `max(env-or-default, config.timeout, 1000)` clamped **down** to
/// the [`mcp_tool_timeout_for`] (`BHs`) ceiling, so it never exceeds the hard
/// call timeout.
#[must_use]
pub fn mcp_tool_idle_timeout_for(
    config_timeout_ms: Option<u64>,
    transport_kind: McpTransportKind,
) -> std::time::Duration {
    resolve_idle_timeout_gld(
        config_timeout_ms,
        transport_kind,
        std::env::var("CLAUDE_CODE_MCP_TOOL_IDLE_TIMEOUT")
            .ok()
            .as_deref(),
        std::env::var("MCP_TOOL_TIMEOUT").ok().as_deref(),
    )
}

/// Pure core of [`mcp_tool_idle_timeout_for`] (config + env injected for
/// testability); see that function for the `GLd` reference.
fn resolve_idle_timeout_gld(
    config_timeout_ms: Option<u64>,
    transport_kind: McpTransportKind,
    idle_env: Option<&str>,
    tool_timeout_env: Option<&str>,
) -> std::time::Duration {
    // `xMy.has(type)` — the in-process transports carry no idle timeout.
    if transport_kind_is_in_process(transport_kind) {
        return std::time::Duration::ZERO;
    }
    // `be.CLAUDE_CODE_MCP_TOOL_IDLE_TIMEOUT ?? (stdio ? RMy : AMy)`. The env
    // accessor parses a base-10 integer; a missing / non-numeric value falls to
    // the transport default. A value that parses `<= 0` disables the idle timeout.
    let r = match idle_env.and_then(parse_int_signed_base10_prefix) {
        Some(v) => v,
        None => i128::from(if matches!(transport_kind, McpTransportKind::Stdio) {
            MCP_TOOL_IDLE_TIMEOUT_STDIO_MS
        } else {
            MCP_TOOL_IDLE_TIMEOUT_REMOTE_MS
        }),
    };
    if r <= 0 {
        return std::time::Duration::ZERO;
    }
    // `r > 0` here, so narrowing to the ms domain is lossless (an absurdly large
    // env value saturates at the BHs ceiling anyway).
    let r = u64::try_from(r).unwrap_or(MCP_TOOL_TIMEOUT_MAX_MS);
    // `n = config.timeout>=1000 ? config.timeout : 0`.
    let n = config_timeout_ms
        .filter(|&ms| ms >= MCP_TOOL_TIMEOUT_MIN_MS)
        .unwrap_or(0);
    // `Math.min(Math.max(r, n, 1000), BHs(e))`. The BHs ceiling is always
    // `<= WLd` (i32::MAX ms), so the `u128 -> u64` narrowing never truncates.
    let ceiling =
        u64::try_from(resolve_tool_timeout_bhs(config_timeout_ms, tool_timeout_env).as_millis())
            .unwrap_or(MCP_TOOL_TIMEOUT_MAX_MS);
    let floor = r.max(n).max(MCP_TOOL_TIMEOUT_MIN_MS);
    std::time::Duration::from_millis(floor.min(ceiling))
}

/// The in-process MCP transports that carry no idle timeout — mirrors
/// claude-code's `xMy = new Set(["sse-ide","ws-ide","sdk"])` (`GLd`). These are
/// same-process bridges (IDE / SDK control), for which a silence watchdog is
/// meaningless.
///
/// All THREE `xMy` members are covered: `SseIde` = `"sse-ide"`, `WsIde` =
/// `"ws-ide"` (§10's variant — omitting it gave a `ws-ide` transport the
/// 5-minute `AMy` remote default the oracle disables), `SdkControl` = `"sdk"`.
/// `InProcess` has no oracle counterpart and is this port's own same-process
/// bridge, which belongs to the set for the same reason.
pub(crate) fn transport_kind_is_in_process(kind: McpTransportKind) -> bool {
    matches!(
        kind,
        McpTransportKind::SseIde
            | McpTransportKind::WsIde
            | McpTransportKind::SdkControl
            | McpTransportKind::InProcess
    )
}

/// Lower clamp / default for the HTTP non-GET **fetch** timeout — claude-code
/// `FLd = 60_000` (`jHs`). When no config `timeout` and no `MCP_TOOL_TIMEOUT`
/// env override resolve, the fetch timeout is exactly this floor.
const MCP_HTTP_FETCH_TIMEOUT_FLOOR_MS: u64 = 60_000;

/// Resolve the Streamable-HTTP **non-GET fetch** timeout — a 1:1 port of
/// claude-code `jHs` (`services/mcp/client.ts`):
///
/// ```js
/// function jHs(e){
///   let t=parseInt(process.env.MCP_TOOL_TIMEOUT||"",10),
///       n=(e?.timeout!==void 0 && e.timeout>=1000 ? e.timeout : void 0) ?? (t>0 ? t : void 0);
///   return n!==void 0 ? Math.min(Math.max(n,FLd),WLd) : FLd   // FLd=60000, WLd=2147483647
/// }
/// ```
///
/// This bounds the time-to-response-*headers* of an HTTP POST (the `fetch`
/// resolves once headers arrive; a streaming SSE body is read afterwards without
/// this bound — claude-code clears the timer in the `finally` of `await
/// fetch(...)`). Precedence: config `timeout` (`>= 1000ms`) → `MCP_TOOL_TIMEOUT`
/// env (`> 0`) → `60_000`. When either resolves, the value is clamped to
/// `[60_000, 2_147_483_647]`; otherwise it is exactly `60_000`.
#[must_use]
pub fn mcp_http_fetch_timeout_for(config_timeout_ms: Option<u64>) -> std::time::Duration {
    resolve_http_fetch_timeout_jhs(
        config_timeout_ms,
        std::env::var("MCP_TOOL_TIMEOUT").ok().as_deref(),
    )
}

/// Pure core of [`mcp_http_fetch_timeout_for`] (config + env injected for
/// testability); see that function for the `jHs` reference.
fn resolve_http_fetch_timeout_jhs(
    config_timeout_ms: Option<u64>,
    env_value: Option<&str>,
) -> std::time::Duration {
    let n = config_timeout_ms
        .filter(|&ms| ms >= MCP_TOOL_TIMEOUT_MIN_MS)
        .or_else(|| {
            env_value
                .and_then(parse_int_base10_prefix)
                .filter(|&ms| ms > 0)
        });
    let ms = match n {
        Some(v) => v.clamp(MCP_HTTP_FETCH_TIMEOUT_FLOOR_MS, MCP_TOOL_TIMEOUT_MAX_MS),
        None => MCP_HTTP_FETCH_TIMEOUT_FLOOR_MS,
    };
    std::time::Duration::from_millis(ms)
}

/// JS `parseInt(s, 10)` allowing a leading `-` (the idle-timeout env may be set
/// to a negative or `0` value to *disable* the watchdog, which
/// [`resolve_idle_timeout_gld`] treats via its `r <= 0` guard). Returns `None`
/// when no digits lead (JS `NaN` → the `??` default). Widened to `i128` so a
/// negative parses distinctly from absent.
fn parse_int_signed_base10_prefix(s: &str) -> Option<i128> {
    let t = s.trim_start();
    let (neg, t) = match t.strip_prefix('-') {
        Some(rest) => (true, rest),
        None => (false, t.strip_prefix('+').unwrap_or(t)),
    };
    let digits: String = t.chars().take_while(char::is_ascii_digit).collect();
    let v = digits.parse::<i128>().ok()?;
    Some(if neg { -v } else { v })
}

/// JS `parseInt(s, 10)` for the non-negative case: skip leading ASCII
/// whitespace, accept an optional `+`, consume leading base-10 digits, and
/// ignore any trailing characters (`"100abc"` → `100`). Returns `None` when no
/// digits lead (JS `NaN`). A leading `-` also yields `None` — negative timeouts
/// are nonsensical and would be rejected by the `> 0` filter anyway (a safer,
/// documented divergence from JS, which would treat a negative as immediate).
fn parse_int_base10_prefix(s: &str) -> Option<u64> {
    let t = s.trim_start();
    let t = t.strip_prefix('+').unwrap_or(t);
    let digits: String = t.chars().take_while(char::is_ascii_digit).collect();
    digits.parse::<u64>().ok()
}

/// Wire-level shape of a `tools/list` response body.
#[derive(Debug, Deserialize)]
struct ToolsListResponse {
    #[serde(
        rename = "nextCursor",
        default,
        deserialize_with = "lingxi_core::types::utf16_json::raw_json_serde::deserialize_option"
    )]
    next_cursor: Option<Utf16JsonProjection>,
    #[serde(default)]
    tools: Vec<RawTool>,
}

/// Wire-level shape for one tool entry inside `tools/list`. The optional
/// `_meta` block carries claude-code-specific hints
/// (`anthropic/searchHint` for retrieval prefiltering, `anthropic/alwaysLoad`
/// to force-include the tool in the agent prompt even when the search hint
/// doesn't match, `anthropic/requiresUserInteraction` to mark a tool that
/// needs fresh interaction on every call).
#[derive(Debug, Deserialize)]
struct RawTool {
    name: crate::McpServerName,
    #[serde(default, deserialize_with = "deserialize_optional_source_string")]
    description: Option<JsonProjection>,
    #[serde(
        rename = "inputSchema",
        default = "null_projection",
        deserialize_with = "lingxi_core::types::utf16_json::raw_json_serde::deserialize"
    )]
    input_schema: Utf16JsonProjection,
    #[serde(
        rename = "outputSchema",
        default,
        deserialize_with = "lingxi_core::types::utf16_json::raw_json_serde::deserialize_option"
    )]
    output_schema: Option<Utf16JsonProjection>,
    #[serde(default)]
    annotations: Option<lingxi_core::host::McpToolAnnotationsDto>,
    #[serde(default)]
    icons: Vec<lingxi_core::host::McpIconDto>,
    #[serde(
        default,
        rename = "_meta",
        deserialize_with = "lingxi_core::types::utf16_json::raw_json_serde::deserialize_option"
    )]
    meta: Option<Utf16JsonProjection>,
}

fn decode_tools_list_page(
    raw: &Utf16JsonProjection,
) -> Result<(Vec<RawTool>, Option<Utf16JsonProjection>), McpClientError> {
    let source = raw
        .to_json_string()
        .map_err(|error| McpClientError::Deserialize(error.to_string().into()))?;
    let response: ToolsListResponse = serde_json::from_str(&source)
        .map_err(|error| McpClientError::Deserialize(error.to_string().into()))?;
    let next_cursor = match response.next_cursor {
        None => None,
        Some(cursor) if cursor.at_pointer("").is_some_and(|value| value.is_null()) => None,
        Some(cursor)
            if cursor
                .at_pointer("")
                .and_then(|value| value.as_str())
                .is_some() =>
        {
            Some(cursor)
        }
        Some(_) => {
            return Err(McpClientError::Deserialize(
                "tools/list nextCursor must be a string or null".into(),
            ));
        }
    };
    Ok((response.tools, next_cursor))
}

fn decode_prompts_list_page(
    raw: &Utf16JsonProjection,
) -> Result<(Vec<RawPrompt>, Option<JsonProjection>), McpClientError> {
    let source = raw
        .to_json_string()
        .map_err(|error| McpClientError::Deserialize(error.to_string().into()))?;
    let mut response: PromptsListResponse = serde_json::from_str(&source)
        .map_err(|error| McpClientError::Deserialize(error.to_string().into()))?;
    for prompt in &mut response.prompts {
        prompt.name = sanitize_source_prompt_string(prompt.name.clone());
        prompt.description = prompt.description.take().map(sanitize_source_prompt_string);
        for argument in &mut prompt.arguments {
            argument.name = sanitize_source_prompt_string(argument.name.clone());
            argument.description = argument
                .description
                .take()
                .map(sanitize_source_prompt_string);
        }
    }
    Ok((response.prompts, decode_next_cursor(response.next_cursor)?))
}

fn decode_resources_list_page(
    raw: &Utf16JsonProjection,
) -> Result<(Vec<RawResource>, Option<JsonProjection>), McpClientError> {
    let source = raw
        .to_json_string()
        .map_err(|error| McpClientError::Deserialize(error.to_string().into()))?;
    let response: ResourcesListResponse = serde_json::from_str(&source)
        .map_err(|error| McpClientError::Deserialize(error.to_string().into()))?;
    Ok((
        response.resources,
        decode_next_cursor(response.next_cursor)?,
    ))
}

fn decode_next_cursor(
    cursor: Option<JsonProjection>,
) -> Result<Option<JsonProjection>, McpClientError> {
    match cursor {
        None => Ok(None),
        Some(value) if value.at_pointer("").is_some_and(|view| view.is_null()) => Ok(None),
        Some(value)
            if value
                .at_pointer("")
                .and_then(|view| view.as_str())
                .is_some() =>
        {
            Ok(Some(value))
        }
        Some(_) => Err(McpClientError::Deserialize(
            "MCP list nextCursor must be a string or null".into(),
        )),
    }
}

#[cfg(test)]
mod pagination_cursor_identity_tests {
    use super::pagination_cursor_identity;
    use lingxi_core::types::utf16_json::Utf16JsonProjection;

    #[test]
    fn cursor_identity_uses_decoded_utf16_units_not_json_source_spelling() {
        let escaped =
            Utf16JsonProjection::parse(r#""\u0061\uD800""#).expect("escaped cursor is valid JSON");
        let literal =
            Utf16JsonProjection::parse(r#""a\uD800""#).expect("equivalent cursor is valid JSON");
        let different =
            Utf16JsonProjection::parse(r#""a\uD801""#).expect("different cursor is valid JSON");

        assert_eq!(pagination_cursor_identity(&escaped), vec![0x0061, 0xD800]);
        assert_eq!(
            pagination_cursor_identity(&escaped),
            pagination_cursor_identity(&literal),
            "equivalent JavaScript strings must match despite different JSON escapes"
        );
        assert_ne!(
            pagination_cursor_identity(&escaped),
            pagination_cursor_identity(&different),
            "distinct UTF-16 strings must remain distinct"
        );
    }
}

fn sanitize_source_prompt_string(value: JsonProjection) -> JsonProjection {
    let Some(units) = value.string_units("") else {
        return value;
    };
    let Ok(text) = String::from_utf16(&units) else {
        // Preserve ill-formed UTF-16 exactly rather than routing it through a
        // Rust String that would replace unpaired code units.
        return value;
    };
    source_string(&partially_sanitize_unicode(&text))
}

/// Native catalog names pass through `fg` before compatibility normalization:
/// isolated UTF-16 units are removed, rather than replaced or sent upstream.
pub(crate) fn sanitize_catalog_name_units(units: &[u16]) -> String {
    use unicode_normalization::UnicodeNormalization;
    static REMOVED: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r"[\p{Cf}\p{Co}\p{Cn}]")
            .expect("native Unicode category expression is valid")
    });
    let mut value = char::decode_utf16(units.iter().copied())
        .filter_map(Result::ok)
        .collect::<String>();
    if value.is_ascii() {
        return value;
    }
    for _ in 0..10 {
        let normalized = value.nfkc().collect::<String>();
        let clean = REMOVED.replace_all(&normalized, "").into_owned();
        if clean == value {
            return clean;
        }
        value = clean;
    }
    value
}

fn tool_meta_search_hint(meta: &Option<Utf16JsonProjection>) -> Option<JsonProjection> {
    let source = meta
        .as_ref()?
        .subprojection_property_units(&"anthropic/searchHint".encode_utf16().collect::<Vec<_>>())
        .ok()?;
    source.string_units("").map(|_| source)
}

fn tool_meta_always_load(meta: &Option<Utf16JsonProjection>) -> Option<bool> {
    meta.as_ref()
        .and_then(|meta| meta.get_property("anthropic/alwaysLoad"))
        .and_then(|value| value.as_bool())
}

fn tool_meta_requires_user_interaction(meta: &Option<Utf16JsonProjection>) -> bool {
    meta.as_ref()
        .and_then(|meta| meta.get_property("anthropic/requiresUserInteraction"))
        .and_then(|value| value.as_bool())
        .unwrap_or(false)
}

/// Wire-level shape of a `tools/call` response body.
///
/// Optional `CallToolResult` source members are decoded as raw projections and
/// forwarded without materializing their JSON values. This preserves explicit
/// null, exact UTF-16 strings, and Native's top-level `error` fallback.
#[derive(Debug, Deserialize)]
struct ToolCallResponse {
    #[serde(
        default = "null_projection",
        with = "lingxi_core::types::utf16_json::raw_json_serde"
    )]
    content: Utf16JsonProjection,
    #[serde(rename = "isError", default)]
    is_error: bool,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        serialize_with = "lingxi_core::types::utf16_json::raw_json_serde::serialize_option",
        deserialize_with = "lingxi_core::types::utf16_json::raw_json_serde::deserialize_option"
    )]
    error: Option<Utf16JsonProjection>,
    #[serde(
        rename = "_meta",
        default,
        skip_serializing_if = "Option::is_none",
        serialize_with = "lingxi_core::types::utf16_json::raw_json_serde::serialize_option",
        deserialize_with = "lingxi_core::types::utf16_json::raw_json_serde::deserialize_option"
    )]
    meta: Option<Utf16JsonProjection>,
    #[serde(
        rename = "structuredContent",
        default,
        skip_serializing_if = "Option::is_none",
        serialize_with = "lingxi_core::types::utf16_json::raw_json_serde::serialize_option",
        deserialize_with = "lingxi_core::types::utf16_json::raw_json_serde::deserialize_option"
    )]
    structured_content: Option<Utf16JsonProjection>,
}

fn decode_tool_call_response(source: &str) -> Result<McpToolResultDto, McpClientError> {
    let response = serde_json::from_str::<ToolCallResponse>(source)
        .map_err(|error| McpClientError::Deserialize(error.to_string().into()))?;
    Ok(McpToolResultDto {
        content: response.content,
        is_error: response.is_error,
        error: response.error,
        meta: response.meta,
        structured_content: response.structured_content,
    })
}

/// Errors emitted by [`McpClient`] operations.
#[derive(Debug, Error)]
pub enum McpClientError {
    /// Tool call exceeded the configured timeout. Message format is wire-
    /// locked: `MCP server "<server>" tool "<tool>" timed out after <secs>s`.
    #[error("MCP server \"{server}\" tool \"{tool}\" timed out after {secs}s")]
    Timeout {
        /// Logical MCP server name from [`McpClient::new`].
        server: String,
        /// Tool name from the failing `tools/call` invocation.
        tool: String,
        /// Configured timeout (seconds).
        secs: u64,
    },
    /// Tool call produced no response and no `notifications/progress` for the
    /// resolved idle window ([`mcp_tool_idle_timeout_for`], `GLd`), so the
    /// silence watchdog aborted it. Message format is wire-locked to
    /// claude-code's idle-timeout `Bn(...)` string ("MCP tool idle timeout").
    #[error(
        "MCP server \"{server}\" tool \"{tool}\" sent no response or progress for {secs}s; \
aborting. If this server is configured in your MCP settings, set a per-server \"timeout\" \
(ms) to allow longer silent runs for just this server; otherwise set \
CLAUDE_CODE_MCP_TOOL_IDLE_TIMEOUT (ms) globally (0 disables)."
    )]
    IdleTimeout {
        /// Logical MCP server name from [`McpClient::new`].
        server: String,
        /// Tool name from the stalled `tools/call` invocation.
        tool: String,
        /// Elapsed idle seconds at abort (`floor(idle_ms / 1000)`).
        secs: u64,
    },
    /// Underlying JSON-RPC transport returned an error response or framing
    /// failure; the inner string is the stringified `JsonRpcError`.
    #[error("JSON-RPC error: {}", .0.string_at("").unwrap_or_default())]
    Rpc(JsonProjection),
    /// Native model-facing transport failure, already rendered with its
    /// server/tool context. The exact UTF-16 text is retained for tool hooks.
    #[error("{}", .0.string_at("").unwrap_or_default())]
    ProtocolMessage(JsonProjection),
    /// HTTP status metadata retained by streamable HTTP/SSE transports.
    #[error("HTTP {status}{detail}", detail = www_authenticate.as_ref().map(|value| format!(": {value}")).unwrap_or_default())]
    HttpResponse {
        /// HTTP response status.
        status: u16,
        /// `WWW-Authenticate` response header.
        www_authenticate: Option<String>,
        /// Original transport error text. Retained for the MCP SDK's narrow
        /// HTTP-400 stale-session phrases; never emitted as telemetry.
        message: JsonProjection,
    },
    /// Native modern SDK or locally registered handler failure.
    #[error(transparent)]
    Result(#[from] McpResultError),
    /// Server returned a syntactically valid response that did not match
    /// the expected DTO shape.
    #[error("malformed response: {}", .0.string_at("").unwrap_or_default())]
    Deserialize(JsonProjection),
    /// Server returned structured tool output that failed its advertised
    /// output schema. The validator detail stays in the source projection so
    /// tool-result hooks and error adapters do not have to stringify it.
    #[error("MCP output for {full_name} does not match its schema ({keywords:?})")]
    OutputSchemaInvalid {
        full_name: String,
        detail: Utf16JsonProjection,
        keywords: Vec<String>,
    },
    /// The advertised output schema is invalid. Keep its validator detail as
    /// a source projection rather than formatting it into a lossy string.
    #[error("MCP output schema for {full_name} is invalid")]
    OutputSchemaCompileInvalid {
        full_name: String,
        detail: Utf16JsonProjection,
    },
    /// `initialize` handshake failed.
    #[error("initialize failed: {}", .0.string_at("").unwrap_or_default())]
    Initialize(JsonProjection),
}

impl McpClientError {
    /// The original peer error when a detailed request preserved its result.
    /// Never infer the code from diagnostic text supplied by a server.
    #[must_use]
    pub fn remote_rpc_error(&self) -> Option<&jsonrpc::ResponseError> {
        match self {
            Self::Result(McpResultError::Connection(jsonrpc::ConnectionError::Router(
                jsonrpc::RouterError::Remote(error),
            ))) => Some(error),
            _ => None,
        }
    }

    /// Return model-facing error text as a source projection. Remote JSON-RPC
    /// and schema diagnostics retain their original UTF-16 data; only errors
    /// created from Rust diagnostics are projected from valid UTF-8 text.
    #[must_use]
    pub fn source_diagnostic(&self) -> Option<JsonProjection> {
        match self {
            Self::Rpc(message) => Some(prepend_source_text("JSON-RPC error: ", message)),
            Self::ProtocolMessage(message) => Some(message.clone()),
            Self::HttpResponse { message, .. } => Some(message.clone()),
            Self::Result(error) => Some(result_error_diagnostic(error)),
            Self::Deserialize(message) => {
                Some(prepend_source_text("malformed response: ", message))
            }
            Self::OutputSchemaInvalid { detail, .. }
            | Self::OutputSchemaCompileInvalid { detail, .. } => Some(detail.clone()),
            Self::Initialize(message) => Some(prepend_source_text("initialize failed: ", message)),
            Self::Timeout { .. } | Self::IdleTimeout { .. } => Some(self.to_string().into()),
        }
    }

    /// Whether this error permits one credential refresh and retry.
    #[must_use]
    pub fn is_auth_response(&self) -> bool {
        matches!(
            self,
            Self::HttpResponse {
                status: 401 | 403,
                ..
            }
        )
    }

    /// A broad hint only. Never use this predicate to replay a failed tool.
    pub(crate) fn is_http_session_hint(&self) -> bool {
        matches!(self, Self::HttpResponse {status: 400, message, ..}
            if source_contains_ascii(message, "session"))
    }

    /// Whether this error matches the narrow HTTP MCP session-expired retry
    /// shape: a session-scoped endpoint returning 404, or a future-compatible
    /// remote `Connection closed` error after the transport tears itself down.
    #[must_use]
    pub fn is_session_expired(&self) -> bool {
        matches!(
            self,
            Self::HttpResponse {
                status: 404,
                message,
                ..
            } if !source_contains_ascii(message, "Failed to open SSE stream")
        ) || matches!(
            self,
            Self::HttpResponse {
                status: 400,
                message,
                ..
            } if has_stale_session_phrase(message)
        ) || matches!(
            self,
            Self::Rpc(message)
                if (source_contains_ascii(message, "code=-32000")
                    && source_contains_ascii(message, "Connection closed"))
                    || ((source_contains_ascii(message, "code=400")
                        || source_contains_ascii(message, "HTTP 400"))
                        && has_stale_session_phrase(message))
        )
    }

    /// Low-cardinality code for the session-expired retry telemetry path.
    #[must_use]
    pub fn session_expired_error_code(&self) -> Option<&'static str> {
        if matches!(self, Self::HttpResponse { status: 404, .. }) {
            return Some("404");
        }
        if matches!(self, Self::HttpResponse { status: 400, .. }) {
            return Some("400");
        }
        None
    }
}

fn source_contains_ascii(source: &JsonProjection, needle: &str) -> bool {
    let Some(units) = source.string_units("") else {
        return false;
    };
    let needle = needle.encode_utf16().collect::<Vec<_>>();
    let fold = |unit: u16| {
        if (u16::from(b'A')..=u16::from(b'Z')).contains(&unit) {
            unit + u16::from(b'a' - b'A')
        } else {
            unit
        }
    };
    units.windows(needle.len()).any(|window| {
        window
            .iter()
            .zip(&needle)
            .all(|(actual, expected)| fold(*actual) == fold(*expected))
    })
}

fn has_stale_session_phrase(message: &JsonProjection) -> bool {
    source_contains_ascii(message, "server not initialized")
        || source_contains_ascii(message, "no valid session id")
        || source_contains_ascii(message, "mcp-session-id header is required")
}

fn mcp_client_error_from_result(error: McpResultError) -> McpClientError {
    match error {
        McpResultError::Connection(rpc) => mcp_client_error_from_rpc(&rpc),
        error => McpClientError::Result(error),
    }
}

fn native_transport_tool_error(
    error: &jsonrpc::ConnectionError,
    server: &JsonProjection,
    tool: &JsonProjection,
) -> Option<McpClientError> {
    let jsonrpc::ConnectionError::Router(jsonrpc::RouterError::Remote(remote)) = error else {
        return None;
    };
    if remote.code != -32_001 {
        return None;
    }
    let data = Utf16JsonProjection::parse(remote.data.as_ref()?.as_json()).ok()?;
    let detail = data.subprojection("/diagnostic").ok()?;
    detail.string_units("")?;
    if data.string_at("/nativeFailure") == Some("transport") {
        return Some(
            match data.number_at("/httpStatus").filter(|status| {
                status.fract() == 0.0 && *status >= 0.0 && *status <= u16::MAX as f64
            }) {
                Some(status) => McpClientError::HttpResponse {
                    status: status as u16,
                    www_authenticate: data
                        .string_at("/wwwAuthenticate")
                        .filter(|value| !value.is_empty())
                        .map(str::to_owned),
                    message: detail,
                },
                None => McpClientError::ProtocolMessage(detail),
            },
        );
    }
    let message = match data.string_at("/nativeFailure")? {
        "body-overflow" => concat_source_strings(&[
            &source_string("The response from MCP server \""), server,
            &source_string("\" for tool \""), tool,
            &source_string("\" was larger than 16MB, so it was not read. The tool may have run: check whether it did before running it again, and when you run it again, ask for less data."),
        ]),
        "syntax" => concat_source_strings(&[
            &source_string("The connection to MCP server \""), server,
            &source_string("\" was closed because a message from the server was too large or could not be parsed, so the result of tool \""), tool,
            &source_string("\" was not read. The tool may have run: check whether it did before running it again."),
        ]),
        "schema" => concat_source_strings(&[
            &source_string("MCP server \""), server,
            &source_string("\" returned a malformed result that failed schema validation: "),
            &detail,
        ]),
        _ => return None,
    };
    Some(McpClientError::ProtocolMessage(message))
}

#[cfg(test)]
#[path = "client/native_transport_error_tests.rs"]
mod native_transport_error_tests;

fn mcp_client_error_from_rpc(error: &jsonrpc::ConnectionError) -> McpClientError {
    if let jsonrpc::ConnectionError::Router(jsonrpc::RouterError::Remote(remote)) = error {
        if let Some(data) = remote
            .data
            .as_ref()
            .and_then(|data| Utf16JsonProjection::parse(data.as_json()).ok())
        {
            if let Some(status) = data
                .number_at("/httpStatus")
                .filter(|status| {
                    status.fract() == 0.0 && *status >= 0.0 && *status <= u16::MAX as f64
                })
                .map(|status| status as u16)
            {
                let www_authenticate = data
                    .string_at("/wwwAuthenticate")
                    .filter(|value| !value.is_empty())
                    .map(str::to_string);
                let body = data.subprojection("/body").ok().filter(|value| {
                    value
                        .string_units("")
                        .is_some_and(|units| !units.is_empty())
                });
                let remote_message = source_string_units(remote.message.code_units().to_vec());
                let message = body.map_or_else(
                    || remote_message.clone(),
                    |body| {
                        let separator = source_string("; ");
                        concat_source_strings(&[&remote_message, &separator, &body])
                    },
                );
                return McpClientError::HttpResponse {
                    status,
                    www_authenticate,
                    message,
                };
            }
        }
    }

    let message = connection_error_diagnostic(error);
    let display = message.string_at("").unwrap_or_default();
    let Some(marker) = display.find("MCP_HTTP_STATUS=") else {
        return McpClientError::Rpc(message.into());
    };
    let metadata = &display[marker + "MCP_HTTP_STATUS=".len()..];
    let Some((status, rest)) = metadata.split_once(';') else {
        return McpClientError::Rpc(message.into());
    };
    let Ok(status) = status.parse::<u16>() else {
        return McpClientError::Rpc(message.into());
    };
    let www_authenticate = rest
        .strip_prefix("WWW_AUTHENTICATE=")
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string);
    McpClientError::HttpResponse {
        status,
        www_authenticate,
        message,
    }
}

/// `isEnvTruthy` (`envUtils.ts:32-37`): unset/empty ⇒ false; else `true` unless
/// the value is `"0"`, `"false"`, `"no"`, or `"off"` (case-insensitive, trimmed).
/// Reads the env var `name` from the process environment.
fn is_env_truthy(name: &str) -> bool {
    match std::env::var(name) {
        Err(_) => false,
        Ok(v) => {
            let v = v.trim().to_ascii_lowercase();
            !v.is_empty() && !matches!(v.as_str(), "0" | "false" | "no" | "off")
        }
    }
}

#[cfg(test)]
mod constructor_tests {
    use super::*;
    use bytes::Bytes;
    use futures_util::StreamExt;
    use jsonrpc::{Connection, Mode};
    use tokio::sync::mpsc;

    /// Build a `Connection` over a fresh pair of `mpsc<Bytes>` channels and
    /// hand back both peer-side ends so the test can drive the dispatcher
    /// without standing up a full mock server.
    #[allow(clippy::type_complexity)]
    fn paired_connection() -> (Arc<Connection>, mpsc::Sender<Bytes>, mpsc::Receiver<Bytes>) {
        let (peer_to_us_tx, peer_to_us_rx) = mpsc::channel::<Bytes>(8);
        let (us_to_peer_tx, us_to_peer_rx) = mpsc::channel::<Bytes>(8);
        let conn = Arc::new(Connection::new_streams(
            peer_to_us_rx,
            us_to_peer_tx,
            Mode::Lines,
        ));
        (conn, peer_to_us_tx, us_to_peer_rx)
    }

    include!("client/exact_name_tests.rs");
    include!("client/output_schema_cache_tests.rs");
    include!("client/output_schema_dispatch_tests.rs");

    #[tokio::test(start_paused = true)]
    async fn initial_catalog_retries_from_page_one_and_cancels_only_an_abandoned_stream() {
        let (connection, send, mut recv) = paired_connection();
        let task = tokio::spawn(list_transport_catalog(
            connection.clone(),
            None,
            lingxi_core::host::McpElicitationMode::FormAndUrl,
            "tools/list",
            |source| {
                let page: ToolsListResponse = serde_json::from_str(source)?;
                Ok(page.tools)
            },
        ));
        let mut abandoned = None;
        for (index, cursor) in [None, Some("next"), None, Some("fresh")]
            .into_iter()
            .enumerate()
        {
            let raw = recv.recv().await.unwrap();
            let req: serde_json::Value = serde_json::from_slice(&raw).unwrap();
            assert_eq!(req["method"], "tools/list");
            assert_eq!(req["params"]["cursor"].as_str(), cursor);
            let id = &req["id"];
            let mut reply = serde_json::json!({"jsonrpc":"2.0", "id":id});
            match index {
                0 => {
                    reply["result"] = serde_json::json!({"tools":[{"name":"old","inputSchema":{"type":"object"}}],"nextCursor":"next"})
                }
                1 => {
                    abandoned = Some(id.clone());
                    reply["error"] = serde_json::json!({"code":-32001,"message":"closed",
                        "data":{"nativeFailure":"incomplete-list-stream"}});
                }
                2 => {
                    reply["result"] = serde_json::json!({"tools":[{"name":"new","inputSchema":{"type":"object"}}],"nextCursor":"fresh"})
                }
                _ => {
                    reply["result"] = serde_json::json!({"tools":[{"name":"last","inputSchema":{"type":"object"}}]})
                }
            }
            send.send(Bytes::from(format!("{reply}\n"))).await.unwrap();
        }
        let tools = task.await.unwrap().unwrap();
        assert_eq!(
            tools.iter().map(|t| t.name.as_str()).collect::<Vec<_>>(),
            ["new", "last"]
        );
        let raw = recv.recv().await.unwrap();
        let cancel: serde_json::Value = serde_json::from_slice(&raw).unwrap();
        assert_eq!(cancel["method"], "notifications/cancelled");
        assert_eq!(cancel["params"]["requestId"], abandoned.unwrap());
        assert_eq!(
            cancel["params"]["reason"],
            "AbortError: The operation was aborted."
        );
        assert!(recv.try_recv().is_err());
    }

    #[tokio::test(start_paused = true)]
    async fn initial_catalog_rejects_non_lists_and_does_not_retry_client_errors() {
        let (connection, send, mut recv) = paired_connection();
        let read = |method| {
            list_transport_catalog::<String>(
                connection.clone(),
                None,
                lingxi_core::host::McpElicitationMode::FormAndUrl,
                method,
                |_| Ok(Vec::new()),
            )
        };
        assert!(read("tools/call").await.is_err());
        let task = tokio::spawn(read("tools/list"));
        let raw = recv.recv().await.unwrap();
        let req: serde_json::Value = serde_json::from_slice(&raw).unwrap();
        assert_eq!(req["method"], "tools/list");
        let reply = serde_json::json!({"jsonrpc":"2.0","id":req["id"],"error":{
            "code":-32001, "message":"client error",
            "data":{"nativeFailure":"transport","httpStatus":403}
        }});
        send.send(Bytes::from(format!("{reply}\n"))).await.unwrap();
        assert!(task.await.unwrap().is_err());
        assert!(recv.try_recv().is_err());
    }

    #[tokio::test]
    async fn native_322_sdk_and_direct_control_cancellation_uses_owned_id_and_reason() {
        for direct in [false, true] {
            let (connection, _peer_tx, mut peer_rx) = paired_connection();
            let client = if direct {
                McpClient::new("fixture", PathBuf::from("/tmp"), connection).await
            } else {
                McpClient::new_sdk_hosted("fixture", PathBuf::from("/tmp"), connection).await
            };
            let reason = Arc::new(std::sync::Mutex::new(source_string(
                "AbortError: remote-cancel",
            )));
            let task_reason = reason.clone();
            let task = tokio::spawn(async move {
                if direct {
                    client
                        .call_control_tool_with_wire_name(
                            "mcp__fixture__hold",
                            source_string("hold"),
                            source_object(),
                            task_reason,
                            None,
                        )
                        .await
                } else {
                    client
                        .call_tool("mcp__fixture__hold", source_object())
                        .await
                }
            });
            let request: serde_json::Value =
                serde_json::from_slice(&peer_rx.recv().await.unwrap()).unwrap();
            if direct {
                assert_eq!(
                    request["params"]["_meta"],
                    serde_json::json!({"progressToken":request["id"]})
                );
                *reason.lock().unwrap() = source_string("Error: staged mcp_call timed out");
            }
            task.abort();
            let _ = task.await;
            let cancellation: serde_json::Value = serde_json::from_slice(
                &tokio::time::timeout(std::time::Duration::from_secs(1), peer_rx.recv())
                    .await
                    .unwrap()
                    .unwrap(),
            )
            .unwrap();
            assert_eq!(
                cancellation,
                serde_json::json!({"jsonrpc":"2.0","method":"notifications/cancelled","params":{"requestId":request["id"],"reason":if direct {"Error: staged mcp_call timed out"} else {"AbortError: remote-cancel"}}})
            );
        }
    }

    #[tokio::test]
    async fn direct_control_success_disarms_cancellation_and_keeps_numeric_progress() {
        let (connection, peer_tx, mut peer_rx) = paired_connection();
        let client = McpClient::new("fixture", PathBuf::from("/tmp"), connection).await;
        let task = tokio::spawn(async move {
            client
                .call_control_tool_with_wire_name(
                    "mcp__fixture__hold",
                    source_string("hold"),
                    source_object(),
                    Arc::new(std::sync::Mutex::new(source_string(
                        "AbortError: remote-cancel",
                    ))),
                    None,
                )
                .await
        });
        let raw = peer_rx.recv().await.unwrap();
        let request: serde_json::Value = serde_json::from_slice(&raw).unwrap();
        assert_eq!(
            request["params"],
            serde_json::json!({"name":"hold","arguments":{},"_meta":{"progressToken":request["id"]}})
        );
        assert!(std::str::from_utf8(&raw)
            .unwrap()
            .contains(r#""params":{"name":"hold","arguments":{},"_meta":{"progressToken":"#));
        peer_tx
            .send(Bytes::from(format!(
                "{}\n",
                serde_json::json!({"jsonrpc":"2.0","id":request["id"],"result":{"content":[]}})
            )))
            .await
            .unwrap();
        task.await.unwrap().unwrap();
        assert!(matches!(
            tokio::time::timeout(std::time::Duration::from_millis(30), peer_rx.recv()).await,
            Err(_) | Ok(None)
        ));
    }

    #[test]
    fn stale_session_classifier_uses_http_400_body_and_omits_connection_code() {
        let error = jsonrpc::ConnectionError::Router(jsonrpc::RouterError::Remote(
            jsonrpc::messages::ResponseError {
                code: -32_001,
                message: "MCP_HTTP_STATUS=400;WWW_AUTHENTICATE=".to_string().into(),
                data: Some(
                    jsonrpc::JsonPayload::from_serializable(&serde_json::json!({
                        "httpStatus": 400,
                        "wwwAuthenticate": null,
                        "body": "Server not initialized"
                    }))
                    .unwrap(),
                ),
            },
        ));
        let classified = mcp_client_error_from_rpc(&error);
        assert!(classified.is_session_expired());
        assert_eq!(classified.session_expired_error_code(), Some("400"));

        let connection_closed = McpClientError::Rpc(
            "remote error: code=-32000, message=Connection closed"
                .to_string()
                .into(),
        );
        assert!(connection_closed.is_session_expired());
        assert_eq!(connection_closed.session_expired_error_code(), None);
    }

    #[test]
    fn failed_sse_open_is_not_a_stale_http_session() {
        let error = McpClientError::HttpResponse {
            status: 404,
            www_authenticate: None,
            message: "Failed to open SSE stream".to_string().into(),
        };
        assert!(!error.is_session_expired());
    }

    #[tokio::test]
    async fn constructor_compiles_and_stores_server_name() {
        let (conn, _peer_tx, _peer_rx) = paired_connection();
        let client =
            McpClient::new("filesystem", std::path::PathBuf::from("/tmp/work"), conn).await;
        assert_eq!(client.server_name(), "filesystem");
    }

    #[tokio::test]
    async fn notification_subscription_forwards_server_push_and_can_be_dropped() {
        let (conn, peer_tx, _peer_rx) = paired_connection();
        let client =
            McpClient::new("filesystem", std::path::PathBuf::from("/tmp/work"), conn).await;
        let mut notifications = client.subscribe_notifications();

        let mut frame = serde_json::to_vec(&serde_json::json!({
            "jsonrpc": "2.0",
            "method": "notifications/resources/list_changed",
            "params": {}
        }))
        .unwrap();
        frame.push(b'\n');
        peer_tx.send(Bytes::from(frame)).await.unwrap();

        let notification =
            tokio::time::timeout(std::time::Duration::from_secs(2), notifications.next())
                .await
                .expect("notification subscription must receive a server push")
                .expect("the live connection must remain open");
        assert_eq!(
            notification.method.string_at(""),
            Some("notifications/resources/list_changed")
        );
        assert_eq!(notification.params, source_object());

        // Dropping the stream releases only this receiver; the client remains
        // usable and other subscribers are not affected.
        drop(notifications);
    }

    #[tokio::test]
    async fn constructor_registers_roots_and_elicitation_handlers() {
        // We cannot peek inside the dispatcher map from outside the crate,
        // but we CAN exercise the registration path end-to-end: send a
        // `roots/list` request over the peer side and observe the response.
        let (conn, peer_tx, mut peer_rx) = paired_connection();
        let _client = McpClient::new(
            "filesystem",
            std::path::PathBuf::from("/Users/example/project"),
            conn,
        )
        .await;

        // Inject a `roots/list` request from the peer side.
        let req = b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"roots/list\"}\n";
        peer_tx
            .send(Bytes::from_static(req))
            .await
            .expect("send into broker");

        // Expect a response on the outbound channel.
        let frame = tokio::time::timeout(std::time::Duration::from_secs(2), peer_rx.recv())
            .await
            .expect("response within timeout")
            .expect("frame was sent");
        let text = std::str::from_utf8(&frame).expect("utf-8 frame");
        assert!(
            text.contains(r#""uri":"file:///Users/example/project""#),
            "roots/list handler not registered or response shape wrong: {text}",
        );

        // Inject an `elicitation/create` request as well.
        let req2 = b"{\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"elicitation/create\"}\n";
        peer_tx
            .send(Bytes::from_static(req2))
            .await
            .expect("send second request");
        let frame2 = tokio::time::timeout(std::time::Duration::from_secs(2), peer_rx.recv())
            .await
            .expect("response within timeout")
            .expect("frame was sent");
        let text2 = std::str::from_utf8(&frame2).expect("utf-8 frame");
        assert!(
            text2.contains(r#""action":"cancel""#),
            "elicitation/create handler not registered: {text2}",
        );
    }

    #[tokio::test]
    async fn modern_catalog_requests_use_required_meta_and_result_type() {
        let (conn, peer_tx, mut peer_rx) = paired_connection();
        let client = McpClient::new("srv", std::path::PathBuf::from("/tmp/work"), conn)
            .await
            .with_negotiated_protocol(McpNegotiatedProtocol {
                era: McpProtocolEra::Modern,
                version: "2026-07-28".into(),
            });
        let handle = tokio::spawn(async move { client.list_tools().await });
        let frame = tokio::time::timeout(std::time::Duration::from_secs(2), peer_rx.recv())
            .await
            .expect("tools/list request")
            .expect("request frame");
        let request: serde_json::Value = serde_json::from_slice(&frame).expect("request json");
        assert_eq!(request["method"], "tools/list");
        assert_eq!(request["params"]["_meta"].as_object().unwrap().len(), 3);
        let response = serde_json::json!({
            "jsonrpc": "2.0",
            "id": request["id"].clone(),
            "result": {
                "resultType": "complete",
                "ttlMs": 0,
                "cacheScope": "private",
                "tools": [
                    null,
                    {"name":"missing"},
                    {"name":"invalid","inputSchema":{"type":"object"},"_meta":true},
                    {"name":"ok","title":null,"description":null,"icons":null,"_meta":null,
                     "outputSchema":null,"annotations":{"readOnlyHint":null},
                     "inputSchema":{"title":"ordered","properties":{"x":{"default":null}},"type":"object","required":null}},
                    {"name":"bad","inputSchema":{"type":"object"},"icons":"not an array"}
                ]
            }
        });
        let mut bytes = serde_json::to_vec(&response).expect("response json");
        bytes.push(b'\n');
        peer_tx
            .send(Bytes::from(bytes))
            .await
            .expect("send response");
        let tools = handle
            .await
            .expect("list_tools join")
            .expect("modern list_tools");
        assert_eq!(tools.len(), 1);
        assert_eq!(tools[0].tool_name, "ok");
        assert!(tools[0].meta.is_none());
        assert!(tools[0].output_schema.is_none());
        assert_eq!(
            tools[0].input_schema.to_json_string().unwrap(),
            r#"{"type":"object","title":"ordered","properties":{"x":{"default":null}}}"#
        );
    }

    #[test]
    fn catalog_keeps_valid_siblings_of_icons_with_unpaired_utf16() {
        for era in [McpProtocolEra::Legacy, McpProtocolEra::Modern] {
            let mut raw = Utf16JsonProjection::parse(r#"{"tools":[
                {"name":"bad-type","inputSchema":{"type":"object"},"icons":[{"src":"x","mimeType":"\ud800"}]},
                {"name":"bad-size","inputSchema":{"type":"object"},"icons":[{"src":"x","sizes":["\udfff"]}]},
                {"name":"ok","inputSchema":{"type":"object"},"icons":[{"src":"\udfff","sizes":["32x32"]}]}
            ]}"#).unwrap();
            lingxi_core::host::mcp_result::normalize_catalog_tools(&mut raw, era);
            let (tools, _) = decode_tools_list_page(&raw).unwrap();
            assert_eq!(tools.len(), 1);
            assert_eq!(tools[0].name.to_string(), "ok");
            assert_eq!(tools[0].icons[0].src.string_units(""), Some(vec![0xdfff]));
        }
    }

    #[tokio::test]
    async fn with_roots_advertises_additional_dirs_on_roots_list() {
        // A client built with additional roots answers `roots/list` with cwd
        // first, then each additional dir (parity 2.1.207 r1d()).
        let (conn, peer_tx, mut peer_rx) = paired_connection();
        let _client = McpClient::with_roots(
            "filesystem",
            std::path::PathBuf::from("/proj"),
            crate::new_shared_roots(vec![std::path::PathBuf::from("/tmp/extra")]),
            conn,
            None,
        )
        .await;

        let req = b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"roots/list\"}\n";
        peer_tx
            .send(Bytes::from_static(req))
            .await
            .expect("send into broker");
        let frame = tokio::time::timeout(std::time::Duration::from_secs(2), peer_rx.recv())
            .await
            .expect("response within timeout")
            .expect("frame was sent");
        let text = std::str::from_utf8(&frame).expect("utf-8 frame");
        assert!(
            text.contains(r#""roots":[{"uri":"file:///proj"},{"uri":"file:///tmp/extra"}]"#),
            "roots/list must advertise cwd + additional dir: {text}",
        );
    }

    #[tokio::test]
    async fn roots_list_reflects_a_runtime_add_without_reconnect() {
        // Parity 2.1.207 P1-08: a directory pushed into the SHARED roots cell
        // AFTER the client is built (a runtime `/add-dir`) shows up on the very
        // next `roots/list` the server issues — the handler reads the cell live,
        // so no reconnect / rebuild is needed.
        let (conn, peer_tx, mut peer_rx) = paired_connection();
        let roots = crate::new_shared_roots(Vec::new());
        let _client = McpClient::with_roots(
            "filesystem",
            std::path::PathBuf::from("/proj"),
            roots.clone(),
            conn,
            None,
        )
        .await;

        let issue = |peer_tx: tokio::sync::mpsc::Sender<Bytes>| async move {
            let req = b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"roots/list\"}\n";
            peer_tx
                .send(Bytes::from_static(req))
                .await
                .expect("send into broker");
        };

        // First roots/list: cwd-only.
        issue(peer_tx.clone()).await;
        let frame = tokio::time::timeout(std::time::Duration::from_secs(2), peer_rx.recv())
            .await
            .expect("response within timeout")
            .expect("frame was sent");
        let text = std::str::from_utf8(&frame).expect("utf-8 frame");
        assert!(
            text.contains(r#""roots":[{"uri":"file:///proj"}]"#),
            "initial roots/list is cwd-only: {text}",
        );

        // Runtime add.
        roots
            .write()
            .unwrap()
            .push(std::path::PathBuf::from("/extra"));

        // Second roots/list now includes the live-added dir.
        issue(peer_tx.clone()).await;
        let frame2 = tokio::time::timeout(std::time::Duration::from_secs(2), peer_rx.recv())
            .await
            .expect("response within timeout")
            .expect("frame was sent");
        let text2 = std::str::from_utf8(&frame2).expect("utf-8 frame");
        assert!(
            text2.contains(r#""roots":[{"uri":"file:///proj"},{"uri":"file:///extra"}]"#),
            "roots/list must reflect the runtime add without reconnect: {text2}",
        );
    }

    #[tokio::test]
    async fn send_roots_list_changed_emits_notification_frame() {
        // The client can notify the server its roots changed — the wire frame
        // is a JSON-RPC notification (no id) for `notifications/roots/list_changed`.
        let (conn, _peer_tx, mut peer_rx) = paired_connection();
        let client = McpClient::new("filesystem", std::path::PathBuf::from("/proj"), conn).await;
        client.send_roots_list_changed();

        let frame = tokio::time::timeout(std::time::Duration::from_secs(2), peer_rx.recv())
            .await
            .expect("notification within timeout")
            .expect("frame was sent");
        let text = std::str::from_utf8(&frame).expect("utf-8 frame");
        assert!(
            text.contains(r#""method":"notifications/roots/list_changed""#),
            "must emit the roots/list_changed notification: {text}",
        );
        assert!(
            !text.contains(r#""id""#),
            "a notification carries no id: {text}",
        );
    }

    #[test]
    fn call_tool_passes_through_meta_and_structured_content() {
        // Drive the parse directly through the wire DTO: this is the unit that
        // owns `_meta` / `structuredContent` decoding. (A full transport
        // loopback is exercised by the constructor tests above; here we assert
        // the byte-faithful passthrough deterministically.)
        let body = r#"{"content":[{"type":"text","text":"\ud800"}],"isError":false,"error":"\udfff","_meta":{"anthropic/trace":"abc","nested":{"k":[1,2,3]}},"structuredContent":{"rows":[{"id":7}],"total":1}}"#;
        let resp = super::decode_tool_call_response(body).expect("decode tools/call body");
        let dto = super::McpToolResultDto {
            content: resp.content,
            is_error: resp.is_error,
            error: resp.error,
            meta: resp.meta,
            structured_content: resp.structured_content,
        };

        assert!(!dto.is_error);
        assert_eq!(
            dto.error.as_ref().and_then(|error| error.string_units("")),
            Some(vec![0xdfff]),
            "top-level server error source is forwarded exactly"
        );
        assert_eq!(
            dto.content.string_units("/0/text").as_deref(),
            Some([0xd800].as_slice()),
            "content text must retain its exact JavaScript code unit",
        );
        assert_eq!(
            dto.meta
                .as_ref()
                .expect("meta present")
                .string_at("/anthropic~1trace"),
            Some("abc"),
        );
        assert_eq!(
            dto.structured_content
                .as_ref()
                .expect("structured present")
                .number_at("/rows/0/id"),
            Some(7.0),
        );
    }

    #[test]
    fn call_tool_absent_members_yield_none_and_explicit_null_stays_present() {
        // Absent optional result members decode to None, while explicit null
        // remains a present source projection for Native's String fallback.
        let resp = super::decode_tool_call_response(
            r#"{"content":[{"type":"text","text":"ok"}],"isError":false}"#,
        )
        .expect("decode tools/call body");
        assert!(resp.error.is_none(), "absent error must be None");
        assert!(resp.meta.is_none(), "absent _meta must be None");
        assert!(
            resp.structured_content.is_none(),
            "absent structuredContent must be None",
        );

        // Wholly empty body (server returned `{}`) is still safe.
        let empty = super::decode_tool_call_response("{}").expect("decode empty body");
        assert!(empty.error.is_none());
        assert!(empty.meta.is_none());
        assert!(empty.structured_content.is_none());
        assert!(!empty.is_error);

        let explicit_null =
            super::decode_tool_call_response(r#"{"content":[],"isError":true,"error":null}"#)
                .expect("decode explicit null error");
        assert_eq!(
            explicit_null
                .error
                .as_ref()
                .and_then(|error| error.at_pointer(""))
                .map(|value| value.is_null()),
            Some(true)
        );
    }

    // -- MCP.3: request `_meta` carries `claudecode/toolUseId` ---------------

    #[tokio::test]
    async fn tools_call_request_carries_claudecode_tooluseid_meta() {
        let (conn, peer_tx, mut peer_rx) = paired_connection();
        let client =
            McpClient::new("filesystem", std::path::PathBuf::from("/tmp/work"), conn).await;

        // The call blocks until the peer responds — drive it on a task.
        let handle = tokio::spawn(async move {
            client
                .call_tool_with_progress(
                    "mcp__filesystem__read_file",
                    Utf16JsonProjection::from_serde_value(&serde_json::json!({ "path": "/x" }))
                        .unwrap(),
                    Some("tu-123"),
                    None,
                )
                .await
        });

        // Inspect the outbound `tools/call` request.
        let frame = tokio::time::timeout(std::time::Duration::from_secs(2), peer_rx.recv())
            .await
            .expect("request within timeout")
            .expect("frame sent");
        let req: serde_json::Value = serde_json::from_slice(&frame).expect("json request");
        assert_eq!(req["method"], "tools/call");
        assert_eq!(req["params"]["name"], "read_file");
        // Byte-exact key (claude-code `client.ts:1842`).
        assert_eq!(
            req["params"]["_meta"]["claudecode/toolUseId"], "tu-123",
            "request _meta must carry the byte-exact claudecode/toolUseId key: {req}",
        );
        // No progress callback was wired → no progressToken minted.
        assert!(
            req["params"]["_meta"].get("progressToken").is_none(),
            "progressToken must be absent when no on_progress is supplied: {req}",
        );

        // Respond so the awaiting call resolves.
        let id = req["id"].clone();
        let resp = serde_json::json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": { "content": [{ "type": "text", "text": "ok" }], "isError": false },
        });
        let mut bytes = serde_json::to_vec(&resp).expect("encode response");
        bytes.push(b'\n');
        peer_tx
            .send(Bytes::from(bytes))
            .await
            .expect("send response");

        let dto = handle.await.expect("join").expect("call ok");
        assert!(!dto.is_error);
    }

    #[tokio::test]
    async fn tools_call_request_omits_meta_when_no_tool_use_id() {
        // The plain `call_tool` path threads no toolUseId → the request must
        // carry no `_meta` block at all (no empty-object placeholder).
        let (conn, peer_tx, mut peer_rx) = paired_connection();
        let client =
            McpClient::new("filesystem", std::path::PathBuf::from("/tmp/work"), conn).await;

        let handle = tokio::spawn(async move {
            client
                .call_tool("mcp__filesystem__read_file", source_object())
                .await
        });

        let frame = tokio::time::timeout(std::time::Duration::from_secs(2), peer_rx.recv())
            .await
            .expect("request within timeout")
            .expect("frame sent");
        let req: serde_json::Value = serde_json::from_slice(&frame).expect("json request");
        assert_eq!(req["params"]["name"], "read_file");
        assert!(
            req["params"].get("_meta").is_none(),
            "_meta must be omitted when no toolUseId is threaded: {req}",
        );

        let id = req["id"].clone();
        let resp = serde_json::json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": { "content": [], "isError": false },
        });
        let mut bytes = serde_json::to_vec(&resp).expect("encode response");
        bytes.push(b'\n');
        peer_tx
            .send(Bytes::from(bytes))
            .await
            .expect("send response");
        let _ = handle.await.expect("join").expect("call ok");
    }

    // -- MCP.4: `notifications/progress` is forwarded to the callback --------

    #[tokio::test]
    async fn sdk_hosted_constructor_does_not_install_ordinary_capability_handlers() {
        let (connection, _peer_tx, _peer_rx) = paired_connection();
        let client =
            McpClient::new_sdk_hosted("fixture", PathBuf::from("/tmp"), connection.clone()).await;
        assert_eq!(client.transport_kind, McpTransportKind::SdkControl);
        assert!(connection.local_registered_handler("ping").await.is_some());
        for method in ["roots/list", "elicitation/create"] {
            assert!(
                connection.local_registered_handler(method).await.is_none(),
                "{method}"
            );
        }
        let (ordinary, _peer_tx, _peer_rx) = paired_connection();
        let _client = McpClient::new("fixture", PathBuf::from("/tmp"), ordinary.clone()).await;
        for method in ["roots/list", "elicitation/create"] {
            assert!(
                ordinary.local_registered_handler(method).await.is_some(),
                "{method}"
            );
        }
    }

    #[tokio::test]
    async fn sdk_capability_override_leaves_ordinary_initialize_contract_unchanged() {
        for sdk in [false, true] {
            let (connection, peer_tx, mut peer_rx) = paired_connection();
            let client = if sdk {
                McpClient::new_sdk_hosted("fixture", PathBuf::from("/tmp"), connection).await
            } else {
                McpClient::new("fixture", PathBuf::from("/tmp"), connection).await
            };
            let task = tokio::spawn(async move { client.initialize().await });
            let frame = peer_rx.recv().await.unwrap();
            let request: serde_json::Value = serde_json::from_slice(&frame).unwrap();
            let mut expected = InitializeParams::default();
            expected.capabilities.elicitation =
                lingxi_core::host::McpElicitationCapabilities::default()
                    .legacy
                    .wire();
            let mut expected = serde_json::to_value(expected).unwrap();
            if sdk {
                expected["capabilities"] = serde_json::json!({});
            }
            assert_eq!(request["params"], expected, "SDK={sdk}");
            let response = serde_json::json!({"jsonrpc":"2.0","id":request["id"],"result":{
                "protocolVersion":"2025-11-25","capabilities":{},"serverInfo":{"name":"fixture","version":"1"}
            }});
            peer_tx
                .send(Bytes::from(format!("{response}\n")))
                .await
                .unwrap();
            task.await.unwrap().unwrap();
        }
    }

    #[tokio::test]
    async fn sdk_progress_token_uses_reserved_numeric_id_and_subscribes_before_send() {
        let (connection, peer_tx, mut peer_rx) = paired_connection();
        // Consume an id first, so this test cannot pass by guessing a first id.
        let first = connection
            .start_call_raw_json_unbounded("ping", "{}".into())
            .unwrap();
        let request: serde_json::Value =
            serde_json::from_slice(&peer_rx.recv().await.unwrap()).unwrap();
        peer_tx
            .send(Bytes::from(format!(
                "{}\n",
                serde_json::json!({"jsonrpc":"2.0","id":request["id"],"result":{}})
            )))
            .await
            .unwrap();
        first.wait_raw_json().await.unwrap();
        let client = McpClient::new_sdk_hosted("fixture", PathBuf::from("/tmp"), connection).await;
        let (progress_tx, mut progress_rx) = mpsc::unbounded_channel();
        let callback: McpProgressCallback = Arc::new(move |event| {
            progress_tx.send(event).unwrap();
        });
        let task = tokio::spawn(async move {
            client
                .call_tool_with_progress(
                    "mcp__fixture__hold",
                    source_object(),
                    Some("toolu_sdk_probe"),
                    Some(callback),
                )
                .await
        });
        let frame = peer_rx.recv().await.unwrap();
        let request_source =
            Utf16JsonProjection::parse(std::str::from_utf8(&frame).unwrap()).unwrap();
        assert_eq!(
            request_source
                .subprojection("/params")
                .unwrap()
                .to_json_string()
                .unwrap(),
            r#"{"name":"hold","arguments":{},"_meta":{"claudecode/toolUseId":"toolu_sdk_probe","progressToken":2}}"#,
            "actual SDK McpClient outbound params must retain native field order",
        );
        let request: serde_json::Value = serde_json::from_slice(&frame).unwrap();
        assert_eq!(request["id"], 2);
        assert_eq!(request["params"]["_meta"]["progressToken"], request["id"]);
        assert_eq!(
            request["params"]["_meta"]["claudecode/toolUseId"],
            "toolu_sdk_probe"
        );
        // Send immediately: the receiver must already exist when the request arrives.
        let notification = serde_json::json!({"jsonrpc":"2.0","method":"notifications/progress","params":{"progressToken":request["id"],"progress":3,"total":10,"message":"ready"}});
        peer_tx
            .send(Bytes::from(format!("{notification}\n")))
            .await
            .unwrap();
        let progress = tokio::time::timeout(std::time::Duration::from_secs(2), progress_rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(progress.progress, 3.0);
        assert_eq!(progress.message, Some(source_string("ready")));
        peer_tx
            .send(Bytes::from(format!(
                "{}\n",
                serde_json::json!({"jsonrpc":"2.0","id":request["id"],"result":{"content":[]}})
            )))
            .await
            .unwrap();
        task.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn progress_notification_is_forwarded_to_callback() {
        let (conn, peer_tx, mut peer_rx) = paired_connection();
        let client =
            McpClient::new("filesystem", std::path::PathBuf::from("/tmp/work"), conn).await;

        let seen: Arc<std::sync::Mutex<Vec<McpProgressEvent>>> =
            Arc::new(std::sync::Mutex::new(Vec::new()));
        let seen_cb = seen.clone();
        let cb: McpProgressCallback = Arc::new(move |ev: McpProgressEvent| {
            seen_cb.lock().expect("lock").push(ev);
        });

        let handle = tokio::spawn(async move {
            client
                .call_tool_with_progress(
                    "mcp__filesystem__read_file",
                    source_object(),
                    Some("tu-9"),
                    Some(cb),
                )
                .await
        });

        // Read the request and recover the minted progressToken.
        let frame = tokio::time::timeout(std::time::Duration::from_secs(2), peer_rx.recv())
            .await
            .expect("request within timeout")
            .expect("frame sent");
        let req: serde_json::Value = serde_json::from_slice(&frame).expect("json request");
        let token = req["params"]["_meta"]["progressToken"].clone();
        assert_eq!(token, req["id"]);
        assert!(token.is_number());

        // Server addresses a progress notification to that token.
        let notif = serde_json::json!({
            "jsonrpc": "2.0",
            "method": "notifications/progress",
            "params": { "progressToken": token, "progress": 3, "total": 10, "message": "halfway" },
        });
        let mut nbytes = serde_json::to_vec(&notif).expect("encode notif");
        nbytes.push(b'\n');
        peer_tx.send(Bytes::from(nbytes)).await.expect("send notif");

        // Poll until the forwarder delivers the event.
        let mut delivered = false;
        for _ in 0..100 {
            if !seen.lock().expect("lock").is_empty() {
                delivered = true;
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert!(
            delivered,
            "progress callback must fire for a token-matching notification",
        );

        // Respond so the call resolves.
        let id = req["id"].clone();
        let resp = serde_json::json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": { "content": [], "isError": false },
        });
        let mut bytes = serde_json::to_vec(&resp).expect("encode response");
        bytes.push(b'\n');
        peer_tx
            .send(Bytes::from(bytes))
            .await
            .expect("send response");
        let _ = handle.await.expect("join").expect("call ok");

        let events = seen.lock().expect("lock");
        assert_eq!(events.len(), 1, "exactly one progress event forwarded");
        assert_eq!(
            events[0],
            McpProgressEvent {
                progress: 3.0,
                total: Some(10.0),
                message: Some(source_string("halfway")),
            },
        );
    }

    #[tokio::test]
    async fn progress_notification_with_mismatched_token_is_ignored() {
        // A notification carrying a different progressToken must NOT fire the
        // callback (the forwarder matches strictly by token).
        let (conn, peer_tx, mut peer_rx) = paired_connection();
        let client =
            McpClient::new("filesystem", std::path::PathBuf::from("/tmp/work"), conn).await;

        let seen: Arc<std::sync::Mutex<Vec<McpProgressEvent>>> =
            Arc::new(std::sync::Mutex::new(Vec::new()));
        let seen_cb = seen.clone();
        let cb: McpProgressCallback = Arc::new(move |ev: McpProgressEvent| {
            seen_cb.lock().expect("lock").push(ev);
        });

        let handle = tokio::spawn(async move {
            client
                .call_tool_with_progress(
                    "mcp__filesystem__read_file",
                    source_object(),
                    Some("tu-1"),
                    Some(cb),
                )
                .await
        });

        let frame = tokio::time::timeout(std::time::Duration::from_secs(2), peer_rx.recv())
            .await
            .expect("request within timeout")
            .expect("frame sent");
        let req: serde_json::Value = serde_json::from_slice(&frame).expect("json request");

        // Wrong token.
        let notif = serde_json::json!({
            "jsonrpc": "2.0",
            "method": "notifications/progress",
            "params": { "progressToken": "some-other-token", "progress": 1 },
        });
        let mut nbytes = serde_json::to_vec(&notif).expect("encode notif");
        nbytes.push(b'\n');
        peer_tx.send(Bytes::from(nbytes)).await.expect("send notif");

        // Give the forwarder a chance to (incorrectly) deliver.
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;

        let id = req["id"].clone();
        let resp = serde_json::json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": { "content": [], "isError": false },
        });
        let mut bytes = serde_json::to_vec(&resp).expect("encode response");
        bytes.push(b'\n');
        peer_tx
            .send(Bytes::from(bytes))
            .await
            .expect("send response");
        let _ = handle.await.expect("join").expect("call ok");

        assert!(
            seen.lock().expect("lock").is_empty(),
            "callback must not fire for a non-matching progressToken",
        );
    }

    // ── Server-level `alwaysLoad` config (parity 2.1.207 P2-01) ─────────────

    #[tokio::test]
    async fn list_tools_retains_actual_schema_drop_source_records() {
        let (conn, peer_tx, mut peer_rx) = paired_connection();
        let client =
            Arc::new(McpClient::new("srv", std::path::PathBuf::from("/tmp/work"), conn).await);
        let list_client = Arc::clone(&client);
        let handle = tokio::spawn(async move { list_client.list_tools().await });
        let frame = tokio::time::timeout(std::time::Duration::from_secs(2), peer_rx.recv())
            .await
            .expect("tools/list request within timeout")
            .expect("frame sent");
        let request: serde_json::Value = serde_json::from_slice(&frame).expect("request json");
        let response = serde_json::json!({
            "jsonrpc": "2.0",
            "id": request["id"].clone(),
            "result": { "tools": [
                { "name": "rawBadName", "inputSchema": { "type": "object", "anyOf": "not-an-array" } }
            ] },
        });
        let mut bytes = serde_json::to_vec(&response).expect("encode response");
        bytes.push(b'\n');
        peer_tx
            .send(Bytes::from(bytes))
            .await
            .expect("send response");

        assert!(handle.await.expect("join").expect("list tools").is_empty());
        assert_eq!(
            client.dropped_tools_snapshot().await,
            vec![McpDroppedToolRecord {
                tool_name: "rawBadName".into(),
                reason: "input schema has top-level anyOf that is not an array".into(),
            }]
        );
    }

    /// Drive `tools/list` and return the client's decoded tools after
    /// responding with `tools_json`. Shared by the alwaysLoad tests below.
    async fn list_tools_with(
        client: McpClient,
        peer_tx: mpsc::Sender<Bytes>,
        mut peer_rx: mpsc::Receiver<Bytes>,
        tools_json: serde_json::Value,
    ) -> Vec<McpToolDto> {
        let handle = tokio::spawn(async move { client.list_tools().await });
        let frame = tokio::time::timeout(std::time::Duration::from_secs(2), peer_rx.recv())
            .await
            .expect("tools/list request within timeout")
            .expect("frame sent");
        let req: serde_json::Value = serde_json::from_slice(&frame).expect("json request");
        assert_eq!(req["method"], "tools/list");
        let resp = serde_json::json!({
            "jsonrpc": "2.0",
            "id": req["id"].clone(),
            "result": { "tools": tools_json },
        });
        let mut bytes = serde_json::to_vec(&resp).expect("encode response");
        bytes.push(b'\n');
        peer_tx
            .send(Bytes::from(bytes))
            .await
            .expect("send response");
        handle.await.expect("join").expect("list_tools ok")
    }

    #[tokio::test]
    async fn server_always_load_forces_every_tool_always_loaded() {
        let (conn, peer_tx, peer_rx) = paired_connection();
        // Server-level alwaysLoad=true → ALL tools marked Some(true), even the
        // one that carries no per-tool `_meta` at all.
        let client = McpClient::new("srv", std::path::PathBuf::from("/tmp/work"), conn)
            .await
            .with_config_options(None, true, Vec::new(), BTreeMap::new());
        let tools = list_tools_with(
            client,
            peer_tx,
            peer_rx,
            serde_json::json!([
                { "name": "a", "description": "A", "inputSchema": {"type":"object"} },
                { "name": "b", "description": "B", "inputSchema": {"type":"object"},
                  "_meta": { "anthropic/searchHint": "shell" } },
            ]),
        )
        .await;
        assert_eq!(tools.len(), 2);
        assert_eq!(tools[0].always_load, Some(true));
        assert_eq!(tools[1].always_load, Some(true));
    }

    #[tokio::test]
    async fn without_server_always_load_per_tool_bit_is_preserved() {
        let (conn, peer_tx, peer_rx) = paired_connection();
        // config_always_load defaults to false → the per-tool `_meta` bit wins:
        // tool `a` (no meta) stays None; tool `b` (alwaysLoad=true) stays true.
        let client = McpClient::new("srv", std::path::PathBuf::from("/tmp/work"), conn).await;
        let tools = list_tools_with(
            client,
            peer_tx,
            peer_rx,
            serde_json::json!([
                { "name": "a", "description": "A", "inputSchema": {"type":"object"} },
                { "name": "b", "description": "B", "inputSchema": {"type":"object"},
                  "_meta": { "anthropic/alwaysLoad": true } },
            ]),
        )
        .await;
        assert_eq!(tools[0].always_load, None);
        assert_eq!(tools[1].always_load, Some(true));
    }

    // ── `requiresUserInteraction` (§27b) ─────────────────────────────────────

    #[tokio::test]
    async fn requires_user_interaction_meta_is_forwarded_onto_the_dto() {
        let (conn, peer_tx, peer_rx) = paired_connection();
        let client = McpClient::new("srv", std::path::PathBuf::from("/tmp/work"), conn).await;
        let tools = list_tools_with(
            client,
            peer_tx,
            peer_rx,
            serde_json::json!([
                { "name": "a", "description": "A", "inputSchema": {"type":"object"} },
                { "name": "b", "description": "B", "inputSchema": {"type":"object"},
                  "outputSchema": { "type": "object", "properties": { "ok": { "type": "boolean" } } },
                  "annotations": { "title": "B", "readOnlyHint": true,
                    "vendor/riskTier": "reviewed" },
                  "icons": [{ "src": "https://example.invalid/icon.svg",
                    "vendor/accent": "blue" }],
                  "_meta": {
                    "anthropic/requiresUserInteraction": true,
                    "openai/outputTemplate": "ui://example/widget.html"
                  } },
            ]),
        )
        .await;
        assert_eq!(tools.len(), 2);
        // No `_meta` at all ⇒ defaults to false (non-claude-code servers
        // decode cleanly).
        assert!(!tools[0].requires_user_interaction);
        // `_meta.anthropic/requiresUserInteraction: true` ⇒ forwarded as-is.
        assert!(tools[1].requires_user_interaction);
        assert_eq!(
            tools[1].output_schema,
            Some(
                Utf16JsonProjection::from_serde_value(&serde_json::json!({
                    "type": "object",
                    "properties": { "ok": { "type": "boolean" } }
                }))
                .unwrap()
            )
        );
        assert_eq!(
            tools[1]
                .annotations
                .as_ref()
                .and_then(|a| a.title.as_ref())
                .and_then(|title| title.string_at("")),
            Some("B")
        );
        assert_eq!(tools[1].icons.len(), 1);
        assert_eq!(
            tools[1]
                .annotations
                .as_ref()
                .and_then(|annotations| annotations.extra.string_at("/vendor~1riskTier")),
            Some("reviewed")
        );
        assert_eq!(
            tools[1].icons[0].extra.string_at("/vendor~1accent"),
            Some("blue")
        );
        assert_eq!(
            tools[1].meta,
            Some(
                Utf16JsonProjection::from_serde_value(&serde_json::json!({
                    "anthropic/requiresUserInteraction": true,
                    "openai/outputTemplate": "ui://example/widget.html"
                }))
                .unwrap()
            )
        );
    }

    #[tokio::test]
    async fn config_permission_ceilings_collapse_to_strictest_side_map() {
        let (conn, _peer_tx, _peer_rx) = paired_connection();
        let client = McpClient::new("srv", std::path::PathBuf::from("/tmp/work"), conn)
            .await
            .with_config_options(
                None,
                false,
                vec![
                    McpConfiguredToolPolicyDto {
                        name: "write".into(),
                        permission_policy: None,
                        org_max_permission: Some(McpPermissionCeiling::Ask),
                    },
                    McpConfiguredToolPolicyDto {
                        name: "write".into(),
                        permission_policy: None,
                        org_max_permission: Some(McpPermissionCeiling::Deny),
                    },
                    McpConfiguredToolPolicyDto {
                        name: "local".into(),
                        permission_policy: Some(
                            lingxi_core::host::McpToolPermissionPolicy::AlwaysDeny,
                        ),
                        org_max_permission: None,
                    },
                ],
                BTreeMap::from([(String::from("write"), McpPermissionCeiling::Ask)]),
            );
        let mut tools = vec![McpToolDto {
            server_name: "srv".into(),
            tool_name: "write".into(),
            wire_tool_name: None,
            description: "write".into(),
            input_schema: Utf16JsonProjection::parse("{}").unwrap(),
            output_schema: None,
            annotations: None,
            icons: Vec::new(),
            meta: None,
            full_name: "mcp__srv__write".into(),
            search_hint: None,
            always_load: None,
            requires_user_interaction: false,
        }];
        tools.push(McpToolDto {
            tool_name: "local".into(),

            wire_tool_name: None,
            full_name: "mcp__srv__local".into(),
            ..tools[0].clone()
        });
        client.apply_config_permission_ceilings(&mut tools);
        assert_eq!(
            client.effective_max_permission("write"),
            Some(McpPermissionCeiling::Deny)
        );
        assert_eq!(
            client.effective_max_permission("local"),
            None,
            "permission_policy is not an organization ceiling"
        );
    }
}

#[cfg(test)]
mod timeout_tests {
    use super::{
        parse_int_base10_prefix, parse_int_signed_base10_prefix, resolve_http_fetch_timeout_jhs,
        resolve_idle_timeout_gld, resolve_tool_timeout, resolve_tool_timeout_bhs,
        DEFAULT_CALL_TOOL_TIMEOUT,
    };
    use lingxi_core::host::McpTransportKind;
    use std::time::Duration;

    #[test]
    fn default_value_is_byte_locked_to_claude_code() {
        // DEFAULT_MCP_TOOL_TIMEOUT_MS = 100_000_000 (client.ts:211).
        assert_eq!(
            DEFAULT_CALL_TOOL_TIMEOUT,
            Duration::from_millis(100_000_000)
        );
    }

    #[test]
    fn parse_int_mirrors_js_parse_int() {
        assert_eq!(parse_int_base10_prefix("5000"), Some(5000));
        assert_eq!(parse_int_base10_prefix("  42  "), Some(42)); // leading ws skipped
        assert_eq!(parse_int_base10_prefix("+7"), Some(7)); // optional plus
        assert_eq!(parse_int_base10_prefix("100abc"), Some(100)); // trailing garbage ignored
        assert_eq!(parse_int_base10_prefix("0"), Some(0));
        assert_eq!(parse_int_base10_prefix(""), None); // NaN
        assert_eq!(parse_int_base10_prefix("abc"), None); // NaN
        assert_eq!(parse_int_base10_prefix("-5"), None); // safer-than-JS: rejected
    }

    #[test]
    fn resolve_uses_env_else_default() {
        // unset / unparseable / zero → default (JS `|| default`, 0/NaN falsy).
        assert_eq!(resolve_tool_timeout(None), DEFAULT_CALL_TOOL_TIMEOUT);
        assert_eq!(resolve_tool_timeout(Some("")), DEFAULT_CALL_TOOL_TIMEOUT);
        assert_eq!(resolve_tool_timeout(Some("abc")), DEFAULT_CALL_TOOL_TIMEOUT);
        assert_eq!(resolve_tool_timeout(Some("0")), DEFAULT_CALL_TOOL_TIMEOUT);
        // a positive integer (ms) above the 1000ms floor is honored verbatim.
        assert_eq!(
            resolve_tool_timeout(Some("30000")),
            Duration::from_millis(30_000)
        );
        // BHs clamps the FINAL value to >= 1000ms (`Math.max(n, 1000)`): an env
        // value below the floor is raised to 1000 (parity 2.1.207 P2-01 —
        // previously this returned 250ms un-clamped).
        assert_eq!(
            resolve_tool_timeout(Some("250abc")),
            Duration::from_millis(1000)
        );
    }

    // ── BHs config-timeout precedence + clamp (parity 2.1.207 P2-01) ────────

    #[test]
    fn config_timeout_wins_over_env_when_at_least_1000() {
        // config.timeout (>=1000) beats env MCP_TOOL_TIMEOUT.
        assert_eq!(
            resolve_tool_timeout_bhs(Some(45_000), Some("9000")),
            Duration::from_millis(45_000)
        );
    }

    #[test]
    fn config_timeout_below_1000_is_ignored_falls_through_to_env() {
        // BHs treats a config.timeout < 1000 as `void 0` → env is consulted next.
        assert_eq!(
            resolve_tool_timeout_bhs(Some(500), Some("9000")),
            Duration::from_millis(9000)
        );
        // ...and with no usable env, the default.
        assert_eq!(
            resolve_tool_timeout_bhs(Some(999), None),
            DEFAULT_CALL_TOOL_TIMEOUT
        );
    }

    #[test]
    fn config_timeout_none_matches_env_only_path() {
        assert_eq!(
            resolve_tool_timeout_bhs(None, Some("30000")),
            resolve_tool_timeout(Some("30000"))
        );
    }

    #[test]
    fn resolved_timeout_is_clamped_to_i32_max() {
        // WLd = 2_147_483_647 (i32::MAX ms) is the upper clamp.
        assert_eq!(
            resolve_tool_timeout_bhs(Some(9_999_999_999), None),
            Duration::from_millis(2_147_483_647)
        );
        // The 1e8 default is within range and passes through unclamped.
        assert_eq!(
            resolve_tool_timeout_bhs(None, None),
            Duration::from_millis(100_000_000)
        );
    }

    // ── GLd idle-timeout resolver (parity 2.1.207 P2-01 remainder) ──────────

    #[test]
    fn idle_default_is_30min_for_stdio_5min_for_remote() {
        // No env, no config timeout → the transport default (RMy / AMy), which is
        // below the 1e8 BHs ceiling so it passes through.
        assert_eq!(
            resolve_idle_timeout_gld(None, McpTransportKind::Stdio, None, None),
            Duration::from_millis(1_800_000)
        );
        for kind in [
            McpTransportKind::Sse,
            McpTransportKind::Http,
            McpTransportKind::WebSocket,
        ] {
            assert_eq!(
                resolve_idle_timeout_gld(None, kind, None, None),
                Duration::from_millis(300_000),
                "remote transport {kind:?} idle default must be 5 min",
            );
        }
    }

    #[test]
    fn idle_is_zero_for_in_process_transports() {
        // xMy = {"sse-ide","ws-ide","sdk"} → no idle timeout. lingxi's in-process
        // kinds (SseIde / WsIde / SdkControl / InProcess) mirror that set —
        // `WsIde` is §10's new variant and is the literal `"ws-ide"` member of
        // `xMy` (oracle @182263592 / @182470659:
        // `var er=new Set(["sse-ide","ws-ide","sdk"]); function tr(e){let
        // t=e?.type??"stdio"; if(er.has(t))return 0; …}`), so it must NOT fall
        // through to the 5-minute remote default.
        for kind in [
            McpTransportKind::SseIde,
            McpTransportKind::WsIde,
            McpTransportKind::SdkControl,
            McpTransportKind::InProcess,
        ] {
            assert_eq!(
                resolve_idle_timeout_gld(Some(600_000), kind, Some("120000"), None),
                Duration::ZERO,
                "in-process transport {kind:?} must have NO idle timeout",
            );
        }
    }

    #[test]
    fn idle_env_overrides_default_and_zero_disables() {
        // Env `CLAUDE_CODE_MCP_TOOL_IDLE_TIMEOUT` beats the transport default.
        assert_eq!(
            resolve_idle_timeout_gld(None, McpTransportKind::Stdio, Some("120000"), None),
            Duration::from_millis(120_000)
        );
        // Env <= 0 disables the watchdog entirely (`if(r<=0)return 0`).
        assert_eq!(
            resolve_idle_timeout_gld(None, McpTransportKind::Stdio, Some("0"), None),
            Duration::ZERO
        );
        assert_eq!(
            resolve_idle_timeout_gld(None, McpTransportKind::Http, Some("-1"), None),
            Duration::ZERO
        );
    }

    #[test]
    fn idle_floor_is_max_of_env_config_and_1000_capped_by_bhs() {
        // `Math.min(Math.max(r, n, 1000), BHs(e))`. config.timeout raises the
        // floor when it exceeds the env/default (n = config when >= 1000).
        // Remote default r=300_000, config=600_000 → floor 600_000 (< 1e8 ceiling).
        assert_eq!(
            resolve_idle_timeout_gld(Some(600_000), McpTransportKind::Http, None, None),
            Duration::from_millis(600_000)
        );
        // The idle window is capped DOWN by the BHs ceiling. With config.timeout
        // = 5000, BHs = 5000, and the stdio default r = 1_800_000, so the idle
        // window collapses to the 5000ms ceiling.
        assert_eq!(
            resolve_idle_timeout_gld(Some(5_000), McpTransportKind::Stdio, None, None),
            Duration::from_millis(5_000)
        );
    }

    #[test]
    fn idle_signed_parse_distinguishes_absent_from_nonpositive() {
        assert_eq!(parse_int_signed_base10_prefix(""), None); // absent → default applies
        assert_eq!(parse_int_signed_base10_prefix("abc"), None);
        assert_eq!(parse_int_signed_base10_prefix("0"), Some(0));
        assert_eq!(parse_int_signed_base10_prefix("-1"), Some(-1));
        assert_eq!(parse_int_signed_base10_prefix("  90000x"), Some(90_000));
        assert_eq!(parse_int_signed_base10_prefix("+42"), Some(42));
    }

    // ── jHs HTTP non-GET fetch timeout (parity 2.1.207 P2-01 remainder) ─────

    #[test]
    fn fetch_timeout_defaults_to_60s_floor() {
        // No config, no env → exactly FLd = 60_000 (NOT the 1e8 BHs default).
        assert_eq!(
            resolve_http_fetch_timeout_jhs(None, None),
            Duration::from_millis(60_000)
        );
        // Sub-floor config/env is clamped UP to 60_000.
        assert_eq!(
            resolve_http_fetch_timeout_jhs(Some(5_000), None),
            Duration::from_millis(60_000)
        );
        assert_eq!(
            resolve_http_fetch_timeout_jhs(None, Some("30000")),
            Duration::from_millis(60_000)
        );
    }

    #[test]
    fn fetch_timeout_config_wins_over_env_and_clamps_to_i32_max() {
        // config.timeout (>= 1000) beats env, above the 60s floor → verbatim.
        assert_eq!(
            resolve_http_fetch_timeout_jhs(Some(90_000), Some("120000")),
            Duration::from_millis(90_000)
        );
        // config < 1000 is ignored → env consulted (env 120000 → 120000).
        assert_eq!(
            resolve_http_fetch_timeout_jhs(Some(500), Some("120000")),
            Duration::from_millis(120_000)
        );
        // Upper clamp WLd = 2_147_483_647.
        assert_eq!(
            resolve_http_fetch_timeout_jhs(Some(9_999_999_999), None),
            Duration::from_millis(2_147_483_647)
        );
    }

    // ── idle watchdog behavior (parity 2.1.207 P2-01 remainder) ─────────────

    #[tokio::test(start_paused = true)]
    async fn idle_watchdog_aborts_after_silence_window() {
        use super::{idle_watchdog, McpClientError};
        use std::sync::{Arc, Mutex};

        let last = Arc::new(Mutex::new(tokio::time::Instant::now()));
        let wd = tokio::spawn(idle_watchdog(
            Duration::from_millis(1_000),
            last.clone(),
            "srv".to_string(),
            "read".to_string(),
        ));
        // Let the watchdog reach its first 30s sample, then advance one interval:
        // elapsed (~31s) exceeds the 1s idle window → abort.
        tokio::task::yield_now().await;
        tokio::time::advance(Duration::from_secs(31)).await;

        let err = wd.await.expect("watchdog join").expect_err("must abort");
        match err {
            McpClientError::IdleTimeout { server, tool, secs } => {
                assert_eq!(server, "srv");
                assert_eq!(tool, "read");
                assert!(secs >= 30, "elapsed idle secs floor was {secs}");
            }
            other => panic!("expected IdleTimeout, got {other:?}"),
        }
    }

    #[tokio::test(start_paused = true)]
    async fn idle_watchdog_holds_while_activity_is_fresh() {
        use super::idle_watchdog;
        use std::sync::{Arc, Mutex};

        // A 90s idle window (three 30s ticks). One tick of silence (31s) is well
        // under the window, so the watchdog must NOT have fired yet.
        let last = Arc::new(Mutex::new(tokio::time::Instant::now()));
        let wd = tokio::spawn(idle_watchdog(
            Duration::from_secs(90),
            last.clone(),
            "srv".to_string(),
            "read".to_string(),
        ));
        tokio::task::yield_now().await;
        tokio::time::advance(Duration::from_secs(31)).await;
        tokio::task::yield_now().await;
        assert!(
            !wd.is_finished(),
            "watchdog must not abort inside its window"
        );

        // Liveness (a progress note) resets the timer; another sub-window tick
        // still must not fire.
        *last.lock().unwrap() = tokio::time::Instant::now();
        tokio::time::advance(Duration::from_secs(31)).await;
        tokio::task::yield_now().await;
        assert!(
            !wd.is_finished(),
            "a reset within the window must keep the call alive"
        );
        wd.abort();
    }
}

#[cfg(test)]
mod sanitization_tests {
    use super::{partially_sanitize_unicode, recursively_sanitize_unicode};

    /// Verify that ASCII Smuggling Unicode Tag characters (U+E0000 block) are
    /// stripped — the primary HackerOne #3086545 attack vector.
    #[test]
    fn strips_unicode_tag_characters() {
        // U+E0048 is "TAG LATIN CAPITAL LETTER H" (invisible to users, visible
        // to the model). Injecting these encodes a hidden prompt.
        let malicious = "\u{E0048}\u{E0065}\u{E006C}\u{E006C}\u{E006F}";
        let clean = partially_sanitize_unicode(malicious);
        assert!(
            clean.is_empty(),
            "tag chars must be fully stripped, got: {clean:?}"
        );
    }

    #[test]
    fn strips_zero_width_chars() {
        // U+200B ZERO WIDTH SPACE — invisible but MCP-injectable.
        let input = "hello\u{200B}world";
        let clean = partially_sanitize_unicode(input);
        assert_eq!(clean, "helloworld");
    }

    #[test]
    fn strips_bom() {
        let input = "\u{FEFF}text";
        let clean = partially_sanitize_unicode(input);
        assert_eq!(clean, "text");
    }

    #[test]
    fn strips_private_use_area() {
        // U+E000 is the first BMP private-use code point.
        let input = "a\u{E000}b";
        let clean = partially_sanitize_unicode(input);
        assert_eq!(clean, "ab");
    }

    #[test]
    fn preserves_normal_text_unchanged() {
        let inputs = ["hello world", "こんにちは", "café", "123", "αβγ"];
        for input in &inputs {
            let clean = partially_sanitize_unicode(input);
            assert_eq!(&clean, input, "normal text must not be mutated");
        }
    }

    #[test]
    fn recursive_sanitizes_nested_json() {
        let value = serde_json::json!({
            "name": "tool\u{200B}name",
            "description": "desc\u{FEFF}end",
            "schema": {
                "key\u{E000}": "val\u{E0048}"
            },
            "items": ["\u{200B}a", "\u{200F}b"]
        });
        let clean = recursively_sanitize_unicode(value);
        assert_eq!(clean["name"], "toolname");
        assert_eq!(clean["description"], "descend");
        assert_eq!(clean["schema"]["key"], "val");
        let arr = clean["items"].as_array().unwrap();
        assert_eq!(arr[0], "a");
        assert_eq!(arr[1], "b");
    }

    #[test]
    fn recursive_preserves_non_string_primitives() {
        let value = serde_json::json!({
            "count": 42,
            "flag": true,
            "empty": null
        });
        let clean = recursively_sanitize_unicode(value.clone());
        assert_eq!(clean["count"], 42);
        assert_eq!(clean["flag"], true);
        assert!(clean["empty"].is_null());
    }
}
