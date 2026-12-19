//! Queued-command registry + `command_lifecycle` frames — the substrate for
//! the stream-json interrupt receipt contract.
//!
//! ORACLE (2.1.220, verified live against the binary with a seeded queue —
//! three uuid-stamped `user` frames followed by `interrupt` control_requests):
//!
//! * `system/init` advertises `capabilities:
//!   ["interrupt_receipt_v1","interrupt_cancel_queued_v1","msg_lifecycle_v1"]`
//!   (binary: `gPp=[xsa,Jlb,Isa]`, spread into the init frame between
//!   `plugins` and `mcp_server_errors`).
//! * `interrupt_receipt_v1` — the interrupt control_response success payload
//!   carries `still_queued`: uuids of async user messages that SURVIVE the
//!   interrupt (queue-resident, not the in-flight turn's own uuid). Live:
//!   `{"still_queued":["…2","…3"]}` while `…1` was mid-turn.
//! * `interrupt_cancel_queued_v1` — `cancel_queued:true` on the request
//!   cancels every surviving uuid alongside the abort; the response is
//!   `{"still_queued":[],"cancelled":[…]}` (`still_queued` always empty), and
//!   each cancelled uuid gets a terminal `command_lifecycle` frame BEFORE the
//!   control_response. Repeat interrupts are idempotent (an already-cancelled
//!   uuid is neither still-queued nor re-cancelled).
//! * `msg_lifecycle_v1` — `command_lifecycle` data frames (binary `Kkm`):
//!   `{type:"command_lifecycle",command_uuid,state,uuid,session_id}` in that
//!   key order. Observed states for user messages: `queued` (accepted into the
//!   queue) → `started` (turn dispatch) → terminal `completed` / `cancelled`
//!   (interrupted turn or cancel_queued) / `discarded` (still queue-resident
//!   at stream teardown — binary `Hkm`).
//!
//! The port's queue is the bounded stdin-router → turn-loop mpsc channel,
//! which is opaque; this registry shadows it with the uuid list so the
//! interrupt handler can produce real `still_queued` / `cancelled` receipts
//! and the cancel mark survives until the turn loop dequeues the frame.

use std::collections::HashSet;
use std::sync::Arc;
use std::sync::Mutex;

use lingxi_core::types::utf16_json::Utf16JsonProjection;
use serde_json::json;
use serde_json::Value;

use crate::headless::stream_json::OutboundTx;
use crate::headless::stream_json_input::emit_raw_frame_queued;

#[path = "sdk_input_queue.rs"]
mod sdk_input_queue;
pub(super) use sdk_input_queue::SdkInputQueue;

/// A uuid-stamped async user message was accepted into the input queue.
pub const LIFECYCLE_QUEUED: &str = "queued";
/// The turn loop dequeued the message and is dispatching its turn.
pub const LIFECYCLE_STARTED: &str = "started";
/// Terminal: the turn ran to completion.
pub const LIFECYCLE_COMPLETED: &str = "completed";
/// Terminal: cancelled — either the running turn was interrupted, or the
/// queue-resident uuid was swept by `interrupt` + `cancel_queued:true`.
pub const LIFECYCLE_CANCELLED: &str = "cancelled";
/// Terminal: still queue-resident when the input stream tore down (`Hkm`).
pub const LIFECYCLE_DISCARDED: &str = "discarded";

/// `mCo(reason)` (binary @233106078: `function mCo(e){return Wpt(e)||Bxs(e)}`)
/// — does this turn terminal reason retire its folded commands as `cancelled`?
///
/// * `Wpt` (@233105388) is the interrupt pair:
///   `e==="aborted_streaming"||e==="aborted_tools"`.
/// * `Bxs` (@233105456) is the hard-failure set; every other reason
///   (`stop_hook_prevented`, `hook_stopped`, `tool_deferred`, `max_turns`,
///   `background_requested`, `completed`) and every unknown value fall through
///   the `default:return!1` arm to `completed`.
///
/// The schema calls this out as deliberate: "cancelled-over-completed is
/// deliberate dup-over-loss for exactly-once resenders" (@246207831).
#[must_use]
pub fn terminal_reason_is_cancelled(reason: &str) -> bool {
    matches!(
        reason,
        // Wpt
        "aborted_streaming"
            | "aborted_tools"
            // Bxs
            | "blocking_limit"
            | "rapid_refill_breaker"
            | "prompt_too_long"
            | "image_error"
            | "model_error"
            | "api_error"
            | "malformed_tool_use_exhausted"
            | "budget_exhausted"
            | "structured_output_retry_exhausted"
            | "tool_deferred_unavailable"
            | "turn_setup_failed"
    )
}

