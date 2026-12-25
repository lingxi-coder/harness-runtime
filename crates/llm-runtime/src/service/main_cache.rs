//! Main conversation hints on the selected route's private SDK input.
//! Never mutate logical history or carry generated hints across fallback routes.
use super::request::{request_query_source_category, QuerySourceCategory};
use lingxi_llm_client::protocol::{ConversationMessage, JsonPayload};
use lingxi_llm_client::{
    codecs::{openai::responses::OpenAiResponsesCodec, CodecContext, WireCodec},
    protocol::{
        AuthStrategy, CacheBreakpoint, CachePosition, CacheTtl, ChatRequest, ContentBlock,
        MessageRole, OpenAiPromptCacheMode, OpenAiPromptCacheOptions, OpenAiPromptCacheTtl,
        PromptCachePolicy, ProtocolFamily, ProviderProfile,
    },
    RequestMode,
};
use std::sync::{Arc, Mutex};

pub(crate) fn project_main_cache(
    request: &crate::LlmRequest,
    input: &mut ChatRequest,
    profile: &ProviderProfile,
    model: &str,
    auth: AuthStrategy,
    mode: RequestMode,
) {
    // A summarizer replays the parent before appending its own instructions.
    // It must use the same developer and tool-result encoding to reuse that prefix.
    let compact = request.execution.query_source.as_deref() == Some("compaction")
        && request.execution.enable_prompt_caching == Some(true);
    if profile.protocol != ProtocolFamily::OpenAiResponses
        || profile.provider_id.as_str() != "openai"
        || !matches!(auth, AuthStrategy::ApiKey | AuthStrategy::Bearer)
        || !matches!(mode, RequestMode::Complete | RequestMode::Stream)
        || (!compact && request_query_source_category(request) != Some(QuerySourceCategory::Main))
        || request.execution.enable_prompt_caching == Some(false)
        || (request.execution.sdk_manual_compaction && !compact)
        || input.prompt_cache != PromptCachePolicy::default()
        || input.controls.responses.prompt_cache_key.is_some()
        || ["instructions", "input", "previous_response_id"]
            .iter()
            .any(|k| profile.extra["body"].get(*k).is_some())
        || lingxi_core::host::env::is_env_truthy(
            std::env::var("DISABLE_PROMPT_CACHING").ok().as_deref(),
        )
    {
        return;
    }

    // Validate only the cache capability. The SDK validates the actual tools,
    // inference controls and other request fields at final preparation.
    let context = CodecContext::new(profile, model, mode);
    let mut probe = ChatRequest::new(model);
    probe.messages.push(ConversationMessage::user_text("cache"));
    probe.prompt_cache = PromptCachePolicy {
        // Session UUID survives restart. Never send arbitrary host strings or
        // generate a fresh routing key when there is no stable owner.
        prompt_cache_key: request
            .execution
            .request_session_id
            .as_deref()
            .and_then(|s| uuid::Uuid::parse_str(s).ok())
            .filter(|id| !id.is_nil())
            .map(|id| format!("main:{id}")),
        prompt_cache_options: Some(OpenAiPromptCacheOptions {
            mode: Some(OpenAiPromptCacheMode::Implicit),
            ttl: Some(OpenAiPromptCacheTtl::ThirtyMinutes),
        }),
        breakpoints: vec![point(CachePosition::Message { index: 0, block: 0 })],
        ..Default::default()
    };
    if OpenAiResponsesCodec
        .validate_request(&probe, &context)
        .is_err()
    {
        tracing::debug!(target:"lingxi::prompt_cache", "Responses cache controls unsupported");
        return;
    }

    // The projection only appends a transient item. All earlier message
    // coordinates (including exact UTF-16 overrides) remain identical.
    let stable_len = input.messages.len();
    separate_current_reminder(request, input);
    let mut policy = probe.prompt_cache;
    policy.breakpoints.clear();
    if let Some(index) = input.system.iter().rposition(|b| !b.is_empty()) {
        policy
            .breakpoints
            .push(point(CachePosition::System { index }));
    }
    let first_history = policy.breakpoints.len();
    for (index, message) in input.messages[..stable_len].iter().enumerate().rev() {
        if message.role != MessageRole::User {
            continue;
        }
        if let Some(block) = message.content.iter().rposition(eligible_boundary) {
            policy
                .breakpoints
                .push(point(CachePosition::Message { index, block }));
            if policy.breakpoints.len() == first_history + 2 {
                break;
            }
        }
    }
    if policy.breakpoints.is_empty() {
        return;
    }
    policy.breakpoints[first_history..].reverse();
    input.prompt_cache = policy;
    normalize_outputs(input, request.execution.tool_arrays.as_ref());
}

