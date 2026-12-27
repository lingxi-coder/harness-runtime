//! Bidirectional control-plane state for the stream-json `--input-format
//! stream-json` path (P5 Phase 2+).
//!
//! Mirrors `StructuredIO.pendingRequests` + `sendRequest`/`processLine` from
//! claude-code's `cli/structuredIO.ts`. Holds:
//!  - the shared single-writer outbound channel (so a CLI-originated
//!    `control_request` never overtakes a queued data frame — the
//!    structuredIO.ts:160-162 design lock),
//!  - the `pendingRequests` map keyed by `request_id` (for the `can_use_tool`
//!    permission round-trip — the ONE subtype the CLI originates),
//!  - the resolved-tool-use-id dedup ring (`MAX_RESOLVED_TOOL_USE_IDS`,
//!    oldest-evicted — duplicate-response drop is wired in Phase 4),
//!  - the active turn's `CancellationToken`, so a `deny+interrupt` permission
//!    response can abort the whole turn (§3.4).
//!
//! The plane is created in the CLI BEFORE `build_runtime` (its outbound handle
//! comes from `StreamJsonStream::outbound_tx()`, available pre-build) and shared
//! with the injected [`StdioControlPermissionGate`] and the run loop's resolver.

use std::collections::{HashMap, VecDeque};
use std::sync::Arc;

use async_trait::async_trait;
use lingxi_core::types::utf16_json::Utf16JsonProjection;
use tokio::sync::{oneshot, Mutex};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use permission::gate::{
    PermissionCheckContext, PermissionDecision, PermissionGate, PermissionOutcome, PromptWorker,
};
use permission::{
    persist_permission_mode, persist_permission_rule_set, persist_workspace_directories,
    replace_permission_rules, PermissionBehavior, PermissionPaths, PermissionRule,
    PermissionRuleSource, PermissionRuleValue, PermissionUpdate, PermissionUpdateDestination,
};

use crate::headless::permission_prompt_notify::{
    PermissionPromptNotifier, PermissionPromptNotifyGuard,
};
use crate::headless::stream_json::{OutboundMsg, OutboundTx};

/// Cap on the resolved-tool-use dedup ring (claude-code
/// `MAX_RESOLVED_TOOL_USE_IDS`, oldest-evicted).
const MAX_RESOLVED_TOOL_USE_IDS: usize = 1000;

/// A registered outbound `control_request` awaiting its `control_response`.
struct PendingControlRequest {
    /// Resolved by [`StdioControlPlane::resolve_response`] with the inner
    /// `response.response` payload (`Ok`) or the `response.error` string (`Err`).
    responder: oneshot::Sender<Result<Utf16JsonProjection, String>>,
    /// The `tool_use_id` this request carried, tracked on resolve so a late /
    /// duplicate response can be deduped (§1.5).
    tool_use_id: Option<String>,
    envelope: Utf16JsonProjection,
    sequence: u64,
}

/// Typed pending-request broker. Admission and retirement hold this mutex
/// only for synchronous state/channel operations; bounded output writes are
/// drained separately and never run while the pending map is locked.
#[derive(Default)]
struct PendingRequestBroker {
    pending: Mutex<HashMap<String, PendingControlRequest>>,
    closed: CancellationToken,
    sequence: std::sync::atomic::AtomicU64,
}

impl PendingRequestBroker {
    async fn admit(
        &self,
        request_id: String,
        mut request: PendingControlRequest,
        line: String,
        outbound: &OutboundTx,
    ) {
        let mut pending = self.pending.lock().await;
        if self.closed.is_cancelled() {
            let _ = request.responder.send(Err(
                "Tool permission stream closed before response received".into(),
            ));
            return;
        }
        request.sequence = self
            .sequence
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        pending.insert(request_id.clone(), request);
        // Admission and enqueue are synchronous under one fence. The output
        // drain performs bounded/awaited writes after this lock is released.
        if outbound.send(OutboundMsg::Line(line)).is_err() {
            if let Some(request) = pending.remove(&request_id) {
                let _ = request
                    .responder
                    .send(Err("Control request output closed before delivery".into()));
            }
        }
    }

    async fn remove(&self, request_id: &str) -> Option<PendingControlRequest> {
        self.pending.lock().await.remove(request_id)
    }

    async fn ui_answer_is_unsettled(
        &self,
        request_id: &str,
        response: &Utf16JsonProjection,
    ) -> bool {
        let pending = self.pending.lock().await;
        let Some(subtype) = pending
            .get(request_id)
            .and_then(|entry| entry.envelope.string_at("/request/subtype"))
        else {
            return false;
        };
        lingxi_core::host::ModRemoteUiAnswer::parse(subtype).is_some()
            && !super::remote_ui::valid_ui_answer(subtype, response)
    }

    async fn drain(&self) -> Vec<PendingControlRequest> {
        self.pending
            .lock()
            .await
            .drain()
            .map(|(_, entry)| entry)
            .collect()
    }

    async fn snapshots(&self, subtype: &str) -> Vec<Utf16JsonProjection> {
        let pending = self.pending.lock().await;
        let mut snapshots: Vec<_> = pending
            .values()
            .filter(|entry| !entry.responder.is_closed())
            .filter(|entry| entry.envelope.string_at("/request/subtype") == Some(subtype))
            .map(|entry| (entry.sequence, entry.envelope.clone()))
            .collect();
        snapshots.sort_by_key(|(sequence, _)| *sequence);
        snapshots
            .into_iter()
            .map(|(_, projection)| projection)
            .collect()
    }

    fn close(&self) {
        self.closed.cancel();
    }
}

/// An unmatched permission decision retains its exact JSON projection until
/// orphan recovery applies the rewritten tool input.
#[derive(Debug)]
pub struct OrphanedPermission {
    /// Tool invocation whose permission waiter no longer exists.
    pub tool_use_id: lingxi_core::types::ToolUseId,
    /// Exact decision projection retained for orphan recovery.
    pub permission_decision: Utf16JsonProjection,
}

/// The generic permission decoders ignore malformed optional metadata. Check
/// the original fields first so an invalid combined plan action can never be
/// normalized to a one-time approval. The name must come from the parked
/// request or the recovered tool use, never from the reply.
pub(super) fn invalid_plan_approval_payload(name: &str, payload: &Utf16JsonProjection) -> bool {
    if !matches!(name, "EnterPlanMode" | "ExitPlanMode")
        || payload.string_at("/behavior") != Some("allow")
    {
        return false;
    }
    payload.get_property("permissionMode").is_some()
        || payload.get_property("mode").is_some()
        || (payload.get_property("updatedPermissions").is_some()
            && payload.array_len("/updatedPermissions") != Some(0))
        || (payload.get_property("decisionClassification").is_some()
            && payload.string_at("/decisionClassification") != Some("user_temporary"))
        || payload
            .get_property("updatedInput")
            .is_some_and(|input| input.object_entries().is_none())
}

/// A host-origin render remains owned after cancellation; only its response
/// is suppressed. Identity and generation retirement share a synchronous lock,
/// matching the native request AbortController map without emitting a cancel.
struct InboundUiRequest {
    cancelled: CancellationToken,
}

pub(crate) struct InboundUiRequestGuard {
    pending: Arc<std::sync::Mutex<HashMap<String, Arc<InboundUiRequest>>>>,
    key: String,
    entry: Arc<InboundUiRequest>,
}

impl InboundUiRequestGuard {
    pub(crate) fn cancellation_token(&self) -> CancellationToken {
        self.entry.cancelled.clone()
    }

    /// Direct MCP calls answer an explicit cancel, but a superseding request
    /// owns the ID and suppresses the previous generation's eventual answer.
    pub(crate) fn reply_if_current(
        &self,
        reply: impl FnOnce() -> Result<(), crate::headless::stream_json_input::InputError>,
    ) -> Result<(), crate::headless::stream_json_input::InputError> {
        let pending = self
            .pending
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if pending
            .get(&self.key)
            .is_some_and(|entry| Arc::ptr_eq(entry, &self.entry))
        {
            reply()
        } else {
            Ok(())
        }
    }

    pub(crate) fn reply_if_live(
        &self,
        reply: impl FnOnce() -> Result<(), crate::headless::stream_json_input::InputError>,
    ) -> Result<(), crate::headless::stream_json_input::InputError> {
        // The enqueue is synchronous and unbounded. Keep cancellation and the
        // decision to enqueue atomic; never await while holding this lock.
        let _pending = self
            .pending
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if self.entry.cancelled.is_cancelled() {
            Ok(())
        } else {
            reply()
        }
    }
}

impl Drop for InboundUiRequestGuard {
    fn drop(&mut self) {
        let mut pending = self
            .pending
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if pending
            .get(&self.key)
            .is_some_and(|current| Arc::ptr_eq(current, &self.entry))
        {
            pending.remove(&self.key);
        }
    }
}

/// Shared bidirectional control-plane state (see module docs).
pub struct StdioControlPlane {
    /// The single-writer outbound NDJSON channel shared with `StreamJsonStream`
    /// (every producer enqueues here; one drain task is the sole stdout writer).
    outbound_tx: Arc<OutboundTx>,
    /// CLI-originated requests awaiting a response, keyed by `request_id`.
    broker: PendingRequestBroker,
    stopped: CancellationToken,
    inbound_ui_requests: Arc<std::sync::Mutex<HashMap<String, Arc<InboundUiRequest>>>>,
    auxiliary_tasks: std::sync::OnceLock<std::sync::Weak<crate::headless::run::PrintAuxTaskGroup>>,
    operation_gate: Arc<Mutex<()>>,
    /// Resolved tool_use_ids, for duplicate-response dedup (Phase 4).
    resolved_tool_use_ids: Mutex<VecDeque<String>>,
    /// The in-flight turn's cancellation token (for `deny+interrupt`).
    active_turn_cancel: Mutex<Option<CancellationToken>>,
    /// Optional sink for ORPHANED permission recoveries. When a late
    /// `control_response` cannot be matched to a pending request (process restart
    /// with `--resume`, or a duplicate/late delivery), the genuine-orphan tail of
    /// [`Self::resolve_response`] forwards an `OrphanedPermission` command here
    /// instead of dropping it — the run loop dequeues it and re-runs the tool via
    /// `ConversationOrchestrator::run_orphaned_permission`. `None` (the default)
    /// keeps the legacy warn+drop, so every existing caller of [`Self::new`] is
    /// unaffected. Twin of claude-code's `setUnexpectedResponseCallback` →
    /// `enqueue({mode:'orphaned-permission'})` (print.ts:2767, 5291).
    orphan_tx: Mutex<Option<tokio::sync::mpsc::UnboundedSender<OrphanedPermission>>>,
    /// GATE-SYSMSG-01: the session-id handle SHARED with `StreamJsonStream` (set
    /// once via [`Self::set_session_id`] at boot), read to stamp the `session_id`
    /// on an emitted `permission_denied` system message. Unset ⇒ the frame omits
    /// `session_id` (only in tests that never wire a stream).
    session_id: std::sync::OnceLock<Arc<Mutex<String>>>,
    sdk_mcp_transport:
        std::sync::OnceLock<std::sync::Weak<crate::headless::sdk_mcp_transport::SdkMcpTransport>>,
}

impl StdioControlPlane {
    /// Build the plane over the stream's shared outbound channel.
    #[must_use]
    pub fn new(outbound_tx: Arc<OutboundTx>) -> Arc<Self> {
        Arc::new(Self {
            outbound_tx,
            broker: PendingRequestBroker::default(),
            stopped: CancellationToken::new(),
            inbound_ui_requests: Arc::new(std::sync::Mutex::new(HashMap::new())),
            auxiliary_tasks: std::sync::OnceLock::new(),
            operation_gate: Arc::new(Mutex::new(())),
            resolved_tool_use_ids: Mutex::new(VecDeque::new()),
            active_turn_cancel: Mutex::new(None),
            orphan_tx: Mutex::new(None),
            session_id: std::sync::OnceLock::new(),
            sdk_mcp_transport: std::sync::OnceLock::new(),
        })
    }

    pub(crate) fn set_auxiliary_tasks(
        &self,
        owner: std::sync::Weak<crate::headless::run::PrintAuxTaskGroup>,
    ) {
        let _ = self.auxiliary_tasks.set(owner);
    }

    pub(crate) fn auxiliary_tasks(&self) -> Option<Arc<crate::headless::run::PrintAuxTaskGroup>> {
        self.auxiliary_tasks
            .get()
            .and_then(std::sync::Weak::upgrade)
    }

    pub(crate) fn outbound_writer(&self) -> crate::headless::stream_json_input::ControlPlaneWriter {
        crate::headless::stream_json_input::ControlPlaneWriter::new(self.outbound_tx.clone())
    }

    pub(crate) fn begin_inbound_ui_request(
        &self,
        request_id: &Utf16JsonProjection,
    ) -> Result<InboundUiRequestGuard, crate::headless::stream_json_input::InputError> {
        let key = request_id
            .to_json_string()
            .map_err(|_| crate::headless::stream_json_input::InputError::MalformedJson)?;
        let entry = Arc::new(InboundUiRequest {
            cancelled: self.stopped.child_token(),
        });
        let mut pending = self
            .inbound_ui_requests
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(previous) = pending.insert(key.clone(), entry.clone()) {
            previous.cancelled.cancel();
        }
        Ok(InboundUiRequestGuard {
            pending: self.inbound_ui_requests.clone(),
            key,
            entry,
        })
    }

    pub(crate) fn cancel_inbound_request(&self, request_id: &Utf16JsonProjection) {
        let Ok(key) = request_id.to_json_string() else {
            return;
        };
        let pending = self
            .inbound_ui_requests
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(entry) = pending.get(&key) {
            entry.cancelled.cancel();
        }
    }

    /// Associate the SDK MCP transport used by this control plane.
    ///
    /// The plane stores a weak reference and keeps the first association.
    pub fn set_sdk_mcp_transport(
        &self,
        transport: std::sync::Weak<crate::headless::sdk_mcp_transport::SdkMcpTransport>,
    ) {
        let _ = self.sdk_mcp_transport.set(transport);
    }
    /// Upgrade and return the associated SDK MCP transport when it is still alive.
    pub fn sdk_mcp_transport(
        &self,
    ) -> Option<Arc<crate::headless::sdk_mcp_transport::SdkMcpTransport>> {
        self.sdk_mcp_transport
            .get()
            .and_then(std::sync::Weak::upgrade)
    }

    /// GATE-SYSMSG-01: wire the session-id handle shared with `StreamJsonStream`
    /// so an emitted `permission_denied` system message carries the same
    /// `session_id` as every data frame. Set once at boot (idempotent; later calls
    /// are ignored).
    pub fn set_session_id(&self, handle: Arc<Mutex<String>>) {
        let _ = self.session_id.set(handle);
    }

