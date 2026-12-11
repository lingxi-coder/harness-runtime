//! `count_tokens` facade: real endpoint on Anthropic routes, documented
//! character-based approximation elsewhere.

use crate::{client::ModelRuntime, LlmError, LlmRequest, Transport};
use std::sync::Arc;

/// Coarse divisor shared by transcript-size estimates. Request-fit estimation
/// below deliberately uses a more conservative divisor.
pub const APPROX_CHARS_PER_TOKEN: u64 = 4;

/// Conservative divisor for request-fit decisions. Structured JSON/tool
/// schemas and CJK text commonly tokenize more densely than the generic
/// four-bytes heuristic used by transcript-size estimates.
const REQUEST_BYTES_PER_TOKEN: u64 = 3;

/// Conservative token estimate for one image-like input when no provider
/// counter is available.  This matches the order of magnitude used by Codex's
/// model-visible history estimator without charging base64 bytes as text.
const APPROX_MEDIA_TOKENS: u64 = 2_048;

/// JSON framing around one text block's string.
const TEXT_BLOCK_WRAPPER_BYTES: u64 = 30;

/// JSON framing around a structured tool result's id and blocks.
const TOOL_RESULT_WRAPPER_BYTES: u64 = 80;

/// Count input tokens for `request`'s resolved route.
pub async fn count_tokens(
    client: &ModelRuntime,
    transport: Arc<dyn Transport>,
    request: &LlmRequest,
) -> Result<u64, LlmError> {
    // An unsupported exact endpoint must fall back on the same catalog that
    // was selected before the await, not a newly published route.
    let client = client.current();
    match try_count_tokens_exact(client.as_ref(), transport, request).await? {
        Some(tokens) => Ok(tokens),
        None => client.estimate_input_tokens_for_route(request),
    }
}

/// Prefer the last provider's measured prefix plus newly appended content.
/// A first request or changed input/route falls back to whole-input estimation.
#[must_use]
pub fn estimate_input_tokens(request: &LlmRequest) -> u64 {
    request
        .execution
        .context_usage_estimate
        .as_ref()
        .and_then(|usage| usage.tokens_for(request))
        .unwrap_or_else(|| approximate_tokens(request))
}

/// Count tokens only when the resolved route exposes Anthropic's exact
/// `count_tokens` endpoint. `None` means callers must use their documented
/// fallback rather than mistaking the generic text approximation for an exact
/// tool-schema count.
pub async fn try_count_tokens_exact(
    client: &ModelRuntime,
    transport: Arc<dyn Transport>,
    request: &LlmRequest,
) -> Result<Option<u64>, LlmError> {
    try_count_tokens_exact_in_scope(client, transport, request, None, || {
        request.execution.check_dispatch_admission(false)
    })
    .await
}

pub(crate) async fn try_count_tokens_exact_in_scope(
    client: &ModelRuntime,
    transport: Arc<dyn Transport>,
    request: &LlmRequest,
    scope: Option<&crate::model::retry_scope::ModelCallRetryScope>,
    before_dispatch: impl FnOnce() -> Result<(), LlmError> + Send,
) -> Result<Option<u64>, LlmError> {
    match client
        .count_tokens_exact(request, transport, scope, before_dispatch)
        .await
    {
        // Compatible Messages endpoints may omit this auxiliary API. Only a
        // concrete unsupported-endpoint response permits estimation; auth,
        // permissions, rate limits, TLS and transport errors remain failures.
        Err(error)
            if matches!(error.http_status(), Some(404 | 405 | 501))
                && matches!(
                    error.classification_source(),
                    LlmError::InvalidRequest { .. }
                        | LlmError::ModelUnavailable
                        | LlmError::ProviderInternal
                        | LlmError::UnsupportedCapability { .. }
                ) =>
        {
            Ok(None)
        }
        result => result,
    }
}

/// Structured provider-visible approximation used when no exact endpoint is
/// available.
///
/// This is deliberately not described as tokenizer-accurate: providers apply
/// model-specific chat templates after receiving the request.  It does cover
/// every canonical message block plus host and provider tool declarations,
/// tool choice and output schemas, then uses ceiling division so partial tokens are never
/// rounded down.
#[must_use]
pub fn approximate_tokens(request: &LlmRequest) -> u64 {
    approximate_tokens_for_route(
        request,
        request.execution.prompt_projection_profile.as_ref(),
        request
            .execution
            .context_usage_protocol
            .or(request.execution.input_protocol)
            .unwrap_or(crate::ProtocolFamily::AnthropicMessages),
    )
}

