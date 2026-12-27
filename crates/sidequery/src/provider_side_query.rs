//! Concrete [`SideQueryClient`] backed by the provider-neutral LLM stack.
//!
//! A side query is a stateless one-shot LLM call (see [`crate::side_query`]).
//! [`ProviderSideQueryClient`] wires the [`SideQueryRequest`] DTO to the
//! configured provider and decodes the [`HistoryResponse`] back into a
//! [`SideQueryResponse`]. Utility callers can construct an isolated Anthropic
//! client with [`ProviderSideQueryClient::new`]. Session-bound compaction and
//! recap use [`ProviderSideQueryClient::from_service`] so the fork reuses the
//! parent [`llm_runtime::ApiService`] — including its exact provider route,
//! OAuth/keychain credential, message normalization, prompt-cache boundaries,
//! headers, and retry behavior.
//!
//! ## Field forwarding
//!
//! Forwards `model`, `system`, `messages`, `max_tokens`, `tools`, `temperature`,
//! plus `tool_choice`, `stop_sequences` and (cc 2.1.198) `thinking` — a
//! `Some` session [`llm_runtime::model::thinking::ThinkingConfig`] resolves
//! through the SAME `reasoning_for_request` rules as the main loop, so the
//! isolated call inherits the supplied extended-thinking config.
//! `output_format` drives structured-text decoding. Memory selection also
//! requests a JSON schema on supported session routes.
//! Session calls cap physical attempts at `max_retries + 1`
//! while also spending from a supplied operation budget.
//!
//! ## System forwarding fix
//!
//! Unlike the previous `api_client::AnthropicProvider` path, this client NOW
//! correctly forwards the `system` field via [`llm_runtime::SystemBlock`], which
//! the Anthropic codec encodes as `"system": [{"type":"text","text":"..."}]`.
//! This fixes the pre-broken `text_response_decodes_text_usage_and_stop_reason`
//! test.

use crate::side_query::{
    CanonicalSideQueryRequest, ForkedSideQueryOptions, ForkedSideQueryResponse, SideQueryClient,
    SideQueryError, SideQueryEstimate, SideQueryRequest, SideQueryResponse,
};
use async_trait::async_trait;
#[cfg(test)]
use lingxi_core::host::http::SseStream;
#[cfg(test)]
use lingxi_core::host::{HttpError, HttpTransport};
use lingxi_core::types::utf16_json::Utf16JsonProjection;
use lingxi_core::types::MediaAnalysis;
#[cfg(test)]
use lingxi_core::types::{HttpRequest, HttpResponse};
use lingxi_llm_client::providers::anthropic::system_prompt::{PromptText, SystemPromptInput};
use llm_runtime::Transport;
use llm_runtime::{
    ApiService, AuthStrategy, Capabilities, ClientConfig, Credential, CredentialConfig, LlmError,
    LlmRequest, ModelProfile, ModelRuntime, PricingConfig, ProtocolFamily, ProviderId,
    ProviderProfile, StaticCredentialProvider, SystemBlock,
};
use std::sync::Arc;

tokio::task_local! {
    static SDK_MANUAL_SOURCES: Option<std::collections::HashSet<lingxi_core::types::MessageId>>;
}

/// Bind the source shapes of the selected SDK history for this command alone.
/// Ordinary, reactive and concurrent requests do not inherit this scope.
pub async fn with_sdk_manual_sources<F: std::future::Future>(
    sources: Option<std::collections::HashSet<lingxi_core::types::MessageId>>,
    future: F,
) -> F::Output {
    SDK_MANUAL_SOURCES.scope(sources, future).await
}

/// True only for a manual SDK fork with explicit source information.
#[must_use]
pub fn has_sdk_manual_sources() -> bool {
    SDK_MANUAL_SOURCES
        .try_with(Option::is_some)
        .unwrap_or(false)
}

#[cfg(test)]
#[path = "dispatch_admission_tests.rs"]
mod dispatch_admission_tests;

#[cfg(test)]
#[path = "selected_route_estimate_tests.rs"]
mod selected_route_estimate_tests;

/// Default Anthropic API base URL used when the caller passes `None`.
const DEFAULT_BASE_URL: &str = "https://api.anthropic.com";

fn system_blocks_from_source(
    source: Option<&Utf16JsonProjection>,
    captured: Option<&SystemPromptInput>,
) -> Result<Vec<SystemBlock>, LlmError> {
    let fallback = if captured.is_none() {
        source
            .map(|source| {
                source
                    .string_units("")
                    .map(|units| SystemPromptInput::custom_prompt(PromptText::from_utf16(units)))
                    .ok_or_else(|| LlmError::InvalidRequest {
                        message: "side-query system prompt must be a root JSON string".into(),
                    })
            })
            .transpose()?
    } else {
        None
    };
    let Some(input) = captured.or(fallback.as_ref()) else {
        return Ok(Vec::new());
    };

    let elements: Vec<&PromptText> = match input {
        SystemPromptInput::SourceVector {
            elements,
            dynamic_context,
            ..
        } => {
            let mut source_elements: Vec<&PromptText> = elements.iter().collect();
            if let Some(dynamic_context) = dynamic_context.as_ref().filter(|text| !text.is_empty())
            {
                source_elements.push(dynamic_context);
            }
            source_elements
        }
        SystemPromptInput::CustomPrompt { text } => vec![text],
        SystemPromptInput::NativeCustomPrompt {
            source_elements, ..
        } => source_elements.iter().collect(),
    };

    elements
        .into_iter()
        .map(|element| {
            Utf16JsonProjection::root_string(
                element.display_text().to_owned(),
                element.utf16_code_units().to_vec(),
            )
            .map(SystemBlock::text)
            .map_err(|error| LlmError::InvalidRequest {
                message: format!("side-query system block could not be encoded: {error}"),
            })
        })
        .collect()
}

/// Static credential id used inside the internal config for a static API key.
const SIDEQUERY_CRED_ID: &str = "sidequery_key";

enum ProviderSideQueryBackend {
    /// Standalone utility-query client built from a raw Anthropic API key.
    Direct {
        client: ModelRuntime,
        transport: Arc<dyn Transport>,
    },
    /// The live session service used by compaction/recap.
    Session(Arc<llm_runtime::ApiService>),
}

/// One-shot [`SideQueryClient`] that can either run as an isolated Anthropic
/// utility client or through a live session's provider-neutral service.
pub struct ProviderSideQueryClient {
    backend: ProviderSideQueryBackend,
}

impl ProviderSideQueryClient {
    /// Build a client from raw credentials.
    ///
    /// `None` for `base_url` uses `https://api.anthropic.com`.
    ///
    /// # Panics
    ///
    /// Panics if the internal config is structurally invalid (unreachable in
    /// normal use — the config is built from known-good constants).
    #[must_use]
    pub fn new(
        api_key: impl Into<String>,
        base_url: Option<String>,
        transport: Arc<dyn Transport>,
    ) -> Self {
        let api_key = api_key.into();
        let base_url = base_url.unwrap_or_else(|| DEFAULT_BASE_URL.to_string());

        let config = ClientConfig {
            providers: vec![ProviderProfile {
                wire_profile: None,
                regions: llm_runtime::Region::all(),
                provider_id: ProviderId::AnthropicFirstParty,
                profile_name: "anthropic".to_string(),
                base_url,
                protocol: ProtocolFamily::AnthropicMessages,
                auth: AuthStrategy::ApiKey,
                credential: CredentialConfig::Static {
                    id: SIDEQUERY_CRED_ID.to_string(),
                },
                pricing: PricingConfig::default(),
                signing: None,
                azure: None,
                supports_websockets: false,
                supports_websocket_compression: false,
                websocket_connect_timeout_ms: None,
                vision_delegate: None,
                // Wildcard model support: sidequery uses any model string the
                // caller passes (e.g. "claude-haiku-4-5" for memory summaries,
                // "claude-opus-4-6" for compaction). We register a catch-all
                // entry keyed on the empty prefix so that ANY model string is
                // accepted, then override at request time with the actual model.
                //
                // Because `ModelRuntime::prepare` resolves models by exact
                // `display_model` or `aliases` match, we must register the
                // models that callers actually request. The known set is:
                //   - claude-haiku-4-5 (memory selector)
                //   - claude-opus-4-6  (compaction)
                // We register both here (plus common aliases) so the registry
                // resolves them. Unknown model strings will fail with
                // `LlmError::ModelUnavailable` — the caller should use a known
                // model id.
                models: sidequery_model_table(),
                connection: Default::default(),
            }],
        };

        let cred_provider = Arc::new(StaticCredentialProvider::new(Credential::ApiKey(api_key)));
        let client = ModelRuntime::from_config(config)
            .expect("sidequery ClientConfig is structurally valid")
            .with_credential_provider(cred_provider);

        Self {
            backend: ProviderSideQueryBackend::Direct { client, transport },
        }
    }

    /// Bind side queries to the live session API service.
    ///
    /// This is the required constructor for compaction and recap. It prevents
    /// the fork from silently switching to a fresh static-key Anthropic client
    /// when the parent is authenticated with OAuth, a keychain credential, a
    /// gateway, or a non-Anthropic provider profile.
    #[must_use]
    pub fn from_service(service: Arc<llm_runtime::ApiService>) -> Self {
        Self {
            backend: ProviderSideQueryBackend::Session(service),
        }
    }
}

/// Build the minimal model table for side-query callers.
///
/// Side queries use "claude-haiku-4-5" (memory selector) and
/// "claude-opus-4-6" (compaction), plus the current session defaults
/// (claude-sonnet-5 / claude-opus-4-8 / claude-fable-5-1) that compaction forks
/// inherit. All entries get the same capability set: streaming=false (side
/// queries are always non-streaming), tools, vision, documents, reasoning
/// (the cc 2.1.198 thinking-inheritance seam).
fn sidequery_model_table() -> Vec<ModelProfile> {
    fn model(display: &str, billing: &str, aliases: &[&str]) -> ModelProfile {
        ModelProfile {
            display_model: display.to_string(),
            request_model: display.to_string(),
            billing_model: billing.to_string(),
            aliases: aliases.iter().map(|s| (*s).to_string()).collect(),
            description: None,
            metadata: Default::default(),
            capabilities: Capabilities {
                streaming: false,
                tools: true,
                vision: true,
                documents: true,
                // cc 2.1.198: the compaction fork call inherits the session
                // extended-thinking config, so the side-query route must
                // accept a `reasoning` field (requests without one are
                // unaffected by this capability flag).
                reasoning: true,
                structured_output: false,
            },
        }
    }

    vec![
        // Memory-selector model
        model("claude-haiku-4-5", "claude-haiku-4-5", &[]),
        model(
            "claude-haiku-4-20250307",
            "claude-haiku-4",
            &["claude-haiku-4", "claude-haiku"],
        ),
        // Compaction model (AutocompactConfig::default)
        model("claude-opus-4-6", "claude-opus-4-6", &[]),
        model("claude-opus-4-7", "claude-opus-4-7", &[]),
        // Current-generation defaults (2.1.197/198, M1b): a compaction fork on
        // the session default (claude-sonnet-5) — or an opus-4-8/fable-5.1
        // session — must resolve here instead of dying with ModelUnavailable.
        // All three support (adaptive) thinking; `reasoning: true` above.
        model("claude-sonnet-5", "claude-sonnet-5", &[]),
        model("claude-opus-4-8", "claude-opus-4-8", &[]),
        model("claude-fable-5-1", "claude-fable-5-1", &[]),
        // Broad Sonnet/Opus/Haiku coverage for callers using any model string
        model("claude-sonnet-4-6", "claude-sonnet-4-6", &[]),
        model(
            "claude-opus-4-20250514",
            "claude-opus-4",
            &["claude-opus-4", "claude-opus"],
        ),
        model(
            "claude-sonnet-4-20250514",
            "claude-sonnet-4",
            &["claude-sonnet-4", "claude-sonnet", "claude"],
        ),
    ]
}

/// Decode an [`llm_runtime::HistoryResponse`] into the side-query response shape.
///
/// * `Text` blocks are concatenated into the flattened `text`, unless the
///   caller requests the first text block. Fork compaction can select a
///   different candidate from the complete response.
/// * `ToolCall` blocks become `{"id", "name", "input"}` JSON in `tool_calls`.
/// * Other block kinds (reasoning, server tool use, connector text, advisor
///   tool result, redacted thinking) are ignored for side queries.
/// * `structured` is populated only when `want_structured` is set (the caller
///   requested an `output_format`): the accumulated text is best-effort parsed
///   as JSON. A non-JSON body leaves `structured` as `None` rather than
///   erroring — `MemorySelector` tolerates `None` (empty selection), so the
///   best-effort path is the safer default.
/// * `usage` maps canonical SDK counts → `cost::Usage` with the
///   same cross-naming the provider's own cost path uses: API `cache_write` →
///   cost `cache_write`, API `cache_read` → cost `cache_read`.
fn decode_response(
    resp: llm_runtime::HistoryResponse,
    want_structured: bool,
    first_text_only: bool,
    separate_text_blocks: bool,
) -> SideQueryResponse {
    let retry_count = resp.diagnostics().map_or_else(
        || {
            resp.provider_metadata
                .unsigned_integer_at("/_lingxi_retry_count")
                .and_then(|value| u32::try_from(value).ok())
                .unwrap_or(0)
        },
        |diagnostics| diagnostics.retries,
    );
    let mut text_units = Vec::new();
    let mut saw_text = false;
    let mut tool_calls = Vec::new();

    for block in resp.content {
        match block {
            llm_runtime::ContentBlock::Text { text, .. } => {
                if first_text_only {
                    if !saw_text {
                        text_units.extend(text.encode_utf16());
                    }
                } else {
                    if separate_text_blocks && saw_text {
                        text_units.extend("\n\n".encode_utf16());
                    }
                    text_units.extend(text.encode_utf16());
                }
                saw_text = true;
            }
            llm_runtime::ContentBlock::TextJsUtf16 {
                utf16_code_units, ..
            } => {
                if first_text_only {
                    if !saw_text {
                        text_units.extend(utf16_code_units);
                    }
                } else {
                    if separate_text_blocks && saw_text {
                        text_units.extend("\n\n".encode_utf16());
                    }
                    text_units.extend(utf16_code_units);
                }
                saw_text = true;
            }
            llm_runtime::ContentBlock::ToolCall { id, name, input } => {
                let input = Utf16JsonProjection::parse(input.as_json_source())
                    .expect("SDK tool input is valid JSON source");
                tool_calls.push(
                    Utf16JsonProjection::object(vec![
                        ("id".into(), id.to_string().into()),
                        ("name".into(), name.into()),
                        ("input".into(), input),
                    ])
                    .expect("tool call projection is valid"),
                );
            }
            // Side queries ignore reasoning / server-tool / connector / advisor
            // / redacted-thinking blocks.
            llm_runtime::ContentBlock::ProviderContent { .. }
            | llm_runtime::ContentBlock::Reasoning { .. }
            | llm_runtime::ContentBlock::RedactedThinking { .. }
            | llm_runtime::ContentBlock::ServerToolUse { .. }
            | llm_runtime::ContentBlock::ConnectorText { .. }
            | llm_runtime::ContentBlock::AdvisorToolResult { .. }
            | llm_runtime::ContentBlock::Image { .. }
            | llm_runtime::ContentBlock::ImageUrl { .. }
            | llm_runtime::ContentBlock::Document { .. }
            | llm_runtime::ContentBlock::ToolResult { .. }
            // cache_edits is a request-only directive — never in a response.
            | llm_runtime::ContentBlock::CacheEdits { .. } => {}
        }
    }

    let text = (!text_units.is_empty()).then(|| {
        Utf16JsonProjection::root_string(String::from_utf16_lossy(&text_units), text_units.clone())
            .expect("display text matches its exact UTF-16 source")
    });
    let structured = if want_structured {
        Utf16JsonProjection::parse_utf16_json(&text_units).ok()
    } else {
        None
    };

    let usage = fork_cost_usage(&resp.usage);

    SideQueryResponse {
        text,
        structured,
        tool_calls,
        usage,
        stop_reason: resp.stop_reason,
        retry_count,
    }
}

fn fork_cost_usage(usage: &llm_runtime::ExecutionUsage) -> cost::Usage {
    let bt = usage.counts();
    cost::Usage {
        tokens: cost::TokenUsage {
            input: bt.input_tokens,
            output: bt.output_tokens.saturating_sub(bt.reasoning_tokens),
            cache_read: bt.cache_read_tokens,
            cache_write: bt
                .cache_write_tokens
                .saturating_sub(bt.cache_write_1h_tokens),
            cache_write_1h: bt.cache_write_1h_tokens,
            reasoning_output: bt.reasoning_tokens,
        },
        server_tool_use: None,
        speed: None,
    }
}

fn observe_fork_usage(observer: &crate::ForkedUsageObserver, usage: &llm_runtime::ExecutionUsage) {
    if usage.report.usage.is_some()
        && matches!(
            usage.report.state,
            llm_runtime::UsageState::Partial | llm_runtime::UsageState::Complete
        )
    {
        observer.observe(fork_cost_usage(usage));
    }
}

fn decode_fork_response(
    resp: llm_runtime::HistoryResponse,
    want_structured: bool,
    first_text_only: bool,
    separate_text_blocks: bool,
    compaction: bool,
) -> ForkedSideQueryResponse {
    let request_id = resp
        .provider_metadata
        .string_at("/llm_client/http_request_id");
    let non_streaming = resp
        .provider_metadata
        .bool_at("/llm_client/non_streaming_response")
        .unwrap_or(false);
    let assistant_content = crate::fork_response::translate_response_blocks(&resp.content);
    let final_answers = if compaction && non_streaming {
        responses_final_answers(&resp)
    } else {
        None
    };
    let single_assistant = non_streaming && final_answers.is_none();
    // Native streaming emits one assistant row per completed content block.
    // I(M) selects that row's first text block, so each text block is a distinct
    // candidate; candidates must never be concatenated before normalization.
    let mut candidates = final_answers.unwrap_or_else(|| {
        assistant_content
            .iter()
            .filter_map(source_text_candidate)
            .collect()
    });
    // Native's non-streaming fallback yields one assistant containing all
    // blocks; I(M) reads only its first text block in that transport branch.
    if single_assistant {
        candidates.truncate(1);
    }
    // Claude Code 2.1.318 lRe/uRe selects the last assistant with a summary,
    // falling back to the last text assistant. Streaming emits one such row
    // per completed text block. A Responses fallback can deliver separate
    // commentary and final-answer items in a single response.
    let compact_text = if compaction && !single_assistant {
        let summary_open = "<summary>".encode_utf16().collect::<Vec<_>>();
        candidates
            .iter()
            .rev()
            .find(|source| {
                source.string_units("").is_some_and(|units| {
                    units
                        .windows(summary_open.len())
                        .any(|part| part == summary_open.as_slice())
                })
            })
            .or_else(|| candidates.last())
            .and_then(trim_compact_candidate)
    } else {
        None
    };
    let mut response =
        decode_response(resp, want_structured, first_text_only, separate_text_blocks);
    if compaction && !single_assistant {
        response.text = compact_text;
    }
    ForkedSideQueryResponse {
        response,
        assistant_content,
        candidates,
        request_id,
    }
}