    /// GATE-SYSMSG-01: emit the `permission_denied` system message on the shared
    /// outbound NDJSON channel — 1:1 with claude-code `createCanUseTool`'s deny
    /// arm (`{type:"system", subtype:"permission_denied", tool_name, tool_use_id,
    /// agent_id, decision_reason_type, decision_reason, message, uuid,
    /// session_id}`). Optional fields (`tool_use_id`/`agent_id`/
    /// `decision_reason_type`/`decision_reason`) are OMITTED when absent, matching
    /// the oracle's `.optional()` shape.
    pub async fn emit_permission_denied(
        &self,
        tool_name: &str,
        tool_use_id: Option<&str>,
        agent_id: Option<&str>,
        decision_reason_type: Option<&str>,
        decision_reason: Option<&Utf16JsonProjection>,
        message: &Utf16JsonProjection,
    ) {
        let session_id = match self.session_id.get() {
            Some(handle) => handle.lock().await.clone(),
            None => String::new(),
        };
        // Build in oracle key order; the source projection keeps insertion order
        // on the wire: type, subtype, tool_name, tool_use_id, agent_id,
        // decision_reason_type, decision_reason, message, uuid, session_id.
        // Optional fields are inserted at their position and omitted entirely
        // when absent (never null).
        let mut fields = vec![
            ("type".to_owned(), "system".into()),
            ("subtype".to_owned(), "permission_denied".into()),
            ("tool_name".to_owned(), tool_name.into()),
        ];
        if let Some(id) = tool_use_id {
            fields.push(("tool_use_id".to_owned(), id.into()));
        }
        if let Some(agent) = agent_id {
            fields.push(("agent_id".to_owned(), agent.into()));
        }
        if let Some(rt) = decision_reason_type {
            fields.push(("decision_reason_type".to_owned(), rt.into()));
        }
        if decision_reason_type == Some("classifier")
            && decision_reason.and_then(|reason| reason.string_at(""))
                == Some(permission::loop_llm::UNAVAILABLE_REASON)
            && super::stream_json::no_auto_check_in_session(message)
        {
            fields.push((
                "decision_reason_code".to_owned(),
                "auto_mode_no_check_in_session".into(),
            ));
        }
        if let Some(reason) = decision_reason {
            fields.push(("decision_reason".to_owned(), reason.clone()));
        }
        fields.push(("message".to_owned(), message.clone()));
        fields.push(("uuid".to_owned(), Uuid::new_v4().to_string().into()));
        fields.push(("session_id".to_owned(), session_id.into()));
        fields.push((
            "written_at".to_owned(),
            format!("{:.3}", jiff::Timestamp::now()).into(),
        ));
        let frame = Utf16JsonProjection::object(fields)
            .expect("permission denied frame has unique generated members");
        let _ = self.outbound_tx.send(OutboundMsg::Line(
            crate::headless::stream_json::serialize_projected_ndjson_line(&frame)
                .expect("permission denied frame is valid JSON"),
        ));
    }

    /// Wire the orphaned-permission recovery sink (the run loop's mpsc receiver
    /// end lives in `run_stream_json_input_loop`). Called once after the session
    /// id is known but before the resolver task spawns, so a genuine orphan
    /// `control_response` is forwarded for recovery instead of dropped. Idempotent
    /// (last writer wins); a `None` sink leaves the legacy warn+drop behaviour.
    pub async fn set_orphan_sender(
        &self,
        tx: tokio::sync::mpsc::UnboundedSender<OrphanedPermission>,
    ) {
        *self.orphan_tx.lock().await = Some(tx);
    }

    /// Register the current turn's cancellation token so a `deny+interrupt`
    /// permission response can abort the whole turn (§3.4). Called by the turn
    /// loop before each turn.
    pub async fn set_active_turn(&self, token: CancellationToken) {
        let mut active = self.active_turn_cancel.lock().await;
        if self.stopped.is_cancelled() {
            token.cancel();
        }
        *active = Some(token);
    }

    /// Serialize cwd relocation with actual operation ownership. The busy
    /// token is a cancellation handle; this lease closes check/start races.
    pub async fn lock_operation(&self) -> tokio::sync::OwnedMutexGuard<()> {
        self.operation_gate.clone().lock_owned().await
    }
    /// Try to acquire the exclusive operation lease without waiting.
    ///
    /// Returns `None` when another operation currently owns the lease.
    pub fn try_lock_operation(&self) -> Option<tokio::sync::OwnedMutexGuard<()>> {
        self.operation_gate.clone().try_lock_owned().ok()
    }

    /// Whether a turn is currently in flight.
    ///
    /// The turn loop registers its cancellation token before each turn and
    /// clears it after, so the token's presence IS the busy signal. Read by
    /// `set_cwd`, which must not move the session's working directory out from
    /// under a turn that is already resolving paths against it.
    pub async fn is_busy(&self) -> bool {
        self.active_turn_cancel.lock().await.is_some()
    }

    /// Clear the active-turn token between turns.
    pub async fn clear_active_turn(&self) {
        *self.active_turn_cancel.lock().await = None;
    }

    /// Cancel the active turn (the `deny+interrupt` / control-channel path).
    /// Returns whether a live owner existed. An interrupt received while idle
    /// must not be remembered and applied to the next turn.
    pub async fn cancel_active_turn(&self) -> bool {
        let token = self.active_turn_cancel.lock().await.clone();
        if let Some(token) = token {
            token.cancel();
            true
        } else {
            false
        }
    }

    /// A clone of the active turn's cancellation token, if any. The gate selects
    /// on it so a turn abort (interrupt / Ctrl-C) cancels an in-flight
    /// `can_use_tool` request rather than blocking forever.
    async fn active_turn_token(&self) -> Option<CancellationToken> {
        self.active_turn_cancel.lock().await.clone()
    }

    /// Abort an outbound `control_request` whose turn was cancelled / superseded
    /// (§1.4 outbound-emit): enqueue `control_cancel_request` to tell the host to
    /// drop its prompt, remove the pending entry locally (tracking its tool_use_id
    /// so a late response is deduped), and let the awaiting future fall through.
    pub async fn cancel_request(&self, request_id: &Utf16JsonProjection) {
        self.retire_request(request_id).await;
        self.emit_cancel(request_id);
    }

    // Claim the broker entry itself. An incoming deny can have removed it
    // before the responder sends to the one-shot. Closed streams and already
    // answered prompts must never look like a hook won this race.
    async fn withdraw_permission(&self, id: &str) -> bool {
        let mut ring = self.resolved_tool_use_ids.lock().await;
        let mut pending = self.broker.pending.lock().await;
        let Some(entry) = pending.remove(id) else {
            return false;
        };
        if let Some(tool) = entry.tool_use_id {
            Self::remember_resolved(&mut ring, tool);
        }
        self.emit_cancel(&id.into());
        true
    }

    fn emit_cancel(&self, request_id: &Utf16JsonProjection) {
        let frame = Utf16JsonProjection::object(vec![
            ("type".into(), "control_cancel_request".into()),
            ("request_id".into(), request_id.clone()),
        ])
        .expect("valid control cancellation members");
        let line = crate::headless::stream_json::serialize_projected_ndjson_line(&frame)
            .expect("valid cancellation projection");
        let _ = self.outbound_tx.send(OutboundMsg::Line(line));
    }

    /// Transport cleanup retires local bookkeeping without asking the host to
    /// cancel its server. Native SDK close has no outer cancellation frame.
    pub(crate) async fn retire_request(&self, request_id: &Utf16JsonProjection) {
        let identity = request_id.string_at("").unwrap_or_default();
        let entry = self.broker.remove(identity).await;
        if let Some(tuid) = entry.and_then(|e| e.tool_use_id) {
            self.track_resolved(tuid).await;
        }
    }

    /// Emit a CLI-originated `control_request` and return a receiver resolved
    /// when the matching `control_response` arrives (`sendRequest`,
    /// structuredIO.ts:469). Mints a `request_id`, enqueues the frame on the
    /// shared outbound channel (FIFO — no overtaking data frames), and registers
    /// the pending entry.
    pub async fn send_request(
        &self,
        request: Utf16JsonProjection,
        tool_use_id: Option<String>,
    ) -> (
        String,
        oneshot::Receiver<Result<Utf16JsonProjection, String>>,
    ) {
        let request_id = Uuid::new_v4().to_string();
        let frame = Utf16JsonProjection::object(vec![
            ("type".into(), "control_request".into()),
            ("request_id".into(), request_id.clone().into()),
            ("request".into(), request),
        ])
        .expect("valid control request projection");
        let (tx, rx) = oneshot::channel();
        self.broker
            .admit(
                request_id.clone(),
                PendingControlRequest {
                    responder: tx,
                    tool_use_id,
                    envelope: frame.clone(),
                    sequence: 0,
                },
                crate::headless::stream_json::serialize_projected_ndjson_line(&frame)
                    .expect("valid control request projection"),
                &self.outbound_tx,
            )
            .await;
        (request_id, rx)
    }

    /// Current process requests in native admission order for initialize and
    /// reinitialize prompt redelivery. Exact request payloads remain projected.
    pub async fn pending_permission_requests(&self) -> Vec<Utf16JsonProjection> {
        self.broker.snapshots("can_use_tool").await
    }
    /// Return pending `request_user_dialog` frames in admission order.
    ///
    /// Each returned projection preserves the host's exact request payload.
    pub async fn pending_user_dialog_requests(&self) -> Vec<Utf16JsonProjection> {
        self.broker.snapshots("request_user_dialog").await
    }

    /// Close permission input admission and reject every accepted waiter. The
    /// pending mutex serializes this fence with new request registration.
    pub async fn close_input(&self, reason: &str) {
        self.broker.close();
        self.fail_all_pending(reason).await;
    }

    /// Stop the connection's active operation without discarding its busy owner.
    /// The operation clears that owner only after its actual work has settled.
    pub async fn shutdown(&self, reason: &str) {
        self.stopped.cancel();
        self.cancel_active_turn().await;
        self.close_input(reason).await;
    }

    /// Resolve an inbound `control_response` against `pendingRequests`
    /// (`processLine`, structuredIO.ts:362). Frame keys are already
    /// snake_case-normalized by the router (`normalize_control_message_keys`),
    /// so the join key is the inner `response.request_id` and the payload is the
    /// inner `response.response` (the load-bearing double nesting).
    pub async fn resolve_response(&self, frame: &Utf16JsonProjection) {
        if self.stopped.is_cancelled() {
            return;
        }
        let Ok(response) = frame.subprojection("/response") else {
            return;
        };
        let request_id = response
            .string_units("/request_id")
            .and_then(|units| String::from_utf16(&units).ok())
            .unwrap_or_default();
        if self
            .broker
            .ui_answer_is_unsettled(&request_id, &response)
            .await
        {
            return;
        }
        let entry = self.broker.remove(&request_id).await;
        let Some(entry) = entry else {
            // No matching pending entry. Two cases (claude-code `processLine`
            // orphan path, structuredIO.ts:374-399):
            let tool_use_id = response
                .string_units("/response/toolUseID")
                .and_then(|units| String::from_utf16(&units).ok());
            if let Some(tuid) = tool_use_id.as_deref() {
                if self.is_resolved(tuid).await {
                    // §1.5 dedup: the payload's `toolUseID` was already resolved (a
                    // websocket-reconnect double-delivery) — drop so it can't
                    // double-resolve a tool_use (which would 400 on a non-unique id).
                    tracing::debug!(
                        "Ignoring duplicate control_response for already-resolved toolUseID={} request_id={}",
                        tuid,
                        request_id
                    );
                    return;
                }
            }
            // GENUINE orphan: no pending request AND the toolUseID (if any) is not
            // a known-resolved duplicate. claude-code's `unexpectedResponseCallback`
            // (`handleOrphanedPermissionResponse`, print.ts:5241) recovers by
            // re-running the unresolved tool_use from the transcript. When a
            // recovery sink is wired (the stdio run loop), forward an
            // `OrphanedPermission` command carrying the toolUseID + the raw inner
            // permission payload; the loop looks the tool_use up in the (resumed)
            // session history and re-runs it (`run_orphaned_permission`). This is
            // the enqueue half of claude-code's `enqueue({mode:
            // 'orphaned-permission', orphanedPermission:{permissionResult,…}})`
            // (print.ts:5291). Without a sink, keep the legacy warn+drop.
            let orphan_tx = self.orphan_tx.lock().await.clone();
            if let (Some(tx), Some(tuid)) = (orphan_tx, tool_use_id.as_deref()) {
                let permission_decision =
                    frame
                        .subprojection("/response/response")
                        .unwrap_or_else(|_| {
                            Utf16JsonProjection::parse("{}")
                                .expect("empty permission decision is valid JSON")
                        });
                let cmd = OrphanedPermission {
                    tool_use_id: lingxi_core::types::ToolUseId::from(tuid),
                    permission_decision,
                };
                if tx.send(cmd).is_err() {
                    tracing::warn!(
                        "Orphan recovery sink closed; dropping orphan control_response request_id={request_id} toolUseID={tuid}"
                    );
                }
                return;
            }
            // No recovery sink wired (non-stdio paths / tests) — surface the orphan
            // (warn) rather than dropping it silently so it stays observable.
            tracing::warn!(
                "Dropping orphan control_response (no pending request; no recovery sink) request_id={} toolUseID={:?}",
                request_id,
                tool_use_id
            );
            return;
        };
        if let Some(tuid) = entry.tool_use_id.clone() {
            self.track_resolved(tuid).await;
        }
        let subtype = response.string_at("/subtype").unwrap_or("");
        let result = if subtype == "error" {
            Err(response
                .string_at("/error")
                .unwrap_or("control_response error")
                .to_owned())
        } else {
            // SUCCESS: payload at `response.response`; absent ⇒ `{}` (the
            // `rn(gt)` no-payload case omits the key, parsed as empty).
            Ok(frame
                .subprojection("/response/response")
                .unwrap_or_else(|_| {
                    Utf16JsonProjection::parse("{}")
                        .expect("empty control response payload is valid JSON")
                }))
        };
        let _ = entry.responder.send(result);
    }

    /// Mark a tool_use_id resolved (oldest-evicted ring, cap
    /// `MAX_RESOLVED_TOOL_USE_IDS`). The duplicate-drop check that consults this
    /// ring lands in Phase 4.
    async fn track_resolved(&self, tool_use_id: String) {
        let mut ring = self.resolved_tool_use_ids.lock().await;
        Self::remember_resolved(&mut ring, tool_use_id);
    }

    fn remember_resolved(ring: &mut VecDeque<String>, tool_use_id: String) {
        if ring.iter().any(|id| id == &tool_use_id) {
            return;
        }
        ring.push_back(tool_use_id);
        while ring.len() > MAX_RESOLVED_TOOL_USE_IDS {
            ring.pop_front();
        }
    }

    /// Whether `tool_use_id` is in the resolved ring (§1.5 dedup check).
    async fn is_resolved(&self, tool_use_id: &str) -> bool {
        self.resolved_tool_use_ids
            .lock()
            .await
            .iter()
            .any(|id| id == tool_use_id)
    }

    /// Reject EVERY in-flight pending `control_request` with `reason`.
    ///
    /// Called when stdin reaches EOF (the host closed the input stream): without
    /// this, a gate awaiting a `can_use_tool` `control_response` would block
    /// forever, hanging the tool call / turn. Mirrors claude-code's
    /// `StructuredIO.read()` close path, which sets `inputClosed` and rejects
    /// every `pendingRequests` entry with *"Tool permission stream closed before
    /// response received"*. Each drained entry's `tool_use_id` is tracked as
    /// resolved so a late re-delivery is still deduped.
    pub async fn fail_all_pending(&self, reason: &str) {
        let drained = self.broker.drain().await;
        for entry in drained {
            if let Some(tuid) = entry.tool_use_id.clone() {
                self.track_resolved(tuid).await;
            }
            let _ = entry.responder.send(Err(reason.to_string()));
        }
    }
}

