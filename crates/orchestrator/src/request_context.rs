//! Request-only prompt context, owned by the invoking turn future.
//!
//! Generic context rows are projected next to their admitted user prompt after
//! history preparation and stay out of session history. A typed attachment
//! paired with a rendered fallback row is persisted under that row's identity
//! and retained for cancellation/replay.

use crate::{ConversationOrchestrator, OrchestratorError, TurnOutcome};
use lingxi_core::types::{
    utf16_json::Utf16JsonProjection, ContentBlock, ConversationMessage, MessageId,
};
use std::future::Future;
use tokio_util::sync::CancellationToken;

#[path = "request_context/changed_files_publication.rs"]
mod changed_files_publication;
pub(crate) use changed_files_publication::{
    changed_files_publication_scope, mark_changed_files_publication_started,
    pending_changed_files_publication,
};

#[path = "request_context/preparation_commit.rs"]
mod preparation_commit;
pub(crate) use preparation_commit::{pending_preparation_commit, preparation_commit_scope};

#[path = "request_context/deferred_tools_projection.rs"]
mod deferred_tools_projection;

pub(crate) use deferred_tools_projection::{
    cached_rendered_row_count, deferred_name_only_announcements,
    render_deferred_tools_delta_for_request, DeferredToolsProjectionFacts,
};

tokio::task_local! {
    static PHYSICAL_CACHE_CAPTURE: llm_runtime::prompt_cache::RequestCapture;
}

pub(crate) fn physical_cache_capture() -> Option<llm_runtime::prompt_cache::RequestCapture> {
    PHYSICAL_CACHE_CAPTURE.try_with(Clone::clone).ok()
}

pub(crate) async fn with_physical_cache_capture<F: Future>(
    capture: llm_runtime::prompt_cache::RequestCapture,
    future: F,
) -> F::Output {
    PHYSICAL_CACHE_CAPTURE
        .scope(capture, Box::pin(future))
        .await
}

/// A prompt-ingress attachment row with the exact rendered cache Native writes
/// beside its typed payload. The message ID is reused as the JSONL attachment
/// UUID so retries and cold resume retain one identity.
#[derive(Clone, Debug)]
pub(crate) struct PromptIngressAttachment {
    pub(crate) message: ConversationMessage,
    pub(crate) payload: Utf16JsonProjection,
    pub(crate) rendered: Utf16JsonProjection,
}

#[derive(Clone, PartialEq, Eq)]
pub(crate) enum PromptListingMembership {
    Skills {
        generation: u64,
        before: std::collections::HashSet<Vec<u16>>,
        after: std::collections::HashSet<Vec<u16>>,
        prior_versions: std::collections::HashMap<Vec<u16>, u64>,
        versions: std::collections::HashMap<Vec<u16>, u64>,
    },
    Agents {
        generation: u64,
        before: std::collections::HashSet<String>,
        after: std::collections::HashSet<String>,
    },
}

/// A prompt-history append that must remain behind the current Native NAr
/// batch. Qe returns those rows after NAr has been assembled, while the host
/// can receive them earlier at queued-prompt admission.
#[derive(Clone, Debug)]
pub(crate) enum BufferedPromptHistoryAppend {
    NativePromptExpansion {
        row: Utf16JsonProjection,
        row_id: MessageId,
        durable_once: bool,
    },
    ModPromptSubmit {
        context: Utf16JsonProjection,
        message_id: MessageId,
    },
}

/// Trusted source class for one user-row/model-step ingress. Direct Bash and
/// LocalSkill are carried from the accepted input, never inferred from rendered
/// transcript text, and consumed for exactly one model step.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PromptIngressKind {
    RegularUser,
    LocalSkill,
    Other,
    DirectBash,
}

/// A typed transcript sidecar associated with a request-context turn.
///
/// The rendered view is stored in JSONL beside the attachment payload. The
/// attached rendered row is retained in model history under this same ID so
/// cancellation and a later cold resume preserve the Native replay lane.
#[derive(Clone, Debug)]
pub struct RequestContextTranscriptAttachment {
    /// The model-visible fallback row's stable transcript identity.
    pub message_id: MessageId,
    /// Source-preserving payload stored under the JSONL `attachment` key.
    pub payload: Utf16JsonProjection,
    /// Exact rendered view stored under `rendered`.
    pub rendered: Utf16JsonProjection,
    /// Transcript role for the rendered view.
    pub rendered_role: &'static str,
}

/// Resolve `isMeta` separately from API role. Native 2.1.295's unknown-command renderer
/// (`src_194447854.js` byte 198866158) sets it on a user-role row.
pub(crate) fn request_context_attachment_is_meta(
    payload: &Utf16JsonProjection,
    rendered_role: &str,
) -> bool {
    matches!(
        payload.string_at("/type"),
        Some("unknown_command_fallback" | "remote_session_change")
    ) || rendered_role == "system"
}

struct PromptContext {
    prompt_id: std::sync::Mutex<MessageId>,
    rows: Vec<ConversationMessage>,
    /// Current-turn rows ordered around the request-only rows. Native places
    /// reminders first, then this request's fallback rows, then shared context.
    turn_projection: std::sync::Mutex<Option<(Vec<MessageId>, Vec<MessageId>)>>,
    transcript_attachment: std::sync::Mutex<Option<RequestContextTranscriptAttachment>>,
    /// The initial NAr/rle rows were persisted at prompt ingress and are
    /// staged at prompt ingress and persisted together after all current NAr
    /// producers have run.
    staged_ingress_attachments: std::sync::Mutex<Option<Vec<PromptIngressAttachment>>>,
    /// Producer results, the one placement selection, and append attempts for
    /// the complete ingress batch. Keeping empty producer results is important:
    /// retries must not consume a stateful producer twice just because its
    /// first result contained no attachment.
    ingress_batch: std::sync::Mutex<PromptIngressBatch>,
    /// A host-stamped DirectBash source applies only to the next model-step
    /// preparation, then falls back to the ordinary history classifier.
    next_model_step_ingress_kind: std::sync::Mutex<Option<PromptIngressKind>>,
    /// Source-backed gates for Native's late-tool sidecar projection. These
    /// facts are captured from the same prepared request as its tool snapshot.
    deferred_tools_projection_facts: std::sync::Mutex<Option<DeferredToolsProjectionFacts>>,
    prompt_policies: std::sync::Mutex<
        std::collections::HashMap<
            (String, Option<String>, &'static str),
            std::sync::Arc<
                tokio::sync::OnceCell<
                    std::sync::Arc<lingxi_core::host::prompt_policy::ResolvedPromptPolicy>,
                >,
            >,
        >,
    >,
    system_prompt_policy: std::sync::Mutex<Option<String>>,
    pending_prompt_source_vector: std::sync::Mutex<
        Option<Vec<lingxi_llm_client::providers::anthropic::system_prompt::PromptText>>,
    >,
}

#[derive(Default)]
struct PromptIngressBatch {
    /// The current prepared step's exact Native tool-change rows. Physical
    /// retries reuse their identities and before-human placement; a later
    /// preparation replaces this slot rather than replaying initial deltas.
    current_tool_change_rows: Vec<ConversationMessage>,
    /// Compaction and later-step supplement commits settle before preparation
    /// may be dropped by its caller's cancellation race.
    preparation_commit: Option<std::sync::Arc<preparation_commit::PreparationCommit>>,
    /// Catalog membership is acknowledged only when its candidate row joins
    /// accepted history. A blocked/cancelled initial input leaves sent sets alone.
    stage_listing_membership: bool,
    listing_memberships: Vec<(MessageId, PromptListingMembership)>,
    /// A later model step owns a separate Read-to-reminder commit boundary;
    /// its notices must not be cached in the already-finalized ingress batch.
    changed_files_publication:
        Option<std::sync::Arc<changed_files_publication::ChangedFilesPublication>>,
    /// Attachment producers in the order they ran; empty vectors represent a
    /// producer that ran once and emitted no row.
    producer_rows: Vec<(String, Vec<PromptIngressAttachment>)>,
    /// Request-only Native API-system rows derived from the same producer
    /// batch. They are durable conversation messages but are not attachment
    /// candidates for the NAr placement selector.
    api_system_rows: Vec<(String, Vec<ConversationMessage>)>,
    /// Producers whose source admission is completed during preparation are
    /// cached before that boundary. A retry can finish the cached row without
    /// recomputing its stateful diff. Mod rendering only touches request copies.
    completed_producers: std::collections::HashSet<String>,
    /// Filled exactly once before the first durable attachment append.
    selected_before_closing_line_ids: Option<std::collections::HashSet<MessageId>>,
    /// A cancelable Batched preparation may be dropped before this boundary,
    /// but must finish once the initial append batch has begun.
    append_started: bool,
    /// Wakes a canceling Batched caller as soon as the initial append batch is
    /// durable, without waiting for unrelated preparation work after it.
    finalized_notify: std::sync::Arc<tokio::sync::Notify>,
    /// An append attempt is consumed before awaiting the best-effort writer so
    /// a cancelled retry cannot emit a duplicate row with the same UUID.
    append_attempted_ids: std::collections::HashSet<MessageId>,
    /// Set only after preparation has assembled the complete Native NAr batch.
    /// Scope cleanup must not persist staged ingress from a prompt rejected
    /// before request assembly, such as a blocking UserPromptSubmit hook.
    native_request_assembly_accepted: bool,
    /// The ordinary pre-call compact successfully replaced a history snapshot
    /// that contained this still-pending ingress prompt, and the committed
    /// history no longer contains its row. This is the sole evidence that lets
    /// finalization accept a missing current prompt without recreating it.
    prompt_compacted: bool,
    /// Qe's current history tail is buffered until the NAr rows are committed.
    /// This preserves both JSONL and live session append order.
    buffered_prompt_history_appends: std::collections::VecDeque<BufferedPromptHistoryAppend>,
    /// Exact model-visible identities of buffered UserPromptSubmit and Mod
    /// prompt.submit appends. UPE identities live in PromptRuntime. Retained
    /// after flush for the same query's request projection.
    buffered_prompt_submit_row_ids: Vec<MessageId>,
    transcript_fallback_attempted: bool,
    finalized: bool,
}

tokio::task_local! {
    static REQUEST_CONTEXT: PromptContext;
}

pub(crate) fn has_prompt_context() -> bool {
    REQUEST_CONTEXT.try_with(|_| ()).is_ok()
}

pub(crate) fn prompt_policy_cell(
    model: &str,
    profile: Option<&str>,
    mode: lingxi_core::host::session_context::ConversationMode,
) -> Option<
    std::sync::Arc<
        tokio::sync::OnceCell<
            std::sync::Arc<lingxi_core::host::prompt_policy::ResolvedPromptPolicy>,
        >,
    >,
> {
    REQUEST_CONTEXT
        .try_with(|context| {
            let mut policies = context
                .prompt_policies
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            std::sync::Arc::clone(
                policies
                    .entry((model.to_owned(), profile.map(str::to_owned), mode.as_str()))
                    .or_default(),
            )
        })
        .ok()
}

pub(crate) fn system_prompt_policy() -> Option<String> {
    REQUEST_CONTEXT
        .try_with(|context| {
            context
                .system_prompt_policy
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone()
        })
        .ok()
        .flatten()
}

/// Alias resolution may change the wire model/profile spelling. Publish the
/// already resolved immutable policy under that identity as well, so request
/// assembly does not repeat provider resolution for the same physical route.
pub(crate) fn seed_prompt_policy_alias(
    policy: &std::sync::Arc<lingxi_core::host::prompt_policy::ResolvedPromptPolicy>,
) {
    let _ = REQUEST_CONTEXT.try_with(|context| {
        let target = &policy.target;
        let mut policies = context
            .prompt_policies
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        policies
            .entry((
                target.request_model.clone(),
                target.profile_name.clone(),
                target.mode.as_str(),
            ))
            .or_insert_with(|| {
                let cell = tokio::sync::OnceCell::new();
                let _ = cell.set(std::sync::Arc::clone(policy));
                std::sync::Arc::new(cell)
            });
    });
}

pub(crate) fn set_system_prompt_policy(fingerprint: String) {
    let _ = REQUEST_CONTEXT.try_with(|context| {
        *context
            .system_prompt_policy
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(fingerprint);
    });
}

/// A request owns its source vector even when another query uses this session.
/// The outer Option distinguishes a context with no pending vector from callers
/// outside a request scope (previews and legacy host integrations).
pub(crate) fn take_pending_prompt_source_vector(
) -> Option<Option<Vec<lingxi_llm_client::providers::anthropic::system_prompt::PromptText>>> {
    REQUEST_CONTEXT
        .try_with(|context| {
            context
                .pending_prompt_source_vector
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .take()
        })
        .ok()
}

pub(crate) fn set_pending_prompt_source_vector(
    vector: Option<Vec<lingxi_llm_client::providers::anthropic::system_prompt::PromptText>>,
) {
    let _ = REQUEST_CONTEXT.try_with(|context| {
        *context
            .pending_prompt_source_vector
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = vector;
    });
}

#[cfg(test)]
#[derive(Default)]
pub(crate) struct PromptIngressAppendTestGate {
    entered: tokio::sync::Notify,
    resume: tokio::sync::Notify,
    claimed: std::sync::atomic::AtomicBool,
}

#[cfg(test)]
impl PromptIngressAppendTestGate {
    pub(crate) async fn wait_until_entered(&self) {
        self.entered.notified().await;
    }