fn responses_final_answers(
    response: &llm_runtime::HistoryResponse,
) -> Option<Vec<Utf16JsonProjection>> {
    use lingxi_core::types::utf16_json::JsonValueView;
    let has_final_answer = response.content.iter().any(|block| {
        matches!(
            block,
            llm_runtime::ContentBlock::ProviderContent {
                protocol,
                value,
            } if protocol == "open_ai_responses"
                && value.string_at("/type").as_deref() == Some("responses_message_phase")
                && value.string_at("/phase").as_deref() == Some("final_answer")
        )
    });
    if !has_final_answer {
        return None;
    }

    // The provider response already retained the exact output array. Its item
    // boundaries survive even when an adjacent message omitted its phase.
    let output = response
        .provider_metadata
        .payload_at("/output")
        .and_then(|output| Utf16JsonProjection::parse(output.as_json_source()).ok());
    let mut answers = Vec::new();
    if let Some((_, messages)) = output
        .as_ref()
        .and_then(|output| output.at_pointer(""))
        .and_then(JsonValueView::array_entries)
    {
        for (_, message) in messages {
            if message.get_property("type").and_then(JsonValueView::as_str) != Some("message")
                || message
                    .get_property("phase")
                    .and_then(JsonValueView::as_str)
                    != Some("final_answer")
            {
                continue;
            }
            let Some((_, parts)) = message
                .get_property("content")
                .and_then(JsonValueView::array_entries)
            else {
                continue;
            };
            let units: Vec<u16> = parts
                .into_iter()
                .map(|(_, part)| part)
                .filter(|part| {
                    part.get_property("type").and_then(JsonValueView::as_str) == Some("output_text")
                })
                .filter_map(|part| {
                    part.get_property("text")
                        .and_then(JsonValueView::code_units)
                })
                .flatten()
                .copied()
                .collect();
            if let Ok(answer) =
                Utf16JsonProjection::root_string(String::from_utf16_lossy(&units), units)
            {
                answers.push(answer);
            }
        }
    }
    Some(answers)
}

fn trim_compact_candidate(source: &Utf16JsonProjection) -> Option<Utf16JsonProjection> {
    let units = source.string_units("")?;
    let whitespace = |unit: &u16| {
        char::from_u32(u32::from(*unit))
            .is_some_and(lingxi_core::host::effort::javascript_whitespace)
    };
    let start = units.iter().position(|unit| !whitespace(unit))?;
    let end = units.iter().rposition(|unit| !whitespace(unit))? + 1;
    let units = units[start..end].to_vec();
    Utf16JsonProjection::root_string(String::from_utf16_lossy(&units), units).ok()
}

fn source_text_candidate(block: &lingxi_core::types::ContentBlock) -> Option<Utf16JsonProjection> {
    match block {
        lingxi_core::types::ContentBlock::Text { text, .. } => {
            Some(Utf16JsonProjection::from(text.as_str()))
        }
        lingxi_core::types::ContentBlock::TextJsUtf16 {
            text,
            utf16_code_units,
            ..
        } => Utf16JsonProjection::root_string(text.clone(), utf16_code_units.clone()).ok(),
        _ => None,
    }
}

fn apply_native_side_query_prompt_context(
    request: &mut LlmRequest,
    context: Option<&crate::side_query::NativeSideQueryPromptContext>,
    query_source: &str,
) -> Result<(), LlmError> {
    // This is an explicit per-host Insights opt-in. Other side queries keep
    // their existing attribution-only behavior even if an API service has a
    // Native prefix configured for main-loop requests.
    if query_source != "insights" {
        return Ok(());
    }
    let Some(context) = context else {
        return Ok(());
    };
    let prompt_cache =
        request
            .execution
            .prompt_cache
            .as_mut()
            .ok_or_else(|| LlmError::InvalidRequest {
                message: "Insights Native prompt context requires a Session prompt-cache context"
                    .into(),
            })?;
    prompt_cache.native_system_prefix = Some((context.prefix.clone(), context.attribution.clone()));
    request
        .execution
        .include_native_system_identity_for_side_query = context.include_host_identity;
    Ok(())
}

/// Selection remains a best-effort, non-streaming side query. Only opt into
/// server-side JSON schema when the selected route and codec both support it.
/// The same projection must be used for estimation and dispatch.
fn apply_memory_selector_format(
    service: &ApiService,
    request: &mut LlmRequest,
    source: &crate::QuerySource,
    format: Option<&serde_json::Value>,
) -> Result<(), LlmError> {
    if source != &crate::QuerySource::MemorySelector {
        return Ok(());
    }
    let Some(schema) = format
        .filter(|format| format["type"] == "json_schema")
        .and_then(|format| format.get("schema"))
        .filter(|schema| schema.is_object())
    else {
        return Ok(());
    };
    if !request
        .execution
        .input_protocol
        .is_some_and(|protocol| protocol.encodes_response_format())
    {
        return Ok(());
    }
    let route = service
        .resolve_media_route(&request.input.model, request.profile.as_deref())?
        .main;
    if !route.capabilities.structured_output {
        return Ok(());
    }
    let format = lingxi_llm_client::protocol::OutputFormat::JsonSchema {
        name: "response".into(),
        schema: SdkJsonPayload::from_generated_value(schema).map_err(|error| {
            LlmError::InvalidRequest {
                message: format!("memory selector schema could not be encoded: {error}"),
            }
        })?,
        strict: true,
    };
    if let Some(profile) = request.execution.prompt_projection_profile.as_ref() {
        if !selector_codec_accepts_schema(profile, &route.request_model, &format) {
            return Ok(());
        }
    }
    request.input.output_format = format;
    Ok(())
}

// Some compatible routes support JSON objects but reject strict JSON schemas.
// Probe the SDK locally with a tiny input, without replaying private memory
// or spending another provider attempt. Claude route gates run at projection.
fn selector_codec_accepts_schema(
    profile: &lingxi_llm_client::protocol::ProviderProfile,
    model: &str,
    format: &lingxi_llm_client::protocol::OutputFormat,
) -> bool {
    use lingxi_llm_client::{
        protocol as wire, CodecContext, EncodeRequest, RequestMode, WireCodec,
    };
    let codec: &dyn WireCodec = match profile.protocol {
        ProtocolFamily::OpenAiChat => &lingxi_llm_client::OpenAiChatCodec,
        ProtocolFamily::OpenAiResponses => &lingxi_llm_client::OpenAiResponsesCodec,
        _ => return true,
    };
    let mut probe = wire::ChatRequest::new(model);
    probe
        .messages
        .push(wire::ConversationMessage::user_text("Return JSON."));
    probe.output_format = format.clone();
    codec
        .encoded_body_len(
            EncodeRequest::new(&probe),
            &CodecContext::new(profile, model, RequestMode::Complete),
        )
        .is_ok()
}

fn apply_exact_model_source(
    request: &mut llm_runtime::LlmRequest,
    model_source: Option<&Utf16JsonProjection>,
) -> Result<(), LlmError> {
    request.input.model_source = model_source
        .map(|source| {
            let units = source
                .string_units("")
                .ok_or_else(|| LlmError::InvalidRequest {
                    message: "model source must be a JSON string projection".into(),
                })?;
            Ok::<_, LlmError>(
                lingxi_llm_client::protocol::JsonPayload::string_from_utf16_code_units(&units),
            )
        })
        .transpose()?;
    Ok(())
}

// Only explicit, ordered effort levels can be lowered. Keep provider defaults,
// fixed modes, numeric budgets and mandatory selections intact.
fn compact_effort<'a>(parent: &'a str, controls: &llm_runtime::ReasoningControlSpec) -> &'a str {
    let levels = lingxi_core::host::effort::LEVELS;
    let Some(rank) = levels.iter().position(|level| *level == parent) else {
        return parent;
    };
    levels[..rank]
        .iter()
        .copied()
        .find(|level| controls.supports(&llm_runtime::ReasoningSelection::Level((*level).into())))
        .unwrap_or(parent)
}

impl ProviderSideQueryClient {
    async fn query_fork_with_admission(
        &self,
        request: SideQueryRequest,
        options: ForkedSideQueryOptions,
        admission: Option<llm_runtime::RequestDispatchAdmission>,
    ) -> Result<ForkedSideQueryResponse, SideQueryError> {
        let prompt_suggestion =
            request.query_source == crate::purposes::QuerySource::PromptSuggestion;
        let compaction = request.query_source == crate::purposes::QuerySource::Compaction;
        let first_text_only = prompt_suggestion
            || request.query_source == crate::purposes::QuerySource::Compaction
            || request.query_source.as_str() == "agent_classifier";
        let separate_text_blocks = matches!(
            &request.query_source,
            crate::purposes::QuerySource::Custom(source) if source == "side_question"
        );
        if let ProviderSideQueryBackend::Session(service) = &self.backend {
            return service
                .with_account_call_snapshot(Box::pin(async {
                    let wants_structured = request.output_format.is_some();
                    let query_source = request.query_source.as_str();
                    let native_prompt_context = request.native_prompt_context.clone();
                    let system_prompt = request.system_prompt.clone();
                    let model_source = request.model_source.clone();
                    let summary_id = request
                        .messages
                        .last()
                        .map(lingxi_core::types::ConversationMessage::id);
                    let mut effort = request.effort;
                    let streaming_compaction = if compaction {
                        let route = service
                            .resolve_media_route(&request.model, request.profile.as_deref())?
                            .main;
                        if let Some(serde_json::Value::String(parent)) = &mut effort {
                            if let Some(selected) =
                                service.model_listings().into_iter().find(|entry| {
                                    entry.profile_name == route.profile_name
                                        && entry.request_model == route.request_model
                                        && entry.display_model == route.display_model
                                })
                            {
                                *parent = compact_effort(parent, &selected.reasoning).to_owned();
                            }
                        }
                        route.capabilities.streaming
                    } else {
                        false
                    };
                    let mut canonical = service.build_side_query_request_with_thinking(
                        &request.model,
                        request.profile.as_deref(),
                        system_prompt.as_ref(),
                        request.system_prompt_input.as_ref(),
                        false,
                        request.messages,
                        request.tools,
                        // Fork compaction resolves the parent's ordinary output
                        // budget; other side queries carry their explicit cap.
                        request.max_tokens,
                        convert_tool_choice(request.tool_choice.as_ref()),
                        request.stop_sequences,
                        if prompt_suggestion {
                            Some(service.thinking()?)
                        } else {
                            request.thinking
                        },
                        effort,
                        request.temperature,
                        Some(query_source),
                        request.typed_attachment_ids,
                        request.task_deliveries,
                    )?;
                    apply_exact_model_source(&mut canonical, model_source.as_ref())?;
                    apply_memory_selector_format(
                        service,
                        &mut canonical,
                        &request.query_source,
                        request.output_format.as_ref(),
                    )?;
                    canonical.execution.enable_prompt_caching = Some(request.enable_prompt_caching);
                    canonical.execution.model_attempt = request.model_attempt;
                    // Insights has no per-call override. Its retry budget comes from
                    // the service, while other callers may explicitly forbid retries.
                    canonical.execution.side_query_max_retries =
                        (query_source != "insights").then_some(request.max_retries);
                    canonical.execution.api_attempts_left = request.api_attempts_left;
                    canonical.execution.request_usage_observer =
                        options.usage_observer.clone().map(|observer| {
                            llm_runtime::RequestUsageObserver::new(move |usage| {
                                observe_fork_usage(&observer, usage)
                            })
                        });
                    canonical
                        .execution
                        .set_request_dispatch_admission(admission);
                    canonical.execution.fork_point_message_id = options.fork_point_message_id;
                    if compaction {
                        if let Ok(Some(mut scalar)) = SDK_MANUAL_SOURCES.try_with(Clone::clone) {
                            scalar.extend(summary_id);
                            canonical.execution.scalar_user_content_ids = scalar;
                            canonical.execution.sdk_manual_compaction = true;
                        }
                    }
                    let explicit_system_blocks = options.system_blocks.is_some();
                    if let Some(system_blocks) = options.system_blocks {
                        // The utility caller supplied its complete system wire shape.
                        // Do not reclassify/cache-join it as a main conversation prompt.
                        let family = canonical.execution.input_protocol.ok_or_else(|| {
                            LlmError::InvalidRequest {
                                message: "side-query protocol was not resolved".into(),
                            }
                        })?;
                        let (system_input, _) = llm_runtime::convert::history_input(
                            &request.model,
                            &[],
                            &system_blocks,
                            &[],
                            family,
                        )?;
                        canonical.input.system = system_input.system;
                        canonical.input.prompt_cache = system_input.prompt_cache;
                        if query_source == "agent_classifier" {
                            canonical.execution.classifier_system_blocks = true;
                        } else {
                            canonical.execution.prompt_cache = None;
                        }
                    }
                    if !explicit_system_blocks {
                        apply_native_side_query_prompt_context(
                            &mut canonical,
                            native_prompt_context.as_ref(),
                            query_source,
                        )?;
                    }
                    let resp = if prompt_suggestion || streaming_compaction {
                        // Native I -> runForkedAgent -> query uses the main streaming
                        // request policy, with auxiliary ownership and no transcript writes.
                        canonical.execution.anthropic_request_kind = Default::default(); // Main
                        canonical.execution.isolated_query = true;
                        collect_completed_response_with_observer(
                            service.stream_request(canonical).await?,
                            options.usage_observer.clone(),
                        )
                        .await?
                    } else {
                        service.execute_side_query_request(canonical).await?
                    };
                    Ok(decode_fork_response(
                        resp,
                        wants_structured,
                        first_text_only,
                        separate_text_blocks,
                        compaction,
                    ))
                }))
                .await;
        }

        let ProviderSideQueryBackend::Direct { client, transport } = &self.backend else {
            unreachable!("session backend returned above")
        };
        if options.usage_observer.is_some() {
            return Err(SideQueryError::InvalidResponse(
                "usage observation requires a session-bound side-query client".into(),
            ));
        }
        if request.model_attempt.is_some() {
            return Err(LlmError::InvalidRequest {
                message: "registered side query requires session accounting hooks".into(),
            }
            .into());
        }

        // Build the LlmRequest from the SideQueryRequest DTO.
        let system = match options.system_blocks {
            Some(blocks) => blocks,
            None => system_blocks_from_source(
                request.system_prompt.as_ref(),
                request.system_prompt_input.as_ref(),
            )?,
        };

        // Convert lingxi_core::types::ConversationMessage → llm_runtime::Message.
        // We inline a minimal conversion here so sidequery does not need to
        // depend on `agent` (which depends back on sidequery — a cycle).
        let messages_source_ids = request
            .messages
            .iter()
            .map(|message| message.id())
            .collect();
        let messages = convert_messages(request.messages)?;

        let tools = request.tools;

        // thinking (cc 2.1.198): a `Some` session config resolves through the
        // SAME `reasoning_for_request` rules `ApiService::build_request`
        // applies to every main-loop/subagent request (adaptive vs fixed
        // budget, model predicates, env kill switches, max_tokens-1 clamp) —
        // the compaction fork call therefore inherits the session's
        // extended-thinking config. `None` (all utility callers) keeps the
        // wire byte-identical to before (no `thinking` field).
        let reasoning = request.thinking.and_then(|t| {
            llm_runtime::model::thinking::reasoning_for_request(
                t,
                &request.model,
                request.max_tokens,
            )
        });

        let query_source = request.query_source.as_str().to_string();
        let family = client.protocol_for_model(&request.model, request.profile.as_deref())?;
        let (input, overrides) = llm_runtime::computer::without_computer_request(|| {
            llm_runtime::convert::history_input(&request.model, &messages, &system, &tools, family)
        })?;
        let mut llm_req = LlmRequest {
            input,
            profile: request.profile,
            stream: false,
            execution: {
                let mut context = llm_runtime::ExecutionContext::default();
                context.input_protocol = Some(family);
                context.capture_retry_count = true;
                context.query_source = Some(query_source);
                context.api_attempts_left = request.api_attempts_left;
                context.message_json_string_overrides = overrides;
                context
            },
        };
        llm_req.execution.request_message_source_ids = messages_source_ids;
        llm_req.execution.set_request_dispatch_admission(admission);
        llm_req.set_tool_choice(convert_tool_choice(request.tool_choice.as_ref()));
        llm_req.input.stop_sequences = request.stop_sequences;
        llm_req.input.max_tokens = request.max_tokens;
        llm_req.input.temperature = request.temperature;
        llm_req.set_reasoning(reasoning);
        llm_req.set_effort(request.effort)?;

        // Dispatch directly through the shared SDK transport.

        let resp = llm_runtime::HistoryResponse::from_model(
            client.execute(&llm_req, transport.clone()).await?,
            family,
        )?;

        Ok(decode_fork_response(
            resp,
            request.output_format.is_some(),
            first_text_only,
            separate_text_blocks,
            compaction,
        ))
    }
}

#[async_trait]
impl SideQueryClient for ProviderSideQueryClient {
    fn estimate_request(
        &self,
        request: CanonicalSideQueryRequest,
    ) -> Result<SideQueryEstimate, SideQueryError> {
        match (&self.backend, request) {
            (
                ProviderSideQueryBackend::Session(service),
                CanonicalSideQueryRequest::Plain(request),
            ) => {
                let query_source = request.query_source.as_str();
                let system_prompt = request.system_prompt.clone();
                let model_source = request.model_source.clone();
                let mut canonical = service.build_side_query_request_with_thinking(
                    &request.model,
                    request.profile.as_deref(),
                    system_prompt.as_ref(),
                    request.system_prompt_input.as_ref(),
                    false,
                    request.messages,
                    request.tools,
                    request.max_tokens,
                    convert_tool_choice(request.tool_choice.as_ref()),
                    request.stop_sequences,
                    request.thinking,
                    request.effort,
                    request.temperature,
                    Some(query_source),
                    request.typed_attachment_ids,
                    request.task_deliveries,
                )?;
                apply_exact_model_source(&mut canonical, model_source.as_ref())?;
                apply_memory_selector_format(
                    service,
                    &mut canonical,
                    &request.query_source,
                    request.output_format.as_ref(),
                )?;
                canonical.execution.enable_prompt_caching = Some(request.enable_prompt_caching);
                apply_native_side_query_prompt_context(
                    &mut canonical,
                    request.native_prompt_context.as_ref(),
                    query_source,
                )?;
                estimate_canonical_request(service, canonical)
            }
            (
                ProviderSideQueryBackend::Session(service),
                CanonicalSideQueryRequest::Strict(request),
            ) => {
                let query_source = request.query_source.as_str();
                let temperature = temperature_for_capable_model(
                    &service.model_listings(),
                    request.profile.as_deref(),
                    &request.model,
                    request.temperature,
                );
                let system_prompt = request
                    .system_prompt
                    .as_deref()
                    .map(Utf16JsonProjection::from);
                let canonical = service.build_json_schema_request_with_thinking(
                    &request.model,
                    request.profile.as_deref(),
                    system_prompt.as_ref(),
                    None,
                    request.messages,
                    request.schema,
                    request.max_tokens,
                    None,
                    None,
                    temperature,
                    Some(query_source),
                )?;
                estimate_canonical_request(service, canonical)
            }
            (_, request) => {
                let serialized_bytes = match request {
                    CanonicalSideQueryRequest::Plain(request) => {
                        crate::side_query::serialized_size(&request)
                    }
                    CanonicalSideQueryRequest::Strict(request) => {
                        crate::side_query::serialized_size(&request)
                    }
                }?;
                Ok(SideQueryEstimate {
                    serialized_bytes,
                    input_tokens: llm_runtime::model::count_tokens::approximate_tokens_for_bytes(
                        serialized_bytes,
                    ),
                })
            }
        }
    }

