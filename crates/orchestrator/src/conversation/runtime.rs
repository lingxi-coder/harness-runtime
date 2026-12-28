//! Cohesive session-memory runtime state and bounded persistence helpers.

#[cfg(test)]
mod synthetic_api_error_identity_tests {
    use super::*;

    #[tokio::test]
    async fn synthetic_identity_is_atomic_and_cleared_on_session_reset() {
        let store = Arc::new(TranscriptStore::new());
        let outer = MessageId::new();
        let identities = std::thread::scope(|scope| {
            let threads = (0..8)
                .map(|_| {
                    let store = store.clone();
                    scope.spawn(move || store.synthetic_api_error_identity(outer))
                })
                .collect::<Vec<_>>();
            threads
                .into_iter()
                .map(|thread| thread.join().unwrap())
                .collect::<Vec<_>>()
        });
        assert!(identities.iter().all(|identity| identity == &identities[0]));
        assert_ne!(identities[0].0, outer.as_uuid());
        store.reset_session_scoped().await;
        assert_ne!(store.synthetic_api_error_identity(outer).0, identities[0].0);
    }
}

use super::*;

/// Admission lease for queued lifecycle jobs. A transition closes admission
/// until its new session starts; retained jobs keep their retired token.
pub(crate) struct ModSessionJobLifetime {
    state: std::sync::Mutex<(CancellationToken, bool)>,
}

impl ModSessionJobLifetime {
    fn new() -> Self {
        Self {
            state: std::sync::Mutex::new((CancellationToken::new(), true)),
        }
    }

    pub(crate) fn capture(&self) -> Option<CancellationToken> {
        let state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.1.then(|| state.0.clone())
    }

    pub(crate) fn retire(&self) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.0.cancel();
        state.1 = false;
    }

    pub(crate) fn activate(&self) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if !state.1 {
            *state = (CancellationToken::new(), true);
        }
    }
}

/// Session owner for tool-hook publication generations. A normal per-turn
/// executor may finish while an admitted async hook is still running, so its
/// generation must remain current until the session changes. Session switches
/// cancel the old parent token and drain durable commits before publishing the
/// new owner.
pub(crate) struct SessionToolHookGeneration {
    state: std::sync::Mutex<SessionToolHookGenerationState>,
}

struct SessionToolHookGenerationState {
    root: lingxi_core::host::CancellationToken,
    publication_commit_lock: Arc<tokio::sync::Mutex<()>>,
    transient_publications: Arc<crate::autonomous_tool_scheduler::TransientPublicationGate>,
}

impl SessionToolHookGeneration {
    pub(crate) fn new() -> Self {
        Self {
            state: std::sync::Mutex::new(SessionToolHookGenerationState {
                root: lingxi_core::host::CancellationToken::new(),
                publication_commit_lock: Arc::new(tokio::sync::Mutex::new(())),
                transient_publications: Arc::default(),
            }),
        }
    }

    /// Capture the current immutable session owner for a new streaming
    /// executor. Its per-executor root is a child of this token.
    pub(crate) fn current(
        &self,
    ) -> (
        lingxi_core::host::CancellationToken,
        Arc<tokio::sync::Mutex<()>>,
    ) {
        let state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        (
            state.root.clone(),
            Arc::clone(&state.publication_commit_lock),
        )
    }

    pub(crate) fn transient_publications(
        &self,
    ) -> Arc<crate::autonomous_tool_scheduler::TransientPublicationGate> {
        Arc::clone(
            &self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .transient_publications,
        )
    }

    /// Invalidate every retired executor generation first, then wait for any
    /// durable mutation already admitted under the old session's lease. New
    /// sessions receive a distinct token and commit lock.
    pub(crate) async fn reset(&self) {
        let old = {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let replacement = SessionToolHookGenerationState {
                root: lingxi_core::host::CancellationToken::new(),
                publication_commit_lock: Arc::new(tokio::sync::Mutex::new(())),
                transient_publications: Arc::default(),
            };
            let old = std::mem::replace(&mut *state, replacement);
            old.root.cancel();
            old
        };
        let _lease = old.publication_commit_lock.lock_owned().await;
    }
}

impl Drop for SessionToolHookGeneration {
    fn drop(&mut self) {
        self.state
            .get_mut()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .root
            .cancel();
    }
}

pub(crate) struct LastAchievedGoal {
    pub(crate) session_id: String,
    pub(crate) path: std::path::PathBuf,
    pub(crate) status: Option<lingxi_core::host::GoalStatusAttachment>,
}

impl LastAchievedGoal {
    /// Use the complete file-order stream, including pre-compaction and off-chain rows.
    /// A missing status here is a known negative result for this session and path.
    pub(crate) fn from_entries(
        session_id: &str,
        entries: &[session::JsonlMessage],
    ) -> Option<lingxi_core::host::GoalStatusAttachment> {
        entries
            .iter()
            .rev()
            .filter(|row| row.session_id == session_id)
            .find_map(Self::from_row)
    }

    pub(crate) fn from_row(
        row: &session::JsonlMessage,
    ) -> Option<lingxi_core::host::GoalStatusAttachment> {
        if row.message_type != "attachment" {
            return None;
        }
        let attachment = row.attachment_projection.as_ref()?;
        if attachment.string_at("/type") != Some("goal_status") {
            return None;
        }
        let status: lingxi_core::host::GoalStatusAttachment =
            serde_json::from_str(&attachment.to_json_string().ok()?).ok()?;
        (status.met && status.sentinel != Some(true)).then_some(status)
    }
}

/// Transcript persistence and the side tables consumed while serializing a turn.
pub(crate) struct TranscriptStore {
    /// One Native synthetic construction per outer UUID: independent inner
    /// message id and creation time, reused by persistence/public projections.
    synthetic_api_error_identities:
        std::sync::Mutex<std::collections::HashMap<MessageId, (uuid::Uuid, String)>>,
    /// Per-session provider recovery ownership, replaced when switching sessions.
    pub(crate) thinking_recovery:
        std::sync::RwLock<llm_runtime::thinking_scope::ThinkingRecoveryScope>,
    /// Optional on-disk JSONL persistence (M5-07). `None` for in-memory
    /// tests; `Some` when the CLI binary wires `~/.lingxi/projects/.../<uuid>.jsonl`.
    pub(crate) jsonl_writer: Option<Arc<JsonlWriter>>,
    pub(crate) storage_pauses:
        Mutex<std::collections::HashMap<String, super::storage_recovery::StoragePause>>,
    pub(crate) storage_append_lock: Mutex<()>,
    pub(crate) last_achieved_goal: Mutex<Option<LastAchievedGoal>>,
    /// Logical JSONL tip, including rows retained during a disk-full pause.
    /// Used for `parentUuid`; writer acknowledgments alone prove durability.
    /// Reset to `None` for fresh sessions.
    pub(crate) last_jsonl_uuid: Arc<Mutex<Option<String>>>,
    /// `tool_use_id` → claude's message-level `toolDenialKind`, recorded when a
    /// tool is denied and consumed when its `tool_result` user line is
    /// persisted.
    ///
    /// A side table rather than a field on the message because
    /// `ConversationMessage` is shared with the model wire, where the kind has
    /// no place — the same reason `injected_message_sources` is kept beside the
    /// history rather than on the message. Entries are removed on use, so a
    /// denial stamps exactly one line.
    pub(crate) tool_denial_kinds: Mutex<std::collections::HashMap<String, String>>,
    pub(crate) auto_classifier_history:
        std::sync::Mutex<super::native_classifier_context::AutoClassifierHistory>,
    /// Every tool call refused by the permission layer this session, in order —
    /// the `permission_denials` array of the stream-json `result` frame.
    ///
    /// claude-code's own schema notes call the `permission_denied` SYSTEM EVENT
    /// "best-effort advisory" and name `result.permission_denials` "the
    /// authoritative record": the event does not cover PreToolUse hook denies,
    /// deny-rule overrides of a hook allow/ask, or file-tool calls refused by a
    /// path-scoped deny rule. So this is recorded at the deny FUNNEL (beside
    /// [`Self::tool_denial_kinds`]), not derived from the event stream.
    ///
    /// Unlike the side tables above, entries are NOT removed on use and NOT
    /// cleared per turn — the result frame reports the whole run.
    /// `Arc` so the CLI's stream-json emitter can hold the SAME list and read it
    /// when it builds a `result` frame — the `session_id: Arc<Mutex<String>>`
    /// pattern. Sharing the cell beats pushing a snapshot at each of the six
    /// result-emit sites, where forgetting one would silently report `[]` again.
    pub(crate) permission_denials: std::sync::Arc<Mutex<Vec<lingxi_core::host::PermissionDenial>>>,
    /// Buffered `tool_result` SDK frames, keyed by `tool_use_id`.
    ///
    /// `None` = emit as soon as the tool finishes (the batched driver, which
    /// dispatches in received order anyway, so completion order IS received
    /// order there). `Some` = the STREAMING driver is active: frames are held
    /// here and released by the collection point.
    ///
    /// claude-code builds its SDK frames from the message stream, which the
    /// streaming executor has already reordered into received order and in
    /// which a cancelled tool's real outcome has already been replaced by the
    /// synthetic. LingXi emits at dispatch time instead, which is completion
    /// order, and emits the REAL result of a tool whose outcome is about to be
    /// discarded — while a queued-then-cancelled tool emits nothing at all.
    /// Buffering here and releasing at the collection point closes both.
    pub(crate) tool_frames: Mutex<Option<std::collections::HashMap<String, PendingToolFrame>>>,
    /// `tool_use_id` → claude's message-level `toolUseResult` — the tool's RAW
    /// STRUCTURED result (`se.data`, 2.1.220 BIN off **235420375**) on success,
    /// or the plain string `` `Error: ${message}` `` on failure/denial
    /// (BIN off **235424595**). Recorded at dispatch, consumed when the
    /// `tool_result` user line is persisted.
    ///
    /// Same side-table rationale as [`Self::tool_denial_kinds`]: the value has
    /// no place on the model wire, so it cannot ride on
    /// `ConversationMessage`.
    ///
    /// RESIDUAL (deliberate): claude suppresses this field for SUBAGENT tool
    /// results (`n.agentId && !preserveToolUseResults && …` in the same
    /// expression). LingXi's `ConversationOrchestrator` has no `agent_id` —
    /// subagents never run through it, so every orchestrator is a depth-0 main
    /// chain, where claude writes the field on 17 280 / 17 280 real 2.1.220
    /// lines. Porting the gate would mean inventing a field.
    pub(crate) tool_use_results: Mutex<
        std::collections::HashMap<String, lingxi_core::types::utf16_json::Utf16JsonProjection>,
    >,
    /// Accepted tool permission provenance and failure status awaiting one result row.
    pub(crate) session_permissions:
        Mutex<std::collections::HashMap<String, super::transcript_impl::SessionToolResult>>,
    /// `tool_use_id` → claude's message-level `mcpMeta`, a TOP-LEVEL sibling of
    /// `toolUseResult` (never nested inside it). On the main chain
    /// `Uks(agentId, meta)` (2.1.220 BIN off **232969604**) returns the MCP
    /// server's meta verbatim when `agentId` is absent.
    pub(crate) tool_use_mcp_meta: Mutex<
        std::collections::HashMap<String, lingxi_core::types::utf16_json::Utf16JsonProjection>,
    >,
    /// `tool_use_id` → a successful tool result's turn-end request, consumed by
    /// the turn drivers only after the matching `tool_result` has been
    /// persisted and its post-result hooks/attachments have run.
    pub(crate) pending_tool_result_turn_end:
        Mutex<std::collections::HashMap<String, tool_api::tool_trait::ToolResultTurnEnd>>,
    /// Accepted EndConversation results retain their generation authority until
    /// the driver consumes them; a reset after metadata commit revokes them.
    pub(crate) pending_end_conversation_requests: Mutex<
        std::collections::HashMap<String, crate::end_conversation_tool::EndConversationRequest>,
    >,
    /// `tool_use_id` → claude's `sourceToolAssistantUUID`: the uuid of the
    /// ASSISTANT transcript line that carried this `tool_use` block
    /// (`sourceToolAssistantUUID: i.uuid` at every producer site). claude's
    /// writer `insertMessageChain` (BIN off **237862200**) then derives
    /// `parentUuid` FROM this field, which is why the two are equal on all
    /// 96 794 real 2.1.220 lines that carry it.
    pub(crate) tool_source_assistant_uuids: Arc<Mutex<std::collections::HashMap<String, String>>>,
    pub(crate) tool_persisted_origins:
        Arc<Mutex<std::collections::HashMap<(String, String), Result<String, String>>>>,
    pub(crate) tool_source_assistant_notify: Arc<tokio::sync::Notify>,
    /// `tool_use_id` → hook `attachment` PAYLOADS produced while dispatching
    /// that tool, awaiting persistence.
    ///
    /// claude yields a hook attachment INTO the message stream, so
    /// `insertMessageChain` writes it after the `tool_result` it follows.
    /// LingXi's `dispatch_tool_uses_tracked` runs the hooks but does not
    /// persist anything — the driver persists the tool_result afterwards — so
    /// the payloads are parked here and flushed by
    /// [`Self::flush_hook_attachments`] immediately after that tool's
    /// `tool_result` line lands, preserving claude's chain order. Keyed by
    /// tool so a concurrent streaming batch cannot interleave one tool's
    /// attachments behind another's result.
    pub(crate) pending_hook_attachments: Mutex<
        std::collections::HashMap<
            String,
            Vec<(
                lingxi_core::types::utf16_json::Utf16JsonProjection,
                Option<Arc<dyn hooks::attachment::HookPublicationGuard>>,
            )>,
        >,
    >,
    /// Lazily-resolved git branch for the cwd — the parity analog of TS
    /// `getBranch()`, which claude-code calls once per `insertMessageChain`
    /// (`sessionStorage.ts:1012-1019`) and stamps onto every line of that chain.
    /// We resolve it ONCE on first append (`git rev-parse --abbrev-ref HEAD` in
    /// `self.cwd`, reusing the loader's shell-git pattern) and cache the result so
    /// it is not recomputed per-append. `Some(None)` means "resolved, not a repo /
    /// git failed" (→ `gitBranch` omitted, matching TS `undefined`); the outer
    /// `None` means "not yet resolved".
    ///
    /// `Option<Option<_>>` is deliberate (the three-state case clippy's
    /// `option_option` lint explicitly allows): outer `None` = unresolved, inner
    /// `None` = resolved-to-no-branch, inner `Some` = resolved branch. A bare
    /// `Option<String>` could not distinguish "unresolved" from "resolved, no
    /// branch", which would re-shell git on every append for a non-repo cwd.
    #[allow(clippy::option_option)]
    pub(crate) git_branch_cache: Mutex<Option<Option<String>>>,
    /// Skill contents carried by each post-compact `invoked_skills` message,
    /// keyed by the message's stable identity.
    ///
    /// A skill body is arbitrary Markdown and may legally contain the renderer's
    /// `\n\n---\n\n` separator. Keeping the structured association here avoids
    /// reverse-parsing model-visible text when a later compaction deduplicates
    /// attachments that survived in its preserved tail.
    pub(crate) post_compact_skill_attachments: std::sync::Mutex<
        std::collections::HashMap<
            MessageId,
            Vec<lingxi_core::types::utf16_json::Utf16JsonProjection>,
        >,
    >,
    pub(crate) model_reminder_attachments: std::sync::Mutex<
        std::collections::HashMap<MessageId, lingxi_core::types::utf16_json::Utf16JsonProjection>,
    >,
    /// Typed origins present in the currently projected request, independent
    /// of the rendered row's `is_meta` flag.
    /// This execution-only set lets provider conversion preserve message seams
    /// for known attachment projections without persisting another field into
    /// transcript history. It is replaced per projection and snapshot-filtered
    /// before reuse, so expired transient ids do not accumulate across turns.
    pub(crate) request_attachment_ids: std::sync::Mutex<std::collections::HashSet<MessageId>>,
    /// Original normalized message order immediately before Native's zjr
    /// attachment projection. TaskDelivery placement is computed against this
    /// execution-only snapshot; it is never persisted or carried across reset.
    pub(crate) request_history_before_attachment_projection:
        std::sync::Mutex<Vec<lingxi_core::types::ConversationMessage>>,
}

impl TranscriptStore {
    pub(crate) fn new() -> Self {
        Self {
            synthetic_api_error_identities: std::sync::Mutex::new(std::collections::HashMap::new()),
            thinking_recovery: std::sync::RwLock::new(Default::default()),
            jsonl_writer: None,
            storage_pauses: Mutex::new(std::collections::HashMap::new()),
            storage_append_lock: Mutex::new(()),
            last_achieved_goal: Mutex::new(None),
            last_jsonl_uuid: Arc::new(Mutex::new(None)),
            tool_denial_kinds: Mutex::new(std::collections::HashMap::new()),
            auto_classifier_history: std::sync::Mutex::new(Default::default()),
            permission_denials: std::sync::Arc::new(Mutex::new(Vec::new())),
            tool_frames: Mutex::new(None),
            tool_use_results: Mutex::new(std::collections::HashMap::new()),
            session_permissions: Mutex::new(std::collections::HashMap::new()),
            tool_use_mcp_meta: Mutex::new(std::collections::HashMap::new()),
            pending_tool_result_turn_end: Mutex::new(std::collections::HashMap::new()),
            pending_end_conversation_requests: Mutex::new(std::collections::HashMap::new()),
            tool_source_assistant_uuids: Arc::new(Mutex::new(std::collections::HashMap::new())),
            tool_persisted_origins: Arc::new(Mutex::new(std::collections::HashMap::new())),
            tool_source_assistant_notify: Arc::new(tokio::sync::Notify::new()),
            pending_hook_attachments: Mutex::new(std::collections::HashMap::new()),
            git_branch_cache: Mutex::new(None),
            post_compact_skill_attachments: std::sync::Mutex::new(std::collections::HashMap::new()),
            model_reminder_attachments: std::sync::Mutex::new(std::collections::HashMap::new()),
            request_attachment_ids: std::sync::Mutex::new(std::collections::HashSet::new()),
            request_history_before_attachment_projection: std::sync::Mutex::new(Vec::new()),
        }
    }