    pub(crate) fn resume(&self) {
        self.resume.notify_one();
    }

    async fn pause_once(&self) {
        if self.claimed.swap(true, std::sync::atomic::Ordering::SeqCst) {
            return;
        }
        self.entered.notify_one();
        self.resume.notified().await;
    }
}

#[cfg(test)]
tokio::task_local! {
    pub(crate) static PROMPT_INGRESS_APPEND_TEST_GATE: std::sync::Arc<PromptIngressAppendTestGate>;
    pub(crate) static PROMPT_INGRESS_ADMISSION_TEST_GATE: std::sync::Arc<PromptIngressAppendTestGate>;
    pub(crate) static PROMPT_INGRESS_PLACEMENT_TEST_GATE: std::sync::Arc<PromptIngressAppendTestGate>;
}

#[cfg(test)]
pub(crate) async fn pause_after_first_ingress_append_for_test() {
    if let Ok(gate) = PROMPT_INGRESS_APPEND_TEST_GATE.try_with(std::sync::Arc::clone) {
        gate.pause_once().await;
    }
}

#[cfg(test)]
async fn pause_after_ingress_admission_for_test() {
    if let Ok(gate) = PROMPT_INGRESS_ADMISSION_TEST_GATE.try_with(std::sync::Arc::clone) {
        gate.pause_once().await;
    }
}

impl ConversationOrchestrator {
    /// Run a prompt with model-only context immediately before its user row.
    /// The scope follows this future through queue admission, retries, and
    /// fallback; cancellation or dropping the future cannot leave shared rows.
    pub async fn run_turn_streaming_with_request_context(
        &self,
        prompt: impl Into<Utf16JsonProjection>,
        context: Vec<Utf16JsonProjection>,
        transcript_attachment: Option<RequestContextTranscriptAttachment>,
        cancel: CancellationToken,
    ) -> Result<TurnOutcome, OrchestratorError> {
        let prompt_id = MessageId::new();
        let rows = context_rows(context, transcript_attachment.as_ref());
        REQUEST_CONTEXT
            .scope(
                PromptContext {
                    prompt_id: std::sync::Mutex::new(prompt_id),
                    rows,
                    turn_projection: std::sync::Mutex::new(None),
                    transcript_attachment: std::sync::Mutex::new(transcript_attachment),
                    staged_ingress_attachments: std::sync::Mutex::new(None),
                    ingress_batch: std::sync::Mutex::new(PromptIngressBatch::default()),
                    next_model_step_ingress_kind: std::sync::Mutex::new(None),
                    deferred_tools_projection_facts: std::sync::Mutex::new(None),
                    prompt_policies: std::sync::Mutex::new(std::collections::HashMap::new()),
                    system_prompt_policy: std::sync::Mutex::new(None),
                    pending_prompt_source_vector: std::sync::Mutex::new(None),
                },
                async {
                    self.run_turn_streaming_with_cancel_image_sources_and_message_id(
                        prompt,
                        Vec::new(),
                        cancel,
                        Some(prompt_id),
                    )
                    .await
                },
            )
            .await
    }

