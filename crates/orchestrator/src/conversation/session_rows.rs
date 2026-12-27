//! Session-only metadata for native CLI routes. These fields never
//! enter the provider message, model selection or permission checks.
use super::{ConversationOrchestrator, Source};
use crate::streaming_loop::ReadArrival;
use lingxi_core::types::MessageId;
use llm_runtime::model::user_agent::CLAUDE_CODE_REFERENCE_VERSION;
use session::JsonlMessage;
use std::collections::{HashMap, HashSet};

#[derive(Default)]
pub(crate) struct SdkPosition {
    turn: u32,
    last_uuid: Option<String>,
    context_date: Option<String>,
    interactive_rows: usize,
    legacy_position: bool,
    typed_turn: bool,
    pub(crate) checkpoint_prompt: Option<MessageId>,
    pub(crate) checkpoint: Option<(session::file_history::SnapshotRecord, jiff::Timestamp, bool)>,
    pub(crate) cli_inputs: super::super::native_classifier_context::CliInputs,
    compact_checkpoint: bool,
    plan_path_used: bool,
    closing: CliSummary,
    /// Only hashes of the previous successful physical request remain live.
    request_base: Option<(String, uuid::Uuid, Vec<String>)>,
    // A tool block already waiting at message_start precedes the first
    // request receipt. Only that physical request may own an overlap.
    buffered_read: Option<(uuid::Uuid, ReadArrival)>,
    // The model sees one response, but each block has its own on-disk UUID.
    assistant_rows: HashMap<MessageId, Vec<String>>,
}

/// The exit record links a committed leaf to the human prompt. Derive it
/// from durable rows rather than model input, which can contain attachments.
#[derive(Default)]
struct CliSummary {
    prompt: Option<String>,
    owner: Option<String>,
    tools: Vec<String>,
    tools_changed: bool,
    inherited: bool,
}

impl CliSummary {
    fn observe(&mut self, row: &JsonlMessage, restoring: bool) {
        if row.is_sidechain {
            return;
        }
        if restoring {
            self.inherited = row.extra.contains_property("forkedFrom");
        } else {
            self.owner = Some(row.session_id.clone());
        }
        if row.message_type == "assistant" {
            let len = row
                .message
                .get_property("content")
                .and_then(|v| v.array_len())
                .unwrap_or_default();
            for index in 0..len {
                if row.message.string_at(&format!("/content/{index}/type")) != Some("tool_use") {
                    continue;
                }
                if let Some(name) = row
                    .message
                    .string_at(&format!("/content/{index}/name"))
                    .filter(|n| !n.is_empty())
                {
                    if !self.tools.iter().any(|t| t == name) {
                        self.tools.push(name.to_owned());
                        self.tools_changed |= !restoring;
                    }
                }
            }
        } else if row.message_type == "user"
            && matches!(row.extra.string_at("/promptSource"), Some("typed" | "sdk"))
            && !row.extra.contains_property("sourceToolAssistantUUID")
            && !row.extra.contains_property("isCompactSummary")
            && row.extra.get_property("isMeta").and_then(|v| v.as_bool()) != Some(true)
        {
            // On the first exit of a fork the label is the original prompt.
            if !self.inherited || self.prompt.is_none() {
                self.prompt = row
                    .message
                    .string_at("/content")
                    .or_else(|| row.message.string_at("/content/0/text"))
                    .map(session::jsonl::normalize_last_prompt)
                    .filter(|v| !v.is_empty());
            }
        }
    }
}

impl SdkPosition {
    fn restore(messages: &[JsonlMessage]) -> Self {
        // Only the selected branch counts. A compact summary carries the
        // previous turn even when no original SDK prompt survived pruning.
        let mut position = Self::default();
        for row in messages {
            position.closing.observe(row, true);
            if !row.is_sidechain {
                position.interactive_rows += 1;
                position.plan_path_used |= row
                    .slug
                    .as_deref()
                    .is_some_and(lingxi_core::host::plan_files::is_valid_plan_slug);
            }
            if !row.is_sidechain && row.message_type == "assistant" {
                if let Some(logical) = row
                    .extra
                    .string_at("/logicalMessageId")
                    .and_then(|id| uuid::Uuid::parse_str(id).ok())
                {
                    position.record_block(MessageId::from_uuid(logical), row.uuid.clone());
                }
            }
            if !row.is_sidechain && row.message_type == "attachment" {
                if let Some(payload) = &row.attachment_projection {
                    if payload.string_at("/type") == Some("date") {
                        position.context_date = payload.string_at("/date").map(str::to_owned);
                    }
                }
            }
            if row.is_sidechain || row.message_type != "user" {
                continue;
            }
            position.cli_inputs.observe(row, false);
            let sdk = row.extra.string_at("/promptSource") == Some("sdk");
            let typed = row.extra.string_at("/promptSource") == Some("typed");
            let summary = row
                .extra
                .get_property("isCompactSummary")
                .and_then(|value| value.as_bool())
                == Some(true);
            let task = crate::resume::is_session_task_turn(row);
            if summary || sdk || typed || task {
                position.compact_checkpoint = summary;
            }
            if !sdk && !typed && !summary && !task {
                if row.prompt_id.is_none()
                    && !row.extra.contains_property("sourceToolAssistantUUID")
                    && !row.extra.contains_property("isMeta")
                {
                    position.legacy_position = true;
                }
                continue;
            }
            if let Some(turn) = row
                .extra
                .number_at("/turnPosition/turnIndex")
                .filter(|turn| (0.0..=f64::from(u32::MAX)).contains(turn) && turn.fract() == 0.0)
            {
                #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
                {
                    position.turn = turn as u32;
                }
                position.legacy_position = false;
                position.last_uuid = Some(row.uuid.clone());
            } else if typed {
                position.legacy_position = true;
            } else if sdk || task {
                position.admit(&row.uuid);
            }
        }
        position
    }

    pub(crate) fn appended(&mut self, row: &JsonlMessage) {
        if !row.is_sidechain {
            self.interactive_rows = self.interactive_rows.saturating_add(1);
            self.closing.observe(row, false);
            self.cli_inputs.observe(row, true);
        }
    }

    pub(super) fn record_block(&mut self, logical: MessageId, row: String) {
        self.assistant_rows.entry(logical).or_default().push(row);
    }

    pub(super) fn forget_blocks(&mut self, removed: &HashMap<String, Option<String>>) {
        self.assistant_rows.retain(|_, rows| {
            rows.retain(|uuid| !removed.contains_key(uuid));
            !rows.is_empty()
        });
    }

    pub(crate) fn retain_messages(&mut self, retained: &HashSet<MessageId>) {
        self.assistant_rows.retain(|id, _| retained.contains(id));
        self.cli_inputs.retain(retained);
        self.compact_checkpoint = true;
        self.request_base = None;
        self.buffered_read = None;
    }

