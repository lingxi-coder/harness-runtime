//! Durable history input boundary. Legacy transcript companions are consumed
//! here once; outbound requests contain only the SDK's canonical model input.
use crate::*;
use base64::Engine as _;
use lingxi_llm_client::protocol as wire;
pub(crate) use lingxi_llm_client::replay::native_family;
use lingxi_llm_client::replay::{
    has_replay_metadata, native_cited_text, ReplayContext, ReplayPolicy,
};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet, HashSet};

/// One bounded, conversation-local projection of the latest normalized history.
/// Equality includes the complete source message; message count/IDs alone never
/// authorize reuse. Computer receipt projection remains request-context dependent.
#[derive(Default)]
pub(crate) struct MessageProjectionCache {
    pub(crate) tool_arrays: crate::service::ToolArrays,
    protocol: Option<wire::ProtocolFamily>,
    entries: Vec<(Message, Vec<(usize, wire::ContentBlock)>, usize)>,
    bytes: usize,
    pub(crate) hits: usize,
    pub(crate) misses: usize,
}
impl MessageProjectionCache {
    const MAX_BYTES: usize = 8 * 1024 * 1024;
    const MAX_MESSAGES: usize = 1024;
    pub(crate) fn retained_bytes(&self) -> usize {
        self.bytes
    }

    fn project(
        &mut self,
        index: usize,
        message: &Message,
        protocol: wire::ProtocolFamily,
    ) -> Result<Vec<(usize, wire::ContentBlock)>, LlmError> {
        if self.protocol != Some(protocol) {
            self.entries.clear();
            self.bytes = 0;
            self.protocol = Some(protocol);
        }
        if let Some((source, projected, _)) = self.entries.get(index) {
            if source == message {
                self.hits += 1;
                return Ok(projected.clone());
            }
        }
        self.misses += 1;
        // An edit/compaction invalidates the entire suffix, including shifted rows.
        while self.entries.len() > index {
            self.bytes -= self.entries.pop().expect("cached row").2;
        }
        let projected = project_message(
            message,
            protocol,
            &BTreeSet::new(),
            &BTreeMap::new(),
            &BTreeSet::new(),
            index,
            true,
        )?;
        if index == self.entries.len() && index < Self::MAX_MESSAGES {
            let bytes = serialized_len(message)? + serialized_len(&projected)?;
            if bytes <= Self::MAX_BYTES.saturating_sub(self.bytes) {
                self.entries
                    .push((message.clone(), projected.clone(), bytes));
                self.bytes += bytes;
            }
        }
        Ok(projected)
    }
}