    /// Batched counterpart using the same future-owned, nonpersistent context.
    pub async fn run_turn_with_request_context(
        &self,
        prompt: impl Into<Utf16JsonProjection>,
        context: Vec<Utf16JsonProjection>,
        transcript_attachment: Option<RequestContextTranscriptAttachment>,
        cancel: CancellationToken,
    ) -> Result<TurnOutcome, OrchestratorError> {
        let prompt_id = MessageId::new();
        REQUEST_CONTEXT
            .scope(
                PromptContext {
                    prompt_id: std::sync::Mutex::new(prompt_id),
                    rows: context_rows(context, transcript_attachment.as_ref()),
                    turn_projection: std::sync::Mutex::new(None),
                    transcript_attachment: std::sync::Mutex::new(transcript_attachment),
                    staged_ingress_attachments: std::sync::Mutex::new(None),
                    ingress_batch: std::sync::Mutex::new(PromptIngressBatch::default()),
                    next_model_step_ingress_kind: std::sync::Mutex::new(None),
                    deferred_tools_projection_facts: std::sync::Mutex::new(None),
                    prompt_policies: std::sync::Mutex::new(std::collections::HashMap::new()),
                    system_prompt_policy: std::sync::Mutex::new(None),
                    pending_prompt_source_vector: std::sync::Mutex::new(None),
                },
                async {
                    self.run_turn_with_cancel_image_sources_and_message_id(
                        prompt,
                        Vec::new(),
                        cancel,
                        Some(prompt_id),
                    )
                    .await
                },
            )
            .await
    }
}

/// Position of an attachment producer in Native's ordinary `NAr` fan-out.
/// Stable sorting preserves per-producer/source order for multiple rows of the
/// same type while ensuring the durable first batch and its placement input use
/// the same source ordering.
fn native_ingress_source_order(row: &PromptIngressAttachment) -> u16 {
    match row.payload.string_at("/type") {
        Some("queued_command") => 0,
        Some("sandbox_instructions") => 10,
        Some("environment") => 20,
        Some("model") => 30,
        Some("output_style_instructions") => 40,
        Some("language") => 41,
        Some("deferred_tools_delta") => 50,
        Some("agent_listing_delta") => 60,
        Some("mcp_instructions_delta") => 70,
        Some("mcp_dropped_tools_delta") => 80,
        Some("edited_text_file") => 90,
        Some("skill_listing") => 100,
        Some("proactivity") => 110,
        Some("auto_mode") => 120,
        // The policy lane's withdrawn-row extension follows the Native
        // auto-mode row; it is not part of the Native `tee` allowlist.
        Some("auto_mode_exit") => 121,
        Some("total_tokens_reminder") => 130,
        Some("budget_usd") => 140,
        // Preserve producer call order for current rows without a Native NAr
        // counterpart; they still pass through the single placement selector.
        _ => 1000,
    }
}

fn sort_prompt_ingress_source_order(rows: &mut [PromptIngressAttachment]) {
    rows.sort_by_key(native_ingress_source_order);
}

fn is_native_prompt_ingress_payload(payload: &Utf16JsonProjection) -> bool {
    matches!(
        payload.string_at("/type"),
        Some(
            "queued_command"
                | "sandbox_instructions"
                | "attention_budget"
                | "environment"
                | "model"
                | "output_style_instructions"
                | "language"
                | "deferred_tools_delta"
                | "deferred_tools_record"
                | "agent_listing_delta"
                | "mcp_instructions_delta"
                | "mcp_dropped_tools_delta"
                | "edited_text_file"
                | "skill_listing"
                | "proactivity"
                | "auto_mode"
                | "auto_mode_exit"
                | "total_tokens_reminder"
                | "budget_usd"
        )
    )
}

fn is_native_tool_change_api_system_row(message: &ConversationMessage) -> bool {
    let ConversationMessage::System {
        api_system: Some(api_system),
        ..
    } = message
    else {
        return false;
    };
    !api_system.content.is_empty()
        && api_system.content.iter().all(|block| {
            let ContentBlock::ProviderContent { protocol, value } = block else {
                return false;
            };
            protocol == "anthropic_messages"
                && matches!(
                    value.string_at("/type"),
                    Some("tool_addition" | "tool_removal")
                )
        })
}

fn is_turn_companion_user(message: &ConversationMessage) -> bool {
    matches!(
        message,
        ConversationMessage::User {
            turn_companion: Some(Some(true)),
            ..
        }
    )
}

/// Recover only the contiguous typed NAr rows following the exact current
/// prompt, its trusted turn-companion body, and Native tool-change API rows.
/// A partial durable prefix is useful state, but it cannot seal the whole
/// producer batch: absent rows still need their producer pass.
async fn current_prompt_ingress_rows_after_user(
    orchestrator: &ConversationOrchestrator,
    prompt_id: MessageId,
) -> (Vec<ConversationMessage>, Vec<PromptIngressAttachment>) {
    let session = orchestrator.session.lock().await;
    current_prompt_ingress_rows_from_history(orchestrator, &session.history, prompt_id)
}

fn current_prompt_ingress_rows_from_history(
    orchestrator: &ConversationOrchestrator,
    history: &[ConversationMessage],
    prompt_id: MessageId,
) -> (Vec<ConversationMessage>, Vec<PromptIngressAttachment>) {
    let attachments = orchestrator
        .transcript
        .model_reminder_attachments
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let Some(prompt_index) = history.iter().position(|message| message.id() == prompt_id) else {
        return (Vec::new(), Vec::new());
    };

    let mut recovered_history = Vec::new();
    let mut recovered_attachments = Vec::new();
    for message in &history[prompt_index + 1..] {
        // Native tool-change API rows are inserted directly after the prompt
        // before the durable attachment rows. They are not producer history.
        if is_native_tool_change_api_system_row(message) {
            continue;
        }
        if recovered_attachments.is_empty() && is_turn_companion_user(message) {
            // Slash-command admission can persist its paired body after the
            // exact command row and before the first NAr attachment.
            continue;
        }
        let Some(payload) = attachments.get(&message.id()) else {
            break;
        };
        if !is_native_prompt_ingress_payload(payload) {
            break;
        }
        let rendered = rendered_system_message(message).or_else(|| {
            // Empty deferred rows retain a typed identity in hot history even
            // though their per-request render is rebuilt from the sidecar.
            matches!(
                payload.string_at("/type"),
                Some("deferred_tools_delta" | "deferred_tools_record")
            )
            .then(|| Utf16JsonProjection::array(Vec::new()).ok())
            .flatten()
        });
        let Some(rendered) = rendered else {
            break;
        };
        recovered_history.push(message.clone());
        recovered_attachments.push(PromptIngressAttachment {
            message: message.clone(),
            payload: payload.clone(),
            rendered,
        });
    }
    (recovered_history, recovered_attachments)
}

/// Install per-turn ingress state for ordinary turns while preserving an
/// enclosing request-context scope. The user-row append fills the actual
/// prompt ID before preparation projects any staged rows.
pub(crate) async fn scope_if_missing<T, F: Future<Output = Result<T, OrchestratorError>>>(
    orchestrator: &ConversationOrchestrator,
    future: F,
) -> Result<T, OrchestratorError> {
    if REQUEST_CONTEXT.try_with(|_| ()).is_ok() {
        // Explicit request-context wrappers own the state, while this driver
        // owns turn_gate. Settle their accepted batch before releasing it too.
        let output = future.await;
        finalize_prompt_context_output(orchestrator, output).await
    } else {
        REQUEST_CONTEXT
            .scope(
                PromptContext {
                    prompt_id: std::sync::Mutex::new(MessageId::new()),
                    rows: Vec::new(),
                    turn_projection: std::sync::Mutex::new(None),
                    transcript_attachment: std::sync::Mutex::new(None),
                    staged_ingress_attachments: std::sync::Mutex::new(None),
                    ingress_batch: std::sync::Mutex::new(PromptIngressBatch::default()),
                    next_model_step_ingress_kind: std::sync::Mutex::new(None),
                    deferred_tools_projection_facts: std::sync::Mutex::new(None),
                    prompt_policies: std::sync::Mutex::new(std::collections::HashMap::new()),
                    system_prompt_policy: std::sync::Mutex::new(None),
                    pending_prompt_source_vector: std::sync::Mutex::new(None),
                },
                async {
                    let output = future.await;
                    // The finalizer is gated by the explicit assembly mark:
                    // an early blocked submit or preparation error must not
                    // turn unconsumed staged rows into durable NAr history.
                    finalize_prompt_context_output(orchestrator, output).await
                },
            )
            .await
    }
}

pub(crate) fn set_deferred_tools_projection_facts(facts: DeferredToolsProjectionFacts) {
    let _ = REQUEST_CONTEXT.try_with(|context| {
        *context
            .deferred_tools_projection_facts
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(facts);
    });
}

pub(crate) fn deferred_tools_projection_facts() -> Option<DeferredToolsProjectionFacts> {
    REQUEST_CONTEXT
        .try_with(|context| {
            context
                .deferred_tools_projection_facts
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone()
        })
        .ok()
        .flatten()
}

/// Apply Native's per-UUID latch before the staged record is durably accepted.
pub(crate) fn is_staged_name_only_announcement(id: MessageId) -> bool {
    REQUEST_CONTEXT
        .try_with(|context| {
            let id = id.to_string();
            let matches = |row: &PromptIngressAttachment| {
                deferred_name_only_announcements(&row.payload).any(|announced| announced == id)
            };
            {
                let staged = context
                    .staged_ingress_attachments
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                let Some(rows) = staged.as_ref() else {
                    return false;
                };
                if rows.iter().any(&matches) {
                    return true;
                }
            }
            context
                .ingress_batch
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .producer_rows
                .iter()
                .flat_map(|(_, rows)| rows)
                .any(matches)
        })
        .unwrap_or(false)
}

async fn finalize_prompt_context_output<T>(
    orchestrator: &ConversationOrchestrator,
    output: Result<T, OrchestratorError>,
) -> Result<T, OrchestratorError> {
    let finalization = match finalize_prompt_ingress_batch(orchestrator, None).await {
        Ok(()) => Ok(()),
        Err(first_error) => match finalize_prompt_ingress_batch(orchestrator, None).await {
            Ok(()) => Ok(()),
            Err(retry_error) => {
                tracing::error!(
                    first_error = %first_error,
                    retry_error = %retry_error,
                    "accepted prompt history finalization failed twice"
                );
                Err(retry_error)
            }
        },
    };
    match finalization {
        Ok(()) => output,
        Err(finalize_error) => match output {
            Ok(_) => Err(finalize_error),
            Err(original_error) => {
                tracing::error!(
                    error = %finalize_error,
                    "failed to finalize accepted prompt history after turn error"
                );
                Err(original_error)
            }
        },
    }
}

/// Buffer Native Qe history rows only while this request owns an unfinalized
/// NAr batch. Their UUIDs are allocated now so retries retain identity.
pub(crate) fn buffer_native_prompt_expansion_rows(
    rows: &[Utf16JsonProjection],
    row_ids: &[MessageId],
    durable_once: bool,
) -> Result<bool, OrchestratorError> {
    if rows.len() != row_ids.len() {
        return Err(OrchestratorError::Internal(format!(
            "pending prompt hook identity count mismatch: {} rows, {} ids",
            rows.len(),
            row_ids.len()
        )));
    }
    match REQUEST_CONTEXT.try_with(|context| {
            let staged = context
                .staged_ingress_attachments
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .is_some();
            let mut batch = context
                .ingress_batch
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if !staged || batch.finalized {
                return Ok(false);
            }
            for (index, row) in rows.iter().enumerate() {
                let row_id = row_ids[index];
                if durable_once {
                    if let Some(existing) = batch
                        .buffered_prompt_history_appends
                        .iter()
                        .find_map(|append| match append {
                            BufferedPromptHistoryAppend::NativePromptExpansion {
                                row: existing_row,
                                row_id: existing_id,
                                durable_once: existing_once,
                            } if *existing_id == row_id && *existing_once => {
                                Some(existing_row)
                            }
                            _ => None,
                        })
                    {
                        if existing == row {
                            continue;
                        }
                        return Err(OrchestratorError::Internal(format!(
                            "pending prompt hook UUID {row_id} was retried with different source content"
                        )));
                    }
                }
                // The request snapshot predates this flush. Include the submit
                // attachment once, after the staged ingress and expansion rows.
                if ConversationOrchestrator::is_native_submit_context(row) {
                    batch.buffered_prompt_submit_row_ids.push(row_id);
                }
                batch
                    .buffered_prompt_history_appends
                    .push_back(BufferedPromptHistoryAppend::NativePromptExpansion {
                        row: row.clone(),
                        row_id,
                        durable_once,
                    });
            }
            Ok(true)
        }) {
        Ok(result) => result,
        Err(_) => Ok(false),
    }
}

/// Keep the host prompt.submit sidecar behind a Qe batch when it was produced
/// after that batch. Callers that have no buffered Qe rows retain the existing
/// immediate persistence path.
pub(crate) fn buffer_mod_prompt_context_after_upe(
    context_projection: &Utf16JsonProjection,
) -> Option<MessageId> {
    REQUEST_CONTEXT
        .try_with(|context| {
            let staged = context
                .staged_ingress_attachments
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .is_some();
            let mut batch = context
                .ingress_batch
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if !staged
                || batch.finalized
                || !batch.buffered_prompt_history_appends.iter().any(|append| {
                    matches!(
                        append,
                        BufferedPromptHistoryAppend::NativePromptExpansion { .. }
                    )
                })
            {
                return None;
            }
            let message_id = MessageId::new();
            batch.buffered_prompt_history_appends.push_back(
                BufferedPromptHistoryAppend::ModPromptSubmit {
                    context: context_projection.clone(),
                    message_id,
                },
            );
            if !batch.buffered_prompt_submit_row_ids.contains(&message_id) {
                batch.buffered_prompt_submit_row_ids.push(message_id);
            }
            Some(message_id)
        })
        .unwrap_or(None)
}

/// Exact buffered submit rows after the NAr/UPE commit completes. UPE
/// identities come from the current-query runtime set; this scope-local set
/// excludes historical attachments and staged NAr rows.
pub(crate) fn finalized_buffered_prompt_submit_row_ids() -> std::collections::HashSet<MessageId> {
    REQUEST_CONTEXT
        .try_with(|context| {
            let batch = context
                .ingress_batch
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if batch.finalized {
                batch
                    .buffered_prompt_submit_row_ids
                    .iter()
                    .copied()
                    .collect()
            } else {
                std::collections::HashSet::new()
            }
        })
        .unwrap_or_default()
}

pub(crate) fn pop_buffered_prompt_history_append() -> Option<BufferedPromptHistoryAppend> {
    REQUEST_CONTEXT
        .try_with(|context| {
            context
                .ingress_batch
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .buffered_prompt_history_appends
                .pop_front()
        })
        .ok()
        .flatten()
}

pub(crate) fn restore_buffered_prompt_history_append_front(append: BufferedPromptHistoryAppend) {
    let _ = REQUEST_CONTEXT.try_with(|context| {
        context
            .ingress_batch
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .buffered_prompt_history_appends
            .push_front(append);
    });
}

/// Stage the common typed prompt-ingress rows after the original user row is
/// appended. Native collects the complete NAr batch before its first durable
/// attachment append, so placement is selected later after MCP/deferred
/// producers have contributed their rows.
pub(crate) async fn persist_prompt_ingress_after_user(
    orchestrator: &ConversationOrchestrator,
    prompt_id: MessageId,
    kind: PromptIngressKind,
) -> Result<(), lingxi_core::settings::SettingsError> {
    if matches!(
        kind,
        PromptIngressKind::DirectBash | PromptIngressKind::LocalSkill
    ) {
        let _ = REQUEST_CONTEXT.try_with(|context| {
            *context
                .next_model_step_ingress_kind
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(kind);
        });
    }
    if kind == PromptIngressKind::DirectBash {
        return Ok(());
    }
    // App Chat owns a self-contained transcript and an explicit system/tool
    // catalog. Native's ambient attachment producers carry separate replay
    // state that does not belong to this profile's conversation history.
    if orchestrator.is_persistent_app_chat() {
        return Ok(());
    }
    let fallback_pending = unknown_command_fallback_pending();
    if !should_stage_prompt_ingress(kind, fallback_pending) {
        return Ok(());
    }
    let _ = REQUEST_CONTEXT.try_with(|context| {
        *context
            .prompt_id
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = prompt_id;
    });

    // Request-context scopes need an identity-stable projection for PTL and
    // fallback rebuilds. A sealed empty batch is distinct from no staging;
    // normal turns already retain these durable rows in session history.
    let staged_already = REQUEST_CONTEXT
        .try_with(|context| {
            context
                .staged_ingress_attachments
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .is_some()
        })
        .unwrap_or(false);
    if !staged_already {
        let _ = REQUEST_CONTEXT.try_with(|context| {
            context
                .ingress_batch
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .stage_listing_membership = true;
        });
        let mut staged = Vec::new();
        staged.extend(orchestrator.environment_prompt_ingress_attachments().await);
        if let Some(model) = orchestrator.model_prompt_ingress_attachment().await {
            staged.push(model);
        }
        staged.extend(orchestrator.prompt_ingress_listing_attachments().await?);
        if let Some(is_regular_user) = total_tokens_ingress_reanchor(kind, fallback_pending) {
            if let Some(reminder) = orchestrator
                .total_tokens_prompt_ingress_attachment(is_regular_user)
                .await
            {
                staged.push(reminder);
            }
        }
        if let Some(reminder) = orchestrator.budget_usd_prompt_ingress_attachment().await {
            staged.push(reminder);
        }

        let (_, recovered) = current_prompt_ingress_rows_after_user(orchestrator, prompt_id).await;
        let recovered_ids = recovered
            .iter()
            .map(|row| row.message.id())
            .collect::<Vec<_>>();
        for row in recovered {
            if !staged
                .iter()
                .any(|staged_row| staged_row.message.id() == row.message.id())
            {
                staged.push(row);
            }
        }

        let _ = REQUEST_CONTEXT.try_with(|context| {
            *context
                .staged_ingress_attachments
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(staged);
        });
        let _ = REQUEST_CONTEXT.try_with(|context| {
            context
                .ingress_batch
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .append_attempted_ids
                .extend(recovered_ids);
        });
    }
    Ok(())
}

/// Classify a submitted ordinary row from the task-local source. A typed
/// LocalSkill caller supplies the trusted companion class explicitly; an
/// unknown-command fallback remains `Other` so it opens its initial collector
/// without borrowing the regular-user token/re-anchor bit.
pub(crate) fn prompt_ingress_kind_for_user_submission(is_local_skill: bool) -> PromptIngressKind {
    if is_local_skill {
        PromptIngressKind::LocalSkill
    } else if has_unknown_command_fallback() {
        PromptIngressKind::Other
    } else {
        PromptIngressKind::RegularUser
    }
}

/// Whether the current request owns the Native unknown-command fallback row.
pub(crate) fn pending_model_step_ingress_kind() -> Option<PromptIngressKind> {
    REQUEST_CONTEXT
        .try_with(|context| {
            *context
                .next_model_step_ingress_kind
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
        })
        .ok()
        .flatten()
}

pub(crate) fn take_model_step_ingress_kind() -> Option<PromptIngressKind> {
    REQUEST_CONTEXT
        .try_with(|context| {
            context
                .next_model_step_ingress_kind
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .take()
        })
        .ok()
        .flatten()
}

pub(crate) fn has_unknown_command_fallback() -> bool {
    REQUEST_CONTEXT
        .try_with(|context| {
            context
                .transcript_attachment
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .as_ref()
                .is_some_and(|attachment| {
                    attachment.payload.string_at("/type") == Some("unknown_command_fallback")
                })
        })
        .unwrap_or(false)
}

/// The fallback collector is a one-shot request-ingress lane. Once its staged
/// batch has been finalized, later `Other` model steps are real tool
/// continuations and use the existing false/reanchor-false token path.
pub(crate) fn unknown_command_fallback_pending() -> bool {
    has_unknown_command_fallback() && !prompt_ingress_batch_finalized()
}

fn should_stage_prompt_ingress(kind: PromptIngressKind, fallback_pending: bool) -> bool {
    match kind {
        PromptIngressKind::RegularUser | PromptIngressKind::LocalSkill => true,
        PromptIngressKind::Other => fallback_pending,
        PromptIngressKind::DirectBash => false,
    }
}

/// Native's unknown-command collector has no regular-user ingress (`e === null`),
/// so it still stages total tokens without reanchoring the task budget. Once
/// the fallback batch is finalized, real continuations use the engine collector.
fn total_tokens_ingress_reanchor(kind: PromptIngressKind, fallback_pending: bool) -> Option<bool> {
    match kind {
        PromptIngressKind::RegularUser => Some(true),
        PromptIngressKind::Other if fallback_pending => Some(false),
        PromptIngressKind::Other
        | PromptIngressKind::LocalSkill
        | PromptIngressKind::DirectBash => None,
    }
}

fn native_nar_ingress_eligible(
    kind: PromptIngressKind,
    fallback_present: bool,
    staged_batch_present: bool,
    batch_finalized: bool,
) -> bool {
    match kind {
        PromptIngressKind::RegularUser => true,
        PromptIngressKind::LocalSkill => staged_batch_present,
        PromptIngressKind::Other => fallback_present && !batch_finalized,
        PromptIngressKind::DirectBash => false,
    }
}

/// Native NAr eligibility is per model step, not sticky to a whole turn.
/// Skills need their staged initial batch; the typed fallback is eligible only
/// until that one-shot batch is finalized; regular users retain the existing
/// collector behavior.
pub(crate) fn is_native_nar_ingress(kind: PromptIngressKind) -> bool {
    REQUEST_CONTEXT
        .try_with(|context| {
            let fallback_present = context
                .transcript_attachment
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .as_ref()
                .is_some_and(|attachment| {
                    attachment.payload.string_at("/type") == Some("unknown_command_fallback")
                });
            let staged_batch_present = context
                .staged_ingress_attachments
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .is_some();
            let batch_finalized = context
                .ingress_batch
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .finalized;
            native_nar_ingress_eligible(
                kind,
                fallback_present,
                staged_batch_present,
                batch_finalized,
            )
        })
        .unwrap_or(false)
}

/// Mark the request-owned batch after preparation has assembled every
/// current Native NAr row. Scope cleanup may retry durable appends only after
/// this point; earlier hook blocks and preparation errors never reach NAr.
pub(crate) fn mark_native_request_assembly_accepted() {
    let _ = REQUEST_CONTEXT.try_with(|context| {
        let mut batch = context
            .ingress_batch
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if !batch.finalized {
            batch.native_request_assembly_accepted = true;
        }
    });
}

/// Select and persist the complete first user-prompt attachment batch once.
/// All stateful producers cache their result in the task-local batch before
/// this point, including empty results.
pub(crate) async fn finalize_prompt_ingress_batch(
    orchestrator: &ConversationOrchestrator,
    cancel: Option<&CancellationToken>,
) -> Result<(), OrchestratorError> {
    let enabled = std::env::var("CLAUDE_CODE_SESSION_START_ANNOUNCEMENTS_BEFORE_PROMPT")
        .ok()
        .is_some_and(|value| !value.is_empty());
    finalize_prompt_ingress_batch_with_enabled(orchestrator, enabled, cancel).await
}

#[cfg(test)]
pub(crate) async fn finalize_prompt_ingress_batch_for_test(
    orchestrator: &ConversationOrchestrator,
    enabled: bool,
) {
    mark_native_request_assembly_accepted();
    finalize_prompt_ingress_batch_with_enabled(orchestrator, enabled, None)
        .await
        .expect("test prompt-ingress finalization succeeds");
}

#[cfg(test)]
pub(crate) async fn finalize_prompt_ingress_batch_with_cancel_for_test(
    orchestrator: &ConversationOrchestrator,
    enabled: bool,
    cancel: &CancellationToken,
) {
    mark_native_request_assembly_accepted();
    finalize_prompt_ingress_batch_with_enabled(orchestrator, enabled, Some(cancel))
        .await
        .expect("test prompt-ingress finalization succeeds");
}

async fn finalize_prompt_ingress_batch_with_enabled(
    orchestrator: &ConversationOrchestrator,
    enabled: bool,
    cancel: Option<&CancellationToken>,
) -> Result<(), OrchestratorError> {
    let Some((prompt_id, mut staged, api_system_rows, prompt_compacted)) = REQUEST_CONTEXT
        .try_with(|context| {
            let batch = context
                .ingress_batch
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if batch.finalized || !batch.native_request_assembly_accepted {
                return None;
            }
            let base_rows = context
                .staged_ingress_attachments
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let base_rows = base_rows.as_ref()?;
            let staged = base_rows
                .iter()
                .cloned()
                .chain(
                    batch
                        .producer_rows
                        .iter()
                        .flat_map(|(_, rows)| rows.iter().cloned()),
                )
                .collect::<Vec<_>>();
            let api_system_rows = batch
                .api_system_rows
                .iter()
                .flat_map(|(_, rows)| rows.iter().cloned())
                .collect::<Vec<_>>();
            Some((
                *context
                    .prompt_id
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner),
                staged,
                api_system_rows,
                batch.prompt_compacted,
            ))
        })
        .ok()
        .flatten()
    else {
        // No request-owned ingress batch exists on ordinary continuation steps;
        // their typed reminders use the ordinary direct-persistence path.
        return Ok(());
    };
    sort_prompt_ingress_source_order(&mut staged);