    pub(crate) fn synthetic_api_error_identity(&self, outer_id: MessageId) -> (uuid::Uuid, String) {
        self.synthetic_api_error_identities
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .entry(outer_id)
            .or_insert_with(|| {
                (
                    uuid::Uuid::new_v4(),
                    jiff::Timestamp::now()
                        .strftime("%Y-%m-%dT%H:%M:%S%.3fZ")
                        .to_string(),
                )
            })
            .clone()
    }

    pub(crate) async fn reset_session_scoped(&self) {
        self.synthetic_api_error_identities
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clear();
        *self
            .thinking_recovery
            .write()
            .unwrap_or_else(|e| e.into_inner()) = Default::default();
        self.tool_denial_kinds.lock().await.clear();
        *self
            .auto_classifier_history
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Default::default();
        *self.tool_frames.lock().await = None;
        self.tool_use_results.lock().await.clear();
        self.session_permissions.lock().await.clear();
        self.tool_use_mcp_meta.lock().await.clear();
        self.pending_tool_result_turn_end.lock().await.clear();
        self.pending_end_conversation_requests.lock().await.clear();
        self.tool_source_assistant_uuids.lock().await.clear();
        self.tool_persisted_origins.lock().await.clear();
        self.pending_hook_attachments.lock().await.clear();
        *self.git_branch_cache.lock().await = None;
        self.post_compact_skill_attachments
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clear();
        self.model_reminder_attachments
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clear();
        self.request_attachment_ids
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clear();
        self.request_history_before_attachment_projection
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clear();
    }
}

/// State owned by system-prompt assembly and per-turn reminder pipelines.
#[derive(Default)]
pub(crate) struct ModPromptSectionCache {
    pub(crate) generation: u64,
    pub(crate) context: Option<(String, std::path::PathBuf, Option<(u64, u64)>)>,
    pub(crate) answers: std::collections::HashMap<
        Vec<u16>,
        (
            Option<Vec<u16>>,
            Option<lingxi_llm_client::providers::anthropic::system_prompt::PromptText>,
        ),
    >,
}

#[derive(Default)]
pub(crate) struct ModPromptContextCache {
    pub(crate) generation: u64,
    pub(crate) context: Option<(String, std::path::PathBuf, Option<(u64, u64)>)>,
    pub(crate) resolved: Option<lingxi_core::types::utf16_json::Utf16JsonProjection>,
    pub(crate) instruction_load: Option<
        lingxi_core::host::instruction_context_cache::InstructionContextLoad<
            crate::prompt::MemoryFile,
        >,
    >,
}

#[derive(Default)]
pub(crate) struct ModToolDescribeCache {
    pub(crate) generation: u64,
    /// Each tool is described once for its exact source text, default defer
    /// flag, provider identity, loading mode, and loaded Mod catalog.
    pub(crate) answers: std::collections::HashMap<
        (String, bool),
        (
            lingxi_core::types::utf16_json::Utf16JsonProjection,
            (u64, u64),
            lingxi_core::types::utf16_json::Utf16JsonProjection,
        ),
    >,
}

#[derive(Default)]
pub(crate) struct ModCommandDescribeCache {
    pub(crate) generation: u64,
    /// Native `Jre` keeps the pending Promise in the same map as its settled
    /// answer. Loaded Mod registrations are part of our cache identity.
    pub(crate) answers:
        std::collections::HashMap<String, ((u64, u64), Arc<ModCommandDescribeEntry>)>,
}

pub(crate) struct ModCommandDescribeEntry {
    /// A watch channel gives every slash-menu or `/help` caller its own wait
    /// handle while keeping the in-flight result alive after any caller drops.
    pub(crate) result: tokio::sync::watch::Sender<Option<Arc<ModCommandDescribeAnswer>>>,
    /// Unbound callers cannot detach work from `&self`; serialize their inline
    /// dispatches so a canceled initializer leaves the entry retryable.
    pub(crate) inline_init: tokio::sync::Mutex<()>,
}

pub(crate) struct ModCommandDescribeAnswer {
    pub(crate) value: lingxi_core::types::utf16_json::Utf16JsonProjection,
    /// A rejected Mod Promise yields the original command but is removed from
    /// the native cache so the next lookup can retry.
    pub(crate) cacheable: bool,
}

/// Owner-published facts for one completed external turn.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TurnExecutionMetrics {
    /// The shared driver's own turn counter, independent of cumulative usage.
    pub num_turns: u32,
    /// Elapsed wall-clock time to the first physical provider dispatch whose
    /// response produced a streamed message-start event.
    pub time_to_request_ms: Option<u64>,
    /// Elapsed wall-clock time to the first streamed response start.
    pub ttft_stream_ms: Option<u64>,
    /// Elapsed wall-clock time to the first assistant content frame, including thinking.
    pub first_content_frame_ms: Option<u64>,
    /// Elapsed wall-clock time to the first accepted assistant row, including thinking.
    pub ttft_ms: Option<u64>,
    /// Actual terminal reason emitted by the driver; absent if it emitted none.
    pub stop_reason: Option<String>,
    /// Provider message stop reason, independent of the driver's termination
    /// (for example StructuredOutput completes while the model says tool_use).
    pub model_stop_reason: Option<String>,
    /// HTTP status retained from the typed provider error, absent for local errors.
    pub api_error_status: Option<u16>,
    /// Terminal reason emitted with the final API-error assistant, when the
    /// classifier provides a more specific reason than the generic fallback.
    pub api_error_terminal_reason: Option<String>,
    /// Inner stop reason of the final synthetic API-error assistant, if any.
    pub api_error_stop_reason: Option<String>,
}

/// User interruption row emitted by the streaming query driver.
///
/// This stays separate from transcript identity because a Mod compaction may
/// rebuild message IDs while the query is still active.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum QueryUserInterruptionKind {
    /// The provider response was interrupted before tool execution.
    Streaming,
    /// The interruption happened while dispatched tools were running.
    Tools,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct QueryUserEventMetrics {
    yielded_users: u64,
    interruption: Option<QueryUserInterruptionKind>,
    interruption_id: Option<MessageId>,
    cancelled_during_tool_dispatch: bool,
}

#[derive(Debug, Default, Clone, Copy)]
pub(crate) struct TurnTimingMarks {
    pub(crate) time_to_request_ms: Option<u64>,
    pub(crate) ttft_stream_ms: Option<u64>,
    pub(crate) first_content_frame_ms: Option<u64>,
    pub(crate) ttft_ms: Option<u64>,
}

#[derive(Debug, Clone, Copy)]
enum TurnTimingField {
    Request,
    StreamStart,
    FirstContentFrame,
    FirstAcceptedAssistantRow,
}

/// One external turn's immutable clock origin and first-observation latch.
/// Async dispatch callbacks keep this `Arc`; after the owner completes, later
/// writes can only reach this detached capture, never the next turn's metrics.
#[derive(Debug)]
pub(crate) struct TurnTimingCapture {
    started_at: std::time::Instant,
    marks: std::sync::Mutex<TurnTimingMarks>,
    first_request_dispatch_at: std::sync::Mutex<Option<std::time::Instant>>,
}

impl TurnTimingCapture {
    pub(crate) fn new() -> Self {
        Self {
            started_at: std::time::Instant::now(),
            marks: std::sync::Mutex::new(TurnTimingMarks::default()),
            first_request_dispatch_at: std::sync::Mutex::new(None),
        }
    }

    fn elapsed_ms_at(&self, observed_at: std::time::Instant) -> u64 {
        u64::try_from(
            observed_at
                .saturating_duration_since(self.started_at)
                .as_millis(),
        )
        .unwrap_or(u64::MAX)
    }

    fn observe_first(&self, field: TurnTimingField) {
        self.observe_first_at(field, std::time::Instant::now());
    }

    fn observe_first_at(&self, field: TurnTimingField, observed_at: std::time::Instant) {
        let mut marks = self
            .marks
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let slot = match field {
            TurnTimingField::Request => &mut marks.time_to_request_ms,
            TurnTimingField::StreamStart => &mut marks.ttft_stream_ms,
            TurnTimingField::FirstContentFrame => &mut marks.first_content_frame_ms,
            TurnTimingField::FirstAcceptedAssistantRow => &mut marks.ttft_ms,
        };
        if slot.is_none() {
            *slot = Some(self.elapsed_ms_at(observed_at));
        }
    }

    pub(crate) fn snapshot(&self) -> TurnTimingMarks {
        *self
            .marks
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    #[cfg(test)]
    pub(crate) fn observe_first_stream_start(&self) {
        self.observe_first_stream_start_at(std::time::Instant::now());
    }

    pub(crate) fn observe_first_stream_start_at(&self, observed_at: std::time::Instant) {
        let request_dispatched_at = self
            .first_request_dispatch_at
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        if let Some(request_dispatched_at) = request_dispatched_at {
            self.observe_first_at(TurnTimingField::Request, request_dispatched_at);
        }
        self.observe_first_at(TurnTimingField::StreamStart, observed_at);
    }

    #[cfg(test)]
    pub(crate) fn observe_first_content_frame(&self) {
        self.observe_first(TurnTimingField::FirstContentFrame);
    }

    pub(crate) fn observe_first_content_frame_at(&self, observed_at: std::time::Instant) {
        self.observe_first_at(TurnTimingField::FirstContentFrame, observed_at);
    }

    pub(crate) fn observe_first_accepted_assistant_row(&self) {
        self.observe_first(TurnTimingField::FirstAcceptedAssistantRow);
    }

    pub(crate) fn observe_first_request_dispatch(&self) {
        let mut dispatched_at = self
            .first_request_dispatch_at
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if dispatched_at.is_none() {
            *dispatched_at = Some(std::time::Instant::now());
        }
    }

    /// Discard a physical request that returned through a non-streaming path
    /// without producing MessageStart. Its candidate must not be attributed to
    /// a later streamed request in the same external turn.
    pub(crate) fn discard_unobserved_request_dispatch(&self) {
        self.first_request_dispatch_at
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
    }
}

#[derive(Default)]
pub(crate) struct TurnExecutionMetricsState {
    active: Option<TurnExecutionMetrics>,
    completed: Option<TurnExecutionMetrics>,
    active_timing: Option<std::sync::Arc<TurnTimingCapture>>,
    active_query_user_events: Option<QueryUserEventMetrics>,
    completed_query_user_events: Option<QueryUserEventMetrics>,
}

impl TurnExecutionMetricsState {
    fn begin_turn(&mut self) {
        self.active = Some(TurnExecutionMetrics::default());
        self.completed = None;
        self.active_timing = Some(std::sync::Arc::new(TurnTimingCapture::new()));
        self.active_query_user_events = Some(QueryUserEventMetrics::default());
        self.completed_query_user_events = None;
    }

    fn active_timing_capture(&self) -> Option<std::sync::Arc<TurnTimingCapture>> {
        self.active_timing.clone()
    }

    fn complete_turn(&mut self) {
        let timing = self.active_timing.take();
        self.completed_query_user_events = self.active_query_user_events.take();
        self.completed = self.active.take().map(|mut metrics| {
            if let Some(marks) = timing.map(|capture| capture.snapshot()) {
                metrics.time_to_request_ms = marks.time_to_request_ms;
                metrics.ttft_stream_ms = marks.ttft_stream_ms;
                metrics.first_content_frame_ms = marks.first_content_frame_ms;
                metrics.ttft_ms = marks.ttft_ms;
            }
            metrics
        });
    }

    fn note_query_user_event(&mut self) {
        if let Some(events) = self.active_query_user_events.as_mut() {
            events.yielded_users = events.yielded_users.saturating_add(1);
        }
    }

    fn note_query_user_interruption(&mut self, kind: QueryUserInterruptionKind, id: MessageId) {
        if let Some(events) = self.active_query_user_events.as_mut() {
            events.yielded_users = events.yielded_users.saturating_add(1);
            events.interruption = Some(kind);
            events.interruption_id = Some(id);
        }
    }

    fn note_query_tool_dispatch_cancelled(&mut self) {
        if let Some(events) = self.active_query_user_events.as_mut() {
            events.cancelled_during_tool_dispatch = true;
        }
    }

    fn clear_completed_query_user_events(&mut self) {
        self.completed_query_user_events = None;
    }

    fn query_tool_dispatch_cancelled(&self) -> bool {
        self.active_query_user_events
            .is_some_and(|events| events.cancelled_during_tool_dispatch)
    }
}

impl ConversationOrchestrator {
    /// Read the last completed external turn after its execution and cleanup.
    /// Returns None while a new external turn owns execution.
    pub fn completed_turn_metrics(&self) -> Option<TurnExecutionMetrics> {
        self.prompt_runtime
            .turn_execution_metrics
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .completed
            .clone()
    }

    /// Read the completed query's yielded user-row count and interruption kind.
    /// The count excludes the initial prompt; print mode adds Native's initial
    /// count of one when projecting a terminal result.
    pub fn completed_query_user_events(&self) -> Option<(u64, Option<QueryUserInterruptionKind>)> {
        let state = self
            .prompt_runtime
            .turn_execution_metrics
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let metrics = state.completed_query_user_events?;
        Some((metrics.yielded_users, metrics.interruption))
    }

    /// Original SDK interruption identity and fixed marker, independent of
    /// transcript compaction. Never infer an event from user-supplied text.
    pub fn completed_interruption_row(&self) -> Option<(MessageId, &'static str, i64)> {
        let metrics = self
            .prompt_runtime
            .turn_execution_metrics
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .completed_query_user_events?;
        let id = metrics.interruption_id?;
        let text = match metrics.interruption? {
            QueryUserInterruptionKind::Streaming => INTERRUPT_MESSAGE,
            QueryUserInterruptionKind::Tools => INTERRUPT_MESSAGE_FOR_TOOL_USE,
        };
        let timestamp = self
            .prompt_runtime
            .silent_turn_message_timestamps
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(&id)
            .copied()?;
        Some((id, text, timestamp))
    }

    /// Clear only the completed query-row snapshot. Callers must hold the
    /// turn gate so an active query's metrics can never be displaced.
    pub(super) fn clear_completed_query_user_events(&self) {
        self.prompt_runtime
            .turn_execution_metrics
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clear_completed_query_user_events();
    }

    pub(super) fn begin_turn_metrics(&self) {
        let mut state = self
            .prompt_runtime
            .turn_execution_metrics
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.begin_turn();
    }

    pub(crate) fn note_query_user_event(&self) {
        self.prompt_runtime
            .turn_execution_metrics
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .note_query_user_event();
    }

    pub(crate) fn note_query_user_interruption(
        &self,
        kind: QueryUserInterruptionKind,
        id: MessageId,
    ) {
        self.prompt_runtime
            .turn_execution_metrics
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .note_query_user_interruption(kind, id);
    }

    pub(crate) fn note_query_tool_dispatch_cancelled(&self) {
        self.prompt_runtime
            .turn_execution_metrics
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .note_query_tool_dispatch_cancelled();
    }

    pub(crate) fn query_tool_dispatch_cancelled(&self) -> bool {
        self.prompt_runtime
            .turn_execution_metrics
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .query_tool_dispatch_cancelled()
    }

    pub(crate) fn active_turn_timing_capture(&self) -> Option<std::sync::Arc<TurnTimingCapture>> {
        self.prompt_runtime
            .turn_execution_metrics
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .active_timing_capture()
    }

    pub(crate) fn turn_request_dispatch_observer(
        &self,
    ) -> Option<llm_runtime::RequestDispatchObserver> {
        let capture = self.active_turn_timing_capture()?;
        Some(llm_runtime::RequestDispatchObserver::new(move || {
            capture.observe_first_request_dispatch();
        }))
    }

    pub(super) fn note_turn_count(&self, num_turns: u32) {
        if let Some(active) = self
            .prompt_runtime
            .turn_execution_metrics
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .active
            .as_mut()
        {
            active.num_turns = num_turns;
        }
    }

    pub(super) fn note_turn_terminal_reason(&self, stop_reason: &str) {
        if let Some(active) = self
            .prompt_runtime
            .turn_execution_metrics
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .active
            .as_mut()
        {
            active.stop_reason = Some(stop_reason.to_owned());
        }
    }

    pub(super) fn note_turn_model_stop_reason(&self, reason: Option<&str>) {
        if let Some(active) = self
            .prompt_runtime
            .turn_execution_metrics
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .active
            .as_mut()
        {
            active.model_stop_reason = reason.map(str::to_owned);
        }
    }