fn point(position: CachePosition) -> CacheBreakpoint {
    CacheBreakpoint {
        position,
        ttl: CacheTtl::ThirtyMinutes,
        scope: None,
    }
}

// Discard just the ineligible point, not the other valid boundaries. Never
// replace a caller-provided marker nested in a structured tool result.
fn eligible_boundary(b: &ContentBlock) -> bool {
    match b {
        ContentBlock::Text { text, .. } | ContentBlock::TextJsUtf16 { text, .. } => {
            !text.is_empty()
        }
        ContentBlock::ToolResult {
            content,
            blocks: None,
            ..
        } => {
            let raw = content.as_json_source().trim();
            raw.starts_with('"') && raw.len() > 2
        }
        ContentBlock::ToolResult {
            blocks: Some(parts),
            ..
        } => {
            let Some(last) = parts
                .array_len("")
                .and_then(|n| n.checked_sub(1))
                .and_then(|i| parts.array_item(i))
            else {
                return false;
            };
            last.string_at("/type").as_deref() == Some("input_text")
                && last
                    .raw_source_at("/text")
                    .is_some_and(|raw| raw.starts_with('"') && raw.len() > 2)
                && last.raw_source_at("/prompt_cache_breakpoint").is_none()
        }
        _ => false,
    }
}

fn reminder_text(block: &ContentBlock) -> Option<&str> {
    let ContentBlock::Text { text, .. } = block else {
        return None;
    };
    text.trim()
        .strip_prefix("<system-reminder>")?
        .strip_suffix("</system-reminder>")
        .map(str::trim)
}

fn move_seam_newline(from: &mut ContentBlock, to: &mut ContentBlock) {
    let ContentBlock::Text { text: from, .. } = from else {
        return;
    };
    if !from.ends_with('\n') {
        return;
    }
    match to {
        ContentBlock::Text { text, .. } => text.push('\n'),
        ContentBlock::TextJsUtf16 {
            text,
            utf16_code_units,
            ..
        } => {
            text.push('\n');
            utf16_code_units.push(u16::from(b'\n'));
        }
        _ => return,
    }
    from.pop();
}

// Typed attachments are appended by join_typed_attachment_content without a
// seam newline. Never trim or move a character from the user's preceding text.
// Work only on the latest turn: older history never moves or gets reindexed.
fn separate_current_reminder(request: &crate::LlmRequest, input: &mut ChatRequest) {
    let e = &request.execution;
    if e.cache_attachment_ids.is_empty() {
        return;
    }
    let Some(index) = input.messages.len().checked_sub(1) else {
        return;
    };
    let m = &mut input.messages[index];
    let Some(sources) = e.request_content_source_ids.get(index) else {
        return;
    };
    if m.role != MessageRole::User
        || !m.native_options.is_empty()
        || m.content.len() < 2
        || sources.len() != m.content.len()
        || e.request_content_source_ids.len() != index + 1
        || sources.iter().any(|ids| ids.len() != 1)
    {
        return;
    }
    if !e.message_json_string_overrides.is_empty() {
        let prefix = format!("/messages/{index}/");
        if e.message_json_string_overrides
            .keys()
            .any(|p| p.starts_with(&prefix))
        {
            return;
        }
    }
    let typed = |i: usize| sources[i].is_subset(&e.cache_attachment_ids);
    let reminder = |i: usize| typed(i) && reminder_text(&m.content[i]).is_some();
    let Some(end) = (0..m.content.len()).rfind(|&i| !reminder(i)) else {
        return;
    };
    // Responses already emits a separate item for a tool result. It still
    // needs the explicit boundary when a typed reminder follows that item.
    if typed(end) || !eligible_boundary(&m.content[end]) {
        return;
    }
    // Native packing places the periodic task nudge before the user. Move
    // only that known attachment across plain user text; never cross media,
    // other attachments or ambiguous sources.
    let mut split = end + 1;
    if let Some(i) = (0..end).rev().find(|&i| typed(i)) {
        if reminder_text(&m.content[i]).is_some_and(|body| {
            body.starts_with("The task tools haven't been used recently.")
                || body.starts_with("The TodoWrite tool hasn't been used recently.")
        }) && m.content[i + 1..=end]
            .iter()
            .all(|b| matches!(b, ContentBlock::Text { .. }))
        {
            // The user text's seam newline sits on the text before it. Without
            // the reminder that is the preceding block, so return it there.
            if let [.., before, reminder] = &mut m.content[..=i] {
                move_seam_newline(reminder, before);
            }
            m.content[i..=end].rotate_left(1);
            split -= 1;
        }
    }
    if split < m.content.len() {
        let content = m.content.split_off(split);
        input.messages.push(ConversationMessage {
            role: MessageRole::User,
            content,
            native_options: Vec::new(),
        });
    }
}