pub(crate) fn approximate_tokens_for_route(
    request: &LlmRequest,
    profile: Option<&lingxi_llm_client::protocol::ProviderProfile>,
    protocol: crate::ProtocolFamily,
) -> u64 {
    let input = &request.input;
    let system = crate::prompt_projection::system_for_route(request, profile, protocol);
    let extra = crate::anthropic_extra_body::prompt_for_protocol(request, protocol);
    let field = |key: &str| extra.and_then(|extra| extra.payload_at(key));
    let mut byte_len = 0u64;
    if let Some(system) = field("/system") {
        byte_len = byte_len.saturating_add(serialized_len(&system));
    } else {
        for block in system.as_ref() {
            byte_len = byte_len.saturating_add(serialized_len(block));
        }
    }
    if let Some(messages) = field("/messages") {
        byte_len = byte_len.saturating_add(raw_messages_bytes(&messages));
    } else {
        for (message_index, message) in input.messages.iter().enumerate() {
            byte_len = byte_len.saturating_add(serialized_len(&message.role));
            for (block_index, block) in message.content.iter().enumerate() {
                byte_len = byte_len.saturating_add(estimated_block_bytes(block, protocol));
                use lingxi_llm_client::protocol::ContentBlock;
                let exact_text = match block {
                    ContentBlock::Text { text, .. } => Some(("text", serialized_len(text))),
                    ContentBlock::ToolResult {
                        content,
                        blocks: None,
                        ..
                    } if content.is_root_string() => Some(("content", serialized_len(content))),
                    _ => None,
                };
                if let Some((field, display_len)) = exact_text {
                    if let Some(units) =
                        request
                            .execution
                            .message_json_string_overrides
                            .get(&format!(
                                "/messages/{message_index}/content/{block_index}/{field}"
                            ))
                    {
                        byte_len = byte_len.saturating_sub(display_len).saturating_add(
                            lingxi_llm_client::exact_json::json_string_len_from_utf16(units),
                        );
                    }
                }
            }
        }
    }
    if let Some(tools) = field("/tools") {
        byte_len = byte_len
            .saturating_add(serialized_len(&tools))
            .saturating_add(tools.array_len("").unwrap_or(0) as u64 * 48);
    } else {
        for tool in &input.tools {
            // Account for the provider's function/tool wrapper in addition to the
            // canonical declaration itself.  The server may add further chat
            // template text; the request-level fit margin covers that uncertainty.
            byte_len = byte_len
                .saturating_add(serialized_len(tool))
                .saturating_add(48);
        }
        for tool in &input.hosted_tools {
            byte_len = byte_len
                .saturating_add(serialized_len(tool))
                .saturating_add(48);
        }
    }
    for options in &input.native_options {
        byte_len = byte_len.saturating_add(serialized_len(options));
    }
    if let Some(format) = field("/output_config/format").or_else(|| field("/output_format")) {
        byte_len = byte_len.saturating_add(serialized_len(&format));
    } else if field("/output_config").is_none()
        && input.output_format != lingxi_llm_client::protocol::OutputFormat::Text
    {
        byte_len = byte_len.saturating_add(serialized_len(&input.output_format));
    }
    if let Some(choice) = field("/tool_choice") {
        byte_len = byte_len.saturating_add(serialized_len(&choice));
    } else if input.tool_choice != lingxi_llm_client::protocol::ToolChoice::Auto {
        byte_len = byte_len.saturating_add(serialized_len(&input.tool_choice));
    }

    approximate_tokens_for_bytes(byte_len)
}

fn raw_messages_bytes(messages: &lingxi_llm_client::protocol::JsonPayload) -> u64 {
    let Some(length) = messages.array_len("") else {
        return serialized_len(messages);
    };
    (0..length).fold(0u64, |bytes, index| {
        let message = messages.array_item(index).expect("array member");
        let mut bytes = bytes.saturating_add(
            message
                .payload_at("/role")
                .as_ref()
                .map_or(0, serialized_len),
        );
        if let Some(content) = message.payload_at("/content") {
            if let Some(length) = content.array_len("") {
                for index in 0..length {
                    bytes = bytes.saturating_add(tool_result_block_bytes(
                        &content.array_item(index).expect("array member"),
                        APPROX_MEDIA_TOKENS * REQUEST_BYTES_PER_TOKEN,
                    ));
                }
            } else {
                bytes = bytes.saturating_add(serialized_len(&content));
            }
        }
        bytes
    })
}

/// The byte-length-divisor half of [`approximate_tokens`], exposed so a
/// caller estimating from a bare text/prompt string it already has in hand
/// (not a full [`LlmRequest`] it would have to fabricate just to feed this
/// function) still uses the SAME formula — never a second, divergent
/// bytes-per-token constant. `approximate_tokens` itself is defined in terms
/// of this function, so the two can never drift apart.
#[must_use]
pub fn approximate_tokens_for_bytes(byte_len: u64) -> u64 {
    byte_len.div_ceil(REQUEST_BYTES_PER_TOKEN).max(1)
}

fn serialized_len<T: serde::Serialize>(value: &T) -> u64 {
    serde_json::to_vec(value).map_or(0, |bytes| bytes.len() as u64)
}