    pub(crate) fn note_turn_api_error_stop_reason(&self, reason: Option<&str>) {
        if let Some(active) = self
            .prompt_runtime
            .turn_execution_metrics
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .active
            .as_mut()
        {
            active.api_error_stop_reason = reason.map(str::to_owned);
            if reason.is_none() {
                active.api_error_status = None;
                active.api_error_terminal_reason = None;
            }
        }
    }

    pub(crate) fn note_turn_api_error_terminal_reason(&self, reason: &str) {
        if let Some(active) = self
            .prompt_runtime
            .turn_execution_metrics
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .active
            .as_mut()
        {
            active.api_error_terminal_reason = Some(reason.to_owned());
        }
    }

    pub(crate) fn note_turn_api_error_status(&self, status: Option<u16>) {
        if let Some(active) = self
            .prompt_runtime
            .turn_execution_metrics
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .active
            .as_mut()
        {
            active.api_error_status = status;
        }
    }

    pub(super) fn complete_turn_metrics(&self, outcome: Option<&ConversationOutcome>) {
        let mut state = self
            .prompt_runtime
            .turn_execution_metrics
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let (
            Some(active),
            Some(
                ConversationOutcome::EndTurn { turn_count, .. }
                | ConversationOutcome::StopHookPrevented { turn_count, .. },
            ),
        ) = (state.active.as_mut(), outcome)
        {
            active.num_turns = *turn_count;
        }
        state.complete_turn();
    }

    /// Record the same reason that reaches output, without inferring it from
    /// the lossy external TurnOutcome enum or the latest history row.
    pub(super) async fn emit_turn_terminal(
        &self,
        stop_reason: &str,
        cost: &lingxi_core::host::CostSnapshot,
    ) {
        self.emit_turn_terminal_with_result(stop_reason, cost, None)
            .await;
    }

    pub(super) async fn emit_turn_terminal_with_result(
        &self,
        stop_reason: &str,
        cost: &lingxi_core::host::CostSnapshot,
        final_message: Option<MessageId>,
    ) {
        let failed = match stop_reason {
            "model_error"
            | "error"
            | "prompt_too_long"
            | "structured_output_retry_exhausted"
            | "blocking_limit"
            | "rapid_refill_breaker"
            | "malformed_tool_use_exhausted" => Some(true),
            "end_turn" | "stop_sequence" | "refusal" | "max_tokens" | "length" | "stop" => {
                Some(false)
            }
            _ => None,
        };
        if failed == Some(false)
            && self.config.interactive_session
            && self.uses_native_session_rows().await
        {
            if let Some(timing) = self.active_turn_timing_capture() {
                self.persist_interactive_duration(timing.elapsed_ms_at(std::time::Instant::now()))
                    .await;
            }
        }
        if let (Some(failed), Some(writer)) = (failed, self.session_transcript_writer()) {
            let (session, logical) = {
                let state = self.session.lock().await;
                let logical = state
                    .history
                    .iter()
                    .rev()
                    .find_map(|message| match message {
                        ConversationMessage::Assistant { id, .. } => {
                            Some(Some(id.as_uuid().to_string()))
                        }
                        ConversationMessage::User { .. } => Some(None),
                        _ => None,
                    })
                    .flatten();
                (
                    state.session_id,
                    final_message.map(|id| id.as_uuid().to_string()).or(logical),
                )
            };
            let outer = self.transcript.last_jsonl_uuid.lock().await.clone();
            if let Some(path) = writer.session_target_path(session) {
                match tokio::task::spawn_blocking(move || {
                    session::jsonl::activity::finish_turn(
                        &path,
                        logical.as_deref(),
                        outer.as_deref(),
                        failed,
                    )
                })
                .await
                {
                    Ok(Ok(())) => {}
                    Ok(Err(e)) => tracing::warn!(%e, "Could not publish terminal inbox status"),
                    Err(e) => tracing::warn!(%e, "Terminal inbox worker failed"),
                }
            }
        }
        if matches!(stop_reason, "aborted_streaming" | "aborted_tools") {
            self.pause_goal_for_user_cancellation().await;
        }
        self.note_turn_terminal_reason(stop_reason);
        self.output.emit_end_turn(stop_reason, cost).await;
    }
}

pub(crate) struct PromptRuntime {
    pub(crate) auto_memory: Option<Arc<super::auto_memory::AutoMemoryHandle>>,
    pub(crate) auto_dream: Option<super::background_memory::AutoDreamBinding>,
    pub(crate) background_memory_lifecycle: Mutex<()>,
    pub(crate) memory_preferences_provider:
        Option<Arc<super::background_memory::MemoryPreferencesProvider>>,
    pub(crate) memory_preferences: Mutex<Option<super::background_memory::MemoryPreferences>>,
    /// Host-only, nonserialized boundary for private workspaces. Prompt and
    /// transcript metadata must not execute commands against model-owned Git.
    pub(crate) host_environment_probes_disabled: bool,
    pub(crate) turn_execution_metrics: std::sync::Mutex<TurnExecutionMetricsState>,
    pub(crate) suggestion_background:
        std::sync::Mutex<super::prompt_suggestion_background::state::BackgroundSuggestionState>,
    pub(crate) suggestion_cancel: std::sync::Mutex<Option<CancellationToken>>,
    pub(super) suggestion: std::sync::Mutex<super::prompt_suggestion::SuggestionRuntime>,
    /// Frozen gitStatus probe + rendered attachment for this conversation.
    /// Claude documents gitStatus as a start-of-conversation snapshot that does
    /// not update, including after a worktree/session-cwd swap.
    pub(crate) git_status_snapshot: Mutex<Option<GitStatusSnapshot>>,
    /// Named section answers cached for this session until invalidated.
    pub(crate) mod_prompt_sections: Mutex<ModPromptSectionCache>,
    /// Resolved leading context, asked once per session/cwd/Mod registration.
    pub(crate) mod_prompt_context: Mutex<ModPromptContextCache>,
    pub(crate) mod_prompt_attachments: Mutex<ModPromptAttachmentCache>,
    /// Persistent hook attachment renderings retain their original history
    /// message. This side table supplies provenance when a model request is
    /// rendered, so invalidation can rerun Mods against the original body.
    pub(crate) mod_persisted_attachments:
        Mutex<std::collections::HashMap<MessageId, (String, serde_json::Value)>>,
    /// IDs of model-visible UserPromptExpansion rows for the current query.
    /// This execution-only set is reset at each outer query admission and stays
    /// alive across that query's provider retries and tool continuations. A cold
    /// pending resume repopulates it from checkpointed trailing row IDs.
    pub(crate) current_prompt_upe_attachment_ids:
        std::sync::Mutex<std::collections::HashSet<MessageId>>,
    /// Message ids accepted from a generation-owned PostToolBatch result.
    /// The message itself stays in ordinary session history; this private
    /// side table lets the next prompt admission remove it if its producer
    /// generation was retired after append-through.
    pub(crate) guarded_prompt_messages:
        Mutex<Vec<(MessageId, Arc<dyn hooks::attachment::HookPublicationGuard>)>>,
    pub(crate) mod_tool_descriptions: Mutex<ModToolDescribeCache>,
    pub(crate) mod_command_descriptions: Arc<Mutex<ModCommandDescribeCache>>,
    /// Stable per-prompt id for the IN-FLIGHT turn — the parity analog of TS
    /// `getPromptId()` (`sessionStorage.ts:1045-1046`), which stamps the same id
    /// on the user prompt line AND every `tool_result` `user` line of that turn.
    /// [`Self::persist_message_to_jsonl`] mints a fresh UUID when it persists a
    /// genuine new user prompt (a `user` message that is NOT a `tool_result`
    /// carrier) and reuses it for the turn's `tool_result` `user` lines; non-`user`
    /// lines never read it. `None` until the first user prompt is persisted.
    pub(crate) current_prompt_id: Mutex<Option<String>>,
    /// Last admitted SDK prompt on the selected chain. This is transcript
    /// attribution only, independent of model-step and compaction counters.
    pub(crate) sdk_position: std::sync::Mutex<super::transcript_impl::SdkPosition>,
    /// Only bound by the interactive CLI. None inside the cell requests
    /// automatic naming when the selected route supports it.
    pub(crate) cli_session_name: std::sync::OnceLock<Option<String>>,
    pub(crate) cli_title_task: std::sync::Mutex<Option<tokio_util::task::AbortOnDropHandle<()>>>,
    /// Reserved by cold-fork replay for the next admitted user prompt.
    pub(crate) pending_prompt_id: Mutex<Option<String>>,
    pub(crate) remote_ui_host:
        std::sync::RwLock<Option<Arc<dyn lingxi_core::host::ModRemoteUiHost>>>,
    /// Live plugin output-style registry. Disk/builtin styles remain sourced
    /// from [`OrchestratorConfig`]; this optional registry makes plugin reloads
    /// visible to prompt assembly without rebuilding the orchestrator.
    pub(crate) output_style_registry:
        Option<Arc<tokio::sync::RwLock<outputstyles::OutputStyleRegistry>>>,
    /// Explicit Native query identity for per-session settings attachment gates.
    pub(crate) native_settings_agent_context: lingxi_core::host::NativeSettingsAgentContext,
    /// Output style chosen DURING the session (`/output-style <name>`), which
    /// overrides `OrchestratorConfig::output_style` for every later turn.
    ///
    /// `OrchestratorConfig` is an immutable snapshot taken at boot with 40-odd
    /// exhaustive construction sites, so a runtime switch cannot live there.
    /// `Some(name)` is an explicit choice — including `Some("default")`, which
    /// must override an inherited custom style rather than read as "unset";
    /// `None` means nothing has been chosen this session and the config value
    /// stands.
    /// Outer `None` means no live setting refresh has superseded the boot config;
    /// `Some(None)` is an explicit live clear to the default style.
    pub(crate) live_output_style:
        Mutex<Option<Option<lingxi_core::types::utf16_json::Utf16JsonProjection>>>,
    /// Effective `settings.language` snapshot, initialized from
    /// `OrchestratorConfig` and replaced after watched settings changes.
    /// The projection keeps JavaScript UTF-16 units across response-language
    /// refreshes without conflating an unset value with a host locale.
    pub(crate) live_response_language:
        Mutex<Option<lingxi_core::types::utf16_json::Utf16JsonProjection>>,
    /// Session-level cache for the expensive prompt/schema serialization of
    /// the post-filter tool pool. Dynamic per-turn marks (`strict`,
    /// `defer_loading`) are applied to a clone after cache lookup.
    pub(super) wire_tool_schema_cache: Mutex<Option<WireToolSchemaCache>>,
    /// Exact deferred-schema token counts, memoized by the same stable schema
    /// key as `wire_tool_schema_cache`. `None` is cached too: unsupported
    /// providers must not retry a doomed count endpoint every turn.
    pub(super) deferred_tool_token_cache: Mutex<std::collections::HashMap<u64, Option<u64>>>,
    /// `history.len()` captured at each `silent_turn_reminder` emission.
    ///
    /// The oracle keeps its emitted attachments IN the message list, so `Ezm`
    /// (@296525002) counts `remindersInStretch` by walking them. LingXi's
    /// per-turn reminders are transient (outgoing snapshot only, never
    /// `session.history` / JSONL), so the emission POSITIONS are recorded here
    /// and spliced back into the walk by
    /// [`crate::prompt::silent_turn::scan_silent_stretch`].
    pub(crate) silent_turn_reminder_marks: std::sync::Mutex<Vec<usize>>,
    pub(crate) silent_turn_message_timestamps:
        std::sync::Mutex<std::collections::HashMap<lingxi_core::types::MessageId, i64>>,
    pub(crate) silent_turn_reminder_timestamps:
        std::sync::Mutex<std::collections::HashMap<usize, i64>>,
    /// REM-14 `pendingMemoryUpdates` — the oracle's app-state queue
    /// (`jzm(e)` @296554545: `let t=e.getAppState().pendingMemoryUpdates;
    /// if(t.length===0)return[]; e.setAppState(…clear…)`), drained
    /// consume-once by [`Self::memory_update_reminder_messages`].
    ///
    /// Filled by [`Self::task_notification_reminder_messages`] when it drains a
    /// TERMINAL `dream` (background memory consolidation) task — the port's
    /// dream handler is a forked subagent whose completion only surfaces through
    /// the task registry, so that drain is the one place the signal exists.
    /// Capped at [`Self::MAX_PENDING_MEMORY_UPDATES`], oldest dropped: the
    /// BATCHED turn driver (`turn_loop.rs`) calls the notification drain but not
    /// the memory-update drain, so on that driver the queue must not grow.
    pub(crate) pending_memory_updates:
        std::sync::Mutex<Vec<crate::prompt::memory_update::PendingMemoryUpdate>>,
    /// REM-10: `history.len()` captured at each `tool_search_usage_reminder`
    /// emission. The oracle finds the previous reminder as an ATTACHMENT row in
    /// the message list (`R3T` @296552671); LingXi's per-turn reminders never
    /// enter `session.history`, so the emission points are recorded here — the
    /// same technique [`Self::silent_turn_reminder_marks`] uses.
    pub(crate) tool_search_reminder_marks: std::sync::Mutex<Vec<usize>>,
    /// Floor-truncated wall clock (ms) of the last memory-directory scan — the
    /// lower bound for "which memdir files did the consolidation rewrite".
    /// Seeded at construction so the first dream only reports files it touched.
    pub(crate) last_memory_scan_ms: std::sync::atomic::AtomicI64,
    /// Passive `<new-diagnostics>` source (the LSP diagnostic registry). When
    /// wired (via [`Self::with_new_diagnostics_source`]), each turn polls it for
    /// LSP diagnostics not yet surfaced and injects them as a transient meta
    /// user message (claude-code's `formatDiagnosticsBlock` flow). `None` when
    /// no LSP servers are configured (the common case) ⇒ no reminder.
    pub(crate) new_diagnostics_source: Option<Arc<dyn lingxi_core::host::NewDiagnosticsSource>>,
    /// FORK (codex #5 follow-up): the rendered system-prompt bytes the current
    /// turn handed the model, recorded by the turn driver after a successful API
    /// call so a fork-subagent spawn dispatched LATER in the same turn can thread
    /// the exact bytes onto its child (cache-identical prefix, claude
    /// `AgentTool.tsx:622-623` `override.systemPrompt = forkParentSystemPrompt`).
    /// `None` until the first successful turn / when the turn ran with no system
    /// prompt. Read by the fork dispatch path ONLY; no non-fork tool touches it.
    pub(crate) current_turn_system_prompt: Mutex<
        Option<(
            lingxi_core::types::utf16_json::Utf16JsonProjection,
            Option<lingxi_core::host::prompt_policy::PromptPolicyMetadata>,
        )>,
    >,
    /// The ONE per-session read-state registry (`path → {content, mtime_ms,
    /// offset, limit}`) — the 1:1 port of claude-code's single
    /// `context.readFileState` LRU (`FileReadTool.ts:1032`). This is the sole
    /// source of truth for every read-state consumer. Model-context consumers
    /// (`/files`, relevant-memory dedup, and
    /// post-compact restore) read the MODEL-VISIBLE subset; the Read dedup +
    /// staleness guards inside the file tools consume the full shared map,
    /// including non-model host seed snapshots.
    /// The composition root creates ONE map, passes a clone into the file
    /// tools' `BuiltinToolContext`, and shares the SAME `Arc` here via
    /// [`Self::with_read_state_map`] (P1-06), so a tool's `readFileState.set`
    /// (Read/Edit/Write/…) is visible here — 1:1 with claude-code's single
    /// per-session map on the `ToolUseContext`. Tests / binaries without a
    /// composition root keep the constructor's fresh default (unshared, but
    /// harmless — nothing populates it, so consumers observe an empty map).
    ///
    /// CONSUMED post-compact (#59): [`Self::restore_post_compact_attachments`]
    /// snapshots this registry, clears it, and re-attaches the most-recent files
    /// after the compaction boundary (`K2p`/`Pqn`). The staleness guards
    /// (D/E/F) and Read dedup (A) are additional in-tool consumers of the SAME
    /// shared map.
    pub(crate) read_state_map: tool_api::read_file_state::ReadFileStateMap,
    /// Read may publish its cache before initial request assembly is accepted.
    /// Keep those notices across cancellation until normal history admission.
    pub(crate) task_notification_session: std::sync::Mutex<Option<SessionId>>,
    pub(crate) pending_task_notification_reminders:
        std::sync::Mutex<Vec<crate::request_context::PromptIngressAttachment>>,
    pub(crate) pending_changed_file_reminders:
        std::sync::Mutex<Vec<crate::request_context::PromptIngressAttachment>>,
    /// Read snapshots and persistent clipping fences belong to one admitted
    /// session. Rebuilding that session preserves fences across compaction.
    read_state_session: std::sync::Mutex<Option<SessionId>>,
    pub(crate) agent_instruction_owners:
        std::sync::Mutex<std::collections::HashMap<std::path::PathBuf, MessageId>>,
    pub(crate) nested_memory_triggers: Arc<tool_api::nested_memory_triggers::NestedMemoryTriggers>,
    /// SKILLLIST.1: supplies the model-invocable skill entries for the per-turn
    /// `skill_listing` reminder (TS `getSkillToolCommands` →
    /// `getSkillListingAttachments`). `None` when not wired (every test + any
    /// binary without a `CommandRegistry`) — then
    /// [`Self::skill_listing_reminder_message`] is a strict no-op, keeping the
    /// locked turn-loop/streaming fixtures byte-identical. The desktop binary
    /// wires a `CommandRegistry`-backed provider at the composition root.
    pub(crate) skill_listing: Option<Arc<dyn crate::prompt::skill_listing::SkillListingProvider>>,
    /// Source of completed background (`async`) hook responses to fold back into
    /// the next turn (claude-code `getAsyncHookResponseAttachments`). `None` ⇒
    /// [`Self::async_hook_response_mod_messages`] is a strict no-op (the
    /// default — keeps fixtures byte-identical). Wired at the desktop
    /// composition root from the `AsyncHookRegistry` completion channel.
    pub(crate) async_hook_responses:
        Option<Arc<dyn crate::prompt::async_hook_response::AsyncHookResponseProvider>>,
    /// T35: source of terminal background tasks (a backgrounded `local_bash` /
    /// `local_agent` / MCP `monitor` …) finished since the last turn, folded back
    /// into the next turn as a `<task-notification>` reminder so the model learns
    /// its async task completed (claude-code's per-task-type `enqueue*Notification`).
    /// `None` ⇒ [`Self::task_notification_reminder_messages`] is a strict no-op (the
    /// default — keeps fixtures byte-identical). Wired at the desktop composition
    /// root from the `TaskRegistry`.
    pub(crate) task_lifecycle_relay: Option<tokio_util::task::AbortOnDropHandle<()>>,
    pub(crate) task_notifications:
        Option<Arc<dyn crate::prompt::task_notification::TaskNotificationProvider>>,
    /// Finding #73: source of the V2 task list for the per-turn `task_reminder`
    /// (the binary's `B4p` reading `p9(KF())`). `None` ⇒ the V2 reminder renders
    /// with its base text only (no items appended), matching an empty store.
    /// The V1 (`todo_reminder`) path needs no provider — it reads
    /// `session.todos` directly. Wired at the desktop composition root from the
    /// `tool_task::todo_store::TodoStore`.
    pub(crate) todo_reminder_tasks:
        Option<Arc<dyn crate::prompt::todo_reminder::TodoReminderTaskProvider>>,
    /// Frozen eager instructions plus the session-local lazy discovery cursor.
    pub(crate) instruction_context:
        Mutex<Option<lingxi_core::host::instructions::InstructionContext>>,
    /// One explicit root owner for native Gv/qb; cwd is load provenance.
    pub(crate) instruction_cache: Arc<
        lingxi_core::host::instruction_context_cache::InstructionContextCache<
            crate::prompt::MemoryFile,
        >,
    >,
    /// The frozen Gv build from which the independently mutable lazy cursor
    /// was last seeded. A retired producer cannot replace the active cursor.
    pub(crate) instruction_context_key:
        std::sync::Mutex<Option<lingxi_core::host::instructions::InstructionContextKey>>,
    pub(crate) instruction_context_origin:
        std::sync::Mutex<Option<Arc<lingxi_core::host::instructions::InstructionContext>>>,
    /// Cause frozen with Or's current query snapshot, independently of a later
    /// Gv invalidation while compaction or model recovery runs.
    pub(crate) instruction_context_reason:
        std::sync::Mutex<lingxi_core::host::instructions::InstructionRefreshReason>,
    /// Optional host authority for the current first-party user identity.
    pub(crate) instruction_user_email_provider:
        Option<Arc<dyn crate::prompt::memory_block::InstructionUserEmailProvider>>,
    /// Test-only override for the two filesystem roots nested-memory discovery
    /// needs: `(home, managed_dir)`. `None` (production) resolves them exactly
    /// as `RealMemoryHierarchyProvider::load` does — `dirs::home_dir()` and
    /// `hierarchy::managed_path()`.
    ///
    /// Discovery probes `<home>/<config-dir>/rules` on every call, so without
    /// an override a test would read the developer's REAL user memory and its
    /// result would depend on the machine it ran on. Mirrors
    /// `StaticMemoryProvider`'s role for the eager block. Set via
    /// [`Self::with_nested_memory_roots`].
    pub(crate) nested_memory_roots: Option<(std::path::PathBuf, Option<std::path::PathBuf>)>,
    /// SKILLLIST.1 delta: skill names already emitted in a prior turn's
    /// `skill_listing` reminder. Turn-0 emits the FULL listing; later turns emit
    /// ONLY newly-appeared skills (mirrors TS `sentSkillNames` per-agent delta,
    /// attachments.ts:2607/2699). When no new skill appears,
    /// [`Self::skill_listing_reminder_message`] returns `None` (no reminder that
    /// turn). Process-/session-local, exactly like the TS module-scope map.
    pub(crate) sent_skill_names: Mutex<std::collections::HashSet<Vec<u16>>>,
    pub(crate) sent_skill_versions: Mutex<std::collections::HashMap<Vec<u16>, u64>>,
    /// Fences listing candidates prepared before a session reset, including a
    /// same-ID resume. Accepted candidates also compare their original set.
    pub(crate) listing_membership_generation: std::sync::atomic::AtomicU64,
    /// `plan_mode` attachment cadence (2.1.238 `X4T` @296525982 + `txl`
    /// @296558044). See [`PlanReminderCadence`].
    pub(crate) plan_reminder_cadence: Mutex<PlanReminderCadence>,
    /// `date_change` (cc `Cop`) per-session state. See [`DateChangeState`].
    pub(crate) date_change: std::sync::Mutex<DateChangeState>,
    /// `agent_listing_delta` delta: agent TYPES already announced in a prior
    /// turn's `agent_listing` reminder. Turn-0 (empty set) emits the FULL
    /// listing with the "Available agent types for the Agent tool:" header;
    /// later turns emit ONLY newly-added types with the "New agent types are now
    /// available…" header. 1:1 with TS's transcript-reconstructed `announced`
    /// set (attachments.ts:1524-1530) — kept in memory here (like
    /// [`Self::sent_skill_names`]) rather than rebuilt from prior deltas. When no
    /// new type appears, [`Self::agent_listing_reminder_message`] returns `None`.
    /// Updated when the current Agent catalog reminder is rendered.
    pub(crate) sent_agent_names: Mutex<std::collections::HashSet<String>>,
    /// The host supplies a selector which runs alongside the main request,
    /// or provides a preselected set for immediate delivery.
    pub(crate) memory_prefetch: Option<Arc<memory::prefetch::MemoryPrefetch>>,
    /// Only a continuation may consume a live selector result. A new user
    /// turn drops an unused handle before starting its own query.
    pub(crate) pending_memory_prefetch: Mutex<Option<memory::prefetch::PendingMemoryPrefetch>>,
    /// P0.1 surfacing dedup: paths already surfaced via the
    /// `relevant_memories` channel this session, so a memory surfaced once is
    /// never re-injected on a later turn within the AGENTS instruction cursor.
    /// (TS `loadedNestedMemoryPaths` / the prefetch's per-iteration consume
    /// guard). Distinct from [`Self::read_state_map`], which the SHARED dedup
    /// also consults so a file already loaded as a nested/conditional attachment
    /// (P3.2) is never double-injected here.
    pub(crate) surfaced_memory_paths: Mutex<std::collections::HashSet<std::path::PathBuf>>,
    /// EXPERIMENTAL_SKILL_SEARCH: the skill-discovery prefetcher, fired at turn
    /// start to select skills relevant to the turn query CONCURRENTLY with the
    /// main API call + tool execution (1:1 with claude-code's
    /// `startSkillDiscoveryPrefetch`, bundle fn `C1z`:
    /// `B=at1?.startSkillDiscoveryPrefetch(null,V,T)`). `None` when no prefetch is
    /// wired — then [`Self::start_skill_discovery_prefetch`] +
    /// [`Self::skill_discovery_reminder_message`] are strict no-ops, keeping the
    /// channel inert and the locked fixtures byte-identical. The LingXi gate is
    /// purely `skill_discovery_prefetch.is_some()` at the composition root,
    /// mirroring claude-code's `feature('EXPERIMENTAL_SKILL_SEARCH')` (default
    /// false). Wired (flag ON) via [`Self::with_skill_discovery_prefetch`].
    pub(crate) skill_discovery_prefetch: Option<Arc<skill::SkillDiscoveryPrefetch>>,
    /// EXPERIMENTAL_SKILL_SEARCH per-turn slot holding the in-flight prefetch
    /// handle armed by [`Self::start_skill_discovery_prefetch`] at turn start and
    /// consumed by [`Self::skill_discovery_reminder_message`] before snapshot
    /// assembly. `None` between turns / when no prefetch is wired. Mirrors
    /// [`Self::pending_memory_prefetch`].
    pub(crate) pending_skill_prefetch: Mutex<Option<skill::PendingSkillDiscoveryPrefetch>>,
    /// EXPERIMENTAL_SKILL_SEARCH surfacing dedup: skill NAMES already surfaced via
    /// the `skill_discovery` channel this session, so a skill surfaced once is
    /// never re-injected on a later turn. Analog of [`Self::sent_skill_names`] /
    /// [`Self::surfaced_memory_paths`], keyed on `name` (skill names are not
    /// files, so this does NOT consult `read_file_state`).
    pub(crate) surfaced_skill_names: Mutex<std::collections::HashSet<String>>,
    pub(crate) pending_step_reminders:
        std::sync::Mutex<Vec<super::pending_reminders::PendingReminder>>,
    pub(crate) consumed_reminders:
        Arc<std::sync::Mutex<super::consumed_reminders::ConsumedReminderState>>,
    pub(crate) consumed_reminder_persistence: Arc<Mutex<()>>,
    /// User-approved app Agent Profile applied additively to the next turn.
    pub(crate) app_agent_prompt_profile: std::sync::RwLock<Option<AppAgentPromptProfile>>,
    /// Optional carved-slate snapshot of the static prompt and inline tool
    /// descriptions. Dynamic system context remains live per request.
    pub(crate) prompt_snapshot: Mutex<Option<lingxi_core::host::PromptSnapshot>>,
    /// Metadata retained while a live memory change replaces an existing
    /// snapshot. A resumed session without a snapshot never creates one here.
    pub(crate) pending_memory_prompt_snapshot: Mutex<Option<lingxi_core::host::PromptSnapshot>>,
    /// A live memory change awaits a main request with a matching wire prefix,
    /// independently of whether static prompt snapshots are enabled.
    pub(crate) memory_prompt_dirty: std::sync::atomic::AtomicBool,
    /// Only the serialized main request captures this epoch; previews and
    /// prewarm cannot acknowledge a changed dynamic memory directory.
    pub(crate) memory_prompt_generation: std::sync::atomic::AtomicU64,
    pub(crate) main_memory_prompt_generation: std::sync::atomic::AtomicU64,
    pub(crate) memory_resume_prompt_checked: std::sync::atomic::AtomicBool,
    /// Typed additive source restored independently of a frozen prompt body.
    /// A route or bundle migration may discard that body while keeping this
    /// host-approved source; current configuration always has precedence.
    pub(crate) restored_append_system_prompt:
        std::sync::RwLock<Option<lingxi_core::types::utf16_json::Utf16JsonProjection>>,
    pub(super) frozen_prompt_source_vector: Mutex<Option<Arc<FrozenPromptSourceVector>>>,
    /// Admitted conversation epoch that produced the static snapshot and
    /// its rendering hint. Legacy transcripts belong to epoch zero.
    pub(crate) prompt_snapshot_epoch: Mutex<Option<u64>>,
    /// Exact source vector built with the current provider gate, held only
    /// between prompt rendering and the first request's snapshot capture.
    pub(crate) pending_prompt_source_vector:
        Mutex<Option<Vec<lingxi_llm_client::providers::anthropic::system_prompt::PromptText>>>,
    /// Latest raw prompt_snapshot routing hint, independently of the last
    /// valid static prefix. None on resume means announced routing.
    pub(crate) context_rendering_hint:
        Mutex<Option<lingxi_core::host::instructions::InstructionRendering>>,
    /// True while the mounted session came from resume. Missing snapshots on
    /// resumed sessions must remain missing rather than being created by the
    /// next turn.
    pub(crate) prompt_snapshot_resume: std::sync::atomic::AtomicBool,
}

impl PromptRuntime {
    /// Start a fresh outer Native query. Call once before admission; the
    /// StreamingTurnDriver's provider retries and tool continuations remain in
    /// this scope and therefore keep the exact current UPE IDs.
    pub(crate) fn begin_native_query(&self) {
        self.current_prompt_upe_attachment_ids
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clear();
    }