// Shared only by one conversation's projection cache. A hit requires the
// actual scalar JSON source, never a message id or tool call id alone.
type OutputRows = Vec<JsonPayload>;
#[derive(Default, Clone)]
pub(crate) struct ToolArrays(Arc<Mutex<Arc<OutputRows>>>);
impl std::fmt::Debug for ToolArrays {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("ToolArrays")
    }
}
impl PartialEq for ToolArrays {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}

const PREFIX: &str = r#"[{"type":"input_text","text":"#;
const SUFFIX: &str = "}]";
const MAX_BYTES: usize = 4 * 1024 * 1024;
const MAX_ROWS: usize = 1024;

fn normalize_outputs(input: &mut ChatRequest, cache: Option<&ToolArrays>) {
    let old = cache.map(|c| c.0.lock().unwrap_or_else(|e| e.into_inner()).clone());
    let mut rows = Vec::new();
    let mut budget = MAX_BYTES;
    let mut misses = 0usize;
    let mut hits = 0usize;
    for message in &mut input.messages {
        if message.role != MessageRole::User {
            continue;
        }
        for block in &mut message.content {
            let ContentBlock::ToolResult {
                content, blocks, ..
            } = block
            else {
                continue;
            };
            if blocks.is_some() {
                continue;
            }
            let raw = content.as_json_source();
            if !raw.trim_start().starts_with('"') {
                continue;
            }
            let size = PREFIX.len() + raw.len() + SUFFIX.len();
            let keep = cache.is_some() && size <= budget && rows.len() < MAX_ROWS;
            let existing = old.as_ref().and_then(|v| v.get(rows.len())).filter(|v| {
                keep && v
                    .as_json_source()
                    .strip_prefix(PREFIX)
                    .and_then(|s| s.strip_suffix(SUFFIX))
                    == Some(raw)
            });
            let array = if let Some(value) = existing {
                hits += 1;
                value.clone()
            } else {
                misses += 1;
                let Ok(value) = JsonPayload::parse(&format!("{PREFIX}{raw}{SUFFIX}")) else {
                    tracing::warn!(target:"lingxi::prompt_cache","tool output array conversion failed");
                    continue;
                };
                value
            };
            if keep {
                budget -= size;
                rows.push(array.clone());
            }
            *blocks = Some(array);
        }
    }
    if let Some(cache) = cache {
        if misses > 0 || old.as_ref().is_some_and(|v| v.len() != rows.len()) {
            *cache.0.lock().unwrap_or_else(|e| e.into_inner()) = Arc::new(rows);
        }
    }
    if hits + misses > 0 {
        tracing::info!(target:"lingxi::prompt_cache",hits,misses,retained_bytes=MAX_BYTES-budget,"Responses tool output projection");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{ClientConfig, Credential, LlmRequest, ModelRuntime, StaticCredentialProvider};
    use lingxi_llm_client::protocol::{ConversationMessage, SystemBlock};
    use serde_json::{json, Value};
    use std::sync::Arc;
    const MODEL: &str = "gpt-6.3-astra";

    fn runtime(model: &str, endpoint: &str) -> ModelRuntime {
        let config: ClientConfig = serde_json::from_value(json!({"providers":[{
            "provider_id":"open_ai","profile_name":"main-cache","base_url":endpoint,
            "protocol":"open_ai_responses","auth":"api_key",
            "credential":{"type":"host_managed","id":"synthetic"},
            "models":[{"display_model":"alias","request_model":model,"billing_model":model,
                "capabilities":{"streaming":true,"tools":true,"vision":false,"documents":false,"reasoning":true,"structured_output":true}}]
        }]})).unwrap();
        ModelRuntime::from_config(config)
            .unwrap()
            .with_credential_provider(Arc::new(StaticCredentialProvider::new(Credential::ApiKey(
                "synthetic".into(),
            ))))
    }
    fn request() -> LlmRequest {
        let mut r = LlmRequest::new("alias")
            .with_profile("main-cache")
            .with_user_text("stable history");
        r.execution.query_source = Some("repl_main_thread".into());
        r.input.system.push(SystemBlock::new("stable rules"));
        r.input.system.push(SystemBlock::new("second rule"));
        r.input.max_tokens = Some(128);
        r
    }
    async fn body(rt: &ModelRuntime, r: &LlmRequest) -> Value {
        let p = rt.prepare(r).await.unwrap();
        serde_json::from_slice(&p.provider_request.wire_body_bytes().unwrap()).unwrap()
    }
    #[tokio::test]
    async fn main_cache_keeps_stable_prefix_across_reminder_removal() {
        let rt = runtime(MODEL, "https://api.openai.com/v1");
        for stream in [false, true] {
            let mut r = request();
            r.stream = stream;
            r.input.messages[0] = ConversationMessage::user_text("stable history\n");
            r.input.messages[0].content.extend(
                ConversationMessage::user_text("<system-reminder>temporary</system-reminder>")
                    .content,
            );
            let id = lingxi_core::types::MessageId::new();
            r.execution.cache_attachment_ids.insert(id);
            r.execution.request_content_source_ids = vec![vec![
                [lingxi_core::types::MessageId::new()].into_iter().collect(),
                [id].into_iter().collect(),
            ]];
            let first = body(&rt, &r).await;
            assert!(first.get("instructions").is_none());
            assert_eq!(first["input"][0]["role"], "developer");
            assert_eq!(
                first["input"][0]["content"][2]["prompt_cache_breakpoint"]["mode"],
                "explicit"
            );
            assert_eq!(
                first["input"][1]["content"][0]["prompt_cache_breakpoint"]["mode"],
                "explicit"
            );
            assert_eq!(
                first["input"][2]["content"][0]["text"],
                "<system-reminder>temporary</system-reminder>"
            );
            assert!(first["input"][2]["content"][0]
                .get("prompt_cache_breakpoint")
                .is_none());
            r.input.messages[0] = ConversationMessage::user_text("stable history\n");
            r.input
                .messages
                .push(ConversationMessage::user_text("next"));
            let next = body(&rt, &r).await;
            assert_eq!(first["input"][0], next["input"][0]);
            assert_eq!(
                first["input"][1]["content"][0],
                next["input"][1]["content"][0]
            );
            assert_eq!(r.input.prompt_cache, PromptCachePolicy::default());
        }
    }

    #[tokio::test]
    async fn main_cache_respects_model_endpoint_source_and_opt_out() {
        for (model, endpoint, source, enabled) in [
            ("gpt-5.4", "https://api.openai.com/v1", "sdk", true),
            (MODEL, "https://example.invalid/v1", "sdk", true),
            (MODEL, "https://api.openai.com/v1", "agent:explore", true),
            (MODEL, "https://api.openai.com/v1", "sdk", false),
        ] {
            let mut r = request();
            r.execution.query_source = Some(source.into());
            r.execution.enable_prompt_caching = Some(enabled);
            let b = body(&runtime(model, endpoint), &r).await;
            assert_eq!(b["instructions"], "stable rules\n\nsecond rule");
            assert!(b.get("prompt_cache_options").is_none());
        }
    }

    #[tokio::test]
    async fn main_cache_uses_typed_task_attachment_before_user_input() {
        let rt = runtime(MODEL, "https://api.openai.com/v1");
        let mut r = request();
        let reminder =
            "<system-reminder>\nThe task tools haven't been used recently.\n</system-reminder>\n";
        r.input.messages[0].content.insert(
            0,
            ConversationMessage::user_text(reminder).content.remove(0),
        );
        let untrusted = body(&rt, &r).await;
        assert_eq!(untrusted["input"][1]["content"][0]["text"], reminder);
        let id = lingxi_core::types::MessageId::new();
        r.execution.cache_attachment_ids.insert(id);
        r.execution.request_content_source_ids = vec![vec![
            [id].into_iter().collect(),
            [lingxi_core::types::MessageId::new()].into_iter().collect(),
        ]];
        let typed = body(&rt, &r).await;
        assert_eq!(typed["input"][1]["content"][0]["text"], "stable history");
        assert_eq!(
            typed["input"][1]["content"][0]["prompt_cache_breakpoint"]["mode"],
            "explicit"
        );
        assert_eq!(typed["input"][2]["content"][0]["text"], reminder);
    }

    struct NeverTransport;
    impl crate::test_support::FixtureTransport for NeverTransport {
        fn execute<'a>(
            &'a self,
            _: &'a crate::ProviderRequest,
        ) -> crate::BoxFuture<'a, Result<crate::ProviderResponse, crate::LlmError>> {
            Box::pin(async { panic!("request assembly never calls a provider") })
        }
        fn open_stream<'a>(
            &'a self,
            _: &'a crate::ProviderRequest,
        ) -> crate::BoxFuture<'a, Result<crate::StreamingResponse, crate::LlmError>> {
            Box::pin(async { panic!("request assembly never calls a provider") })
        }
    }
    llm_runtime::impl_fixture_transport!(NeverTransport);

    /// The request builder ends the last attachment before the user's text with
    /// a newline. A one-turn reminder must not take that newline with it.
    #[tokio::test]
    async fn one_turn_reminder_leaves_earlier_attachments_unchanged() {
        use lingxi_core::types::{ConversationMessage as Row, MessageId};
        let rt = Arc::new(runtime(MODEL, "https://api.openai.com/v1"));
        let service = crate::service::ApiService::new(
            rt.clone(),
            Arc::new(NeverTransport),
            crate::SubscriberState::default(),
            crate::model::user_agent::UserAgentEnv::default(),
            "test",
            None,
            None,
        );
        let row = |text: &str| Row::user_meta(MessageId::new(), text.into());
        let environment = row("<system-reminder>\nenvironment\n</system-reminder>");
        let model = row("<system-reminder>\nmodel\n</system-reminder>");
        let reminder = row(
            "<system-reminder>\nThe task tools haven't been used recently.\n</system-reminder>",
        );
        let user = Row::user(MessageId::new(), "question".into());
        let typed = [&environment, &model, &reminder]
            .map(Row::id)
            .into_iter()
            .collect();
        let build = |rows: Vec<Row>| {
            let mut request = service
                .build_main_request(
                    "alias",
                    Some("main-cache"),
                    None,
                    rows,
                    Vec::new(),
                    false,
                    Some(128),
                    false,
                    crate::PromptCacheQuerySource::Named("repl_main_thread"),
                    None,
                    &[],
                    &typed,
                    &Default::default(),
                )
                .unwrap();
            request.execution.query_source = Some("repl_main_thread".into());
            request
        };
        for attachments in [
            vec![],
            vec![environment.clone()],
            vec![environment.clone(), model.clone()],
        ] {
            let with = [attachments.clone(), vec![reminder.clone(), user.clone()]].concat();
            let without = [attachments, vec![user.clone()]].concat();
            let first = body(&rt, &build(with)).await;
            let next = body(&rt, &build(without)).await;
            assert_eq!(first["input"].as_array().unwrap().len(), 2);
            assert_eq!(first["input"][0], next["input"][0]);
        }
    }

    #[test]
    fn main_cache_does_not_replace_other_routes_or_explicit_policy() {
        let mut r = request();
        r.execution.query_source = Some("sdk".into());
        let profile: ProviderProfile = serde_json::from_value(json!({
            "provider_id":"openai", "profile_name":"main-cache",
            "base_url":"https://api.openai.com/v1","protocol":"open_ai_responses",
            "auth":"api_key","models":[{"display_model":"alias","request_model":MODEL,"billing_model":MODEL}]
        })).unwrap();
        for (provider, protocol, auth) in [
            (
                "anthropic",
                ProtocolFamily::AnthropicMessages,
                AuthStrategy::ApiKey,
            ),
            ("openai", ProtocolFamily::OpenAiChat, AuthStrategy::ApiKey),
            (
                "openrouter",
                ProtocolFamily::OpenAiResponses,
                AuthStrategy::Bearer,
            ),
            (
                "openai",
                ProtocolFamily::OpenAiResponses,
                AuthStrategy::ChatGptPlan,
            ),
            (
                "openai",
                ProtocolFamily::OpenAiResponses,
                AuthStrategy::OAuthBearer,
            ),
        ] {
            let mut route = profile.clone();
            route.provider_id = provider.into();
            route.protocol = protocol;
            let mut input = r.input.clone();
            project_main_cache(&r, &mut input, &route, MODEL, auth, RequestMode::Stream);
            assert_eq!(input.prompt_cache, PromptCachePolicy::default());
        }
        let mut input = r.input.clone();
        input.prompt_cache.prompt_cache_key = Some("explicit".into());
        let original = input.prompt_cache.clone();
        project_main_cache(
            &r,
            &mut input,
            &profile,
            MODEL,
            AuthStrategy::ApiKey,
            RequestMode::Complete,
        );
        assert_eq!(input.prompt_cache, original);
    }

    #[tokio::test]
    async fn main_cache_tool_output_shape_survives_moving_boundary() {
        let rt = runtime(MODEL, "https://api.openai.com/v1");
        let mut r = request();
        r.input.messages[0].content[0] = serde_json::from_value(json!({
            "type":"tool_result", "tool_use_id":"call_1", "content":"stable tool output"
        }))
        .unwrap();
        let initial = body(&rt, &r).await;
        let mut expected = initial["input"][1].clone();
        assert!(expected["output"][0]
            .as_object_mut()
            .unwrap()
            .remove("prompt_cache_breakpoint")
            .is_some());
        for text in ["two", "three"] {
            r.input.messages.push(ConversationMessage::user_text(text));
        }
        assert_eq!(body(&rt, &r).await["input"][1], expected);
    }

    #[test]
    fn handwritten_tags_mixed_sources_and_user_newlines_are_preserved() {
        let mut r = request();
        let mut m = ConversationMessage::user_text("unchanged\n\n");
        m.content.extend(
            ConversationMessage::user_text("<system-reminder>private quote</system-reminder>")
                .content,
        );
        r.input.messages[0] = m;
        let original = r.input.messages.clone();
        let user = lingxi_core::types::MessageId::new();
        let attachment = lingxi_core::types::MessageId::new();
        r.execution.request_content_source_ids = vec![vec![
            [user].into_iter().collect(),
            [user].into_iter().collect(),
        ]];
        r.execution.cache_attachment_ids.insert(attachment);
        for ids in [vec![user], vec![user, attachment], vec![]] {
            r.execution.request_content_source_ids[0][1] = ids.into_iter().collect();
            let mut input = r.input.clone();
            separate_current_reminder(&r, &mut input);
            assert_eq!(input.messages, original);
        }
        r.execution.request_content_source_ids[0][1] = [attachment].into_iter().collect();
        r.execution
            .message_json_string_overrides
            .insert("/messages/0/content/1/text".into(), vec![0xd800]);
        let mut input = r.input.clone();
        separate_current_reminder(&r, &mut input);
        assert_eq!(input.messages, original);
        // Move the exact override into earlier history. Only the final turn
        // may split, irrespective of the number of identical older rows.
        r.input.messages = vec![original[0].clone(); 1024];
        r.execution.request_content_source_ids =
            vec![r.execution.request_content_source_ids[0].clone(); 1024];
        let mut input = r.input.clone();
        separate_current_reminder(&r, &mut input);
        assert_eq!(input.messages.len(), 1025);
        assert_eq!(&input.messages[..1023], &r.input.messages[..1023]);
        assert_eq!(input.messages[1023].text(), "unchanged\n\n");
        assert_eq!(
            input.messages[1024].text(),
            "<system-reminder>private quote</system-reminder>"
        );
    }

    #[test]
    fn cached_arrays_share_exact_bytes_and_release_removed_or_oversized_outputs() {
        let cache = ToolArrays::default();
        let mut r = request();
        r.input.messages[0].content[0] = serde_json::from_value(json!({
            "type":"tool_result","tool_use_id":"same","content":"seed"
        }))
        .unwrap();
        let run = |payload: JsonPayload| {
            let mut input = r.input.clone();
            let ContentBlock::ToolResult { content, .. } = &mut input.messages[0].content[0] else {
                unreachable!()
            };
            *content = payload;
            normalize_outputs(&mut input, Some(&cache));
            let ContentBlock::ToolResult {
                blocks: Some(parts),
                ..
            } = &input.messages[0].content[0]
            else {
                unreachable!()
            };
            parts.clone()
        };
        let source = JsonPayload::string_from_utf16_code_units(&[0xd800, 0x41]);
        let first = run(source.clone());
        assert_eq!(
            first.raw_source_at("/0/text").unwrap(),
            source.as_json_source()
        );
        let second = run(source);
        assert!(std::ptr::eq(
            first.as_json_source(),
            second.as_json_source()
        ));
        let changed = run(JsonPayload::string("changed"));
        assert_eq!(changed.string_at("/0/text").as_deref(), Some("changed"));
        assert!(!format!("{cache:?}").contains("changed"));
        normalize_outputs(&mut ChatRequest::new(MODEL), Some(&cache));
        assert!(cache.0.lock().unwrap().is_empty());
        run(JsonPayload::string(&"x".repeat(MAX_BYTES)));
        assert!(cache.0.lock().unwrap().is_empty());
        let mut many = r.input.clone();
        many.messages = vec![many.messages[0].clone(); MAX_ROWS + 1];
        normalize_outputs(&mut many, Some(&cache));
        assert_eq!(cache.0.lock().unwrap().len(), MAX_ROWS);
    }

    #[test]
    fn invalid_structured_point_does_not_remove_other_boundaries() {
        let mut input = request().input;
        let mut message = ConversationMessage::user_text("keep");
        let mut tool: ContentBlock = serde_json::from_value(json!({
            "type":"tool_result","tool_use_id":"tool","content":""
        }))
        .unwrap();
        if let ContentBlock::ToolResult { blocks, .. } = &mut tool {
            *blocks = Some(JsonPayload::parse(r#"[{"type":"input_text","text":""}]"#).unwrap());
        }
        message.content.push(tool);
        input.messages.push(message);
        assert_eq!(
            input.messages[1]
                .content
                .iter()
                .rposition(eligible_boundary),
            Some(0)
        );
    }

    #[tokio::test]
    async fn marker_stays_on_tool_result_when_transient_reminder_follows() {
        let rt = runtime(MODEL, "https://api.openai.com/v1");
        let mut r = request();
        r.input.messages[0].content[0] = serde_json::from_value(json!({
            "type":"tool_result","tool_use_id":"call_1","content":"large output"
        }))
        .unwrap();
        r.input.messages[0].content.extend(
            ConversationMessage::user_text("<system-reminder>one turn</system-reminder>").content,
        );
        let id = lingxi_core::types::MessageId::new();
        r.execution.cache_attachment_ids.insert(id);
        r.execution.request_content_source_ids = vec![vec![
            [lingxi_core::types::MessageId::new()].into_iter().collect(),
            [id].into_iter().collect(),
        ]];
        let a = body(&rt, &r).await;
        assert_eq!(
            a["input"][1]["output"][0]["prompt_cache_breakpoint"]["mode"],
            "explicit"
        );
        assert!(a["input"][2]["content"][0]
            .get("prompt_cache_breakpoint")
            .is_none());
        r.input.messages[0].content.pop();
        let b = body(&rt, &r).await;
        assert_eq!(a["input"][1], b["input"][1]);
    }

    #[tokio::test]
    async fn main_and_summary_share_routing_and_wire_layout_after_restart() {
        let id = uuid::Uuid::new_v4().to_string();
        let mut r = request();
        r.execution.request_session_id = Some(id.clone());
        let first = body(&runtime(MODEL, "https://api.openai.com/v1"), &r).await;
        assert_eq!(first["prompt_cache_key"], format!("main:{id}"));
        let rt = runtime(MODEL, "https://api.openai.com/v1");
        assert_eq!(
            body(&rt, &r).await["prompt_cache_key"],
            first["prompt_cache_key"]
        );
        r.execution.query_source = Some("compaction".into());
        assert!(body(&rt, &r).await.get("prompt_cache_key").is_none());
        r.execution.enable_prompt_caching = Some(true);
        r.input
            .messages
            .push(ConversationMessage::user_text("summarize"));
        for manual in [true, false] {
            r.execution.sdk_manual_compaction = manual;
            let compact = body(&rt, &r).await;
            assert_eq!(compact["input"][0], first["input"][0]);
            assert_eq!(compact["input"][1], first["input"][1]);
            assert_eq!(compact["prompt_cache_key"], first["prompt_cache_key"]);
        }
        r.execution.request_session_id = Some("arbitrary host string".into());
        assert!(body(&rt, &r).await.get("prompt_cache_key").is_none());
        r.execution.request_session_id = Some(uuid::Uuid::new_v4().to_string());
        assert_ne!(
            body(&rt, &r).await["prompt_cache_key"],
            first["prompt_cache_key"]
        );
        r.execution.enable_prompt_caching = Some(false);
        assert!(body(&rt, &r).await.get("prompt_cache_key").is_none());
    }
}