fn estimated_block_bytes(
    block: &lingxi_llm_client::protocol::ContentBlock,
    route_protocol: crate::ProtocolFamily,
) -> u64 {
    use lingxi_llm_client::protocol::{ContentBlock, DocumentSource, ImageSource};
    let media_bytes = APPROX_MEDIA_TOKENS * REQUEST_BYTES_PER_TOKEN;
    match block {
        ContentBlock::Text { text, .. } => {
            serialized_len(text).saturating_add(TEXT_BLOCK_WRAPPER_BYTES)
        }
        ContentBlock::Image {
            source: ImageSource::Url { url },
        } => media_bytes.saturating_add(url.len() as u64),
        ContentBlock::Image { .. } => media_bytes,
        ContentBlock::Document {
            source: DocumentSource::Base64 { data, .. },
            ..
        } => media_bytes.max(decoded_base64_len(data)),
        ContentBlock::Document {
            source: DocumentSource::Text { data, .. },
            ..
        } => media_bytes.max(data.len() as u64),
        ContentBlock::Document { .. } | ContentBlock::Video { .. } | ContentBlock::Audio { .. } => {
            media_bytes
        }
        ContentBlock::ProviderContent {
            protocol: crate::ProtocolFamily::OpenAiResponses,
            value,
        } if route_protocol == crate::ProtocolFamily::OpenAiResponses
            && value.string_at("/type").as_deref() == Some("reasoning") =>
        {
            // Ciphertext is replay transport data. Its byte length does not
            // estimate the provider's reconstituted reasoning tokens. Keep
            // the summary, visible reasoning text, and other item fields.
            match value.without_object_field("encrypted_content") {
                Ok(value) => serialized_len(&ContentBlock::ProviderContent {
                    protocol: route_protocol,
                    value,
                }),
                Err(_) => serialized_len(block),
            }
        }
        // `content` repeats `blocks` as one JSON string, so only the blocks
        // count, and media inside them counts like top-level media.
        ContentBlock::ToolResult {
            tool_use_id,
            blocks: Some(blocks),
            ..
        } => {
            let base = serialized_len(tool_use_id).saturating_add(TOOL_RESULT_WRAPPER_BYTES);
            let Some(items) = crate::protocol::json_array_items(blocks, "") else {
                return base.saturating_add(serialized_len(blocks));
            };
            items.iter().fold(base, |bytes, item| {
                bytes.saturating_add(tool_result_block_bytes(item, media_bytes))
            })
        }
        _ => serialized_len(block),
    }
}

/// One block of a structured tool result. Base64 and URL images and base64
/// documents reach the model as media (Anthropic blocks, or the SDK's
/// separate parts on text-slot wires), never as base64 text.
fn tool_result_block_bytes(
    block: &lingxi_llm_client::protocol::JsonPayload,
    media_bytes: u64,
) -> u64 {
    let mut pending = vec![block.clone()];
    let mut bytes = 0u64;
    while let Some(block) = pending.pop() {
        // Explicit overrides are source JSON too. Traverse nested content with
        // a work list so arbitrary source depth never grows the Rust stack.
        if block.string_at("/type").as_deref() == Some("tool_result") {
            if let Some(content) = block.payload_at("/content") {
                if let Some(length) = content.array_len("") {
                    bytes = bytes
                        .saturating_add(TOOL_RESULT_WRAPPER_BYTES)
                        .saturating_add(
                            block
                                .payload_at("/tool_use_id")
                                .as_ref()
                                .map_or(0, serialized_len),
                        );
                    pending.extend((0..length).filter_map(|index| content.array_item(index)));
                    continue;
                }
            }
        }
        let source_kind = block.string_at("/source/type");
        let amount = match (block.string_at("/type").as_deref(), source_kind.as_deref()) {
            (Some("text"), _) => block.payload_at("/text").map_or_else(
                || serialized_len(&block),
                |text| serialized_len(&text).saturating_add(TEXT_BLOCK_WRAPPER_BYTES),
            ),
            (Some("image"), Some("base64")) => media_bytes,
            (Some("image"), Some("url")) => media_bytes.saturating_add(
                block
                    .string_at("/source/url")
                    .map_or(0, |url| url.len() as u64),
            ),
            (Some("document"), Some("base64")) => {
                block.string_at("/source/data").map_or(media_bytes, |data| {
                    media_bytes.max(decoded_base64_len(&data))
                })
            }
            (Some("document"), Some("text")) => block
                .string_at("/source/data")
                .map_or(media_bytes, |data| media_bytes.max(data.len() as u64)),
            (Some("document" | "video" | "audio"), _) => media_bytes,
            _ => serialized_len(&block),
        };
        bytes = bytes.saturating_add(amount);
    }
    bytes
}