    pub(crate) fn record_current_prompt_upe_attachment_id(&self, id: MessageId) {
        self.current_prompt_upe_attachment_ids
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(id);
    }

    pub(crate) fn current_prompt_upe_attachment_ids(&self) -> std::collections::HashSet<MessageId> {
        self.current_prompt_upe_attachment_ids
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    pub(crate) fn new() -> Self {
        Self {
            auto_memory: None,
            auto_dream: None,
            background_memory_lifecycle: Mutex::new(()),
            memory_preferences_provider: None,
            memory_preferences: Mutex::new(None),
            host_environment_probes_disabled: false,
            turn_execution_metrics: std::sync::Mutex::new(TurnExecutionMetricsState::default()),
            suggestion_background: std::sync::Mutex::new(Default::default()),
            suggestion_cancel: std::sync::Mutex::new(None),
            suggestion: std::sync::Mutex::new(Default::default()),
            git_status_snapshot: Mutex::new(None),
            mod_prompt_sections: Mutex::new(ModPromptSectionCache::default()),
            mod_prompt_context: Mutex::new(ModPromptContextCache::default()),
            mod_prompt_attachments: Mutex::new(ModPromptAttachmentCache::default()),
            mod_persisted_attachments: Mutex::new(std::collections::HashMap::new()),
            current_prompt_upe_attachment_ids: std::sync::Mutex::new(
                std::collections::HashSet::new(),
            ),
            guarded_prompt_messages: Mutex::new(Vec::new()),
            mod_tool_descriptions: Mutex::new(ModToolDescribeCache::default()),
            mod_command_descriptions: Arc::new(Mutex::new(ModCommandDescribeCache::default())),
            current_prompt_id: Mutex::new(None),
            sdk_position: Default::default(),
            cli_session_name: Default::default(),
            cli_title_task: Default::default(),
            pending_prompt_id: Mutex::new(None),
            remote_ui_host: std::sync::RwLock::new(None),
            output_style_registry: None,
            native_settings_agent_context: lingxi_core::host::NativeSettingsAgentContext::Main,
            live_output_style: Mutex::new(None),
            live_response_language: Mutex::new(None),
            wire_tool_schema_cache: Mutex::new(None),
            deferred_tool_token_cache: Mutex::new(std::collections::HashMap::new()),
            silent_turn_reminder_marks: std::sync::Mutex::new(Vec::new()),
            silent_turn_message_timestamps: std::sync::Mutex::new(std::collections::HashMap::new()),
            silent_turn_reminder_timestamps: std::sync::Mutex::new(std::collections::HashMap::new()),
            pending_memory_updates: std::sync::Mutex::new(Vec::new()),
            tool_search_reminder_marks: std::sync::Mutex::new(Vec::new()),
            last_memory_scan_ms: std::sync::atomic::AtomicI64::new(
                tool_api::read_file_state::mtime_ms_floor(std::time::SystemTime::now()),
            ),
            new_diagnostics_source: None,
            current_turn_system_prompt: Mutex::new(None),
            read_state_map: tool_api::read_file_state::new_read_file_state_map(),
            task_notification_session: std::sync::Mutex::new(None),
            pending_task_notification_reminders: std::sync::Mutex::new(Vec::new()),
            pending_changed_file_reminders: std::sync::Mutex::new(Vec::new()),
            read_state_session: std::sync::Mutex::new(None),
            agent_instruction_owners: std::sync::Mutex::new(Default::default()),
            nested_memory_triggers: Arc::default(),
            skill_listing: None,
            async_hook_responses: None,
            task_notifications: None,
            task_lifecycle_relay: None,
            todo_reminder_tasks: None,
            instruction_context: Mutex::new(None),
            instruction_cache: Arc::new(
                lingxi_core::host::instruction_context_cache::InstructionContextCache::new(),
            ),
            instruction_context_key: std::sync::Mutex::new(None),
            instruction_context_origin: std::sync::Mutex::new(None),
            instruction_context_reason: std::sync::Mutex::new(
                lingxi_core::host::instructions::InstructionRefreshReason::SessionStart,
            ),
            instruction_user_email_provider: None,
            nested_memory_roots: None,
            sent_skill_names: Mutex::new(std::collections::HashSet::new()),
            sent_skill_versions: Default::default(),
            listing_membership_generation: std::sync::atomic::AtomicU64::new(0),
            plan_reminder_cadence: Mutex::new(PlanReminderCadence::default()),
            date_change: std::sync::Mutex::new(DateChangeState::default()),
            sent_agent_names: Mutex::new(std::collections::HashSet::new()),
            memory_prefetch: None,
            pending_memory_prefetch: Mutex::new(None),
            surfaced_memory_paths: Mutex::new(std::collections::HashSet::new()),
            skill_discovery_prefetch: None,
            pending_skill_prefetch: Mutex::new(None),
            surfaced_skill_names: Mutex::new(std::collections::HashSet::new()),
            pending_step_reminders: std::sync::Mutex::new(Vec::new()),
            consumed_reminders: Arc::new(std::sync::Mutex::new(Default::default())),
            consumed_reminder_persistence: Arc::new(Mutex::new(())),
            app_agent_prompt_profile: std::sync::RwLock::new(None),
            prompt_snapshot: Mutex::new(None),
            pending_memory_prompt_snapshot: Mutex::new(None),
            memory_prompt_dirty: std::sync::atomic::AtomicBool::new(false),
            memory_prompt_generation: std::sync::atomic::AtomicU64::new(0),
            main_memory_prompt_generation: std::sync::atomic::AtomicU64::new(0),
            memory_resume_prompt_checked: std::sync::atomic::AtomicBool::new(false),
            restored_append_system_prompt: std::sync::RwLock::new(None),
            frozen_prompt_source_vector: Mutex::new(None),
            prompt_snapshot_epoch: Mutex::new(None),
            pending_prompt_source_vector: Mutex::new(None),
            context_rendering_hint: Mutex::new(None),
            prompt_snapshot_resume: std::sync::atomic::AtomicBool::new(false),
        }
    }

    pub(crate) fn new_with_response_language(
        language: Option<lingxi_core::types::utf16_json::Utf16JsonProjection>,
    ) -> Self {
        let mut runtime = Self::new();
        runtime.live_response_language = Mutex::new(language);
        runtime
    }

    pub(crate) async fn remember_guarded_prompt_message(
        &self,
        message_id: MessageId,
        guard: Arc<dyn hooks::attachment::HookPublicationGuard>,
    ) {
        // Keep even a now-stale guard: the matching history row may have
        // crossed an admitted durable commit just before reset. The final
        // request-admission filter drops that ID, while clearing it here would
        // let the committed row enter a later Main request unguarded.
        let mut pending = self.guarded_prompt_messages.lock().await;
        if !pending.iter().any(|(id, _)| *id == message_id) {
            pending.push((message_id, guard));
        }
    }

    pub(crate) async fn guarded_prompt_message_guard(
        &self,
        message_id: MessageId,
    ) -> Option<Arc<dyn hooks::attachment::HookPublicationGuard>> {
        self.guarded_prompt_messages
            .lock()
            .await
            .iter()
            .find(|(id, _)| *id == message_id)
            .map(|(_, guard)| Arc::clone(guard))
    }

    pub(crate) async fn take_guarded_prompt_message_guards(
        &self,
    ) -> Vec<(MessageId, Arc<dyn hooks::attachment::HookPublicationGuard>)> {
        std::mem::take(&mut *self.guarded_prompt_messages.lock().await)
    }

    /// Clear the prompt-owned read registry at its original session-reset stage.
    pub(crate) fn reset_read_state(&self) {
        self.agent_instruction_owners
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clear();
        self.nested_memory_triggers.reset_for_session();
        self.pending_changed_file_reminders
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clear();
        self.read_state_map
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .reset_for_session();
    }

    pub(crate) fn bind_read_state_session(&self, session_id: SessionId) {
        *self
            .read_state_session
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(session_id);
    }

    /// A hot reconstruction of the same session invalidates cached reads but
    /// cannot erase its clipping fence. A different identity starts fresh.
    pub(crate) fn prepare_read_state_restore(&self, session_id: SessionId) {
        let mut owner = self
            .read_state_session
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut state = self
            .read_state_map
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if owner.is_some_and(|owner| owner != session_id) {
            self.pending_changed_file_reminders
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clear();
            state.reset_for_session();
        } else {
            state.drain().for_each(drop);
        }
        *owner = Some(session_id);
    }

    /// Prepare prompt-owned conversation state before session activation.
    /// Gv authority and its date/cursor are retired only in the synchronous
    /// activation commit while the current session identity is locked.
    pub(crate) fn install_silent_clocks(
        &self,
        clocks: crate::prompt::silent_turn::RestoredSilentClocks,
    ) {
        *self
            .silent_turn_message_timestamps
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = clocks.message_timestamps;
        *self
            .silent_turn_reminder_marks
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = clocks.reminder_marks;
        *self
            .silent_turn_reminder_timestamps
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = clocks.reminder_timestamps;
    }

    pub(crate) async fn prepare_session_scoped_reset(&self) {
        self.listing_membership_generation
            .fetch_add(1, std::sync::atomic::Ordering::AcqRel);
        self.pending_step_reminders
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clear();
        *self.git_status_snapshot.lock().await = None;
        let mut sections = self.mod_prompt_sections.lock().await;
        sections.generation = sections.generation.wrapping_add(1);
        sections.context = None;
        sections.answers.clear();
        drop(sections);
        self.invalidate_mod_prompt_context().await;
        self.invalidate_mod_prompt_attachments().await;
        self.mod_persisted_attachments.lock().await.clear();
        self.guarded_prompt_messages.lock().await.clear();
        self.invalidate_mod_tool_descriptions().await;
        self.invalidate_mod_command_descriptions().await;
        *self.current_prompt_id.lock().await = None;
        *self
            .sdk_position
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Default::default();
        *self.pending_prompt_id.lock().await = None;
        self.silent_turn_reminder_marks
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clear();
        self.silent_turn_message_timestamps
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clear();
        self.silent_turn_reminder_timestamps
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clear();
        self.pending_memory_updates
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clear();
        self.tool_search_reminder_marks
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clear();
        self.last_memory_scan_ms.store(
            tool_api::read_file_state::mtime_ms_floor(std::time::SystemTime::now()),
            std::sync::atomic::Ordering::Relaxed,
        );
        self.sent_skill_names.lock().await.clear();
        self.sent_skill_versions.lock().await.clear();
        self.sent_agent_names.lock().await.clear();
        self.surfaced_memory_paths.lock().await.clear();
        if let Some(prefetch) = &self.memory_prefetch {
            prefetch.reset_replay();
        }
        self.surfaced_skill_names.lock().await.clear();
        *self.plan_reminder_cadence.lock().await = PlanReminderCadence::default();
        *self.current_turn_system_prompt.lock().await = None;
        *self.pending_memory_prefetch.lock().await = None;
        *self.pending_skill_prefetch.lock().await = None;
        *self.pending_prompt_source_vector.lock().await = None;
        *self.pending_memory_prompt_snapshot.lock().await = None;
        self.memory_prompt_dirty
            .store(false, std::sync::atomic::Ordering::Release);
        self.memory_prompt_generation
            .fetch_add(1, std::sync::atomic::Ordering::AcqRel);
        self.main_memory_prompt_generation
            .store(0, std::sync::atomic::Ordering::Release);
        self.memory_resume_prompt_checked
            .store(false, std::sync::atomic::Ordering::Release);
        *self.prompt_snapshot.lock().await = None;
        self.restore_prompt_snapshot_append_source(None);
        *self.frozen_prompt_source_vector.lock().await = None;
        *self.prompt_snapshot_epoch.lock().await = None;
        *self.context_rendering_hint.lock().await = None;
        self.prompt_snapshot_resume
            .store(false, std::sync::atomic::Ordering::Release);
    }

    pub(crate) fn restore_prompt_snapshot_append_source(
        &self,
        snapshot: Option<&lingxi_core::host::PromptSnapshot>,
    ) {
        *self
            .restored_append_system_prompt
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) =
            snapshot.and_then(|snapshot| snapshot.append_system_prompt.clone());
    }
    /// Retire the root's Gv/qb authority beside publication of the new session
    /// identity. The caller holds both the session and instruction cursor
    /// guards; this method does not await or cancel original build waiters.
    pub(crate) fn commit_instruction_session_reset(
        &self,
        cursor: &mut Option<lingxi_core::host::instructions::InstructionContext>,
    ) {
        self.agent_instruction_owners
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clear();
        self.nested_memory_triggers.reset_for_session();
        self.instruction_cache.reset_session_context();
        *self
            .instruction_context_origin
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
        *self
            .instruction_context_key
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
        *self
            .instruction_context_reason
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) =
            lingxi_core::host::instructions::InstructionRefreshReason::SessionStart;
        *self
            .date_change
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = DateChangeState::default();
        *cursor = None;
    }