/// Inner-transport `PermissionGate` that resolves an unresolved `Ask` by
/// emitting a `can_use_tool` control_request and awaiting the host's
/// `control_response` (§3).
///
/// Sits BEHIND `PolicyPermissionGate` (the outer local pre-check), substituted
/// via `cfg.injected_permission_gate`. Mirrors `StructuredIO.createCanUseTool`,
/// but the local allow/deny pre-gate already ran in the outer policy gate, so
/// only an `ask` reaches here. The SDK hook can overlap the prompt, but must
/// finish before the transport maps a reply or applies permission updates.
pub struct StdioControlPermissionGate {
    plane: Arc<StdioControlPlane>,
    persistence_enabled: std::sync::atomic::AtomicBool,
    /// Settings-file roots used to PERSIST the host's `updatedPermissions` rule
    /// updates carried by a `can_use_tool` ALLOW response (claude-code
    /// `persistPermissionUpdates`). `None` ⇒ persistence is skipped (the gate
    /// still maps the allow; only the settings write is suppressed — e.g. in
    /// unit tests with no real settings tree). Wired via [`Self::with_persist`]
    /// from the CLI config (`cfg.lingxi_home` / `cfg.cwd`).
    persist_paths: Option<PermissionPaths>,
    /// SH-02: the seam that fires the delayed `permission_prompt` `Notification`
    /// hook (claude-code `Cou`, oracle 2.1.238 @ 307013328). Set ONCE by the
    /// composition root after the orchestrator exists — the gate itself is built
    /// before it, because the gate is injected INTO the runtime config. Unset ⇒
    /// [`PermissionPromptNotifyGuard::arm`] is inert and no timer is armed.
    prompt_notifier: std::sync::OnceLock<Arc<dyn PermissionPromptNotifier>>,
}

struct PendingPermissionGuard(Arc<StdioControlPlane>, Option<String>);

impl Drop for PendingPermissionGuard {
    fn drop(&mut self) {
        if let (Some(id), Ok(runtime)) = (self.1.take(), tokio::runtime::Handle::try_current()) {
            let plane = self.0.clone();
            runtime.spawn(async move {
                // The host may already have answered during a slow hook.
                // Only a pending prompt still needs a cancellation frame.
                plane.withdraw_permission(&id).await;
            });
        }
    }
}

impl StdioControlPermissionGate {
    const ABORTED: &'static str = "Tool permission request failed: AbortError";
    const CLOSED: &'static str =
        "Tool permission request failed: Tool permission stream closed before response received";

    /// Wait for both decisions without applying a buffered approval. The
    /// notification timer measures only the time the host prompt is open.
    async fn wait_for_permission(
        &self,
        request_id: &str,
        turn: &CancellationToken,
        rx: oneshot::Receiver<Result<Utf16JsonProjection, String>>,
        notify: PermissionPromptNotifyGuard,
        hook_owns: impl std::future::Future<Output = bool>,
    ) -> Result<Utf16JsonProjection, String> {
        let hook = async {
            tokio::pin!(hook_owns);
            // Without an overlapping hook the vote is immediately ready.
            // A normal answer followed by EOF must still be delivered. If
            // the vote was pending, EOF invalidates any buffered approval.
            let owned = match futures::poll!(&mut hook_owns) {
                std::task::Poll::Ready(owned) => owned,
                std::task::Poll::Pending => tokio::select! {
                    biased;
                    () = self.plane.broker.closed.cancelled() => return Err(Self::CLOSED.to_owned()),
                    owned = hook_owns => owned,
                },
            };
            if owned {
                return Err("Permission request superseded by hook".to_owned());
            }
            Ok(())
        };
        let host = async {
            let reply = rx.await;
            notify.cancel();
            reply
                .map_err(|_| Self::CLOSED.to_owned())?
                .map_err(|error| format!("Tool permission request failed: {error}"))
        };
        tokio::select! {
            biased;
            () = turn.cancelled() => {
                self.plane.withdraw_permission(request_id).await;
                Err(Self::ABORTED.to_owned())
            }
            result = async { tokio::try_join!(biased; hook, host) } => result.map(|(_, reply)| reply),
        }
    }

    /// Build the decider over the shared control plane.
    #[must_use]
    pub fn new(plane: Arc<StdioControlPlane>) -> Self {
        Self {
            plane,
            persistence_enabled: std::sync::atomic::AtomicBool::new(true),
            persist_paths: None,
            prompt_notifier: std::sync::OnceLock::new(),
        }
    }

    /// SH-02 — attach the `permission_prompt` notifier once the orchestrator
    /// exists. Takes `&self` (not `self`) because the gate has already been
    /// moved into the runtime config as an `Arc<dyn PermissionGate>` by the time
    /// the orchestrator is available; the composition root keeps a typed clone
    /// of the same `Arc` and calls this on it.
    ///
    /// Idempotent: a second call is ignored, so the notifier can never be
    /// swapped mid-session.
    pub fn set_prompt_notifier(&self, notifier: Arc<dyn PermissionPromptNotifier>) {
        let _ = self.prompt_notifier.set(notifier);
    }

    /// Attach the settings-file roots so an ALLOW response's `updatedPermissions`
    /// rule updates are PERSISTED (mirrors `TuiPermissionGate::with_persist`):
    /// `lingxi_home` resolves `userSettings`, `cwd` resolves
    /// project/local settings. Without this the host's rule updates are parsed +
    /// dropped (no settings write).
    #[must_use]
    pub fn with_persist(mut self, paths: PermissionPaths) -> Self {
        self.persist_paths = Some(paths);
        self
    }

    /// Collapse a [`PermissionOutcome`] to the 2-valued [`PermissionDecision`]
    /// (dropping any `updated_input`) for the `check`/`check_with_worker` callers
    /// that cannot apply a rewrite.
    fn outcome_to_decision(outcome: PermissionOutcome) -> PermissionDecision {
        match outcome {
            PermissionOutcome::Allow { .. } | PermissionOutcome::AllowAuto { .. } => {
                PermissionDecision::Allow
            }
            PermissionOutcome::Deny { reason } => PermissionDecision::Deny { reason },
        }
    }

    /// Run the `can_use_tool` round-trip and map the host's decision to a
    /// [`PermissionOutcome`] (carrying any `updatedInput` rewrite).
    async fn decide_outcome(
        &self,
        name: &str,
        input: &Utf16JsonProjection,
        ctx: &PermissionCheckContext,
    ) -> PermissionOutcome {
        // §3.2 outbound request: emit `tool_name, input, tool_use_id` (+ agent_id
        // when a worker is present, + decision_reason / permission_suggestions /
        // blocked_path when supplied — claude-code `createCanUseTool` sends
        // `decision_reason: serializeDecisionReason(...)`,
        // `permission_suggestions: mainPermissionResult.suggestions`,
        // `blocked_path: mainPermissionResult.blockedPath`). Each is OMITTED when
        // absent (the oracle's `.optional()` fields). Use the REAL assistant
        // tool_use id when the dispatcher provides it (so the host can correlate +
        // dedup), else mint one.
        let tool_use_id = ctx
            .tool_use_id
            .clone()
            .unwrap_or_else(|| Uuid::new_v4().to_string());
        // claude-code `KNe(t.name)` — the SAME display name feeds both the
        // request's `display_name` field and the SH-02 notification message.
        let display_name = permission_display_name(name);
        let mut fields = vec![
            ("subtype".to_owned(), "can_use_tool".into()),
            ("tool_name".to_owned(), name.into()),
            // claude-code `createCanUseTool` sends `display_name:h1e(tool_name)`
            // UNCONDITIONALLY (a human-readable label the SDK host renders):
            // strip any MCP `__`-namespaced prefix segments, `_`→space, and
            // title-case each word initial (see `permission_display_name`).
            ("display_name".to_owned(), display_name.clone().into()),
            ("tool_use_id".to_owned(), tool_use_id.clone().into()),
        ];
        if let Some(w) = &ctx.worker {
            fields.push(("agent_id".to_owned(), w.name.as_str().into()));
        }
        if let Some(reason) = &ctx.decision_reason {
            fields.push(("decision_reason".to_owned(), reason.into()));
        }
        // GATE-WIRE-01: `decision_reason_type: decisionReason?.type` (the
        // DISCRIMINATED reason kind — `rule`/`mode`/`subcommandResults`/… — which
        // an SDK host parses for ask reasons where the `decision_reason` text is
        // `undefined`). Populated by the `PolicyPermissionGate` Ask path; OMITTED
        // when `None` (the LingXi-internal denial/auto-mode/bypass reasons carry
        // no CC `.type`).
        if let Some(rt) = &ctx.decision_reason_type {
            fields.push(("decision_reason_type".to_owned(), rt.as_str().into()));
            if rt == "rule" {
                if let Some(source) =
                    orchestrator::turn_loop::sdk_ask_rule_source(name, &tool_use_id)
                {
                    // Only a confirmed local flag rule proves this isn't
                    // a server-policy-only Ask. Keep the gate's action and
                    // persistence metadata independent from SDK display.
                    if source == "flagSettings" {
                        fields.push((
                            "server_policy_ask_only".to_owned(),
                            Utf16JsonProjection::plain(serde_json::json!(false)),
                        ));
                    }
                    fields.push(("decision_reason_rule_source".to_owned(), source.into()));
                }
            }
        }
        if let Some(approvable) = ctx.classifier_approvable {
            fields.push((
                "classifier_approvable".to_owned(),
                Utf16JsonProjection::parse(if approvable { "true" } else { "false" })
                    .expect("generated classifier boolean is valid JSON"),
            ));
        }
        if let Some(rule) = &ctx.matched_ask_rule {
            let mut rule_fields = vec![
                ("source".to_owned(), rule.source.as_str().into()),
                ("tool_name".to_owned(), rule.tool_name.as_str().into()),
            ];
            if let Some(content) = &rule.rule_content {
                rule_fields.push(("rule_content".to_owned(), content.clone()));
            }
            fields.push((
                "matched_ask_rule".to_owned(),
                Utf16JsonProjection::object(rule_fields)
                    .expect("matched ask rule has unique generated members"),
            ));
        }
        // Upstream uses `requiresUserInteraction?.() || undefined`: false is
        // represented by absence, never by a literal false field.
        if ctx.requires_user_interaction {
            fields.push((
                "requires_user_interaction".to_owned(),
                Utf16JsonProjection::parse("true")
                    .expect("generated interaction flag is valid JSON"),
            ));
        }
        // A requiresUserInteraction ask must not expose or honor a persistent
        // AllowAlways choice. Keep the key additive/optional for older hosts;
        // when supported, the exact oracle wire spelling is snake_case.
        let plan_transition = matches!(name, "EnterPlanMode" | "ExitPlanMode");
        if plan_transition || ctx.suppress_always_allow_rule {
            fields.push((
                "suppress_always_allow_rule".to_owned(),
                Utf16JsonProjection::parse("true")
                    .expect("generated suppression flag is valid JSON"),
            ));
        }
        // Eligibility is computed by the engine and carried opaquely to the
        // host. Do not let a client infer an Auto action from tool name/input.
        if !plan_transition {
            if let Some(prompt) = ctx.auto_mode_prompt {
                fields.push(("auto_mode_prompt".to_owned(), prompt.as_wire().into()));
            }
            if let Some(suggestions) = &ctx.permission_suggestions {
                fields.push(("permission_suggestions".to_owned(), suggestions.clone()));
            }
        }
        if let Some(path) = &ctx.blocked_path {
            fields.push(("blocked_path".to_owned(), path.as_str().into()));
        }
        // SH-02 — `A=Cou(KNe(t.name))` (oracle @ 307031502): arm the 6 s timer
        // AROUND the round trip. Every exit from here — response, host error,
        // turn abort, dropped channel — drops `notify_guard`, which is
        // upstream's `finally { A() }` / `clearTimeout`. A prompt answered
        // inside 6 s therefore fires no `Notification` hook at all.
        let notify_guard =
            PermissionPromptNotifyGuard::arm(self.prompt_notifier.get(), &display_name);
        fields.push(("input".to_owned(), input.clone()));
        if name == "Bash" {
            if let Some(key) = ["/description", "/command"]
                .into_iter()
                .find(|key| input.string_at(key).is_some_and(|text| !text.is_empty()))
            {
                fields.push((
                    "description".to_owned(),
                    input.subprojection(key).expect("verified Bash description"),
                ));
            }
        }
        // 2.1.322's SDK request builder inserts these shared members in this
        // order. Preserve additional LingXi facts after the shared contract.
        const NATIVE_ORDER: &[&str] = &[
            "subtype",
            "tool_name",
            "mcp_server",
            "title",
            "display_name",
            "input",
            "description",
            "tool_kind",
            "permission_suggestions",
            "blocked_path",
            "decision_reason",
            "decision_reason_type",
            "decision_reason_code",
            "decision_reason_rule_source",
            "decision_reason_hook_event",
            "decision_reason_hook_source",
            "decision_reason_hook_plugin_id",
            "server_policy_ask_only",
            "matched_ask_rule",
            "classifier_approvable",
            "tool_use_id",
            "agent_id",
            "plugin",
            "suppress_always_allow_rule",
            "default_to_no",
            "provenance_prompt_line",
            "requires_user_interaction",
        ];
        fields.sort_by_key(|(key, _)| {
            NATIVE_ORDER
                .iter()
                .position(|native| *native == key)
                .unwrap_or(usize::MAX)
        });
        let request = Utf16JsonProjection::object(fields)
            .expect("permission request has unique source members");
        // Keep the original turn's identity across a slow PermissionRequest
        // hook, even if an interrupt has already cleared the active slot.
        let turn = self.plane.active_turn_token().await.unwrap_or_default();
        let (request_id, rx) = self.plane.send_request(request, Some(tool_use_id)).await;
        let mut guard = PendingPermissionGuard(self.plane.clone(), Some(request_id.clone()));
        let hook_owns = orchestrator::turn_loop::stdio_hook_owns_prompt(async {
            let withdrawn = self.plane.withdraw_permission(&request_id).await;
            withdrawn && !turn.is_cancelled() && !self.plane.broker.closed.is_cancelled()
        });
        let result = self
            .wait_for_permission(&request_id, &turn, rx, notify_guard, hook_owns)
            .await;
        guard.1 = None;
        if turn.is_cancelled() {
            return PermissionOutcome::Deny {
                reason: Self::ABORTED.into(),
            };
        }
        match result {
            Ok(payload) => {
                if plan_transition {
                    // Validate before the generic one-shot conversion and
                    // before any file-backed permission updates can run.
                    if invalid_plan_approval_payload(name, &payload) {
                        return PermissionOutcome::Deny {
                            reason: "Invalid response to plan approval".into(),
                        };
                    }
                    return self.map_payload(payload).await.validate_plan_approval();
                }
                let mut outcome = self.map_payload(payload).await;
                if matches!(&outcome, PermissionOutcome::AllowAuto { .. })
                    && (ctx.auto_mode_prompt.is_none() || ctx.suppress_always_allow_rule)
                {
                    // A stale/malicious host response cannot switch mode unless
                    // the engine explicitly marked this request eligible. Keep
                    // the current approval as a one-shot allow.
                    outcome = match outcome {
                        PermissionOutcome::AllowAuto { updated_input } => {
                            PermissionOutcome::Allow {
                                updated_input,
                                permission_updates: Vec::new(),
                                decision_classification: Some(
                                    lingxi_core::host::permission_gate::ToolDecisionClassification::UserTemporary,
                                ),
                            }
                        }
                        other => other,
                    };
                }
                if ctx.suppress_always_allow_rule {
                    // A stale or malicious host can still return an
                    // AllowAlways-shaped response (`user_permanent` and/or
                    // updatedPermissions). Preserve the explicit approval for
                    // this invocation, but discard every rule update so no
                    // session/local persistence can be created.
                    if let PermissionOutcome::Allow {
                        permission_updates,
                        decision_classification,
                        ..
                    } = &mut outcome
                    {
                        permission_updates.clear();
                        if matches!(
                            decision_classification,
                            Some(lingxi_core::host::permission_gate::ToolDecisionClassification::UserPermanent)
                        ) {
                            *decision_classification = Some(
                                lingxi_core::host::permission_gate::ToolDecisionClassification::UserTemporary,
                            );
                        }
                    }
                }
                // §2b: persist every file-backed `updatedPermissions` union
                // member here. The outer PolicyPermissionGate applies the same
                // array to live state; persistence remains best-effort and can
                // never turn the host's allow into a deny.
                if let PermissionOutcome::Allow {
                    permission_updates, ..
                } = &outcome
                {
                    if !permission_updates.is_empty() {
                        self.persist_permission_updates_to_disk(permission_updates)
                            .await;
                    }
                }
                outcome
            }
            Err(reason) => PermissionOutcome::Deny {
                reason: reason.into(),
            },
        }
    }