    async fn query(&self, request: SideQueryRequest) -> Result<SideQueryResponse, SideQueryError> {
        Ok(self
            .query_fork(request, ForkedSideQueryOptions::default())
            .await?
            .response)
    }

    async fn query_with_dispatch_admission(
        &self,
        request: SideQueryRequest,
        admission: llm_runtime::RequestDispatchAdmission,
    ) -> Result<SideQueryResponse, SideQueryError> {
        Ok(self
            .query_fork_with_admission(request, ForkedSideQueryOptions::default(), Some(admission))
            .await?
            .response)
    }

    async fn query_with_dispatch_admission_and_usage_observer(
        &self,
        request: SideQueryRequest,
        admission: llm_runtime::RequestDispatchAdmission,
        observer: crate::side_query::ForkedUsageObserver,
    ) -> Result<SideQueryResponse, SideQueryError> {
        if matches!(&self.backend, ProviderSideQueryBackend::Direct { .. }) {
            return Err(SideQueryError::InvalidResponse(
                "usage observation requires a session-bound side-query client".into(),
            ));
        }
        Ok(self
            .query_fork_with_admission(
                request,
                ForkedSideQueryOptions {
                    usage_observer: Some(observer),
                    ..Default::default()
                },
                Some(admission),
            )
            .await?
            .response)
    }

    async fn query_fork(
        &self,
        request: SideQueryRequest,
        options: ForkedSideQueryOptions,
    ) -> Result<ForkedSideQueryResponse, SideQueryError> {
        self.query_fork_with_admission(request, options, None).await
    }

    async fn query_json_schema(
        &self,
        request: crate::side_query::StrictStructuredQueryRequest,
    ) -> Result<crate::side_query::StrictStructuredQueryResponse, SideQueryError> {
        let model = request.model.clone();
        let profile = request.profile.clone();
        let resp = match &self.backend {
            ProviderSideQueryBackend::Session(service) => {
                service
                    .with_account_call_snapshot(Box::pin(async {
                        let query_source = request.query_source.as_str().to_string();
                        let system_prompt = request
                            .system_prompt
                            .as_deref()
                            .map(Utf16JsonProjection::from);
                        // Round-3 review finding 4: an explicit `temperature`
                        // override (e.g. the fusion analyst's hard `Some(0.0)`) used
                        // to be silently dropped by the old 7-arg `stream_json_schema`
                        // this backend called; now that it reaches the wire
                        // verbatim, it must be withheld from a model whose own
                        // vendored capability row says temperature control is
                        // unsupported — see `temperature_for_capable_model`.
                        let temperature = temperature_for_capable_model(
                            &service.model_listings(),
                            request.profile.as_deref(),
                            &request.model,
                            request.temperature,
                        );
                        // F003 round 2: route through the `_with_thinking` sibling
                        // so an explicit `temperature` override is never sent
                        // alongside a session-derived `thinking` block —
                        // `StrictStructuredQueryRequest` has no thinking field of
                        // its own, so `None` here means the same "no reasoning
                        // field at all" that `SideQueryRequest{thinking: None}`
                        // already means for the non-strict path above.
                        let mut canonical = service
                            .build_json_schema_request_with_thinking(
                                &request.model,
                                request.profile.as_deref(),
                                system_prompt.as_ref(),
                                None,
                                request.messages,
                                request.schema,
                                request.max_tokens,
                                (query_source == "session_title")
                                    .then(|| serde_json::json!("medium")),
                                None,
                                temperature,
                                Some(query_source.as_str()),
                            )
                            .map_err(map_structured_llm_error)?;
                        canonical.execution.enable_prompt_caching = Some(false);
                        canonical.execution.model_attempt = request.model_attempt;
                        if query_source == "session_title" {
                            // This is a streamed Messages call with CLI envelope
                            // ordering. Keep it off the main conversation lease.
                            canonical.execution.anthropic_request_kind = Default::default();
                            canonical.execution.isolated_query = true;
                            canonical.execution.side_query_max_retries = Some(0);
                        }
                        if canonical.stream {
                            let stream = service
                                .stream_request(canonical)
                                .await
                                .map_err(map_structured_llm_error)?;
                            collect_completed_response(stream).await
                        } else {
                            service
                                .execute_side_query_request(canonical)
                                .await
                                .map_err(map_structured_llm_error)
                        }
                    }))
                    .await?
            }
            ProviderSideQueryBackend::Direct { client, transport } => {
                if request.model_attempt.is_some() {
                    return Err(map_structured_llm_error(LlmError::InvalidRequest {
                        message: "registered side query requires session accounting hooks".into(),
                    }));
                }
                let system_prompt = request
                    .system_prompt
                    .as_deref()
                    .map(Utf16JsonProjection::from);
                let system = system_blocks_from_source(system_prompt.as_ref(), None)
                    .map_err(map_structured_llm_error)?;
                let messages = convert_messages(request.messages)?;
                // Same capability gate as the Session arm above, sourced
                // from this client's own registry.
                let temperature = temperature_for_capable_model(
                    &client.available_models(),
                    request.profile.as_deref(),
                    &request.model,
                    request.temperature,
                );
                let family = client
                    .protocol_for_model(&request.model, request.profile.as_deref())
                    .map_err(map_structured_llm_error)?;
                let (input, overrides) = llm_runtime::computer::without_computer_request(|| {
                    llm_runtime::convert::history_input(
                        &request.model,
                        &messages,
                        &system,
                        &[],
                        family,
                    )
                })
                .map_err(map_structured_llm_error)?;
                let mut llm_req = LlmRequest {
                    input,
                    profile: request.profile,
                    stream: false,
                    execution: {
                        let mut context = llm_runtime::ExecutionContext::default();
                        context.input_protocol = Some(family);
                        context.capture_retry_count = true;
                        context.query_source = Some(request.query_source.as_str().to_string());
                        context.message_json_string_overrides = overrides;
                        context
                    },
                };
                llm_req.execution.enable_prompt_caching = Some(false);
                llm_req.input.max_tokens = request.max_tokens;
                llm_req.input.temperature = temperature;
                llm_req.input.output_format =
                    llm_runtime::services::sdk::protocol::OutputFormat::JsonSchema {
                        name: "response".into(),
                        schema:
                            llm_runtime::services::sdk::protocol::JsonPayload::from_generated_value(
                                &request.schema,
                            )
                            .map_err(|error| {
                                LlmError::InvalidRequest {
                                    message: format!(
                                        "JSON schema could not be encoded as source: {error}"
                                    ),
                                }
                            })?,
                        strict: true,
                    };
                llm_runtime::HistoryResponse::from_model(
                    client
                        .execute(&llm_req, transport.clone())
                        .await
                        .map_err(map_structured_llm_error)?,
                    family,
                )
                .map_err(map_structured_llm_error)?
            }
        };
        let request_id = (!resp.id.is_empty()).then(|| resp.id.clone());
        let decoded = decode_response(resp, true, false, false);
        let Some(value) = decoded.structured else {
            return Err(SideQueryError::InvalidResponse(
                "structured output was not valid JSON".into(),
            ));
        };
        let source = value
            .to_json_string()
            .map_err(|error| SideQueryError::InvalidResponse(error.to_string()))?;
        let value = serde_json::from_str(&source).map_err(|error| {
            SideQueryError::InvalidResponse(format!(
                "structured output was not valid JSON: {error}"
            ))
        })?;
        Ok(crate::side_query::StrictStructuredQueryResponse {
            value,
            usage: decoded.usage,
            model,
            profile,
            request_id,
            retry_count: decoded.retry_count,
        })
    }

    fn last_retry_count(&self) -> u32 {
        match &self.backend {
            ProviderSideQueryBackend::Session(service) => service.last_retry_count(),
            ProviderSideQueryBackend::Direct { .. } => 0,
        }
    }

    fn has_canonical_estimator(&self) -> bool {
        matches!(&self.backend, ProviderSideQueryBackend::Session(_))
    }
}

fn estimate_canonical_request(
    service: &ApiService,
    request: LlmRequest,
) -> Result<SideQueryEstimate, SideQueryError> {
    let serialized_bytes = crate::side_query::serialized_size(&request)?;
    Ok(SideQueryEstimate {
        serialized_bytes,
        input_tokens: service.estimate_input_tokens(&request)?,
    })
}

/// Round-3 review finding 4: whether the vendored catalog data reachable
/// from this client explicitly marks `(profile, model)` as NOT accepting a
/// `temperature` parameter — `models.dev`'s `temperature` bit, already
/// surfaced on every configured model's listing as
/// `ModelListing.metadata.temperature_control == Some(false)` (see
/// `llm_runtime::catalog::map::to_metadata`, consumed identically by the
/// client-facing `/model` picker). `profile: None` matches any listing with
/// the given `request_model`; every `StrictStructuredQueryRequest` built in
/// this codebase carries an explicit profile (the Fusion analyst always
/// does), so that branch only matters for a hypothetical profile-less
/// caller. A model with no listing, or an unset/`true` bit, is unaffected.
fn model_rejects_temperature(
    listings: &[llm_runtime::ModelListing],
    profile: Option<&str>,
    model: &str,
) -> bool {
    listings.iter().any(|listing| {
        let profile_matches = match profile {
            Some(p) => listing.profile_name == p,
            None => true,
        };
        profile_matches
            && listing.request_model == model
            && listing.metadata.temperature_control == Some(false)
    })
}

/// Withhold an explicit `temperature` override from a model whose own
/// vendored capability row says temperature control is unsupported —
/// otherwise the provider rejects the whole call (no retry, see
/// `analyze`'s doc comment in the fusion crate), after every panel has
/// already been billed. A `None` temperature (the common case outside the
/// Fusion analyst) is returned unchanged regardless of capability, since
/// there is nothing to withhold.
fn temperature_for_capable_model(
    listings: &[llm_runtime::ModelListing],
    profile: Option<&str>,
    model: &str,
    temperature: Option<f32>,
) -> Option<f32> {
    if temperature.is_some() && model_rejects_temperature(listings, profile, model) {
        None
    } else {
        temperature
    }
}

// ── Inline message/tool conversion (no dep on `agent` crate) ─────────────────

fn map_structured_llm_error(err: llm_runtime::LlmError) -> SideQueryError {
    let message = err.classification_source().to_string().to_ascii_lowercase();
    let provider = err.provider_message().unwrap_or("").to_ascii_lowercase();
    if message.contains("json schema")
        || message.contains("structured output")
        || message.contains("response_format")
        || provider.contains("json schema")
        || provider.contains("structured output")
    {
        return SideQueryError::StructuredOutputUnsupported;
    }
    SideQueryError::Api(err)
}

/// Drive a `query_json_schema` event stream to its final [`llm_runtime::HistoryResponse`].
///
/// F003: this previously scanned for an [`llm_runtime::HistoryEvent::Completed`]
/// event by hand — but the Anthropic codec (the provider every real Fusion
/// analyst call over the Session backend uses) never emits `Completed`; a
/// normal stream ends `MessageStart` → `ContentBlockStart/Delta/Stop` →
/// `MessageDelta` → `MessageStop`, with `Completed` reserved for providers
/// (OpenAI Responses) that deliver one fully-assembled event. The hand-rolled
/// scan therefore ran off the end of every real Anthropic stream and always
/// returned this function's own `InvalidResponse` — the analyst call was
/// unreachable end-to-end regardless of the schema/prompt. Delegate to the
/// shared [`llm_runtime::stream_accumulator::accumulate_stream_salvaging`]
/// instead, which assembles the response from `MessageStop` (or `Completed`,
/// when a provider does send it) the same way every other streaming call in
/// the codebase does.
async fn collect_completed_response(
    stream: impl futures_util::Stream<Item = Result<llm_runtime::HistoryEvent, llm_runtime::LlmError>>
        + Send
        + 'static,
) -> Result<llm_runtime::HistoryResponse, SideQueryError> {
    collect_completed_response_with_observer(stream, None).await
}

async fn collect_completed_response_with_observer(
    stream: impl futures_util::Stream<Item = Result<llm_runtime::HistoryEvent, llm_runtime::LlmError>>
        + Send
        + 'static,
    observer: Option<crate::side_query::ForkedUsageObserver>,
) -> Result<llm_runtime::HistoryResponse, SideQueryError> {
    use futures_util::StreamExt;
    let stream = stream.inspect(move |event| {
        let (Some(observer), Ok(event)) = (&observer, event) else {
            return;
        };
        let usage = match event {
            llm_runtime::HistoryEvent::MessageStart { response }
            | llm_runtime::HistoryEvent::Completed { response } => Some(&response.usage),
            llm_runtime::HistoryEvent::MessageDelta { usage, .. } => usage.as_ref(),
            _ => None,
        };
        if let Some(usage) = usage {
            observe_fork_usage(observer, usage);
        }
    });
    llm_runtime::stream_accumulator::accumulate_stream_salvaging(Box::pin(stream))
        .await
        .map_err(|(_partial_content, err)| map_structured_llm_error(err))
}

fn convert_messages(
    messages: Vec<lingxi_core::types::ConversationMessage>,
) -> Result<Vec<llm_runtime::Message>, llm_runtime::LlmError> {
    messages.into_iter().map(convert_one_message).collect()
}

type SdkJsonPayload = llm_runtime::services::sdk::protocol::JsonPayload;

fn source_payload(value: Utf16JsonProjection) -> Result<SdkJsonPayload, llm_runtime::LlmError> {
    let source = value
        .to_json_string()
        .map_err(|error| llm_runtime::LlmError::InvalidRequest {
            message: format!("source JSON could not be encoded: {error}"),
        })?;
    SdkJsonPayload::parse(&source).map_err(|error| llm_runtime::LlmError::InvalidRequest {
        message: format!("source JSON could not be parsed by the SDK: {error}"),
    })
}

fn source_citations(
    citations: Option<Option<Utf16JsonProjection>>,
) -> Result<Option<Option<SdkJsonPayload>>, llm_runtime::LlmError> {
    citations
        .map(|citations| citations.map(source_payload).transpose())
        .transpose()
}

fn convert_one_message(
    msg: lingxi_core::types::ConversationMessage,
) -> Result<llm_runtime::Message, llm_runtime::LlmError> {
    match msg {
        lingxi_core::types::ConversationMessage::User { content, .. } => Ok(llm_runtime::Message { api_output_config: None,
            role: "user".to_string(),
            content: content
                .into_iter()
                .map(convert_content_block)
                .collect::<Result<Vec<_>, _>>()?,
        }),
        lingxi_core::types::ConversationMessage::Assistant { content, .. } => Ok(llm_runtime::Message { api_output_config: None,
            role: "assistant".to_string(),
            content: content
                .into_iter()
                .map(convert_content_block)
                .collect::<Result<Vec<_>, _>>()?,
        }),
        lingxi_core::types::ConversationMessage::System { .. } => Err(llm_runtime::LlmError::InvalidRequest {
            message:
                "System messages must not appear in the messages vec; pass them via system_prompt"
                    .to_string(),
        }),
    }
}

fn convert_content_block(
    block: lingxi_core::types::ContentBlock,
) -> Result<llm_runtime::ContentBlock, llm_runtime::LlmError> {
    match block {
        lingxi_core::types::ContentBlock::ProviderContent { protocol, value } => {
            Ok(llm_runtime::ContentBlock::ProviderContent {
                protocol,
                value: source_payload(value)?,
            })
        }
        lingxi_core::types::ContentBlock::Text { text, citations } => {
            Ok(llm_runtime::ContentBlock::Text {
                text,
                citations: source_citations(citations)?,
                cache_control: None,
            })
        }
        lingxi_core::types::ContentBlock::TextJsUtf16 {
            text,
            utf16_code_units,
            citations,
        } => Ok(llm_runtime::ContentBlock::TextJsUtf16 {
            text,
            utf16_code_units,
            citations: source_citations(citations)?,
            cache_control: None,
        }),
        lingxi_core::types::ContentBlock::ToolUse {
            id,
            name,
            input,
            provider_id,
            ..
        } => Ok(llm_runtime::ContentBlock::ToolCall {
            // Replay the verbatim provider id when preserved (see agent::convert).
            id: provider_id.unwrap_or_else(|| id.to_string()),
            name,
            input: source_payload(input)?,
        }),
        lingxi_core::types::ContentBlock::ToolResult {
            tool_use_id,
            content,
            is_error,
            provider_tool_use_id,
            content_blocks,
        } => {
            let output = source_payload(content_blocks.unwrap_or(content))?;
            Ok(llm_runtime::ContentBlock::ToolResult {
                tool_call_id: provider_tool_use_id.unwrap_or_else(|| tool_use_id.to_string()),
                output,
                is_error,
                cache_control: None,
                cache_reference: None,
            })
        }
        lingxi_core::types::ContentBlock::Thinking {
            thinking,
            signature,
        } => Ok(llm_runtime::ContentBlock::Reasoning {
            text: thinking,
            signature,
        }),
        lingxi_core::types::ContentBlock::Image { source } => convert_image(source),
        lingxi_core::types::ContentBlock::Document { source } => convert_document(source),
        lingxi_core::types::ContentBlock::MediaAnalysis { analysis } => {
            Ok(llm_runtime::ContentBlock::Text {
                text: render_media_analysis(&analysis),
                cache_control: None,
                citations: None,
            })
        }
        // Low-frequency server-side blocks: replayed verbatim into the request
        // so the provider round-trips them (see agent::convert::convert_block).
        lingxi_core::types::ContentBlock::RedactedThinking { data } => {
            Ok(llm_runtime::ContentBlock::RedactedThinking { data })
        }
        lingxi_core::types::ContentBlock::ServerToolUse { id, name, input } => {
            Ok(llm_runtime::ContentBlock::ServerToolUse {
                id,
                name,
                input: source_payload(input)?,
            })
        }
        lingxi_core::types::ContentBlock::ConnectorText {
            connector_text,
            signature,
        } => Ok(llm_runtime::ContentBlock::ConnectorText {
            connector_text,
            signature,
        }),
        lingxi_core::types::ContentBlock::AdvisorToolResult {
            tool_use_id,
            content,
            is_error,
        } => Ok(llm_runtime::ContentBlock::AdvisorToolResult {
            tool_use_id,
            content: source_payload(content)?,
            is_error,
        }),
    }
}