    let sdk_query_source = crate::config::sanitize_query_source(&orchestrator.config.query_source)
        == crate::config::QUERY_SOURCE_SDK;
    let placement_enabled = enabled && sdk_query_source;
    let (prior_history, user_message, model, profile, trusted_closing_ids) = {
        let session = orchestrator.session.lock().await;
        let current_index = session
            .history
            .iter()
            .position(|message| message.id() == prompt_id);
        let prior_end = match current_index {
            Some(index) => index,
            None if prompt_compacted => session.history.len(),
            None => {
                return Err(OrchestratorError::Internal(
                    "accepted prompt-ingress history row is missing during finalization".into(),
                ));
            }
        };
        // Prompt identity validation above applies even when placement is
        // disabled. Only the selector needs owned copies of these messages.
        let prior_history = if placement_enabled {
            session.history[..prior_end].to_vec()
        } else {
            Vec::new()
        };
        let user_message = if placement_enabled {
            current_index.map(|index| session.history[index].clone())
        } else {
            None
        };
        (
            prior_history,
            user_message,
            session.model.clone(),
            session.model_profile.clone(),
            session.native_request_history.synthetic_closing_ids.clone(),
        )
    };
    let mut typed_attachment_ids = std::collections::HashSet::new();
    let mut raw_attachment_types = std::collections::HashMap::new();
    {
        let attachments = orchestrator
            .transcript
            .model_reminder_attachments
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for (id, payload) in attachments.iter() {
            typed_attachment_ids.insert(*id);
            if let Some(attachment_type) = payload.string_at("/type") {
                raw_attachment_types.insert(*id, attachment_type.to_owned());
            }
        }
    }