    pub(crate) async fn invalidate_mod_prompt_context(&self) {
        let mut cache = self.mod_prompt_context.lock().await;
        cache.generation = cache.generation.wrapping_add(1);
        cache.context = None;
        cache.resolved = None;
        cache.instruction_load = None;
    }

    pub(crate) async fn invalidate_mod_prompt_attachments(&self) {
        let mut cache = self.mod_prompt_attachments.lock().await;
        cache.generation = cache.generation.wrapping_add(1);
        cache.answers.clear();
    }

    pub(crate) async fn invalidate_mod_tool_descriptions(&self) {
        let mut cache = self.mod_tool_descriptions.lock().await;
        cache.generation = cache.generation.wrapping_add(1);
        cache.answers.clear();
    }

    pub(crate) async fn invalidate_mod_command_descriptions(&self) {
        let mut cache = self.mod_command_descriptions.lock().await;
        cache.generation = cache.generation.wrapping_add(1);
        cache.answers.clear();
    }
}

#[cfg(test)]
mod prompt_runtime_tests {
    use super::*;

    #[tokio::test]
    async fn session_reset_clears_every_prompt_owned_conversation_state() {
        let runtime = PromptRuntime::new();
        *runtime.git_status_snapshot.lock().await = Some(GitStatusSnapshot {
            probe: None,
            block: Some("old git status".to_string()),
        });
        *runtime.current_prompt_id.lock().await = Some("old-prompt".to_string());
        *runtime.pending_prompt_id.lock().await = Some("reserved-prompt".to_string());
        runtime.mod_prompt_sections.lock().await.answers.insert(
            "memory".encode_utf16().collect(),
            (
                Some("old input".encode_utf16().collect()),
                Some(
                    lingxi_llm_client::providers::anthropic::system_prompt::PromptText::from_string(
                        "old answer",
                    ),
                ),
            ),
        );
        runtime.mod_prompt_context.lock().await.resolved = Some(
            lingxi_core::types::utf16_json::Utf16JsonProjection::from_serde_value(
                &serde_json::json!({"blocks": [{"name":"old","text":"answer"}]}),
            )
            .unwrap(),
        );
        runtime
            .silent_turn_reminder_marks
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(3);
        runtime
            .pending_memory_updates
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(crate::prompt::memory_update::PendingMemoryUpdate {
                source: crate::prompt::memory_update::MemoryUpdateSource::Dream,
                summary: "old memory update".into(),
            });
        runtime
            .tool_search_reminder_marks
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(5);
        runtime
            .last_memory_scan_ms
            .store(0, std::sync::atomic::Ordering::Relaxed);
        runtime
            .plan_reminder_cadence
            .lock()
            .await
            .attachments_emitted = 4;
        runtime
            .date_change
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .delivered_date = Some("2026-08-24".to_string());
        *runtime.prompt_snapshot.lock().await = Some(lingxi_core::host::PromptSnapshot {
            system_prompt: vec!["stale".to_string()],
            ..Default::default()
        });
        runtime
            .prompt_snapshot_resume
            .store(true, std::sync::atomic::Ordering::Release);

        runtime.prepare_session_scoped_reset().await;
        runtime.commit_instruction_session_reset(&mut *runtime.instruction_context.lock().await);

        assert!(runtime.git_status_snapshot.lock().await.is_none());
        assert!(runtime.current_prompt_id.lock().await.is_none());
        assert!(runtime.pending_prompt_id.lock().await.is_none());
        assert!(runtime.mod_prompt_sections.lock().await.answers.is_empty());
        assert!(runtime.mod_prompt_context.lock().await.resolved.is_none());
        assert!(runtime
            .silent_turn_reminder_marks
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .is_empty());
        assert!(runtime
            .pending_memory_updates
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .is_empty());
        assert!(runtime
            .tool_search_reminder_marks
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .is_empty());
        assert!(
            runtime
                .last_memory_scan_ms
                .load(std::sync::atomic::Ordering::Relaxed)
                > 0
        );
        assert_eq!(
            runtime
                .plan_reminder_cadence
                .lock()
                .await
                .attachments_emitted,
            0
        );
        assert!(runtime
            .date_change
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .delivered_date
            .is_none());
        assert!(runtime.prompt_snapshot.lock().await.is_none());
        assert!(!runtime
            .prompt_snapshot_resume
            .load(std::sync::atomic::Ordering::Acquire));
    }
}

/// State shared by manual/reactive compaction and token accounting.
pub(crate) struct CompactionRuntime {
    pub(crate) external_input_protected: std::sync::atomic::AtomicBool,
    /// Compaction engine (M3-05) wired by `with_compaction`. `None` when
    /// not configured — `force_compact` then falls back to the legacy
    /// no-op semantics. The CLI binary (M6-08 init.rs) always populates
    /// this. (M6-08)
    pub(crate) compaction: Option<Arc<compaction::CompactionOrchestrator>>,
    /// Per-conversation autocompact circuit-breaker tracking (In-Loop
    /// Compaction Batch 4). Threaded into
    /// [`compaction::CompactionOrchestrator::process_iteration_tracked`] by
    /// the proactive pre-call trigger (`maybe_compact_before_call`) and the
    /// reactive 413 fallback so the consecutive-failure circuit breaker
    /// (`autoCompact.ts:260-265`) survives across turns. Mirrors the
    /// `autoCompactTracking` object TS threads through `autoCompactIfNeeded`
    /// (`autoCompact.ts:241-351`). A `tokio::sync::Mutex` because the trigger
    /// fires inside `async` turn drivers; uncontended in practice (only the
    /// in-flight turn touches it). Default = zero consecutive failures.
    pub(crate) compaction_tracking: Mutex<compaction::AutoCompactTrackingState>,
    /// Running `compactMetadata.cumulativeDroppedTokens` value for this live
    /// session. Claude derives it from prior compact-boundary metadata; the
    /// protocol history intentionally projects that metadata out, so the
    /// orchestrator keeps the equivalent scalar directly.
    pub(crate) compaction_cumulative_dropped_tokens: std::sync::atomic::AtomicU64,
    /// The last API response's total *input* token count
    /// (`input_tokens + cache_read_input_tokens + cache_creation_input_tokens`),
    /// recorded by both turn drivers after every successful call. This is the
    /// Rust seam for claude-code's `Xtt(messages)` last-usage snapshot
    /// (`bin/claude.exe` offset 197212071): the fixed-prefix overflow guard
    /// `a3p` (`compaction::compaction_prefix_overflow`) needs the immovable
    /// prefix = `totalInput − messagesEstimate`, and `protocol` carries no
    /// per-message `usage` object to recover it from, so the orchestrator caches
    /// the most recent call's input total here. `0` until the first successful
    /// call — the prefix guard is then a strict no-op (prefix `0 ≤ threshold`).
    pub(crate) last_response_input_tokens: std::sync::atomic::AtomicU64,
    /// The last API response's OUTPUT token count, recorded alongside
    /// [`Self::last_response_input_tokens`] by
    /// [`Self::record_response_input_tokens`].
    ///
    /// This is the output half of the last API-usage snapshot. The reminder's
    /// model-context snapshot below has a separate compaction lifetime.
    /// `0` until the first successful call.
    pub(crate) last_response_output_tokens: std::sync::atomic::AtomicU64,
    /// Last assistant usage in the current model context (`u4` in 2.1.286).
    /// Compaction zeroes this reminder-only snapshot while the API accounting
    /// and prefix-overflow snapshots above retain their own lifetimes.
    pub(crate) total_tokens_reminder_usage: std::sync::atomic::AtomicU64,
    /// `Z3f` (2.1.238 @292021xxx) — the per-agent padded-countdown ledger
    /// behind the `total_tokens_reminder`. Keyed by agent id (`"main"` for this
    /// orchestrator, which is always depth-0). A `std::sync::Mutex` because the
    /// reminder is computed inside the async turn drivers but never held across
    /// an await.
    pub(crate) total_tokens_ledger:
        std::sync::Mutex<crate::prompt::total_tokens::TotalTokensLedger>,
    /// Shared output-token pool backing a workflow script's `budget.spent()`.
    /// Every successful main-loop API response adds its output tokens here (in
    /// [`Self::record_response_input_tokens`]); a launched `LocalWorkflowHandler`
    /// is handed this same `Arc` so its subagents add theirs too. `budget.spent()`
    /// then reads the union — the main loop plus every workflow — matching
    /// claude-code's shared per-turn pool (cumulative over the session; exact for
    /// the dominant single-directive case).
    pub(crate) output_token_pool: Arc<std::sync::atomic::AtomicU64>,
    /// Turn-start output baseline (claude-code `xtr`, set by `UAc(e)` each turn):
    /// the cumulative [`Self::output_token_pool`] value captured at the START of
    /// the current turn. A launched workflow's `budget.spent()` reads
    /// `pool - baseline` = `getTurnSpent()` (output spent THIS turn), so prior
    /// turns' output is excluded. Updated by each turn driver as its per-turn
    /// token counter resets to 0.
    pub(crate) turn_start_output_baseline: Arc<std::sync::atomic::AtomicU64>,
    /// claude-code `D = Date.now()` — stamped at the top of the query generator
    /// (`Nfr`, `src_163219561.js` @163219699) and read by the analytics events
    /// that fire from its `finally`: `tengu_stop_hook_error`'s `duration` and
    /// `tengu_goal_evaluated`'s `durationMs` are both `Date.now() - D`, i.e. the
    /// elapsed time of the WHOLE query up to that point — not of the stop-hook
    /// dispatch or the goal evaluation. Stamped at the same three query entry
    /// points as [`Self::turn_start_output_baseline`].
    pub(crate) query_started_at: Arc<std::sync::Mutex<std::time::Instant>>,
    /// P1 session-memory standalone trigger (§6.5). `None` = inert (no caller
    /// wires it). When wired (via [`Self::with_session_memory`]) AND the
    /// extractor's threshold is crossed, [`Self::maybe_extract_session_memory`]
    /// background-forks a distillation at turn start and writes the per-session
    /// memory file the next session re-loads through the Session-tier memdir scan.
    pub(crate) session_memory: Option<Arc<SessionMemoryHandle>>,
}