    /// Only rewrite locally generated standard boundaries. External and
    /// native-exact boundaries already have authoritative row membership.
    pub(crate) fn link_preserved_rows(&self, metadata: &mut compaction::CompactBoundaryMetadata) {
        let (Some(segment), Some(messages)) = (
            &mut metadata.preserved_segment,
            &mut metadata.preserved_messages,
        ) else {
            return;
        };
        let mut physical = Vec::new();
        for id in &messages.uuids {
            if let Some(rows) = uuid::Uuid::parse_str(id)
                .ok()
                .and_then(|uuid| self.assistant_rows.get(&MessageId::from_uuid(uuid)))
            {
                physical.extend(rows.iter().cloned());
            } else {
                physical.push(id.clone());
            }
        }
        segment.head_uuid = physical.first().cloned();
        segment.tail_uuid = physical.last().cloned();
        messages.all_uuids.clone_from(&physical);
        messages.uuids = physical;
    }

    fn admit(&mut self, uuid: &str) {
        if self.last_uuid.as_deref() != Some(uuid) {
            self.turn = self.turn.saturating_add(1);
            self.last_uuid = Some(uuid.to_owned());
        }
    }
}

/// Shared 2.1.358 JSONL and SDK UTF-16 spans for a framed foreground report.
/// Require the actual output to match the structured report before assigning
/// spans. Hook replacements and one-shot agents can lack a trailer.
#[must_use]
pub fn agent_report_parts(result: &Source, model_text: &Source) -> Option<Source> {
    use lingxi_core::host::handback::{handback_frame, HANDBACK_FRAME};
    if result.string_at("/status") != Some("completed")
        || result.number_at("/harnessNoteCount") != Some(0.0)
        || result.number_at("/harnessTailCount") != Some(0.0)
        || result.array_len("/content") != Some(1)
        || result.string_at("/content/0/type") != Some("text")
    {
        return None;
    }
    let body = result.string_at("/content/0/text")?;
    let framed = handback_frame(body);
    let trailer = model_text
        .string_at("")?
        .strip_prefix(&framed)?
        .strip_prefix('\n')?;
    let id = result.string_at("/agentId")?;
    if !trailer.starts_with(&format!("agentId: {id}")) || !trailer.ends_with("</usage>") {
        return None;
    }
    let prefix = HANDBACK_FRAME.encode_utf16().count() + 1;
    Some(Source::plain(serde_json::json!([
        {"kind":"note","length":0},
        {"kind":"wording","length":prefix},
        {"kind":"report","length":framed.encode_utf16().count()-prefix},
        {"kind":"other","length":1},
        {"kind":"wording","length":trailer.encode_utf16().count()}
    ])))
}

fn set(row: &mut JsonlMessage, key: &str, value: Source) {
    row.extra
        .set_field(key, value)
        .expect("transcript metadata is an object");
}

/// The accepted tool's provenance travels with its ID until the JSONL row
/// is emitted. A similarly shaped Mod or MCP payload is not a Bash failure.
pub(crate) struct SessionToolResult {
    fields: Source,
    failed_bash: bool,
}

fn stamp_tool_result(row: &mut JsonlMessage, result: Option<SessionToolResult>) {
    if row.extra.contains_property("sourceToolAssistantUUID") {
        if let Ok(block) = row.message.subprojection("/content/0") {
            if block.string_at("/type") == Some("tool_result") {
                let failed_bash = result.as_ref().is_some_and(|r| r.failed_bash)
                    && block.get_property("is_error").and_then(|v| v.as_bool()) == Some(true);
                if failed_bash {
                    // Keep the original structured data for Mods and the
                    // live history. Only the transcript has this scalar.
                    if let Some(content) = block.string_units("/content") {
                        let mut units = "Error: ".encode_utf16().collect::<Vec<_>>();
                        units.extend(content);
                        row.tool_use_result_projection = Some(
                            Source::root_string(String::from_utf16_lossy(&units), units)
                                .expect("tool error display derives from exact UTF-16"),
                        );
                    }
                }
                let order: &[&str] = if row.extra.contains_property("toolDenialKind") || failed_bash
                {
                    &["type", "content", "is_error", "tool_use_id"]
                } else {
                    &["tool_use_id", "type", "content"]
                };
                let mut ordered = block.pick_object_fields(order).expect("result object");
                ordered
                    .merge_object_projection(&block)
                    .expect("tool result");
                row.message
                    .replace_pointer_projection("/content/0", ordered)
                    .expect("tool result block");
            }
        }
    }
    if let Some(SessionToolResult { fields, .. }) = result {
        // A path rule can reject a Read before the dialog. Hook refusals
        // keep both their reasonCode and the non-execution kind.
        if fields.string_at("/permissionDecision/reasonType") == Some("rule")
            && fields.string_at("/permissionDecision/reasonCode").is_some()
        {
            row.extra.remove_field("toolDenialKind").expect("metadata");
        }
        row.extra
            .merge_object_projection(&fields)
            .expect("tool result metadata");
    }
}

impl ConversationOrchestrator {
    /// Called by the CLI host only. A name provided by the user takes
    /// precedence over the optional first-prompt title request.
    pub fn bind_interactive_session_name(&self, name: Option<String>) {
        let _ = self
            .prompt_runtime
            .cli_session_name
            .set(name.filter(|s| !s.trim().is_empty()));
    }