    for attachment in &staged {
        let id = attachment.message.id();
        typed_attachment_ids.insert(id);
        if let Some(attachment_type) = attachment.payload.string_at("/type") {
            raw_attachment_types.insert(id, attachment_type.to_owned());
        }
    }
    let current_turn_messages = if placement_enabled {
        user_message
            .into_iter()
            .chain(staged.iter().map(|attachment| attachment.message.clone()))
            .collect::<Vec<_>>()
    } else {
        Vec::new()
    };
    let model_supported = placement_enabled
        && orchestrator
            .api
            .supports_native_mid_conversation_system(&model, profile.as_deref());
    let selected = REQUEST_CONTEXT
        .try_with(|context| {
            let mut batch = context
                .ingress_batch
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            batch
                .selected_before_closing_line_ids
                .get_or_insert_with(|| {
                    super::conversation::closing_placement::select_current_before_closing_line_ids(
                        placement_enabled,
                        model_supported,
                        &prior_history,
                        &current_turn_messages,
                        &typed_attachment_ids,
                        &raw_attachment_types,
                        &trusted_closing_ids,
                    )
                })
                .clone()
        })
        .ok()
        .unwrap_or_default();
    if !selected.is_empty() {
        orchestrator
            .session
            .lock()
            .await
            .native_request_history
            .before_closing_line_ids
            .extend(selected);
    }

    // Cancellation at the placement boundary must leave the selected ID set
    // intact while deferring every durable append. A retry in this same ingress
    // scope reuses that selection and the producer caches above.
    #[cfg(test)]
    if let Ok(gate) = PROMPT_INGRESS_PLACEMENT_TEST_GATE.try_with(std::sync::Arc::clone) {
        gate.pause_once().await;
    }
    if cancel.is_some_and(CancellationToken::is_cancelled) {
        return Ok(());
    }

    // Placement uses the staged candidates above; admission itself is an
    // effect. Publish nothing when cancellation won the placement boundary.
    // Once admission starts, finish the same ordered history/JSONL transaction
    // before the driver may append its interruption row. The guard also covers
    // the interval before the first writer sets append_started.
    let ingress_commit = preparation_commit_scope();
    if !api_system_rows.is_empty() {
        let mut session = orchestrator.session.lock().await;
        for row in &api_system_rows {
            if !session
                .history
                .iter()
                .any(|message| message.id() == row.id())
            {
                session.history.push(row.clone());
            }
        }
    }
    orchestrator
        .append_accepted_prompt_ingress_reminders(&staged)
        .await;
    #[cfg(test)]
    pause_after_ingress_admission_for_test().await;

    // API-system tool changes are request-normalization rows, not Native NAr
    // attachments. Even though they are excluded from the placement selector,
    // their first durable write must follow that one complete-batch decision.
    // The commit boundary covers them together with the attachment rows so a
    // cancellation cannot leave the transcript tip ahead of staged delta state.
    for message in api_system_rows {
        let should_append = REQUEST_CONTEXT
            .try_with(|context| {
                context
                    .ingress_batch
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .append_attempted_ids
                    .insert(message.id())
            })
            .unwrap_or(true);
        if should_append {
            let _ = REQUEST_CONTEXT.try_with(|context| {
                context
                    .ingress_batch
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .append_started = true;
            });
            orchestrator.persist_message_to_jsonl(&message).await;
        }
    }

    for attachment in &staged {
        let should_append = REQUEST_CONTEXT
            .try_with(|context| {
                context
                    .ingress_batch
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .append_attempted_ids
                    .insert(attachment.message.id())
            })
            .unwrap_or(true);
        if should_append {
            let _ = REQUEST_CONTEXT.try_with(|context| {
                context
                    .ingress_batch
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .append_started = true;
            });
            orchestrator
                .persist_staged_prompt_ingress_reminder(attachment)
                .await;
        }
    }