impl CompactionRuntime {
    pub(crate) fn new() -> Self {
        Self {
            compaction: None,
            external_input_protected: std::sync::atomic::AtomicBool::new(false),
            compaction_tracking: Mutex::new(compaction::AutoCompactTrackingState::default()),
            compaction_cumulative_dropped_tokens: std::sync::atomic::AtomicU64::new(0),
            last_response_input_tokens: std::sync::atomic::AtomicU64::new(0),
            last_response_output_tokens: std::sync::atomic::AtomicU64::new(0),
            total_tokens_reminder_usage: std::sync::atomic::AtomicU64::new(0),
            total_tokens_ledger: std::sync::Mutex::new(
                crate::prompt::total_tokens::TotalTokensLedger::default(),
            ),
            output_token_pool: Arc::new(std::sync::atomic::AtomicU64::new(0)),
            turn_start_output_baseline: Arc::new(std::sync::atomic::AtomicU64::new(0)),
            query_started_at: Arc::new(std::sync::Mutex::new(std::time::Instant::now())),
            session_memory: None,
        }
    }

    /// Reset compaction engines before model accounting, matching legacy order.
    pub(crate) async fn reset_context_collapse_and_session_memory(&self) {
        if let Some(compactor) = self.compaction.as_ref() {
            let _ = compactor.context_collapse.reset("session_boundary");
        }
        self.reset_session_memory().await;
    }

    /// Fence pending legacy extraction before disabling or changing stores.
    pub(crate) async fn reset_session_memory(&self) {
        if let Some(handle) = self.session_memory.as_ref() {
            let mut extractor = handle.extractor.lock().await;
            handle
                .generation
                .fetch_add(1, std::sync::atomic::Ordering::AcqRel);
            extractor.reset();
        }
    }

    /// Carry the full prior context usage into the padded countdown before an
    /// automatic compact, PTL recovery or clear. The oracle ledger belongs to
    /// the root session object, which survives hot resume and clear; it is not
    /// reset with the API counters, and does not use the compact token estimate.
    pub(crate) fn roll_over_total_tokens_context(&self) {
        use crate::prompt::total_tokens::{resolve_mode, TotalTokensMode};
        if resolve_mode(None) != TotalTokensMode::PaddedCountdown {
            return;
        }
        let used = i64::try_from(
            self.total_tokens_reminder_usage
                .load(std::sync::atomic::Ordering::Relaxed),
        )
        .unwrap_or(i64::MAX);
        self.total_tokens_ledger
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .roll_over_context("main", used);
    }

    /// Clear token counters after model accounting and before refusal state.
    pub(crate) fn reset_token_accounting(&self) {
        self.last_response_input_tokens
            .store(0, std::sync::atomic::Ordering::Relaxed);
        self.last_response_output_tokens
            .store(0, std::sync::atomic::Ordering::Relaxed);
        self.total_tokens_reminder_usage
            .store(0, std::sync::atomic::Ordering::Relaxed);
        self.output_token_pool
            .store(0, std::sync::atomic::Ordering::Relaxed);
        self.turn_start_output_baseline
            .store(0, std::sync::atomic::Ordering::Relaxed);
    }
}

#[cfg(test)]
#[path = "tests/context_announcements_tests.rs"]
mod context_announcements_tests;
#[cfg(test)]
#[path = "date_change_cache_tests.rs"]
mod date_change_cache_tests;
#[cfg(test)]
#[path = "tests/instruction_cache_race_tests.rs"]
mod instruction_cache_race_tests;
#[cfg(test)]
#[path = "tests/instruction_cache_tests.rs"]
mod instruction_cache_tests;
#[cfg(test)]
#[path = "tests/total_tokens_lifecycle_tests.rs"]
mod total_tokens_lifecycle_tests;

/// State owned by lifecycle hooks, goal checks, and main-thread agents.
pub(crate) struct LifecycleRuntime {
    pub(crate) goal_turn_started_at: std::sync::Mutex<std::time::SystemTime>,
    /// Serializes goal state and its ordered metadata publication. External
    /// evaluators, usage providers and analytics run outside this guard.
    pub(crate) goal_transition: tokio::sync::Mutex<()>,
    pub(crate) mod_session_jobs: ModSessionJobLifetime,
    pub(crate) goal_proposal: super::goal_proposal_impl::GoalProposalRuntime,
    pub(crate) goal_retry: std::sync::Mutex<super::goal_retry_impl::GoalRetryState>,
    pub(crate) goal_retry_owner: std::sync::OnceLock<std::sync::Weak<ConversationOrchestrator>>,
    /// Parent cancellation/commit scope shared by every streaming executor in
    /// this mounted session. Normal iteration drop preserves async-hook work;
    /// clear, hot resume, and orchestrator teardown retire this scope.
    pub(crate) session_tool_hook_generation: SessionToolHookGeneration,
    /// Hook registry (M5-06). `None` when not wired — `list_hooks` then
    /// returns `vec![]`. The CLI binary populates from settings + plugin
    /// sources at startup.
    pub(crate) hook_registry: Option<Arc<tokio::sync::RwLock<hooks::HookRegistry>>>,
    /// Subagent catalog (M6-07). `None` when not wired — `list_agents`
    /// then returns `vec![]`. The CLI binary populates from
    /// `~/.lingxi/agents/` + project `.lingxi/agents/`.
    pub(crate) agent_catalog: Option<Arc<tokio::sync::RwLock<Vec<agent::AgentDefinition>>>>,
    /// Main-thread agent adopted via `--agent` (claude-code
    /// `Pt.mainThreadAgentType` / `mainThreadAgentDefinition`, read per query
    /// through `MB()`). `Some` once the composition root resolves `--agent` to a
    /// catalog hit and calls [`Self::set_main_thread_agent`]; `None` otherwise.
    /// Interior-mutable because the binary applies the agent to live session
    /// state AFTER the REPL is constructed — the flag is resolved against the
    /// FINAL catalog (dir + `--agents` + plugin agents) once the orchestrator is
    /// already `Arc`-wrapped. Consumed by [`Self::effective_system_prompt`] (the
    /// agent's prompt becomes the main-loop system prompt, `--system-prompt`
    /// still winning), [`Self::build_wire_tools`] (its `tools:` / `disallowedTools`
    /// frontmatter narrows the advertised tool pool, claude `HJ(agentDef,to,!1,!0)`),
    /// and [`Self::lifecycle_hook_ctx`] (its `agentType` rides every main-thread
    /// lifecycle hook payload, claude-code `wf`/`MVe` `?? MB()`). The agent's
    /// `model` is applied eagerly to the session by [`Self::set_main_thread_agent`],
    /// not stored here.
    pub(crate) main_thread_agent: tokio::sync::RwLock<Option<MainThreadAgentState>>,
    /// Registry bucket that owns the active main-thread agent's frontmatter
    /// hooks. Unlike subagent buckets this normally lives for the session, but
    /// hot resume must replace it so hooks from the previous session cannot
    /// leak into the resumed one.
    pub(crate) main_thread_agent_hook_id: Mutex<Option<lingxi_core::types::AgentId>>,
    /// REM-09 goal check-in deferral bookkeeping (`deferredSince` /
    /// `checkinCount` / `lastDeferralPassAt` on the oracle's `activeGoal`).
    /// Session-scoped and deliberately not persisted on
    /// `lingxi_core::session::ActiveGoalState`.
    pub(crate) goal_checkin: Arc<std::sync::Mutex<crate::prompt::goal_checkin::GoalDeferralState>>,
    /// Idle background timer for `/goal` check-ins. Armed only while a goal is
    /// actively deferred by background work and canceled as soon as that
    /// stretch ends.
    pub(crate) goal_checkin_idle_task: std::sync::Mutex<Option<tokio::task::JoinHandle<()>>>,
    /// Whether the idle goal-checkin loop is currently live.
    pub(crate) goal_checkin_idle_running: Arc<std::sync::atomic::AtomicBool>,
    /// Monotonic generation for idle-loop ownership; prevents a canceled/exiting
    /// older loop from clearing the running bit for a newer loop.
    pub(crate) goal_checkin_idle_generation: Arc<std::sync::atomic::AtomicU64>,
    /// Source of the `Stop` / `SubagentStop` hook `background_tasks` +
    /// `session_crons` snapshot (claude-code `Lic(taskRegistry.all())` /
    /// `Mic()`). Consulted ONLY at the `Stop` / `SubagentStop` firings (claude's
    /// `s` = tool-use-context gate), so other lifecycle hooks omit both keys.
    /// `None` ⇒ both fields stay `None` and the keys are omitted — keeping
    /// no-registry builds byte-identical. Wired at the desktop composition root
    /// from the live `TaskRegistry` + cron file.
    pub(crate) stop_hook_snapshot:
        Option<Arc<dyn crate::stop_hook_snapshot::StopHookSnapshotProvider>>,
    /// Best-effort startup Responses WebSocket prewarm task.
    ///
    /// Lifecycle operations abort this before clearing or exiting the session so
    /// a stale prewarm cannot later seed `previous_response_id`. Host shutdown
    /// closes admission and joins all replaced or aborted generations.
    pub(crate) startup_responses_websocket_prewarm:
        super::model_impl::startup_prewarm::StartupPrewarm,
    /// Weak self-link installed after a production builder wraps the
    /// orchestrator in `Arc`. It lets clear/resume transfer their commit to an
    /// owned task without creating a reference cycle.
    pub(crate) session_switch_owner: std::sync::OnceLock<std::sync::Weak<ConversationOrchestrator>>,
    /// Counts session-switch work from pre-I/O admission through post-commit
    /// host presence binding so shutdown can close admission and drain it.
    pub(crate) session_switch_supervisor: Arc<SessionSwitchSupervisor>,
    /// Optional process-host binding invoked from the owned commit itself.
    pub(crate) session_activation_observer: Option<Arc<dyn SessionActivationObserver>>,
}

impl LifecycleRuntime {
    pub(crate) fn new() -> Self {
        Self {
            goal_transition: tokio::sync::Mutex::new(()),
            goal_turn_started_at: std::sync::Mutex::new(std::time::SystemTime::now()),
            mod_session_jobs: ModSessionJobLifetime::new(),
            hook_registry: None,
            agent_catalog: None,
            main_thread_agent: tokio::sync::RwLock::new(None),
            main_thread_agent_hook_id: Mutex::new(None),
            goal_retry: std::sync::Mutex::new(super::goal_retry_impl::GoalRetryState::default()),
            goal_retry_owner: std::sync::OnceLock::new(),
            goal_proposal: super::goal_proposal_impl::GoalProposalRuntime::default(),
            session_tool_hook_generation: SessionToolHookGeneration::new(),
            goal_checkin: Arc::new(std::sync::Mutex::new(
                crate::prompt::goal_checkin::GoalDeferralState::default(),
            )),
            goal_checkin_idle_task: std::sync::Mutex::new(None),
            goal_checkin_idle_running: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            goal_checkin_idle_generation: Arc::new(std::sync::atomic::AtomicU64::new(0)),
            stop_hook_snapshot: None,
            startup_responses_websocket_prewarm: Default::default(),
            session_switch_owner: std::sync::OnceLock::new(),
            session_switch_supervisor: SessionSwitchSupervisor::new(),
            session_activation_observer: None,
        }
    }
}

#[cfg(test)]
mod session_tool_hook_generation_tests {
    use super::*;
    use hooks::attachment::HookPublicationGuard;

    #[tokio::test]
    async fn reset_cancels_before_waiting_for_admitted_session_commit() {
        let owner = SessionToolHookGeneration::new();
        let (old_root, old_commit_lock) = owner.current();
        let old_child = old_root.child_token();
        let commit_started = Arc::new(tokio::sync::Notify::new());
        let release_commit = Arc::new(tokio::sync::Notify::new());
        let fence = crate::autonomous_tool_scheduler::ToolDispatchPublicationFence::new(
            old_child.clone(),
            Arc::clone(&old_commit_lock),
        );
        let commit_started_task = Arc::clone(&commit_started);
        let release_commit_task = Arc::clone(&release_commit);
        let admitted_commit = tokio::spawn(async move {
            HookPublicationGuard::commit_if_current(
                &fence,
                Box::pin(async move {
                    commit_started_task.notify_one();
                    release_commit_task.notified().await;
                }),
            )
            .await
        });
        tokio::time::timeout(std::time::Duration::from_secs(1), commit_started.notified())
            .await
            .expect("commit lease enters its durable mutation under the session lock");

        let reset_owner = Arc::new(owner);
        let reset_owner_task = Arc::clone(&reset_owner);
        let reset = tokio::spawn(async move { reset_owner_task.reset().await });
        tokio::time::timeout(std::time::Duration::from_secs(1), old_root.cancelled())
            .await
            .expect("session reset invalidates the previous root immediately");
        assert!(old_child.is_cancelled());
        assert!(
            !reset.is_finished(),
            "reset waits for durable work admitted under the old session lease"
        );

        release_commit.notify_one();
        assert!(admitted_commit.await.expect("commit task joins"));
        tokio::time::timeout(std::time::Duration::from_secs(1), reset)
            .await
            .expect("reset completes after the admitted commit releases")
            .expect("reset task completes");
        let (new_root, new_commit_lock) = reset_owner.current();
        assert!(!new_root.is_cancelled());
        assert!(!Arc::ptr_eq(&old_commit_lock, &new_commit_lock));
    }

    #[test]
    fn lifecycle_owner_drop_cancels_the_session_hook_scope() {
        let owner = SessionToolHookGeneration::new();
        let (root, _) = owner.current();
        drop(owner);
        assert!(root.is_cancelled());
    }
}

/// Prepared host authority for a hot session switch. Construction may hydrate,
/// import, and claim storage, but neither cost nor transcript state becomes
/// active until the owned orchestrator commit consumes this token.
pub struct PreparedSessionSwitch {
    cost: cost::PreparedCostSession,
    transcript_lock: Option<Arc<session::jsonl::DurableTranscriptWriter>>,
    on_activated: Option<Box<dyn FnOnce() + Send>>,
}

impl PreparedSessionSwitch {
    /// Join a validated cost entry with the transcript transaction rooted at
    /// the same canonical session-state directory.
    #[must_use]
    pub fn new(
        cost: cost::PreparedCostSession,
        transcript_lock: Option<Arc<session::jsonl::DurableTranscriptWriter>>,
    ) -> Self {
        Self {
            cost,
            transcript_lock,
            on_activated: None,
        }
    }

    /// Schedule host maintenance only after the old cost/output views have
    /// been released and the new conversation identity has been committed.
    #[must_use]
    pub fn with_on_activated(mut self, callback: impl FnOnce() + Send + 'static) -> Self {
        self.on_activated = Some(Box::new(callback));
        self
    }

    pub(crate) fn into_parts(
        self,
    ) -> (
        cost::PreparedCostSession,
        Option<Arc<session::jsonl::DurableTranscriptWriter>>,
        Option<Box<dyn FnOnce() + Send>>,
    ) {
        (self.cost, self.transcript_lock, self.on_activated)
    }
}

/// Host-owned durable session preparer used by clear/resume before the
/// orchestrator publishes a replacement conversation identity. The host keeps
/// the exact coordinator/lease for every live session; this seam returns a
/// non-active token so caller cancellation leaves the old session coherent.
#[async_trait::async_trait]
pub trait CostSessionSwitcher: Send + Sync {
    /// Hydrate/claim `session_id` without changing the active tracker/writer.
    async fn prepare_session(
        &self,
        tracker: Arc<cost::CostTracker>,
        session_id: lingxi_core::types::SessionId,
    ) -> Result<PreparedSessionSwitch, cost::CostPersistError>;
}

/// Host callback run by the owned session-switch commit after conversation,
/// cost, and transcript identities have moved together. Failure is post-commit:
/// it is surfaced as a warning and must never roll the session back.
#[async_trait::async_trait]
pub trait SessionActivationObserver: Send + Sync {
    /// Rebind process-scoped discovery/inbox state to the committed identity.
    async fn session_activated(
        &self,
        previous: lingxi_core::types::SessionId,
        current: lingxi_core::types::SessionId,
    ) -> Result<(), String>;
}

#[derive(Default)]
struct SessionSwitchSupervisorState {
    closing: bool,
    active: usize,
    errors: Vec<String>,
}

/// Admission and completion fence for owned clear/resume commits. A claim is
/// registered synchronously before the first switch await and moves into the
/// detached owner, closing the caller-drop gap without retaining task handles.
pub(crate) struct SessionSwitchSupervisor {
    state: std::sync::Mutex<SessionSwitchSupervisorState>,
    changed: tokio::sync::Notify,
    #[cfg(test)]
    wait_hook: std::sync::Mutex<Option<Arc<SessionSwitchWaitHook>>>,
}