fn serialized_len(value: &impl serde::Serialize) -> Result<usize, LlmError> {
    struct Counter(usize);
    impl std::io::Write for Counter {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0 = self.0.saturating_add(buf.len());
            Ok(buf.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let mut counter = Counter(0);
    serde_json::to_writer(&mut counter, value).map_err(invalid)?;
    Ok(counter.0)
}

fn computer_marker(block: &ContentBlock) -> Option<(&str, &wire::JsonPayload, &str)> {
    let ContentBlock::ProviderContent { protocol, value } = block else {
        return None;
    };
    let kind = value.string_at("/type")?;
    matches!(
        kind.as_str(),
        "lingxi_computer_binding"
            | "lingxi_computer_receipt"
            | "lingxi_computer_continuation"
            | "lingxi_computer_receipt_ack"
            | "lingxi_computer_abandoned"
    )
    .then(|| {
        (
            // The discriminator is selected from the fixed marker vocabulary.
            match kind.as_str() {
                "lingxi_computer_binding" => "lingxi_computer_binding",
                "lingxi_computer_receipt" => "lingxi_computer_receipt",
                "lingxi_computer_continuation" => "lingxi_computer_continuation",
                "lingxi_computer_receipt_ack" => "lingxi_computer_receipt_ack",
                "lingxi_computer_abandoned" => "lingxi_computer_abandoned",
                _ => unreachable!(),
            },
            value,
            protocol.as_str(),
        )
    })
}

fn parse_payload<T: serde::de::DeserializeOwned>(
    payload: &wire::JsonPayload,
) -> Result<T, LlmError> {
    serde_json::from_str(payload.as_json_source()).map_err(invalid)
}

fn payload_field<T: serde::de::DeserializeOwned>(
    payload: &wire::JsonPayload,
    pointer: &str,
    error: &'static str,
) -> Result<T, LlmError> {
    let field = payload.payload_at(pointer).ok_or_else(|| invalid(error))?;
    parse_payload(&field)
}

fn serialized_payload(value: &impl serde::Serialize) -> Result<wire::JsonPayload, LlmError> {
    let source = serde_json::to_string(value).map_err(invalid)?;
    wire::JsonPayload::parse(&source).map_err(invalid)
}

fn exact_tool_result_units(output: &wire::JsonPayload) -> Option<Vec<u16>> {
    if !output.is_root_array() || output.array_len("")? != 1 {
        return None;
    }
    let block = output.array_item(0)?;
    if block.string_at("/type")? != "lingxi_tool_result_string_utf16" {
        return None;
    }
    let units = block.payload_at("/utf16_code_units")?;
    if !units.is_root_array() {
        return None;
    }
    serde_json::from_str(units.as_json_source()).ok()
}

fn object_payload(fields: Vec<(&str, wire::JsonPayload)>) -> Result<wire::JsonPayload, LlmError> {
    let mut object = wire::JsonPayload::parse("{}").expect("empty JSON object is valid");
    for (name, value) in fields {
        object = object.with_object_field(name, &value).map_err(invalid)?;
    }
    Ok(object)
}

/// Bindings and receipts persist their owning profile epoch. Unversioned rows
/// belong to the initial epoch, just like unversioned continuations.
fn ordinary_computer_marker(value: &wire::JsonPayload) -> Result<bool, LlmError> {
    if !crate::computer::uses_ordinary_computer_history() {
        return Ok(false);
    }
    let epoch = match value.payload_at("/context_epoch") {
        Some(epoch) => parse_payload::<u64>(&epoch)?,
        None => 0,
    };
    Ok(epoch != crate::computer::current_computer_context_epoch())
}

fn computer_tool_ids(messages: &[Message]) -> Result<BTreeSet<String>, LlmError> {
    let mut ids = BTreeSet::new();
    let ordinary = crate::computer::uses_ordinary_computer_history();
    if crate::computer::uses_auxiliary_history_projection() && !ordinary {
        return Ok(ids);
    }
    let abandoned = if ordinary {
        abandoned_computer_calls(messages)?
    } else {
        BTreeSet::new()
    };
    for item in messages.iter().flat_map(|message| &message.content) {
        if let Some(("lingxi_computer_binding", value, _)) = computer_marker(item) {
            if ordinary && ordinary_computer_marker(value)? {
                let response = value.string_at("/provider_response_id");
                let call = value.string_at("/call/context/call_id");
                if !response.zip(call).is_some_and(|(response, call)| {
                    abandoned.contains(&(response.to_owned(), call.to_owned()))
                }) {
                    continue;
                }
            }
            let mapped: Vec<String> = payload_field(
                value,
                "/tool_use_ids",
                "computer binding is missing tool_use_ids",
            )?;
            if mapped.is_empty()
                || mapped
                    .iter()
                    .any(|id| id.is_empty() || !ids.insert(id.clone()))
            {
                return Err(invalid(
                    "computer binding has empty or duplicate synthetic tool IDs",
                ));
            }
            // Validate the saved provider call even though outgoing projection never executes it.
            let _: wire::computer::NativeComputerCall = payload_field(
                value,
                "/call",
                "computer binding is missing the original call",
            )?;
        }
    }
    Ok(ids)
}
// Provider call IDs are opaque and can recur on a later response. A marker
// only retires work in earlier messages, never a new call in its own response.
// Keeping the latest marker index is sufficient to test that temporal boundary.
type ComputerMarkerBoundaries = BTreeMap<String, usize>;

fn marked_after(markers: &ComputerMarkerBoundaries, call_id: &str, message_index: usize) -> bool {
    markers
        .get(call_id)
        .is_some_and(|index| *index > message_index)
}

fn acknowledged_computer_receipts(
    messages: &[Message],
) -> Result<ComputerMarkerBoundaries, LlmError> {
    let mut ids = BTreeMap::new();
    if crate::computer::uses_auxiliary_history_projection() {
        return Ok(ids);
    }
    for (message_index, block) in messages
        .iter()
        .enumerate()
        .flat_map(|(index, message)| message.content.iter().map(move |block| (index, block)))
    {
        if let Some(("lingxi_computer_receipt_ack", value, _)) = computer_marker(block) {
            let calls: Vec<String> = payload_field(
                value,
                "/call_ids",
                "computer receipt acknowledgment is missing call_ids",
            )?;
            if calls.is_empty() || calls.iter().any(|id| id.trim().is_empty()) {
                return Err(invalid(
                    "computer receipt acknowledgment requires nonempty call IDs",
                ));
            }
            ids.extend(calls.into_iter().map(|id| (id, message_index)));
        }
    }
    Ok(ids)
}

fn abandoned_computer_calls(messages: &[Message]) -> Result<BTreeSet<(String, String)>, LlmError> {
    let mut ids = BTreeSet::new();
    if crate::computer::uses_auxiliary_history_projection()
        && !crate::computer::uses_ordinary_computer_history()
    {
        return Ok(ids);
    }
    for block in messages.iter().flat_map(|message| &message.content) {
        if let Some(("lingxi_computer_abandoned", value, _)) = computer_marker(block) {
            let allowed_fields = ["type", "call_ids", "call_identities", "reason"];
            let present_allowed_fields = allowed_fields
                .iter()
                .filter(|field| value.payload_at(&format!("/{field}")).is_some())
                .count();
            if !value.is_root_object() || value.object_len("") != Some(present_allowed_fields) {
                return Err(invalid(
                    "computer abandoned marker contains unsupported fields",
                ));
            }
            if value
                .string_at("/reason")
                .is_none_or(|reason| reason.trim().is_empty())
            {
                return Err(invalid(
                    "computer abandoned marker requires a nonempty recovery reason",
                ));
            }
            let calls: Vec<String> = payload_field(
                value,
                "/call_ids",
                "computer abandoned marker is missing call_ids",
            )?;
            let mut unique = BTreeSet::new();
            if calls.is_empty()
                || calls
                    .iter()
                    .any(|id| id.trim().is_empty() || !unique.insert(id.clone()))
            {
                return Err(invalid(
                    "computer abandoned marker requires distinct nonempty call IDs",
                ));
            }
            let identities: Vec<(String, String)> = payload_field(
                value,
                "/call_identities",
                "computer abandoned marker is missing scoped call identities",
            )?;
            let scoped: BTreeSet<_> = identities.iter().cloned().collect();
            let scoped_calls: BTreeSet<_> =
                identities.iter().map(|(_, call)| call.clone()).collect();
            if identities.is_empty()
                || scoped.len() != identities.len()
                || identities
                    .iter()
                    .any(|(response, call)| response.trim().is_empty() || call.trim().is_empty())
                || scoped_calls != unique
            {
                return Err(invalid(
                    "computer abandoned marker has inconsistent scoped identities",
                ));
            }
            ids.extend(scoped);
        }
    }
    Ok(ids)
}

fn computer_continuation_boundary(
    messages: &[Message],
    protocol: wire::ProtocolFamily,
) -> Result<Option<usize>, LlmError> {
    if !matches!(
        protocol,
        wire::ProtocolFamily::GeminiInteractions | wire::ProtocolFamily::OpenAiResponses
    ) {
        return Ok(None);
    }
    let Some(current) = crate::computer::current_continuation() else {
        return Ok(None);
    };
    let mut boundary = None;
    for (index, message) in messages.iter().enumerate() {
        for block in &message.content {
            if let Some(("lingxi_computer_continuation", value, _)) = computer_marker(block) {
                let saved: wire::ContinuationRef = payload_field(
                    value,
                    "/continuation",
                    "computer continuation marker is missing its reference",
                )?;
                if saved == current {
                    boundary = Some(index);
                }
            }
        }
    }
    boundary
        .map(Some)
        .ok_or_else(|| invalid("computer continuation has no matching durable input boundary"))
}

fn invalid(error: impl std::fmt::Display) -> LlmError {
    LlmError::InvalidRequest {
        message: error.to_string(),
    }
}

fn stringify_payload(payload: &wire::JsonPayload) -> Result<String, LlmError> {
    lingxi_core::types::utf16_json::Utf16JsonProjection::parse(payload.as_json_source())
        .and_then(|projection| projection.to_json_string())
        .map_err(invalid)
}

fn tool_result_content_payload(
    output: &wire::JsonPayload,
) -> Result<(wire::JsonPayload, Option<wire::JsonPayload>), LlmError> {
    if output.is_root_string() {
        return Ok((output.clone(), None));
    }
    if let Some(units) = exact_tool_result_units(output) {
        return Ok((
            wire::JsonPayload::string_from_utf16_code_units(&units),
            None,
        ));
    }
    let stringified = wire::JsonPayload::string(&stringify_payload(output)?);
    if output.is_root_array() {
        Ok((stringified, Some(output.clone())))
    } else {
        Ok((stringified, None))
    }
}
fn cache(cache: &CacheControl) -> wire::CacheControl {
    match cache {
        CacheControl::Ephemeral => wire::CacheControl::default(),
        CacheControl::EphemeralScoped { scope, ttl_1h } => wire::CacheControl {
            scope: scope.map(|_| wire::CacheScope::Global),
            ttl: ttl_1h.then(|| serde_json::from_value(json!("1h")).expect("legacy cache TTL")),
        },
    }
}

fn block(block: &ContentBlock) -> Result<wire::ContentBlock, LlmError> {
    let native = |value| wire::ContentBlock::ProviderContent {
        protocol: wire::ProtocolFamily::AnthropicMessages,
        value,
    };
    let base64 = |bytes: &[u8]| base64::engine::general_purpose::STANDARD.encode(bytes);
    Ok(match block {
        ContentBlock::ProviderContent { value, .. }
            if value.string_at("/type").as_deref() == Some("lingxi_native_content") =>
        {
            let block: wire::ContentBlock = payload_field(
                value,
                "/block",
                "native history carrier is missing its SDK block",
            )?;
            if !matches!(block, wire::ContentBlock::Native { .. }) {
                return Err(invalid(
                    "native history carrier must contain an SDK native block",
                ));
            }
            block
        }
        ContentBlock::ProviderContent { protocol, value } => wire::ContentBlock::ProviderContent {
            protocol: serde_json::from_value(json!(protocol)).map_err(invalid)?,
            value: value.clone(),
        },
        ContentBlock::Text {
            text, citations, ..
        }
        | ContentBlock::TextJsUtf16 {
            text, citations, ..
        } => wire::ContentBlock::Text {
            text: text.clone(),
            thought_signature: None,
            citations: citations.clone(),
        },
        ContentBlock::Image { media_type, bytes } => wire::ContentBlock::Image {
            source: wire::ImageSource::Base64 {
                media_type: media_type.clone(),
                data: base64(bytes),
            },
        },
        ContentBlock::ImageUrl { url } => wire::ContentBlock::Image {
            source: wire::ImageSource::Url { url: url.clone() },
        },
        ContentBlock::Document { media_type, bytes } => wire::ContentBlock::Document {
            source: wire::DocumentSource::Base64 {
                media_type: media_type.clone(),
                data: base64(bytes),
            },
            title: None,
        },
        ContentBlock::ToolCall { id, name, input } => wire::ContentBlock::ToolUse {
            id: wire::ToolUseId::new(id),
            name: name.clone(),
            input: input.clone(),
            provider_id: None,
            caller: None,
            toolset_name: None,
            thought_signature: None,
        },
        ContentBlock::ToolResult {
            tool_call_id,
            output,
            is_error,
            cache_reference,
            ..
        } => {
            let (content, blocks) = tool_result_content_payload(output)?;
            wire::ContentBlock::ToolResult {
                tool_use_id: wire::ToolUseId::new(tool_call_id),
                content,
                is_error: *is_error,
                blocks,
                cache_reference: cache_reference.clone(),
                toolset_name: None,
            }
        }
        ContentBlock::Reasoning { text, signature } => wire::ContentBlock::Thinking {
            text: text.clone(),
            signature: signature.clone(),
        },
        ContentBlock::RedactedThinking { data } => {
            wire::ContentBlock::RedactedThinking { data: data.clone() }
        }
        ContentBlock::ServerToolUse { id, name, input } => native(object_payload(vec![
            ("type", wire::JsonPayload::string("server_tool_use")),
            ("id", wire::JsonPayload::string(id)),
            ("name", wire::JsonPayload::string(name)),
            ("input", input.clone()),
        ])?),
        ContentBlock::ConnectorText {
            connector_text,
            signature,
        } => native(object_payload(vec![
            ("type", wire::JsonPayload::string("connector_text")),
            ("connector_text", wire::JsonPayload::string(connector_text)),
            (
                "signature",
                signature
                    .as_deref()
                    .map(wire::JsonPayload::string)
                    .unwrap_or_else(|| {
                        wire::JsonPayload::parse("null").expect("null is valid JSON")
                    }),
            ),
        ])?),
        ContentBlock::AdvisorToolResult {
            tool_use_id,
            content,
            is_error,
        } => native(object_payload(vec![
            ("type", wire::JsonPayload::string("advisor_tool_result")),
            ("tool_use_id", wire::JsonPayload::string(tool_use_id)),
            ("content", content.clone()),
            (
                "is_error",
                wire::JsonPayload::parse(if *is_error { "true" } else { "false" })
                    .expect("boolean literal is valid JSON"),
            ),
        ])?),
        ContentBlock::CacheEdits { edits } => native(object_payload(vec![
            ("type", wire::JsonPayload::string("cache_edits")),
            ("edits", serialized_payload(edits)?),
        ])?),
    })
}

// Canonical SDK metadata is kept beside the host block in the transcript.
// Rehydrate it before encoding; the companion is never sent as a second part.
pub(crate) fn replay_companion(
    block: &ContentBlock,
) -> Option<(wire::ProtocolFamily, wire::ContentBlock)> {
    let ContentBlock::ProviderContent { protocol, value } = block else {
        return None;
    };
    let family = serde_json::from_value(json!(protocol)).ok()?;
    if value.string_at("/type").as_deref() != Some("lingxi_replay_metadata") {
        return None;
    }
    let block: wire::ContentBlock = parse_payload(&value.payload_at("/block")?).ok()?;
    has_replay_metadata(&block).then_some((family, block))
}
/// Match durable companion rows to their visible history block, then ask the SDK
/// to apply the host's explicit cross-provider replay policy. The original block
/// index is retained for exact-string and cache sidecars.
fn project_message(
    message: &Message,
    family: wire::ProtocolFamily,
    computer_ids: &BTreeSet<String>,
    acknowledged_receipts: &ComputerMarkerBoundaries,
    abandoned_calls: &BTreeSet<(String, String)>,
    message_index: usize,
    normalize: bool,
) -> Result<Vec<(usize, wire::ContentBlock)>, LlmError> {
    let mut metadata: Vec<_> = message
        .content
        .iter()
        .enumerate()
        .filter_map(|(index, block)| {
            replay_companion(block).map(|(source, block)| (index, source, block))
        })
        .collect();
    let mut mapped = Vec::new();
    for (index, item) in message.content.iter().enumerate() {
        if let Some((kind, value, source)) = computer_marker(item) {
            // Independent forks consume ordinary tool history. Main requests
            // retain native companions belonging to their active profile epoch.
            if crate::computer::uses_auxiliary_history_projection() {
                continue;
            }
            if crate::computer::uses_ordinary_computer_history()
                && matches!(
                    kind,
                    "lingxi_computer_receipt_ack" | "lingxi_computer_abandoned"
                )
            {
                continue;
            }
            if ordinary_computer_marker(value)? {
                continue;
            }
            let source: wire::ProtocolFamily =
                serde_json::from_value(json!(source)).map_err(invalid)?;
            if native_family(source) != native_family(family) {
                return Err(invalid(
                    "native computer history cannot be sent on another protocol",
                ));
            }
            if kind == "lingxi_computer_continuation" {
                let continuation: wire::ContinuationRef = payload_field(
                    value,
                    "/continuation",
                    "computer continuation marker is missing its reference",
                )?;
                if native_family(continuation.protocol) != native_family(family) {
                    return Err(invalid(
                        "computer continuation marker does not match its protocol",
                    ));
                }
                continue;
            }
            if matches!(
                kind,
                "lingxi_computer_receipt_ack" | "lingxi_computer_abandoned"
            ) {
                continue;
            }
            if kind == "lingxi_computer_binding" {
                let call: wire::computer::NativeComputerCall = payload_field(
                    value,
                    "/call",
                    "computer binding is missing the original call",
                )?;
                let response_id = value
                    .string_at("/provider_response_id")
                    .ok_or_else(|| invalid("computer binding is missing its response identity"))?;
                if abandoned_calls.contains(&(response_id.into(), call.context.call_id.clone())) {
                    continue;
                }
            }
            if kind == "lingxi_computer_receipt" {
                let call_id = value
                    .string_at("/call_id")
                    .filter(|id| !id.trim().is_empty())
                    .ok_or_else(|| {
                        invalid("computer receipt marker is missing its original call ID")
                    })?;
                let continuation_protocol = matches!(
                    native_family(family),
                    wire::ProtocolFamily::OpenAiResponses
                        | wire::ProtocolFamily::GeminiInteractions
                );
                let response_id = value
                    .string_at("/provider_response_id")
                    .ok_or_else(|| invalid("computer receipt is missing its response identity"))?;
                if abandoned_calls.contains(&(response_id.clone(), call_id.clone()))
                    || continuation_protocol
                        && marked_after(acknowledged_receipts, &call_id, message_index)
                {
                    continue;
                }
            }
            let originals: Vec<wire::ContentBlock> = if kind == "lingxi_computer_binding" {
                payload_field(
                    value,
                    "/original_blocks",
                    "computer binding is missing original_blocks",
                )?
            } else {
                vec![payload_field(
                    value,
                    "/block",
                    "computer receipt is missing its SDK block",
                )?]
            };
            if originals.is_empty() {
                return Err(invalid("computer binding has no original provider blocks"));
            }
            for original in originals {
                if matches!(&original, wire::ContentBlock::ProviderContent { value, .. }
                    if matches!(value.string_at("/type").as_deref(), Some("lingxi_computer_binding" | "lingxi_computer_receipt" | "lingxi_computer_continuation" | "lingxi_computer_receipt_ack" | "lingxi_computer_abandoned" | "lingxi_native_content")))
                {
                    return Err(invalid(
                        "computer marker cannot contain another host marker",
                    ));
                }
                mapped.push((index, Some(source), original));
            }
            continue;
        }
        if matches!(item, ContentBlock::ToolCall { id, .. } if computer_ids.contains(id))
            || matches!(item, ContentBlock::ToolResult { tool_call_id, .. } if computer_ids.contains(tool_call_id))
        {
            continue;
        }
        if replay_companion(item).is_some()
            || matches!(item, ContentBlock::ProviderContent { value, .. } if value.string_at("/type").as_deref() == Some("lingxi_observation"))
        {
            continue;
        }
        let position = metadata
            .iter()
            .position(|(native_index, _, native)| match (item, native) {
                (
                    ContentBlock::ToolCall { id, .. },
                    wire::ContentBlock::ToolUse { id: native_id, .. },
                ) => id == native_id.as_str(),
                (
                    ContentBlock::Text { text, .. } | ContentBlock::TextJsUtf16 { text, .. },
                    wire::ContentBlock::Text {
                        text: native_text, ..
                    },
                ) => text == native_text,
                (
                    ContentBlock::Text { text, .. } | ContentBlock::TextJsUtf16 { text, .. },
                    native,
                ) if *native_index == index + 1 => native_cited_text(native) == Some(text.clone()),
                _ => false,
            });
        let (source, mapped_block) = if let Some(position) = position {
            let (_, source, mut native) = metadata.remove(position);
            if let (
                ContentBlock::ToolCall { name, input, .. },
                wire::ContentBlock::ToolUse {
                    name: native_name,
                    input: native_input,
                    ..
                },
            ) = (item, &mut native)
            {
                native_name.clone_from(name);
                native_input.clone_from(input);
            }
            (Some(source), native)
        } else {
            (None, block(item)?)
        };
        mapped.push((index, source, mapped_block));
    }
    let blocks: Vec<_> = mapped.iter().map(|(_, _, block)| block.clone()).collect();
    if !normalize {
        return Ok(mapped
            .into_iter()
            .map(|(index, _, block)| (index, block))
            .collect());
    }
    let context = ReplayContext::for_message(&blocks, family);
    mapped
        .into_iter()
        .filter_map(|(index, source, block)| {
            match context.normalize(&block, source, ReplayPolicy::DropIncompatible) {
                Ok(Some(block)) => Some(Ok((index, block))),
                Ok(None) => None,
                Err(error) => Some(Err(crate::upstream::error(error))),
            }
        })
        .collect()
}

#[cfg(test)]
pub(crate) fn message_content(
    message: &Message,
    family: wire::ProtocolFamily,
) -> Result<Vec<wire::ContentBlock>, LlmError> {
    let ids = computer_tool_ids(std::slice::from_ref(message))?;
    let acknowledged = acknowledged_computer_receipts(std::slice::from_ref(message))?;
    let abandoned = abandoned_computer_calls(std::slice::from_ref(message))?;
    Ok(
        project_message(message, family, &ids, &acknowledged, &abandoned, 0, true)?
            .into_iter()
            .map(|(_, block)| block)
            .collect(),
    )
}

pub(crate) fn canonical_message_content(
    message: &Message,
    family: wire::ProtocolFamily,
) -> Result<Vec<wire::ContentBlock>, LlmError> {
    let ids = computer_tool_ids(std::slice::from_ref(message))?;
    let acknowledged = acknowledged_computer_receipts(std::slice::from_ref(message))?;
    let abandoned = abandoned_computer_calls(std::slice::from_ref(message))?;
    Ok(
        project_message(message, family, &ids, &acknowledged, &abandoned, 0, false)?
            .into_iter()
            .map(|(_, block)| block)
            .collect(),
    )
}

pub fn history_input(
    model: &str,
    messages: &[Message],
    system: &[SystemBlock],
    tools: &[ToolDeclaration],
    protocol: wire::ProtocolFamily,
) -> Result<(wire::ChatRequest, BTreeMap<String, Vec<u16>>), LlmError> {
    let (request, overrides, _) =
        history_input_inner(model, messages, None, system, tools, protocol, None)?;
    Ok((request, overrides))
}

/// Build canonical request input and carry the exact source ids for each
/// projected content block. The sidecar follows project_message's original
/// content indexes and is incomplete by construction when an input source row
/// is missing.
pub(crate) fn history_input_with_sources(
    model: &str,
    messages: &[Message],
    source_block_ids: &[Vec<HashSet<lingxi_core::types::MessageId>>],
    system: &[SystemBlock],
    tools: &[ToolDeclaration],
    protocol: wire::ProtocolFamily,
) -> Result<
    (
        wire::ChatRequest,
        BTreeMap<String, Vec<u16>>,
        Vec<Vec<HashSet<lingxi_core::types::MessageId>>>,
    ),
    LlmError,
> {
    history_input_with_cached_sources(
        model,
        messages,
        source_block_ids,
        system,
        tools,
        protocol,
        None,
    )
}

pub(crate) fn history_input_with_cached_sources(
    model: &str,
    messages: &[Message],
    source_block_ids: &[Vec<HashSet<lingxi_core::types::MessageId>>],
    system: &[SystemBlock],
    tools: &[ToolDeclaration],
    protocol: wire::ProtocolFamily,
    cache: Option<&mut MessageProjectionCache>,
) -> Result<
    (
        wire::ChatRequest,
        BTreeMap<String, Vec<u16>>,
        Vec<Vec<HashSet<lingxi_core::types::MessageId>>>,
    ),
    LlmError,
> {
    let (request, overrides, source_rows) = history_input_inner(
        model,
        messages,
        Some(source_block_ids),
        system,
        tools,
        protocol,
        cache,
    )?;
    Ok((request, overrides, source_rows.unwrap_or_default()))
}

fn history_input_inner(
    model: &str,
    messages: &[Message],
    source_block_ids: Option<&[Vec<HashSet<lingxi_core::types::MessageId>>]>,
    system: &[SystemBlock],
    tools: &[ToolDeclaration],
    protocol: wire::ProtocolFamily,
    mut projection_cache: Option<&mut MessageProjectionCache>,
) -> Result<
    (
        wire::ChatRequest,
        BTreeMap<String, Vec<u16>>,
        Option<Vec<Vec<HashSet<lingxi_core::types::MessageId>>>>,
    ),
    LlmError,
> {
    let mut result = wire::ChatRequest::new(model);
    let mut overrides = BTreeMap::new();
    let mut projected_source_rows = source_block_ids.map(|_| Vec::new());
    let computer_ids = computer_tool_ids(messages)?;
    let acknowledged_receipts = acknowledged_computer_receipts(messages)?;
    let abandoned_calls = abandoned_computer_calls(messages)?;
    let continuation_boundary = computer_continuation_boundary(messages, protocol)?;
    if continuation_boundary.is_some()
        || messages
            .iter()
            .flat_map(|message| &message.content)
            .any(|block| computer_marker(block).is_some())
    {
        if let Some(cache) = projection_cache.as_deref_mut() {
            cache.entries.clear();
            cache.bytes = 0;
        }
        projection_cache = None;
    }
    if let Some(cache) = projection_cache.as_deref_mut() {
        while cache.entries.len() > messages.len() {
            cache.bytes -= cache.entries.pop().expect("cached row").2;
        }
    }

    for (message_index, message) in messages.iter().enumerate() {
        if continuation_boundary.is_some_and(|boundary| message_index < boundary) {
            continue;
        }
        let mut projected = if let Some(cache) = projection_cache.as_deref_mut() {
            cache.project(message_index, message, protocol)?
        } else {
            project_message(
                message,
                protocol,
                &computer_ids,
                &acknowledged_receipts,
                &abandoned_calls,
                message_index,
                true,
            )?
        };
        if continuation_boundary == Some(message_index) {
            // The provider already stores this turn. Gemini needs ordinary
            // call metadata to name new receipts; its codec excludes assistant
            // rows. Responses receipts already carry their provider call IDs.
            projected.retain(|(_, block)| {
                protocol == wire::ProtocolFamily::GeminiInteractions
                    && matches!(block, wire::ContentBlock::ToolUse { .. })
            });
        }
        if projected.is_empty()
            && !(native_family(protocol) == wire::ProtocolFamily::AnthropicMessages
                && message.api_output_config.is_some())
        {
            continue;
        }
        let projected_sources = source_block_ids.map(|source_rows| {
            projected
                .iter()
                .map(|(original, _)| {
                    source_rows
                        .get(message_index)
                        .and_then(|row| row.get(*original))
                        .cloned()
                        .unwrap_or_default()
                })
                .collect::<Vec<_>>()
        });
        // Retain malformed UTF-16 text at a protocol-neutral message/content
        // pointer; the SDK codec maps that source coordinate to the final
        // provider body after it has encoded the request.
        for (position, (original, _)) in projected.iter().enumerate() {
            if let ContentBlock::TextJsUtf16 {
                utf16_code_units, ..
            } = &message.content[*original]
            {
                if String::from_utf16(utf16_code_units).is_err() {
                    overrides.insert(
                        format!(
                            "/messages/{}/content/{position}/text",
                            result.messages.len()
                        ),
                        utf16_code_units.clone(),
                    );
                }
            }
        }
        if native_family(protocol) == wire::ProtocolFamily::AnthropicMessages {
            for (position, (original, _)) in projected.iter().enumerate() {
                let item = &message.content[*original];
                let control = match item {
                    ContentBlock::Text { cache_control, .. }
                    | ContentBlock::TextJsUtf16 { cache_control, .. }
                    | ContentBlock::ToolResult { cache_control, .. } => cache_control.as_ref(),
                    _ => None,
                };
                if let Some(control) = control {
                    result.prompt_cache.breakpoints.push(wire::CacheBreakpoint {
                        position: wire::CachePosition::Message {
                            index: result.messages.len(),
                            block: position,
                        },
                        scope: cache(control).scope,
                        ttl: match control {
                            CacheControl::EphemeralScoped { ttl_1h: true, .. } => {
                                wire::CacheTtl::OneHour
                            }
                            _ => wire::CacheTtl::FiveMinutes,
                        },
                    });
                }
                let exact = match item {
                    ContentBlock::ToolResult { output, .. } => {
                        exact_tool_result_units(output).map(|units| ("content", units))
                    }
                    _ => None,
                };
                if let Some((field, units)) = exact {
                    overrides.insert(
                        format!(
                            "/messages/{}/content/{position}/{field}",
                            result.messages.len()
                        ),
                        units,
                    );
                }
            }
        }
        let mut wire_message = wire::ConversationMessage {
            role: serde_json::from_value(json!(message.role)).map_err(invalid)?,
            content: projected.into_iter().map(|(_, block)| block).collect(),
            native_options: Vec::new(),
        };
        if native_family(protocol) == wire::ProtocolFamily::AnthropicMessages {
            if let Some(config) = &message.api_output_config {
                if let Some(effort) = config.effort.as_ref() {
                    wire_message = wire_message.with_anthropic_options(
                        lingxi_llm_client::providers::anthropic::types::AnthropicMessageOptions {
                            effort: Some(
                                serde_json::from_str(&effort.to_json_string().map_err(invalid)?)
                                    .map_err(invalid)?,
                            ),
                            ..Default::default()
                        },
                    );
                }
            }
        }
        result.messages.push(wire_message);
        if let (Some(rows), Some(projected_sources)) =
            (projected_source_rows.as_mut(), projected_sources)
        {
            rows.push(projected_sources);
        }
    }
    let toolsets: BTreeMap<_, _> = result
        .messages
        .iter()
        .flat_map(|message| &message.content)
        .filter_map(|block| match block {
            wire::ContentBlock::ToolUse {
                id,
                toolset_name: Some(toolset),
                ..
            } => Some((id.clone(), toolset.clone())),
            _ => None,
        })
        .collect();
    for message in &mut result.messages {
        for block in &mut message.content {
            match block {
                wire::ContentBlock::ToolResult {
                    tool_use_id,
                    toolset_name,
                    ..
                } => {
                    *toolset_name = toolsets.get(tool_use_id).cloned();
                }
                wire::ContentBlock::ProviderContent {
                    protocol: wire::ProtocolFamily::AnthropicMessages,
                    value,
                } if value.string_at("/type").as_deref() == Some("tool_result") => {
                    if let Some(name) = value
                        .string_at("/tool_use_id")
                        .and_then(|id| toolsets.get(&wire::ToolUseId::new(&id)))
                    {
                        *value = value
                            .with_object_field("toolset_name", &wire::JsonPayload::string(name))
                            .map_err(invalid)?;
                    }
                }
                _ => {}
            }
        }
    }
    result.system = system
        .iter()
        .map(|block| {
            let units = block
                .text
                .string_units("")
                .expect("SystemBlock text is a root-string projection");
            wire::SystemBlock::from_utf16_code_units(&units)
        })
        .collect();
    // Legacy system markers now use the SDK's positional cache policy.
    if native_family(protocol) == wire::ProtocolFamily::AnthropicMessages {
        for (index, block) in system.iter().enumerate() {
            if let Some(control) = &block.cache_control {
                let ttl = match control {
                    CacheControl::EphemeralScoped { ttl_1h: true, .. } => wire::CacheTtl::OneHour,
                    _ => wire::CacheTtl::FiveMinutes,
                };
                let position = wire::CachePosition::System { index };
                if let Some(existing) = result
                    .prompt_cache
                    .breakpoints
                    .iter_mut()
                    .find(|b| b.position == position)
                {
                    existing.scope = cache(control).scope.or(existing.scope);
                    if existing.ttl != ttl {
                        return Err(invalid("conflicting legacy and typed system cache TTL"));
                    }
                } else {
                    result.prompt_cache.breakpoints.push(wire::CacheBreakpoint {
                        scope: cache(control).scope,
                        position,
                        ttl,
                    });
                }
            }
        }
    }
    result.tools = tools
        .iter()
        .map(|tool| {
            let input_schema = if let Some(projection) = &tool.input_schema_projection {
                let source =
                    wire::JsonPayload::parse(&projection.to_json_string().map_err(invalid)?)
                        .map_err(invalid)?;
                if !source
                    .semantically_eq(&tool.input_schema)
                    .map_err(crate::upstream::error)?
                {
                    return Err(invalid(
                        "Tool schema projection does not match its source schema",
                    ));
                }
                source
            } else {
                tool.input_schema.clone()
            };
            let mut strict = tool.strict;
            let input_schema = if strict {
                match lingxi_llm_client::providers::anthropic::strict_schema::to_strict_schema(
                    &input_schema,
                ) {
                    Ok(schema) => schema,
                    Err(_) => {
                        strict = false;
                        input_schema
                    }
                }
            } else {
                input_schema
            };
            Ok(wire::ToolSpec {
                name: tool.name.clone(),
                description: tool.description.clone(),
                input_schema,
                strict,
                tool_type: tool.tool_type.clone(),
                defer_loading: tool.defer_loading,
                native_options: Vec::new(),
                extra: serialized_payload(&Value::Object(tool.extra.clone()))?,
            })
        })
        .collect::<Result<Vec<_>, LlmError>>()?;
    for tool in &mut result.tools {
        if let Some(callers) = tool.extra.payload_at("/allowed_callers") {
            tool.set_anthropic_allowed_callers(parse_payload(&callers)?);
            tool.extra = tool
                .extra
                .without_object_field("allowed_callers")
                .map_err(invalid)?;
        }
    }
    Ok((result, overrides, projected_source_rows))
}

#[cfg(test)]
mod tests {
    #[test]
    fn exact_tool_result_uses_typed_sdk_carrier_and_rejects_stale_output() {
        use lingxi_core::types::utf16_json::Utf16JsonProjection;
        let output =
            Utf16JsonProjection::parse(r#"[{"type":"text","text":"\udfff","\ud800":1}]"#).unwrap();
        let output_source = output.to_json_string().unwrap();
        let source = super::ContentBlock::ToolResult {
            tool_call_id: "toolu_exact".into(),
            output: wire::JsonPayload::parse(&output_source).unwrap(),
            is_error: Some(false),
            cache_control: None,
            cache_reference: Some("cache-result".into()),
        };
        let wire = super::block(&source).unwrap();
        let lingxi_llm_client::protocol::ContentBlock::ToolResult {
            content,
            blocks,
            cache_reference,
            ..
        } = wire
        else {
            panic!("typed tool result required");
        };
        assert_eq!(cache_reference.as_deref(), Some("cache-result"));
        assert!(content.is_root_string());
        assert_eq!(blocks.unwrap().as_json_source(), output_source);
    }
    use super::*;

    fn host_payload(value: Value) -> wire::JsonPayload {
        wire::JsonPayload::from_generated_value(&value).expect("test JSON is valid")
    }

    #[test]
    fn exact_tool_result_sidecar_becomes_a_source_string_before_sdk_dispatch() {
        let units = vec![65, 0xd83d, 10];
        let sidecar = host_payload(json!([{
            "type": "lingxi_tool_result_string_utf16",
            "utf16_code_units": units,
        }]));

        let (content, blocks) = tool_result_content_payload(&sidecar).unwrap();

        assert!(blocks.is_none());
        assert_eq!(content.root_string_code_units(), Some(vec![65, 0xd83d, 10]));
    }

    #[test]
    fn strict_tool_schema_rebases_exact_keys_required_and_distinct_enum_values() {
        use lingxi_core::types::utf16_json::Utf16JsonProjection as Projection;
        let schema = Projection::parse(r#"{"type":"object","properties":{"\ud800":{"type":"string","enum":["\ud801","\ud802"]}},"required":["\ud800"]}"#).unwrap();
        let schema_source = schema.to_json_string().unwrap();
        let tool = ToolDeclaration {
            input_schema_projection: Some(schema.clone()),
            name: "Exact".into(),
            description: wire::JsonPayload::string("Exact schema"),
            input_schema: wire::JsonPayload::parse(&schema_source).unwrap(),
            tool_type: None,
            extra: serde_json::Map::new(),
            strict: true,
            defer_loading: false,
        };
        let (request, _) = history_input(
            "claude",
            &[],
            &[],
            &[tool],
            wire::ProtocolFamily::AnthropicMessages,
        )
        .unwrap();
        assert!(request.tools[0].strict);
        assert_eq!(
            request.tools[0]
                .input_schema
                .bool_at("/additionalProperties"),
            Some(false)
        );
        let raw = request.tools[0].input_schema.as_json_source();
        assert!(raw.contains(r#""required":["\ud800"]"#));
        assert!(raw.contains(r#""enum":["\ud801","\ud802"]"#));
    }

    fn encoded_body(request: &wire::ChatRequest, protocol: wire::ProtocolFamily) -> Value {
        use lingxi_llm_client::{CodecContext, EncodeRequest, RequestMode, WireCodec};
        let (provider, endpoint) = match protocol {
            wire::ProtocolFamily::AnthropicMessages => ("anthropic", "https://api.anthropic.com"),
            wire::ProtocolFamily::OpenAiResponses => ("openai", "https://api.openai.com/v1"),
            wire::ProtocolFamily::GeminiInteractions => {
                ("gemini", "https://generativelanguage.googleapis.com/v1beta")
            }
            _ => unreachable!(),
        };
        let profile: wire::ProviderProfile = serde_json::from_value(json!({
            "provider_id":provider,"profile_name":provider,"base_url":endpoint,"protocol":protocol,
            "auth":"none","models":[],"extra":{"supports_previous_response_id":true}
        }))
        .unwrap();
        let context = CodecContext::new(&profile, &request.model, RequestMode::Complete)
            .with_account_scope(Some(
                request
                    .continuation
                    .as_ref()
                    .map_or("fixture-account", |reference| {
                        reference.account_scope.as_str()
                    }),
            ));
        let codec: &dyn WireCodec = match protocol {
            wire::ProtocolFamily::AnthropicMessages => &lingxi_llm_client::AnthropicMessagesCodec,
            wire::ProtocolFamily::OpenAiResponses => &lingxi_llm_client::OpenAiResponsesCodec,
            wire::ProtocolFamily::GeminiInteractions => &lingxi_llm_client::GeminiInteractionsCodec,
            _ => unreachable!(),
        };
        let encoded = codec
            .encode_request(EncodeRequest::new(request), &context)
            .unwrap();
        serde_json::from_slice(&encoded.body).unwrap()
    }

    fn management_function(request: &mut wire::ChatRequest) {
        request.tools.push(serde_json::from_value(json!({"name":"computer","description":"Manage computer access",
            "input_schema":{"type":"object","properties":{"action":{"type":"string"}},"required":["action"]}})).unwrap());
    }

    fn computer_binding(ids: &[&str]) -> ContentBlock {
        let original: wire::ContentBlock = serde_json::from_value(json!({
            "type":"tool_use", "id":"native-call", "name":"screenshot", "input":{}, "toolset_name":"computer"
        })).unwrap();
        ContentBlock::ProviderContent {
            protocol: "anthropic_messages".into(),
            value: host_payload(
                json!({"type":"lingxi_computer_binding", "provider_response_id":"old-response", "tool_use_ids":ids,
                "call":{"context":{"provider":"anthropic","protocol_version":"computer_toolset_20260801",
                    "call_id":"native-call","item_id":null,"member_name":"screenshot","call_index":0,
                    "action_count":1,"pending_safety_checks":[],"continuation":null,"opaque":{}},
                    "operations":[{"type":"screenshot"}],"requires_screenshot":false},
                "original_blocks":[original]}),
            ),
        }
    }

    fn native_round(
        protocol: wire::ProtocolFamily,
        response_id: &str,
        observation: &str,
    ) -> (Message, Message, Option<wire::ContinuationRef>) {
        let (provider, provider_id, endpoint, model, original) = match protocol {
            wire::ProtocolFamily::AnthropicMessages => (
                wire::NativeComputerProvider::Anthropic, "anthropic", "https://api.anthropic.com", "claude-opus-4-8",
                serde_json::from_value(json!({"type":"tool_use","id":"reused-call","name":"screenshot","input":{},"toolset_name":"computer"})).unwrap(),
            ),
            wire::ProtocolFamily::OpenAiResponses => (
                wire::NativeComputerProvider::OpenAi, "openai", "https://api.openai.com/v1", "gpt-5.5",
                lingxi_llm_client::providers::openai::computer::OpenAiComputerCall::from_response_item(&json!({
                    "type":"computer_call","id":format!("item-{response_id}"),"call_id":"reused-call","status":"completed",
                    "actions":[{"type":"screenshot"}],"pending_safety_checks":[]
                })).unwrap().into_content_block().unwrap(),
            ),
                wire::ProtocolFamily::GeminiInteractions => (
                    wire::NativeComputerProvider::Gemini, "gemini", "https://generativelanguage.googleapis.com/v1beta", "gemini-3.8-flash",
                wire::ContentBlock::Native {value:wire::NativeExtension::new(
                    lingxi_llm_client::providers::google::computer::CALL_FORMAT,
                    wire::JsonPayload::from_generated_value(&json!({"type":"function_call","id":"reused-call","name":"take_screenshot","arguments":{}})).unwrap()
                ).unwrap()},
            ),
            _ => unreachable!(),
        };
        let continuation = (protocol != wire::ProtocolFamily::AnthropicMessages).then(|| {
            serde_json::from_value::<wire::ContinuationRef>(json!({
                "protocol":protocol,"response_id":response_id,"provider_id":provider_id,"profile_name":provider_id,
                "endpoint_fingerprint":lingxi_llm_client::files::provider_file_endpoint_fingerprint(endpoint),
                "account_scope":"fixture-account","request_model":model
            })).unwrap()
        });
        let call = wire::decode_computer_calls(
            provider,
            std::slice::from_ref(&original),
            continuation.as_ref(),
            &wire::ComputerFrame {
                width: 800,
                height: 600,
                geometry_version: "screen".into(),
            },
        )
        .unwrap()
        .remove(0);
        let image = base64::engine::general_purpose::STANDARD.encode(observation);
        let receipt = wire::encode_computer_receipt(
            &call,
            &wire::ComputerReceiptInput {
                results: vec![wire::NativeComputerResult {
                    operation_index: 0,
                    status: wire::NativeExecutionStatus::Succeeded,
                    content: observation.into(),
                    blocks: Some(
                        lingxi_llm_client::protocol::JsonPayload::from_generated_value(
                            &serde_json::Value::Array(vec![json!({
                                "type": "image",
                                "source": {
                                    "type": "base64",
                                    "media_type": "image/png",
                                    "data": image
                                }
                            })]),
                        )
                        .expect("generated computer blocks are valid JSON"),
                    ),
                }],
                acknowledged_safety_checks: vec![],
            },
        )
        .unwrap();
        let source = serde_json::to_value(protocol)
            .unwrap()
            .as_str()
            .unwrap()
            .to_owned();
        let synthetic = format!("synthetic-{response_id}");
        let mut content = vec![
            ContentBlock::ToolCall {
                id: synthetic.clone(),
                name: "computer".into(),
                input: host_payload(json!({"action":"screenshot"})),
            },
            ContentBlock::ProviderContent {
                protocol: source.clone(),
                value: host_payload(json!({
                    "type":"lingxi_computer_binding","provider_response_id":response_id,"call":call,"tool_use_ids":[synthetic],"original_blocks":[original]
                })),
            },
        ];
        if let Some(reference) = &continuation {
            content.push(ContentBlock::ProviderContent {
                protocol: source.clone(),
                value: host_payload(json!({
                    "type":"lingxi_computer_continuation","continuation":reference
                })),
            });
        }
        (
            Message {
                api_output_config: None,
                role: "assistant".into(),
                content,
            },
            Message {
                api_output_config: None,
                role: "user".into(),
                content: vec![
                    ContentBlock::ToolResult {
                        tool_call_id: synthetic,
                        output: host_payload(json!(observation)),
                        is_error: None,
                        cache_control: None,
                        cache_reference: None,
                    },
                    ContentBlock::ProviderContent {
                        protocol: source,
                        value: host_payload(json!({
                            "type":"lingxi_computer_receipt","provider_response_id":response_id,"call_id":"reused-call","block":receipt
                        })),
                    },
                ],
            },
            continuation,
        )
    }

    #[tokio::test]
    async fn independent_computer_history_keeps_ordinary_results_across_provider_routes() {
        for source in [
            wire::ProtocolFamily::GeminiInteractions,
            wire::ProtocolFamily::OpenAiResponses,
            wire::ProtocolFamily::AnthropicMessages,
        ] {
            let (call, receipt, continuation) =
                native_round(source, "pending-response", "actual desktop observation");
            let messages = vec![call, receipt];
            for destination in [
                wire::ProtocolFamily::GeminiInteractions,
                wire::ProtocolFamily::OpenAiResponses,
                wire::ProtocolFamily::AnthropicMessages,
            ] {
                let model = match destination {
                    wire::ProtocolFamily::AnthropicMessages => "claude-opus-4-8",
                    wire::ProtocolFamily::OpenAiResponses => "gpt-5.5",
                    wire::ProtocolFamily::GeminiInteractions => "gemini-3.8-flash",
                    _ => unreachable!(),
                };
                crate::computer::scope_computer_request(
                    Some(crate::computer::ComputerRequestProjection {
                        native: None,
                        continuation: continuation.clone(),
                        binding: None,
                        submission: None,
                        ordinary_history: false,
                        context_epoch: 0,
                    }),
                    async {
                        let (request, _) = crate::computer::without_computer_request(|| {
                            history_input(model, &messages, &[], &[], destination)
                        })
                        .unwrap();
                        assert!(request.continuation.is_none());
                        let body = encoded_body(&request, destination);
                        let body = body.to_string();
                        assert!(
                            body.contains("synthetic-pending-response"),
                            "{source:?} -> {destination:?}: {body}"
                        );
                        assert!(body.contains("actual desktop observation"));
                        for excluded in [
                            "reused-call",
                            "toolset_name",
                            "_sdk_continuation",
                            "previous_response_id",
                            "previous_interaction_id",
                            "lingxi_computer",
                        ] {
                            assert!(
                                !body.contains(excluded),
                                "auxiliary wire contains native authority {excluded}: {body}"
                            );
                        }
                    },
                )
                .await;
                // Main replay still rejects a foreign native route.
                if source != destination {
                    assert!(history_input(model, &messages, &[], &[], destination).is_err());
                }
            }
        }
    }

    #[tokio::test]
    async fn profile_boundary_replays_ordinary_computer_history_without_continuation() {
        for protocol in [
            wire::ProtocolFamily::OpenAiResponses,
            wire::ProtocolFamily::GeminiInteractions,
        ] {
            let model = match protocol {
                wire::ProtocolFamily::OpenAiResponses => "gpt-5.5",
                _ => "gemini-3.8-flash",
            };
            let (call, receipt, _) = native_round(protocol, "old-response", "desktop result");
            let body = crate::computer::scope_computer_request(
                Some(crate::computer::ComputerRequestProjection {
                    native: None,
                    continuation: None,
                    binding: None,
                    submission: None,
                    ordinary_history: true,
                    context_epoch: 1,
                }),
                async {
                    let (request, _) = history_input(model, &[call, receipt], &[], &[], protocol)
                        .expect("ordinary replay must retain the completed desktop exchange");
                    encoded_body(&request, protocol).to_string()
                },
            )
            .await;
            assert!(body.contains("synthetic-old-response"), "{body}");
            assert!(body.contains("desktop result"), "{body}");
            for forbidden in [
                "previous_response_id",
                "previous_interaction_id",
                "lingxi_computer",
                "reused-call",
            ] {
                assert!(!body.contains(forbidden), "{body}");
            }
        }
    }

    #[tokio::test]
    async fn retired_provider_history_does_not_hide_current_anthropic_native_receipt() {
        for old_protocol in [
            wire::ProtocolFamily::OpenAiResponses,
            wire::ProtocolFamily::GeminiInteractions,
        ] {
            let (old_call, old_receipt, _) =
                native_round(old_protocol, "old-response", "old observation");
            let (mut fresh_call, mut fresh_receipt, _) = native_round(
                wire::ProtocolFamily::AnthropicMessages,
                "fresh-response",
                "new observation",
            );
            for item in fresh_call
                .content
                .iter_mut()
                .chain(&mut fresh_receipt.content)
            {
                if let ContentBlock::ProviderContent { value, .. } = item {
                    *value = value
                        .with_object_field("context_epoch", &wire::JsonPayload::parse("1").unwrap())
                        .unwrap();
                }
            }
            let expected: wire::ContentBlock = fresh_receipt
                .content
                .iter()
                .find_map(|item| {
                    let (_, value, _) = computer_marker(item)?;
                    Some(payload_field(value, "/block", "receipt").unwrap())
                })
                .unwrap();
            let (request, body) = crate::computer::scope_computer_request(
                Some(crate::computer::ComputerRequestProjection {
                    native: None,
                    continuation: None,
                    binding: None,
                    submission: None,
                    ordinary_history: true,
                    context_epoch: 1,
                }),
                async {
                    let (request, _) = history_input(
                        "claude-opus-4-8",
                        &[old_call, old_receipt, fresh_call, fresh_receipt],
                        &[],
                        &[],
                        wire::ProtocolFamily::AnthropicMessages,
                    )
                    .unwrap();
                    let body = encoded_body(&request, wire::ProtocolFamily::AnthropicMessages);
                    (request, body.to_string())
                },
            )
            .await;
            assert!(request
                .messages
                .iter()
                .flat_map(|message| &message.content)
                .any(|block| block == &expected));
            assert!(
                body.contains("synthetic-old-response"),
                "{old_protocol:?}: {body}"
            );
            assert!(
                !body.contains("synthetic-fresh-response"),
                "{old_protocol:?}: {body}"
            );
            assert!(body.contains("reused-call"), "{old_protocol:?}: {body}");
            assert!(
                body.contains(&base64::engine::general_purpose::STANDARD.encode("new observation")),
                "{old_protocol:?}: {body}"
            );
        }
    }

    #[tokio::test]
    async fn current_epoch_receipt_survives_older_history_for_every_native_provider() {
        for old_protocol in [
            wire::ProtocolFamily::OpenAiResponses,
            wire::ProtocolFamily::GeminiInteractions,
            wire::ProtocolFamily::AnthropicMessages,
        ] {
            for current_protocol in [
                wire::ProtocolFamily::OpenAiResponses,
                wire::ProtocolFamily::GeminiInteractions,
                wire::ProtocolFamily::AnthropicMessages,
            ] {
                let (old_call, old_receipt, _) =
                    native_round(old_protocol, "old-response", "old observation");
                let (mut current_call, mut current_receipt, continuation) =
                    native_round(current_protocol, "current-response", "current observation");
                for item in current_call
                    .content
                    .iter_mut()
                    .chain(&mut current_receipt.content)
                {
                    if let ContentBlock::ProviderContent { value, .. } = item {
                        *value = value
                            .with_object_field(
                                "context_epoch",
                                &wire::JsonPayload::parse("1").unwrap(),
                            )
                            .unwrap();
                    }
                }
                let expected: wire::ContentBlock = current_receipt
                    .content
                    .iter()
                    .find_map(|item| {
                        let (_, value, _) = computer_marker(item)?;
                        Some(payload_field(value, "/block", "receipt").unwrap())
                    })
                    .unwrap();
                let request = crate::computer::scope_computer_request(
                    Some(crate::computer::ComputerRequestProjection {
                        native: None,
                        continuation,
                        binding: None,
                        submission: None,
                        ordinary_history: true,
                        context_epoch: 1,
                    }),
                    async {
                        history_input(
                            "model",
                            &[old_call, old_receipt, current_call, current_receipt],
                            &[],
                            &[],
                            current_protocol,
                        )
                        .unwrap()
                        .0
                    },
                )
                .await;
                assert!(
                    request
                        .messages
                        .iter()
                        .flat_map(|message| &message.content)
                        .any(|block| block == &expected),
                    "{old_protocol:?} -> {current_protocol:?}"
                );
            }
        }
    }

    #[tokio::test]
    async fn profile_boundary_omits_abandoned_unpaired_computer_call() {
        let protocol = wire::ProtocolFamily::OpenAiResponses;
        let (call, _, _) = native_round(protocol, "old-response", "unused");
        let abandoned = Message {
            api_output_config: None,
            role: "user".into(),
            content: vec![
                ContentBlock::ProviderContent {
                    protocol: "open_ai_responses".into(),
                    value: host_payload(json!({
                        "type":"lingxi_computer_abandoned",
                        "call_ids":["reused-call"],
                        "call_identities":[["old-response","reused-call"]],
                        "reason":"Outcome unknown; observe again"
                    })),
                },
                ContentBlock::Text {
                    text: "Outcome unknown; observe again".into(),
                    cache_control: None,
                    citations: None,
                },
            ],
        };
        let body = crate::computer::scope_computer_request(
            Some(crate::computer::ComputerRequestProjection {
                native: None,
                continuation: None,
                binding: None,
                submission: None,
                ordinary_history: true,
                context_epoch: 1,
            }),
            async {
                let (request, _) =
                    history_input("gpt-5.5", &[call, abandoned], &[], &[], protocol).unwrap();
                encoded_body(&request, protocol).to_string()
            },
        )
        .await;
        assert!(body.contains("Outcome unknown; observe again"));
        assert!(!body.contains("synthetic-old-response"), "{body}");
        assert!(!body.contains("previous_response_id"), "{body}");
    }

    fn assert_current_receipt(body: &Value, protocol: wire::ProtocolFamily) {
        let current_image = base64::engine::general_purpose::STANDARD.encode("current observation");
        let obsolete_image =
            base64::engine::general_purpose::STANDARD.encode("obsolete observation");
        assert!(
            body.to_string().contains(&current_image),
            "{protocol:?}: {body}"
        );
        assert!(
            !body.to_string().contains(&obsolete_image),
            "{protocol:?}: {body}"
        );
        assert!(!body.to_string().contains("synthetic-"));
        assert!(!body.to_string().contains("lingxi_computer"));
        match protocol {
            wire::ProtocolFamily::AnthropicMessages => {
                let messages = body["messages"].as_array().unwrap();
                let blocks: Vec<_> = messages
                    .iter()
                    .flat_map(|message| message["content"].as_array().unwrap())
                    .collect();
                let calls: Vec<_> = blocks
                    .iter()
                    .filter(|block| block["type"] == "tool_use")
                    .collect();
                let results: Vec<_> = blocks
                    .iter()
                    .filter(|block| block["type"] == "tool_result")
                    .collect();
                assert_eq!(calls.len(), 1);
                assert_eq!(results.len(), 1);
                assert_eq!(calls[0]["id"], "reused-call");
                assert_eq!(results[0]["tool_use_id"], "reused-call");
                assert_eq!(calls[0]["toolset_name"], "computer");
                assert_eq!(results[0]["toolset_name"], "computer");
            }
            wire::ProtocolFamily::OpenAiResponses => {
                assert_eq!(body["previous_response_id"], "current-response");
                assert_eq!(body["input"].as_array().unwrap().len(), 1, "{body}");
                assert_eq!(body["input"][0]["type"], "computer_call_output");
                assert_eq!(body["input"][0]["call_id"], "reused-call");
            }
            wire::ProtocolFamily::GeminiInteractions => {
                assert_eq!(body["previous_interaction_id"], "current-response");
                let steps = body["input"]["steps"].as_array().unwrap();
                assert_eq!(steps.len(), 1, "{body}");
                assert_eq!(steps[0]["type"], "function_result");
                assert_eq!(steps[0]["call_id"], "reused-call");
                assert_eq!(
                    steps[0]["result"],
                    json!([
                        {"type": "text", "text": "current observation"},
                        {
                            "type": "image",
                            "data": current_image,
                            "mime_type": "image/png"
                        }
                    ]),
                    "{body}"
                );
                assert!(steps[0].get("_sdk_continuation").is_none());
            }
            _ => unreachable!(),
        }
    }

    #[tokio::test]
    async fn old_ack_does_not_suppress_reused_call_id_on_new_response() {
        for protocol in [
            wire::ProtocolFamily::OpenAiResponses,
            wire::ProtocolFamily::GeminiInteractions,
        ] {
            let (old_call, old_receipt, _) =
                native_round(protocol, "old-response", "obsolete observation");
            let (mut current_call, current_receipt, continuation) =
                native_round(protocol, "current-response", "current observation");
            let source = serde_json::to_value(protocol)
                .unwrap()
                .as_str()
                .unwrap()
                .to_owned();
            // The response accepting the old receipt can contain a new call with
            // the same opaque ID. Its ACK applies only to earlier messages.
            current_call.content.push(ContentBlock::ProviderContent {protocol:source,value:host_payload(json!({
                "type":"lingxi_computer_receipt_ack","call_ids":["reused-call"],"provider_response_id":"current-response"
            }))});
            let messages = [old_call, old_receipt, current_call, current_receipt];
            let model = continuation.as_ref().unwrap().request_model.clone();
            let (mut request, _) = crate::computer::scope_computer_request(
                Some(crate::computer::ComputerRequestProjection {
                    native: None,
                    continuation: continuation.clone(),
                    binding: None,
                    submission: None,
                    ordinary_history: false,
                    context_epoch: 0,
                }),
                async { history_input(&model, &messages, &[], &[], protocol).unwrap() },
            )
            .await;
            request.continuation = continuation;
            management_function(&mut request);
            assert!(request.native_options.is_empty());
            assert_eq!(request.tools[0].name, "computer");
            assert_current_receipt(&encoded_body(&request, protocol), protocol);
        }
    }

    #[tokio::test]
    async fn old_abandon_does_not_remove_reused_call_id_on_new_response() {
        for protocol in [
            wire::ProtocolFamily::AnthropicMessages,
            wire::ProtocolFamily::OpenAiResponses,
            wire::ProtocolFamily::GeminiInteractions,
        ] {
            let (old_call, old_receipt, _) =
                native_round(protocol, "old-response", "obsolete observation");
            let (current_call, current_receipt, continuation) =
                native_round(protocol, "current-response", "current observation");
            let source = serde_json::to_value(protocol)
                .unwrap()
                .as_str()
                .unwrap()
                .to_owned();
            let messages = [
                old_call,
                old_receipt,
                Message {
                    api_output_config: None,
                    role: "user".into(),
                    content: vec![
                        ContentBlock::ProviderContent {
                            protocol: source,
                            value: host_payload(json!({
                                "type":"lingxi_computer_abandoned","call_ids":["reused-call"],"call_identities":[["old-response","reused-call"]],"reason":"Previous outcome unknown; obtain a fresh observation"
                            })),
                        },
                        ContentBlock::Text {
                            text: "Obtain a fresh observation".into(),
                            citations: None,
                            cache_control: None,
                        },
                    ],
                },
                current_call,
                current_receipt,
            ];
            let model = continuation
                .as_ref()
                .map_or("claude-opus-4-8", |reference| {
                    reference.request_model.as_str()
                });
            let (mut request, _) = crate::computer::scope_computer_request(
                Some(crate::computer::ComputerRequestProjection {
                    native: None,
                    continuation: continuation.clone(),
                    binding: None,
                    submission: None,
                    ordinary_history: false,
                    context_epoch: 0,
                }),
                async { history_input(model, &messages, &[], &[], protocol).unwrap() },
            )
            .await;
            request.continuation = continuation;
            management_function(&mut request);
            let body = encoded_body(&request, protocol);
            assert_current_receipt(&body, protocol);
            if protocol == wire::ProtocolFamily::AnthropicMessages {
                assert!(body.to_string().contains("Obtain a fresh observation"));
            }
        }
    }

    #[test]
    fn late_abandon_marker_does_not_remove_a_new_response_with_reused_call_id() {
        let protocol = wire::ProtocolFamily::AnthropicMessages;
        let (old_call, old_receipt, _) =
            native_round(protocol, "old-response", "obsolete observation");
        let (current_call, mut current_receipt, _) =
            native_round(protocol, "current-response", "current observation");
        current_receipt.content.push(ContentBlock::ProviderContent {
            protocol:"anthropic_messages".into(),
            value:host_payload(json!({"type":"lingxi_computer_abandoned","call_ids":["reused-call"],"call_identities":[["old-response","reused-call"]],"reason":"Previous outcome unknown; observe again"})),
        });
        let (mut request, _) = history_input(
            "claude-opus-4-8",
            &[old_call, old_receipt, current_call, current_receipt],
            &[],
            &[],
            protocol,
        )
        .unwrap();
        management_function(&mut request);
        assert_current_receipt(&encoded_body(&request, protocol), protocol);
    }

    #[test]
    fn computer_markers_restore_old_binding_and_strip_only_mapped_rows() {
        let synthetic = ContentBlock::ToolCall {
            id: "synthetic".into(),
            name: "computer".into(),
            input: host_payload(json!({"action":"screenshot"})),
        };
        let unrelated = ContentBlock::ToolCall {
            id: "ordinary".into(),
            name: "computer".into(),
            input: host_payload(json!({"action":"get_access"})),
        };
        let result = |id: &str| ContentBlock::ToolResult {
            tool_call_id: id.into(),
            output: host_payload(json!("done")),
            is_error: None,
            cache_control: None,
            cache_reference: None,
        };
        let receipt: wire::ContentBlock = serde_json::from_value(json!({
            "type":"tool_result","tool_use_id":"native-call","content":"final hook output","toolset_name":"computer"
        })).unwrap();
        let messages = vec![
            Message {
                api_output_config: None,
                role: "assistant".into(),
                content: vec![synthetic, unrelated, computer_binding(&["synthetic"])],
            },
            Message {
                api_output_config: None,
                role: "user".into(),
                content: vec![
                    result("synthetic"),
                    result("ordinary"),
                    ContentBlock::ProviderContent {
                        protocol: "anthropic_messages".into(),
                        value: host_payload(
                            json!({"type":"lingxi_computer_receipt","provider_response_id":"old-response","call_id":"native-call","block":receipt}),
                        ),
                    },
                ],
            },
        ];
        let (request, _) = history_input(
            "model",
            &messages,
            &[],
            &[],
            wire::ProtocolFamily::AnthropicMessages,
        )
        .unwrap();
        assert_eq!(request.messages[0].content.len(), 2);
        assert!(
            matches!(&request.messages[0].content[0], wire::ContentBlock::ToolUse{id,..} if id.as_str()=="ordinary")
        );
        assert!(
            matches!(&request.messages[0].content[1], wire::ContentBlock::ToolUse{id,toolset_name,..} if id.as_str()=="native-call" && toolset_name.as_deref()==Some("computer"))
        );
        assert_eq!(
            request.messages[1].content,
            vec![block(&result("ordinary")).unwrap(), receipt]
        );
        let encoded = serde_json::to_string(&request).unwrap();
        assert!(!encoded.contains("lingxi_computer"));
        assert!(!encoded.contains("synthetic"));
    }

    #[test]
    fn computer_history_rejects_protocol_switch_and_malformed_binding() {
        let message = Message {
            api_output_config: None,
            role: "assistant".into(),
            content: vec![computer_binding(&["synthetic"])],
        };
        assert!(history_input(
            "model",
            &[message],
            &[],
            &[],
            wire::ProtocolFamily::OpenAiResponses
        )
        .is_err());
        let mut malformed = computer_binding(&["same", "same"]);
        assert!(history_input(
            "model",
            &[Message {
                api_output_config: None,
                role: "assistant".into(),
                content: vec![malformed.clone()]
            }],
            &[],
            &[],
            wire::ProtocolFamily::AnthropicMessages
        )
        .is_err());
        if let ContentBlock::ProviderContent { value, .. } = &mut malformed {
            *value = value
                .with_object_field("tool_use_ids", &host_payload(json!(["single"])))
                .unwrap()
                .without_object_field("original_blocks")
                .unwrap();
        }
        assert!(history_input(
            "model",
            &[Message {
                api_output_config: None,
                role: "assistant".into(),
                content: vec![malformed]
            }],
            &[],
            &[],
            wire::ProtocolFamily::AnthropicMessages
        )
        .is_err());
    }

    #[test]
    fn acknowledged_computer_receipt_is_not_submitted_again_on_continuation_protocols() {
        let receipt: wire::ContentBlock = serde_json::from_value(json!({
            "type":"tool_result","tool_use_id":"native-call","content":"old image","toolset_name":"computer"
        })).unwrap();
        for protocol in [
            wire::ProtocolFamily::OpenAiResponses,
            wire::ProtocolFamily::GeminiInteractions,
        ] {
            let source = serde_json::to_value(protocol)
                .unwrap()
                .as_str()
                .unwrap()
                .to_owned();
            let messages = [
                Message {
                    api_output_config: None,
                    role: "user".into(),
                    content: vec![ContentBlock::ProviderContent {
                        protocol: source.clone(),
                        value: host_payload(
                            json!({"type":"lingxi_computer_receipt","provider_response_id":"old-response","call_id":"native-call","block":receipt}),
                        ),
                    }],
                },
                Message {
                    api_output_config: None,
                    role: "assistant".into(),
                    content: vec![ContentBlock::ProviderContent {
                        protocol: source,
                        value: host_payload(
                            json!({"type":"lingxi_computer_receipt_ack","call_ids":["native-call"]}),
                        ),
                    }],
                },
            ];
            let (request, _) = history_input("model", &messages, &[], &[], protocol).unwrap();
            assert!(request.messages.is_empty());
        }
    }

    #[test]
    fn acknowledged_claude_receipt_pairs_with_original_call_on_next_function_request() {
        let receipt: wire::ContentBlock = serde_json::from_value(json!({
            "type":"tool_result","tool_use_id":"native-call","content":"final screenshot","toolset_name":"computer"
        })).unwrap();
        let messages = [
            Message {
                api_output_config: None,
                role: "assistant".into(),
                content: vec![computer_binding(&["synthetic"])],
            },
            Message {
                api_output_config: None,
                role: "user".into(),
                content: vec![ContentBlock::ProviderContent {
                    protocol: "anthropic_messages".into(),
                    value: host_payload(
                        json!({"type":"lingxi_computer_receipt","provider_response_id":"old-response","call_id":"native-call","block":receipt}),
                    ),
                }],
            },
            Message {
                api_output_config: None,
                role: "assistant".into(),
                content: vec![ContentBlock::ProviderContent {
                    protocol: "anthropic_messages".into(),
                    value: host_payload(
                        json!({"type":"lingxi_computer_receipt_ack","call_ids":["native-call"]}),
                    ),
                }],
            },
            Message {
                api_output_config: None,
                role: "user".into(),
                content: vec![ContentBlock::Text {
                    text: "Check access again".into(),
                    citations: None,
                    cache_control: None,
                }],
            },
        ];
        let (mut request, _) = history_input(
            "claude-opus-4-8",
            &messages,
            &[],
            &[],
            wire::ProtocolFamily::AnthropicMessages,
        )
        .unwrap();
        management_function(&mut request);
        let body = encoded_body(&request, wire::ProtocolFamily::AnthropicMessages);
        assert_eq!(body["tools"][0]["name"], "computer");
        assert_eq!(body["messages"][0]["content"][0]["type"], "tool_use");
        assert_eq!(body["messages"][0]["content"][0]["id"], "native-call");
        assert_eq!(
            body["messages"][0]["content"][0]["toolset_name"],
            "computer"
        );
        assert_eq!(body["messages"][1]["content"][0]["type"], "tool_result");
        assert_eq!(
            body["messages"][1]["content"][0]["tool_use_id"],
            "native-call"
        );
        assert_eq!(
            body["messages"][1]["content"][0]["toolset_name"],
            "computer"
        );
        assert!(!body.to_string().contains("lingxi_computer"));
    }

    #[test]
    fn abandoned_native_work_is_omitted_from_fresh_function_history() {
        for protocol in [
            wire::ProtocolFamily::AnthropicMessages,
            wire::ProtocolFamily::OpenAiResponses,
            wire::ProtocolFamily::GeminiInteractions,
        ] {
            let source = serde_json::to_value(protocol)
                .unwrap()
                .as_str()
                .unwrap()
                .to_owned();
            let (provider, original) = match protocol {
                wire::ProtocolFamily::AnthropicMessages => (wire::NativeComputerProvider::Anthropic,
                    serde_json::from_value(json!({"type":"tool_use","id":"native-call","name":"screenshot","input":{},"toolset_name":"computer"})).unwrap()),
                wire::ProtocolFamily::OpenAiResponses => (wire::NativeComputerProvider::OpenAi,
                    lingxi_llm_client::providers::openai::computer::OpenAiComputerCall::from_response_item(&json!({
                        "type":"computer_call","id":"native-item","call_id":"native-call","status":"completed",
                        "actions":[{"type":"screenshot"}],"pending_safety_checks":[]
                    })).unwrap().into_content_block().unwrap()),
                _ => (wire::NativeComputerProvider::Gemini, wire::ContentBlock::Native {value:wire::NativeExtension::new(
                    lingxi_llm_client::providers::google::computer::CALL_FORMAT,
                    wire::JsonPayload::from_generated_value(&json!({"type":"function_call","id":"native-call","name":"take_screenshot","arguments":{}})).unwrap()
                ).unwrap()}),
            };
            let continuation:wire::ContinuationRef = serde_json::from_value(json!({
                "protocol":protocol,"response_id":"old-response","provider_id":"provider","profile_name":"profile",
                "endpoint_fingerprint":"endpoint","account_scope":"account","request_model":"model"
            })).unwrap();
            let calls = wire::decode_computer_calls(
                provider,
                std::slice::from_ref(&original),
                Some(&continuation),
                &wire::ComputerFrame {
                    width: 800,
                    height: 600,
                    geometry_version: "screen".into(),
                },
            )
            .unwrap();
            let binding = ContentBlock::ProviderContent {
                protocol: source.clone(),
                value: host_payload(json!({
                    "type":"lingxi_computer_binding","provider_response_id":"old-response","call":calls[0],"tool_use_ids":["synthetic"],"original_blocks":[original]
                })),
            };
            let receipt:wire::ContentBlock = serde_json::from_value(json!({"type":"tool_result","tool_use_id":"native-call","content":"obsolete receipt","toolset_name":"computer"})).unwrap();
            let messages = [
                Message {
                    api_output_config: None,
                    role: "assistant".into(),
                    content: vec![
                        ContentBlock::ToolCall {
                            id: "ordinary".into(),
                            name: "computer".into(),
                            input: host_payload(json!({"action":"get_access"})),
                        },
                        ContentBlock::ToolCall {
                            id: "synthetic".into(),
                            name: "computer".into(),
                            input: host_payload(json!({"action":"screenshot"})),
                        },
                        binding,
                    ],
                },
                Message {
                    api_output_config: None,
                    role: "user".into(),
                    content: vec![
                        ContentBlock::ToolResult {
                            tool_call_id: "ordinary".into(),
                            output: host_payload(json!("normal audit result")),
                            is_error: None,
                            cache_control: None,
                            cache_reference: None,
                        },
                        ContentBlock::ToolResult {
                            tool_call_id: "synthetic".into(),
                            output: host_payload(json!("old synthetic result")),
                            is_error: None,
                            cache_control: None,
                            cache_reference: None,
                        },
                        ContentBlock::ProviderContent {
                            protocol: source.clone(),
                            value: host_payload(
                                json!({"type":"lingxi_computer_receipt","provider_response_id":"old-response","call_id":"native-call","block":receipt}),
                            ),
                        },
                    ],
                },
                Message {
                    api_output_config: None,
                    role: "user".into(),
                    content: vec![
                        ContentBlock::ProviderContent {
                            protocol: source,
                            value: host_payload(
                                json!({"type":"lingxi_computer_abandoned","call_ids":["native-call"],"call_identities":[["old-response","native-call"]],"reason":"started action outcome unknown; observe again"}),
                            ),
                        },
                        ContentBlock::Text {
                            text: "Execution outcome unknown; perform a fresh observation".into(),
                            citations: None,
                            cache_control: None,
                        },
                    ],
                },
            ];
            let model = match protocol {
                wire::ProtocolFamily::AnthropicMessages => "claude-opus-4-8",
                wire::ProtocolFamily::OpenAiResponses => "gpt-5.5",
                _ => "gemini-3.8-flash",
            };
            let (mut request, _) = history_input(model, &messages, &[], &[], protocol).unwrap();
            management_function(&mut request);
            let body = encoded_body(&request, protocol).to_string();
            for missing in [
                "native-call",
                "obsolete receipt",
                "synthetic",
                "lingxi_computer",
            ] {
                assert!(!body.contains(missing), "{protocol:?}: {body}");
            }
            assert!(body.contains("normal audit result"));
            assert!(body.contains("ordinary"));
            assert!(body.contains("perform a fresh observation"));
            assert!(request.continuation.is_none());
        }
    }

    #[test]
    fn malformed_abandoned_markers_fail_closed() {
        for value in [
            json!({"type":"lingxi_computer_abandoned","call_ids":[],"reason":"unknown"}),
            json!({"type":"lingxi_computer_abandoned","call_ids":["id"],"reason":""}),
            json!({"type":"lingxi_computer_abandoned","call_ids":["id","id"],"reason":"unknown"}),
            json!({"type":"lingxi_computer_abandoned","call_ids":["id"],"reason":"unknown","force":true}),
        ]
        .map(host_payload)
        {
            let message = Message {
                api_output_config: None,
                role: "user".into(),
                content: vec![ContentBlock::ProviderContent {
                    protocol: "anthropic_messages".into(),
                    value,
                }],
            };
            assert!(history_input(
                "model",
                &[message],
                &[],
                &[],
                wire::ProtocolFamily::AnthropicMessages
            )
            .is_err());
        }
    }

    #[tokio::test]
    async fn interactions_continuation_sends_only_new_user_input() {
        let continuation: wire::ContinuationRef = serde_json::from_value(json!({
            "protocol":"gemini_interactions","response_id":"interaction-current","provider_id":"gemini",
            "profile_name":"gemini","endpoint_fingerprint":"endpoint","account_scope":"account","request_model":"model"
        })).unwrap();
        let messages = [
            Message {
                api_output_config: None,
                role: "user".into(),
                content: vec![ContentBlock::Text {
                    text: "old user input".into(),
                    citations: None,
                    cache_control: None,
                }],
            },
            Message {
                api_output_config: None,
                role: "assistant".into(),
                content: vec![
                    ContentBlock::ToolCall {
                        id: "current-call".into(),
                        name: "Read".into(),
                        input: host_payload(json!({})),
                    },
                    ContentBlock::ProviderContent {
                        protocol: "gemini_interactions".into(),
                        value: host_payload(
                            json!({"type":"lingxi_computer_continuation","continuation":continuation}),
                        ),
                    },
                ],
            },
            Message {
                api_output_config: None,
                role: "user".into(),
                content: vec![ContentBlock::ToolResult {
                    tool_call_id: "current-call".into(),
                    output: host_payload(json!("new tool result")),
                    is_error: None,
                    cache_control: None,
                    cache_reference: None,
                }],
            },
        ];
        let (request, _) = crate::computer::scope_computer_request(
            Some(crate::computer::ComputerRequestProjection {
                native: None,
                continuation: Some(continuation),
                binding: None,
                submission: None,
                ordinary_history: false,
                context_epoch: 0,
            }),
            async {
                history_input(
                    "model",
                    &messages,
                    &[],
                    &[],
                    wire::ProtocolFamily::GeminiInteractions,
                )
                .unwrap()
            },
        )
        .await;
        assert_eq!(request.messages.len(), 2);
        assert!(
            matches!(&request.messages[0].content[0], wire::ContentBlock::ToolUse{id,..} if id.as_str()=="current-call")
        );
        assert!(
            matches!(&request.messages[1].content[0], wire::ContentBlock::ToolResult{content,..} if content.string_at("").as_deref()==Some("new tool result"))
        );
        assert!(!serde_json::to_string(&request)
            .unwrap()
            .contains("old user input"));
    }

    #[tokio::test]
    async fn responses_computer_continuation_omits_historical_function_outputs() {
        let continuation: wire::ContinuationRef = serde_json::from_value(json!({
            "protocol":"open_ai_responses","response_id":"response-current","provider_id":"openai",
            "profile_name":"openai","endpoint_fingerprint":lingxi_llm_client::files::provider_file_endpoint_fingerprint("https://api.openai.com/v1"),
            "account_scope":"account","request_model":"model"
        })).unwrap();
        let result = |id: &str, text: &str| ContentBlock::ToolResult {
            tool_call_id: id.into(),
            output: host_payload(json!(text)),
            is_error: None,
            cache_control: None,
            cache_reference: None,
        };
        let messages = [
            Message {
                api_output_config: None,
                role: "assistant".into(),
                content: vec![ContentBlock::ToolCall {
                    id: "old-call".into(),
                    name: "computer".into(),
                    input: host_payload(json!({"action":"get_access"})),
                }],
            },
            Message {
                api_output_config: None,
                role: "user".into(),
                content: vec![result("old-call", "old accepted output")],
            },
            Message {
                api_output_config: None,
                role: "assistant".into(),
                content: vec![
                    ContentBlock::ToolCall {
                        id: "current-call".into(),
                        name: "computer".into(),
                        input: host_payload(json!({"action":"get_access"})),
                    },
                    ContentBlock::ProviderContent {
                        protocol: "open_ai_responses".into(),
                        value: host_payload(
                            json!({"type":"lingxi_computer_continuation","continuation":continuation}),
                        ),
                    },
                ],
            },
            Message {
                api_output_config: None,
                role: "user".into(),
                content: vec![result("current-call", "new output")],
            },
        ];
        let (mut request, _) = crate::computer::scope_computer_request(
            Some(crate::computer::ComputerRequestProjection {
                native: None,
                continuation: Some(continuation.clone()),
                binding: None,
                submission: None,
                ordinary_history: false,
                context_epoch: 0,
            }),
            async {
                history_input(
                    "model",
                    &messages,
                    &[],
                    &[],
                    wire::ProtocolFamily::OpenAiResponses,
                )
                .unwrap()
            },
        )
        .await;
        request.continuation = Some(continuation);
        management_function(&mut request);
        let body = encoded_body(&request, wire::ProtocolFamily::OpenAiResponses);
        assert_eq!(body["previous_response_id"], "response-current");
        assert_eq!(body["input"].as_array().unwrap().len(), 1);
        assert_eq!(body["input"][0]["type"], "function_call_output");
        assert_eq!(body["input"][0]["call_id"], "current-call");
        assert_eq!(body["input"][0]["output"], "new output");
        assert!(!body.to_string().contains("old-call"));
        assert!(!body.to_string().contains("old accepted output"));
    }

    #[test]
    fn nullable_text_citations_survive_next_request_projection() {
        for (citations, expected) in [
            (None, None),
            (Some(None), Some(Value::Null)),
            (
                Some(Some(
                    wire::JsonPayload::from_generated_value(&json!([])).unwrap(),
                )),
                Some(json!([])),
            ),
        ] {
            let message = Message {
                api_output_config: None,
                role: "user".into(),
                content: vec![ContentBlock::Text {
                    text: "prompt".into(),
                    citations,
                    cache_control: None,
                }],
            };
            let content =
                message_content(&message, wire::ProtocolFamily::AnthropicMessages).unwrap();
            let value = serde_json::to_value(&content[0]).unwrap();
            assert_eq!(value.get("citations"), expected.as_ref());
        }
    }

    #[test]
    fn omitted_tool_result_error_survives_next_request_projection() {
        let result = ContentBlock::ToolResult {
            tool_call_id: "toolu_1".into(),
            output: host_payload(json!("ok")),
            is_error: None,
            cache_control: None,
            cache_reference: None,
        };
        let projected = block(&result).unwrap();
        assert!(serde_json::to_value(projected)
            .unwrap()
            .get("is_error")
            .is_none());
    }

    #[test]
    fn history_edge_consumes_companion_once_and_preserves_tool_metadata() {
        let native = wire::ContentBlock::ToolUse {
            id: wire::ToolUseId::new("call-1"),
            name: "old".into(),
            input: host_payload(json!({})),
            provider_id: Some("provider-1".into()),
            caller: None,
            toolset_name: Some("browser".into()),
            thought_signature: None,
        };
        let history = vec![Message {
            api_output_config: None,
            role: "assistant".into(),
            content: vec![
                ContentBlock::ToolCall {
                    id: "call-1".into(),
                    name: "updated".into(),
                    input: host_payload(json!({"url":"example"})),
                },
                ContentBlock::ProviderContent {
                    protocol: "anthropic_messages".into(),
                    value: host_payload(json!({"type":"lingxi_replay_metadata","block":native})),
                },
            ],
        }];
        let (input, overrides) = history_input(
            "model",
            &history,
            &[],
            &[],
            wire::ProtocolFamily::AnthropicMessages,
        )
        .unwrap();
        assert!(overrides.is_empty());
        assert_eq!(input.messages[0].content.len(), 1);
        let wire::ContentBlock::ToolUse {
            name,
            input,
            provider_id,
            toolset_name,
            ..
        } = &input.messages[0].content[0]
        else {
            panic!("canonical tool use")
        };
        assert_eq!(name, "updated");
        assert_eq!(input.string_at("/url").as_deref(), Some("example"));
        assert_eq!(provider_id.as_deref(), Some("provider-1"));
        assert_eq!(toolset_name.as_deref(), Some("browser"));
    }

    #[test]
    fn filtered_history_remaps_exact_strings_and_typed_cache_positions_together() {
        let history = vec![Message {
            api_output_config: None,
            role: "user".into(),
            content: vec![
                ContentBlock::ProviderContent {
                    protocol: "open_ai_responses".into(),
                    value: host_payload(json!({"type":"reasoning","id":"r"})),
                },
                ContentBlock::TextJsUtf16 {
                    text: "�".into(),
                    utf16_code_units: vec![0xd800],
                    citations: None,
                    cache_control: Some(CacheControl::Ephemeral),
                },
            ],
        }];
        let (input, overrides) = history_input(
            "model",
            &history,
            &[],
            &[],
            wire::ProtocolFamily::AnthropicMessages,
        )
        .unwrap();
        assert_eq!(input.messages[0].content.len(), 1);
        assert!(matches!(
            input.messages[0].content[0],
            wire::ContentBlock::Text { .. }
        ));
        assert_eq!(overrides["/messages/0/content/0/text"], vec![0xd800]);
        assert_eq!(
            input.prompt_cache.breakpoints[0].position,
            wire::CachePosition::Message { index: 0, block: 0 }
        );
    }
}

#[cfg(test)]
#[path = "history_cache_tests.rs"]
mod cache_tests;