    // Retire delivered identities before later fallible hook-history work.
    // A failure there must not offer already-published rows to the next query.
    for membership in take_prompt_listing_memberships(&staged) {
        orchestrator
            .commit_prompt_listing_membership(membership)
            .await;
    }
    orchestrator.complete_changed_file_reminders(&staged);

    // NAr rows are now live and durable. Qe's current hook history follows
    // them in both Native request and transcript order.
    orchestrator.flush_buffered_prompt_history_appends().await?;

    let attachment = REQUEST_CONTEXT
        .try_with(|context| {
            let mut batch = context
                .ingress_batch
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if batch.transcript_fallback_attempted {
                return None;
            }
            let attachment = context
                .transcript_attachment
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .take();
            batch.transcript_fallback_attempted = attachment.is_some();
            attachment
        })
        .ok()
        .flatten();
    if let Some(attachment) = attachment {
        let _ = REQUEST_CONTEXT.try_with(|context| {
            context
                .ingress_batch
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .append_started = true;
        });
        let attachment_kind = attachment.payload.string_at("/type").map(str::to_owned);
        let model_row = REQUEST_CONTEXT
            .try_with(|context| {
                context
                    .rows
                    .iter()
                    .find(|row| row.id() == attachment.message_id)
                    .cloned()
            })
            .ok()
            .flatten();
        if let Some(model_row) = model_row {
            let mut session = orchestrator.session.lock().await;
            orchestrator
                .transcript
                .model_reminder_attachments
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .insert(model_row.id(), attachment.payload.clone());
            if !session
                .history
                .iter()
                .any(|message| message.id() == model_row.id())
            {
                session.history.push(model_row.clone());
            }
            drop(session);
            orchestrator
                .persist_request_context_attachment_to_jsonl(attachment)
                .await;
            if let Some(kind) = attachment_kind {
                orchestrator
                    .register_mod_persisted_attachment(
                        &model_row,
                        &kind,
                        serde_json::json!({"kind":"engine"}),
                    )
                    .await;
            }
        } else {
            orchestrator
                .persist_request_context_attachment_to_jsonl(attachment)
                .await;
        }
    }
    let _ = REQUEST_CONTEXT.try_with(|context| {
        let mut batch = context
            .ingress_batch
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        batch.finalized = true;
        batch.finalized_notify.notify_one();
    });
    drop(ingress_commit);
    Ok(())
}

pub(crate) fn has_staged_prompt_ingress_attachments() -> bool {
    REQUEST_CONTEXT
        .try_with(|context| {
            context
                .staged_ingress_attachments
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .is_some()
        })
        .unwrap_or(false)
}

/// Read the sealed initial ingress batch for each preparation attempt. `None`
/// means this request has no ingress scope or staging has not run yet;
/// `Some(vec![])` means the eligible producers ran and emitted no rows. The
/// task-local owns the batch for the full turn scope, so a cancelled/failed
/// preparation can be retried with the same IDs.
pub(crate) fn staged_prompt_ingress_attachments() -> Option<Vec<PromptIngressAttachment>> {
    REQUEST_CONTEXT
        .try_with(|context| {
            let base = context
                .staged_ingress_attachments
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone()?;
            let batch = context
                .ingress_batch
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let mut rows = base
                .into_iter()
                .chain(
                    batch
                        .producer_rows
                        .iter()
                        .flat_map(|(_, rows)| rows.iter().cloned()),
                )
                .collect::<Vec<_>>();
            sort_prompt_ingress_source_order(&mut rows);
            Some(rows)
        })
        .unwrap_or(None)
}

/// Read a producer's cached typed result. `Some(vec![])` means it ran once and
/// emitted no rows; `None` means the producer has not run in this task scope.
pub(crate) fn prompt_ingress_producer_rows(producer: &str) -> Option<Vec<PromptIngressAttachment>> {
    REQUEST_CONTEXT
        .try_with(|context| {
            let batch = context
                .ingress_batch
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            batch
                .producer_rows
                .iter()
                .find(|(name, _)| name == producer)
                .map(|(_, rows)| rows.clone())
        })
        .unwrap_or(None)
}

/// Cache model-only API-system changes produced from the initial Native NAr
/// rows. The rows are staged in history now and durably appended by the same
/// first-batch finalizer, after placement has been selected for all typed
/// attachments. They are deliberately excluded from attachment placement.
pub(crate) async fn prompt_ingress_api_system_rows_or_else<F>(
    orchestrator: &ConversationOrchestrator,
    producer: &str,
    produce: F,
) -> Vec<ConversationMessage>
where
    F: FnOnce() -> Vec<ConversationMessage>,
{
    let fresh_step = if prompt_ingress_batch_finalized() {
        let session = orchestrator.session.lock().await;
        !prompt_ingress_owner_is_current(&session.history, |id| {
            session.injected_message_sources.contains_key(id)
        })
    } else {
        false
    };
    if fresh_step {
        let rows = produce();
        remember_current_tool_change_rows(&rows);
        if rows.is_empty() {
            return rows;
        }
        let commit = preparation_commit_scope();
        {
            let mut session = orchestrator.session.lock().await;
            for row in &rows {
                if !session
                    .history
                    .iter()
                    .any(|current| current.id() == row.id())
                {
                    session.history.push(row.clone());
                }
            }
        }
        for row in &rows {
            orchestrator.persist_message_to_jsonl(row).await;
        }
        drop(commit);
        return rows;
    }
    let cached = REQUEST_CONTEXT
        .try_with(|context| {
            context
                .ingress_batch
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .api_system_rows
                .iter()
                .find(|(name, _)| name == producer)
                .map(|(_, rows)| rows.clone())
        })
        .unwrap_or(None);
    let rows = if let Some(rows) = cached {
        rows
    } else {
        let produced = produce();
        REQUEST_CONTEXT
            .try_with(|context| {
                let mut batch = context
                    .ingress_batch
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if batch.finalized {
                    return produced.clone();
                }
                if let Some((_, rows)) = batch
                    .api_system_rows
                    .iter()
                    .find(|(name, _)| name == producer)
                {
                    return rows.clone();
                }
                batch
                    .api_system_rows
                    .push((producer.to_owned(), produced.clone()));
                produced.clone()
            })
            .unwrap_or_else(|_| produced.clone())
    };

    // Initial API-system rows stay staged beside the NAr batch. Their live
    // admission and JSONL append share the finalizer's short commit boundary.
    remember_current_tool_change_rows(&rows);
    rows
}

fn remember_current_tool_change_rows(rows: &[ConversationMessage]) {
    let _ = REQUEST_CONTEXT.try_with(|context| {
        context
            .ingress_batch
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .current_tool_change_rows = rows.to_vec();
    });
}

pub(crate) fn clear_current_tool_change_rows() {
    remember_current_tool_change_rows(&[]);
}

/// Apply the same current-step tool-change placement after initial assembly
/// and a physical retry rebuilt from durable history. Older steps stay put.
pub(crate) fn project_current_tool_change_rows(messages: &mut Vec<ConversationMessage>) {
    let rows = REQUEST_CONTEXT
        .try_with(|context| {
            context
                .ingress_batch
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .current_tool_change_rows
                .clone()
        })
        .unwrap_or_default();
    if rows.is_empty() {
        return;
    }
    let ids = rows
        .iter()
        .map(ConversationMessage::id)
        .collect::<std::collections::HashSet<_>>();
    messages.retain(|message| !ids.contains(&message.id()));
    let insertion_index = messages
        .iter()
        .rposition(|message| {
            matches!(
                message,
                ConversationMessage::User {
                    is_meta: false,
                    is_compact_summary: false,
                    ..
                }
            )
        })
        .unwrap_or(messages.len());
    messages.splice(insertion_index..insertion_index, rows);
}

/// Record one producer result before any later async hook or durable append can
/// yield. The first result wins, so retries reuse identical message IDs and do
/// not consume stateful producer state again.
pub(crate) async fn cache_prompt_ingress_producer_rows(
    orchestrator: &ConversationOrchestrator,
    producer: &str,
    rows: Vec<PromptIngressAttachment>,
) -> Option<Vec<PromptIngressAttachment>> {
    cache_prompt_ingress_producer_rows_with_completion(orchestrator, producer, rows, true).await
}

pub(crate) async fn cache_prompt_ingress_producer_rows_pending(
    orchestrator: &ConversationOrchestrator,
    producer: &str,
    rows: Vec<PromptIngressAttachment>,
) -> Option<Vec<PromptIngressAttachment>> {
    cache_prompt_ingress_producer_rows_with_completion(orchestrator, producer, rows, false).await
}

async fn cache_prompt_ingress_producer_rows_with_completion(
    _orchestrator: &ConversationOrchestrator,
    producer: &str,
    rows: Vec<PromptIngressAttachment>,
    completed: bool,
) -> Option<Vec<PromptIngressAttachment>> {
    let stored = REQUEST_CONTEXT
        .try_with(|context| {
            if context
                .staged_ingress_attachments
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .is_none()
            {
                return None;
            }
            let mut batch = context
                .ingress_batch
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if batch.finalized {
                return None;
            }
            if let Some(existing_index) = batch
                .producer_rows
                .iter()
                .position(|(name, _)| name == producer)
            {
                let existing = batch.producer_rows[existing_index].1.clone();
                if completed {
                    batch.completed_producers.insert(producer.to_owned());
                }
                return Some(existing);
            }
            batch
                .producer_rows
                .push((producer.to_owned(), rows.clone()));
            if completed {
                batch.completed_producers.insert(producer.to_owned());
            }
            Some(rows)
        })
        .ok()
        .flatten()?;
    Some(stored)
}