    /// Effort from the most recent physical request. This is display-only
    /// and cannot make an otherwise unavailable level selectable.
    pub fn cli_request_effort(&self) -> Option<&'static str> {
        self.model_runtime
            .prompt_cache_capture
            .session_settings()?
            .effort
    }

    /// User-provided name for the terminal title, including cold resume.
    pub async fn interactive_session_name(&self) -> Option<String> {
        if let Some(Some(name)) = self.prompt_runtime.cli_session_name.get() {
            return Some(name.clone());
        }
        let writer = self.transcript.jsonl_writer.as_ref()?;
        let id = self.session.lock().await.session_id.as_uuid().to_string();
        writer.cli_custom_title(&id).await
    }

    pub async fn interactive_window_title(&self) -> Option<String> {
        let writer = self.transcript.jsonl_writer.as_ref()?;
        let id = self.session.lock().await.session_id.as_uuid().to_string();
        writer.cli_window_title(&id).await
    }

    pub(super) fn first_typed_prompt(&self, row: &JsonlMessage) -> bool {
        self.config.interactive_session
            && self.prompt_runtime.cli_session_name.get().is_some()
            && row.extra.string_at("/promptSource") == Some("typed")
            && row.extra.number_at("/turnPosition/turnIndex") == Some(1.0)
            && self
                .prompt_runtime
                .sdk_position
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .interactive_rows
                == 0
    }

    /// Publish observed tool names at the tool boundary. A failed side write
    /// leaves the closing summary responsible for retrying it.
    pub(super) async fn publish_cli_tools(&self, row: &JsonlMessage) {
        if !(self.config.interactive_session || self.config.print)
            || row.is_sidechain
            || row.message.string_at("/content/0/type") != Some("tool_use")
        {
            return;
        }
        let Some(writer) = self.transcript.jsonl_writer.as_ref() else {
            return;
        };
        let mut observed = CliSummary::default();
        observed.observe(row, false);
        let (previous, tools) = {
            let state = self
                .prompt_runtime
                .sdk_position
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let mut tools = state.closing.tools.clone();
            for name in observed.tools {
                if !tools.contains(&name) {
                    tools.push(name);
                }
            }
            if tools == state.closing.tools {
                return;
            }
            (state.closing.tools.clone(), tools)
        };
        if let Err(err) = writer.append_cli_tools(&row.session_id, &tools).await {
            self.record_transcript_append_failure(&row.session_id, "tools-used", &err)
                .await;
            return;
        }
        let mut state = self
            .prompt_runtime
            .sdk_position
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if state.closing.tools == previous
            && state.closing.owner.as_deref() == Some(&row.session_id)
        {
            state.closing.tools = tools;
            state.closing.tools_changed = false;
        }
    }

    /// Store the pre-edit checkpoint before the interactive prompt. The
    /// streaming epilogue updates it if file tracking adds a backup.
    pub(super) async fn begin_interactive_checkpoint(&self, row: &JsonlMessage) {
        if !self.config.interactive_session
            || row.is_sidechain
            || row.extra.string_at("/promptSource") != Some("typed")
        {
            return;
        }
        let (Some(history), Some(writer), Ok(id)) = (
            &self.file_history,
            &self.transcript.jsonl_writer,
            uuid::Uuid::parse_str(&row.uuid),
        ) else {
            return;
        };
        {
            let mut position = self
                .prompt_runtime
                .sdk_position
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if position.checkpoint_prompt != Some(MessageId::from_uuid(id)) {
                return;
            }
            position.checkpoint_prompt = None;
        }
        let stamp = jiff::Timestamp::now();
        let snapshot = history.make_snapshot(id).await;
        let line = session::file_history::cli_snapshot_line_json(&snapshot, &format!("{stamp:.3}"));
        let written = match writer.append_file_history_snapshot(&line).await {
            Ok(()) => true,
            Err(error) => {
                self.record_transcript_append_failure(
                    &row.session_id,
                    "file_history_snapshot",
                    &error,
                )
                .await;
                false
            }
        };
        self.prompt_runtime
            .sdk_position
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .checkpoint = Some((snapshot, stamp, written));
    }

    pub(super) async fn start_interactive_title(&self, session_id: String, text: String) {
        let Some(writer) = self.transcript.jsonl_writer.clone() else {
            return;
        };
        if let Some(Some(name)) = self.prompt_runtime.cli_session_name.get() {
            if let Err(error) = writer
                .append_custom_title(&session_id, name.as_str().into())
                .await
            {
                self.record_transcript_append_failure(&session_id, "custom-title", &error)
                    .await;
            } else if let Err(error) = writer.append_cli_label(&session_id, name, false).await {
                self.record_transcript_append_failure(&session_id, "agent-name", &error)
                    .await;
            }
            return;
        }
        let Some(client) = self.api.session_title_client() else {
            return;
        };
        let (selected, profile) = {
            let session = self.session.lock().await;
            if session.session_id.as_uuid().to_string() != session_id {
                return;
            }
            (session.model.clone(), session.model_profile.clone())
        };
        let Some(context) = self
            .model_resolution_context_provider
            .as_ref()
            .and_then(|p| p.context_for_route(&selected, profile.as_deref()).ok())
        else {
            return;
        };
        let role = if context.catalog_aliases.contains_key("small-fast") {
            "small-fast"
        } else {
            "haiku"
        };
        let model = match agent::model_resolution::resolve_user_specified_model(role, &context) {
            Ok(model) => model,
            // Older host catalogs have no Haiku alias. Use a unique undated
            // family model only when the provider registered one. Ambiguous
            // or restricted routes do not silently select a different model.
            Err(agent::model_resolution::ModelResolutionError::MissingFamilyDefault { .. })
                if role == "haiku" =>
            {
                let mut candidates = context.registered_model_ids.iter().filter(|id| {
                    llm_runtime::model::classifier_model_policy::is_canonical_haiku(id)
                        && !id.rsplit('-').next().is_some_and(|part| part.len() == 8)
                });
                let Some(model) = candidates.next() else {
                    return;
                };
                if candidates.next().is_some() {
                    return;
                }
                model.clone()
            }
            Err(_) => return,
        };
        let profile = context.route.profile.clone();
        tracing::debug!(%model, "resolved CLI title model");
        // Resolve under the current provider. No new credentials, fallback
        // provider, or change to the primary request's model and effort.
        if !self
            .api
            .uses_headless_system_prompt(&model, profile.as_deref())
        {
            return;
        }
        let prompt = format!(
            "<tools-used-before-summary>unreadable-tools-used-before-summary</tools-used-before-summary>\n<session>\n{text}\n</session>\n\nWrite the title in the predominant language of the session — a stray word or code token in another language doesn't change it, and neither does the English of these instructions."
        );
        let request = sidequery::StrictStructuredQueryRequest {
            model_attempt: None,
            model,
            profile,
            system_prompt: Some(include_str!("session_title_348.txt").trim_end().to_owned()),
            messages: vec![lingxi_core::types::ConversationMessage::user(
                MessageId::new(),
                prompt,
            )],
            schema: serde_json::json!({
                "type":"object","properties":{"title":{"type":"string"}},
                "required":["title"],"additionalProperties":false
            }),
            max_tokens: None,
            temperature: None,
            query_source: sidequery::QuerySource::Custom("session_title".into()),
            skip_system_prompt_prefix: false,
        };
        let observer = self.model_safety_observer().await;
        let task = tokio::spawn(async move {
            let query = lingxi_core::host::model_safety::bind_model_safety(
                observer,
                client.query_json_schema(request),
            );
            let reply = match tokio::time::timeout(std::time::Duration::from_secs(15), query).await
            {
                Ok(Ok(reply)) => reply,
                Ok(Err(error)) => {
                    tracing::debug!(reason = ?std::mem::discriminant(&error), "interactive title unavailable");
                    return;
                }
                Err(_) => return,
            };
            if let Some(title) = reply.value["title"].as_str().map(str::trim).filter(|s| {
                !s.is_empty() && !s.contains(char::is_control) && s.encode_utf16().count() <= 200
            }) {
                if let Err(error) = writer.append_cli_label(&session_id, title, true).await {
                    tracing::warn!(%error, "could not persist CLI session title");
                }
            }
        });
        *self
            .prompt_runtime
            .cli_title_task
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) =
            Some(tokio_util::task::AbortOnDropHandle::new(task));
    }

    pub(crate) fn record_cli_requests(&self) -> llm_runtime::prompt_cache::SessionRecording {
        use llm_runtime::prompt_cache::SessionRecording;
        if !(self.config.bare
            && self.config.system_prompt_override.is_some()
            && self.transcript.jsonl_writer.is_some()
            && (self.config.print || self.config.interactive_session)
            && !self.side_chat)
        {
            return SessionRecording::Off;
        }
        if self
            .prompt_runtime
            .sdk_position
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .compact_checkpoint
        {
            SessionRecording::CompactCheckpoint
        } else {
            SessionRecording::Digests
        }
    }

    pub(crate) async fn persist_cli_request(&self, id: uuid::Uuid, buffered_read: ReadArrival) {
        let Some(wire) = self
            .model_runtime
            .prompt_cache_capture
            .take_session_record()
        else {
            return;
        };
        let Some(writer) = &self.transcript.jsonl_writer else {
            return;
        };
        let owner = self.session.lock().await.session_id.as_uuid().to_string();
        let timestamp = format!("{:.3}", jiff::Timestamp::now());
        let shape = Source::plain(serde_json::json!({
            "type":"api-request-shape","sessionId":owner,"shapeHash":wire.shape_hash,
            "timestamp":timestamp,"version":CLAUDE_CODE_REFERENCE_VERSION,"shape":wire.shape
        }));
        let mut entry = serde_json::json!({
            "type":"api-request","sessionId":owner,"id":id.to_string(),"timestamp":timestamp,
            "version":CLAUDE_CODE_REFERENCE_VERSION,
            "querySource": if self.config.print { "sdk" } else { "repl_main_thread" },
            "shapeHash":wire.shape_hash,"params":wire.params,
            "thread":{"type":"none"},"echoWireToolInputs":false
        });
        let mut keep = 0;
        let mut overlap = ReadArrival::Pending;
        {
            let state = self
                .prompt_runtime
                .sdk_position
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some((session, base, hashes)) = &state.request_base {
                if *session == owner {
                    keep = hashes
                        .iter()
                        .zip(&wire.messages)
                        .take_while(|(a, b)| a == b)
                        .count();
                    if keep == hashes.len() && keep > 0 && wire.messages.len() == keep + 2 {
                        if let Some((_, timing)) = state.buffered_read.filter(|(id, _)| id == base)
                        {
                            overlap = timing;
                        }
                    }
                    if keep > 0 {
                        entry["base"] = base.to_string().into();
                    }
                }
            }
        }
        entry["keep"] = keep.into();
        entry["tail"] = serde_json::json!(wire.messages[keep..]);
        entry["cacheControl"] = wire.cache_control.into();
        entry["requestDigest"] = wire.request_digest.into();
        let blobs = wire
            .checkpoint
            .into_iter()
            .map(|(hash, message)| {
                Source::plain(serde_json::json!({
                    "type":"api-request-blob","sessionId":owner,"hash":hash,"message":message
                }))
            })
            .collect::<Vec<_>>();
        let record = Source::plain(entry);
        let write = async {
            if overlap != ReadArrival::Pending
                && blobs.is_empty()
                && writer
                    .try_publish_buffered_read(
                        &owner,
                        &record,
                        overlap == ReadArrival::ResponseComplete,
                    )
                    .await?
            {
                return Ok(());
            }
            writer
                .append_cli_request(&owner, &shape, &blobs, &record)
                .await
        }
        .await;
        if let Err(error) = write {
            self.record_transcript_append_failure(&owner, "api-request", &error)
                .await;
            return;
        }
        let mut position = self
            .prompt_runtime
            .sdk_position
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        position.compact_checkpoint = false;
        position.buffered_read =
            (buffered_read != ReadArrival::Pending).then_some((id, buffered_read));
        position.request_base = Some((owner, id, wire.messages));
    }

    pub(crate) fn restore_sdk_position(&self, messages: &[JsonlMessage]) {
        if self.config.print || self.config.interactive_session {
            *self
                .prompt_runtime
                .sdk_position
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) =
                SdkPosition::restore(messages);
        }
    }

    pub(super) fn first_fork_prompt(&self, row: &JsonlMessage) -> bool {
        if !self.config.interactive_session || row.extra.string_at("/promptSource") != Some("typed")
        {
            return false;
        }
        let state = self
            .prompt_runtime
            .sdk_position
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.closing.inherited && state.closing.owner.is_none()
    }

    /// Called after producers have stopped and before the writer is drained.
    /// Merely opening the picker or resuming without a turn writes nothing.
    pub async fn finish_cli_transcript(&self) -> Result<(), String> {
        if !(self.config.print || self.config.interactive_session) || self.side_chat {
            return Ok(());
        }
        let Some(writer) = &self.transcript.jsonl_writer else {
            return Ok(());
        };
        let closing = {
            let mut state = self
                .prompt_runtime
                .sdk_position
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if state.request_base.is_none() || state.closing.owner.is_none() {
                return Ok(());
            }
            std::mem::take(&mut state.closing)
        };
        let Some(owner) = closing.owner else {
            return Ok(());
        };
        let Some(leaf) = self.transcript.last_jsonl_uuid.lock().await.clone() else {
            return Ok(());
        };
        if self.session.lock().await.session_id.as_uuid().to_string() != owner {
            return Ok(());
        }
        let tools = if closing.tools_changed {
            closing.tools.as_slice()
        } else {
            &[]
        };
        if self.config.interactive_session && self.config.bare {
            writer
                .order_initial_cli_header(&owner, closing.inherited)
                .await
                .map_err(|e| e.to_string())?;
        }
        writer
            .append_cli_summary(&owner, &leaf, closing.prompt.as_deref(), tools)
            .await
            .map_err(|e| e.to_string())
    }

    pub(crate) async fn uses_native_session_rows(&self) -> bool {
        if !(self.config.print || self.config.interactive_session) || self.side_chat {
            return false;
        }
        let session = self.session.lock().await;
        self.api
            .uses_headless_system_prompt(&session.model, session.model_profile.as_deref())
    }

    pub(crate) fn note_cli_plan_path(&self) {
        if self.config.bare
            && (self.config.print || self.config.interactive_session)
            && !self.side_chat
        {
            self.prompt_runtime
                .sdk_position
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .plan_path_used = true;
        }
    }

    pub(crate) fn stamp_session_identity(&self, row: &mut JsonlMessage) {
        // The host reserves a plan identity for permissions at session creation.
        // Bare CLI rows expose that identity only once the plan path is used.
        if self.config.bare {
            let used = {
                let mut position = self
                    .prompt_runtime
                    .sdk_position
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                position.plan_path_used |= row.extra.string_at("/subtype")
                    == Some("compact_boundary")
                    || row
                        .extra
                        .at_pointer("/planActive")
                        .and_then(|value| value.as_bool())
                        == Some(true);
                position.plan_path_used
            };
            row.slug = if used {
                self.config
                    .plan_files
                    .as_ref()
                    .and_then(|files| files.identity())
                    .map(|identity| identity.slug)
            } else {
                None
            };
        }
        row.version = CLAUDE_CODE_REFERENCE_VERSION.into();
        if self.config.interactive_session
            && (matches!(row.message_type.as_str(), "assistant" | "attachment")
                || row.extra.contains_property("sourceToolAssistantUUID"))
        {
            let owner = row.session_id.clone();
            set(row, "session_id", owner.into());
        }
        match row.entrypoint.as_deref() {
            None | Some("cli" | "") if self.config.print => row.entrypoint = Some("sdk-cli".into()),
            Some("local_agent") => row.entrypoint = Some("local-agent".into()),
            _ => {}
        }
        if row.git_branch.is_none() {
            row.git_branch = Some("HEAD".into());
        }
    }

    /// Only a successfully completed interactive input produces a duration.
    /// The count is the durable chain length before this new system row.
    pub(crate) async fn persist_interactive_duration(&self, elapsed_ms: u64) {
        let Some(writer) = &self.transcript.jsonl_writer else {
            return;
        };
        let count = {
            let mut position = self
                .prompt_runtime
                .sdk_position
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if !std::mem::take(&mut position.typed_turn) {
                return;
            }
            position.interactive_rows
        };
        let session = self.session.lock().await.session_id.as_uuid().to_string();
        let mut row = JsonlMessage::from_projection(&Source::plain(serde_json::json!({
            "parentUuid":null, "isSidechain":false, "type":"system", "subtype":"turn_duration",
            "durationMs":elapsed_ms, "messageCount":count,
            "timestamp":format!("{:.3}",jiff::Timestamp::now()),
            "uuid":uuid::Uuid::new_v4().to_string(), "isMeta":false, "userType":"external",
            "entrypoint":super::entrypoint_value(), "cwd":self.current_cwd().to_string_lossy(),
            "sessionId":session, "version":CLAUDE_CODE_REFERENCE_VERSION,
            "gitBranch":self.resolve_git_branch().await.unwrap_or_else(||"HEAD".into())
        })))
        .expect("typed duration envelope");
        row.extra
            .remove_field("lingxi_jsonl_source_key_order")
            .expect("duration fields");
        if let Err(error) = self.append_transcript_row(writer, row).await {
            self.record_transcript_append_failure(&session, "turn_duration", &error)
                .await;
        }
    }

    // Bare mode still writes the two native context receipts on disk.
    // Keep them out of the model on both the live path and a cold resume.
    pub(super) async fn persist_bare_sdk_context(&self) {
        let date = crate::prompt::env_meta::current_date_string();
        let first = {
            let mut position = self
                .prompt_runtime
                .sdk_position
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if position.context_date.as_ref() == Some(&date) {
                return;
            }
            position.context_date.replace(date.clone()).is_none()
        };
        if first {
            self.persist_attachment_to_jsonl(
                Source::plain(serde_json::json!({"type":"session_context","context":{}})),
                Source::plain(serde_json::json!({"isModelContextExcluded":true})),
                "session_context",
            )
            .await;
        }
        self.persist_attachment_to_jsonl(
            Source::plain(serde_json::json!({"type":"date","date":date})),
            Source::plain(serde_json::json!({
                "rendered":[{"content":format!("<system-reminder>\nToday's date is {date}.\n</system-reminder>")}],
                "renderedRole":"system", "isModelContextExcluded":true
            })),
            "date",
        ).await;
    }

    /// Manual compact has two durable leaves for the same human prompt. The
    /// command and summary are local context, never a replacement prompt.
    pub(crate) async fn checkpoint_cli_prompt(&self, leaf: &str) {
        if !self.config.print || self.side_chat || !self.config.bare {
            return;
        }
        let Some(writer) = &self.transcript.jsonl_writer else {
            return;
        };
        let (Some(owner), Some(prompt)) = ({
            let position = self
                .prompt_runtime
                .sdk_position
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            (
                position.closing.owner.clone(),
                position.closing.prompt.clone(),
            )
        }) else {
            return;
        };
        if self.session.lock().await.session_id.as_uuid().to_string() != owner
            || self.transcript.last_jsonl_uuid.lock().await.as_deref() != Some(leaf)
        {
            return;
        }
        if let Err(error) = writer
            .append_cli_summary(&owner, leaf, Some(&prompt), &[])
            .await
        {
            self.record_transcript_append_failure(&owner, "last-prompt", &error)
                .await;
        }
    }

    pub(crate) async fn persist_sdk_compact_command(
        &self,
        command: &crate::native_user_message_source::CompactCommand,
    ) {
        use lingxi_core::types::ConversationMessage;
        let caveat = format!(
            "<local-command-caveat>The command below was run directly in {}, not sent to you as a request, and its output goes straight to the user. It's recorded here as context for later messages.</local-command-caveat>",
            branding::PRODUCT_NAME
        );
        let prompt_id = self.prompt_runtime.current_prompt_id.lock().await.clone();
        let sid = self.session.lock().await.session_id.as_uuid().to_string();
        let mut rows = Vec::with_capacity(3);
        let mut history = Vec::with_capacity(3);
        for (id, text, time, meta) in [
            (
                uuid::Uuid::new_v4(),
                caveat.as_str(),
                &command.timestamp,
                true,
            ),
            (
                command.id,
                command.markup.as_str(),
                &command.timestamp,
                false,
            ),
            (
                command.output_id,
                command.output.as_str(),
                &command.output_timestamp,
                false,
            ),
        ] {
            let message = if meta {
                ConversationMessage::user_meta(MessageId::from_uuid(id), text.to_owned())
            } else {
                ConversationMessage::user(MessageId::from_uuid(id), text.to_owned())
            };
            let stored = self
                .mod_session_append_row(&message, None, false, None)
                .await;
            let mut row = self.to_jsonl_message_with_inner_id(
                &stored,
                &sid,
                None,
                self.resolve_git_branch().await,
                Some(super::entrypoint_value()),
                prompt_id.clone(),
                None,
                None,
                None,
                None,
                None,
            );
            self.stamp_session_identity(&mut row);
            if stored == message {
                row.message
                    .set_field("content", text.into())
                    .expect("command message");
            }
            row.timestamp.clone_from(time);
            set(
                &mut row,
                "rowSource",
                if meta { "harness" } else { "local" }.into(),
            );
            if id == command.id {
                set(&mut row, "turnAttributionKey", id.to_string().into());
            }
            rows.push(row);
            history.push(stored);
        }
        if let Some(writer) = &self.transcript.jsonl_writer {
            for result in self
                .append_prepared_transcript_rows(writer, &mut rows)
                .await
            {
                if let Err(error) = result {
                    self.record_transcript_append_failure(&sid, "compact_command", &error)
                        .await;
                }
            }
        }
        if let Some(output) = rows.last() {
            self.checkpoint_cli_prompt(&output.uuid).await;
        }
        let mut session = self.session.lock().await;
        for (message, row) in history.into_iter().zip(rows) {
            if row.message.string_at("/content").is_some() {
                session
                    .native_request_history
                    .scalar_user_content_ids
                    .insert(message.id());
            }
            session.history.push(message);
        }
    }

    pub(crate) async fn record_session_permission(
        &self,
        id: &lingxi_core::types::ToolUseId,
        frame: &crate::turn_loop::ToolResultFramePublication,
    ) {
        let Some(fact) = &frame.permission_decision else {
            return;
        };
        if self.transcript.jsonl_writer.is_none() || !self.uses_native_session_rows().await {
            return;
        }
        let failed_bash = self.output.wants_native_stream_frames()
            && frame.tool == "Bash"
            && fact.string_at("/decision") == Some("accept")
            && tool_api::tool_result_media::failed_exit_code(&frame.result).is_some()
            && tool_api::tool_result_media::shell_result_is_error(&frame.result);
        let fields = Self::session_permission_fields(frame, fact);
        self.transcript.session_permissions.lock().await.insert(
            id.to_string(),
            SessionToolResult {
                fields,
                failed_bash,
            },
        );
    }

    fn session_permission_fields(
        frame: &crate::turn_loop::ToolResultFramePublication,
        fact: &Source,
    ) -> Source {
        let mut decision = fact
            .pick_object_fields(&["decision", "source"])
            .expect("permission fact");
        if let Some(reason) = fact.string_at("/reason_type") {
            decision
                .set_field("reasonType", reason.into())
                .expect("permission fact");
            if reason == "hook" && fact.string_at("/source") == Some("hook") {
                use hooks::HookEventType::{PermissionRequest, PreToolUse};
                match (&frame.permission_hook_event, fact.string_at("/decision")) {
                    (Some(PermissionRequest), Some("accept")) => {
                        if let Some(source) = &frame.permission_rule_source {
                            decision
                                .set_field("ruleSource", source.as_str().into())
                                .expect("permission fact");
                            decision
                                .set_field("reasonCode", format!("rule:{source}").into())
                                .expect("permission fact");
                        }
                    }
                    (Some(PermissionRequest), Some("reject")) => {
                        decision
                            .set_field("reasonCode", "hook:PermissionRequest".into())
                            .expect("permission fact");
                    }
                    (Some(PreToolUse), Some("reject")) => {
                        decision
                            .set_field("reasonCode", "hook:PreToolUse".into())
                            .expect("permission fact");
                        if let Ok(framing) = fact.subprojection("/hook_framing") {
                            decision
                                .set_field("hookFraming", framing)
                                .expect("permission fact");
                        }
                    }
                    _ => {}
                }
            } else if reason == "rule" {
                if let Some(source) = &frame.permission_rule_source {
                    decision
                        .set_field("ruleSource", source.as_str().into())
                        .expect("permission fact");
                    if frame.tool == "Read" && fact.string_at("/decision") == Some("reject") {
                        decision
                            .set_field("reasonCode", format!("rule:{source}").into())
                            .expect("permission fact");
                    }
                }
            }
        }
        let host_approval = fact.string_at("/source") == Some("user_temporary");
        if host_approval || fact.string_at("/source") == Some("user_reject") {
            if let Some(source) = &frame.permission_rule_source {
                decision
                    .set_field("ruleSource", source.as_str().into())
                    .expect("rule source");
                if host_approval {
                    decision
                        .set_field("grantScope", "once".into())
                        .expect("grant scope");
                }
                decision
                    .set_field("reasonCode", format!("rule:{source}").into())
                    .expect("rule reason");
            }
        }
        let mut fields = Source::plain(serde_json::json!({}));
        // TaskUpdate's missing ID is a structured result with an error
        // field. A dispatch failure has only an error, no task identity.
        let direct = match frame.tool.as_str() {
            "Bash" => {
                (host_approval
                    || matches!(
                        &frame.permission_hook_event,
                        Some(hooks::HookEventType::PermissionRequest)
                    ))
                    && frame.result.contains_property("stdout")
                    && !tool_api::tool_result_media::shell_result_is_error(&frame.result)
            }
            "Read" => !frame.result.contains_property("error"),
            "TaskCreate" | "TaskGet" => frame.result.contains_property("task"),
            "TaskList" => frame.result.contains_property("tasks"),
            "TaskUpdate" => frame.result.contains_property("taskId"),
            "Agent" => matches!(
                frame.result.string_at("/status"),
                Some("completed" | "async_launched")
            ),
            _ => false,
        };
        if direct && frame.denial_kind.is_none() && fact.string_at("/decision") == Some("accept") {
            if frame.tool == "Agent" {
                if let Some(parts) = agent_report_parts(&frame.result, &frame.model_text) {
                    fields
                        .set_field("toolResultParts", parts)
                        .expect("agent spans");
                }
            }
            fields
                .set_field(
                    "toolResultScreened",
                    Source::plain(serde_json::json!(false)),
                )
                .expect("tool result metadata");
        }
        fields
            .set_field("permissionDecision", decision)
            .expect("tool result metadata");
        fields
    }

    pub(super) fn stamp_sdk_user(
        &self,
        row: &mut JsonlMessage,
        admitted_at: i64,
        result: Option<SessionToolResult>,
    ) {
        self.stamp_session_identity(row);
        let summary = row
            .extra
            .get_property("isCompactSummary")
            .and_then(|value| value.as_bool())
            == Some(true);
        if summary || row.extra.contains_property("sourceToolAssistantUUID") {
            row.extra
                .remove_field("permissionMode")
                .expect("transcript metadata is an object");
        }
        stamp_tool_result(row, result);
        if self.config.interactive_session
            && !summary
            && !row.extra.contains_property("sourceToolAssistantUUID")
            && !row.extra.contains_property("isMeta")
            && row
                .origin_projection
                .as_ref()
                .and_then(|origin| origin.string_at("/kind"))
                == Some("human")
            && row
                .extra
                .string_at("/promptSource")
                .is_none_or(|source| source == "typed")
        {
            let mut position = self
                .prompt_runtime
                .sdk_position
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            position.admit(&row.uuid);
            position.typed_turn = true;
            let turn = position.turn;
            let legacy = position.legacy_position;
            drop(position);
            set(row, "promptSource", "typed".into());
            row.turn_origin_projection
                .get_or_insert_with(|| Source::from("human"));
            if let Some(id) = row.prompt_id.clone() {
                set(row, "turnPromptId", id.into());
            }
            if !legacy {
                set(
                    row,
                    "turnPosition",
                    Source::plain(serde_json::json!({"promptIndex":turn,"turnIndex":turn})),
                );
            }
            return;
        }
        let sdk = row.extra.string_at("/promptSource") == Some("sdk")
            && row
                .extra
                .get_property("isMeta")
                .and_then(|value| value.as_bool())
                != Some(true)
            && !row.extra.contains_property("sourceToolAssistantUUID");
        let task = !summary && crate::resume::is_session_task_turn(row);
        if !sdk && !summary && !task {
            return;
        }
        let mut position = self
            .prompt_runtime
            .sdk_position
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if sdk || task {
            position.admit(&row.uuid);
        }
        let turn = position.turn;
        drop(position);
        let time = crate::native_user_message_source::sdk_sent_at().unwrap_or(admitted_at);
        set(row, "sentAtMs", Source::plain(serde_json::json!(time)));
        set(
            row,
            "rowSource",
            Source::from(if task { "recorded" } else { "local" }),
        );
        if task {
            set(
                row,
                "queueSkipAttachments",
                Source::plain(serde_json::json!(true)),
            );
            if let Some(id) = row.prompt_id.clone() {
                set(row, "turnPromptId", id.into());
            }
        }
        set(
            row,
            "turnPosition",
            Source::plain(serde_json::json!({"promptIndex":0,"turnIndex":turn})),
        );
        if sdk {
            row.turn_origin_projection
                .get_or_insert_with(|| Source::from("sdk"));
            if let Some(id) = row.prompt_id.clone() {
                set(row, "turnPromptId", id.into());
            }
            if crate::native_user_message_source::sdk_attribution_id()
                .is_some_and(|id| id.as_uuid().to_string() == row.uuid)
            {
                let attribution = row.uuid.clone();
                set(row, "turnAttributionKey", attribution.into());
            }
        }
    }
}