/// `Njo(reason, aborted)` (binary @239414857:
/// `function Njo(e,t){return t||mCo(e)?"cancelled":"completed"}`) — the
/// terminal `command_lifecycle` state for every uuid folded into a finished
/// turn. `reason` is `undefined` when the turn produced no terminal reason.
#[must_use]
pub fn terminal_lifecycle_state(reason: Option<&str>, aborted: bool) -> &'static str {
    if aborted || reason.is_some_and(terminal_reason_is_cancelled) {
        LIFECYCLE_CANCELLED
    } else {
        LIFECYCLE_COMPLETED
    }
}

/// Shadow registry of uuid-stamped user messages between stdin arrival and
/// turn dispatch.
#[derive(Default)]
pub struct QueuedCommands {
    inner: Mutex<Inner>,
}

#[derive(Default)]
struct Inner {
    /// Uuids resident in the input channel, FIFO (arrival order — the order
    /// `still_queued` / `cancelled` receipts list them in).
    queued: Vec<String>,
    /// Uuids cancelled while queue-resident (`cancel_queued:true`). The frame
    /// itself is still in the mpsc channel; the turn loop consults this set at
    /// dequeue and drops the frame without running it. The terminal
    /// `cancelled` lifecycle was already emitted at interrupt time.
    cancelled: HashSet<String>,
    terminal_emitted: HashSet<String>,
    current_turn_uuids: Vec<String>,
    /// Queue UUIDs added to the active turn by `on_folded`, so a failed
    /// post-tool delivery can undo only its own additions without removing the
    /// active turn's primary UUID.
    folded_current_turn_uuids: HashSet<String>,
}

impl QueuedCommands {
    /// Fresh, empty registry.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Record a uuid entering the input queue (stdin router, pre-send).
    pub fn on_queued(&self, uuid: &str) {
        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        inner.queued.push(uuid.to_string());
    }

    /// The turn loop dequeued this uuid. Returns `true` when the turn should
    /// run; `false` when the uuid was cancelled while queue-resident (the
    /// caller must skip the frame — its terminal lifecycle already went out).
    #[must_use]
    pub fn on_dequeued(&self, uuid: &str) -> bool {
        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        inner.queued.retain(|u| u != uuid);
        inner.terminal_emitted.remove(uuid);
        let run = !inner.cancelled.remove(uuid);
        if run {
            inner.current_turn_uuids.clear();
            inner.folded_current_turn_uuids.clear();
            inner.current_turn_uuids.push(uuid.to_owned());
        }
        run
    }

    /// A queued human was consumed by the running query's post-tool fold.
    /// Unlike a fresh dispatch, this preserves the original query's identities.
    pub fn on_folded(&self, uuid: &str) -> bool {
        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        inner.queued.retain(|u| u != uuid);
        inner.terminal_emitted.remove(uuid);
        if inner.cancelled.remove(uuid) {
            return false;
        }
        if !inner
            .current_turn_uuids
            .iter()
            .any(|current| current == uuid)
        {
            inner.current_turn_uuids.push(uuid.to_owned());
            inner.folded_current_turn_uuids.insert(uuid.to_owned());
        }
        true
    }