fn convert_image(
    source: lingxi_core::types::ImageSource,
) -> Result<llm_runtime::ContentBlock, llm_runtime::LlmError> {
    match source {
        lingxi_core::types::ImageSource::Base64 { media_type, data } => {
            use base64::Engine as _;
            let bytes = base64::engine::general_purpose::STANDARD
                .decode(&data)
                .map_err(|e| llm_runtime::LlmError::InvalidRequest {
                    message: format!("Image base64 decode failed: {e}"),
                })?;
            Ok(llm_runtime::ContentBlock::Image { media_type, bytes })
        }
        lingxi_core::types::ImageSource::Url { url } => {
            Ok(llm_runtime::ContentBlock::ImageUrl { url })
        }
    }
}

fn convert_document(
    source: lingxi_core::types::DocumentSource,
) -> Result<llm_runtime::ContentBlock, llm_runtime::LlmError> {
    match source {
        lingxi_core::types::DocumentSource::Base64 { media_type, data } => {
            use base64::Engine as _;
            let bytes = base64::engine::general_purpose::STANDARD
                .decode(&data)
                .map_err(|e| llm_runtime::LlmError::InvalidRequest {
                    message: format!("Document base64 decode failed: {e}"),
                })?;
            Ok(llm_runtime::ContentBlock::Document { media_type, bytes })
        }
    }
}

fn render_media_analysis(analysis: &MediaAnalysis) -> String {
    format!(
        "[Media analysis sidecar]\n{}",
        serde_json::to_string(analysis).unwrap_or_else(|_| "{}".to_string())
    )
}

/// Map the DTO's JSON `tool_choice` to [`llm_runtime::ToolChoice`]. Accepts the
/// Anthropic wire shapes: `{"type":"auto"}`, `{"type":"any"}`,
/// `{"type":"none"}`, `{"type":"tool","name":N}`. Unknown / absent ⇒ `None`
/// (provider default), so the memory selector that passes `None` is unchanged.
fn convert_tool_choice(choice: Option<&serde_json::Value>) -> Option<llm_runtime::ToolChoice> {
    let ty = choice?.get("type").and_then(serde_json::Value::as_str)?;
    match ty {
        "auto" => Some(llm_runtime::ToolChoice::Auto),
        "none" => Some(llm_runtime::ToolChoice::None),
        "any" | "required" => Some(llm_runtime::ToolChoice::Required),
        "tool" => choice?
            .get("name")
            .and_then(serde_json::Value::as_str)
            .map(|name| llm_runtime::ToolChoice::Tool { name: name.into() }),
        _ => None,
    }
}