// Build the standard usage fields in native order, then retain every provider
// extension, including the host's context-accounting checkpoint. Merge on the
// flat projection so unknown UTF-16 keys and nested source values remain exact.
fn native_usage(usage: &Source) -> Source {
    let mut ordered = Source::plain(serde_json::json!({
        "input_tokens": 0, "cache_creation_input_tokens": 0, "cache_read_input_tokens": 0,
        "output_tokens": 0, "output_tokens_details": {"thinking_tokens": 0},
        "server_tool_use": {"web_search_requests": 0, "web_fetch_requests": 0},
        "service_tier": "standard",
        "cache_creation": {"ephemeral_1h_input_tokens": 0, "ephemeral_5m_input_tokens": 0},
        "inference_geo": "", "iterations": [], "speed": "standard", "fallback_credit": null
    }));
    let mut provider = usage.clone();
    for key in ["output_tokens_details", "server_tool_use", "cache_creation"] {
        let Ok(actual) = usage.subprojection(&format!("/{key}")) else {
            continue;
        };
        if actual.object_entries().is_none() {
            continue;
        }
        let mut nested = ordered
            .subprojection(&format!("/{key}"))
            .expect("usage defaults");
        nested
            .merge_object_projection(&actual)
            .expect("provider usage object");
        ordered.set_field(key, nested).expect("usage object");
        provider.remove_field(key).expect("usage object");
    }
    ordered
        .merge_object_projection(&provider)
        .expect("provider usage object");
    ordered
}