    /// Restore a drained snapshot to the front of the queue after its required
    /// terminal delivery failed. IDs already resident because they were not
    /// processed yet are moved to the same original snapshot order.
    pub(crate) fn restore_queued_front(&self, uuids: &[String]) {
        if uuids.is_empty() {
            return;
        }
        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for uuid in uuids {
            if inner.folded_current_turn_uuids.remove(uuid) {
                inner.current_turn_uuids.retain(|current| current != uuid);
            }
        }
        inner.queued.retain(|queued| !uuids.contains(queued));
        inner
            .terminal_emitted
            .retain(|queued| !uuids.contains(queued));
        let mut restored = uuids.to_vec();
        restored.append(&mut inner.queued);
        inner.queued = restored;
    }

    /// Drain the UUIDs folded into the current turn, in their observed order.
    ///
    /// The registry is empty for the current turn after this call.
    pub fn take_current_turn_uuids(&self) -> Vec<String> {
        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        inner.folded_current_turn_uuids.clear();
        std::mem::take(&mut inner.current_turn_uuids)
    }

    /// A replayed delivery retires from the queue without joining this query.
    pub fn on_duplicate_dequeued(&self, uuid: &str) -> bool {
        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        inner.queued.retain(|queued| queued != uuid);
        inner.terminal_emitted.remove(uuid);
        !inner.cancelled.remove(uuid)
    }

    /// Uuids that survive a plain `interrupt` (queue-resident, minus any
    /// already cancel-pending — the binary's `G.filter((jt)=>!HRu(jt))`).
    #[must_use]
    pub fn still_queued(&self) -> Vec<String> {
        let inner = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        inner
            .queued
            .iter()
            .filter(|u| !inner.cancelled.contains(*u))
            .cloned()
            .collect()
    }

    /// `cancel_queued:true`: mark every surviving uuid cancelled and return
    /// them (FIFO). Already-cancelled uuids are not re-listed, so a repeat
    /// interrupt yields an empty receipt (idempotent).
    #[must_use]
    pub fn cancel_all_queued(&self) -> Vec<String> {
        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let swept: Vec<String> = inner
            .queued
            .iter()
            .filter(|u| !inner.cancelled.contains(*u))
            .cloned()
            .collect();
        for uuid in &swept {
            inner.cancelled.insert(uuid.clone());
            inner.terminal_emitted.insert(uuid.clone());
        }
        swept
    }

    /// Withdraw one exact host UUID. Unknown messages retain a cancel mark so
    /// a delivery already being admitted cannot start after its cancellation.
    pub fn cancel_one(&self, uuid: &str) -> bool {
        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let resident =
            inner.queued.iter().any(|queued| queued == uuid) && !inner.cancelled.contains(uuid);
        inner.cancelled.insert(uuid.to_owned());
        if resident {
            inner.terminal_emitted.insert(uuid.to_owned());
        }
        resident
    }

    /// Compare a UUID set with the messages associated with the current turn.
    ///
    /// Returns `None` when no current-turn UUIDs are tracked, otherwise whether
    /// any tracked UUID matches an argument case-insensitively.
    pub fn current_turn_matches(&self, uuids: &[String]) -> Option<bool> {
        let inner = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if inner.current_turn_uuids.is_empty() {
            return None;
        }
        Some(
            inner
                .current_turn_uuids
                .iter()
                .any(|current| uuids.iter().any(|aim| current.eq_ignore_ascii_case(aim))),
        )
    }

    /// Return whether this first arrival owes a deferred cancellation terminal.
    pub fn take_deferred_cancellation_terminal(&self, uuid: &str) -> bool {
        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        inner.cancelled.contains(uuid) && inner.terminal_emitted.insert(uuid.to_owned())
    }

    /// Stream teardown (`Hkm`): drain every surviving uuid for a terminal
    /// `discarded` lifecycle. Clears the registry.
    #[must_use]
    pub fn drain_for_discard(&self) -> Vec<String> {
        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let survivors: Vec<String> = inner
            .queued
            .iter()
            .filter(|u| !inner.cancelled.contains(*u))
            .cloned()
            .collect();
        inner.queued.clear();
        inner.cancelled.clear();
        inner.terminal_emitted.clear();
        survivors
    }
}