    /// Parse + PERSIST the host's `updatedPermissions` rule updates from a
    /// `can_use_tool` ALLOW response (claude-code `persistPermissionUpdates`).
    ///
    /// Best-effort and fire-and-forget — 1:1 with the oracle, where
    /// `persistPermissionUpdates` is called without awaiting / surfacing errors:
    /// a parse skip or a [`permission::PersistError`] is logged and the allow
    /// still stands. Every file-backed update variant is persisted; session and
    /// CLI destinations remain live-only. A malformed entry is skipped without
    /// partially applying its valid-looking members.
    ///
    /// Live application is owned by the outer `PolicyPermissionGate`; this
    /// transport owns only the settings paths and therefore the durable half.
    async fn persist_permission_updates_to_disk(&self, updates: &[Utf16JsonProjection]) {
        if !self
            .persistence_enabled
            .load(std::sync::atomic::Ordering::Acquire)
        {
            return;
        }
        let Some(paths) = &self.persist_paths else {
            // No settings tree wired (e.g. unit tests) — parse-only, no write.
            return;
        };
        for raw in updates {
            let Some(update) = parse_persistent_permission_update(raw) else {
                tracing::debug!("Skipping malformed permission update from can_use_tool response");
                continue;
            };
            if let Err(e) = persist_parsed_permission_update(update, paths).await {
                tracing::warn!(
                    "Failed to persist permission update from can_use_tool response: {e}"
                );
            }
        }
    }

    /// Map a `PermissionToolOutput` payload onto a [`PermissionOutcome`] (§3.3).
    async fn map_payload(&self, projection: Utf16JsonProjection) -> PermissionOutcome {
        match projection.string_at("/behavior") {
            Some("allow") => {
                // §3.3 / strict schema: an allow result REQUIRES an `updatedInput`
                // object key (claude-code `PermissionAllowResultSchema`); a missing
                // (or non-object) key is a malformed allow → deny. The value may be
                // `{}` (no rewrite); only a NON-EMPTY object substitutes the tool
                // input (claude-code applies `updatedInput` "when it has keys").
                match projection.get_property("updatedInput") {
                    Some(updated_input_view) if updated_input_view.object_entries().is_some() => {
                        let updated_input = if updated_input_view
                            .object_entries()
                            .is_some_and(|entries| entries.is_empty())
                        {
                            None
                        } else {
                            projection.subprojection("/updatedInput").ok()
                        };
                        // §2b / `applyPermissionUpdates` + `persistPermissionUpdates`:
                        // an allow may also carry an `updatedPermissions` array of
                        // permission-rule updates the host wants applied + persisted.
                        // It is OPTIONAL and independent of `updatedInput`: a missing
                        // or non-array value is simply no updates (mirroring the
                        // oracle's `.catch(undefined)` — a malformed array is IGNORED,
                        // never a deny). The raw wire array is carried through and
                        // parsed + persisted by the consumer ([`Self::decide_outcome`]).
                        let permission_updates = projection
                            .array_len("/updatedPermissions")
                            .map(|count| {
                                (0..count)
                                    .map(|index| {
                                        projection
                                            .subprojection(&format!("/updatedPermissions/{index}"))
                                            .expect("source array member exists")
                                    })
                                    .collect()
                            })
                            .unwrap_or_default();
                        let decision_classification = projection
                            .string_at("/decisionClassification")
                            .and_then(|value| match value {
                                "user_temporary" => Some(
                                    lingxi_core::host::permission_gate::ToolDecisionClassification::UserTemporary,
                                ),
                                "user_permanent" => Some(
                                    lingxi_core::host::permission_gate::ToolDecisionClassification::UserPermanent,
                                ),
                                "user_reject" => Some(
                                    lingxi_core::host::permission_gate::ToolDecisionClassification::UserReject,
                                ),
                                _ => None,
                            });
                        let auto_selected = projection
                            .string_at("/permissionMode")
                            .or_else(|| projection.string_at("/mode"))
                            == Some("auto");
                        if auto_selected {
                            PermissionOutcome::AllowAuto { updated_input }
                        } else {
                            PermissionOutcome::Allow {
                            updated_input,
                            permission_updates,
                            decision_classification,
                            }
                        }
                    }
                    _ => PermissionOutcome::Deny {
                        reason: "Tool permission request failed: malformed allow result (missing updatedInput)"
                            .into(),
                    },
                }
            }
            Some("allow_auto") => {
                let updated_input = projection
                    .get_property("updatedInput")
                    .filter(|value| {
                        value
                            .object_entries()
                            .is_some_and(|entries| !entries.is_empty())
                    })
                    .and_then(|_| projection.subprojection("/updatedInput").ok());
                PermissionOutcome::AllowAuto { updated_input }
            }
            Some("deny") => {
                // The oracle's deny schema REQUIRES `message`; a deny without it
                // is a Zod parse failure → the createCanUseTool catch denies with
                // the "Tool permission request failed: <error>" family, NOT a
                // hard-coded "Permission denied".
                let Some(_message) = projection
                    .get_property("message")
                    .filter(|value| value.as_str().is_some())
                else {
                    return PermissionOutcome::Deny {
                        reason: "Tool permission request failed: malformed deny result (missing message)"
                            .into(),
                    };
                };
                if projection
                    .get_property("interrupt")
                    .is_some_and(|value| value.as_bool() == Some(true))
                {
                    // deny+interrupt: abort the whole turn, not just this tool
                    // (§3.4 — the binary calls `ctx.abortController.abort()`).
                    self.plane.cancel_active_turn().await;
                }
                PermissionOutcome::Deny {
                    reason: projection
                        .subprojection("/message")
                        .expect("validated source message exists"),
                }
            }
            // Any non-allow/deny behavior is a schema-invalid result; the oracle
            // funnels it through the same "Tool permission request failed: …"
            // catch (the exact suffix is a ZodError serialization we don't
            // reproduce — the byte-faithful part is the prefix).
            _ => PermissionOutcome::Deny {
                reason: "Tool permission request failed: invalid permission result".into(),
            },
        }
    }
}

#[derive(Debug)]
enum PersistentPermissionUpdate {
    AddRules(Vec<PermissionUpdate>),
    ReplaceRules {
        behavior: PermissionBehavior,
        rules: Vec<PermissionRule>,
        destination: PermissionUpdateDestination,
    },
    RemoveRules(Vec<PermissionUpdate>),
    SetMode {
        mode: String,
        destination: PermissionUpdateDestination,
    },
    Directories {
        directories: Vec<String>,
        add: bool,
        destination: PermissionUpdateDestination,
    },
}

/// Strictly parse one `permissionUpdateSchema` union member. A malformed rule
/// makes the whole member invalid so persistence cannot apply a partial prefix.
fn parse_persistent_permission_update(
    raw: &Utf16JsonProjection,
) -> Option<PersistentPermissionUpdate> {
    let kind = raw.string_at("/type")?;
    let destination = raw.string_at("/destination").and_then(parse_destination)?;
    match kind {
        "addRules" | "replaceRules" | "removeRules" => {
            let behavior = raw.string_at("/behavior").and_then(parse_behavior)?;
            let source = source_for_destination(destination);
            let count = raw.array_len("/rules")?;
            let rules = (0..count)
                .map(|index| {
                    let pointer = format!("/rules/{index}");
                    raw.at_pointer(&pointer)?.object_entries()?;
                    let tool_name = source_string_to_string(raw, &format!("{pointer}/toolName"))?;
                    let rule_content_pointer = format!("{pointer}/ruleContent");
                    let rule_content = match raw.at_pointer(&rule_content_pointer) {
                        None => None,
                        Some(value) if value.as_str().is_some() => {
                            Some(raw.subprojection(&rule_content_pointer).ok()?)
                        }
                        Some(_) => return None,
                    };
                    Some(PermissionRule {
                        value: PermissionRuleValue {
                            tool_name: permission::rule::normalize_legacy_tool_name(&tool_name),
                            rule_content,
                            original_rule: None,
                        },
                        behavior,
                        source,
                    })
                })
                .collect::<Option<Vec<_>>>()?;
            if kind == "replaceRules" {
                Some(PersistentPermissionUpdate::ReplaceRules {
                    behavior,
                    rules,
                    destination,
                })
            } else {
                let updates = rules
                    .into_iter()
                    .map(|rule| PermissionUpdate { rule, destination })
                    .collect();
                if kind == "addRules" {
                    Some(PersistentPermissionUpdate::AddRules(updates))
                } else {
                    Some(PersistentPermissionUpdate::RemoveRules(updates))
                }
            }
        }
        "setMode" => {
            let mode = raw.string_at("/mode")?;
            let mode = permission::PermissionMode::from_chat_wire(mode)?.wire_str();
            Some(PersistentPermissionUpdate::SetMode {
                mode: mode.to_string(),
                destination,
            })
        }
        "addDirectories" | "removeDirectories" => {
            let count = raw.array_len("/directories")?;
            let directories = (0..count)
                .map(|index| source_string_to_string(raw, &format!("/directories/{index}")))
                .collect::<Option<Vec<_>>>()?;
            // `persistPermissionUpdates` rejects the whole directory update
            // when any member contains NUL. Validate before handing the array
            // to the persistence layer so a mixed valid/NUL update cannot
            // create a partial settings write.
            if let Some(directory) = directories
                .iter()
                .find(|directory| directory.contains('\0'))
            {
                tracing::debug!("{}", directory_update_null_byte_reason(kind, directory));
                return None;
            }
            Some(PersistentPermissionUpdate::Directories {
                directories,
                add: kind == "addDirectories",
                destination,
            })
        }
        _ => None,
    }
}

/// Convert a source string only when every UTF-16 code unit forms valid Rust
/// text; permission rules and paths use scalar-value host APIs downstream.
fn source_string_to_string(source: &Utf16JsonProjection, pointer: &str) -> Option<String> {
    String::from_utf16(&source.string_units(pointer)?).ok()
}

fn directory_update_null_byte_reason(update_type: &str, directory: &str) -> String {
    format!("{update_type} carries a directory containing a null byte: {directory}")
}

async fn persist_parsed_permission_update(
    update: PersistentPermissionUpdate,
    paths: &PermissionPaths,
) -> Result<(), permission::PersistError> {
    match update {
        PersistentPermissionUpdate::AddRules(updates) => {
            if let Some(first) = updates.first() {
                let destination = first.destination;
                let rules: Vec<_> = updates.into_iter().map(|update| update.rule).collect();
                persist_permission_rule_set(&rules, true, destination, paths).await?;
            }
        }
        PersistentPermissionUpdate::ReplaceRules {
            behavior,
            rules,
            destination,
        } => {
            replace_permission_rules(behavior, &rules, destination, paths).await?;
        }
        PersistentPermissionUpdate::RemoveRules(updates) => {
            if let Some(first) = updates.first() {
                let destination = first.destination;
                let rules: Vec<_> = updates.into_iter().map(|update| update.rule).collect();
                persist_permission_rule_set(&rules, false, destination, paths).await?;
            }
        }
        PersistentPermissionUpdate::SetMode { mode, destination } => {
            persist_permission_mode(&mode, destination, paths).await?;
        }
        PersistentPermissionUpdate::Directories {
            directories,
            add,
            destination,
        } => {
            persist_workspace_directories(&directories, add, destination, paths).await?;
        }
    }
    Ok(())
}

/// Map the wire behavior string (`allow`/`deny`/`ask`) to a [`PermissionBehavior`].
fn parse_behavior(s: &str) -> Option<PermissionBehavior> {
    match s {
        "allow" => Some(PermissionBehavior::Allow),
        "deny" => Some(PermissionBehavior::Deny),
        "ask" => Some(PermissionBehavior::Ask),
        _ => None,
    }
}

/// Map the wire destination string to a [`PermissionUpdateDestination`]
/// (`permissionUpdateDestinationSchema`).
fn parse_destination(s: &str) -> Option<PermissionUpdateDestination> {
    match s {
        "userSettings" => Some(PermissionUpdateDestination::UserSettings),
        "projectSettings" => Some(PermissionUpdateDestination::ProjectSettings),
        "localSettings" => Some(PermissionUpdateDestination::LocalSettings),
        "session" => Some(PermissionUpdateDestination::Session),
        "cliArg" => Some(PermissionUpdateDestination::CliArg),
        _ => None,
    }
}

/// The [`PermissionRuleSource`] a rule persisted to `destination` should carry
/// (the file it lives in determines its precedence on the next load).
fn source_for_destination(dest: PermissionUpdateDestination) -> PermissionRuleSource {
    match dest {
        PermissionUpdateDestination::UserSettings => {
            PermissionRuleSource::Settings(lingxi_core::types::SettingsScope::User)
        }
        PermissionUpdateDestination::ProjectSettings => {
            PermissionRuleSource::Settings(lingxi_core::types::SettingsScope::Project)
        }
        PermissionUpdateDestination::LocalSettings => {
            PermissionRuleSource::Settings(lingxi_core::types::SettingsScope::Local)
        }
        PermissionUpdateDestination::CliArg => PermissionRuleSource::CliArg,
        PermissionUpdateDestination::Session => PermissionRuleSource::Session,
    }
}

/// Port of claude-code `h1e(e)` — the `display_name` a `can_use_tool`
/// control_request carries for a tool.
///
/// ```js
/// function h1e(e){return(e.split("__").pop()||e).replace(/_/g," ").replace(/\b\w/g,(r)=>r.toUpperCase())}
/// ```
///
/// 1. Take the LAST `__`-delimited segment (strips an MCP `mcp__server__` prefix
///    so only the bare tool name remains); if that segment is empty (a trailing
///    `__`), fall back to the full name — matching JS `pop() || e`.
/// 2. Replace every `_` with a space.
/// 3. Title-case: uppercase the first word char of each word (JS `\b\w`).
fn permission_display_name(name: &str) -> String {
    let last = name.rsplit("__").next().unwrap_or(name);
    let last = if last.is_empty() { name } else { last };
    let spaced = last.replace('_', " ");
    let mut out = String::with_capacity(spaced.len());
    // JS `\w` is ASCII [A-Za-z0-9_]; after the `_`→space pass only alphanumerics
    // remain as word chars. Uppercase the first word char after any boundary.
    let mut prev_is_word = false;
    for ch in spaced.chars() {
        let is_word = ch.is_ascii_alphanumeric() || ch == '_';
        if is_word && !prev_is_word {
            out.push(ch.to_ascii_uppercase());
        } else {
            out.push(ch);
        }
        prev_is_word = is_word;
    }
    out
}

#[async_trait]
impl PermissionGate for StdioControlPermissionGate {
    fn set_permission_persistence_enabled(&self, enabled: bool) {
        self.persistence_enabled
            .store(enabled, std::sync::atomic::Ordering::Release);
    }