impl ConversationOrchestrator {
    pub(super) fn stamp_sdk_assistant(
        &self,
        row: &mut JsonlMessage,
        block: crate::streaming_loop::SessionBlock,
    ) {
        self.stamp_session_identity(row);
        if let Some(ms) = block.tool_input_ms {
            set(
                row,
                "toolInputStreamMs",
                Source::plain(serde_json::json!(ms)),
            );
        }
        if let Some(id) = block.settings.server_classifier {
            set(row, "serverClassifierRequest", id.to_string().into());
        }
        set(
            row,
            "apiBlockIndex",
            Source::plain(serde_json::json!(block.index)),
        );
        set(row, "requestRef", block.request.to_string().into());
        if let Some(cache) = block.settings.cache {
            set(row, "promptCacheRequested", cache.into());
        }
        if let Some(effort) = block.settings.effort {
            set(row, "effort", effort.into());
        }
        if !row.extra.contains_property("perTurnEffort") {
            set(row, "perTurnEffort", Source::plain(serde_json::Value::Null));
        }
        set(row, "madeBy", "model".into());
        let mut message = row
            .message
            .pick_object_fields(&[
                "id",
                "type",
                "role",
                "model",
                "content",
                "stop_reason",
                "stop_sequence",
                "usage",
            ])
            .expect("assistant message");
        message
            .merge_object_projection(&row.message)
            .expect("assistant message");
        if let Ok(usage) = message.subprojection("/usage") {
            if usage.object_entries().is_some() {
                message
                    .set_field("usage", native_usage(&usage))
                    .expect("assistant message");
            }
        }
        if !message.contains_property("stop_details") {
            message
                .set_field("stop_details", Source::plain(serde_json::Value::Null))
                .expect("assistant message");
        }
        row.message = message;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sdk_tool_result_row() -> JsonlMessage {
        session::jsonl::route_lines(concat!(
            r#"{"type":"user","uuid":"a","sessionId":"s","sourceToolAssistantUUID":"b","message":{"content":[{"tool_use_id":"t","type":"tool_result","content":"Exit code 1\nΩ \ud800","is_error":true}]}}"#,
            "\n",
        )).messages_in_order.remove(0)
    }

    #[test]
    fn native_358_session_hook_decision_keeps_its_source_and_denial_kind() {
        let mut frame = crate::turn_loop::ToolResultFramePublication {
            tool: "Bash".into(),
            model_text: "ok".into(),
            result: Source::parse(r#"{"stdout":"ok","interrupted":false}"#).unwrap(),
            denial_kind: None,
            permission_decision: None,
            permission_rule_source: Some("flagSettings".into()),
            permission_hook_event: Some(hooks::HookEventType::PermissionRequest),
        };
        let allow =
            Source::parse(r#"{"decision":"accept","source":"hook","reason_type":"hook"}"#).unwrap();
        assert_eq!(
            ConversationOrchestrator::session_permission_fields(&frame, &allow)
                .to_json_string()
                .unwrap(),
            r#"{"toolResultScreened":false,"permissionDecision":{"decision":"accept","source":"hook","reasonType":"hook","ruleSource":"flagSettings","reasonCode":"rule:flagSettings"}}"#
        );
        frame.denial_kind = Some("permission-rule".into());
        frame.permission_rule_source = None;
        let mut reject =
            Source::parse(r#"{"decision":"reject","source":"hook","reason_type":"hook"}"#).unwrap();
        for (event, code) in [
            (
                hooks::HookEventType::PermissionRequest,
                "hook:PermissionRequest",
            ),
            (hooks::HookEventType::PreToolUse, "hook:PreToolUse"),
        ] {
            if event == hooks::HookEventType::PreToolUse {
                reject
                    .set_field(
                        "hook_framing",
                        Source::parse(r#"{"lead":"PreToolUse:Bash hook error: "}"#).unwrap(),
                    )
                    .unwrap();
            }
            frame.permission_hook_event = Some(event);
            let fields = ConversationOrchestrator::session_permission_fields(&frame, &reject);
            let mut row = sdk_tool_result_row();
            set(&mut row, "toolDenialKind", "permission-rule".into());
            stamp_tool_result(
                &mut row,
                Some(SessionToolResult {
                    fields,
                    failed_bash: false,
                }),
            );
            assert_eq!(
                row.extra.string_at("/toolDenialKind"),
                Some("permission-rule")
            );
            assert_eq!(
                row.extra.string_at("/permissionDecision/reasonCode"),
                Some(code)
            );
            assert_eq!(
                row.extra.string_at("/permissionDecision/hookFraming/lead"),
                reject.string_at("/hook_framing/lead")
            );
        }
    }

    #[test]
    fn native_358_bash_failure_is_a_scalar_only_on_the_persisted_row() {
        let raw = Source::parse(
            r#"{"stdout":"","returnCodeInterpretation":"Command failed with exit code 1"}"#,
        )
        .unwrap();
        let mut row = sdk_tool_result_row();
        row.tool_use_result_projection = Some(raw.clone());
        stamp_tool_result(&mut row, None);
        assert_eq!(row.tool_use_result_projection.as_ref(), Some(&raw));
        stamp_tool_result(
            &mut row,
            Some(SessionToolResult {
                fields: Source::plain(serde_json::json!({})),
                failed_bash: true,
            }),
        );
        assert_eq!(
            row.tool_use_result_projection
                .unwrap()
                .to_json_string()
                .unwrap(),
            r#""Error: Exit code 1\nΩ \ud800""#
        );
        assert_eq!(
            row.message
                .subprojection("/content/0")
                .unwrap()
                .to_json_string()
                .unwrap(),
            r#"{"type":"tool_result","content":"Exit code 1\nΩ \ud800","is_error":true,"tool_use_id":"t"}"#
        );
        assert!(!row.extra.contains_property("toolDenialKind"));
        assert_eq!(raw.string_at("/stdout"), Some(""));
    }

    #[test]
    fn bare_plan_identity_follows_the_selected_chain() {
        let rows = session::jsonl::route_lines(concat!(
            r#"{"type":"user","uuid":"a","sessionId":"s","promptSource":"typed"}"#,
            "\n",
            r#"{"type":"assistant","uuid":"b","sessionId":"s","isSidechain":true,"slug":"another-plan"}"#,
            "\n",
            r#"{"type":"user","uuid":"c","sessionId":"s","slug":"recorded-plan"}"#,
            "\n"
        ));
        assert!(!SdkPosition::restore(&rows.messages_in_order[..2]).plan_path_used);
        assert!(SdkPosition::restore(&rows.messages_in_order).plan_path_used);
    }

    #[test]
    fn cli_exit_summary_ignores_tool_output_and_uses_committed_names_once() {
        let rows = session::jsonl::route_lines(concat!(
            r#"{"type":"user","uuid":"a","sessionId":"s","promptSource":"typed","message":{"content":"  one\ntwo  "}}"#,
            "\n",
            r#"{"type":"assistant","uuid":"b","sessionId":"s","message":{"content":[{"type":"tool_use","name":"Read"}]}}"#,
            "\n",
            r#"{"type":"user","uuid":"c","sessionId":"s","sourceToolAssistantUUID":"b","message":{"content":"private"}}"#,
            "\n"
        ));
        let mut state = SdkPosition::restore(&rows.messages_in_order);
        assert_eq!(state.closing.prompt.as_deref(), Some("one two"));
        assert!(state.closing.owner.is_none());
        assert!(!state.closing.tools_changed);
        state.appended(&rows.messages_in_order[1]);
        assert_eq!(state.closing.owner.as_deref(), Some("s"));
        assert_eq!(state.closing.tools, ["Read"]);
        assert!(!state.closing.tools_changed);
    }

    #[test]
    fn sdk_boundary_expands_durable_blocks_in_order_and_forgets_tombstones() {
        let id = MessageId::new();
        let mut position = SdkPosition::default();
        for row in ["first", "discarded", "last"] {
            position.record_block(id, row.into());
        }
        position.forget_blocks(&HashMap::from([("discarded".into(), None)]));
        let mut metadata: compaction::CompactBoundaryMetadata = serde_json::from_value(serde_json::json!({
            "preservedSegment": {"headUuid":"old","tailUuid":"old","anchorUuid":"summary"},
            "preservedMessages":{"anchorUuid":"summary","uuids":[id.as_uuid().to_string(),"after"]}
        })).unwrap();
        position.link_preserved_rows(&mut metadata);
        let segment = metadata.preserved_segment.unwrap();
        assert_eq!(segment.head_uuid.as_deref(), Some("first"));
        assert_eq!(segment.tail_uuid.as_deref(), Some("after"));
        assert_eq!(segment.anchor_uuid.as_deref(), Some("summary"));
        let rows = metadata.preserved_messages.unwrap();
        assert_eq!(rows.uuids, ["first", "last", "after"]);
        assert_eq!(rows.all_uuids, rows.uuids);
        position.retain_messages(&HashSet::new());
        assert!(position.assistant_rows.is_empty());
    }

    #[test]
    fn native_358_agent_report_parts_count_utf16_and_require_matching_content() {
        let row = Source::parse(include_str!(
            "../../../../scripts/tests/fixtures/foreground_358.jsonl"
        ))
        .unwrap();
        let result = row.subprojection("/toolUseResult").unwrap();
        let text = row
            .subprojection("/message/content/0/content/0/text")
            .unwrap();
        let parts = agent_report_parts(&result, &text).unwrap();
        assert_eq!(
            parts.to_json_string().unwrap(),
            row.subprojection("/toolResultParts")
                .unwrap()
                .to_json_string()
                .unwrap()
        );
        assert!(agent_report_parts(&result, &Source::from("changed by hook")).is_none());
    }

    #[test]
    fn native_358_cold_resume_counts_standalone_completion_once() {
        let rows = session::jsonl::route_lines(include_str!(
            "../../../../scripts/tests/fixtures/lifecycle_358.jsonl"
        ));
        let chain = &rows.messages_in_order;
        let resume = chain
            .iter()
            .position(|r| r.message.string_at("/content") == Some("RESUME_PROBE"))
            .unwrap();
        let mut cursor = SdkPosition::restore(&chain[..resume]);
        assert_eq!(cursor.turn, 2);
        cursor.admit(&chain[resume].uuid);
        assert_eq!(cursor.turn, 3);
        assert_eq!(SdkPosition::restore(chain).turn, 3);
    }

    #[test]
    fn selected_sdk_chain_carries_turn_across_compaction_without_counting_tools() {
        let rows = session::jsonl::route_lines(concat!(
            r#"{"type":"user","uuid":"a","sessionId":"s","promptSource":"sdk"}"#,
            "\n",
            r#"{"type":"user","uuid":"b","sessionId":"s","isCompactSummary":true,"turnPosition":{"promptIndex":0,"turnIndex":7}}"#,
            "\n",
            r#"{"type":"user","uuid":"c","sessionId":"s","sourceToolAssistantUUID":"tool"}"#,
            "\n",
            r#"{"type":"user","uuid":"d","sessionId":"s","isSidechain":true,"turnPosition":{"turnIndex":99},"promptSource":"sdk"}"#
        ));
        let mut cursor = SdkPosition::restore(&rows.messages_in_order);
        assert_eq!(cursor.turn, 7);
        cursor.admit("next");
        cursor.admit("next");
        assert_eq!(cursor.turn, 8);
        assert_eq!(SdkPosition::restore(&rows.messages_in_order[..1]).turn, 1);
    }

    #[test]
    fn native_usage_retains_provider_counts_unknown_units_and_context_checkpoint() {
        let provider = Source::parse(r#"{"output_tokens":29,"cache_creation":{"ephemeral_5m_input_tokens":12},"server_tool_use":{"web_search_requests":2},"extra":"\ud800","lingxi_context_usage_prefix":{"schema":2}}"#).unwrap();
        let projected = native_usage(&provider);
        assert_eq!(projected.number_at("/output_tokens"), Some(29.0));
        assert_eq!(
            projected.number_at("/cache_creation/ephemeral_5m_input_tokens"),
            Some(12.0)
        );
        assert_eq!(
            projected.number_at("/cache_creation/ephemeral_1h_input_tokens"),
            Some(0.0)
        );
        assert_eq!(
            projected.number_at("/server_tool_use/web_search_requests"),
            Some(2.0)
        );
        assert_eq!(
            projected.number_at("/lingxi_context_usage_prefix/schema"),
            Some(2.0)
        );
        assert_eq!(projected.string_units("/extra"), Some(vec![0xd800]));
    }
}