/// Build the `command_lifecycle` frame in 2.1.348 SDK order
/// (`uuid` is a fresh frame id, `command_uuid` names the tracked message).
#[must_use]
pub fn build_command_lifecycle_frame(command_uuid: &str, state: &str, session_id: &str) -> Value {
    json!({
        "type": "command_lifecycle",
        "command_uuid": command_uuid,
        "state": state,
        "uuid": uuid::Uuid::new_v4().to_string(),
        "session_id": session_id,
        "written_at": format!("{:.3}", jiff::Timestamp::now()),
    })
}

fn queue_timestamp() -> String {
    jiff::Timestamp::now()
        .strftime("%Y-%m-%dT%H:%M:%S%.3fZ")
        .to_string()
}

fn enqueue_record(
    session_id: &str,
    timestamp: &str,
    content: Option<&Utf16JsonProjection>,
) -> Utf16JsonProjection {
    let mut record = Utf16JsonProjection::plain(json!({
        "type": "queue-operation",
        "operation": "enqueue",
        "timestamp": timestamp,
        "sessionId": session_id,
    }));
    // Block arrays stay on the turn for execution and replay. The queue
    // journal carries only scalar text, including its exact UTF-16 units.
    if let Some(text) = content.filter(|value| value.string_at("").is_some()) {
        record
            .set_field("content", text.clone())
            .expect("queue operation is an object");
    }
    record
}

fn dequeue_record(session_id: &str) -> Utf16JsonProjection {
    Utf16JsonProjection::plain(json!({
        "type": "queue-operation",
        "operation": "dequeue",
        "timestamp": queue_timestamp(),
        "sessionId": session_id,
    }))
}

/// A positional print prompt bypasses the SDK stdin router and goes
/// straight from admission to dispatch. Reuse its transcript format without
/// installing a second queue or inventing delivery and lifecycle IDs.
pub(super) async fn record_print_dispatch(
    argv: &super::config::HeadlessOptions,
    runtime: &super::HeadlessRuntime,
    prompt: &str,
) -> Result<(), String> {
    if !argv.explicit_print
        || runtime.services.is_remote_control_transport()
        || runtime.services.redacts_persisted_content()
    {
        return Ok(());
    }
    let Some(writer) = runtime.orchestrator.session_transcript_writer() else {
        return Ok(());
    };
    let session_id = runtime
        .orchestrator
        .session()
        .lock()
        .await
        .session_id
        .as_uuid()
        .to_string();
    let content = argv
        .prompt_images
        .is_empty()
        .then(|| Utf16JsonProjection::from(prompt));
    let enqueue = enqueue_record(&session_id, &queue_timestamp(), content.as_ref());
    writer
        .append_queue_operation(&enqueue)
        .await
        .map_err(|error| error.to_string())?;
    writer
        .append_queue_operation(&dequeue_record(&session_id))
        .await
        .map_err(|error| error.to_string())
}

/// The registry plus the outbound frame queue + session id — everything a
/// site needs to both track a uuid and put its `command_lifecycle` frame on
/// the wire. Shared by the stdin router (`queued`), the turn loop
/// (`started` / terminals), and the control dispatcher (interrupt receipts).
pub struct QueueLifecycle {
    /// The shadow registry.
    pub queued: QueuedCommands,
    out_tx: Arc<OutboundTx>,
    session_id: String,
    journal: session::jsonl::writer::QueueOperationBuffer,
    journal_writer: std::sync::OnceLock<Option<std::sync::Weak<session::jsonl::JsonlWriter>>>,
    journal_disabled: std::sync::atomic::AtomicBool,
}