#[cfg(test)]
pub(crate) struct SessionSwitchWaitHook {
    pub(crate) checked_active: tokio::sync::Notify,
    pub(crate) resume_wait: tokio::sync::Notify,
}

#[cfg(test)]
impl SessionSwitchWaitHook {
    pub(crate) fn new() -> Arc<Self> {
        Arc::new(Self {
            checked_active: tokio::sync::Notify::new(),
            resume_wait: tokio::sync::Notify::new(),
        })
    }
}

impl SessionSwitchSupervisor {
    pub(crate) fn new() -> Arc<Self> {
        Arc::new(Self {
            state: std::sync::Mutex::new(SessionSwitchSupervisorState::default()),
            changed: tokio::sync::Notify::new(),
            #[cfg(test)]
            wait_hook: std::sync::Mutex::new(None),
        })
    }

    #[cfg(test)]
    pub(crate) fn set_wait_hook(&self, hook: Arc<SessionSwitchWaitHook>) {
        *self
            .wait_hook
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(hook);
    }

    pub(crate) fn claim(self: &Arc<Self>) -> Result<SessionSwitchClaim, String> {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if state.closing {
            return Err("session lifecycle is shutting down".into());
        }
        state.active = state
            .active
            .checked_add(1)
            .ok_or_else(|| "too many concurrent session-switch ownership claims".to_string())?;
        Ok(SessionSwitchClaim {
            supervisor: self.clone(),
            completed: false,
        })
    }

    pub(crate) async fn close_and_drain(&self) -> Vec<String> {
        {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            state.closing = true;
        }
        loop {
            let changed = self.changed.notified();
            tokio::pin!(changed);
            changed.as_mut().enable();
            let active = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .active;
            if active == 0 {
                break;
            }
            #[cfg(test)]
            let wait_hook = self
                .wait_hook
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .take();
            #[cfg(test)]
            if let Some(hook) = wait_hook {
                hook.checked_active.notify_one();
                hook.resume_wait.notified().await;
            }
            changed.await;
        }
        std::mem::take(
            &mut self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .errors,
        )
    }
}

pub(crate) struct SessionSwitchClaim {
    supervisor: Arc<SessionSwitchSupervisor>,
    completed: bool,
}

impl SessionSwitchClaim {
    pub(crate) fn complete(mut self, error: Option<String>) {
        if let Some(error) = error {
            self.supervisor
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .errors
                .push(error);
        }
        self.release();
    }

    fn release(&mut self) {
        if self.completed {
            return;
        }
        self.completed = true;
        let mut state = self
            .supervisor
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.active = state
            .active
            .checked_sub(1)
            .expect("session switch claim count underflow");
        drop(state);
        self.supervisor.changed.notify_waiters();
    }
}

impl Drop for SessionSwitchClaim {
    fn drop(&mut self) {
        self.release();
    }
}

/// State owned by model controls, usage accounting, and fallback handling.
pub(crate) struct ModelRuntime {
    /// Prompt-cache ledger for the MAIN conversation (CLI-4).
    ///
    /// Fed one entry per successful provider response; read by
    /// `snapshot_cost_real` to render `/cost`'s `Prompt cache (main):` line.
    /// Session-scoped rather than global: a `/clear` builds a new runtime, and
    /// carrying a previous conversation's misses into a fresh one would report
    /// faults against a prefix that no longer exists.
    pub(crate) prompt_cache_ledger:
        tokio::sync::Mutex<super::prompt_cache_impl::PromptCacheDiagnostics>,
    pub(crate) prompt_cache_capture: llm_runtime::prompt_cache::RequestCapture,
    /// Live main-loop effort. Unlike `config.effort`, this can change through
    /// stream-json control requests and in-place resume.
    pub(crate) current_effort: std::sync::RwLock<Option<String>>,
    pub(crate) ultracode_enabled: std::sync::atomic::AtomicBool,
    /// Provider-neutral live reasoning selection for subsequent requests.
    pub(crate) current_reasoning_selection:
        std::sync::RwLock<lingxi_core::host::ReasoningSelection>,
    /// Whether the live effort came from an explicit launch/control choice.
    /// Hot resume may inherit transcript effort only while this is false.
    pub(crate) current_effort_explicit: std::sync::atomic::AtomicBool,
    /// Whether the live effort/selection was INHERITED FROM A RESUMED
    /// TRANSCRIPT, as opposed to seeded from the application's own default.
    ///
    /// `current_effort_explicit` cannot answer this: it is false for both. But a
    /// later resume has to treat them differently — a value this session
    /// inherited from some other transcript must not survive a resume that
    /// carries no reasoning metadata of its own, while the application's default
    /// must. Without the distinction, one of those two rules always loses.
    pub(crate) current_effort_from_resume: std::sync::atomic::AtomicBool,
    /// Finding #80: once-per-session latch for the refusal→fallback-model swap
    /// (claude-code's `refusalFallbackModelLatch`). Set the first time a turn's
    /// response arrives with `stop_reason == "refusal"` AND
    /// [`OrchestratorConfig::refusal_fallback_model`] is `Some`, after the session
    /// model is swapped to the fallback. Once `true`, a subsequent `refusal`
    /// keeps today's terminal behavior (no re-swap), so the fallback fires at
    /// most ONCE per session — matching the binary, where the latch makes the
    /// `mainLoopModel` override sticky.
    pub(crate) refusal_cascade: Mutex<lingxi_core::host::refusal_driver::RefusalCascadeState>,
    pub(crate) refusal_selection:
        std::sync::Mutex<lingxi_core::host::refusal_state::ModelSelection>,
    /// The Native Mge usage snapshot belongs to one concrete assistant row.
    /// Selection checks the row id against current history before using it.
    pub(crate) main_loop_latest_assistant_usage:
        std::sync::Mutex<Option<lingxi_core::host::MainLoopAssistantUsageSnapshot>>,
    /// Managed model restriction and the catalog used for Native Plan upgrades.
    pub(crate) main_model_restriction:
        std::sync::RwLock<Option<(llm_runtime::model::allowlist::ModelEnforcement, Vec<String>)>>,
    /// Exact winning managed settings.model source. The session origin gate
    /// decides whether this configured value still owns a request; keeping it
    /// separate from the UTF-8 route selector avoids replacing valid Native
    /// UTF-16 strings that have no Rust String representation.
    pub(crate) configured_model_source:
        Arc<std::sync::RwLock<Option<lingxi_core::host::ModelSourceBinding>>>,
    /// Current source-preserving settings facts for Native model validation.
    pub(crate) native_model_settings:
        std::sync::RwLock<agent::model_resolution::NativeModelSettingsSnapshot>,
    /// Native's validated model-name cache owned by this live runtime.
    pub(crate) native_model_validation_cache: crate::model_validation::NativeModelValidationCache,
    /// Account epoch the Native model-name cache was last paired with.
    pub(crate) native_model_validation_account_generation: std::sync::Mutex<Option<u64>>,

    /// Cost tracker wired by [`Self::with_cost_tracker`] (M6-06). `None`
    /// when not configured — `snapshot_cost` then falls back to the M5-10
    /// zero-shaped stub. The CLI binary (M6-06 init.rs) always populates
    /// this so production `lingxi-cli` reports real cost; library callers
    /// (e.g. unit tests) may leave it `None`.
    pub(crate) cost_tracker: Option<Arc<cost::CostTracker>>,
    /// Optional `/usage` Loops source (cron scheduler). `None` hides the section.
    pub(crate) loop_usage: Option<Arc<dyn lingxi_core::host::LoopUsageProvider>>,
    /// The session's observer pairing table, shared with the task registry so
    /// a pairing filed when an observer spawns is the same one `ObserverReport`
    /// resolves. `None` on hosts without observer agents.
    pub(crate) observer_pairings:
        Option<Arc<lingxi_core::host::observer_pairing::ObserverPairings>>,
    pub(crate) output_scopes: Option<Arc<dyn lingxi_core::host::WorkflowOutputScopes>>,
    pub(crate) output_turn: std::sync::Mutex<Option<super::output_accounting_impl::OutputTurn>>,
    /// Session-pinned response finalizer scope captured before provider work.
    /// It remains fixed across hot-session switches until the switch
    /// publishes a hydrated destination.
    pub(crate) cost_scope: std::sync::Mutex<Option<cost::CostSessionScope>>,
    /// Optional app-owned durable session authority. Library/legacy hosts leave
    /// this unset and retain the historical tracker-only switch behavior.
    pub(crate) cost_session_switcher: Option<Arc<dyn CostSessionSwitcher>>,
    /// Optional analytics bus wired by [`Self::with_analytics_bus`] (M7). When
    /// present (desktop composition root), the live turn loop fires
    /// `tengu_api_success` per completed API response — 1:1 with claude-code
    /// 2.1.195's `logEvent('tengu_api_success', …)`. `None` for library/test
    /// callers, which then silently skip the emission (the tracker still accrues
    /// totals).
    pub(crate) analytics_bus: Option<Arc<telemetry::AnalyticsBus>>,
    /// Monotonic timestamp captured at the start of the current session. Used by
    /// `snapshot_cost` to compute the `session_duration` field of the
    /// returned [`lingxi_core::host::CostSnapshot`]. Stored as `std::time::Instant`
    /// (not `tokio::time::Instant`) so the orchestrator can be constructed
    /// outside a tokio runtime if needed.
    pub(crate) session_started_at: std::sync::Mutex<std::time::Instant>,
    /// Count of API responses successfully recorded into `cost_tracker`.
    /// Used to populate `CostSnapshot::api_calls`. Lives on the orchestrator
    /// (rather than `cost::CostState`) because `cost::Usage`
    /// does not carry a per-call counter; `ModelUsage::usage.add()` merges
    /// the token totals but not "how many times we recorded".
    pub(crate) api_calls_recorded: std::sync::Arc<std::sync::atomic::AtomicU32>,
    /// `tengu_api_success` `timeSinceLastApiCallMs:W` source: ms-since-session-start
    /// of the PREVIOUS successful API call (claude's module-level `G`). `-1` until
    /// the first call. Shared by the streaming + non-streaming emit sites.
    pub(crate) last_api_call_at_ms: std::sync::Arc<std::sync::atomic::AtomicI64>,
    /// Shared cache-safe prompt-prefix slot (In-Loop Compaction Batch 6). When
    /// wired (via [`Self::with_cache_safe_slot`]), the turn drivers write a
    /// [`sidequery::CacheSafeParams`] snapshot after every successful API call
    /// so the forked autocompact summarizer can replay the parent's prefix
    /// verbatim and hit Anthropic's prompt cache (TS `cacheSafeParams`,
    /// `autoCompact.ts:241-326`). `None` in tests and any binary that has not
    /// wired the forked runner — then [`Self::save_cache_safe_params`] is a
    /// strict no-op. The same `Arc` is handed to
    /// [`compaction::Autocompactor::with_forked_runner`] at the composition root
    /// so producer (here) and consumer (the summarizer) share one slot.
    pub(crate) cache_safe_slot: Option<Arc<sidequery::CacheSafeParamsSlot>>,
    /// Shared pre-call seam for batched/streaming outgoing request rewrites.
    ///
    /// Vision delegation plugs in here: it can persist `MediaAnalysis` into
    /// session history before the main call, rewrite the outgoing snapshot, and
    /// return a retry-safe rewriter so reconnect/fallback/PTL paths keep the
    /// same transformed request without mutating `session.history`.
    pub(crate) model_call_preparer: Option<Arc<dyn ModelCallPreparer>>,
    /// Task 8 (llm-runtime future-work batch 3): the last rate-limit snapshot
    /// forwarded to [`lingxi_core::host::OutputStream::emit_rate_limit`], for the
    /// emit-on-change dedup in [`Self::emit_rate_limit_if_changed`]. Lives on
    /// the orchestrator (not per-turn loop state) so the dedup spans turns —
    /// an identical snapshot across two `run_turn` calls emits exactly once.
    /// `None` until the first emission.
    pub(crate) last_emitted_rate_limit: Mutex<Option<crate::model::rate_limit::RateLimitInfo>>,
    /// Task 2 (llm-runtime future-work batch 5): the last RAW per-window
    /// utilization snapshot forwarded to
    /// [`lingxi_core::host::OutputStream::emit_raw_utilization`], for the
    /// emit-on-change dedup in [`Self::emit_raw_utilization_if_changed`].
    /// Same lifetime/placement rationale as
    /// [`Self::last_emitted_rate_limit`]: lives on the orchestrator so the
    /// dedup spans turns. `None` until the first emission.
    pub(crate) last_emitted_raw_utilization:
        Mutex<Option<crate::model::rate_limit::RawUtilization>>,
}

impl ModelRuntime {
    pub(crate) fn new(
        current_effort: Option<String>,
        current_reasoning_selection: lingxi_core::host::ReasoningSelection,
        current_effort_explicit: bool,
        ultracode: bool,
    ) -> Self {
        Self {
            prompt_cache_ledger: tokio::sync::Mutex::new(
                super::prompt_cache_impl::PromptCacheDiagnostics::default(),
            ),
            prompt_cache_capture: llm_runtime::prompt_cache::RequestCapture::default(),
            current_effort: std::sync::RwLock::new(current_effort),
            ultracode_enabled: std::sync::atomic::AtomicBool::new(ultracode),
            current_reasoning_selection: std::sync::RwLock::new(current_reasoning_selection),
            current_effort_explicit: std::sync::atomic::AtomicBool::new(current_effort_explicit),
            current_effort_from_resume: std::sync::atomic::AtomicBool::new(false),
            refusal_cascade: Mutex::new(
                lingxi_core::host::refusal_driver::RefusalCascadeState::default(),
            ),
            refusal_selection: Default::default(),
            main_loop_latest_assistant_usage: std::sync::Mutex::new(None),
            main_model_restriction: std::sync::RwLock::new(None),
            configured_model_source: Arc::new(std::sync::RwLock::new(None)),
            native_model_settings: std::sync::RwLock::new(Default::default()),
            native_model_validation_cache:
                crate::model_validation::NativeModelValidationCache::default(),
            native_model_validation_account_generation: std::sync::Mutex::new(None),
            cost_tracker: None,
            loop_usage: None,
            observer_pairings: None,
            output_scopes: None,
            output_turn: std::sync::Mutex::new(None),
            cost_scope: std::sync::Mutex::new(None),
            cost_session_switcher: None,
            analytics_bus: None,
            session_started_at: std::sync::Mutex::new(std::time::Instant::now()),
            api_calls_recorded: Arc::new(std::sync::atomic::AtomicU32::new(0)),
            last_api_call_at_ms: Arc::new(std::sync::atomic::AtomicI64::new(-1)),
            last_emitted_rate_limit: Mutex::new(None),
            last_emitted_raw_utilization: Mutex::new(None),
            cache_safe_slot: None,
            model_call_preparer: None,
        }
    }

    /// Reset cost and API timing between compaction-engine and token resets.
    pub(crate) async fn reset_cost_and_api_accounting(&self) {
        self.api_calls_recorded
            .store(0, std::sync::atomic::Ordering::SeqCst);
        self.last_api_call_at_ms
            .store(-1, std::sync::atomic::Ordering::SeqCst);
        *self
            .session_started_at
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = std::time::Instant::now();
    }

    /// Hydrate and validate the destination without changing the active cost or
    /// transcript projection. The owned session-switch task consumes the token
    /// only after every fallible/awaiting reset step has completed.
    pub(crate) async fn prepare_cost_session(
        &self,
        session_id: lingxi_core::types::SessionId,
    ) -> Result<Option<PreparedSessionSwitch>, cost::CostPersistError> {
        if let Some(tracker) = self.cost_tracker.as_ref() {
            let prepared = if let Some(switcher) = self.cost_session_switcher.as_ref() {
                switcher
                    .prepare_session(tracker.clone(), session_id)
                    .await?
            } else {
                PreparedSessionSwitch::new(tracker.prepare_session(session_id).await?, None)
            };
            return Ok(Some(prepared));
        }
        Ok(None)
    }

    /// Synchronously publish a prepared cost entry after all asynchronous work
    /// has succeeded. This function performs no I/O and cannot be cancelled
    /// between active-session publication and the caller's conversation commit.
    pub(crate) fn activate_cost_session(&self, prepared: Option<cost::PreparedCostSession>) {
        if let Some(prepared) = prepared {
            *self
                .cost_scope
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(prepared.activate());
        }
        self.api_calls_recorded
            .store(0, std::sync::atomic::Ordering::SeqCst);
        self.last_api_call_at_ms
            .store(-1, std::sync::atomic::Ordering::SeqCst);
        *self
            .session_started_at
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = std::time::Instant::now();
    }

    /// Reset refusal routing after compaction token accounting is cleared.
    pub(crate) fn reset_refusal_fallback(&self) {
        self.refusal_cascade
            .try_lock()
            .map(|mut c| c.reset_routing())
            .ok();
    }

    /// Retire validated Native model names when the provider account epoch
    /// changes. The shared cache belongs to the current account, not merely to
    /// a route/profile string.
    pub(crate) fn reset_native_model_validation_for_account(&self, generation: u64) {
        let mut observed = self
            .native_model_validation_account_generation
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if *observed != Some(generation) {
            self.native_model_validation_cache.clear();
            *observed = Some(generation);
        }
    }
}