    async fn check(&self, name: &str, input: &Utf16JsonProjection) -> PermissionDecision {
        Self::outcome_to_decision(
            self.decide_outcome(name, input, &PermissionCheckContext::default())
                .await,
        )
    }

    async fn check_with_worker(
        &self,
        name: &str,
        input: &Utf16JsonProjection,
        worker: Option<PromptWorker>,
    ) -> PermissionDecision {
        let ctx = PermissionCheckContext {
            worker,
            ..PermissionCheckContext::default()
        };
        Self::outcome_to_decision(self.decide_outcome(name, input, &ctx).await)
    }

    async fn check_with_context(
        &self,
        name: &str,
        input: &Utf16JsonProjection,
        ctx: &PermissionCheckContext,
    ) -> PermissionOutcome {
        self.decide_outcome(name, input, ctx).await
    }

    async fn persist_permission_updates(&self, updates: &[Utf16JsonProjection]) {
        self.persist_permission_updates_to_disk(updates).await;
    }

    /// GATE-SYSMSG-01: emit the `permission_denied` system message when the OUTER
    /// `PolicyPermissionGate` locally denies a tool. Mirrors `createCanUseTool`'s
    /// deny arm; the `agent_id` comes from the worker context exactly like the
    /// `can_use_tool` request.
    async fn on_permission_denied(
        &self,
        name: &str,
        ctx: &PermissionCheckContext,
        decision_reason_type: Option<&str>,
        decision_reason: Option<&Utf16JsonProjection>,
        message: &Utf16JsonProjection,
    ) {
        self.plane
            .emit_permission_denied(
                name,
                ctx.tool_use_id.as_deref(),
                ctx.worker.as_ref().map(|w| w.name.as_str()),
                decision_reason_type,
                decision_reason,
                message,
            )
            .await;
    }
}

/// Print mode can publish decisions even when no client can answer a prompt.
/// Keep the same fail-closed transport as plain text and never request input.
pub(super) struct PrintPermissionGate(pub Arc<StdioControlPlane>);

#[async_trait]
impl PermissionGate for PrintPermissionGate {
    fn has_approval_surface(&self) -> bool {
        false
    }

    async fn check(&self, name: &str, input: &Utf16JsonProjection) -> PermissionDecision {
        permission::DenyOnAskGate.check(name, input).await
    }