#[cfg(test)]
#[path = "computer_scope_tests.rs"]
mod computer_scope_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::purposes::QuerySource;
    use lingxi_core::types::{ConversationMessage, MessageId};
    use std::sync::Mutex;

    #[test]
    fn fork_text_candidate_keeps_lone_surrogate_source_units() {
        let units = vec![b'R' as u16, 0xd800, b'!'.into()];
        let block = lingxi_core::types::ContentBlock::TextJsUtf16 {
            text: String::from_utf16_lossy(&units),
            utf16_code_units: units.clone(),
            citations: None,
        };
        let candidate = source_text_candidate(&block).expect("assistant text candidate");
        assert_eq!(candidate.string_units(""), Some(units));
    }

    /// Minimal in-process [`HttpTransport`] that returns a single scripted
    /// 200 body. Kept local so the sidequery crate needs no extra
    /// dev-dependency (mirrors the `OneShot` template in `platform-api/src/http.rs`).
    struct StubTransport {
        status: u16,
        body: String,
        received: Mutex<Vec<HttpRequest>>,
    }

    impl StubTransport {
        fn new(body: impl Into<String>) -> Self {
            Self {
                status: 200,
                body: body.into(),
                received: Mutex::new(Vec::new()),
            }
        }
    }

    #[async_trait]
    impl HttpTransport for StubTransport {
        async fn request(&self, req: HttpRequest) -> Result<HttpResponse, HttpError> {
            self.received.lock().unwrap().push(req);
            Ok(HttpResponse {
                status: self.status,
                headers: vec![],
                body: self.body.clone(),
                body_bytes: Vec::new(),
            })
        }

        async fn stream_sse(&self, _req: HttpRequest) -> Result<SseStream, HttpError> {
            Err(HttpError::InvalidRequest(
                "sse not used in side query".into(),
            ))
        }
    }
    llm_runtime::impl_http_fixture_transport!(StubTransport);

    fn req(output_format: Option<serde_json::Value>) -> SideQueryRequest {
        SideQueryRequest {
            enable_prompt_caching: false,
            model_attempt: None,
            api_attempts_left: None,
            native_prompt_context: None,
            model: "claude-haiku-4-5".into(),
            model_source: None,
            profile: None,
            system_prompt: Some("system".into()),
            system_prompt_input: None,
            typed_attachment_ids: std::collections::HashSet::new(),
            task_deliveries: std::collections::HashMap::new(),
            messages: vec![ConversationMessage::user(MessageId::new(), "hi".into())],
            tools: vec![],
            tool_choice: None,
            output_format,
            max_tokens: Some(1024),
            max_retries: 2,
            temperature: Some(0.0),
            thinking: None,
            effort: None,
            stop_sequences: vec![],
            query_source: QuerySource::MemorySelector,
            skip_system_prompt_prefix: false,
        }
    }

    fn deepseek_session_client(transport: Arc<StubTransport>) -> ProviderSideQueryClient {
        let mut provider = llm_runtime::builtin_presets()
            .providers
            .into_iter()
            .find(|provider| {
                provider.profile_name == "deepseek"
                    && provider.protocol == ProtocolFamily::OpenAiChat
            })
            .expect("the built-in DeepSeek Chat profile exists");
        provider.base_url = "https://deepseek.invalid".into();
        provider.auth = AuthStrategy::ApiKey;
        provider.credential = CredentialConfig::Static {
            id: "deepseek-side-query-test".into(),
        };
        provider.connection = Default::default();
        let client = ModelRuntime::from_config(ClientConfig {
            providers: vec![provider],
        })
        .expect("DeepSeek test client config")
        .with_credential_provider(Arc::new(StaticCredentialProvider::new(Credential::ApiKey(
            "dummy-no-network-test-key".into(),
        ))));
        let service = llm_runtime::ApiService::new(
            Arc::new(client),
            transport,
            llm_runtime::SubscriberState::default(),
            llm_runtime::model::user_agent::UserAgentEnv::default(),
            "test",
            None,
            None,
        );
        ProviderSideQueryClient::from_service(Arc::new(service))
    }

    #[tokio::test]
    async fn session_side_query_respects_caller_retry_ceiling() {
        let transport = Arc::new(StubTransport {
            status: 503,
            ..StubTransport::new(r#"{"error":{"message":"temporarily unavailable"}}"#)
        });
        let client = deepseek_session_client(transport.clone());
        let budget = llm_runtime::ApiAttemptsLeft::new(3);
        let mut request = req(None);
        request.model = "deepseek-flash".into();
        request.profile = Some("deepseek".into());
        request.max_retries = 0;
        request.api_attempts_left = Some(budget.clone());
        assert!(client.query(request).await.is_err());
        assert_eq!(transport.received.lock().unwrap().len(), 1);
        assert_eq!(budget.remaining(), 2);
    }

    fn local_app_deepseek_image_request(
        thinking: Option<llm_runtime::model::thinking::ThinkingConfig>,
    ) -> SideQueryRequest {
        use lingxi_core::types::{ContentBlock, ImageSource};

        let mut request = req(None);
        request.model = "deepseek-flash".into();
        request.profile = Some("deepseek".into());
        request.system_prompt = None;
        request.system_prompt_input = None;
        let mut message = ConversationMessage::user(
            MessageId::new(),
            "Return the requested structured result.".into(),
        );
        if let ConversationMessage::User { content, .. } = &mut message {
            content.push(ContentBlock::Image {
                source: ImageSource::Base64 {
                    media_type: "image/jpeg".into(),
                    data: "/9j/2Q==".into(),
                },
            });
        }
        request.messages = vec![message];
        request.tools = vec![tool_declaration(
            "StructuredOutput",
            "Return the requested result matching the schema.",
            r#"{"type":"object","properties":{"result":{"type":"object","properties":{"ok":{"type":"boolean"}},"required":["ok"],"additionalProperties":false}},"required":["result"],"additionalProperties":false}"#,
        )];
        request.tool_choice = Some(serde_json::json!({
            "type": "tool",
            "name": "StructuredOutput"
        }));
        request.output_format = None;
        request.max_tokens = Some(8192);
        request.temperature = None;
        request.thinking = thinking;
        request.effort = None;
        request.query_source = QuerySource::Custom("local_app_agent".into());
        request.skip_system_prompt_prefix = true;
        request
    }

    fn text_content(text: &Option<Utf16JsonProjection>) -> Option<String> {
        text.as_ref()
            .and_then(|text| text.string_at(""))
            .map(str::to_owned)
    }

    #[test]
    fn side_query_text_structure_and_tool_input_keep_source_code_units() {
        let mut text_units = r#"{"key":""#.encode_utf16().collect::<Vec<_>>();
        text_units.push(0xD800);
        text_units.extend(r#""}"#.encode_utf16());
        let text = String::from_utf16_lossy(&text_units);
        let input =
            lingxi_llm_client::protocol::JsonPayload::parse(r#"{"arg":"\ud800","large":1e400}"#)
                .unwrap();
        let response = llm_runtime::HistoryResponse {
            id: "response".into(),
            model: "claude-haiku-4-5".into(),
            content: vec![
                llm_runtime::ContentBlock::TextJsUtf16 {
                    text,
                    utf16_code_units: text_units.clone(),
                    citations: None,
                    cache_control: None,
                },
                llm_runtime::ContentBlock::ToolCall {
                    id: "toolu_1".into(),
                    name: "inspect".into(),
                    input,
                },
            ],
            stop_reason: Some("tool_use".into()),
            stop_details: None,
            usage: Default::default(),
            cost: None,
            provider_metadata: lingxi_llm_client::protocol::JsonPayload::parse("{}").unwrap(),
            resumable: None,
        };

        let decoded = decode_response(response, true, false, false);
        assert_eq!(
            decoded.text.as_ref().and_then(|text| text.string_units("")),
            Some(text_units)
        );
        assert_eq!(
            decoded
                .structured
                .as_ref()
                .and_then(|value| value.string_units("/key")),
            Some(vec![0xD800])
        );
        let input = decoded.tool_calls[0]
            .subprojection("/input")
            .expect("tool call keeps its JSON input");
        assert_eq!(input.string_units("/arg"), Some(vec![0xD800]));
        assert_eq!(input.number_at("/large"), Some(f64::INFINITY));
        assert!(
            input.to_json_string().unwrap().contains(r#""large":null"#),
            "JavaScript JSON.stringify emits null for an infinite Number"
        );
    }

    fn tool_declaration(
        name: &str,
        description: &str,
        schema: &str,
    ) -> llm_runtime::ToolDeclaration {
        llm_runtime::convert::to_tool_declarations(vec![
            lingxi_core::host::SourceToolWireDefinition {
                name: name.to_owned(),
                description: lingxi_core::types::utf16_json::Utf16JsonProjection::from(description),
                input_schema: lingxi_core::types::utf16_json::Utf16JsonProjection::parse(schema)
                    .unwrap(),
                strict: false,
                defer_loading: false,
            },
        ])
        .unwrap()
        .pop()
        .unwrap()
    }

    #[tokio::test]
    async fn registered_side_queries_reject_direct_backend_and_json_cannot_grant_authority() {
        let transport = Arc::new(StubTransport::new("unused"));
        let client = ProviderSideQueryClient::new("sk-test", None, transport.clone());
        let run = lingxi_core::host::ModelAttemptRun::new(Arc::new(()));
        let mut request = req(None);
        let ordinary = serde_json::to_value(&request).unwrap();
        request.model_attempt = Some(
            run.context(lingxi_core::host::ModelAttemptStage::Analyst, None)
                .unwrap(),
        );
        assert_eq!(serde_json::to_value(&request).unwrap(), ordinary);
        let mut forged = ordinary;
        forged["model_attempt"] = serde_json::json!({"logical_call_id": 1});
        assert!(serde_json::from_value::<SideQueryRequest>(forged)
            .unwrap()
            .model_attempt
            .is_none());
        assert!(client.query(request).await.is_err());
        let mut strict = strict_req();
        strict.model_attempt = Some(
            run.context(lingxi_core::host::ModelAttemptStage::Analyst, None)
                .unwrap(),
        );
        assert!(client.query_json_schema(strict).await.is_err());
        assert!(transport.received.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn deepseek_local_app_disabled_image_and_forced_tool_reach_recording_transport() {
        let response = serde_json::json!({
            "id": "chatcmpl-local-app-test",
            "object": "chat.completion",
            "created": 0,
            "model": "deepseek-flash",
            "choices": [{
                "index": 0,
                "message": {
                    "role": "assistant",
                    "content": null,
                    "tool_calls": [{
                        "id": "call_local_app_test",
                        "type": "function",
                        "function": {
                            "name": "StructuredOutput",
                            "arguments": r#"{"result":{"ok":true}}"#
                        }
                    }]
                },
                "finish_reason": "tool_calls"
            }],
            "usage": { "prompt_tokens": 8, "completion_tokens": 3, "total_tokens": 11 }
        })
        .to_string();
        let transport = Arc::new(StubTransport::new(response));
        let client = deepseek_session_client(transport.clone());

        let response = client
            .query(local_app_deepseek_image_request(Some(
                llm_runtime::model::thinking::ThinkingConfig::Disabled,
            )))
            .await
            .expect("explicitly disabled DeepSeek image/tool side query should dispatch");
        assert_eq!(response.tool_calls.len(), 1);

        let received = transport.received.lock().unwrap();
        assert_eq!(
            received.len(),
            1,
            "exactly one request reaches the recorder"
        );
        let request_body = received[0].body.as_deref().expect("request body exists");
        let body: serde_json::Value =
            serde_json::from_str(request_body).expect("provider request body is JSON");

        assert_eq!(body["model"], "deepseek-flash");
        assert_eq!(body["max_tokens"], 8192);
        assert_eq!(
            body["thinking"],
            serde_json::json!({ "type": "disabled" }),
            "DeepSeek Chat uses the configured thinking_type wire"
        );
        assert!(
            body.get("reasoning_effort").is_none(),
            "the DeepSeek thinking_type route must not emit OpenAI reasoning_effort"
        );
        assert_eq!(body["tools"][0]["function"]["name"], "StructuredOutput");
        assert_eq!(
            body["tool_choice"],
            serde_json::json!({
                "type": "function",
                "function": { "name": "StructuredOutput" }
            })
        );
        let parts = body["messages"][0]["content"]
            .as_array()
            .expect("mixed text and image message is encoded as content parts");
        let image = parts
            .iter()
            .find(|part| part["type"] == "image_url")
            .expect("inline image reaches Chat Completions");
        assert_eq!(image["image_url"]["url"], "data:image/jpeg;base64,/9j/2Q==");
    }

    #[tokio::test]
    async fn deepseek_local_app_unspecified_thinking_does_not_become_disabled() {
        let transport = Arc::new(StubTransport::new("unused"));
        let client = deepseek_session_client(transport.clone());

        let error = client
            .query(local_app_deepseek_image_request(None))
            .await
            .expect_err("an unspecified thinking mode must not be rewritten as disabled");
        assert!(
            matches!(
                &error,
                SideQueryError::Api(error)
                    if matches!(
                        error.classification_source(),
                        LlmError::UnsupportedCapability { .. }
                    )
            ),
            "expected the existing local forced-tool guard, got {error:?}"
        );
        assert!(
            transport.received.lock().unwrap().is_empty(),
            "unspecified thinking is rejected locally before dispatch"
        );
    }

    #[tokio::test]
    async fn text_response_decodes_text_usage_and_stop_reason() {
        // A plain-text answer with a populated usage block.
        let body = serde_json::json!({
            "id": "msg_01",
            "model": "claude-haiku-4-5",
            "content": [
                { "type": "text", "text": "hello " },
                { "type": "text", "text": "world" }
            ],
            "stop_reason": "end_turn",
            "usage": {
                "input_tokens": 12,
                "output_tokens": 7,
                "cache_creation_input_tokens": 3,
                "cache_read_input_tokens": 5
            }
        })
        .to_string();

        let transport = Arc::new(StubTransport::new(body));
        let client = ProviderSideQueryClient::new("sk-test", None, transport.clone());

        let resp = client.query(req(None)).await.expect("query ok");

        assert_eq!(text_content(&resp.text).as_deref(), Some("hello world"));
        assert_eq!(resp.stop_reason.as_deref(), Some("end_turn"));
        // No output_format requested -> structured stays None.
        assert!(resp.structured.is_none());
        assert!(resp.tool_calls.is_empty());
        // Usage mapping: API cache_creation -> cost cache_write,
        // API cache_read -> cost cache_read.
        assert_eq!(resp.usage.tokens.input, 12);
        assert_eq!(resp.usage.tokens.output, 7);
        assert_eq!(resp.usage.tokens.cache_write, 3);
        assert_eq!(resp.usage.tokens.cache_read, 5);
        assert_eq!(resp.usage.tokens.reasoning_output, 0);

        // Wire-request mapping: inspect the body the provider actually sent.
        // Exactly one request issued through the injected transport.
        let received = transport.received.lock().unwrap();
        assert_eq!(received.len(), 1);
        let raw_body = received[0].body.as_deref().expect("request has a body");
        let body: serde_json::Value = serde_json::from_str(raw_body).expect("request body is JSON");

        // The forwarded fields reach the wire body.
        assert_eq!(body["model"].as_str(), Some("claude-haiku-4-5"));
        // llm-runtime encodes system as an array of blocks:
        // `"system": [{"type":"text","text":"system"}]`
        // (not the legacy string form the old api-client used).
        let system_arr = body["system"].as_array().expect("system is a JSON array");
        assert_eq!(system_arr.len(), 1);
        assert_eq!(system_arr[0]["type"].as_str(), Some("text"));
        assert_eq!(system_arr[0]["text"].as_str(), Some("system"));
        assert_eq!(
            body["messages"].as_array().map(Vec::len),
            Some(1),
            "the single request message is forwarded"
        );

        // `max_tokens` now carries the request's value (1024), and the request's
        // `temperature: Some(0.0)` is forwarded — both via the opts entrypoint.
        assert_eq!(
            body["max_tokens"].as_u64(),
            Some(1024),
            "request max_tokens (1024) forwarded, not the legacy 4096"
        );
        assert_eq!(
            body["temperature"].as_f64(),
            Some(0.0),
            "request temperature (0.0) forwarded"
        );
        // `tools` is empty on this request, so the `is_empty` guard keeps the
        // body key absent. The remaining DTO fields stay unforwardable.
        assert!(
            body.get("tools").is_none(),
            "tools absent when the request list is empty"
        );
        assert!(body.get("tool_choice").is_none(), "tool_choice dropped");
        assert!(
            body.get("stop_sequences").is_none(),
            "stop_sequences dropped"
        );
    }

    #[tokio::test]
    async fn hook_prompt_normalizes_utf16_text_in_the_recorded_sdk_request() {
        let response_body = serde_json::json!({
            "id":"msg_hook_prompt_utf16",
            "model":"claude-haiku-4-5",
            "content":[{"type":"text","text":"feature"}],
            "stop_reason":"end_turn",
            "usage":{"input_tokens":1,"output_tokens":1}
        })
        .to_string();
        let transport = Arc::new(StubTransport::new(response_body));
        let client = ProviderSideQueryClient::new("sk-test", None, transport.clone());
        let high = 0xd800;
        let mut prompt_units = "<text>\n> ".encode_utf16().collect::<Vec<_>>();
        prompt_units.push(high);
        prompt_units.extend("\n</text>\nWhich label fits best?".encode_utf16());
        let prompt_display = String::from_utf16_lossy(&prompt_units);
        let mut request = req(None);
        request.query_source = QuerySource::Custom("hook_prompt".into());
        request.system_prompt = Some(r#"Answer with exactly one label: "\ud800"."#.into());
        request.messages = vec![ConversationMessage::User {
            api_message_override: None,
            interrupted_by_shutdown: None,
            refused_message_id: None,
            id: MessageId::new(),
            content: vec![lingxi_core::types::ContentBlock::TextJsUtf16 {
                text: prompt_display.clone(),
                utf16_code_units: prompt_units,
                citations: None,
            }],
            is_meta: false,
            is_compact_summary: false,
            is_visible_in_transcript_only: false,
            turn_companion: None,
            usage_limit_note: None,
            origin: None,
            turn_origin: None,
        }];

        let response = client.query(request).await.expect("hook prompt query");
        assert_eq!(text_content(&response.text).as_deref(), Some("feature"));
        let received = transport.received.lock().unwrap();
        assert_eq!(received.len(), 1);
        let raw_body_text = received[0].body.as_deref().expect("SDK request body");
        assert!(raw_body_text.contains('\u{fffd}'));
        let body: serde_json::Value =
            serde_json::from_str(raw_body_text).expect("recorded SDK request JSON");
        assert_eq!(body["messages"][0]["content"][0]["text"], prompt_display);
        assert_eq!(
            body["system"][0]["text"],
            r#"Answer with exactly one label: "\ud800"."#
        );
    }

    #[tokio::test]
    async fn ordinary_sidequery_preserves_source_until_native_generation_sealing() {
        let response_body = serde_json::json!({
            "id":"msg_ordinary_utf16",
            "model":"claude-haiku-4-5",
            "content":[{"type":"text","text":"feature"}],
            "stop_reason":"end_turn",
            "usage":{"input_tokens":1,"output_tokens":1}
        })
        .to_string();
        let transport = Arc::new(StubTransport::new(response_body));
        let client = ProviderSideQueryClient::new("sk-test", None, transport.clone());
        let units = vec![b'a' as u16, 0xd800, b'z' as u16];
        let display = String::from_utf16_lossy(&units);
        let mut request = req(None);
        request.messages = vec![ConversationMessage::User {
            api_message_override: None,
            interrupted_by_shutdown: None,
            refused_message_id: None,
            id: MessageId::new(),
            content: vec![lingxi_core::types::ContentBlock::TextJsUtf16 {
                text: display,
                utf16_code_units: units,
                citations: None,
            }],
            is_meta: false,
            is_compact_summary: false,
            is_visible_in_transcript_only: false,
            turn_companion: None,
            usage_limit_note: None,
            origin: None,
            turn_origin: None,
        }];

        // The source carrier retains lone code units through conversion. Native
        // generation sealing then replaces malformed string values (SDK VNe
        // policy), just as it does for hook side queries; this is not data loss
        // in the host's source projection.
        let converted = convert_messages(request.messages.clone()).unwrap();
        assert!(matches!(
            &converted[0].content[0],
            llm_runtime::ContentBlock::TextJsUtf16 { utf16_code_units, .. }
                if utf16_code_units == &[b'a' as u16, 0xd800, b'z' as u16]
        ));
        client.query(request).await.expect("ordinary side query");

        let received = transport.received.lock().unwrap();
        assert_eq!(received.len(), 1);
        let wire = received[0]
            .body
            .as_deref()
            .expect("recorded SDK request body");
        let wire_source = Utf16JsonProjection::parse(wire).unwrap();
        assert_eq!(
            wire_source.string_units("/messages/0/content/0/text"),
            Some(vec![b'a' as u16, 0xfffd, b'z' as u16])
        );
        assert!(!wire.contains(r#"\ud800"#), "{wire}");
    }

    #[tokio::test]
    async fn side_question_text_blocks_use_claude_separator() {
        let body = serde_json::json!({
            "id": "msg_side_question",
            "model": "claude-haiku-4-5",
            "content": [
                { "type": "text", "text": "first" },
                { "type": "text", "text": "second" }
            ],
            "stop_reason": "end_turn",
            "usage": { "input_tokens": 1, "output_tokens": 1 }
        })
        .to_string();
        let transport = Arc::new(StubTransport::new(body));
        let client = ProviderSideQueryClient::new("sk-test", None, transport);
        let mut request = req(None);
        request.query_source = QuerySource::Custom("side_question".into());

        let response = client.query(request).await.expect("query ok");

        assert_eq!(
            text_content(&response.text).as_deref(),
            Some("first\n\nsecond")
        );
    }

    #[tokio::test]
    async fn compaction_selects_first_text_block_even_when_a_later_block_has_summary_tags() {
        for first_text in ["  first text  ", ""] {
            let body = serde_json::json!({
                "id": "msg_compact_first_text",
                "model": "claude-haiku-4-5",
                "content": [
                    { "type": "thinking", "thinking": "reasoning", "signature": "sig" },
                    { "type": "text", "text": first_text },
                    { "type": "text", "text": "<summary>later text</summary>" }
                ],
                "stop_reason": "end_turn",
                "usage": { "input_tokens": 4, "output_tokens": 2 }
            })
            .to_string();
            let transport = Arc::new(StubTransport::new(body));
            let client = ProviderSideQueryClient::new("sk-test", None, transport);
            let mut request = req(None);
            request.query_source = QuerySource::Compaction;

            let response = client.query(request).await.expect("compaction response");

            assert_eq!(
                text_content(&response.text).as_deref(),
                (!first_text.is_empty()).then_some(first_text)
            );
        }
    }

    /// `/compact` must not build a second static-key Anthropic client. The
    /// session backend reuses the parent's provider service, which also runs
    /// Claude Code's pre-wire normalization: transcript-only compact markers
    /// are removed and adjacent user turns are merged before encoding.
    #[tokio::test]
    async fn session_backend_reuses_parent_route_auth_and_message_pipeline() {
        let response = serde_json::json!({
            "id": "msg_compact",
            "model": "claude-sonnet-4-6",
            "content": [
                { "type": "text", "text": "<summary>ok</summary>" },
                { "type": "text", "text": "later text must not join compact summary" }
            ],
            "stop_reason": "end_turn",
            "usage": { "input_tokens": 3, "output_tokens": 2 }
        })
        .to_string();
        let transport = Arc::new(StubTransport::new(response));

        let config = ClientConfig {
            providers: vec![ProviderProfile {
                wire_profile: None,
                regions: llm_runtime::Region::all(),
                provider_id: ProviderId::AnthropicFirstParty,
                profile_name: "parent-profile".to_string(),
                base_url: DEFAULT_BASE_URL.to_string(),
                protocol: ProtocolFamily::AnthropicMessages,
                auth: AuthStrategy::OAuthBearer,
                credential: CredentialConfig::Static {
                    id: "parent-session-key".to_string(),
                },
                models: vec![ModelProfile {
                    display_model: "claude-sonnet-4-6".to_string(),
                    request_model: "claude-sonnet-4-6".to_string(),
                    billing_model: "claude-sonnet-4-6".to_string(),
                    aliases: vec![],
                    description: None,
                    metadata: Default::default(),
                    capabilities: Capabilities {
                        streaming: false,
                        tools: true,
                        reasoning: true,
                        ..Capabilities::default()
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
        };
        let parent_client = ModelRuntime::from_config(config)
            .expect("parent client config")
            .with_credential_provider(Arc::new(StaticCredentialProvider::new(
                Credential::BearerToken("parent-oauth-token".to_string()),
            )));
        let parent_transport: Arc<dyn llm_runtime::Transport> = transport.clone();
        let parent_service = Arc::new(
            llm_runtime::ApiService::new(
                Arc::new(parent_client),
                parent_transport,
                llm_runtime::SubscriberState::default(),
                llm_runtime::model::user_agent::UserAgentEnv::default(),
                "test",
                None,
                None,
            )
            // Exercise the main-turn temperature default: disabled thinking
            // would inject `temperature: 1`, which the side query's explicit
            // `None` must clear to preserve its independent wire contract.
            .with_thinking(llm_runtime::model::thinking::ThinkingConfig::Disabled)
            // A main `--json-schema` requirement must not leak into compact.
            .with_forced_tool_choice(llm_runtime::ToolChoice::Tool {
                name: "StructuredOutput".to_string(),
            }),
        );
        let client = ProviderSideQueryClient::from_service(parent_service);
        let mut request = req(None);
        request.model = "claude-sonnet-4-6".to_string();
        request.query_source = QuerySource::Compaction;
        request.profile = Some("parent-profile".to_string());
        request.temperature = None;
        request.thinking = Some(llm_runtime::model::thinking::ThinkingConfig::Adaptive);
        request.effort = Some(serde_json::json!("high").into());
        request.model_source = Some(Utf16JsonProjection::from("uncatalogued-claude-id"));
        let parent_tools = vec![tool_declaration(
            "Read",
            "Read a file from the parent session.",
            r#"{"type":"object","properties":{"file_path":{"type":"string"}}}"#,
        )];
        request.tools = parent_tools.clone();
        request.messages = vec![
            ConversationMessage::System {
                api_system: None,
                id: MessageId::new(),
                content: "Conversation compacted".to_string().into(),
                subtype: None,
                compact_metadata: None,
                model_fallback: None,
                refusal_fallback: None,
            },
            ConversationMessage::user(MessageId::new(), "existing context".into()),
            ConversationMessage::user(MessageId::new(), "compact prompt".into()),
        ];

        let result = client.query(request).await.expect("session side query");
        assert_eq!(
            text_content(&result.text).as_deref(),
            Some("<summary>ok</summary>")
        );

        let received = transport.received.lock().unwrap();
        assert_eq!(received.len(), 1);
        let sent = &received[0];
        assert!(sent.headers.iter().any(|(name, value)| {
            name.eq_ignore_ascii_case("authorization") && value == "Bearer parent-oauth-token"
        }));
        assert!(sent.headers.iter().any(|(name, value)| {
            name.eq_ignore_ascii_case("anthropic-beta") && value.contains("oauth-2025-04-20")
        }));
        let body: serde_json::Value =
            serde_json::from_str(sent.body.as_deref().expect("request body")).unwrap();
        assert_eq!(body["model"], "uncatalogued-claude-id");
        assert_eq!(body["tools"], serde_json::to_value(parent_tools).unwrap());
        assert_eq!(body["thinking"], serde_json::json!({"type": "adaptive"}));
        assert_eq!(body["output_config"]["effort"], "low");
        assert!(
            body.get("tool_choice")
                .is_none_or(|choice| choice == &serde_json::json!({"type":"auto"})),
            "main-turn forced tool choice leaked into compact: {body}"
        );
        assert!(
            body.get("temperature").is_none(),
            "main-turn temperature default leaked into compact: {body}"
        );
        let messages = body["messages"].as_array().expect("messages array");
        assert_eq!(messages.len(), 1, "boundary dropped + user turns merged");
        let content = messages[0]["content"].as_array().expect("content array");
        assert_eq!(content[0]["text"], "existing context\n");
        assert_eq!(content[1]["text"], "compact prompt");
    }

    #[tokio::test]
    async fn structured_output_parses_json_text() {
        // JSON-shaped text + an output_format request -> structured populated.
        let body = serde_json::json!({
            "id": "msg_02",
            "model": "claude-haiku-4-5",
            "content": [
                { "type": "text", "text": "{\"filenames\":[\"a.md\",\"b.md\"]}" }
            ],
            "stop_reason": "end_turn",
            "usage": { "input_tokens": 1, "output_tokens": 1 }
        })
        .to_string();

        let transport = Arc::new(StubTransport::new(body));
        let client = ProviderSideQueryClient::new("sk-test", None, transport);

        let resp = client
            .query(req(Some(serde_json::json!({"type": "json_schema"}))))
            .await
            .expect("query ok");

        let structured = resp.structured.expect("structured present");
        assert_eq!(structured.array_len("/filenames"), Some(2));
        assert_eq!(structured.string_at("/filenames/0"), Some("a.md"));
    }

    #[tokio::test]
    async fn structured_output_falls_back_to_none_on_non_json() {
        // output_format requested but the model returns plain (non-JSON) text:
        // the best-effort parse leaves `structured` None and the query still
        // succeeds (the MemorySelector-tolerance contract).
        let body = serde_json::json!({
            "id": "msg_02b",
            "model": "claude-haiku-4-5",
            "content": [
                { "type": "text", "text": "sorry, no files" }
            ],
            "stop_reason": "end_turn",
            "usage": { "input_tokens": 1, "output_tokens": 1 }
        })
        .to_string();

        let transport = Arc::new(StubTransport::new(body));
        let client = ProviderSideQueryClient::new("sk-test", None, transport);

        let resp = client
            .query(req(Some(serde_json::json!({"type": "json_schema"}))))
            .await
            .expect("query ok");

        // Non-JSON body + output_format -> structured stays None, no error.
        assert!(resp.structured.is_none());
        assert_eq!(text_content(&resp.text).as_deref(), Some("sorry, no files"));
    }

    #[tokio::test]
    async fn ignored_content_blocks_are_dropped() {
        // A mixed-content response: thinking / server_tool_use / connector_text
        // / advisor_tool_result are all dropped, while the interleaved text and
        // tool_use survive.
        let tu = "11111111-2222-3333-4444-555555555555";
        let body = serde_json::json!({
            "id": "msg_mixed",
            "model": "claude-haiku-4-5",
            "content": [
                { "type": "thinking", "thinking": "let me think" },
                { "type": "text", "text": "answer" },
                { "type": "server_tool_use", "id": "srv1", "name": "advisor", "input": {} },
                { "type": "tool_use", "id": tu, "name": "search", "input": { "q": "x" } },
                { "type": "connector_text", "connector_text": "from connector" },
                { "type": "advisor_tool_result", "tool_use_id": "srv1", "content": {}, "is_error": false }
            ],
            "stop_reason": "tool_use",
            "usage": { "input_tokens": 1, "output_tokens": 1 }
        })
        .to_string();

        let transport = Arc::new(StubTransport::new(body));
        let client = ProviderSideQueryClient::new("sk-test", None, transport);

        let resp = client.query(req(None)).await.expect("query ok");

        // Only the `text` block reaches `text` (thinking / connector dropped).
        assert_eq!(text_content(&resp.text).as_deref(), Some("answer"));
        // Only the client-side `tool_use` reaches `tool_calls` (server_tool_use
        // / advisor_tool_result dropped).
        assert_eq!(resp.tool_calls.len(), 1);
        assert_eq!(resp.tool_calls[0].string_at("/name"), Some("search"));
    }

    #[tokio::test]
    async fn tool_use_response_surfaces_in_tool_calls() {
        // ToolUseId is `#[serde(transparent)]` over a UUID, so the wire id is a
        // bare UUID string.
        let tu = "11111111-2222-3333-4444-555555555555";
        let body = serde_json::json!({
            "id": "msg_03",
            "model": "claude-haiku-4-5",
            "content": [
                {
                    "type": "tool_use",
                    "id": tu,
                    "name": "search",
                    "input": { "q": "rust" }
                }
            ],
            "stop_reason": "tool_use",
            "usage": { "input_tokens": 4, "output_tokens": 2 }
        })
        .to_string();

        let transport = Arc::new(StubTransport::new(body));
        let client = ProviderSideQueryClient::new("sk-test", None, transport);

        let resp = client.query(req(None)).await.expect("query ok");

        // No text blocks -> flattened text is None.
        assert!(resp.text.is_none());
        assert_eq!(resp.stop_reason.as_deref(), Some("tool_use"));
        assert_eq!(resp.tool_calls.len(), 1);
        let call = &resp.tool_calls[0];
        assert_eq!(call.string_at("/name"), Some("search"));
        assert_eq!(call.string_at("/input/q"), Some("rust"));
        // ToolUseId serialises transparently as the bare UUID string.
        assert_eq!(call.string_at("/id"), Some(tu));
    }

    #[tokio::test]
    async fn forwards_tool_choice_stop_sequences_and_thinking() {
        let body = serde_json::json!({
            "id": "msg_fwd", "model": "claude-haiku-4-5",
            "content": [{ "type": "text", "text": "ok" }],
            "stop_reason": "end_turn", "usage": { "input_tokens": 1, "output_tokens": 1 }
        })
        .to_string();
        let transport = Arc::new(StubTransport::new(body));
        let client = ProviderSideQueryClient::new("sk-test", None, transport.clone());
        let mut r = req(None);
        r.tool_choice = Some(serde_json::json!({ "type": "any" }));
        r.tools = vec![tool_declaration(
            "search",
            "Search",
            r#"{"type":"object","properties":{}}"#,
        )];
        r.stop_sequences = vec!["STOP".into()];
        client.query(r).await.expect("query ok");
        let received = transport.received.lock().unwrap();
        let body: serde_json::Value =
            serde_json::from_str(received[0].body.as_deref().unwrap()).unwrap();
        assert_eq!(
            body["tool_choice"]["type"].as_str(),
            Some("any"),
            "any→required"
        );
        assert_eq!(body["stop_sequences"][0].as_str(), Some("STOP"));
    }

    /// cc 2.1.198 "Subagents + compaction inherit extended thinking config" —
    /// the COMPACTION seam half, wire level: a `Some` session thinking config
    /// resolves through the SAME `reasoning_for_request` rules as a main-loop
    /// request and lands as the request's `thinking` field.
    #[tokio::test]
    async fn session_thinking_config_rides_on_the_wire() {
        let body = serde_json::json!({
            "id": "msg_think", "model": "claude-opus-4-6",
            "content": [{ "type": "text", "text": "ok" }],
            "stop_reason": "end_turn", "usage": { "input_tokens": 1, "output_tokens": 1 }
        })
        .to_string();
        let transport = Arc::new(StubTransport::new(body));
        let client = ProviderSideQueryClient::new("sk-test", None, transport.clone());
        let mut r = req(None);
        // opus-4-6 is in the adaptive-thinking set → the session Adaptive
        // intent renders exactly like a main-loop turn: {"type":"adaptive"}.
        r.model = "claude-opus-4-6".into();
        r.query_source = QuerySource::Compaction;
        r.thinking = Some(llm_runtime::model::thinking::ThinkingConfig::default());
        r.effort = Some(serde_json::json!("high"));
        client.query(r).await.expect("query ok");
        let received = transport.received.lock().unwrap();
        let body: serde_json::Value =
            serde_json::from_str(received[0].body.as_deref().unwrap()).unwrap();
        assert_eq!(
            body["thinking"],
            serde_json::json!({ "type": "adaptive" }),
            "the inherited session config renders like a main-loop request"
        );
        assert_eq!(body["output_config"]["effort"], "high");
    }

    /// `thinking: None` (every utility caller) keeps the wire byte-identical
    /// to before the cc 2.1.198 inheritance seam: no `thinking` field at all.
    #[tokio::test]
    async fn no_thinking_config_keeps_legacy_wire() {
        let body = serde_json::json!({
            "id": "msg_legacy", "model": "claude-haiku-4-5",
            "content": [{ "type": "text", "text": "ok" }],
            "stop_reason": "end_turn", "usage": { "input_tokens": 1, "output_tokens": 1 }
        })
        .to_string();
        let transport = Arc::new(StubTransport::new(body));
        let client = ProviderSideQueryClient::new("sk-test", None, transport.clone());
        client.query(req(None)).await.expect("query ok");
        let received = transport.received.lock().unwrap();
        let body: serde_json::Value =
            serde_json::from_str(received[0].body.as_deref().unwrap()).unwrap();
        assert!(
            body.get("thinking").is_none(),
            "legacy callers must not grow a thinking field: {body}"
        );
    }

    /// M1b regression (found in M10): the model table MUST cover the current
    /// session defaults — a production compaction fork on `claude-sonnet-5`
    /// (the 2.1.197/198 default), `claude-opus-4-8` or `claude-fable-5-1` used
    /// to die with `LlmError::ModelUnavailable` before any request was sent.
    #[tokio::test]
    async fn current_default_models_resolve_for_compaction_forks() {
        for m in ["claude-sonnet-5", "claude-opus-4-8", "claude-fable-5-1"] {
            let body = serde_json::json!({
                "id": "msg_cur", "model": m,
                "content": [{ "type": "text", "text": "SUMMARY" }],
                "stop_reason": "end_turn",
                "usage": { "input_tokens": 1, "output_tokens": 1 }
            })
            .to_string();
            let transport = Arc::new(StubTransport::new(body));
            let client = ProviderSideQueryClient::new("sk-test", None, transport.clone());
            let mut r = req(None);
            r.model = m.into();
            r.query_source = QuerySource::Compaction;
            // Compaction forks inherit the session thinking config (cc
            // 2.1.198); all three models support (adaptive) thinking.
            r.thinking = Some(llm_runtime::model::thinking::ThinkingConfig::default());

            let resp = client
                .query(r)
                .await
                .unwrap_or_else(|e| panic!("{m} must resolve, got {e:?}"));
            assert_eq!(text_content(&resp.text).as_deref(), Some("SUMMARY"), "{m}");

            // The request reached the wire with the right model AND the
            // adaptive thinking shape (all three are adaptive-thinking models).
            let received = transport.received.lock().unwrap();
            assert_eq!(received.len(), 1, "{m}");
            let body: serde_json::Value =
                serde_json::from_str(received[0].body.as_deref().unwrap()).unwrap();
            assert_eq!(body["model"].as_str(), Some(m), "{m}");
            assert_eq!(
                body["thinking"],
                serde_json::json!({ "type": "adaptive" }),
                "{m}: session thinking must ride like a main-loop request"
            );
        }
    }

    #[tokio::test]
    async fn api_error_maps_to_side_query_error_api() {
        // A 400 body that does not parse as a MessageResponse surfaces as
        // SideQueryError::Api (the codec maps the malformed body to LlmError;
        // the StubTransport returns 200 with a non-MessageResponse body to
        // exercise the decode-failure -> LlmError -> Api(..) path).
        let transport = Arc::new(StubTransport::new("not json"));
        let client = ProviderSideQueryClient::new("sk-test", None, transport);

        let err = client.query(req(None)).await.expect_err("should fail");
        assert!(matches!(err, SideQueryError::Api(_)), "got {err:?}");
    }

    fn strict_req() -> crate::side_query::StrictStructuredQueryRequest {
        crate::side_query::StrictStructuredQueryRequest {
            model_attempt: None,
            model: "claude-sonnet-4-20250514".into(),
            profile: Some("anthropic".into()),
            system_prompt: Some("system".into()),
            messages: vec![ConversationMessage::user(MessageId::new(), "hi".into())],
            schema: serde_json::json!({
                "type": "object",
                "properties": { "ok": { "type": "boolean" } },
                "required": ["ok"],
                "additionalProperties": false
            }),
            max_tokens: Some(256),
            temperature: Some(0.0),
            query_source: QuerySource::FusionAnalyst,
            skip_system_prompt_prefix: false,
        }
    }

    /// A streaming-capable Session route uses a streaming structured query
    /// (`build_request(..., stream=true, ..)` -> `ApiService::drive_stream`),
    /// so it needs a scripted [`llm_runtime::Transport::open_stream`], not
    /// [`StubTransport`]'s non-streaming `request` (whose `stream_sse` always
    /// errors — driving these tests through it hangs behind the streaming
    /// connect-phase retry/backoff loop instead of failing fast). This mirrors
    /// `llm-runtime/tests/transport_stream_test.rs`'s `StreamTransport` /
    /// `ScriptedFrames` pattern, one layer below the SSE-byte-stream bridge,
    /// and captures each request's decoded `body_json` for wire assertions.
    struct ScriptedFrames {
        items:
            std::collections::VecDeque<Result<llm_runtime::RawStreamFrame, llm_runtime::LlmError>>,
    }

    impl llm_runtime::FrameStream for ScriptedFrames {
        fn next_frame(
            &mut self,
        ) -> llm_runtime::BoxFuture<
            '_,
            Result<Option<llm_runtime::RawStreamFrame>, llm_runtime::LlmError>,
        > {
            let next = match self.items.pop_front() {
                Some(Ok(frame)) => Ok(Some(frame)),
                Some(Err(error)) => Err(error),
                None => Ok(None),
            };
            Box::pin(async move { next })
        }
    }

    struct StreamStubTransport {
        frames: Vec<String>,
        received_bodies: Mutex<Vec<serde_json::Value>>,
    }

    impl StreamStubTransport {
        /// One scripted streaming response: a text-content Anthropic SSE
        /// sequence carrying `text` as its single content block, reusable
        /// across every scripted call this transport receives.
        fn text_response(text: &str) -> Self {
            Self {
                frames: vec![
                    serde_json::json!({
                        "type": "message_start",
                        "message": {
                            "id": "msg_stream",
                            "model": "claude-sonnet-4-20250514",
                            "content": [],
                            "usage": { "input_tokens": 1, "output_tokens": 0 }
                        }
                    })
                    .to_string(),
                    serde_json::json!({
                        "type": "content_block_start",
                        "index": 0,
                        "content_block": { "type": "text", "text": "" }
                    })
                    .to_string(),
                    serde_json::json!({
                        "type": "content_block_delta",
                        "index": 0,
                        "delta": { "type": "text_delta", "text": text }
                    })
                    .to_string(),
                    serde_json::json!({ "type": "content_block_stop", "index": 0 }).to_string(),
                    serde_json::json!({
                        "type": "message_delta",
                        "delta": { "stop_reason": "end_turn" },
                        "usage": { "input_tokens": 1, "output_tokens": 1 }
                    })
                    .to_string(),
                    serde_json::json!({ "type": "message_stop" }).to_string(),
                ],
                received_bodies: Mutex::new(Vec::new()),
            }
        }
    }

    impl llm_runtime::test_support::FixtureTransport for StreamStubTransport {
        fn execute<'a>(
            &'a self,
            _request: &'a llm_runtime::ProviderRequest,
        ) -> llm_runtime::BoxFuture<'a, Result<llm_runtime::ProviderResponse, llm_runtime::LlmError>>
        {
            Box::pin(async move {
                Err(llm_runtime::LlmError::Transport {
                    message: "execute not scripted; this stub only serves streaming calls".into(),
                })
            })
        }

        fn open_stream<'a>(
            &'a self,
            request: &'a llm_runtime::ProviderRequest,
        ) -> llm_runtime::BoxFuture<'a, Result<llm_runtime::StreamingResponse, llm_runtime::LlmError>>
        {
            self.received_bodies.lock().unwrap().push(
                serde_json::from_str(request.body_json.as_json_source())
                    .expect("request body is valid JSON source"),
            );
            let items = self
                .frames
                .iter()
                .map(|payload| {
                    Ok(llm_runtime::RawStreamFrame::new(
                        payload.as_bytes().to_vec(),
                    ))
                })
                .collect();
            Box::pin(async move {
                Ok(llm_runtime::StreamingResponse {
                    status: 200,
                    headers: std::collections::BTreeMap::new(),
                    frames: Box::new(ScriptedFrames { items }),
                })
            })
        }
    }
    llm_runtime::impl_fixture_transport!(StreamStubTransport);

    /// Build a Session-backend client whose one registered model declares
    /// `structured_output: true` — the capability
    /// [`sidequery_model_table`]'s Direct-backend catalog never sets, and the
    /// capability every real Fusion analyst call requires (fusion's own
    /// `model_resolver` only selects `judge_eligible` catalog entries). This
    /// is the same backend production Fusion analyst calls use
    /// ([`ProviderSideQueryClient::from_service`]), so these tests exercise
    /// the real `query_json_schema` decode path, not the isolated-utility one.
    fn structured_session_client(
        transport: Arc<StreamStubTransport>,
        analytics: Option<Arc<telemetry::AnalyticsBus>>,
    ) -> ProviderSideQueryClient {
        structured_session_client_for_model(
            transport,
            analytics,
            false,
            true,
            "claude-sonnet-4-20250514",
        )
    }

    fn structured_session_client_for_model(
        transport: Arc<dyn llm_runtime::Transport>,
        analytics: Option<Arc<telemetry::AnalyticsBus>>,
        parent_forced_tool_choice: bool,
        streaming: bool,
        request_model: &str,
    ) -> ProviderSideQueryClient {
        let config = ClientConfig {
            providers: vec![ProviderProfile {
                wire_profile: None,
                regions: llm_runtime::Region::all(),
                provider_id: ProviderId::AnthropicFirstParty,
                profile_name: "anthropic".to_string(),
                base_url: DEFAULT_BASE_URL.to_string(),
                protocol: ProtocolFamily::AnthropicMessages,
                auth: AuthStrategy::OAuthBearer,
                credential: CredentialConfig::Static {
                    id: "session-key".to_string(),
                },
                models: vec![ModelProfile {
                    display_model: request_model.to_string(),
                    request_model: request_model.to_string(),
                    billing_model: "claude-sonnet-4".to_string(),
                    aliases: vec![],
                    description: None,
                    metadata: Default::default(),
                    capabilities: Capabilities {
                        streaming,
                        tools: true,
                        reasoning: true,
                        structured_output: true,
                        ..Capabilities::default()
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
        };
        let session_client = ModelRuntime::from_config(config)
            .expect("session client config")
            .with_credential_provider(Arc::new(StaticCredentialProvider::new(
                Credential::BearerToken("session-oauth-token".to_string()),
            )));
        let session_transport: Arc<dyn llm_runtime::Transport> = transport;
        let service = llm_runtime::ApiService::new(
            Arc::new(session_client),
            session_transport,
            llm_runtime::SubscriberState::default(),
            llm_runtime::model::user_agent::UserAgentEnv::default(),
            "test",
            analytics,
            None,
        );
        let service = if parent_forced_tool_choice {
            service.with_forced_tool_choice(llm_runtime::ToolChoice::Tool {
                name: "StructuredOutput".to_string(),
            })
        } else {
            service
        };
        ProviderSideQueryClient::from_service(Arc::new(service))
    }

    fn memory_selector_request(model: &str, capture: &serde_json::Value) -> SideQueryRequest {
        let mut request = req(Some(capture["format"].clone()));
        request.model = model.into();
        request.profile = Some("anthropic".into());
        request.temperature = None;
        request.max_tokens = Some(capture["maxTokens"].as_u64().unwrap() as u32);
        request.enable_prompt_caching = true;
        request.skip_system_prompt_prefix = true;
        request.system_prompt = Some(capture["system"].as_str().unwrap().into());
        request.messages = capture["messages"]
            .as_array()
            .unwrap()
            .iter()
            .map(|row| {
                let text = row["text"].as_str().unwrap().to_owned();
                match row["role"].as_str().unwrap() {
                    "user" => ConversationMessage::user(MessageId::new(), text),
                    "assistant" => ConversationMessage::Assistant {
                        id: MessageId::new(),
                        content: vec![lingxi_core::types::ContentBlock::Text {
                            text,
                            citations: None,
                        }],
                        stop_reason: None,
                        resumable: None,
                        per_turn_effort: None,
                    },
                    other => panic!("unexpected selector role {other}"),
                }
            })
            .collect();
        request
    }

    fn memory_selector_transport(model: &str) -> Arc<StubTransport> {
        Arc::new(StubTransport::new(
            serde_json::json!({
                "id":"msg_selector", "type":"message", "role":"assistant", "model":model,
                "content":[{"type":"text","text":r#"{"selected_memories":["alpha.md"]}"#}],
                "stop_reason":"end_turn", "usage":{"input_tokens":7,"output_tokens":3}
            })
            .to_string(),
        ))
    }

    #[test]
    fn memory_selector_358_distinguishes_object_only_and_strict_schema_codecs() {
        let profile = serde_json::from_value(serde_json::json!({
            "provider_id":"openai", "profile_name":"selection",
            "base_url":"https://api.openai.com/v1", "protocol":"open_ai_chat", "auth":"none",
            "models":[]
        }))
        .unwrap();
        let schema = lingxi_llm_client::protocol::OutputFormat::JsonSchema {
            name: "response".into(),
            schema: SdkJsonPayload::parse(
                r#"{"type":"object","properties":{},"required":[],"additionalProperties":false}"#,
            )
            .unwrap(),
            strict: true,
        };
        assert!(!selector_codec_accepts_schema(
            &profile,
            "gpt-4o-2024-05-13",
            &schema
        ));
        assert!(selector_codec_accepts_schema(
            &profile,
            "gpt-4o-2024-08-06",
            &schema
        ));
    }

    #[tokio::test]
    async fn memory_selector_358_session_wire_matches_native_requests() {
        use lingxi_llm_client::providers::anthropic::system_prompt::NativeSystemPrefix;
        let fixture: serde_json::Value = serde_json::from_str(include_str!(
            "../../../scripts/tests/fixtures/memory_selector_358.json"
        ))
        .unwrap();
        assert_eq!(QuerySource::MemorySelector.as_str(), "memdir_relevance");
        let mut checked = 0;
        for record in fixture["records"].as_array().unwrap() {
            let model = record["model"].as_str().unwrap();
            let transport = memory_selector_transport(model);
            let client =
                structured_session_client_for_model(transport.clone(), None, true, false, model);
            let ProviderSideQueryBackend::Session(service) = client.backend else {
                unreachable!()
            };
            let service =
                Arc::into_inner(service)
                    .unwrap()
                    .with_native_system_prefix(NativeSystemPrefix {
                        compatibility_version: "2.1.358".into(),
                        entrypoint: "cli".into(),
                        host_identity: PromptText::from_string("Must not appear in selector"),
                        attribution_enabled: true,
                        assume_first_party_base_url: false,
                    });
            let client = ProviderSideQueryClient::from_service(Arc::new(service));
            for capture in record["requests"].as_array().unwrap() {
                let request = memory_selector_request(model, capture);
                let answer = client.query(request).await.unwrap();
                assert_eq!(
                    answer.structured.unwrap().string_at("/selected_memories/0"),
                    Some("alpha.md")
                );
                let sent = transport.received.lock().unwrap().pop().unwrap();
                let body: serde_json::Value =
                    serde_json::from_str(sent.body.as_deref().unwrap()).unwrap();
                assert_eq!(body["model"], model);
                assert_eq!(body["max_tokens"], capture["maxTokens"]);
                assert_eq!(body["output_config"]["format"], capture["format"]);
                assert!(body.get("tools").is_none() && body.get("tool_choice").is_none());
                assert!(body.get("temperature").is_none());
                let system = body["system"].as_array().unwrap();
                assert_eq!(system.len(), 2);
                assert!(system[0]["text"]
                    .as_str()
                    .unwrap()
                    .starts_with("x-anthropic-billing-header:"));
                assert_eq!(system[1]["text"], capture["system"]);
                assert_eq!(system[1]["cache_control"]["type"], "ephemeral");
                let messages = body["messages"].as_array().unwrap();
                let expected = capture["messages"].as_array().unwrap();
                assert_eq!(
                    messages.len(),
                    expected.len(),
                    "{model}, request {checked}: {messages:?}"
                );
                for (i, (row, reference)) in messages.iter().zip(expected).enumerate() {
                    assert_eq!(row["role"], reference["role"]);
                    let blocks = row["content"].as_array().unwrap();
                    assert_eq!(blocks.len(), 1);
                    assert_eq!(blocks[0]["text"], reference["text"]);
                    assert_eq!(
                        blocks[0]["cache_control"]["type"] == "ephemeral",
                        i == 0 || i + 1 == messages.len()
                    );
                }
                checked += 1;
            }
        }
        assert!(checked >= 3);
    }

    #[tokio::test]
    async fn memory_selector_358_keeps_unsupported_routes_and_other_queries_compatible() {
        let fixture: serde_json::Value = serde_json::from_str(include_str!(
            "../../../scripts/tests/fixtures/memory_selector_358.json"
        ))
        .unwrap();
        let record = &fixture["records"][0];
        let model = record["model"].as_str().unwrap();
        let capture = &record["requests"][0];
        let transport = memory_selector_transport(model);
        let client =
            structured_session_client_for_model(transport.clone(), None, false, false, model);
        let mut request = memory_selector_request(model, capture);
        request.query_source = QuerySource::Classifier;
        client.query(request).await.unwrap();
        let sent = transport.received.lock().unwrap().pop().unwrap();
        let body: serde_json::Value = serde_json::from_str(sent.body.as_deref().unwrap()).unwrap();
        assert_eq!(body["messages"].as_array().unwrap().len(), 1);
        assert!(body["output_config"]["format"].is_null());

        // Reuse the utility catalog's schema-disabled model, but drive it
        // through the same session path as an ordinary memory selection.
        let utility = ProviderSideQueryClient::new("fixture-only", None, transport.clone());
        let ProviderSideQueryBackend::Direct {
            client,
            transport: socket,
        } = utility.backend
        else {
            unreachable!()
        };
        let client = ProviderSideQueryClient::from_service(Arc::new(ApiService::new(
            Arc::new(client),
            socket,
            Default::default(),
            Default::default(),
            "test",
            None,
            None,
        )));
        let mut request = memory_selector_request(model, capture);
        request.enable_prompt_caching = false;
        let response = client.query(request).await.unwrap();
        assert_eq!(
            response
                .structured
                .unwrap()
                .string_at("/selected_memories/0"),
            Some("alpha.md")
        );
        let sent = transport.received.lock().unwrap().pop().unwrap();
        let body: serde_json::Value = serde_json::from_str(sent.body.as_deref().unwrap()).unwrap();
        assert!(body["output_config"]["format"].is_null());
        let rows = body["messages"].as_array().unwrap();
        assert_eq!(rows.len(), 2);
        assert!(rows
            .iter()
            .all(|row| row["content"][0].get("cache_control").is_none()));
    }

    #[tokio::test]
    async fn native_session_title_is_a_separate_structured_stream() {
        let transport = Arc::new(StreamStubTransport::text_response(
            r#"{"title":"Local session"}"#,
        ));
        let model = "claude-haiku-5-5";
        let client =
            structured_session_client_for_model(transport.clone(), None, false, true, model);
        let mut request = strict_req();
        request.model = model.into();
        request.query_source = QuerySource::Custom("session_title".into());
        request.temperature = None;
        request.max_tokens = None;
        request.schema = serde_json::json!({"type":"object","properties":{"title":{"type":"string"}},"required":["title"],"additionalProperties":false});
        let result = client
            .query_json_schema(request)
            .await
            .expect("title response");
        assert_eq!(result.value["title"], "Local session");
        let requests = transport.received_bodies.lock().unwrap();
        assert_eq!(requests.len(), 1);
        let body = &requests[0];
        assert_eq!(body["max_tokens"], 128_000);
        assert_eq!(
            body["output_config"]["format"]["schema"]["required"][0],
            "title"
        );
        assert_eq!(body["output_config"]["effort"], "medium");
        assert!(body.get("thinking").is_none());
    }

    /// Parent structured-output settings must not leak into an independent
    /// empty-tool JSON-schema side query.
    #[tokio::test]
    async fn session_json_schema_does_not_inherit_parent_forced_tool_choice() {
        let transport = Arc::new(StreamStubTransport::text_response("{\"ok\":true}"));
        let client = structured_session_client_for_model(
            transport.clone(),
            None,
            true,
            true,
            "claude-sonnet-4-6",
        );
        let mut request = strict_req();
        request.model = "claude-sonnet-4-6".into();
        let expected_schema = request.schema.clone();

        let response = client
            .query_json_schema(request)
            .await
            .expect("session structured query succeeds");
        assert_eq!(response.value, serde_json::json!({ "ok": true }));

        let received = transport.received_bodies.lock().unwrap();
        assert_eq!(received.len(), 1);
        let body = &received[0];
        assert!(
            body.get("tools").is_none(),
            "JSON-schema side query must not send tools: {body}"
        );
        assert!(
            body.get("tool_choice").is_none(),
            "parent forced StructuredOutput choice leaked into side query: {body}"
        );
        assert_eq!(
            body["output_config"]["format"],
            serde_json::json!({ "type": "json_schema", "schema": expected_schema }),
            "structured response format must remain on the wire"
        );
    }

    #[tokio::test]
    async fn registered_schema_query_completes_on_nonstreaming_route() {
        let model = "claude-sonnet-4-6";
        let transport = Arc::new(StubTransport::new(
            serde_json::json!({
                "id":"msg_complete", "type":"message", "role":"assistant", "model":model,
                "content":[{"type":"text","text":r#"{"ok":true}"#}],
                "stop_reason":"end_turn", "usage":{"input_tokens":7,"output_tokens":3}
            })
            .to_string(),
        ));
        let client =
            structured_session_client_for_model(transport.clone(), None, true, false, model);
        let probe = Arc::new(SchemaAttemptProbe::default());
        let ProviderSideQueryBackend::Session(service) = &client.backend else {
            unreachable!()
        };
        service.set_model_attempt_hooks(Arc::new(SchemaAttemptHooks(probe.clone())));
        let mut request = strict_req();
        request.model = model.into();
        request.model_attempt = Some(
            lingxi_core::host::ModelAttemptRun::new(Arc::new(()))
                .context(lingxi_core::host::ModelAttemptStage::Analyst, None)
                .unwrap(),
        );
        let response = client.query_json_schema(request).await.unwrap();
        assert_eq!(response.value, serde_json::json!({"ok":true}));
        assert!(probe.settled.load(std::sync::atomic::Ordering::SeqCst));
        let usages = probe.usages.lock().unwrap();
        let (usage, completeness) = usages.last().unwrap();
        assert_eq!(usage.counts().input_tokens, 7);
        assert_eq!(
            *completeness,
            llm_runtime::ModelAttemptUsageCompleteness::Complete
        );
        let received = transport.received.lock().unwrap();
        assert_eq!(received.len(), 1);
        let body: serde_json::Value =
            serde_json::from_str(received[0].body.as_deref().unwrap()).unwrap();
        assert_ne!(body["stream"], true);
        assert_eq!(body["output_config"]["format"]["type"], "json_schema");
        assert!(body.get("tool_choice").is_none());
    }

    /// F003: `query_json_schema` decodes the accumulated text as a strict
    /// `serde_json::from_str` — a complete, standalone JSON value.
    #[tokio::test]
    async fn query_json_schema_decodes_a_complete_valid_json_value() {
        let transport = Arc::new(StreamStubTransport::text_response("{\"ok\":true}"));
        let client = structured_session_client(transport, None);

        let resp = client
            .query_json_schema(strict_req())
            .await
            .expect("a complete JSON value decodes");
        assert_eq!(resp.value, serde_json::json!({ "ok": true }));
    }

    #[tokio::test]
    async fn query_json_schema_rejects_trailing_text_after_the_json_value() {
        // The model appended prose after an otherwise-valid JSON object —
        // `serde_json::from_str` rejects trailing non-whitespace, so this must
        // surface as a decode failure, not a silently-truncated parse.
        let transport = Arc::new(StreamStubTransport::text_response(
            "{\"ok\":true} hope that helps!",
        ));
        let client = structured_session_client(transport, None);

        let err = client
            .query_json_schema(strict_req())
            .await
            .expect_err("trailing prose after the JSON value must not decode");
        assert!(
            matches!(err, SideQueryError::InvalidResponse(_)),
            "got {err:?}"
        );
    }

    #[tokio::test]
    async fn query_json_schema_rejects_truncated_json() {
        // A response cut off mid-value (e.g. hit max_tokens) is not valid JSON.
        let transport = Arc::new(StreamStubTransport::text_response("{\"ok\":tr"));
        let client = structured_session_client(transport, None);

        let err = client
            .query_json_schema(strict_req())
            .await
            .expect_err("truncated JSON must not decode");
        assert!(
            matches!(err, SideQueryError::InvalidResponse(_)),
            "got {err:?}"
        );
    }

    #[derive(Default)]
    struct SchemaAttemptProbe {
        usages: Mutex<
            Vec<(
                llm_runtime::ExecutionUsage,
                llm_runtime::ModelAttemptUsageCompleteness,
            )>,
        >,
        settled: std::sync::atomic::AtomicBool,
    }

    struct SchemaAttemptLease(Arc<SchemaAttemptProbe>);
    struct SchemaAttemptHooks(Arc<SchemaAttemptProbe>);

    #[async_trait]
    impl llm_runtime::ModelAttemptHooks for SchemaAttemptHooks {
        async fn begin(
            &self,
            _: &lingxi_core::host::ModelAttemptContext,
            _: &LlmRequest,
            _: &llm_runtime::PreparedLlmCall,
        ) -> Result<Box<dyn llm_runtime::ModelAttemptLease>, LlmError> {
            Ok(Box::new(SchemaAttemptLease(self.0.clone())))
        }
    }

    impl llm_runtime::ModelAttemptLease for SchemaAttemptLease {
        fn mark_dispatched(&mut self) -> Result<(), LlmError> {
            Ok(())
        }
        fn observe_usage(
            &mut self,
            usage: &llm_runtime::ExecutionUsage,
            completeness: llm_runtime::ModelAttemptUsageCompleteness,
        ) {
            self.0
                .usages
                .lock()
                .unwrap()
                .push((usage.clone(), completeness));
        }
        fn finish(self: Box<Self>) -> Box<dyn llm_runtime::ModelAttemptSettlement> {
            self
        }
    }

    #[async_trait]
    impl llm_runtime::ModelAttemptSettlement for SchemaAttemptLease {
        async fn wait(self: Box<Self>) -> Result<(), LlmError> {
            self.0
                .settled
                .store(true, std::sync::atomic::Ordering::SeqCst);
            Ok(())
        }
    }

    #[tokio::test]
    async fn registered_schema_error_preserves_actual_usage_and_settles_before_parse() {
        let transport = Arc::new(StreamStubTransport::text_response("{\"ok\":tr"));
        let client = structured_session_client(transport.clone(), None);
        let probe = Arc::new(SchemaAttemptProbe::default());
        let ProviderSideQueryBackend::Session(service) = &client.backend else {
            unreachable!()
        };
        service.set_model_attempt_hooks(Arc::new(SchemaAttemptHooks(probe.clone())));
        let mut request = strict_req();
        request.model_attempt = Some(
            lingxi_core::host::ModelAttemptRun::new(Arc::new(()))
                .context(lingxi_core::host::ModelAttemptStage::Analyst, None)
                .unwrap(),
        );
        assert!(matches!(
            client.query_json_schema(request).await,
            Err(SideQueryError::InvalidResponse(_))
        ));
        assert!(probe.settled.load(std::sync::atomic::Ordering::SeqCst));
        let usages = probe.usages.lock().unwrap();
        let (usage, completeness) = usages.last().unwrap();
        assert_eq!(usage.counts().input_tokens, 1);
        assert_eq!(
            usage
                .counts()
                .output_tokens
                .saturating_sub(usage.counts().reasoning_tokens),
            1
        );
        assert_eq!(
            *completeness,
            llm_runtime::ModelAttemptUsageCompleteness::Complete
        );
        assert_eq!(transport.received_bodies.lock().unwrap().len(), 1);
    }

    /// F003: the Session backend previously dropped `temperature` and
    /// `query_source` on `query_json_schema` — `ApiService::stream_json_schema`
    /// took neither parameter, so the analyst's `temperature: Some(0.0)` never
    /// reached the wire and no `tengu_api_query_source` telemetry fired.
    #[tokio::test]
    async fn session_backend_forwards_temperature_and_query_source_for_structured_queries() {
        let transport = Arc::new(StreamStubTransport::text_response("{\"ok\":true}"));

        let sink = Arc::new(telemetry::InMemorySink::new());
        let bus = Arc::new(telemetry::AnalyticsBus::new());
        bus.attach_sink(sink.clone()).await;

        let client = structured_session_client(transport.clone(), Some(bus));

        let result = client
            .query_json_schema(strict_req())
            .await
            .expect("session structured query succeeds");
        assert_eq!(result.value, serde_json::json!({ "ok": true }));

        let received = transport.received_bodies.lock().unwrap();
        assert_eq!(received.len(), 1);
        assert_eq!(
            received[0]["temperature"].as_f64(),
            Some(0.0),
            "analyst temperature 0.0 must reach the wire: {}",
            received[0]
        );
        // F003 round 2: a strict structured query must never pair a
        // `temperature` override with the session's `thinking` config —
        // Anthropic rejects `temperature != 1` while extended thinking is
        // enabled, and `ThinkingConfig::default()` is `Adaptive` (session
        // thinking ON) so this pairing is live in the default desktop
        // configuration. The analyst contract is temperature=0, no
        // `thinking` field at all — same as `SideQueryRequest{thinking:
        // None}` used elsewhere.
        assert!(
            received[0].get("thinking").is_none(),
            "a temperature override must not be sent alongside a `thinking` \
             block — the analyst call must carry neither or override both: {}",
            received[0]
        );

        let events = sink.events().await;
        let query_source_event = events
            .iter()
            .find(|event| event.name == "tengu_api_query_source")
            .expect("tengu_api_query_source telemetry must fire for the analyst call");
        assert!(
            matches!(
                query_source_event.metadata.get("querySource"),
                Some(telemetry::AnalyticsValue::String(v)) if v == "fusion_analyst"
            ),
            "got {:?}",
            query_source_event.metadata.get("querySource")
        );
    }

    /// Round-3 review finding 4: a model whose vendored `models.dev` row says
    /// temperature control is unsupported
    /// (`ModelListing.metadata.temperature_control == Some(false)`, the value
    /// every listed gpt-5.6-*/kimi-* judge row in the real catalog carries)
    /// must never receive an explicit `temperature` override on the wire —
    /// otherwise the provider rejects the whole call outright and `analyze`
    /// deliberately does not retry a `SideQueryError::Api`, degrading the
    /// entire run to `AnalysisFailed` after every panel is already billed.
    #[tokio::test]
    async fn session_backend_withholds_temperature_from_a_model_that_declares_it_unsupported() {
        let transport = Arc::new(StreamStubTransport::text_response("{\"ok\":true}"));
        let config = ClientConfig {
            providers: vec![ProviderProfile {
                wire_profile: None,
                regions: llm_runtime::Region::all(),
                provider_id: ProviderId::AnthropicFirstParty,
                profile_name: "anthropic".to_string(),
                base_url: DEFAULT_BASE_URL.to_string(),
                protocol: ProtocolFamily::AnthropicMessages,
                auth: AuthStrategy::OAuthBearer,
                credential: CredentialConfig::Static {
                    id: "session-key".to_string(),
                },
                models: vec![ModelProfile {
                    display_model: "claude-sonnet-4-20250514".to_string(),
                    request_model: "claude-sonnet-4-20250514".to_string(),
                    billing_model: "claude-sonnet-4".to_string(),
                    aliases: vec![],
                    description: None,
                    // The vendored capability bit this fix must consult —
                    // real gpt-5.6-*/kimi-* judge rows carry this exact
                    // value (`llm-runtime/data/models-dev/openai.json` etc.,
                    // mapped by `catalog::map::to_metadata`).
                    metadata: lingxi_core::host::ModelMetadata {
                        temperature_control: Some(false),
                        ..Default::default()
                    },
                    capabilities: Capabilities {
                        streaming: true,
                        tools: true,
                        reasoning: true,
                        structured_output: true,
                        ..Capabilities::default()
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
        };
        let session_client = ModelRuntime::from_config(config)
            .expect("session client config")
            .with_credential_provider(Arc::new(StaticCredentialProvider::new(
                Credential::BearerToken("session-oauth-token".to_string()),
            )));
        let session_transport: Arc<dyn llm_runtime::Transport> = transport.clone();
        let service = Arc::new(llm_runtime::ApiService::new(
            Arc::new(session_client),
            session_transport,
            llm_runtime::SubscriberState::default(),
            llm_runtime::model::user_agent::UserAgentEnv::default(),
            "test",
            None,
            None,
        ));
        let client = ProviderSideQueryClient::from_service(service);

        let result = client
            .query_json_schema(strict_req())
            .await
            .expect("session structured query succeeds even though temperature is withheld");
        assert_eq!(result.value, serde_json::json!({ "ok": true }));

        let received = transport.received_bodies.lock().unwrap();
        assert_eq!(received.len(), 1);
        assert!(
            received[0].get("temperature").is_none(),
            "a model whose catalog row declares temperature control unsupported \
             must never receive an explicit temperature override: {}",
            received[0]
        );
    }
    pub(super) fn mock_anthropic_stream(response: &serde_json::Value) -> Vec<u8> {
        let mut message = response.clone();
        message["content"] = serde_json::json!([]);
        message["stop_reason"] = serde_json::Value::Null;
        let mut events = vec![serde_json::json!({"type":"message_start","message":message})];
        for (index, block) in response["content"].as_array().unwrap().iter().enumerate() {
            events.push(serde_json::json!({"type":"content_block_start","index":index,"content_block":{"type":"text","text":""}}));
            events.push(serde_json::json!({"type":"content_block_delta","index":index,"delta":{"type":"text_delta","text":block["text"]}}));
            events.push(serde_json::json!({"type":"content_block_stop","index":index}));
        }
        events.push(serde_json::json!({"type":"message_delta","delta":{"stop_reason":"end_turn","stop_sequence":null},"usage":{"output_tokens":1}}));
        events.push(serde_json::json!({"type":"message_stop"}));
        events
            .iter()
            .map(|event| {
                format!(
                    "event: {}\ndata: {}\n\n",
                    event["type"].as_str().unwrap(),
                    event
                )
            })
            .collect::<String>()
            .into_bytes()
    }

    #[test]
    fn compact_stream_selects_last_summary_assistant_instead_of_a_short_earlier_answer() {
        let response = llm_runtime::HistoryResponse {
            id: "response".into(),
            model: "gpt-6-luna".into(),
            content: [
                "t3u9a",
                "<summary>p9l4s=m6q1z; h1y6d=f8p2w</summary>",
                "later commentary",
            ]
            .into_iter()
            .map(|text| llm_runtime::ContentBlock::Text {
                text: text.into(),
                citations: None,
                cache_control: None,
            })
            .collect(),
            stop_reason: Some("end_turn".into()),
            stop_details: None,
            usage: Default::default(),
            cost: None,
            provider_metadata: lingxi_llm_client::protocol::JsonPayload::parse("{}").unwrap(),
            resumable: None,
        };
        let decoded = decode_fork_response(response, false, true, false, true);
        assert_eq!(
            decoded
                .response
                .text
                .as_ref()
                .and_then(|source| source.string_at("")),
            Some("<summary>p9l4s=m6q1z; h1y6d=f8p2w</summary>")
        );
    }

    #[tokio::test]
    async fn session_compaction_stream_collects_the_summary_after_an_earlier_answer() {
        let mut transport = StreamStubTransport::text_response("t3u9a");
        let mut extra = Vec::new();
        for (index, text) in [
            (1, "<summary>p9l4s=m6q1z; h1y6d=f8p2w</summary>"),
            (2, "later commentary"),
        ] {
            extra.extend([
                serde_json::json!({"type":"content_block_start","index":index,"content_block":{"type":"text","text":""}}).to_string(),
                serde_json::json!({"type":"content_block_delta","index":index,"delta":{"type":"text_delta","text":text}}).to_string(),
                serde_json::json!({"type":"content_block_stop","index":index}).to_string(),
            ]);
        }
        transport.frames.splice(4..4, extra);
        let transport = Arc::new(transport);
        let client = structured_session_client(transport.clone(), None);
        let mut request = req(None);
        request.model = "claude-sonnet-4-20250514".into();
        request.query_source = QuerySource::Compaction;
        let response = client.query(request).await.unwrap();
        assert_eq!(
            response.text.unwrap().string_at(""),
            Some("<summary>p9l4s=m6q1z; h1y6d=f8p2w</summary>")
        );
        let bodies = transport.received_bodies.lock().unwrap();
        assert_eq!(bodies.len(), 1);
        assert_eq!(bodies[0]["stream"], true);
    }

    #[tokio::test]
    async fn compaction_usage_observer_survives_real_sse_disconnect_without_double_counting() {
        for completed in [false, true] {
            let mut transport = StreamStubTransport::text_response("<summary>work</summary>");
            // Anthropic's final delta can omit input usage. The SDK supplies
            // a cumulative snapshot, rather than an output-only replacement.
            let mut terminal: serde_json::Value =
                serde_json::from_str(&transport.frames[4]).unwrap();
            terminal["usage"]
                .as_object_mut()
                .unwrap()
                .remove("input_tokens");
            transport.frames[4] = terminal.to_string();
            if !completed {
                transport.frames.pop();
            }
            let client = structured_session_client(Arc::new(transport), None);
            let mut request = req(None);
            request.model = "claude-sonnet-4-20250514".into();
            request.query_source = QuerySource::Compaction;
            request.api_attempts_left = Some(llm_runtime::ApiAttemptsLeft::new(1));
            let observer = crate::ForkedUsageObserver::default();
            let result = client
                .query_fork(
                    request,
                    ForkedSideQueryOptions {
                        usage_observer: Some(observer.clone()),
                        ..Default::default()
                    },
                )
                .await;
            let usage = observer
                .snapshot()
                .expect("SSE already supplied canonical usage");
            assert_eq!(
                (usage.tokens.input, usage.tokens.output),
                (1, 1),
                "message_start and message_delta are cumulative snapshots"
            );
            if completed {
                assert_eq!(result.unwrap().response.usage, usage);
            }
        }
    }

    #[tokio::test]
    async fn non_stream_compaction_observes_usage_through_the_physical_attempt() {
        let model = "claude-sonnet-4-20250514";
        let body = serde_json::json!({
            "id":"known-usage", "type":"message", "role":"assistant", "model":model,
            "content":[{"type":"text","text":"<summary>retained work</summary>"}],
            "stop_reason":"end_turn", "usage":{"input_tokens":42,"output_tokens":7}
        });
        let transport = Arc::new(StubTransport::new(body.to_string()));
        let mut provider = llm_runtime::builtin_presets()
            .providers
            .into_iter()
            .find(|profile| profile.profile_name == "anthropic")
            .unwrap();
        provider.auth = AuthStrategy::None;
        provider.credential = CredentialConfig::None;
        provider.models = vec![ModelProfile {
            request_model: model.into(),
            display_model: model.into(),
            billing_model: model.into(),
            aliases: Vec::new(),
            description: None,
            metadata: Default::default(),
            capabilities: Capabilities {
                streaming: false,
                tools: true,
                ..Default::default()
            },
        }];
        let runtime = ModelRuntime::from_config(ClientConfig {
            providers: vec![provider],
        })
        .unwrap();
        let service = llm_runtime::ApiService::new(
            Arc::new(runtime),
            transport,
            Default::default(),
            Default::default(),
            "test",
            None,
            None,
        );
        let client = ProviderSideQueryClient::from_service(Arc::new(service));
        let mut request = req(None);
        request.model = model.into();
        request.query_source = QuerySource::Compaction;
        let observer = crate::ForkedUsageObserver::default();
        let response = client
            .query_fork(
                request,
                ForkedSideQueryOptions {
                    usage_observer: Some(observer.clone()),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        let usage = observer
            .snapshot()
            .expect("unregistered WireAttempt observed before finish");
        assert_eq!((usage.tokens.input, usage.tokens.output), (42, 7));
        assert_eq!(response.response.usage, usage);
    }

    #[tokio::test]
    async fn non_stream_responses_compaction_prefers_the_phased_final_answer() {
        let model = "gpt-6-luna";
        let first_text = "  commentary before the answer  ";
        let summary =
            Utf16JsonProjection::parse(r#""<summary>retained \ud800work</summary>""#).unwrap();
        for (with_final_phase, with_commentary_phase) in
            [(true, true), (true, false), (false, false)]
        {
            let message = |id: &str, phase: &str, parts: &[&str]| {
                let content: Vec<_> = parts
                    .iter()
                    .map(|text| serde_json::json!({"type":"output_text", "text":text}))
                    .collect();
                let mut item = serde_json::json!({
                    "type":"message", "id":id, "role":"assistant", "status":"completed",
                    "content":content
                });
                if (phase == "final_answer" && with_final_phase)
                    || (phase == "commentary" && with_commentary_phase)
                {
                    item["phase"] = serde_json::json!(phase);
                }
                item
            };
            let body = serde_json::json!({
                "id":"resp_compact", "model":model, "status":"completed",
                "output":[
                    message("msg_start", "commentary", &[first_text]),
                    message("msg_summary", "final_answer", &[" <sum", "mary>retained work</summary> "]),
                    message("msg_progress", "commentary", &["<summary>progress update</summary>"]),
                ],
                "usage":{"input_tokens":42,"output_tokens":7,"total_tokens":49}
            });
            let transport = Arc::new(StubTransport::new(
                body.to_string()
                    .replace("retained work", r"retained \ud800work"),
            ));
            let mut provider = llm_runtime::builtin_presets()
                .providers
                .into_iter()
                .find(|provider| {
                    provider.profile_name == "openai"
                        && provider.protocol == ProtocolFamily::OpenAiResponses
                })
                .expect("OpenAI Responses profile");
            provider.auth = AuthStrategy::None;
            provider.credential = CredentialConfig::None;
            provider.supports_websockets = false;
            provider.models = vec![ModelProfile {
                request_model: model.into(),
                display_model: model.into(),
                billing_model: model.into(),
                aliases: Vec::new(),
                description: None,
                metadata: Default::default(),
                capabilities: Capabilities {
                    streaming: false,
                    ..Default::default()
                },
            }];
            let runtime = ModelRuntime::from_config(ClientConfig {
                providers: vec![provider],
            })
            .unwrap();
            let service = ApiService::new(
                Arc::new(runtime),
                transport.clone(),
                Default::default(),
                Default::default(),
                "test",
                None,
                None,
            );
            let client = ProviderSideQueryClient::from_service(Arc::new(service));
            let mut request = req(None);
            request.model = model.into();
            request.profile = Some("openai".into());
            request.temperature = None;
            request.query_source = QuerySource::Compaction;
            let response = client.query(request).await.unwrap();

            let expected_units = if with_final_phase {
                summary.string_units("").unwrap()
            } else {
                first_text.encode_utf16().collect()
            };
            assert_eq!(
                response.text.unwrap().string_units(""),
                Some(expected_units)
            );
            assert_eq!(transport.received.lock().unwrap().len(), 1);
        }
    }

    #[tokio::test]
    async fn direct_compaction_fork_requiring_usage_observation_rejects_before_dispatch() {
        let transport = Arc::new(StubTransport::new("{}"));
        let client = ProviderSideQueryClient::new("fixture-only", None, transport.clone());
        let mut request = req(None);
        request.query_source = QuerySource::Compaction;
        request.model_attempt = None;
        let observer = crate::ForkedUsageObserver::default();
        let result = client
            .query_fork(
                request,
                ForkedSideQueryOptions {
                    usage_observer: Some(observer.clone()),
                    ..Default::default()
                },
            )
            .await;
        assert!(matches!(result, Err(SideQueryError::InvalidResponse(_))));
        assert!(transport.received.lock().unwrap().is_empty());
        assert!(observer.snapshot().is_none());
    }

    #[tokio::test]
    async fn admitted_summary_rejects_a_client_without_partial_usage_observation() {
        let transport = Arc::new(StubTransport::new("{}"));
        let client = ProviderSideQueryClient::new("fixture-only", None, transport.clone());
        let observer = crate::ForkedUsageObserver::default();
        let result = client
            .query_with_dispatch_admission_and_usage_observer(
                req(None),
                llm_runtime::RequestDispatchAdmission::new(|| true),
                observer.clone(),
            )
            .await;
        assert!(matches!(result, Err(SideQueryError::InvalidResponse(_))));
        assert!(transport.received.lock().unwrap().is_empty());
        assert!(observer.snapshot().is_none());
    }

    #[tokio::test]
    async fn admitted_summary_observer_keeps_usage_after_real_sse_disconnect() {
        let mut transport = StreamStubTransport::text_response("continuation note");
        transport.frames.pop();
        let mut delta: serde_json::Value =
            serde_json::from_str(transport.frames.last().unwrap()).unwrap();
        delta["delta"]
            .as_object_mut()
            .unwrap()
            .remove("stop_reason");
        *transport.frames.last_mut().unwrap() = delta.to_string();
        let client = structured_session_client(Arc::new(transport), None);
        let mut request = req(None);
        request.model = "claude-sonnet-4-20250514".into();
        request.query_source = QuerySource::Compaction;
        request.api_attempts_left = Some(llm_runtime::ApiAttemptsLeft::new(1));
        let observer = crate::ForkedUsageObserver::default();
        let admitted = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let calls = admitted.clone();
        let result = client
            .query_with_dispatch_admission_and_usage_observer(
                request,
                llm_runtime::RequestDispatchAdmission::new(move || {
                    calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    true
                }),
                observer.clone(),
            )
            .await;
        assert!(matches!(
            result,
            Err(SideQueryError::Api(LlmError::StreamInterrupted { .. }))
        ));
        assert!(admitted.load(std::sync::atomic::Ordering::SeqCst) >= 1);
        let usage = observer
            .snapshot()
            .expect("observed paid usage survives failure");
        assert_eq!((usage.tokens.input, usage.tokens.output), (1, 1));
    }

    #[tokio::test]
    async fn compaction_usage_observer_survives_dropping_an_unfinished_stream() {
        use futures_util::{FutureExt, StreamExt};
        let observer = crate::ForkedUsageObserver::default();
        let mut partial = llm_runtime::ExecutionUsage::from_counts(llm_runtime::Usage {
            input_tokens: 42,
            output_tokens: 7,
            ..Default::default()
        });
        partial.report.state = llm_runtime::UsageState::Partial;
        let start = llm_runtime::HistoryEvent::MessageStart {
            response: Box::new(llm_runtime::HistoryResponse {
                id: "partial".into(),
                model: "provider-model".into(),
                content: Vec::new(),
                stop_reason: None,
                stop_details: None,
                resumable: None,
                usage: partial,
                cost: None,
                provider_metadata: lingxi_llm_client::protocol::JsonPayload::parse("{}").unwrap(),
            }),
        };
        let stream = futures_util::stream::iter([Ok(start)]).chain(futures_util::stream::pending());
        assert!(
            collect_completed_response_with_observer(stream, Some(observer.clone()))
                .now_or_never()
                .is_none(),
            "the pending future is dropped before message_stop"
        );
        let usage = observer.snapshot().unwrap();
        assert_eq!((usage.tokens.input, usage.tokens.output), (42, 7));
        let no_usage = crate::ForkedUsageObserver::default();
        observe_fork_usage(&no_usage, &llm_runtime::ExecutionUsage::default());
        let mut invalid = llm_runtime::ExecutionUsage::from_counts(llm_runtime::Usage {
            input_tokens: 999,
            ..Default::default()
        });
        invalid.report.state = llm_runtime::UsageState::Invalid;
        observe_fork_usage(&no_usage, &invalid);
        assert!(
            no_usage.snapshot().is_none(),
            "Missing/Invalid reports cannot manufacture counts"
        );
        let stream = futures_util::stream::pending();
        assert!(
            collect_completed_response_with_observer(stream, Some(no_usage.clone()))
                .now_or_never()
                .is_none()
        );
        assert!(
            no_usage.snapshot().is_none(),
            "unknown usage must remain unknown"
        );
    }
    #[test]
    fn compact_effort_uses_only_lower_levels_allowed_by_the_route() {
        let mut spec = llm_runtime::ReasoningControlSpec::default();
        assert_eq!(compact_effort("high", &spec), "high");
        spec.levels = vec!["high".into(), "medium".into()];
        assert_eq!(compact_effort("max", &spec), "medium");
        assert_eq!(compact_effort("low", &spec), "low");
        spec.levels.push("low".into());
        for level in ["medium", "high", "xhigh", "max"] {
            assert_eq!(compact_effort(level, &spec), "low");
        }
        for unchanged in ["none", "minimal", "disabled", "enabled", "custom"] {
            assert_eq!(compact_effort(unchanged, &spec), unchanged);
        }
        spec.mandatory_selection = Some(llm_runtime::ReasoningSelection::Level("high".into()));
        assert_eq!(compact_effort("high", &spec), "high");
    }

    #[tokio::test]
    async fn responses_compaction_http_preserves_the_last_summary_request() {
        let summary = "<summary>dictionary: p9l4s=m6q1z; h1y6d=f8p2w</summary>";
        let output = serde_json::json!({"type":"message","id":"msg_summary","role":"assistant","status":"completed","content":[{"type":"output_text","text":summary,"annotations":[]}]});
        for (provider_name, model) in [
            ("openai", "gpt-6-luna"),
            ("openai-chatgpt", "gpt-6-luna"),
            ("openai", "gpt-6.3-astra"),
            ("openai-chatgpt", "gpt-6.3-astra"),
        ] {
            let transport = Arc::new(StreamStubTransport {
            frames: vec![
                serde_json::json!({"type":"response.created","response":{"id":"resp_summary","model":model,"status":"in_progress","output":[]}}).to_string(),
                serde_json::json!({"type":"response.output_item.added","output_index":0,"item":{"type":"message","id":"msg_summary","role":"assistant","content":[]}}).to_string(),
                serde_json::json!({"type":"response.content_part.added","output_index":0,"content_index":0,"item_id":"msg_summary","part":{"type":"output_text","text":"","annotations":[]}}).to_string(),
                serde_json::json!({"type":"response.output_text.delta","output_index":0,"content_index":0,"item_id":"msg_summary","delta":summary}).to_string(),
                serde_json::json!({"type":"response.output_item.done","output_index":0,"item":output}).to_string(),
                serde_json::json!({"type":"response.completed","response":{"id":"resp_summary","model":model,"status":"completed","output":[output],"usage":{"input_tokens":10,"output_tokens":10,"total_tokens":20}}}).to_string(),
            ],
            received_bodies: Mutex::new(Vec::new()),
        });
            let mut provider = llm_runtime::builtin_presets()
                .providers
                .into_iter()
                .find(|provider| {
                    provider.profile_name == provider_name
                        && provider.protocol == ProtocolFamily::OpenAiResponses
                })
                .expect("OpenAI Responses profile");
            provider.auth = AuthStrategy::None;
            provider.credential = CredentialConfig::None;
            provider.supports_websockets = false;
            let runtime = ModelRuntime::from_config(ClientConfig {
                providers: vec![provider],
            })
            .unwrap();
            let service = llm_runtime::ApiService::new(
                Arc::new(runtime),
                transport.clone(),
                Default::default(),
                Default::default(),
                "test",
                None,
                None,
            );
            let client = ProviderSideQueryClient::from_service(Arc::new(service));
            let mut request = req(None);
            request.model = model.into();
            request.query_source = QuerySource::Compaction;
            request.max_tokens = None;
            request.effort = Some("max".into());
            let fixture: serde_json::Value = serde_json::from_str(include_str!(
                "../../compaction/tests/fixtures/claude_2_1_318_compact.json"
            ))
            .unwrap();
            let prompt = fixture["prompts"]
                .as_array()
                .unwrap()
                .iter()
                .find(|case| case["custom"].is_null())
                .unwrap()["expected"]
                .as_str()
                .unwrap();
            let mut message = ConversationMessage::user(MessageId::new(), String::new());
            if let ConversationMessage::User { content, .. } = &mut message {
                *content = vec![lingxi_core::types::ContentBlock::TextJsUtf16 {
                    text: prompt.into(),
                    utf16_code_units: prompt.encode_utf16().collect(),
                    citations: None,
                }];
            }
            request.messages = vec![
                ConversationMessage::user(MessageId::new(), "What is the value of p9l4s?".into()),
                message,
            ];
            let response = client.query(request).await.unwrap();
            assert_eq!(response.text.unwrap().string_at(""), Some(summary));
            let bodies = transport.received_bodies.lock().unwrap();
            assert_eq!(bodies.len(), 1);
            assert_eq!(bodies[0]["model"], model);
            assert_eq!(bodies[0]["reasoning"]["effort"], "low", "{provider_name}");
            assert!(bodies[0].get("max_output_tokens").is_none());
            let input = bodies[0]["input"].as_array().unwrap();
            assert_eq!(
                input.last().unwrap()["content"]
                    .as_array()
                    .unwrap()
                    .last()
                    .unwrap()["text"],
                prompt,
                "{:#}",
                bodies[0]
            );
            assert!(bodies[0].get("previous_response_id").is_none());
        }
    }

    #[test]
    fn compact_response_selection_matches_official_318_oracle() {
        let fixture: serde_json::Value = serde_json::from_str(include_str!(
            "../../compaction/tests/fixtures/claude_2_1_318_compact.json"
        ))
        .unwrap();
        for case in fixture["responseSelection"].as_array().unwrap() {
            let parts = case["parts"].as_array().unwrap();
            let response = llm_runtime::HistoryResponse {
                id: "response".into(),
                model: "gpt-6-luna".into(),
                content: parts
                    .iter()
                    .map(|text| llm_runtime::ContentBlock::Text {
                        text: text.as_str().unwrap().into(),
                        citations: None,
                        cache_control: None,
                    })
                    .collect(),
                stop_reason: Some("end_turn".into()),
                stop_details: None,
                usage: Default::default(),
                cost: None,
                provider_metadata: lingxi_llm_client::protocol::JsonPayload::parse("{}").unwrap(),
                resumable: None,
            };
            let selected = case["selected"]
                .as_u64()
                .and_then(|index| parts[index as usize].as_str())
                .map(lingxi_core::host::effort::trim_js_whitespace)
                .filter(|text| !text.is_empty());
            let decoded = decode_fork_response(response, false, true, false, true);
            assert_eq!(
                decoded
                    .response
                    .text
                    .as_ref()
                    .and_then(|source| source.string_at("")),
                selected
            );
        }
    }
}