/// Everything [`ConversationOrchestrator::maybe_extract_session_memory`] needs to
/// run a standalone session-memory extraction (§6.5): the threshold-stateful
/// extractor (behind a `Mutex` for short decision/commit sections), the forked
/// runner that issues the distillation, the resolved config-home for the write
/// path, and a runtime to background-spawn the fork so it never blocks a turn.
pub struct SessionMemoryHandle {
    /// The threshold-gated extractor. Never hold this across a side-query
    /// await; extraction uses a decision/run/validated-commit sequence.
    pub extractor: Mutex<memory::session_memory::SessionMemoryExtractor>,
    /// Forked-agent runner that issues the distillation off the cache prefix.
    pub runner: Arc<sidequery::ForkedAgentRunner>,
    /// Resolved `$LINGXI_CONFIG_DIR ?? ~/.claude` dir (the write base).
    pub config_home: std::path::PathBuf,
    /// Runtime used to background-spawn the extraction fork.
    pub runtime: Arc<dyn lingxi_core::host::RuntimeSpawner>,
    /// One extraction at a time per conversation. The flag is claimed before
    /// spawning so scheduler reordering cannot let an older history snapshot
    /// run after a newer extraction and move the watermark backwards.
    pub(crate) in_flight: std::sync::atomic::AtomicBool,
    /// Invalidates extraction tasks captured before `/clear` or in-place
    /// resume. A stale task checks this after acquiring the extractor lock, so
    /// the reset either waits for its commit or makes it exit without mutation.
    pub(crate) generation: std::sync::atomic::AtomicU64,
}

/// Keep the parent's cacheable prefix byte-identical while appending messages
/// that landed after the successful API call which produced that prefix. A
/// prefix mismatch (for example after a history rewrite) falls back to the live
/// history: correctness takes precedence over a cache hit.
pub(super) fn extend_session_memory_fork_context(
    fork_context_messages: &mut Vec<ConversationMessage>,
    history: &[ConversationMessage],
) {
    if history.starts_with(fork_context_messages) {
        let cached_len = fork_context_messages.len();
        fork_context_messages.extend_from_slice(&history[cached_len..]);
    } else {
        *fork_context_messages = history.to_vec();
    }
}

/// Owns the extraction reservation until the background task has finished (or
/// the parent future is dropped before the task is spawned). Keeping the handle
/// in the guard closes the cancellation window between the CAS and `spawn`.
pub(super) struct SessionMemoryInFlightReset(pub(super) Arc<SessionMemoryHandle>);

impl Drop for SessionMemoryInFlightReset {
    fn drop(&mut self) {
        self.0
            .in_flight
            .store(false, std::sync::atomic::Ordering::Release);
    }
}

/// Model-visible body for Claude Code's `compact_file_reference` attachment.
///
/// Byte-exact with the 2.1.246 attachment renderer (`F7r`) after substituting
/// its escaped filename and the active Read tool name.
pub(super) fn compact_file_reference_body(path: &std::path::Path, read_tool_name: &str) -> String {
    let path = crate::prompt::sanitize::escape_reminder_path(&path.to_string_lossy());
    format!(
        "Note: {path} was read before the last conversation was summarized, but the contents are too large to include. Use {read_tool_name} tool if you need to access it."
    )
}

/// Find the assistant message carrying a `tool_use` with `tool_use_id` that has
/// NO matching `tool_result` anywhere in `history`, returning a CLONE of that
/// assistant message. 1:1 with claude-code's `findUnresolvedToolUse`
/// (`sessionStorage.ts:4478-4519`): a `tool_result` for the same id (in any user
/// message) means the call already resolved → `None`. The full message is
/// returned (not just the matched block) so the caller can re-emit it as a
/// stream frame, mirroring the TS `yield sdkAssistantMessage`. Used by
/// [`ConversationOrchestrator::run_orphaned_permission`].
pub(super) fn find_unresolved_tool_use_in_history(
    history: &[lingxi_core::types::ConversationMessage],
    tool_use_id: &lingxi_core::types::ToolUseId,
) -> Option<lingxi_core::types::ConversationMessage> {
    use lingxi_core::types::{ContentBlock, ConversationMessage};
    // A matching `tool_result` anywhere ⇒ already resolved (bail, like the TS
    // early `return null` when a tool_result block is found).
    let resolved = history.iter().any(|m| match m {
        ConversationMessage::User { content, .. } => content.iter().any(
            |b| matches!(b, ContentBlock::ToolResult { tool_use_id: id, .. } if id == tool_use_id),
        ),
        _ => false,
    });
    if resolved {
        return None;
    }
    history
        .iter()
        .find(|m| match m {
            ConversationMessage::Assistant { content, .. } => content
                .iter()
                .any(|b| matches!(b, ContentBlock::ToolUse { id, .. } if id == tool_use_id)),
            _ => false,
        })
        .cloned()
}

/// Recursively convert SDK snake_case compact-metadata keys to JSONL's
/// lowerCamelCase spelling while retaining every source string and key unit.
pub(super) fn camelize_json_keys(
    value: &lingxi_core::types::utf16_json::Utf16JsonProjection,
) -> lingxi_core::types::utf16_json::Utf16JsonProjection {
    use lingxi_core::types::utf16_json::Utf16JsonProjection as Source;

    fn camel_key(units: &[u16]) -> Vec<u16> {
        let Ok(key) = String::from_utf16(units) else {
            return units.to_vec();
        };
        let mut parts = key.split('_');
        let mut camel = parts.next().unwrap_or_default().to_owned();
        for part in parts {
            let mut chars = part.chars();
            if let Some(first) = chars.next() {
                camel.extend(first.to_uppercase());
                camel.extend(chars);
            }
        }
        camel.encode_utf16().collect()
    }

    if let Some(entries) = value.object_entries() {
        let mut fields: Vec<(Vec<u16>, Source)> = Vec::with_capacity(entries.len());
        for entry in entries {
            let key = camel_key(entry.code_units);
            let child = value
                .subprojection_property_units(entry.code_units)
                .expect("object member exists");
            let child = camelize_json_keys(&child);
            if let Some((_, previous)) = fields.iter_mut().find(|(existing, _)| *existing == key) {
                *previous = child;
            } else {
                fields.push((key, child));
            }
        }
        return Source::object_units(fields).expect("camelized metadata remains a JSON object");
    }
    if let Some(length) = value.array_len("") {
        let values = (0..length)
            .map(|index| {
                let child = value
                    .subprojection(&format!("/{index}"))
                    .expect("array item exists");
                camelize_json_keys(&child)
            })
            .collect();
        return Source::array(values).expect("camelized metadata remains a JSON array");
    }
    value.clone()
}

#[cfg(test)]
mod session_switch_supervisor_tests {
    use super::*;

    #[tokio::test]
    async fn release_between_active_check_and_wait_cannot_be_lost() {
        let supervisor = SessionSwitchSupervisor::new();
        let claim = supervisor.claim().expect("admit switch");
        let hook = SessionSwitchWaitHook::new();
        supervisor.set_wait_hook(hook.clone());

        let closing = supervisor.clone();
        let drain = tokio::spawn(async move { closing.close_and_drain().await });
        hook.checked_active.notified().await;
        drop(claim);
        hook.resume_wait.notify_one();

        let errors = tokio::time::timeout(std::time::Duration::from_secs(1), drain)
            .await
            .expect("registered notification survives the check/wait gap")
            .expect("drain task");
        assert!(errors.is_empty());
        assert!(supervisor.claim().is_err(), "shutdown closes admission");
    }
}

#[cfg(test)]
mod turn_timing_tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn timing_marks_share_turn_origin_and_keep_first_observation() {
        let mut state = TurnExecutionMetricsState::default();
        state.begin_turn();
        let capture = state.active_timing_capture().expect("active turn capture");

        std::thread::sleep(Duration::from_millis(3));
        capture.observe_first_request_dispatch();
        assert_eq!(capture.snapshot().time_to_request_ms, None);
        std::thread::sleep(Duration::from_millis(3));
        capture.observe_first_stream_start();
        let first_request = capture.snapshot().time_to_request_ms.expect("request mark");
        std::thread::sleep(Duration::from_millis(3));
        capture.observe_first_content_frame();
        std::thread::sleep(Duration::from_millis(3));
        capture.observe_first_accepted_assistant_row();

        // A retry/late transport callback must not replace the first physical request.
        std::thread::sleep(Duration::from_millis(2));
        capture.observe_first_request_dispatch();
        state.complete_turn();

        let completed = state.completed.clone().expect("completed turn metrics");
        let request = completed.time_to_request_ms.expect("request mark");
        let stream = completed.ttft_stream_ms.expect("stream mark");
        let content = completed
            .first_content_frame_ms
            .expect("content frame mark");
        let ttft = completed.ttft_ms.expect("completed content mark");
        assert_eq!(
            request, first_request,
            "first request observation is latched"
        );
        assert!(request < stream && stream < content && content < ttft);
        assert!(state.active_timing_capture().is_none());
    }

    #[test]
    fn non_stream_response_does_not_publish_dispatch_or_frame_marks() {
        let capture = TurnTimingCapture::new();
        capture.observe_first_request_dispatch();
        capture.discard_unobserved_request_dispatch();
        capture.observe_first_accepted_assistant_row();

        let marks = capture.snapshot();
        assert_eq!(marks.time_to_request_ms, None);
        assert_eq!(marks.ttft_stream_ms, None);
        assert_eq!(marks.first_content_frame_ms, None);
        assert!(marks.ttft_ms.is_some());
    }

    #[test]
    fn late_callback_from_completed_turn_cannot_change_the_next_turn() {
        let mut state = TurnExecutionMetricsState::default();
        state.begin_turn();
        let previous = state.active_timing_capture().expect("first capture");
        previous.observe_first_request_dispatch();
        state.complete_turn();
        let previous_metrics = state.completed.clone().expect("first metrics");

        state.begin_turn();
        let current = state.active_timing_capture().expect("second capture");
        current.observe_first_stream_start();
        previous.observe_first_stream_start();
        previous.observe_first_content_frame();
        state.complete_turn();

        let current_metrics = state.completed.expect("second metrics");
        assert_eq!(current_metrics.time_to_request_ms, None);
        assert!(current_metrics.ttft_stream_ms.is_some());
        assert_eq!(current_metrics.first_content_frame_ms, None);
        assert_eq!(previous_metrics.ttft_stream_ms, None);
        assert_eq!(previous_metrics.first_content_frame_ms, None);
    }

    #[test]
    fn query_user_events_are_query_local_and_survive_turn_completion() {
        let mut state = TurnExecutionMetricsState::default();
        state.begin_turn();
        state.note_query_user_event(); // meta user row
        state.note_query_user_event(); // tool result row
        state.note_query_tool_dispatch_cancelled();
        let id = MessageId::new();
        state.note_query_user_interruption(QueryUserInterruptionKind::Tools, id);
        state.complete_turn();

        assert_eq!(
            state.completed_query_user_events,
            Some(QueryUserEventMetrics {
                yielded_users: 3,
                interruption: Some(QueryUserInterruptionKind::Tools),
                interruption_id: Some(id),
                cancelled_during_tool_dispatch: true,
            })
        );

        state.clear_completed_query_user_events();
        assert_eq!(state.completed_query_user_events, None);
        assert!(
            state.completed.is_some(),
            "other completed metrics stay intact"
        );

        state.begin_turn();
        assert_eq!(state.completed_query_user_events, None);
        assert_eq!(
            state.active_query_user_events,
            Some(QueryUserEventMetrics::default())
        );
        assert!(!state.query_tool_dispatch_cancelled());
    }
}

#[derive(Default)]
pub(crate) struct ModPromptAttachmentCache {
    pub(crate) generation: u64,
    /// Claude Code keys attachment answers by attachment UUID. The outgoing
    /// message ID is the stable identity for this runtime's retry snapshots.
    pub(crate) answers: std::collections::HashMap<
        MessageId,
        (
            lingxi_core::types::utf16_json::Utf16JsonProjection,
            (u64, u64),
            Option<Vec<u16>>,
        ),
    >,
}

#[cfg(test)]
mod api_error_metrics_tests {
    use super::*;
    use crate::test_support::{
        noop_hook_executor, MockApiClient, MockOutputStream, NoOpPermissionGate,
        StaticMemoryProvider,
    };

    #[tokio::test]
    async fn final_api_assistant_marker_survives_without_jsonl_and_later_assistant_clears_it() {
        let orch = ConversationOrchestrator::new(
            OrchestratorConfig::default(),
            Arc::new(MockApiClient::new(vec![])),
            Arc::new(tool_api::registry::ToolRegistry::new()),
            noop_hook_executor(),
            Arc::new(NoOpPermissionGate),
            Arc::new(MockOutputStream::new()),
            Arc::new(StaticMemoryProvider::empty()),
            std::env::temp_dir(),
        );
        orch.begin_turn_metrics();
        let error = ConversationMessage::Assistant {
            per_turn_effort: None,
            resumable: None,
            id: MessageId::new(),
            content: vec![lingxi_core::types::ContentBlock::Text {
                text: "API Error: bad request".into(),
                citations: None,
            }],
            stop_reason: Some("model_error".into()),
        };
        orch.persist_api_error_message_to_jsonl(&error, ApiErrorEnvelope::default())
            .await;
        orch.note_turn_api_error_terminal_reason("image_error");
        orch.note_turn_api_error_status(Some(400));
        {
            let state = orch.prompt_runtime.turn_execution_metrics.lock().unwrap();
            let active = state.active.as_ref().unwrap();
            assert_eq!(
                active.api_error_stop_reason.as_deref(),
                Some("stop_sequence")
            );
            assert_eq!(active.api_error_status, Some(400));
            assert_eq!(
                active.api_error_terminal_reason.as_deref(),
                Some("image_error")
            );
        }
        let ordinary = ConversationMessage::Assistant {
            per_turn_effort: None,
            resumable: None,
            id: MessageId::new(),
            content: vec![lingxi_core::types::ContentBlock::Text {
                text: "recovered".into(),
                citations: None,
            }],
            stop_reason: Some("end_turn".into()),
        };
        orch.persist_message_to_jsonl(&ordinary).await;
        orch.complete_turn_metrics(None);
        let metrics = orch.completed_turn_metrics().unwrap();
        assert_eq!(metrics.api_error_stop_reason, None);
        assert_eq!(metrics.api_error_status, None);
        assert_eq!(metrics.api_error_terminal_reason, None);
    }

    #[tokio::test]
    async fn compaction_rebuilt_message_ids_do_not_change_query_user_event_metrics() {
        let orch = ConversationOrchestrator::new(
            OrchestratorConfig::default(),
            Arc::new(MockApiClient::new(vec![])),
            Arc::new(tool_api::registry::ToolRegistry::new()),
            noop_hook_executor(),
            Arc::new(NoOpPermissionGate),
            Arc::new(MockOutputStream::new()),
            Arc::new(StaticMemoryProvider::empty()),
            std::env::temp_dir(),
        );
        orch.begin_turn_metrics();

        let old_prompt_id = MessageId::new();
        let old_event_id = MessageId::new();
        let old_interrupt_id = MessageId::new();
        {
            let session = orch.session();
            let mut session = session.lock().await;
            session.history = vec![
                ConversationMessage::user(old_prompt_id, "query prompt".into()),
                ConversationMessage::user_meta(old_event_id, "query-local meta event".into()),
                ConversationMessage::user(old_interrupt_id, INTERRUPT_MESSAGE.into()),
            ];
        }
        orch.note_query_user_event();
        orch.prompt_runtime
            .silent_turn_message_timestamps
            .lock()
            .unwrap()
            .insert(old_interrupt_id, 1234);
        orch.note_query_user_interruption(QueryUserInterruptionKind::Streaming, old_interrupt_id);

        let rebuilt_prompt_id = MessageId::new();
        let rebuilt_event_id = MessageId::new();
        let rebuilt_interrupt_id = MessageId::new();
        {
            let session = orch.session();
            let mut session = session.lock().await;
            session.history = vec![
                ConversationMessage::compact_summary(MessageId::new(), "compacted context".into()),
                ConversationMessage::user(rebuilt_prompt_id, "query prompt".into()),
                ConversationMessage::user_meta(rebuilt_event_id, "query-local meta event".into()),
                ConversationMessage::user(rebuilt_interrupt_id, INTERRUPT_MESSAGE.into()),
            ];
        }
        assert_ne!(old_prompt_id, rebuilt_prompt_id);
        assert_ne!(old_event_id, rebuilt_event_id);
        assert_ne!(old_interrupt_id, rebuilt_interrupt_id);

        orch.complete_turn_metrics(None);
        assert_eq!(
            orch.completed_interruption_row(),
            Some((old_interrupt_id, INTERRUPT_MESSAGE, 1234))
        );
        assert_eq!(
            orch.completed_query_user_events(),
            Some((2, Some(QueryUserInterruptionKind::Streaming)))
        );
    }

    #[test]
    fn starting_a_new_turn_resets_api_error_terminal_reason() {
        let mut state = TurnExecutionMetricsState::default();
        state.begin_turn();
        let active = state.active.as_mut().unwrap();
        active.api_error_terminal_reason = Some("image_error".into());
        active.api_error_stop_reason = Some("stop_sequence".into());
        active.api_error_status = Some(413);
        state.complete_turn();

        state.begin_turn();
        let active = state.active.as_ref().unwrap();
        assert_eq!(active.api_error_terminal_reason, None);
        assert_eq!(active.api_error_stop_reason, None);
        assert_eq!(active.api_error_status, None);
    }
}