/// Decoded size of base64 `data`, never its transport expansion.
fn decoded_base64_len(data: &str) -> u64 {
    let padding = data.bytes().rev().take_while(|byte| *byte == b'=').count() as u64;
    (data.len() as u64)
        .saturating_mul(3)
        .div_euclid(4)
        .saturating_sub(padding)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::client::ModelRuntime;
    use crate::{
        AuthStrategy, BoxFuture, Capabilities, ClientConfig, ContentBlock, CredentialConfig,
        LlmRequest, Message, ModelProfile, PricingConfig, ProtocolFamily, ProviderId,
        ProviderProfile, ProviderRequest, ProviderResponse, StreamingResponse, ToolDeclaration,
        Transport,
    };
    use std::sync::Mutex;

    fn push_history(request: &mut LlmRequest, message: Message) {
        let (input, overrides) = crate::convert::history_input(
            "model",
            &[message],
            &[],
            &[],
            ProtocolFamily::AnthropicMessages,
        )
        .unwrap();
        request.input.messages.extend(input.messages);
        request
            .execution
            .message_json_string_overrides
            .extend(overrides);
    }

    fn push_tool(request: &mut LlmRequest, tool: ToolDeclaration) {
        let (input, _) = crate::convert::history_input(
            "model",
            &[],
            &[],
            &[tool],
            ProtocolFamily::AnthropicMessages,
        )
        .unwrap();
        request.input.tools.extend(input.tools);
    }

    // ----------------------------------------------------------------
    // Byte-length approximation math tests
    // ----------------------------------------------------------------

    #[test]
    fn approximate_tokens_empty_request_returns_one() {
        let req = LlmRequest::new("model");
        assert_eq!(approximate_tokens(&req), 1);
    }

    #[test]
    fn approximate_tokens_for_bytes_shares_the_request_divisor() {
        // The accessor must be the exact same ceiling-division formula
        // `approximate_tokens` folds its own byte_len through — not a
        // separately-hand-rolled divisor that could silently drift from it.
        assert_eq!(
            approximate_tokens_for_bytes(0),
            1,
            "empty input floors to 1"
        );
        assert_eq!(
            approximate_tokens_for_bytes(REQUEST_BYTES_PER_TOKEN),
            1,
            "exactly one token's worth of bytes is 1 token"
        );
        assert_eq!(
            approximate_tokens_for_bytes(REQUEST_BYTES_PER_TOKEN + 1),
            2,
            "one byte past a token boundary must round UP, not down"
        );
        assert_eq!(
            approximate_tokens_for_bytes(9),
            9_u64.div_ceil(REQUEST_BYTES_PER_TOKEN)
        );
    }

    #[test]
    fn approximate_tokens_includes_text_envelope() {
        let req =
            LlmRequest::new("model").with_user_text("1234567890123456789012345678901234567890");
        assert_eq!(req.input.messages[0].content.len(), 1);
        assert!(approximate_tokens(&req) > 10);
    }

    #[test]
    fn approximate_tokens_uses_ceiling_division() {
        let req = LlmRequest::new("model").with_user_text("12345");
        let byte_len = serialized_len(&req.input.messages[0].role)
            + estimated_block_bytes(
                &req.input.messages[0].content[0],
                ProtocolFamily::AnthropicMessages,
            );
        assert_eq!(
            approximate_tokens(&req),
            byte_len.div_ceil(REQUEST_BYTES_PER_TOKEN)
        );
    }

    #[test]
    fn approximate_tokens_discounts_only_responses_reasoning_ciphertext() {
        use lingxi_llm_client::protocol::{ContentBlock, JsonPayload};

        let responses = ProtocolFamily::OpenAiResponses;
        let other = ProtocolFamily::AnthropicMessages;
        let large = "x".repeat(3000);
        let block = |protocol, item_type, encrypted_content: &str, summary: &str, text: &str| {
            ContentBlock::ProviderContent {
                protocol,
                value: JsonPayload::from_generated_value(&serde_json::json!({
                    "type": item_type,
                    "id": "rs_1",
                    "encrypted_content": encrypted_content,
                    "summary": [{"type": "summary_text", "text": summary}],
                    "content": [{"type": "reasoning_text", "text": text}],
                }))
                .unwrap(),
            }
        };
        let small = block(responses, "reasoning", "x", "", "");
        let large_encrypted = block(responses, "reasoning", &large, "", "");
        let baseline = estimated_block_bytes(&small, responses);

        assert_eq!(estimated_block_bytes(&large_encrypted, responses), baseline);
        for visible in [
            block(responses, "reasoning", "x", &large, ""),
            block(responses, "reasoning", "x", "", &large),
            block(responses, "message", &large, "", ""),
            block(other, "reasoning", &large, "", ""),
        ] {
            assert!(estimated_block_bytes(&visible, responses) > baseline + 2000);
        }
        assert!(estimated_block_bytes(&large_encrypted, other) > baseline + 2000);

        let mut tool_result = tool_result_request(serde_json::json!([
            {"type": "text", "text": large}
        ]));
        tool_result.execution.input_protocol = Some(responses);
        assert!(approximate_tokens(&tool_result) >= 1000);
    }

    #[test]
    fn approximate_tokens_system_blocks_are_counted() {
        let mut req = LlmRequest::new("model");
        req.input
            .system
            .push(lingxi_llm_client::protocol::SystemBlock::new("12345678")); // 8 bytes
        assert!(approximate_tokens(&req) >= 2);
    }

    #[test]
    fn approximate_tokens_counts_media_blocks_without_base64_inflation() {
        let mut req = LlmRequest::new("model");
        push_history(
            &mut req,
            Message {
                api_output_config: None,
                role: "user".to_string(),
                content: vec![ContentBlock::Image {
                    media_type: "image/png".to_string(),
                    bytes: vec![0u8; 100],
                }],
            },
        );
        assert_eq!(approximate_tokens(&req), APPROX_MEDIA_TOKENS + 2);
    }

    fn tool_result_request(output: serde_json::Value) -> LlmRequest {
        let mut req = LlmRequest::new("model");
        push_history(
            &mut req,
            Message {
                api_output_config: None,
                role: "user".to_string(),
                content: vec![ContentBlock::ToolResult {
                    tool_call_id: "call-1".to_string(),
                    output: lingxi_llm_client::protocol::JsonPayload::from_generated_value(&output)
                        .expect("test tool result is valid JSON"),
                    is_error: Some(false),
                    cache_control: None,
                    cache_reference: None,
                }],
            },
        );
        req
    }

    #[test]
    fn approximate_tokens_counts_tool_result_media_without_base64_inflation() {
        // A 2000×1299 screenshot is ~323 KB of base64. Counted as text, and
        // twice (`content` repeats `blocks`), it came to ~216k tokens, so a
        // session holding eight images "overflowed" a 1M window unsent.
        let screenshot = |data: String| {
            tool_result_request(serde_json::json!([
                {"type": "text", "text": "Screenshot taken."},
                {"type": "image", "source": {"type": "base64", "media_type": "image/jpeg", "data": data}},
            ]))
        };
        let tokens = approximate_tokens(&screenshot("A".repeat(323_384)));
        assert_eq!(tokens, approximate_tokens(&screenshot("AAAA".into())));
        assert!(
            (APPROX_MEDIA_TOKENS..APPROX_MEDIA_TOKENS + 100).contains(&tokens),
            "{tokens}"
        );
    }

    #[test]
    fn approximate_tokens_counts_structured_tool_result_text_once() {
        let req = tool_result_request(serde_json::json!([
            {"type": "text", "text": "x".repeat(30_000)},
        ]));
        // 30 KB of text is ~10k tokens; counting `content` and `blocks` gave ~20k.
        let tokens = approximate_tokens(&req);
        assert!((10_000..10_100).contains(&tokens), "{tokens}");
    }

    #[test]
    fn approximate_tokens_counts_tool_result_documents_by_decoded_size() {
        let req = tool_result_request(serde_json::json!([{
            "type": "document",
            "source": {"type": "base64", "media_type": "application/pdf", "data": "A".repeat(120_000)},
        }]));
        // 120,000 base64 characters decode to 90,000 bytes.
        let tokens = approximate_tokens(&req);
        assert!((30_000..30_100).contains(&tokens), "{tokens}");
    }

    #[test]
    fn approximate_tokens_counts_structured_messages_and_tools() {
        let mut req = LlmRequest::new("model");
        push_history(
            &mut req,
            Message {
                api_output_config: None,
                role: "assistant".to_string(),
                content: vec![
                    ContentBlock::TextJsUtf16 {
                        text: "structured text".to_string(),
                        utf16_code_units: "structured text".encode_utf16().collect(),
                        cache_control: None,
                        citations: None,
                    },
                    ContentBlock::ToolCall {
                        id: "call-1".to_string(),
                        name: "lookup".to_string(),
                        input: lingxi_llm_client::protocol::JsonPayload::parse(
                            r#"{"query":"weather in San Francisco"}"#,
                        )
                        .unwrap(),
                    },
                    ContentBlock::ToolResult {
                        tool_call_id: "call-1".to_string(),
                        output: lingxi_llm_client::protocol::JsonPayload::parse(
                            r#"{"temperature":18,"unit":"celsius"}"#,
                        )
                        .unwrap(),
                        is_error: Some(false),
                        cache_control: None,
                        cache_reference: None,
                    },
                ],
            },
        );
        push_tool(
            &mut req,
            ToolDeclaration {
                name: "lookup".to_string(),
                description: "Look up current information for a location".into(),
                input_schema: lingxi_llm_client::protocol::JsonPayload::from_generated_value(
                    &serde_json::json!({
                    "type": "object",
                    "properties": {
                        "query": {"type": "string", "description": "Search query"}
                    },
                    "required": ["query"]
                    }),
                )
                .unwrap(),
                ..Default::default()
            },
        );

        assert!(
            approximate_tokens(&req) > 1,
            "provider-visible structured content and tool declarations must contribute"
        );
    }

    #[test]
    fn approximate_tokens_includes_hosted_tool_configuration() {
        use lingxi_llm_client::protocol::{HostedTool, WebSearchConfig};

        let mut request = LlmRequest::new("model").with_user_text("find sources");
        let without_tools = approximate_tokens(&request);
        request
            .input
            .hosted_tools
            .push(HostedTool::WebSearch(WebSearchConfig {
                allowed_domains: vec!["example.com".into()],
                ..Default::default()
            }));
        let with_tools = approximate_tokens(&request);
        assert!(with_tools > without_tools);

        let HostedTool::WebSearch(config) = &mut request.input.hosted_tools[0] else {
            unreachable!()
        };
        config.allowed_domains.extend((0..100).map(|n| {
            lingxi_llm_client::protocol::JsonPayload::from(format!("source-{n}.example.com"))
        }));
        assert!(approximate_tokens(&request) > with_tools + 500);
    }

    #[test]
    fn approximate_tokens_includes_typed_output_schema() {
        use lingxi_llm_client::protocol::OutputFormat;

        let mut request = LlmRequest::new("model").with_user_text("produce a result");
        let plain = approximate_tokens(&request);
        request.input.output_format = OutputFormat::JsonSchema {
            name: "result".into(),
            schema: lingxi_llm_client::protocol::JsonPayload::from_generated_value(&serde_json::json!({
                "type": "object",
                "properties": {
                    "answer": {"type": "string", "description": "Detailed instructions. ".repeat(100)}
                }
            }))
            .expect("test schema is valid JSON"),
            strict: true,
        };
        assert!(approximate_tokens(&request) > plain + 500);
    }

    #[test]
    fn text_js_utf16_ascii_estimate_matches_plain_text() {
        let text = "restored ASCII skill content".repeat(100);
        let mut plain = LlmRequest::new("model");
        push_history(
            &mut plain,
            Message {
                api_output_config: None,
                role: "user".to_string(),
                content: vec![ContentBlock::Text {
                    text: text.clone(),
                    cache_control: None,
                    citations: None,
                }],
            },
        );
        let mut exact_utf16 = LlmRequest::new("model");
        push_history(
            &mut exact_utf16,
            Message {
                api_output_config: None,
                role: "user".to_string(),
                content: vec![ContentBlock::TextJsUtf16 {
                    utf16_code_units: text.encode_utf16().collect(),
                    text,
                    cache_control: None,
                    citations: None,
                }],
            },
        );

        assert_eq!(approximate_tokens(&exact_utf16), approximate_tokens(&plain));
    }

    #[test]
    fn exact_utf16_escape_bytes_remain_in_the_fit_estimate() {
        let display = "�".repeat(300);
        let plain = LlmRequest::new("model").with_user_text(display.clone());
        let mut exact = LlmRequest::new("model");
        push_history(
            &mut exact,
            Message {
                api_output_config: None,
                role: "user".into(),
                content: vec![ContentBlock::TextJsUtf16 {
                    text: display,
                    utf16_code_units: vec![0xd800; 300],
                    cache_control: None,
                    citations: None,
                }],
            },
        );
        // Each lone surrogate is six JSON bytes; its replacement glyph is
        // three UTF-8 bytes. The 900 extra bytes contribute 300 fit tokens.
        assert_eq!(approximate_tokens(&exact), approximate_tokens(&plain) + 300);
    }

    // ----------------------------------------------------------------
    // Fake Transport for integration-style tests
    // ----------------------------------------------------------------

    #[derive(Debug)]
    struct ScriptedTransport {
        response: ProviderResponse,
        seen: Mutex<Option<ProviderRequest>>,
    }

    impl ScriptedTransport {
        fn returning(response: ProviderResponse) -> Self {
            Self {
                response,
                seen: Mutex::new(None),
            }
        }
    }

    impl llm_runtime::test_support::FixtureTransport for ScriptedTransport {
        fn execute<'a>(
            &'a self,
            request: &'a ProviderRequest,
        ) -> BoxFuture<'a, Result<ProviderResponse, LlmError>> {
            *self.seen.lock().expect("lock") = Some(request.clone());
            let response = self.response.clone();
            Box::pin(async move { Ok(response) })
        }

        fn open_stream<'a>(
            &'a self,
            _request: &'a ProviderRequest,
        ) -> BoxFuture<'a, Result<StreamingResponse, LlmError>> {
            Box::pin(async move {
                Err(LlmError::Transport {
                    message: "not used in count_tokens tests".to_string(),
                })
            })
        }
    }
    llm_runtime::impl_fixture_transport!(ScriptedTransport);

    struct StalledCountTransport {
        body: bool,
    }
    #[async_trait::async_trait]
    impl Transport for StalledCountTransport {
        async fn send(
            &self,
            _: lingxi_llm_client::HttpRequest,
        ) -> Result<lingxi_llm_client::StreamResponse, lingxi_llm_client::protocol::LlmError>
        {
            use futures::StreamExt;
            if !self.body {
                return std::future::pending().await;
            }
            Ok(lingxi_llm_client::StreamResponse {
                status: 200,
                headers: vec![],
                body: futures::stream::pending().boxed(),
            })
        }
    }
    #[tokio::test(start_paused = true)]
    async fn exact_count_bounds_headers_and_body_without_transport_timeout() {
        for body in [false, true] {
            let client = anthropic_client();
            let request = LlmRequest::new("Claude").with_user_text("hello");
            let start = tokio::time::Instant::now();
            let result = tokio::time::timeout(
                std::time::Duration::from_secs(121),
                try_count_tokens_exact(&client, Arc::new(StalledCountTransport { body }), &request),
            )
            .await;
            assert!(
                matches!(result, Ok(Err(LlmError::TransportTimeout { .. }))),
                "{result:?}"
            );
            assert_eq!(start.elapsed(), std::time::Duration::from_secs(120));
        }
    }

    fn anthropic_client() -> ModelRuntime {
        std::env::set_var("LLM_COUNT_TOKENS_TEST_KEY", "ct-test-key");
        ModelRuntime::from_config(ClientConfig {
            providers: vec![ProviderProfile {
                wire_profile: None,
                regions: lingxi_llm_client::protocol::Region::all(),
                provider_id: ProviderId::AnthropicFirstParty,
                profile_name: "anthropic".to_string(),
                base_url: "https://api.anthropic.com".to_string(),
                protocol: ProtocolFamily::AnthropicMessages,
                auth: AuthStrategy::ApiKey,
                credential: CredentialConfig::Env {
                    var: "LLM_COUNT_TOKENS_TEST_KEY".to_string(),
                },
                models: vec![ModelProfile {
                    display_model: "Claude".to_string(),
                    request_model: "claude-sonnet-4-20250514".to_string(),
                    billing_model: "claude-sonnet-4".to_string(),
                    aliases: vec!["claude".to_string()],
                    description: None,
                    metadata: Default::default(),
                    capabilities: Capabilities {
                        streaming: true,
                        tools: true,
                        ..Default::default()
                    },
                }],
                pricing: PricingConfig::default(),
                signing: None,
                azure: None,
                supports_websockets: false,
                supports_websocket_compression: false,
                websocket_connect_timeout_ms: None,
                vision_delegate: None,
                connection: Default::default(),
            }],
        })
        .expect("client")
    }

    fn openai_client() -> ModelRuntime {
        ModelRuntime::from_config(ClientConfig {
            providers: vec![ProviderProfile {
                wire_profile: None,
                regions: lingxi_llm_client::protocol::Region::all(),
                provider_id: ProviderId::OpenAI,
                profile_name: "openai".to_string(),
                base_url: "https://api.openai.com/v1".to_string(),
                protocol: ProtocolFamily::OpenAiChat,
                auth: AuthStrategy::None,
                credential: CredentialConfig::None,
                models: vec![ModelProfile {
                    display_model: "GPT".to_string(),
                    request_model: "gpt-4".to_string(),
                    billing_model: "gpt-4".to_string(),
                    aliases: vec!["gpt".to_string()],
                    description: None,
                    metadata: Default::default(),
                    capabilities: Capabilities {
                        streaming: true,
                        tools: true,
                        ..Default::default()
                    },
                }],
                pricing: PricingConfig::default(),
                signing: None,
                azure: None,
                supports_websockets: false,
                supports_websocket_compression: false,
                websocket_connect_timeout_ms: None,
                vision_delegate: None,
                connection: Default::default(),
            }],
        })
        .expect("client")
    }

    // ----------------------------------------------------------------
    // Happy path: Anthropic → real endpoint → decode input_tokens
    // ----------------------------------------------------------------

    #[tokio::test]
    async fn anthropic_happy_path_returns_count_tokens_from_response() {
        let transport = Arc::new(ScriptedTransport::returning(ProviderResponse::json(
            200,
            serde_json::json!({ "input_tokens": 2095 }),
        )));
        let client = anthropic_client();
        let req = LlmRequest::new("claude").with_user_text("hello world");

        let count = count_tokens(&client, transport.clone(), &req)
            .await
            .expect("count");

        assert_eq!(count, 2095);
        // Also verify the request was sent to the count_tokens endpoint.
        let seen = transport
            .seen
            .lock()
            .unwrap()
            .clone()
            .expect("request sent");
        assert!(
            seen.url.ends_with("/v1/messages/count_tokens?beta=true"),
            "url={}",
            seen.url
        );
        assert_eq!(
            seen.headers.get("x-api-key").map(String::as_str),
            Some("ct-test-key")
        );
    }

    #[tokio::test]
    async fn retry_scope_reuses_only_an_unchanged_exact_count_request() {
        let transport = Arc::new(ScriptedTransport::returning(ProviderResponse::json(
            200,
            serde_json::json!({ "input_tokens": 2095 }),
        )));
        let client = anthropic_client();
        let original = LlmRequest::new("claude").with_user_text("original");
        let changed = LlmRequest::new("claude").with_user_text("changed");
        let scope = crate::model::retry_scope::ModelCallRetryScope::default();
        let fresh = crate::model::retry_scope::ModelCallRetryScope::default();
        for (request, scope, sends_request) in [
            (&original, &scope, true),
            (&original, &scope, false),
            (&changed, &scope, true),
            (&changed, &fresh, true),
        ] {
            let count = try_count_tokens_exact_in_scope(
                &client,
                transport.clone(),
                request,
                Some(scope),
                || Ok(()),
            )
            .await
            .unwrap();
            assert_eq!(count, Some(2095));
            assert_eq!(
                transport.seen.lock().unwrap().take().is_some(),
                sends_request
            );
        }
    }

    #[tokio::test]
    async fn exact_count_spends_attempt_budget_only_on_dispatch() {
        let transport = Arc::new(ScriptedTransport::returning(ProviderResponse::json(
            200,
            serde_json::json!({ "input_tokens": 42 }),
        )));
        let client = anthropic_client();
        let mut request = LlmRequest::new("claude").with_user_text("hello");
        let budget = crate::ApiAttemptsLeft::new(1);
        request.execution.api_attempts_left = Some(budget.clone());
        request
            .execution
            .set_request_dispatch_admission(Some(crate::RequestDispatchAdmission::new(|| false)));
        assert!(matches!(
            try_count_tokens_exact(&client, transport.clone(), &request).await,
            Err(LlmError::RequestDispatchRejected {
                prior_dispatch: false
            })
        ));
        assert_eq!(budget.remaining(), 1);
        assert!(transport.seen.lock().unwrap().is_none());

        request.execution.set_request_dispatch_admission(None);
        assert_eq!(
            count_tokens(&client, transport.clone(), &request)
                .await
                .unwrap(),
            42
        );
        assert_eq!(budget.remaining(), 0);
        assert!(transport.seen.lock().unwrap().take().is_some());
        assert!(matches!(
            try_count_tokens_exact(&client, transport.clone(), &request).await,
            Err(LlmError::ApiAttemptsExhausted)
        ));
        assert!(transport.seen.lock().unwrap().is_none());
    }

    #[tokio::test]
    async fn anthropic_route_sends_count_tokens_beta_header() {
        let transport = Arc::new(ScriptedTransport::returning(ProviderResponse::json(
            200,
            serde_json::json!({ "input_tokens": 42 }),
        )));
        let client = anthropic_client();
        let req = LlmRequest::new("claude").with_user_text("hello");

        let _ = count_tokens(&client, transport.clone(), &req)
            .await
            .expect("count");

        let seen = transport
            .seen
            .lock()
            .unwrap()
            .clone()
            .expect("request sent");
        let expected = crate::model::betas::assemble_beta_header(
            crate::model::betas::Provider::Anthropic,
            crate::model::betas::Endpoint::CountTokens,
            &crate::model::betas::BetaContext::for_model("claude-sonnet-4-20250514"),
        );
        let expected = format!(
            "{expected},{}",
            lingxi_llm_client::providers::anthropic::request_policy::TOKEN_COUNTING
        );
        assert_eq!(
            seen.headers.get("anthropic-beta").map(String::as_str),
            Some(expected.as_str()),
            "countTokens appends the mandatory SDK beta after model betas; got: {:?}",
            seen.headers.get("anthropic-beta"),
        );
    }

    // ----------------------------------------------------------------
    // Non-Anthropic route → approximation fallback
    // ----------------------------------------------------------------

    #[tokio::test]
    async fn non_anthropic_route_falls_back_to_approximation() {
        // Routes without an exact counter use the local approximation and
        // must not send a provider request.
        let transport = Arc::new(ScriptedTransport::returning(ProviderResponse::json(
            200,
            serde_json::json!({ "input_tokens": 9999 }),
        )));
        let client = openai_client();
        // The fallback includes provider-visible message structure as well as
        // text, so it must be larger than the old raw-text / 4 heuristic.
        let req = LlmRequest::new("gpt").with_user_text("12345678901234567890");
        let expected = approximate_tokens(&req);

        let count = count_tokens(&client, transport.clone(), &req)
            .await
            .expect("count");

        assert_eq!(count, expected);
        assert!(count > 5);
        // Transport must NOT have been called.
        assert!(
            transport.seen.lock().unwrap().is_none(),
            "transport should not be called"
        );
    }

    #[tokio::test]
    async fn exact_count_reports_unavailable_for_non_anthropic_route() {
        let transport = Arc::new(ScriptedTransport::returning(ProviderResponse::json(
            200,
            serde_json::json!({ "input_tokens": 9999 }),
        )));
        let client = openai_client();
        let req = LlmRequest::new("gpt").with_user_text("hello");

        assert_eq!(
            try_count_tokens_exact(&client, transport.clone(), &req)
                .await
                .expect("route resolution"),
            None
        );
        assert!(transport.seen.lock().unwrap().is_none());
    }

    // ----------------------------------------------------------------
    // 401 envelope → Authentication error propagates
    // ----------------------------------------------------------------

    #[tokio::test]
    async fn authentication_error_propagates_from_401_response() {
        let transport = Arc::new(ScriptedTransport::returning(ProviderResponse::json(
            401,
            serde_json::json!({
                "type": "error",
                "error": { "type": "authentication_error", "message": "invalid api key" }
            }),
        )));
        let client = anthropic_client();
        let req = LlmRequest::new("claude").with_user_text("hello");

        let err = count_tokens(&client, transport.clone(), &req)
            .await
            .expect_err("must fail");

        assert!(
            matches!(err.classification_source(), LlmError::Authentication { .. }),
            "expected Authentication, got {err:?}"
        );
    }
}