pub(crate) fn prompt_ingress_producer_is_complete(producer: &str) -> bool {
    REQUEST_CONTEXT
        .try_with(|context| {
            context
                .ingress_batch
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .completed_producers
                .contains(producer)
        })
        .unwrap_or(false)
}

/// Record a candidate's acknowledgement beside its stable row identity. The
/// returned false keeps unscoped/transient consumers on their immediate path.
pub(crate) fn stage_prompt_listing_membership(
    id: MessageId,
    membership: PromptListingMembership,
) -> bool {
    REQUEST_CONTEXT
        .try_with(|context| {
            let mut batch = context
                .ingress_batch
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if !batch.stage_listing_membership || batch.finalized {
                return false;
            }
            if !batch
                .listing_memberships
                .iter()
                .any(|(current, _)| *current == id)
            {
                batch.listing_memberships.push((id, membership));
            }
            true
        })
        .unwrap_or(false)
}

fn take_prompt_listing_memberships(
    accepted: &[PromptIngressAttachment],
) -> Vec<PromptListingMembership> {
    let ids = accepted
        .iter()
        .map(|row| row.message.id())
        .collect::<std::collections::HashSet<_>>();
    REQUEST_CONTEXT
        .try_with(|context| {
            let mut batch = context
                .ingress_batch
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let mut ready = Vec::new();
            batch.listing_memberships.retain(|(id, membership)| {
                if ids.contains(id) {
                    ready.push(membership.clone());
                    false
                } else {
                    true
                }
            });
            ready
        })
        .unwrap_or_default()
}

pub(crate) async fn complete_prompt_ingress_producer_rows(
    _orchestrator: &ConversationOrchestrator,
    producer: &str,
    rows: Vec<PromptIngressAttachment>,
) -> Option<Vec<PromptIngressAttachment>> {
    let (found_producer, stored) = REQUEST_CONTEXT
        .try_with(|context| {
            let mut batch = context
                .ingress_batch
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let Some(index) = batch
                .producer_rows
                .iter_mut()
                .position(|(name, _)| name == producer)
            else {
                return (false, Vec::new());
            };
            batch.producer_rows[index].1 = rows.clone();
            batch.completed_producers.insert(producer.to_owned());
            (true, rows)
        })
        .ok()?;
    if !found_producer {
        return None;
    }
    Some(stored)
}

/// Run one ingress producer only when its task-local result has not already
/// been recorded. The result is cached synchronously before this helper awaits
/// any history staging, so retries keep the same IDs and state transition.
pub(crate) async fn prompt_ingress_producer_rows_or_else<F, Fut>(
    orchestrator: &ConversationOrchestrator,
    producer: &str,
    produce: F,
) -> Vec<PromptIngressAttachment>
where
    F: FnOnce() -> Fut,
    Fut: Future<Output = Vec<PromptIngressAttachment>>,
{
    if let Some(rows) = prompt_ingress_producer_rows(producer) {
        return rows;
    }
    let rows = produce().await;
    cache_prompt_ingress_producer_rows(orchestrator, producer, rows.clone())
        .await
        .unwrap_or(rows)
}

/// Fallible counterpart for producers whose source projection can fail. The
/// result is cached only after successful production, so a failed attempt does
/// not become a sealed empty batch on retry.
pub(crate) async fn prompt_ingress_producer_rows_or_else_fallible<F, Fut>(
    orchestrator: &ConversationOrchestrator,
    producer: &str,
    produce: F,
) -> Result<Vec<PromptIngressAttachment>, lingxi_core::settings::SettingsError>
where
    F: FnOnce() -> Fut,
    Fut:
        Future<Output = Result<Vec<PromptIngressAttachment>, lingxi_core::settings::SettingsError>>,
{
    if let Some(rows) = prompt_ingress_producer_rows(producer) {
        return Ok(rows);
    }
    let rows = produce().await?;
    Ok(
        cache_prompt_ingress_producer_rows(orchestrator, producer, rows.clone())
            .await
            .unwrap_or(rows),
    )
}

/// Find one typed row in the request-owned ingress batch. A retry after the
/// first preparation reuses this identity and its already-consumed producer
/// state instead of computing the attachment again.
pub(crate) fn staged_prompt_ingress_attachment(
    attachment_type: &str,
) -> Option<PromptIngressAttachment> {
    staged_prompt_ingress_attachments()?
        .into_iter()
        .find(|row| row.payload.string_at("/type") == Some(attachment_type))
}

/// The user row owned by an unfinalized prompt-ingress batch.
///
/// Proactive auto compact runs after that row was persisted, but before its
/// initial NAr batch is finalized. Once finalized, later model steps treat that
/// user row as ordinary prior history and may compact it normally.
pub(crate) fn pending_ingress_prompt_id() -> Option<MessageId> {
    REQUEST_CONTEXT
        .try_with(|context| {
            let batch = context
                .ingress_batch
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if batch.finalized
                || context
                    .staged_ingress_attachments
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .is_none()
            {
                return None;
            }
            Some(
                *context
                    .prompt_id
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner),
            )
        })
        .ok()
        .flatten()
}

/// Mark the current ingress prompt compacted only when its exact ID still owns
/// this unfinalized task-local batch. The caller must have observed both a
/// successful compact commit and the prompt's absence from committed history.
pub(crate) fn mark_pending_ingress_prompt_compacted(prompt_id: MessageId) {
    let _ = REQUEST_CONTEXT.try_with(|context| {
        let mut batch = context
            .ingress_batch
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if batch.finalized
            || context
                .staged_ingress_attachments
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .is_none()
            || *context
                .prompt_id
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                != prompt_id
        {
            return;
        }
        batch.prompt_compacted = true;
    });
}

/// Whether the exact pending prompt has been removed by a successful compact.
pub(crate) fn pending_ingress_prompt_was_compacted() -> bool {
    REQUEST_CONTEXT
        .try_with(|context| {
            let batch = context
                .ingress_batch
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            !batch.finalized && batch.prompt_compacted
        })
        .unwrap_or(false)
}

/// Whether initial ingress producers have already been consumed for this task
/// scope. This includes a finalized empty batch, so a retry cannot run a
/// consume-once producer a second time.
pub(crate) fn prompt_ingress_batch_finalized() -> bool {
    REQUEST_CONTEXT
        .try_with(|context| {
            context
                .ingress_batch
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .finalized
        })
        .unwrap_or(false)
}

/// A later human prompt shares the outer query's task-local context, but does
/// not own its initial attachment cache or before-prompt projection. Preserve
/// the pending batch's existing admission behavior until it has been finalized.
pub(crate) fn prompt_ingress_owner_is_current(
    history: &[ConversationMessage],
    mut is_injected: impl FnMut(&MessageId) -> bool,
) -> bool {
    REQUEST_CONTEXT
        .try_with(|context| {
            if !context
                .ingress_batch
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .finalized
            {
                return true;
            }
            let prompt_id = *context
                .prompt_id
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            for row in history.iter().rev() {
                if row.id() == prompt_id {
                    return true;
                }
                if matches!(row, ConversationMessage::User {
                    id, content, is_meta: false, is_compact_summary: false,
                    turn_companion, ..
                } if *turn_companion != Some(Some(true))
                    && !is_injected(id)
                    && !content.iter().any(|block| matches!(block, ContentBlock::ToolResult { .. })))
                {
                    return false;
                }
            }
            false
        })
        .unwrap_or(false)
}

/// Whether the initial durable attachment batch has crossed its cancellation
/// boundary. Batched preparation must finish the finalizer after this point.
pub(crate) fn prompt_ingress_batch_append_started() -> bool {
    REQUEST_CONTEXT
        .try_with(|context| {
            context
                .ingress_batch
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .append_started
        })
        .unwrap_or(false)
}

/// Wait only for the initial batch's durable append boundary. Batched callers
/// can then return cancellation without waiting for the remaining preparation
/// snapshot work.
pub(crate) async fn wait_for_prompt_ingress_batch_finalized() {
    let Ok(notify) = REQUEST_CONTEXT.try_with(|context| {
        std::sync::Arc::clone(
            &context
                .ingress_batch
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .finalized_notify,
        )
    }) else {
        return;
    };
    loop {
        let notified = notify.notified();
        tokio::pin!(notified);
        if prompt_ingress_batch_finalized() {
            return;
        }
        notified.await;
    }
}

/// Snapshot prior context plus the current prompt's already accepted typed NAr
/// rows for Native producers that compare against the previous announcement.
/// If a committed pre-call compact consumed that exact pending prompt, use the
/// complete compacted history as the prior baseline; otherwise retain the
/// existing empty fallback for an absent/unscoped prompt.
pub(crate) async fn prior_history_for_current_prompt(
    orchestrator: &ConversationOrchestrator,
) -> Vec<ConversationMessage> {
    let Some(prompt_id) = REQUEST_CONTEXT
        .try_with(|context| {
            *context
                .prompt_id
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
        })
        .ok()
    else {
        return Vec::new();
    };
    let session = orchestrator.session.lock().await;
    let history = &session.history;
    let current_index = history.iter().position(|message| message.id() == prompt_id);
    match current_index {
        Some(index) => {
            let mut prior = history[..index].to_vec();
            let (accepted_rows, _) =
                current_prompt_ingress_rows_from_history(orchestrator, history, prompt_id);
            prior.extend(accepted_rows);
            prior
        }
        None if pending_ingress_prompt_was_compacted() => history.clone(),
        None => Vec::new(),
    }
}