    async fn on_permission_denied(
        &self,
        name: &str,
        ctx: &PermissionCheckContext,
        decision_reason_type: Option<&str>,
        decision_reason: Option<&Utf16JsonProjection>,
        message: &Utf16JsonProjection,
    ) {
        self.0
            .emit_permission_denied(
                name,
                ctx.tool_use_id.as_deref(),
                ctx.worker.as_ref().map(|worker| worker.name.as_str()),
                decision_reason_type,
                decision_reason,
                message,
            )
            .await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use permission::gate::MatchedAskRule;
    use serde_json::{json, Value};
    use tokio::sync::mpsc;

    fn source(value: Value) -> Utf16JsonProjection {
        Utf16JsonProjection::from_serde_value(&value).expect("test JSON value is valid")
    }

    fn value(source: &Utf16JsonProjection) -> Value {
        serde_json::from_str(&source.to_json_string().unwrap()).unwrap()
    }

    fn parse_test_update(value: Value) -> Option<PersistentPermissionUpdate> {
        parse_persistent_permission_update(&source(value))
    }

    /// Build a plane wired to an in-memory outbound channel; the receiver lets a
    /// test read the frames the plane emits (simulating the host on stdin).
    fn plane_with_channel() -> (Arc<StdioControlPlane>, mpsc::UnboundedReceiver<OutboundMsg>) {
        let (tx, rx) = mpsc::unbounded_channel::<OutboundMsg>();
        (StdioControlPlane::new(Arc::new(tx)), rx)
    }

    fn outbound_line(msg: OutboundMsg) -> String {
        match msg {
            OutboundMsg::Line(line) => line,
            OutboundMsg::StreamEvent(line) => line,
            OutboundMsg::Heartbeats(_) => panic!("unexpected heartbeat message"),
            OutboundMsg::Flush(_)
            | OutboundMsg::Shutdown(_)
            | OutboundMsg::ShutdownBeforeRuntime(_)
            | OutboundMsg::PublishJson(_)
            | OutboundMsg::RefreshHeldResultTotals(_) => {
                panic!("unexpected output barrier")
            }
        }
    }

    #[test]
    fn inbound_render_cancel_retains_owner_and_exact_request_identity() {
        let (plane, mut rx) = plane_with_channel();
        let first_id = Utf16JsonProjection::parse(r#""\ud800""#).unwrap();
        let other_id = Utf16JsonProjection::parse(r#""\ud801""#).unwrap();
        let first = plane.begin_inbound_ui_request(&first_id).unwrap();
        let other = plane.begin_inbound_ui_request(&other_id).unwrap();
        plane.cancel_inbound_request(&first_id);
        assert_eq!(
            plane.inbound_ui_requests.lock().unwrap().len(),
            2,
            "cancellation does not retire the owner"
        );
        first
            .reply_if_live(|| panic!("cancelled render must not reply"))
            .unwrap();
        let delivered = std::sync::atomic::AtomicBool::new(false);
        other
            .reply_if_live(|| {
                delivered.store(true, std::sync::atomic::Ordering::Relaxed);
                Ok(())
            })
            .unwrap();
        assert!(delivered.load(std::sync::atomic::Ordering::Relaxed));
        assert!(
            matches!(
                rx.try_recv(),
                Err(tokio::sync::mpsc::error::TryRecvError::Empty)
            ),
            "inbound cancellation never echoes a wire cancel"
        );
        drop(first);
        drop(other);
        assert!(plane.inbound_ui_requests.lock().unwrap().is_empty());
    }

    #[test]
    fn replaced_render_owner_cannot_retire_or_reply_for_new_generation() {
        let (plane, _) = plane_with_channel();
        let id = source(json!("render"));
        let old = plane.begin_inbound_ui_request(&id).unwrap();
        let current = plane.begin_inbound_ui_request(&id).unwrap();
        old.reply_if_live(|| panic!("replaced render must not reply"))
            .unwrap();
        drop(old);
        assert_eq!(plane.inbound_ui_requests.lock().unwrap().len(), 1);
        current.reply_if_live(|| Ok(())).unwrap();
        drop(current);
        assert!(plane.inbound_ui_requests.lock().unwrap().is_empty());
    }

    #[test]
    fn direct_mcp_cancel_answers_current_owner_but_supersession_does_not() {
        let (plane, _) = plane_with_channel();
        let id = source(json!("mcp-call"));
        let old = plane.begin_inbound_ui_request(&id).unwrap();
        old.cancellation_token().cancel();
        let mut answered = false;
        old.reply_if_current(|| {
            answered = true;
            Ok(())
        })
        .unwrap();
        assert!(answered);
        let current = plane.begin_inbound_ui_request(&id).unwrap();
        old.reply_if_current(|| panic!("superseded control call must not reply"))
            .unwrap();
        drop(old);
        current.reply_if_current(|| Ok(())).unwrap();
        drop(current);
        assert!(plane.inbound_ui_requests.lock().unwrap().is_empty());
    }

    fn success_response(request_id: &str, payload: Value) -> Utf16JsonProjection {
        source(json!({
            "type": "control_response",
            "response": {
                "subtype": "success",
                "request_id": request_id,
                "response": payload,
            }
        }))
    }

    // ── GATE-SYSMSG-01: permission_denied system message ──

    #[tokio::test]
    async fn emit_permission_denied_full_frame_shape() {
        let (plane, mut rx) = plane_with_channel();
        let sid = Arc::new(Mutex::new("sess-123".to_string()));
        plane.set_session_id(sid);
        let reason = Utf16JsonProjection::from("dangerous rm");
        let message = Utf16JsonProjection::from("Permission denied: rm");

        plane
            .emit_permission_denied(
                "Bash",
                Some("tu-9"),
                Some("agent-A"),
                Some("safetyCheck"),
                Some(&reason),
                &message,
            )
            .await;

        let line = outbound_line(rx.recv().await.unwrap());
        // Key ORDER must match the oracle (serde_json preserve_order → wire order).
        let map: serde_json::Map<String, Value> = serde_json::from_str(&line).unwrap();
        let keys: Vec<&str> = map.keys().map(String::as_str).collect();
        assert_eq!(
            keys,
            vec![
                "type",
                "subtype",
                "tool_name",
                "tool_use_id",
                "agent_id",
                "decision_reason_type",
                "decision_reason",
                "message",
                "uuid",
                "session_id",
                "written_at",
            ]
        );
        let f: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(f["type"], "system");
        assert_eq!(f["subtype"], "permission_denied");
        assert_eq!(f["tool_name"], "Bash");
        assert_eq!(f["tool_use_id"], "tu-9");
        assert_eq!(f["agent_id"], "agent-A");
        assert_eq!(f["decision_reason_type"], "safetyCheck");
        assert_eq!(f["decision_reason"], "dangerous rm");
        assert_eq!(f["message"], "Permission denied: rm");
        assert_eq!(f["session_id"], "sess-123");
        assert!(f["uuid"].as_str().is_some_and(|u| !u.is_empty()));
    }

    #[tokio::test]
    async fn emit_permission_denied_omits_absent_optionals() {
        let (plane, mut rx) = plane_with_channel();
        // No session id wired, no optionals — the oracle `.optional()` fields are
        // OMITTED (never emitted as null).
        let message = Utf16JsonProjection::from("denied");
        plane
            .emit_permission_denied("Read", None, None, None, None, &message)
            .await;
        let f: Value = serde_json::from_str(&outbound_line(rx.recv().await.unwrap())).unwrap();
        assert_eq!(f["subtype"], "permission_denied");
        assert_eq!(f["tool_name"], "Read");
        assert_eq!(f["message"], "denied");
        assert!(f.get("tool_use_id").is_none());
        assert!(f.get("agent_id").is_none());
        assert!(f.get("decision_reason_type").is_none());
        assert!(f.get("decision_reason").is_none());
        // session_id is present-but-empty when no stream handle is wired.
        assert_eq!(f["session_id"], "");
    }

    #[tokio::test]
    async fn permission_denied_session_id_reflects_late_set() {
        let (plane, mut rx) = plane_with_channel();
        // Wire an EMPTY handle (as at boot), then let the "stream" set the real id
        // afterwards through the SAME shared Mutex.
        let sid = Arc::new(Mutex::new(String::new()));
        plane.set_session_id(sid.clone());
        *sid.lock().await = "sess-late".to_string();
        let message = Utf16JsonProjection::from("x");
        plane
            .emit_permission_denied("Bash", None, None, None, None, &message)
            .await;
        let f: Value = serde_json::from_str(&outbound_line(rx.recv().await.unwrap())).unwrap();
        assert_eq!(f["session_id"], "sess-late");
    }

    #[tokio::test]
    async fn mcp_default_host_question_uses_only_returned_answers() {
        use tool_ui::ask_user_question::{AskUserQuestionResolver, HostQuestionResolver, Question};
        let (plane, mut rx) = plane_with_channel();
        let resolver =
            HostQuestionResolver(Arc::new(StdioControlPermissionGate::new(plane.clone())));
        let input = source(
            json!({"questions":[{"question":"Pick","header":"Choice","options":[{"label":"A","description":"first"},{"label":"B","description":"second"}]}],"answers":{"Pick":"A"}}),
        );
        let questions = [Question {
            question: "Pick".into(),
            header: "Choice".into(),
            options: vec![],
            multi_select: false,
        }];
        let host = async {
            let frame: Value =
                serde_json::from_str(&outbound_line(rx.recv().await.unwrap())).unwrap();
            assert_eq!(frame["request"]["tool_use_id"], "question-id");
            assert!(frame["request"]["input"].get("answers").is_none());
            plane
                .resolve_response(&success_response(
                    frame["request_id"].as_str().unwrap(),
                    json!({"behavior":"allow","updatedInput":{"answers":{"Pick":"B"}}}),
                ))
                .await;
        };
        let (result, ()) = tokio::join!(
            resolver.resolve_call(&questions, true, &input, Some("question-id")),
            host
        );
        assert_eq!(result.unwrap()[0].1.string_at(""), Some("B"));
    }

    #[tokio::test]
    async fn send_request_emits_frame_and_resolves_success() {
        let (plane, mut rx) = plane_with_channel();
        let (req_id, fut) = plane
            .send_request(
                source(json!({"subtype": "can_use_tool", "tool_name": "Bash"})),
                Some("tu1".to_string()),
            )
            .await;

        let line = outbound_line(rx.recv().await.expect("frame emitted"));
        let frame: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(frame["type"], "control_request");
        assert_eq!(frame["request"]["tool_name"], "Bash");
        assert_eq!(frame["request_id"].as_str().unwrap(), req_id);

        plane
            .resolve_response(&success_response(&req_id, json!({"behavior": "allow"})))
            .await;
        let payload = fut.await.unwrap().unwrap();
        assert_eq!(value(&payload)["behavior"], "allow");
    }

    #[tokio::test]
    async fn resolve_response_error_subtype_rejects() {
        let (plane, _rx) = plane_with_channel();
        let (req_id, fut) = plane
            .send_request(source(json!({"subtype": "can_use_tool"})), None)
            .await;

        let resp = json!({
            "type": "control_response",
            "response": {"subtype": "error", "request_id": req_id, "error": "boom"}
        });
        plane.resolve_response(&source(resp.clone())).await;
        assert_eq!(fut.await.unwrap().unwrap_err(), "boom");
    }

    #[tokio::test]
    async fn success_with_no_inner_payload_resolves_empty_object() {
        let (plane, _rx) = plane_with_channel();
        let (req_id, fut) = plane
            .send_request(source(json!({"subtype": "x"})), None)
            .await;
        // `response` key absent (the `rn(gt)` no-payload case).
        let resp = json!({
            "type": "control_response",
            "response": {"subtype": "success", "request_id": req_id}
        });
        plane.resolve_response(&source(resp.clone())).await;
        assert_eq!(value(&fut.await.unwrap().unwrap()), json!({}));
    }

    #[tokio::test]
    async fn mcp_dropped_host_question_is_not_replayed() {
        let (plane, mut rx) = plane_with_channel();
        let gate = StdioControlPermissionGate::new(plane.clone());
        let input = source(json!({}));
        let check = tokio::spawn(async move { gate.check("AskUserQuestion", &input).await });
        let line = outbound_line(rx.recv().await.unwrap());
        let prompt: Value = serde_json::from_str(&line).unwrap();
        check.abort();
        let _ = check.await;
        assert!(plane.pending_permission_requests().await.is_empty());
        let cancel = tokio::time::timeout(std::time::Duration::from_secs(2), rx.recv())
            .await
            .unwrap()
            .unwrap();
        let cancel: Value = serde_json::from_str(&outbound_line(cancel)).unwrap();
        assert_eq!(cancel["type"], "control_cancel_request");
        assert_eq!(cancel["request_id"], prompt["request_id"]);
    }

    #[tokio::test]
    async fn native_358_permission_request_drop_after_reply_does_not_cancel_again() {
        let (plane, mut lines) = plane_with_channel();
        let gate = StdioControlPermissionGate::new(plane.clone());
        let input = source(json!({}));
        let mut wait = Box::pin(gate.check("Bash", &input));
        assert!(futures::poll!(&mut wait).is_pending());
        let line = outbound_line(lines.try_recv().unwrap());
        let request: Value = serde_json::from_str(&line).unwrap();
        let id = request["request_id"].as_str().unwrap();
        plane
            .resolve_response(&success_response(
                id,
                json!({
                    "behavior":"deny", "message":"declined"
                }),
            ))
            .await;
        // Drop the waiter before it consumes the reply. Waiting for the
        // final sender to close also waits for the asynchronous drop guard.
        drop(wait);
        drop(gate);
        drop(plane);
        assert!(
            tokio::time::timeout(std::time::Duration::from_secs(2), lines.recv())
                .await
                .unwrap()
                .is_none()
        );
    }

    #[tokio::test]
    async fn native_358_permission_request_buffered_approval_stops_at_interrupt_or_eof() {
        for eof in [false, true] {
            let (plane, mut lines) = plane_with_channel();
            let gate = StdioControlPermissionGate::new(plane.clone());
            let turn = CancellationToken::new();
            let (id, rx) = plane
                .send_request(
                    source(json!({"subtype":"can_use_tool","tool_use_id":"a"})),
                    Some("a".into()),
                )
                .await;
            let _ = lines.try_recv().unwrap();
            let (vote, voting) = oneshot::channel();
            let wait = gate.wait_for_permission(
                &id,
                &turn,
                rx,
                PermissionPromptNotifyGuard::arm(None, "Bash"),
                async { voting.await.unwrap() },
            );
            tokio::pin!(wait);
            assert!(futures::poll!(&mut wait).is_pending());
            plane.resolve_response(&success_response(&id, json!({
                "behavior":"allow","updatedInput":{"command":"printf ok"},
                "updatedPermissions":[{"type":"setMode","mode":"acceptEdits","destination":"session"}]
            }))).await;
            assert!(
                futures::poll!(&mut wait).is_pending(),
                "host reply bypassed the hook"
            );
            let expected = if eof {
                plane.close_input("closed").await;
                StdioControlPermissionGate::CLOSED
            } else {
                turn.cancel();
                StdioControlPermissionGate::ABORTED
            };
            // Both the cancellation and hook continuation are ready on the
            // same poll. The buffered approval must never reach map_payload.
            vote.send(false).unwrap();
            assert_eq!(wait.await.unwrap_err(), expected);
            assert!(lines.try_recv().is_err(), "cancelled a resolved prompt");
        }
    }

    #[tokio::test]
    async fn native_358_permission_request_keeps_original_turn_and_plain_reply_before_eof() {
        for interrupt in [false, true] {
            let (plane, mut lines) = plane_with_channel();
            let gate = StdioControlPermissionGate::new(plane.clone());
            let turn = CancellationToken::new();
            plane.set_active_turn(turn.clone()).await;
            let input = source(json!({}));
            let wait = gate.check("Bash", &input);
            tokio::pin!(wait);
            assert!(futures::poll!(&mut wait).is_pending());
            let line = outbound_line(lines.try_recv().unwrap());
            let request: Value = serde_json::from_str(&line).unwrap();
            let id = request["request_id"].as_str().unwrap();
            plane
                .resolve_response(&success_response(
                    id,
                    json!({
                        "behavior":"allow","updatedInput":{}
                    }),
                ))
                .await;
            let expected = if interrupt {
                turn.cancel();
                plane.set_active_turn(CancellationToken::new()).await;
                PermissionDecision::Deny {
                    reason: StdioControlPermissionGate::ABORTED.into(),
                }
            } else {
                // The non-overlapping path keeps a completed response.
                plane.close_input("closed").await;
                PermissionDecision::Allow
            };
            assert_eq!(wait.await, expected);
            assert!(lines.try_recv().is_err(), "cancelled a resolved prompt");
        }
    }

    #[tokio::test]
    async fn turn_abort_emits_control_cancel_request_and_denies() {
        // §1.4 / §3.1: a turn abort while the gate awaits cancels the outbound
        // request and denies.
        let (plane, mut rx) = plane_with_channel();
        let token = CancellationToken::new();
        plane.set_active_turn(token.clone()).await;
        let gate = StdioControlPermissionGate::new(plane.clone());
        let input = source(json!({}));
        let check = tokio::spawn(async move { gate.check("Bash", &input).await });

        // Drain the can_use_tool request, then abort the turn.
        let line = outbound_line(rx.recv().await.unwrap());
        assert_eq!(
            serde_json::from_str::<Value>(&line).unwrap()["request"]["subtype"],
            "can_use_tool"
        );
        token.cancel();

        assert_eq!(
            check.await.unwrap(),
            PermissionDecision::Deny {
                reason: "Tool permission request failed: AbortError".into()
            }
        );
        // A control_cancel_request frame is emitted to the host.
        let cancel_line = outbound_line(rx.recv().await.expect("cancel frame emitted"));
        let cancel: Value = serde_json::from_str(&cancel_line).unwrap();
        assert_eq!(cancel["type"], "control_cancel_request");
        assert!(cancel["request_id"].is_string());
    }

    #[tokio::test]
    async fn duplicate_control_response_for_resolved_tool_use_is_dropped() {
        // §1.5: resolve once (tracking the tool_use_id), then a duplicate
        // response (orphan, same toolUseID) is dropped without re-resolving.
        let (plane, _rx) = plane_with_channel();
        let (req_id, fut) = plane
            .send_request(
                source(json!({"subtype": "can_use_tool"})),
                Some("tu-dup".to_string()),
            )
            .await;
        plane
            .resolve_response(&success_response(
                &req_id,
                json!({"behavior": "allow", "toolUseID": "tu-dup"}),
            ))
            .await;
        assert_eq!(value(&fut.await.unwrap().unwrap())["behavior"], "allow");

        // The duplicate has a NEW request_id (orphan) but the same toolUseID.
        let dup = json!({
            "type": "control_response",
            "response": {
                "subtype": "success",
                "request_id": "late-redelivery",
                "response": {"behavior": "allow", "toolUseID": "tu-dup"}
            }
        });
        // Must not panic / double-resolve; the tool_use_id is in the resolved ring.
        plane.resolve_response(&source(dup.clone())).await;
        assert!(plane.is_resolved("tu-dup").await);
    }

    #[tokio::test]
    async fn fail_all_pending_rejects_in_flight_requests() {
        // §EOF: stdin close must reject every pending control_request so an
        // awaiting gate does not hang forever.
        let (plane, _rx) = plane_with_channel();
        let (_id1, fut1) = plane
            .send_request(source(json!({"subtype": "can_use_tool"})), Some("a".into()))
            .await;
        let (_id2, fut2) = plane
            .send_request(source(json!({"subtype": "can_use_tool"})), Some("b".into()))
            .await;
        plane
            .fail_all_pending("Tool permission stream closed before response received")
            .await;
        assert_eq!(
            fut1.await.unwrap().unwrap_err(),
            "Tool permission stream closed before response received"
        );
        assert_eq!(
            fut2.await.unwrap().unwrap_err(),
            "Tool permission stream closed before response received"
        );
        // Drained tool_use_ids are tracked so a late re-delivery is still deduped.
        assert!(plane.is_resolved("a").await);
        assert!(plane.is_resolved("b").await);
    }

    #[tokio::test]
    async fn gate_hang_is_broken_by_fail_all_pending() {
        // The end-to-end #3 scenario: a gate awaiting can_use_tool is unblocked
        // (denied) when fail_all_pending fires on EOF.
        let (plane, mut rx) = plane_with_channel();
        let gate = StdioControlPermissionGate::new(plane.clone());
        let input = source(json!({}));
        let check = tokio::spawn(async move { gate.check("Bash", &input).await });
        // Drain the emitted can_use_tool request, then simulate stdin EOF.
        let _ = rx.recv().await.unwrap();
        plane
            .fail_all_pending("Tool permission stream closed before response received")
            .await;
        match check.await.unwrap() {
            PermissionDecision::Deny { reason } => {
                assert!(reason
                    .string_at("")
                    .unwrap()
                    .contains("Tool permission stream closed before response received"));
            }
            other => panic!("expected Deny on EOF, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn orphan_response_is_dropped_without_panic() {
        let (plane, _rx) = plane_with_channel();
        plane
            .resolve_response(&success_response("does-not-exist", json!({})))
            .await;
        // No pending entry to resolve, and no recovery sink wired — warn+drop.
    }

    #[tokio::test]
    async fn genuine_orphan_with_sink_forwards_orphaned_permission_command() {
        let (plane, _rx) = plane_with_channel();
        let (orphan_tx, mut orphan_rx) = mpsc::unbounded_channel::<OrphanedPermission>();
        plane.set_orphan_sender(orphan_tx).await;

        // A genuine orphan: no pending request for this request_id, and the
        // payload's toolUseID is not a known-resolved duplicate.
        plane
            .resolve_response(&success_response(
                "no-such-request",
                json!({
                    "behavior": "allow",
                    "updatedInput": { "command": "ls -la" },
                    "toolUseID": "toolu_orphan_1",
                }),
            ))
            .await;

        let cmd = orphan_rx.try_recv().expect("orphan command forwarded");
        assert_eq!(cmd.tool_use_id.as_str(), "toolu_orphan_1");
        assert_eq!(value(&cmd.permission_decision)["behavior"], "allow");
        assert_eq!(
            value(&cmd.permission_decision)["updatedInput"]["command"],
            "ls -la"
        );
    }

    #[tokio::test]
    async fn native_358_permission_request_withdrawal_is_atomic_and_rejects_late_replay() {
        let (plane, mut lines) = plane_with_channel();
        let (orphan_tx, mut orphan_rx) = mpsc::unbounded_channel();
        plane.set_orphan_sender(orphan_tx).await;
        let request = source(json!({"subtype":"can_use_tool","tool_use_id":"a"}));
        let (id, reply) = plane.send_request(request, Some("a".into())).await;
        assert_eq!(
            outbound_line(lines.try_recv().unwrap()),
            format!("{{\"type\":\"control_request\",\"request_id\":\"{id}\",\"request\":{{\"subtype\":\"can_use_tool\",\"tool_use_id\":\"a\"}}}}\n")
        );
        assert!(plane.withdraw_permission(&id).await);
        assert!(!plane.withdraw_permission(&id).await);
        assert!(reply.await.is_err());
        assert_eq!(
            outbound_line(lines.try_recv().unwrap()),
            format!("{{\"type\":\"control_cancel_request\",\"request_id\":\"{id}\"}}\n")
        );
        plane
            .resolve_response(&success_response(
                &id,
                json!({
                    "toolUseID":"a","behavior":"allow","updatedInput":{}
                }),
            ))
            .await;
        assert!(orphan_rx.try_recv().is_err());

        let request = source(json!({"subtype":"can_use_tool","tool_use_id":"b"}));
        let (id, reply) = plane.send_request(request, Some("b".into())).await;
        let _ = lines.try_recv().unwrap();
        plane
            .resolve_response(&success_response(
                &id,
                json!({
                    "toolUseID":"b","behavior":"deny","message":"declined"
                }),
            ))
            .await;
        assert!(!plane.withdraw_permission(&id).await);
        assert_eq!(
            reply.await.unwrap().unwrap().string_at("/behavior"),
            Some("deny")
        );
        assert!(lines.try_recv().is_err());
    }

    #[tokio::test]
    async fn duplicate_resolved_orphan_is_not_forwarded() {
        let (plane, mut rx) = plane_with_channel();
        let (orphan_tx, mut orphan_rx) = mpsc::unbounded_channel::<OrphanedPermission>();
        plane.set_orphan_sender(orphan_tx).await;

        // Drive a NORMAL allow round-trip so the toolUseID is tracked as resolved.
        let gate = StdioControlPermissionGate::new(plane.clone());
        let input = source(json!({"command": "ls"}));
        let check = tokio::spawn(async move { gate.check("Bash", &input).await });
        let line = outbound_line(rx.recv().await.unwrap());
        let frame: Value = serde_json::from_str(&line).unwrap();
        let req_id = frame["request_id"].as_str().unwrap().to_string();
        let tuid = frame["request"]["tool_use_id"]
            .as_str()
            .unwrap()
            .to_string();
        plane
            .resolve_response(&success_response(
                &req_id,
                json!({"behavior": "allow", "updatedInput": {}}),
            ))
            .await;
        assert_eq!(check.await.unwrap(), PermissionDecision::Allow);

        // A LATE duplicate `control_response` for the same (now-resolved) toolUseID
        // with no pending request must be deduped (§1.5), NOT forwarded as an
        // orphan (which would double-execute the tool).
        plane
            .resolve_response(&success_response(
                "late-duplicate",
                json!({"behavior": "allow", "updatedInput": {}, "toolUseID": tuid}),
            ))
            .await;
        assert!(
            orphan_rx.try_recv().is_err(),
            "a resolved-duplicate must not be forwarded for recovery"
        );
    }

    #[tokio::test]
    async fn gate_allow_maps_to_allow() {
        let (plane, mut rx) = plane_with_channel();
        let gate = StdioControlPermissionGate::new(plane.clone());
        let input = source(json!({"command": "ls"}));
        let check = tokio::spawn(async move { gate.check("Bash", &input).await });

        let line = outbound_line(rx.recv().await.unwrap());
        let frame: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(frame["request"]["subtype"], "can_use_tool");
        assert_eq!(frame["request"]["tool_name"], "Bash");
        assert!(frame["request"]["tool_use_id"].is_string());
        let req_id = frame["request_id"].as_str().unwrap().to_string();

        plane
            .resolve_response(&success_response(
                &req_id,
                json!({"behavior": "allow", "updatedInput": {}}),
            ))
            .await;
        assert_eq!(check.await.unwrap(), PermissionDecision::Allow);
    }

    #[tokio::test]
    async fn gate_deny_maps_to_deny_with_message() {
        let (plane, mut rx) = plane_with_channel();
        let gate = StdioControlPermissionGate::new(plane.clone());
        let input = source(json!({}));
        let check = tokio::spawn(async move { gate.check("Write", &input).await });

        let line = outbound_line(rx.recv().await.unwrap());
        let req_id = serde_json::from_str::<Value>(&line).unwrap()["request_id"]
            .as_str()
            .unwrap()
            .to_string();
        plane
            .resolve_response(&success_response(
                &req_id,
                json!({"behavior": "deny", "message": "not allowed"}),
            ))
            .await;
        assert_eq!(
            check.await.unwrap(),
            PermissionDecision::Deny {
                reason: "not allowed".into()
            }
        );
    }

    // PERM-GATE-WIRE-01: h1e / display_name port.
    #[test]
    fn display_name_ports_h1e_byte_exact() {
        // Simple tool name: title-case the single word.
        assert_eq!(permission_display_name("Bash"), "Bash");
        assert_eq!(permission_display_name("bash"), "Bash");
        // snake_case tool: `_`→space, title-case each word.
        assert_eq!(permission_display_name("web_fetch"), "Web Fetch");
        // MCP-namespaced tool: strip the `mcp__server__` prefix, keep the bare
        // tool name, then space+title-case.
        assert_eq!(
            permission_display_name("mcp__github__create_issue"),
            "Create Issue"
        );
        // Digits are word chars but unchanged by upper-casing.
        assert_eq!(permission_display_name("get_2fa_code"), "Get 2fa Code");
        // Trailing `__` ⇒ empty last segment ⇒ JS `pop() || e` falls back to the
        // full name.
        assert_eq!(permission_display_name("Foo__"), "Foo  ");
    }

    #[tokio::test]
    async fn can_use_tool_request_carries_display_name() {
        // The outbound can_use_tool control_request must include `display_name`
        // (claude-code sends it unconditionally).
        let (plane, mut rx) = plane_with_channel();
        let gate = StdioControlPermissionGate::new(plane.clone());
        let input = source(json!({}));
        let _check =
            tokio::spawn(async move { gate.check("mcp__github__create_issue", &input).await });

        let line = outbound_line(rx.recv().await.unwrap());
        let frame: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(frame["request"]["subtype"], "can_use_tool");
        assert_eq!(frame["request"]["tool_name"], "mcp__github__create_issue");
        assert_eq!(frame["request"]["display_name"], "Create Issue");
    }

    #[tokio::test]
    async fn gate_deny_interrupt_cancels_active_turn() {
        let (plane, mut rx) = plane_with_channel();
        let token = CancellationToken::new();
        plane.set_active_turn(token.clone()).await;
        let gate = StdioControlPermissionGate::new(plane.clone());
        let input = source(json!({}));
        let check = tokio::spawn(async move { gate.check("Bash", &input).await });

        let line = outbound_line(rx.recv().await.unwrap());
        let req_id = serde_json::from_str::<Value>(&line).unwrap()["request_id"]
            .as_str()
            .unwrap()
            .to_string();
        plane
            .resolve_response(&success_response(
                &req_id,
                json!({"behavior": "deny", "message": "stop", "interrupt": true}),
            ))
            .await;
        assert_eq!(
            check.await.unwrap(),
            PermissionDecision::Deny {
                reason: "stop".into()
            }
        );
        assert!(token.is_cancelled(), "deny+interrupt must cancel the turn");
    }

    #[tokio::test]
    async fn idle_cancel_does_not_poison_the_next_turn() {
        let (plane, _rx) = plane_with_channel();

        assert!(!plane.cancel_active_turn().await);
        assert!(!plane.is_busy().await);

        let next = CancellationToken::new();
        plane.set_active_turn(next.clone()).await;
        assert!(plane.is_busy().await);
        assert!(!next.is_cancelled());

        plane.clear_active_turn().await;
        assert!(!plane.is_busy().await);
        assert!(!next.is_cancelled());
    }

    #[tokio::test]
    async fn gate_error_response_maps_to_deny() {
        let (plane, mut rx) = plane_with_channel();
        let gate = StdioControlPermissionGate::new(plane.clone());
        let input = source(json!({}));
        let check = tokio::spawn(async move { gate.check("Bash", &input).await });

        let line = outbound_line(rx.recv().await.unwrap());
        let req_id = serde_json::from_str::<Value>(&line).unwrap()["request_id"]
            .as_str()
            .unwrap()
            .to_string();
        let resp = json!({
            "type": "control_response",
            "response": {"subtype": "error", "request_id": req_id, "error": "host failure"}
        });
        plane.resolve_response(&source(resp.clone())).await;
        assert_eq!(
            check.await.unwrap(),
            PermissionDecision::Deny {
                reason: "Tool permission request failed: host failure".into()
            }
        );
    }

    #[tokio::test]
    async fn gate_check_with_worker_sets_agent_id() {
        let (plane, mut rx) = plane_with_channel();
        let gate = StdioControlPermissionGate::new(plane.clone());
        let input = source(json!({}));
        let worker = PromptWorker {
            name: "researcher".to_string(),
            team: None,
            is_async: false,
        };
        let check =
            tokio::spawn(async move { gate.check_with_worker("Bash", &input, Some(worker)).await });

        let line = outbound_line(rx.recv().await.unwrap());
        let frame: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(frame["request"]["agent_id"], "researcher");
        let req_id = frame["request_id"].as_str().unwrap().to_string();
        plane
            .resolve_response(&success_response(
                &req_id,
                json!({"behavior": "allow", "updatedInput": {}}),
            ))
            .await;
        assert_eq!(check.await.unwrap(), PermissionDecision::Allow);
    }

    #[tokio::test]
    async fn context_uses_real_tool_use_id_and_returns_updated_input() {
        // #10: the request carries the dispatcher-supplied tool_use_id (not a
        // minted uuid). #2a: a non-empty updatedInput flows back as the rewrite.
        let (plane, mut rx) = plane_with_channel();
        let gate = StdioControlPermissionGate::new(plane.clone());
        let input = source(json!({"command": "ls", "description":"List fixture files"}));
        let ctx = PermissionCheckContext {
            tool_use_id: Some("toolu_real_42".to_string()),
            decision_reason: Some(Utf16JsonProjection::from("needs review")),
            ..PermissionCheckContext::default()
        };
        let check =
            tokio::spawn(async move { gate.check_with_context("Bash", &input, &ctx).await });

        let line = outbound_line(rx.recv().await.unwrap());
        let frame: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(
            frame["request"]["tool_use_id"], "toolu_real_42",
            "real id used"
        );
        assert_eq!(frame["request"]["decision_reason"], "needs review");
        assert_eq!(frame["request"]["description"], "List fixture files");
        assert_eq!(
            frame["request"]
                .as_object()
                .unwrap()
                .keys()
                .map(String::as_str)
                .collect::<Vec<_>>(),
            [
                "subtype",
                "tool_name",
                "display_name",
                "input",
                "description",
                "decision_reason",
                "tool_use_id"
            ]
        );
        let req_id = frame["request_id"].as_str().unwrap().to_string();

        plane
            .resolve_response(&success_response(
                &req_id,
                json!({"behavior": "allow", "updatedInput": {"command": "ls -la"}}),
            ))
            .await;
        match check.await.unwrap() {
            PermissionOutcome::Allow { updated_input, .. } => {
                assert_eq!(updated_input, Some(source(json!({"command": "ls -la"}))));
            }
            other => panic!("expected Allow with updated_input, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn context_emits_structured_optional_permission_metadata() {
        let (plane, mut rx) = plane_with_channel();
        let gate = StdioControlPermissionGate::new(plane.clone());
        let input = source(json!({}));
        let ctx = PermissionCheckContext {
            tool_use_id: Some("toolu_9".to_string()),
            permission_suggestions: Some(source(json!([
                {"type": "addRules", "rules": [{"toolName": "Bash", "ruleContent": "ls *"}], "behavior": "allow", "destination": "session"}
            ]))),
            blocked_path: Some("/etc/secret".to_string()),
            classifier_approvable: Some(false),
            requires_user_interaction: true,
            suppress_always_allow_rule: true,
            matched_ask_rule: Some(MatchedAskRule {
                source: "projectSettings".into(),
                tool_name: "Bash".into(),
                rule_content: Some("ls *".into()),
            }),
            ..PermissionCheckContext::default()
        };
        let check =
            tokio::spawn(async move { gate.check_with_context("Bash", &input, &ctx).await });

        let line = outbound_line(rx.recv().await.unwrap());
        let frame: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(
            frame["request"]["permission_suggestions"][0]["type"],
            "addRules"
        );
        assert_eq!(frame["request"]["blocked_path"], "/etc/secret");
        assert_eq!(frame["request"]["classifier_approvable"], false);
        assert_eq!(frame["request"]["requires_user_interaction"], true);
        assert_eq!(frame["request"]["suppress_always_allow_rule"], true);
        assert_eq!(
            frame["request"]["matched_ask_rule"],
            json!({
                "source": "projectSettings",
                "tool_name": "Bash",
                "rule_content": "ls *",
            })
        );
        let req_id = frame["request_id"].as_str().unwrap().to_string();
        plane
            .resolve_response(&success_response(
                &req_id,
                json!({"behavior": "allow", "updatedInput": {}}),
            ))
            .await;
        assert!(matches!(
            check.await.unwrap(),
            PermissionOutcome::Allow { .. }
        ));
    }

    #[tokio::test]
    async fn invalid_plan_approval_cannot_be_downgraded_to_a_one_shot_allow() {
        for name in ["EnterPlanMode", "ExitPlanMode"] {
            for reply in [
                json!({"behavior":"allow_auto"}),
                json!({"behavior":"allow","updatedInput":{},"permissionMode":"auto"}),
                json!({"behavior":"allow","updatedInput":{},"mode":"acceptEdits"}),
                json!({"behavior":"allow","updatedInput":{},"decisionClassification":"user_permanent"}),
                json!({"behavior":"allow","updatedInput":{},"decisionClassification":"unknown"}),
                json!({"behavior":"allow","updatedInput":{},"decisionClassification":null}),
                json!({"behavior":"allow","updatedInput":{},"updatedPermissions":{"type":"setMode","mode":"auto"}}),
                json!({"behavior":"allow","updatedInput":{},"updatedPermissions":[{
                    "type":"addRules","destination":"localSettings","behavior":"allow",
                    "rules":[{"toolName":"Read"}]
                }]}),
            ] {
                let (plane, mut rx) = plane_with_channel();
                let gate = StdioControlPermissionGate::new(plane.clone());
                let check = tokio::spawn(async move {
                    let ctx = PermissionCheckContext {
                        auto_mode_prompt: Some(
                            lingxi_core::host::permission_gate::AutoModePrompt::WorkflowBash,
                        ),
                        permission_suggestions: Some(source(
                            json!([{"type":"setMode","mode":"auto"}]),
                        )),
                        ..Default::default()
                    };
                    if name == "ExitPlanMode" {
                        gate.check_exit_plan_mode("Draft", &ctx).await
                    } else {
                        gate.check_with_context(name, &source(json!({})), &ctx)
                            .await
                    }
                });
                let frame: Value =
                    serde_json::from_str(&outbound_line(rx.recv().await.unwrap())).unwrap();
                assert_eq!(frame["request"]["tool_name"], name);
                assert_eq!(frame["request"]["suppress_always_allow_rule"], true);
                assert!(frame["request"].get("auto_mode_prompt").is_none());
                assert!(frame["request"].get("permission_suggestions").is_none());
                let request_id = frame["request_id"].as_str().unwrap();
                plane
                    .resolve_response(&success_response(request_id, reply))
                    .await;
                assert!(matches!(
                    check.await.unwrap(),
                    PermissionOutcome::Deny { .. }
                ));
                assert!(plane.pending_permission_requests().await.is_empty());
            }
        }
    }

    #[tokio::test]
    async fn eligible_auto_response_is_forwarded_without_permission_updates() {
        let (plane, mut rx) = plane_with_channel();
        let gate = StdioControlPermissionGate::new(plane.clone());
        let input = source(json!({"command": "echo hi"}));
        let ctx = PermissionCheckContext {
            auto_mode_prompt: Some(
                lingxi_core::host::permission_gate::AutoModePrompt::WorkflowBash,
            ),
            ..PermissionCheckContext::default()
        };
        let check =
            tokio::spawn(async move { gate.check_with_context("Bash", &input, &ctx).await });
        let line = outbound_line(rx.recv().await.unwrap());
        let frame: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(frame["request"]["auto_mode_prompt"], "workflow_bash");
        let request_id = frame["request_id"].as_str().unwrap().to_string();
        plane
            .resolve_response(&success_response(
                &request_id,
                json!({"behavior": "allow_auto", "updatedInput": {}}),
            ))
            .await;
        assert!(matches!(
            check.await.unwrap(),
            PermissionOutcome::AllowAuto {
                updated_input: None
            }
        ));
    }

    #[tokio::test]
    async fn context_omits_optional_permission_metadata_when_absent() {
        let (plane, mut rx) = plane_with_channel();
        let gate = StdioControlPermissionGate::new(plane.clone());
        let input = source(json!({}));
        let check = tokio::spawn(async move { gate.check("Bash", &input).await });

        let line = outbound_line(rx.recv().await.unwrap());
        let frame: Value = serde_json::from_str(&line).unwrap();
        assert!(
            frame["request"].get("permission_suggestions").is_none(),
            "absent suggestions ⇒ key omitted"
        );
        assert!(
            frame["request"].get("blocked_path").is_none(),
            "absent blocked_path ⇒ key omitted"
        );
        assert!(
            frame["request"].get("decision_reason").is_none(),
            "no decision reason ⇒ key omitted"
        );
        for key in [
            "classifier_approvable",
            "requires_user_interaction",
            "matched_ask_rule",
        ] {
            assert!(
                frame["request"].get(key).is_none(),
                "absent {key} ⇒ key omitted"
            );
        }
        let req_id = frame["request_id"].as_str().unwrap().to_string();
        plane
            .resolve_response(&success_response(
                &req_id,
                json!({"behavior": "allow", "updatedInput": {}}),
            ))
            .await;
        assert_eq!(check.await.unwrap(), PermissionDecision::Allow);
    }

    #[tokio::test]
    async fn allow_without_updated_input_is_denied() {
        // #7: the strict schema requires an `updatedInput` key on an allow; a
        // bare allow is malformed → deny.
        let (plane, mut rx) = plane_with_channel();
        let gate = StdioControlPermissionGate::new(plane.clone());
        let input = source(json!({}));
        let check = tokio::spawn(async move { gate.check("Bash", &input).await });
        let line = outbound_line(rx.recv().await.unwrap());
        let req_id = serde_json::from_str::<Value>(&line).unwrap()["request_id"]
            .as_str()
            .unwrap()
            .to_string();
        plane
            .resolve_response(&success_response(&req_id, json!({"behavior": "allow"})))
            .await;
        match check.await.unwrap() {
            PermissionDecision::Deny { reason } => {
                assert!(
                    reason
                        .string_at("")
                        .unwrap()
                        .contains("malformed allow result"),
                    "got {reason:?}"
                );
            }
            other => panic!("expected Deny for malformed allow, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn deny_without_message_and_unknown_behavior_use_failed_family() {
        // #8/#16: the oracle's deny schema requires `message`, and any non-
        // allow/deny behavior is a schema-invalid result → both funnel through
        // the "Tool permission request failed: …" family (NOT "Permission denied"
        // / "returned an unknown behavior").
        for (payload, needle) in [
            (
                json!({"behavior": "deny"}),
                "Tool permission request failed: malformed deny result",
            ),
            (
                json!({"behavior": "banana"}),
                "Tool permission request failed: invalid permission result",
            ),
            (
                json!({"nonsense": true}),
                "Tool permission request failed: invalid permission result",
            ),
        ] {
            let (plane, mut rx) = plane_with_channel();
            let gate = StdioControlPermissionGate::new(plane.clone());
            let input = source(json!({}));
            let check = tokio::spawn(async move { gate.check("Bash", &input).await });
            let line = outbound_line(rx.recv().await.unwrap());
            let req_id = serde_json::from_str::<Value>(&line).unwrap()["request_id"]
                .as_str()
                .unwrap()
                .to_string();
            plane
                .resolve_response(&success_response(&req_id, payload))
                .await;
            match check.await.unwrap() {
                PermissionDecision::Deny { reason } => {
                    assert!(
                        reason
                            .string_at("")
                            .unwrap()
                            .starts_with("Tool permission request failed: "),
                        "got {reason:?}"
                    );
                    assert!(
                        reason.string_at("").unwrap().contains(needle),
                        "got {reason:?}"
                    );
                }
                other => panic!("expected Deny, got {other:?}"),
            }
        }
    }

    // ── §2b: updatedPermissions parse + persist ──────────────────────────────

    #[test]
    fn parse_persistent_add_rules_models_each_rule() {
        // The host's addRules wire entry → one PermissionUpdate per rule, carrying
        // the parsed behavior + destination and the destination-derived source.
        let raw = source(json!({
            "type": "addRules",
            "rules": [
                { "toolName": "Bash", "ruleContent": "npm install" },
                { "toolName": "Read" }, // tool-wide (no ruleContent)
            ],
            "behavior": "allow",
            "destination": "localSettings",
        }));
        let PersistentPermissionUpdate::AddRules(updates) =
            parse_persistent_permission_update(&raw).unwrap()
        else {
            panic!("expected addRules");
        };
        assert_eq!(updates.len(), 2);
        assert_eq!(updates[0].rule.value.tool_name, "Bash");
        assert_eq!(
            updates[0]
                .rule
                .value
                .rule_content
                .as_ref()
                .and_then(|content| content.string_at("")),
            Some("npm install")
        );
        assert_eq!(updates[0].rule.behavior, PermissionBehavior::Allow);
        assert_eq!(
            updates[0].destination,
            PermissionUpdateDestination::LocalSettings
        );
        assert_eq!(
            updates[0].rule.source,
            PermissionRuleSource::Settings(lingxi_core::types::SettingsScope::Local)
        );
        // Tool-wide rule keeps ruleContent None.
        assert_eq!(updates[1].rule.value.tool_name, "Read");
        assert!(updates[1].rule.value.rule_content.is_none());
    }

    #[test]
    fn parse_persistent_rules_preserves_current_agent_tool_name() {
        let raw = source(json!({
            "type": "addRules",
            "rules": [{ "toolName": "Agent", "ruleContent": "general-purpose" }],
            "behavior": "deny",
            "destination": "userSettings",
        }));
        let PersistentPermissionUpdate::AddRules(updates) =
            parse_persistent_permission_update(&raw).unwrap()
        else {
            panic!("expected addRules");
        };
        assert_eq!(updates.len(), 1);
        assert_eq!(updates[0].rule.value.tool_name, "Agent");
        assert_eq!(updates[0].rule.behavior, PermissionBehavior::Deny);
        assert_eq!(
            updates[0].rule.source,
            PermissionRuleSource::Settings(lingxi_core::types::SettingsScope::User)
        );
    }

    #[test]
    fn parse_persistent_update_models_all_variants_and_rejects_malformed_atomically() {
        assert!(matches!(
            parse_test_update(json!({
            "type": "replaceRules", "rules": [{ "toolName": "Bash" }],
            "behavior": "allow", "destination": "localSettings"
            })),
            Some(PersistentPermissionUpdate::ReplaceRules { .. })
        ));
        assert!(matches!(
            parse_test_update(json!({
            "type": "setMode", "mode": "auto", "destination": "localSettings"
            })),
            Some(PersistentPermissionUpdate::SetMode { .. })
        ));
        assert!(matches!(
            parse_test_update(json!({
                "type": "addDirectories", "directories": ["/extra"],
                "destination": "projectSettings"
            })),
            Some(PersistentPermissionUpdate::Directories { add: true, .. })
        ));

        // Unknown behavior / destination / missing rules are ignored, and one
        // malformed rule invalidates the complete union member.
        assert!(parse_test_update(json!({
            "type": "addRules", "rules": [{ "toolName": "Bash" }],
            "behavior": "bogus", "destination": "localSettings"
        }))
        .is_none());
        assert!(parse_test_update(json!({
            "type": "addRules", "rules": [{ "toolName": "Bash" }],
            "behavior": "allow", "destination": "bogus"
        }))
        .is_none());
        assert!(parse_test_update(json!({
            "type": "addRules", "behavior": "allow", "destination": "localSettings"
        }))
        .is_none());
        assert!(parse_test_update(json!({
            "type": "addRules",
            "rules": [{ "toolName": "Read" }, { "toolName": "Bash", "ruleContent": 1 }],
            "behavior": "allow", "destination": "localSettings"
        }))
        .is_none());
        assert!(parse_test_update(json!({
            "type": "addDirectories",
            "directories": ["/extra", "bad\u{0000}path"],
            "destination": "localSettings"
        }))
        .is_none());
        assert_eq!(
            directory_update_null_byte_reason("addDirectories", "bad\0path"),
            "addDirectories carries a directory containing a null byte: bad\0path"
        );
        assert!(parse_test_update(json!("nonsense")).is_none());
    }

    #[tokio::test]
    async fn allow_carries_updated_permissions_through_outcome() {
        // §2b: an allow with `updatedPermissions` surfaces the raw wire array on the
        // outcome; a missing array is simply empty (not a deny).
        let (plane, mut rx) = plane_with_channel();
        let gate = StdioControlPermissionGate::new(plane.clone());
        let input = source(json!({}));
        let check = tokio::spawn(async move {
            gate.check_with_context("Bash", &input, &PermissionCheckContext::default())
                .await
        });
        let line = outbound_line(rx.recv().await.unwrap());
        let req_id = serde_json::from_str::<Value>(&line).unwrap()["request_id"]
            .as_str()
            .unwrap()
            .to_string();
        plane
            .resolve_response(&success_response(
                &req_id,
                json!({
                    "behavior": "allow",
                    "updatedInput": {},
                    "updatedPermissions": [{
                        "type": "addRules",
                        "rules": [{ "toolName": "Bash" }],
                        "behavior": "allow",
                        "destination": "localSettings"
                    }],
                }),
            ))
            .await;
        match check.await.unwrap() {
            PermissionOutcome::Allow {
                permission_updates, ..
            } => {
                assert_eq!(permission_updates.len(), 1);
                assert_eq!(permission_updates[0].string_at("/type"), Some("addRules"));
            }
            other => panic!("expected Allow with permission_updates, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn allow_carries_host_decision_classification() {
        let (plane, mut rx) = plane_with_channel();
        let gate = StdioControlPermissionGate::new(plane.clone());
        let input = source(json!({}));
        let check = tokio::spawn(async move {
            gate.check_with_context("Bash", &input, &PermissionCheckContext::default())
                .await
        });
        let line = outbound_line(rx.recv().await.unwrap());
        let request_id = serde_json::from_str::<Value>(&line).unwrap()["request_id"]
            .as_str()
            .unwrap()
            .to_string();
        plane
            .resolve_response(&success_response(
                &request_id,
                json!({
                    "behavior": "allow",
                    "updatedInput": {},
                    "decisionClassification": "user_permanent"
                }),
            ))
            .await;

        assert!(matches!(
            check.await.unwrap(),
            PermissionOutcome::Allow {
                decision_classification: Some(
                    lingxi_core::host::permission_gate::ToolDecisionClassification::UserPermanent
                ),
                ..
            }
        ));
    }

    #[tokio::test]
    async fn malformed_updated_permissions_is_not_a_deny() {
        // The oracle ignores a malformed `updatedPermissions` (`.catch(undefined)`)
        // — it must NOT turn the allow into a deny. A non-array value → empty.
        let (plane, mut rx) = plane_with_channel();
        let gate = StdioControlPermissionGate::new(plane.clone());
        let input = source(json!({}));
        let check = tokio::spawn(async move { gate.check("Bash", &input).await });
        let line = outbound_line(rx.recv().await.unwrap());
        let req_id = serde_json::from_str::<Value>(&line).unwrap()["request_id"]
            .as_str()
            .unwrap()
            .to_string();
        plane
            .resolve_response(&success_response(
                &req_id,
                json!({"behavior": "allow", "updatedInput": {}, "updatedPermissions": "garbage"}),
            ))
            .await;
        assert_eq!(check.await.unwrap(), PermissionDecision::Allow);
    }

    #[tokio::test]
    async fn allow_with_persist_writes_rule_to_settings() {
        // End-to-end: a gate WITH persist paths writes the host's addRules rule to
        // the resolved settings file (claude-code `persistPermissionUpdates`).
        let tmp = std::env::temp_dir().join(format!("lx-p5-2b-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(tmp.join("proj")).unwrap();
        let paths = PermissionPaths {
            lingxi_home: tmp.join("home").join(branding::DOT_DIR),
            cwd: tmp.join("proj"),
        };
        let (plane, mut rx) = plane_with_channel();
        let gate = StdioControlPermissionGate::new(plane.clone()).with_persist(paths);
        let input = source(json!({}));
        let check = tokio::spawn(async move {
            gate.check_with_context("Bash", &input, &PermissionCheckContext::default())
                .await
        });
        let line = outbound_line(rx.recv().await.unwrap());
        let req_id = serde_json::from_str::<Value>(&line).unwrap()["request_id"]
            .as_str()
            .unwrap()
            .to_string();
        plane
            .resolve_response(&success_response(
                &req_id,
                json!({
                    "behavior": "allow",
                    "updatedInput": {},
                    "updatedPermissions": [{
                        "type": "addRules",
                        "rules": [{ "toolName": "Bash", "ruleContent": "npm install" }],
                        "behavior": "allow",
                        "destination": "localSettings"
                    }],
                }),
            ))
            .await;
        let outcome = check.await.unwrap();
        assert!(matches!(outcome, PermissionOutcome::Allow { .. }));
        // The rule landed in <cwd>/<DOT_DIR>/settings.local.json.
        let path = tmp
            .join("proj")
            .join(branding::DOT_DIR)
            .join("settings.local.json");
        let written = std::fs::read_to_string(&path).expect("settings.local.json written");
        let v: Value = serde_json::from_str(&written).unwrap();
        assert_eq!(v["permissions"]["allow"], json!(["Bash(npm install)"]));
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[tokio::test]
    async fn nul_add_directories_update_is_not_persisted_atomically() {
        let tmp =
            std::env::temp_dir().join(format!("lx-p5-nul-directory-update-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(tmp.join("proj")).unwrap();
        let paths = PermissionPaths {
            lingxi_home: tmp.join("home").join(branding::DOT_DIR),
            cwd: tmp.join("proj"),
        };
        let (plane, _rx) = plane_with_channel();
        let gate = StdioControlPermissionGate::new(plane).with_persist(paths);
        gate.persist_permission_updates_to_disk(&[source(json!({
            "type": "addDirectories",
            "directories": ["/extra", "bad\u{0000}path"],
            "destination": "localSettings"
        }))])
        .await;

        assert!(
            !tmp.join("proj")
                .join(branding::DOT_DIR)
                .join("settings.local.json")
                .exists(),
            "a mixed valid/NUL directory update must not create a settings write"
        );
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[tokio::test]
    async fn persist_updated_permissions_handles_every_file_backed_variant() {
        let tmp =
            std::env::temp_dir().join(format!("lx-p5-permission-union-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(tmp.join("proj")).unwrap();
        let paths = PermissionPaths {
            lingxi_home: tmp.join("home").join(branding::DOT_DIR),
            cwd: tmp.join("proj"),
        };
        let (plane, _rx) = plane_with_channel();
        let gate = StdioControlPermissionGate::new(plane).with_persist(paths);
        gate.persist_permission_updates_to_disk(&[
            source(json!({
                "type": "replaceRules",
                "rules": [{"toolName": "Read"}, {"toolName": "Edit", "ruleContent": "src/**"}],
                "behavior": "allow",
                "destination": "localSettings"
            })),
            source(json!({
                "type": "removeRules",
                "rules": [{"toolName": "Read"}],
                "behavior": "allow",
                "destination": "localSettings"
            })),
            source(json!({
                "type": "addRules",
                "rules": [{"toolName": "Bash", "ruleContent": "cargo test"}],
                "behavior": "deny",
                "destination": "localSettings"
            })),
            source(json!({
                "type": "setMode",
                "mode": "auto",
                "destination": "localSettings"
            })),
            source(json!({
                "type": "addDirectories",
                "directories": ["/extra", "/removed"],
                "destination": "localSettings"
            })),
            source(json!({
                "type": "removeDirectories",
                "directories": ["/removed"],
                "destination": "localSettings"
            })),
        ])
        .await;

        let path = tmp
            .join("proj")
            .join(branding::DOT_DIR)
            .join("settings.local.json");
        let value: Value = serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
        assert_eq!(value["permissions"]["allow"], json!(["Edit(src/**)"]));
        assert_eq!(value["permissions"]["deny"], json!(["Bash(cargo test)"]));
        assert_eq!(value["permissions"]["defaultMode"], "auto");
        assert_eq!(
            value["permissions"]["additionalDirectories"],
            json!(["/extra"])
        );
        let _ = std::fs::remove_dir_all(&tmp);
    }
}

#[cfg(test)]
mod close_scope_tests {
    use super::*;
    use serde_json::json;

    fn source(value: serde_json::Value) -> Utf16JsonProjection {
        Utf16JsonProjection::from_serde_value(&value).expect("test JSON value is valid")
    }
    #[tokio::test]
    async fn broker_retains_unpaired_utf16_in_requests_and_responses() {
        let (out, mut frames) = tokio::sync::mpsc::unbounded_channel();
        let plane = StdioControlPlane::new(Arc::new(out));
        let request =
            Utf16JsonProjection::parse(r#"{"subtype":"can_use_tool","input":{"\ud800":"\udfff"}}"#)
                .unwrap();
        let (request_id, response) = plane.send_request(request, None).await;
        let Some(OutboundMsg::Line(line)) = frames.recv().await else {
            panic!("expected control request");
        };
        assert!(line.contains(r#""input":{"\ud800":"\udfff"}"#));
        let incoming = Utf16JsonProjection::parse(&format!(
            r#"{{"type":"control_response","response":{{"subtype":"success","request_id":"{request_id}","response":{{"behavior":"allow","updatedInput":{{"\ud800":"\udfff"}}}}}}}}"#
        ))
        .unwrap();
        plane.resolve_response(&incoming).await;
        let payload = response.await.unwrap().unwrap();
        assert_eq!(
            payload.to_json_string().unwrap(),
            r#"{"behavior":"allow","updatedInput":{"\ud800":"\udfff"}}"#
        );
    }

    #[tokio::test]
    async fn orphan_permission_retains_the_exact_updated_input_projection() {
        let (out, _) = tokio::sync::mpsc::unbounded_channel();
        let plane = StdioControlPlane::new(Arc::new(out));
        let (orphans, mut commands) = tokio::sync::mpsc::unbounded_channel();
        plane.set_orphan_sender(orphans).await;
        let incoming = Utf16JsonProjection::parse(
            r#"{"type":"control_response","response":{"subtype":"success","request_id":"orphan","response":{"toolUseID":"toolu_late","behavior":"allow","updatedInput":{"value":"\ud800"}}}}"#,
        )
        .unwrap();
        plane.resolve_response(&incoming).await;
        let orphan = commands.recv().await.unwrap();
        assert_eq!(orphan.tool_use_id.as_str(), "toolu_late");
        assert!(orphan
            .permission_decision
            .to_json_string()
            .unwrap()
            .contains(r#""updatedInput":{"value":"\ud800"}"#));
    }

    #[tokio::test]
    async fn closure_rejects_existing_and_future_permission_waiters() {
        let (out, mut frames) = tokio::sync::mpsc::unbounded_channel();
        let plane = StdioControlPlane::new(Arc::new(out));
        let (_, first) = plane
            .send_request(source(json!({"subtype":"can_use_tool"})), None)
            .await;
        assert!(frames.recv().await.is_some());
        plane.close_input("closed fixture").await;
        assert!(first.await.unwrap().is_err());
        let (_, later) = plane
            .send_request(source(json!({"subtype":"can_use_tool"})), None)
            .await;
        assert!(later.await.unwrap().is_err());
        assert!(
            frames.try_recv().is_err(),
            "no prompt may be queued after closure"
        );
    }
    #[tokio::test]
    async fn shutdown_cancels_an_owner_without_releasing_its_cwd_lease() {
        let (out, _) = tokio::sync::mpsc::unbounded_channel();
        let plane = StdioControlPlane::new(Arc::new(out));
        let lease = plane.lock_operation().await;
        let token = CancellationToken::new();
        plane.set_active_turn(token.clone()).await;
        plane.shutdown("fixture").await;
        assert!(token.is_cancelled());
        assert!(plane.is_busy().await);
        assert!(plane.try_lock_operation().is_none());
        plane.clear_active_turn().await;
        drop(lease);
        assert!(!plane.is_busy().await);
        assert!(plane.try_lock_operation().is_some());
    }
}