impl QueueLifecycle {
    /// Capture delivery facts at actual router admission, before any awaiting
    /// model/tool work. This identity belongs to delivery, not request markers.
    pub fn input_delivery(&self) -> orchestrator::prompt::mid_turn_input::MidTurnInputDelivery {
        orchestrator::prompt::mid_turn_input::MidTurnInputDelivery {
            delivery_id: uuid::Uuid::new_v4().to_string(),
            timestamp: queue_timestamp(),
            reference_version: super::CLAUDE_CODE_REFERENCE_VERSION.into(),
        }
    }
    /// Bind the registry to the outbound drain + this session's id.
    #[must_use]
    pub fn new(out_tx: Arc<OutboundTx>, session_id: String) -> Self {
        Self {
            queued: QueuedCommands::new(),
            out_tx,
            session_id,
            journal: Default::default(),
            journal_writer: std::sync::OnceLock::new(),
            journal_disabled: std::sync::atomic::AtomicBool::new(false),
        }
    }

    /// Bind the actual session writer once after desktop preparation. Early
    /// arrivals retain their staged operations; disabled persistence is a no-op.
    pub fn bind_journal(
        &self,
        writer: Option<Arc<session::jsonl::JsonlWriter>>,
    ) -> Result<(), String> {
        let candidate = writer.as_ref().map(Arc::downgrade);
        if let Some(installed) = self.journal_writer.get() {
            if installed
                .as_ref()
                .zip(candidate.as_ref())
                .is_some_and(|(a, b)| a.ptr_eq(b))
                || (installed.is_none() && candidate.is_none())
            {
                return Ok(());
            }
            return Err("queue journal already belongs to another writer".into());
        }
        if let Some(writer) = &writer {
            let session = lingxi_core::types::SessionId::parse_prefixed(&self.session_id)
                .ok_or_else(|| "queue journal has an invalid owning session".to_owned())?;
            writer.bind_queue_operations(session, self.journal.clone());
        } else {
            self.journal_disabled
                .store(true, std::sync::atomic::Ordering::Release);
            self.journal
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clear();
        }
        self.journal_writer
            .set(candidate)
            .map_err(|_| "queue journal binding raced".into())
    }

    /// Flush pending queue-operation records through the bound session writer.
    ///
    /// This is a no-op when no live writer is bound; write failures are returned.
    pub async fn flush_journal(&self) -> Result<(), String> {
        if let Some(writer) = self
            .journal_writer
            .get()
            .and_then(Option::as_ref)
            .and_then(std::sync::Weak::upgrade)
        {
            writer
                .flush_queue_operations()
                .await
                .map_err(|error| error.to_string())?;
        }
        Ok(())
    }

    /// Record an enqueue operation when the turn carries queue-delivery metadata.
    ///
    /// Recording is skipped when journaling is disabled or the turn was not queued.
    pub fn record_enqueued(&self, turn: &crate::headless::stream_json_input::UserTurn) {
        if self
            .journal_disabled
            .load(std::sync::atomic::Ordering::Acquire)
        {
            return;
        }
        let Some(delivery) = &turn.queue_delivery else {
            return;
        };
        let record = enqueue_record(
            &self.session_id,
            &delivery.timestamp,
            Some(&turn.content_projection),
        );
        self.journal
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push_back(record);
    }

    /// Record that one queued command was consumed from the input channel.
    ///
    /// Recording is skipped when journaling is disabled.
    pub fn record_dequeued(&self) {
        if self
            .journal_disabled
            .load(std::sync::atomic::Ordering::Acquire)
        {
            return;
        }
        let record = dequeue_record(&self.session_id);
        self.journal
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push_back(record);
    }

    /// Emit one `command_lifecycle` frame through the single-writer drain.
    pub fn emit(
        &self,
        command_uuid: &str,
        state: &str,
    ) -> Result<(), crate::headless::stream_json_input::InputError> {
        let frame = build_command_lifecycle_frame(command_uuid, state, &self.session_id);
        emit_raw_frame_queued(&self.out_tx, &frame)
    }