/// Preserve a reminder's full UTF-16 rendered view as Native's JSONL cache.
pub(crate) fn rendered_system_message(
    message: &ConversationMessage,
) -> Option<Utf16JsonProjection> {
    let ConversationMessage::User { content, .. } = message else {
        return None;
    };
    let text = match content.first()? {
        ContentBlock::Text { text, .. } => {
            Utf16JsonProjection::root_string(text.clone(), text.encode_utf16().collect()).ok()?
        }
        ContentBlock::TextJsUtf16 {
            text,
            utf16_code_units,
            ..
        } => Utf16JsonProjection::root_string(text.clone(), utf16_code_units.clone()).ok()?,
        _ => return None,
    };
    let rendered_line = Utf16JsonProjection::object(vec![("content".into(), text)]).ok()?;
    Utf16JsonProjection::array(vec![rendered_line]).ok()
}

fn context_rows(
    mut context: Vec<Utf16JsonProjection>,
    transcript_attachment: Option<&RequestContextTranscriptAttachment>,
) -> Vec<ConversationMessage> {
    if context.is_empty() {
        if let Some(attachment) = transcript_attachment {
            if let Ok(content) = attachment.rendered.subprojection("/0/content") {
                context.push(content);
            }
        }
    }
    context
        .into_iter()
        .enumerate()
        .map(|(index, text)| {
            let row_attachment = (index == 0).then_some(transcript_attachment).flatten();
            let id = if let Some(attachment) = row_attachment {
                attachment.message_id
            } else {
                MessageId::new()
            };
            let is_meta = row_attachment
                .map(|attachment| {
                    request_context_attachment_is_meta(
                        &attachment.payload,
                        attachment.rendered_role,
                    )
                })
                .unwrap_or(true);
            let text_units = text.string_units("").unwrap_or_default();
            let text = text.string_at("").unwrap_or_default().to_owned();
            let mut row = if is_meta {
                ConversationMessage::user_meta(id, text.clone())
            } else {
                ConversationMessage::user(id, text.clone())
            };
            if let ConversationMessage::User { content, .. } = &mut row {
                *content = vec![ContentBlock::TextJsUtf16 {
                    text,
                    utf16_code_units: text_units,
                    citations: None,
                }];
            }
            row
        })
        .collect()
}

/// Record this turn's physical message ordering around the request-owned
/// rows. The IDs are stable across PTL and fallback history reconstruction.
///
/// Later requests replay the accepted ingress batch in its durable source
/// order, while reminder collectors run in another order and omit the deferred
/// tool delta. Give the batch its durable order here as well; otherwise the
/// second request changes the first user item and loses the cached prefix.
pub(crate) fn set_turn_projection(
    mut before_request_rows: Vec<MessageId>,
    after_request_rows: Vec<MessageId>,
) {
    if prompt_ingress_batch_finalized() {
        let accepted = staged_prompt_ingress_attachments()
            .unwrap_or_default()
            .iter()
            .map(|row| row.message.id())
            .collect::<Vec<_>>();
        restore_accepted_order(&mut before_request_rows, &accepted);
    }
    let _ = REQUEST_CONTEXT.try_with(|context| {
        *context
            .turn_projection
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) =
            Some((before_request_rows, after_request_rows));
    });
}

/// Order the accepted rows in `ids` as in `accepted`, adding any that are
/// missing. Every other row keeps its place among them.
fn restore_accepted_order(ids: &mut Vec<MessageId>, accepted: &[MessageId]) {
    for (index, id) in accepted.iter().enumerate() {
        if !ids.contains(id) {
            let position = ids
                .iter()
                .position(|other| accepted[index + 1..].contains(other))
                .unwrap_or(ids.len());
            ids.insert(position, *id);
        }
    }
    let mut ordered = accepted.iter();
    for id in ids.iter_mut().filter(|id| accepted.contains(id)) {
        if let Some(next) = ordered.next() {
            *id = *next;
        }
    }
}

/// Stop relocating durable request rows when the turn has moved past its
/// initial regular-user preparation. Generic request-only rows are still
/// reattached; rows already in history keep their durable position.
pub(crate) fn clear_turn_projection() {
    let _ = REQUEST_CONTEXT.try_with(|context| {
        *context
            .turn_projection
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
    });
}

/// Attach only when the corresponding real user row survived preparation.
/// Re-applying to an already prepared snapshot preserves each context row once
/// and keeps the Native reminder → request-only → shared-context order.
pub(crate) fn attach(messages: &mut Vec<ConversationMessage>) {
    let _ = REQUEST_CONTEXT.try_with(|context| {
        let prompt_id = *context
            .prompt_id
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if !messages.iter().any(|row| row.id() == prompt_id) {
            let request_ids = context
                .rows
                .iter()
                .map(ConversationMessage::id)
                .collect::<std::collections::HashSet<_>>();
            messages.retain(|row| !request_ids.contains(&row.id()));
            return;
        }

        let projection = context
            .turn_projection
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        let Some((before_request, after_request)) = projection else {
            let existing = messages
                .iter()
                .map(ConversationMessage::id)
                .collect::<std::collections::HashSet<_>>();
            let request_rows = context
                .rows
                .iter()
                .filter(|row| !existing.contains(&row.id()))
                .cloned()
                .collect::<Vec<_>>();
            if let Some(index) = messages.iter().position(|row| row.id() == prompt_id) {
                messages.splice(index..index, request_rows);
            }
            return;
        };
        let mut ordered_ids = before_request;
        ordered_ids.extend(context.rows.iter().map(ConversationMessage::id));
        ordered_ids.extend(after_request);
        let mut seen = std::collections::HashSet::new();
        ordered_ids.retain(|id| seen.insert(*id));
        let ids = ordered_ids
            .iter()
            .copied()
            .collect::<std::collections::HashSet<_>>();
        // `find` is first-match. Insert only the first row for each id.
        let mut context_rows_by_id = std::collections::HashMap::new();
        for row in context.rows.iter() {
            context_rows_by_id.entry(row.id()).or_insert(row);
        }
        let mut message_rows_by_id = std::collections::HashMap::new();
        for row in messages.iter() {
            message_rows_by_id.entry(row.id()).or_insert(row);
        }
        let ordered_rows = ordered_ids
            .iter()
            .filter_map(|id| {
                context_rows_by_id
                    .get(id)
                    .or_else(|| message_rows_by_id.get(id))
                    .map(|row| (*row).clone())
            })
            .collect::<Vec<_>>();
        messages.retain(|row| !ids.contains(&row.id()));
        if let Some(index) = messages.iter().position(|row| row.id() == prompt_id) {
            messages.splice(index..index, ordered_rows);
        }
    });
}

#[cfg(test)]
#[path = "request_context_staging_test.rs"]
pub(crate) mod staging_tests;

#[cfg(test)]
mod prompt_ingress_kind_tests {
    use super::*;

    #[test]
    fn stage_and_token_flags_are_separate_for_regular_skill_and_other() {
        use PromptIngressKind::{DirectBash, LocalSkill, Other, RegularUser};

        assert!(should_stage_prompt_ingress(RegularUser, false));
        assert!(should_stage_prompt_ingress(LocalSkill, false));
        assert!(should_stage_prompt_ingress(Other, true));
        assert!(!should_stage_prompt_ingress(Other, false));
        assert!(!should_stage_prompt_ingress(DirectBash, true));

        assert_eq!(
            total_tokens_ingress_reanchor(RegularUser, false),
            Some(true)
        );
        assert_eq!(total_tokens_ingress_reanchor(LocalSkill, true), None);
        assert_eq!(total_tokens_ingress_reanchor(Other, true), Some(false));
        assert_eq!(total_tokens_ingress_reanchor(Other, false), None);
        assert_eq!(total_tokens_ingress_reanchor(DirectBash, true), None);
    }

    #[test]
    fn model_step_collector_is_one_shot_for_fallback_and_staged_for_skill() {
        use PromptIngressKind::{DirectBash, LocalSkill, Other, RegularUser};

        assert!(native_nar_ingress_eligible(RegularUser, false, false, true));
        assert!(native_nar_ingress_eligible(LocalSkill, false, true, true));
        assert!(!native_nar_ingress_eligible(
            LocalSkill, false, false, false
        ));
        assert!(native_nar_ingress_eligible(Other, true, true, false));
        assert!(!native_nar_ingress_eligible(Other, true, true, true));
        assert!(!native_nar_ingress_eligible(Other, false, true, false));
        assert!(!native_nar_ingress_eligible(DirectBash, true, true, false));
    }

    #[tokio::test]
    async fn direct_bash_model_step_source_is_consumed_once() {
        let context = PromptContext {
            prompt_id: std::sync::Mutex::new(MessageId::new()),
            rows: Vec::new(),
            turn_projection: std::sync::Mutex::new(None),
            transcript_attachment: std::sync::Mutex::new(None),
            staged_ingress_attachments: std::sync::Mutex::new(None),
            ingress_batch: std::sync::Mutex::new(PromptIngressBatch::default()),
            next_model_step_ingress_kind: std::sync::Mutex::new(Some(
                PromptIngressKind::DirectBash,
            )),
            deferred_tools_projection_facts: std::sync::Mutex::new(None),
            prompt_policies: std::sync::Mutex::new(std::collections::HashMap::new()),
            system_prompt_policy: std::sync::Mutex::new(None),
            pending_prompt_source_vector: std::sync::Mutex::new(None),
        };
        REQUEST_CONTEXT
            .scope(context, async {
                assert_eq!(
                    pending_model_step_ingress_kind(),
                    Some(PromptIngressKind::DirectBash)
                );
                assert_eq!(
                    take_model_step_ingress_kind(),
                    Some(PromptIngressKind::DirectBash)
                );
                assert_eq!(take_model_step_ingress_kind(), None);
            })
            .await;
    }
}