    /// Router hook: register + `queued` lifecycle for a uuid-stamped user
    /// frame about to enter the input channel.
    pub fn command_queued(
        &self,
        uuid: &str,
    ) -> Result<(), crate::headless::stream_json_input::InputError> {
        self.queued.on_queued(uuid);
        self.emit(uuid, LIFECYCLE_QUEUED)?;
        if self.queued.take_deferred_cancellation_terminal(uuid) {
            self.emit(uuid, LIFECYCLE_CANCELLED)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn enqueue_serializes_only_scalar_text_and_preserves_replay_blocks() {
        use crate::headless::stream_json_input::{process_line, FrameAction};

        let stream = super::super::stream_json::StreamJsonStream::new_placeholder(
            super::super::io::Output::new(tokio::io::sink()),
        );
        let lifecycle = QueueLifecycle::new(stream.outbound_tx(), "session".into());
        for (content, expected) in [
            (
                r#""a\ud800""#,
                r#"{"type":"queue-operation","operation":"enqueue","timestamp":"2026-12-16T01:02:03.004Z","sessionId":"session","content":"a\ud800"}"#,
            ),
            (
                r#"[{"type":"text","text":"a\ud800"}]"#,
                r#"{"type":"queue-operation","operation":"enqueue","timestamp":"2026-12-16T01:02:03.004Z","sessionId":"session"}"#,
            ),
        ] {
            let line =
                format!(r#"{{"type":"user","message":{{"role":"user","content":{content}}}}}"#);
            let FrameAction::UserTurn(mut turn) =
                process_line(&line, &mut HashSet::new(), &mut |_| {}).unwrap()
            else {
                panic!("expected a queued user turn");
            };
            let mut delivery = lifecycle.input_delivery();
            delivery.timestamp = "2026-12-16T01:02:03.004Z".into();
            turn.queue_delivery = Some(delivery);
            lifecycle.record_enqueued(&turn);
            let record = lifecycle.journal.lock().unwrap().pop_front().unwrap();
            assert_eq!(record.to_json_string().unwrap(), expected);
            assert_eq!(turn.content_projection.to_json_string().unwrap(), content);
            assert_eq!(turn.frame_projection.to_json_string().unwrap(), line);
        }
    }

    #[tokio::test]
    async fn disabled_persistence_discards_prebuild_journal_and_stays_a_noop() {
        let stream = super::super::stream_json::StreamJsonStream::new_placeholder(
            super::super::io::Output::new(tokio::io::sink()),
        );
        let lifecycle = QueueLifecycle::new(
            stream.outbound_tx(),
            "11111111-2222-3333-4444-555555555555".into(),
        );
        lifecycle.record_dequeued();
        assert_eq!(lifecycle.journal.lock().unwrap().len(), 1);
        lifecycle.bind_journal(None).unwrap();
        lifecycle.record_dequeued();
        lifecycle.flush_journal().await.unwrap();
        assert!(lifecycle.journal.lock().unwrap().is_empty());
        lifecycle.bind_journal(None).unwrap();
    }

    #[test]
    fn lifecycle_frame_matches_kkm_shape_and_order() {
        let frame = build_command_lifecycle_frame("cmd-1", LIFECYCLE_QUEUED, "sess-9");
        let keys: Vec<&str> = frame
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        assert_eq!(
            keys,
            vec![
                "type",
                "command_uuid",
                "state",
                "uuid",
                "session_id",
                "written_at"
            ],
            "SDK lifecycle field order"
        );
        assert_eq!(frame["type"], "command_lifecycle");
        assert_eq!(frame["command_uuid"], "cmd-1");
        assert_eq!(frame["state"], "queued");
        assert_eq!(frame["session_id"], "sess-9");
        assert!(frame["uuid"].as_str().is_some_and(|u| !u.is_empty()));
    }

    #[test]
    fn plain_interrupt_lists_survivors_in_fifo_order() {
        let q = QueuedCommands::new();
        q.on_queued("u1");
        q.on_queued("u2");
        q.on_queued("u3");
        // u1 dequeued for the running turn — not a survivor.
        assert!(q.on_dequeued("u1"));
        assert_eq!(q.still_queued(), vec!["u2", "u3"]);
        // Receipt is a read, not a sweep: survivors remain queued.
        assert_eq!(q.still_queued(), vec!["u2", "u3"]);
    }

    #[test]
    fn folded_commands_join_current_scope_without_replacing_the_primary() {
        let q = QueuedCommands::new();
        q.on_queued("primary");
        assert!(q.on_dequeued("primary"));
        q.on_queued("folded");
        q.on_queued("cancelled");
        assert!(q.cancel_one("cancelled"));
        assert!(q.on_folded("folded"));
        assert!(!q.on_folded("cancelled"));
        assert_eq!(q.current_turn_matches(&["primary".into()]), Some(true));
        assert_eq!(q.current_turn_matches(&["folded".into()]), Some(true));
        assert_eq!(q.take_current_turn_uuids(), ["primary", "folded"]);
        assert_eq!(q.current_turn_matches(&["folded".into()]), None);
        assert!(q.still_queued().is_empty());
    }

    #[test]
    fn cancel_queued_sweeps_once_and_is_idempotent() {
        let q = QueuedCommands::new();
        q.on_queued("u1");
        q.on_queued("u2");
        assert_eq!(q.cancel_all_queued(), vec!["u1", "u2"]);
        // Idempotent: the second interrupt finds nothing to cancel or list.
        assert_eq!(q.cancel_all_queued(), Vec::<String>::new());
        assert_eq!(q.still_queued(), Vec::<String>::new());
        // The turn loop must skip the cancelled frames when they surface.
        assert!(!q.on_dequeued("u1"));
        assert!(!q.on_dequeued("u2"));
        // …and the cancel mark is consumed (a re-used uuid runs normally).
        q.on_queued("u1");
        assert!(q.on_dequeued("u1"));
    }

    /// `mCo = Wpt || Bxs` over the binary's FULL switch (@233105388 /
    /// @233105456): every `return!0` arm is `cancelled`, every `return!1` arm
    /// and the `default` fall-through stay `completed`.
    #[test]
    fn terminal_reason_split_matches_wpt_and_bxs() {
        for reason in [
            // Wpt
            "aborted_streaming",
            "aborted_tools",
            // Bxs `return!0`
            "blocking_limit",
            "rapid_refill_breaker",
            "prompt_too_long",
            "image_error",
            "model_error",
            "api_error",
            "malformed_tool_use_exhausted",
            "budget_exhausted",
            "structured_output_retry_exhausted",
            "tool_deferred_unavailable",
            "turn_setup_failed",
        ] {
            assert!(
                terminal_reason_is_cancelled(reason),
                "mCo({reason}) must be true"
            );
            assert_eq!(terminal_lifecycle_state(Some(reason), false), "cancelled");
        }
        for reason in [
            // Bxs `return!1`
            "stop_hook_prevented",
            "hook_stopped",
            "tool_deferred",
            "max_turns",
            "background_requested",
            "completed",
            // `default:return!1`
            "something_new",
        ] {
            assert!(
                !terminal_reason_is_cancelled(reason),
                "mCo({reason}) must be false"
            );
            assert_eq!(terminal_lifecycle_state(Some(reason), false), "completed");
        }
    }

    /// `Njo(e,t)`: the abort flag alone forces `cancelled`, and an absent
    /// reason (`e===void 0` ⇒ `Bxs` returns `!1`) is `completed`.
    #[test]
    fn terminal_state_honours_abort_flag_and_absent_reason() {
        assert_eq!(terminal_lifecycle_state(None, false), "completed");
        assert_eq!(terminal_lifecycle_state(None, true), "cancelled");
        assert_eq!(
            terminal_lifecycle_state(Some("max_turns"), true),
            "cancelled"
        );
        assert_eq!(
            terminal_lifecycle_state(Some("completed"), false),
            "completed"
        );
    }

    #[test]
    fn teardown_drain_returns_survivors_and_clears() {
        let q = QueuedCommands::new();
        q.on_queued("u1");
        q.on_queued("u2");
        let _ = q.cancel_all_queued();
        q.on_queued("u3");
        // Only the un-cancelled survivor is discarded; cancelled uuids already
        // received their terminal lifecycle.
        assert_eq!(q.drain_for_discard(), vec!["u3"]);
        assert_eq!(q.still_queued(), Vec::<String>::new());
    }
}
