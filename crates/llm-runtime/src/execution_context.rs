//! Host authority and recovery state for one logical model call.
//!
//! Kept outside model input so serialized requests cannot manufacture admission
//! authority or carry account identity across sessions. This context is never
//! forwarded to a provider; selected account scopes are passed as SDK options.

use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::Arc;

/// Classifier-owned positions in the FULL logical input, before any SDK
/// message continuation delta. Never deserialize this from model input.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClassifierCacheLayout {
    pub logical_id: String,
    pub stage: &'static str,
    pub history: Option<lingxi_llm_client::protocol::CachePosition>,
    pub action: Option<lingxi_llm_client::protocol::CachePosition>,
}

/// Native's optional operation-scoped `apiAttemptsLeft` counter.
///
/// Clones share one count so compaction prefix retries, summary fallback, and
/// the SDK dispatches they issue all spend from the same operation. `None` at
/// the request boundary means unlimited; a budget constructed with zero
/// rejects before the first physical dispatch.
#[derive(Clone)]
pub struct ApiAttemptsLeft {
    remaining: Arc<AtomicU32>,
    parent: Option<Arc<ApiAttemptsLeft>>,
}

impl ApiAttemptsLeft {
    /// Create a finite operation budget.
    #[must_use]
    pub fn new(count: u32) -> Self {
        Self {
            remaining: Arc::new(AtomicU32::new(count)),
            parent: None,
        }
    }

    /// Number of physical dispatches still available to the operation.
    #[must_use]
    pub fn remaining(&self) -> u32 {
        let remaining = self.remaining.load(Ordering::Acquire);
        self.parent
            .as_ref()
            .map_or(remaining, |parent| remaining.min(parent.remaining()))
    }

    /// Limit one sub-operation while spending from this same operation budget.
    /// A pre-dispatch rejection refunds both counters; a physical dispatch
    /// commits both, so a one-shot fallback cannot add a sixth attempt to five.
    #[must_use]
    pub fn capped(&self, count: u32) -> Self {
        Self {
            remaining: Arc::new(AtomicU32::new(count.min(self.remaining()))),
            parent: Some(Arc::new(self.clone())),
        }
    }

    fn operation_counter(&self) -> &Arc<AtomicU32> {
        self.parent
            .as_ref()
            .map_or(&self.remaining, |parent| parent.operation_counter())
    }

    /// Whether `other` belongs to the same logical operation budget.
    #[must_use]
    pub fn shares_scope_with(&self, other: &Self) -> bool {
        Arc::ptr_eq(self.operation_counter(), other.operation_counter())
    }

    pub(crate) fn reserve(&self) -> Option<ApiAttemptReservation> {
        self.remaining
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |remaining| {
                if remaining == 0 {
                    None
                } else {
                    Some(remaining - 1)
                }
            })
            .ok()?;
        let parent = if let Some(parent) = &self.parent {
            match parent.reserve() {
                Some(reservation) => Some(Box::new(reservation)),
                None => {
                    self.remaining.fetch_add(1, Ordering::AcqRel);
                    return None;
                }
            }
        } else {
            None
        };
        Some(ApiAttemptReservation {
            remaining: Arc::clone(&self.remaining),
            committed: false,
            parent,
        })
    }
}

impl std::fmt::Debug for ApiAttemptsLeft {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ApiAttemptsLeft")
            .field("remaining", &self.remaining())
            .finish()
    }
}

impl PartialEq for ApiAttemptsLeft {
    fn eq(&self, other: &Self) -> bool {
        self.shares_scope_with(other)
    }
}

impl Eq for ApiAttemptsLeft {}

pub(crate) struct ApiAttemptReservation {
    remaining: Arc<AtomicU32>,
    committed: bool,
    parent: Option<Box<ApiAttemptReservation>>,
}

impl ApiAttemptReservation {
    pub(crate) fn commit(mut self) {
        if let Some(parent) = self.parent.take() {
            parent.commit();
        }
        self.committed = true;
    }
}

impl Drop for ApiAttemptReservation {
    fn drop(&mut self) {
        if !self.committed {
            self.remaining.fetch_add(1, Ordering::AcqRel);
        }
    }
}

type AdmissionCheck = Arc<dyn Fn() -> bool + Send + Sync>;

struct AdmissionChecks {
    global: Vec<AdmissionCheck>,
    by_message: Vec<(lingxi_core::types::MessageId, AdmissionCheck)>,
}

/// Host-owned check evaluated immediately before a logical request reaches
/// the SDK transport. A rejection stops this drive; it does not claim atomicity
/// with network bytes once dispatch has been admitted.
#[derive(Clone)]
pub struct RequestDispatchAdmission {
    checks: Arc<AdmissionChecks>,
    selected_messages: Option<Arc<std::collections::HashSet<lingxi_core::types::MessageId>>>,
}

impl RequestDispatchAdmission {
    /// Capture host-owned admission state for one logical model request.
    #[must_use]
    pub fn new(check: impl Fn() -> bool + Send + Sync + 'static) -> Self {
        let check: AdmissionCheck = Arc::new(check);
        Self::with_global_and_message_sources(
            [check],
            std::iter::empty::<(lingxi_core::types::MessageId, AdmissionCheck)>(),
        )
    }

    /// Capture global checks and source-row checks for one logical request.
    #[must_use]
    pub fn with_global_and_message_sources(
        global: impl IntoIterator<Item = Arc<dyn Fn() -> bool + Send + Sync>>,
        by_message: impl IntoIterator<
            Item = (
                lingxi_core::types::MessageId,
                Arc<dyn Fn() -> bool + Send + Sync>,
            ),
        >,
    ) -> Self {
        Self {
            checks: Arc::new(AdmissionChecks {
                global: global.into_iter().collect(),
                by_message: by_message.into_iter().collect(),
            }),
            selected_messages: None,
        }
    }

    /// Bind checks to the source messages whose content they authorize.
    #[must_use]
    pub fn for_message_sources(
        checks: impl IntoIterator<
            Item = (
                lingxi_core::types::MessageId,
                Arc<dyn Fn() -> bool + Send + Sync>,
            ),
        >,
    ) -> Self {
        Self::with_global_and_message_sources(std::iter::empty::<AdmissionCheck>(), checks)
    }

    /// Add a request-wide host fence without turning source-row guards into
    /// global checks. Canonical normalization can still prune those rows.
    #[must_use]
    pub fn with_additional_global_check(
        &self,
        check: impl Fn() -> bool + Send + Sync + 'static,
    ) -> Self {
        let mut global = self.checks.global.clone();
        global.push(Arc::new(check));
        Self {
            checks: Arc::new(AdmissionChecks {
                global,
                by_message: self.checks.by_message.clone(),
            }),
            selected_messages: self.selected_messages.clone(),
        }
    }

    /// Retain row-scoped checks only while their source content contributes to
    /// the final semantic request. Global checks remain active independently.
    #[must_use]
    pub fn retaining_message_sources(
        &self,
        source_ids: &std::collections::HashSet<lingxi_core::types::MessageId>,
    ) -> Option<Self> {
        let selected_messages = self
            .checks
            .by_message
            .iter()
            .filter(|(id, _)| {
                source_ids.contains(id)
                    && self
                        .selected_messages
                        .as_ref()
                        .is_none_or(|selected| selected.contains(id))
            })
            .map(|(id, _)| *id)
            .collect::<std::collections::HashSet<_>>();
        if self.checks.global.is_empty() && selected_messages.is_empty() {
            return None;
        }
        Some(Self {
            checks: Arc::clone(&self.checks),
            selected_messages: Some(Arc::new(selected_messages)),
        })
    }

    /// Return whether this prepared request may cross the SDK dispatch marker.
    #[must_use]
    pub fn is_admitted(&self) -> bool {
        self.checks.global.iter().all(|check| check())
            && self
                .checks
                .by_message
                .iter()
                .all(|(id, check)| match &self.selected_messages {
                    None => check(),
                    Some(selected) => !selected.contains(id) || check(),
                })
    }
}

impl std::fmt::Debug for RequestDispatchAdmission {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("RequestDispatchAdmission(..)")
    }
}

impl PartialEq for RequestDispatchAdmission {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.checks, &other.checks)
            && self.selected_messages == other.selected_messages
    }
}

struct RequestDispatchObserverState {
    marked: AtomicBool,
    on_dispatch: Box<dyn Fn() + Send + Sync>,
}

/// One-shot host observer for the first physical provider dispatch of a
/// request. It is separate from admission: admission decides whether a call
/// may dispatch, while this records only after the SDK crosses that boundary.
#[derive(Clone)]
pub struct RequestDispatchObserver {
    state: Arc<RequestDispatchObserverState>,
}

impl RequestDispatchObserver {
    /// Observe the first physical dispatch that passes host admission.
    #[must_use]
    pub fn new(on_dispatch: impl Fn() + Send + Sync + 'static) -> Self {
        Self {
            state: Arc::new(RequestDispatchObserverState {
                marked: AtomicBool::new(false),
                on_dispatch: Box::new(on_dispatch),
            }),
        }
    }

    /// Mark the first successful crossing of the provider-dispatch boundary.
    /// Repeated retries using this observer are deliberately ignored.
    pub fn mark_dispatched(&self) {
        if !self.state.marked.swap(true, Ordering::AcqRel) {
            (self.state.on_dispatch)();
        }
    }
}

impl std::fmt::Debug for RequestDispatchObserver {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("RequestDispatchObserver(..)")
    }
}

impl PartialEq for RequestDispatchObserver {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.state, &other.state)
    }
}

impl Eq for RequestDispatchObserver {}

/// Host-only canonical usage observer. This does not grant budget authority
/// or own a ledger; it retains facts before finish/telemetry can await.
#[derive(Clone)]
pub struct RequestUsageObserver {
    on_usage: Arc<dyn Fn(&crate::ExecutionUsage) + Send + Sync>,
}

impl RequestUsageObserver {
    /// Capture a host callback without granting model-attempt authority.
    #[must_use]
    pub fn new(on_usage: impl Fn(&crate::ExecutionUsage) + Send + Sync + 'static) -> Self {
        Self {
            on_usage: Arc::new(on_usage),
        }
    }

    /// Synchronously retain canonical facts before response finalization.
    pub fn observe(&self, usage: &crate::ExecutionUsage) {
        (self.on_usage)(usage);
    }
}

impl std::fmt::Debug for RequestUsageObserver {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("RequestUsageObserver(..)")
    }
}

impl PartialEq for RequestUsageObserver {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.on_usage, &other.on_usage)
    }
}

impl Eq for RequestUsageObserver {}

/// Credential captures owned by one logical native request. Retry drafts share
/// the same per-profile snapshot without sharing credentials across routes.
#[derive(Clone, Default)]
pub struct RequestCredentials {
    pub(crate) snapshots: Arc<
        std::sync::Mutex<
            std::collections::BTreeMap<String, Arc<crate::execution::RequestCredentialSnapshot>>,
        >,
    >,
}

impl std::fmt::Debug for RequestCredentials {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("RequestCredentials(<captured>)")
    }
}

impl PartialEq for RequestCredentials {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.snapshots, &other.snapshots)
    }
}

/// Host-owned execution state. Cloning preserves the logical attempt and its
/// recovery scope; it does not authorize another physical dispatch.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ExecutionContext {
    /// Pinned recording target. Bytes are kept out of this sidecar.
    pub recorded_destination: Option<(String, String, String)>,
    /// Last provider usage plus new content, bound to this request's input.
    /// Host-only; never serialized into model input or carried across reroutes.
    pub context_usage_estimate: Option<crate::context_usage::ContextUsageEstimate>,
    /// Original prompt/history identity persisted beside measured provider usage.
    pub context_usage_prefix: Option<crate::context_usage::ContextUsagePrefix>,
    /// Unbound logical evidence, verified after physical account selection.
    pub context_usage_binding: Option<crate::context_usage::ContextUsageBinding>,
    /// Selected physical protocol for context measurement and prompt projection.
    /// Independent of input_protocol, which identifies native replay data.
    pub context_usage_protocol: Option<lingxi_llm_client::protocol::ProtocolFamily>,
    pub(crate) context_usage_wire_model: Option<String>,
    /// Explicit Anthropic overrides captured once before request awaits.
    /// Counting, generation and usage identity share this host-only snapshot.
    pub anthropic_extra_body: Option<crate::CapturedAnthropicExtraBody>,
    /// Opaque host metadata for Messages-family routes.
    pub(crate) anthropic_user_id: Option<String>,
    /// Selected build-time route for pure prompt projection outside generation.
    pub prompt_projection_profile: Option<lingxi_llm_client::protocol::ProviderProfile>,
    /// Selected resource identity; token rotation keeps this identity stable.
    pub selected_account: Option<crate::accounts::AccountResourceScope>,
    /// Optional operation-wide physical API attempt budget. Host-only; never
    /// serialized into provider input. Cloned retry requests share its count.
    pub api_attempts_left: Option<ApiAttemptsLeft>,
    /// Preserve automatic manual-thinking intent until SDK attempt preparation.
    pub automatic_thinking_budget: bool,
    /// Trusted main/origin session captured before provider preparation.
    pub request_session_id: Option<String>,
    /// Logical request credential capture reused across retry drafts only.
    pub request_credentials: Option<RequestCredentials>,
    /// A child notice was scoped to the exact request-local credential snapshot.
    pub(crate) wrap_up_credential_bound: bool,
    /// Session authority captured before execution; never resolved from provider input.
    pub model_safety_observer: Option<lingxi_core::host::model_safety::ModelSafetyObserver>,
    /// Native prompt source and typed cache inputs, projected after the
    /// selected request credential is captured in `ModelRuntime`. The Host
    /// account generation comes from a separate live getter, not from the SDK
    /// credential snapshot.
    pub prompt_cache: Option<PromptCacheRequestContext>,
    /// Per-request override for automatic prompt-cache markers. `None` keeps
    /// the existing model/process policy; side-query builders set Native's
    /// `enablePromptCaching` option explicitly without changing main requests.
    pub enable_prompt_caching: Option<bool>,
    /// Trusted Native Anthropic safeguards and current beta facts, outside
    /// provider input and persisted conversation metadata.
    pub native_anthropic_request_context: Option<lingxi_llm_client::NativeAnthropicRequestContext>,
    /// Native's request-local TBC admission fact; the SDK uses this only to
    /// emit the header on a supported selected route.
    pub native_thinking_binding_controls_beta_requested: Option<bool>,
    /// Native Lsn's request-local thinking type, captured from the resolved
    /// session config before `set_reasoning(None)` erases the wire mode.
    /// `None` means the Host cannot map this config to Native's source value.
    pub native_thinking_request_type_disabled: Option<bool>,
    /// Native Lsn's separate `mechanical` exclusion. Only the standard main
    /// request builder proves this absent; utility callers keep it unknown.
    pub native_thinking_mechanically_disabled: Option<bool>,
    /// Immutable session base/overlay snapshot captured when the logical
    /// request is built. Retries may refresh route caps and type latches but
    /// never observe a mid-call settings mutation.
    pub native_thinking_state_snapshot: Option<crate::model::thinking_state::ThinkingState>,
    /// Exact Native Lsn manual budget and the selected request output ceiling
    /// that justified its min/max normalization. SDK uses this process-local
    /// fact only to validate the matching admitted Claude route.
    pub native_lsn_manual_budget: Option<lingxi_llm_client::client::NativeLsnManualBudget>,
    /// Native ordinary-turn context-1m refusal latch for this logical model.
    /// The SDK applies it to the final request after host body merging and
    /// before authentication, so Bedrock body tokens cannot be reintroduced.
    pub context_1m_beta_suppressed: bool,
    /// Classifier utility blocks keep their boundaries; cache TTL/scope still
    /// resolve against the selected request credential and current policy.
    pub classifier_system_blocks: bool,
    /// Trusted classifier-owned timeout for each physical provider attempt.
    /// Absent for ordinary requests; the caller owns its overall stage ceiling.
    pub classifier_attempt_timeout_ms: Option<u64>,
    /// Absent for ordinary calls; authorizes only classifier-generated hints.
    pub classifier_cache_layout: Option<ClassifierCacheLayout>,
    /// Immutable host receipts extracted from durable discovery history.
    pub(crate) local_tool_search_history: Option<std::sync::Arc<crate::local_tool_search::History>>,
    /// Set only by the selected-route projection of the local ToolSearch tool.
    pub(crate) local_tool_search_admitted: bool,
    /// Host-admitted native server fallback policy, outside provider input.
    pub server_fallback:
        Option<lingxi_llm_client::providers::anthropic::fallback_request::RequestPolicy>,
    /// Host query routing and live-latch facts. Never serialized as model input.
    pub refusal_fallback_context: Option<lingxi_core::host::refusal_driver::FallbackTargetContext>,
    /// Trusted native effort inputs, independent of model input and persistence.
    pub effort_state: lingxi_core::host::effort::EffortState,
    /// Explicit original host settings sources. Some(empty) is authoritative.
    pub effort_settings: Option<Vec<lingxi_core::host::effort::EffortSettingsLayer>>,
    /// Native service feature resolution; raw ModelRuntime callers keep their
    /// provider-neutral SDK controls unless the host selects this policy.
    pub resolve_native_effort: bool,
    /// Non-secret fingerprint of the explicitly selected Native Anthropic
    /// endpoint. ModelRuntime rechecks it against each resolved route before
    /// applying first-party request-only policies, so failover cannot inherit
    /// the primary route's Native admission.
    pub native_anthropic_base_url_fingerprint: Option<String>,
    /// Current Native thinking state admitted before request preparation.
    pub anthropic_context_management:
        Option<lingxi_llm_client::providers::anthropic::request_policy::AnthropicContextManagement>,
    /// Captured Agent facts for native child tool lists and fork history.
    pub headless_agent: Option<crate::service::AgentRequestOptions>,
    /// Host-selected thinking display policy for an explicitly admitted Native route.
    pub native_thinking_display:
        Option<lingxi_llm_client::providers::anthropic::thinking_display::ThinkingDisplayPolicy>,
    /// Native inherited defaults are a boot snapshot, independently of live caps.
    pub inherited_effort_settings: Option<Vec<lingxi_core::host::effort::EffortSettingsLayer>>,
    pub effort_table_options: lingxi_core::host::effort_table::TableOptions,
    pub session_effort: lingxi_core::host::effort_table::SessionEffort,
    /// Side-query host explicitly opts this Native request into the SDK's
    /// complete system prefix, including host identity. Ordinary side queries
    /// remain attribution-only.
    pub include_native_system_identity_for_side_query: bool,
    /// Side-query caller explicitly selected disabled thinking.
    pub side_thinking_disabled: bool,
    /// Native main/side-query body policy, independent of dispatch category.
    pub anthropic_request_kind:
        lingxi_llm_client::providers::anthropic::request_policy::AnthropicRequestKind,
    /// Trusted Read auxiliary count of one scalar source string. Generation
    /// history, cache, effort and tool-catalog preparation do not own this call.
    pub read_token_count: bool,
    /// Wire family used to prepare canonical history. Route changes adapt a
    /// clone through the SDK; absent for inputs authored directly for a route.
    pub input_protocol: Option<lingxi_llm_client::protocol::ProtocolFamily>,
    /// Exact UTF-16 strings in canonical SDK message/content coordinates.
    /// The selected llm-client codec reindexes them onto its encoded JSON body
    /// before final request serialization.
    pub message_json_string_overrides: std::collections::BTreeMap<String, Vec<u16>>,
    /// Registered admission authority, never forwarded to the provider.
    pub model_attempt: Option<lingxi_core::host::ModelAttemptContext>,
    /// Host-owned logical dispatch check, never serialized into provider input.
    pub request_dispatch_admission: Option<RequestDispatchAdmission>,
    /// Host-owned observation of the first admitted physical dispatch, never
    /// serialized into provider input.
    pub request_dispatch_observer: Option<RequestDispatchObserver>,
    /// Optional host accounting observation; never serialized to providers.
    pub request_usage_observer: Option<RequestUsageObserver>,
    /// Host message sources whose content contributes to the canonical request.
    /// Used to project row-scoped admission only after all normalization passes.
    pub request_message_source_ids: std::collections::HashSet<lingxi_core::types::MessageId>,
    /// Conversation-local memo for Responses tool output encoding.
    pub(crate) tool_arrays: Option<crate::service::ToolArrays>,
    pub(crate) classifier_anchor: Option<crate::classifier_cache::Anchor>,
    /// Host-identified attachment sources. User text alone must never authorize
    /// reordering a reminder around a user message.
    pub(crate) cache_attachment_ids: std::collections::HashSet<lingxi_core::types::MessageId>,
    /// Original user rows whose content root was a JSON string. Final wire
    /// projection requires an unambiguous source after all message merges.
    pub scalar_user_content_ids: std::collections::HashSet<lingxi_core::types::MessageId>,
    /// Canonical indices after host normalization, used to retain an isolated
    /// fork's parent breakpoint through consecutive-message merges.
    pub request_message_source_indices:
        std::collections::HashMap<lingxi_core::types::MessageId, usize>,
    /// Content-block sources aligned to the canonical request messages after
    /// history projection. Missing rows are intentionally treated as
    /// ambiguous provenance by source-aware repairs.
    pub(crate) request_content_source_ids:
        Vec<Vec<std::collections::HashSet<lingxi_core::types::MessageId>>>,
    /// A native SDK manual summary reuses the parent cache only up to
    /// the last conversation row, excluding the one-shot instruction.
    pub sdk_manual_compaction: bool,
    /// Stable parent identity for Native's optional fork cache pin.
    pub fork_point_message_id: Option<lingxi_core::types::MessageId>,
    /// Historical identities used by signature recovery; never provider wire.
    pub thinking_source_message_ids: Vec<::lingxi_core::types::MessageId>,
    /// Thinking keys in the source conversation before request projection.
    /// Used only to prove that a prefix-lock signature identifies one source
    /// block; never serialized, sent to providers, or persisted.
    pub(crate) source_thinking_messages: Vec<crate::prefix_lock_recovery::SourceThinkingMessage>,
    /// Query ownership for retries and lazy streams; never provider wire.
    pub thinking_recovery_scope: Option<crate::thinking_scope::ThinkingRecoveryScope>,
    pub(crate) native_tbc_routes:
        Option<crate::thinking_scope::NativeThinkingBindingControlsRoutes>,
    /// Trusted account identity for provider continuations and hosted resources.
    pub account_scope: Option<String>,
    /// Capture live request credentials for host-selected native computer state.
    pub computer_request: bool,
    /// This request declares native computer controls rather than management functions.
    pub computer_native: bool,
    /// Original native receipt binding that the captured current request must match.
    pub expected_computer_binding: Option<lingxi_core::host::NativeContinuationBinding>,
    /// Durable receipt submission immediately before a prepared SDK dispatch.
    pub computer_submission: Option<Arc<crate::computer::ComputerReceiptSubmission>>,
    /// Trusted host account identity for provider-owned file references.
    pub file_account_scope: Option<String>,
    /// Whether the host response should include per-call retry accounting.
    pub capture_retry_count: bool,
    /// Optional caller ceiling for a session side query's ordinary retries.
    pub side_query_max_retries: Option<u32>,
    /// Independent utility/fork ownership. Unlike a query-source label or wire
    /// policy this never grants access to the parent conversation's state.
    pub isolated_query: bool,
    /// Internal side-query purpose for telemetry; never sent to providers.
    pub query_source: Option<String>,
    /// Activate the context-hint beta even when the offer omits its body.
    /// Consumed before sealing; never serialized into model input.
    pub context_hint_beta: bool,
    /// Native server-error fallback outlasted the current nonstream threshold.
    /// A watchdog timeout ceiling consumes this trusted fact; never provider wire.
    pub failed_stream_outlasted_timeout: bool,
    /// This request replaces an abandoned stream. Selects final SDK fallback
    /// parameters independently of whether that stream was long.
    pub stream_fallback: bool,
}

impl ExecutionContext {
    /// Read the Host's request-local Native thinking-resume intent.
    /// The SDK context is the only owner of this fact.
    pub fn resume_incomplete_thinking(&self) -> bool {
        self.native_anthropic_request_context
            .as_ref()
            .is_some_and(|context| context.resume_incomplete_thinking)
    }

    /// Install request admission after the canonical message vector is built.
    /// Row-scoped checks for pruned content disappear; global checks remain.
    pub fn set_request_dispatch_admission(&mut self, admission: Option<RequestDispatchAdmission>) {
        self.request_dispatch_admission = admission.and_then(|admission| {
            admission.retaining_message_sources(&self.request_message_source_ids)
        });
    }

    pub(crate) fn check_dispatch_admission(
        &self,
        prior_dispatch: bool,
    ) -> Result<(), crate::LlmError> {
        if self
            .request_dispatch_admission
            .as_ref()
            .is_none_or(RequestDispatchAdmission::is_admitted)
        {
            Ok(())
        } else {
            Err(crate::LlmError::RequestDispatchRejected { prior_dispatch })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{ApiAttemptsLeft, RequestDispatchAdmission, RequestDispatchObserver};
    use std::collections::HashSet;
    use std::sync::Arc;

    type Check = Arc<dyn Fn() -> bool + Send + Sync>;

    fn check(value: bool) -> Check {
        Arc::new(move || value)
    }

    #[test]
    fn dispatch_observer_is_idempotent_across_request_retries() {
        let count = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let observed = Arc::clone(&count);
        let observer = RequestDispatchObserver::new(move || {
            observed.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        });
        let retry = observer.clone();

        observer.mark_dispatched();
        retry.mark_dispatched();

        assert_eq!(count.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    #[test]
    fn unprojected_source_checks_fail_closed() {
        let stale_id = lingxi_core::types::MessageId::new();
        let admission = RequestDispatchAdmission::for_message_sources([(stale_id, check(false))]);
        assert!(!admission.is_admitted());
    }

    #[test]
    fn api_attempt_reservation_refunds_only_before_dispatch_commit() {
        let budget = ApiAttemptsLeft::new(1);
        let clone = budget.clone();
        assert!(budget.shares_scope_with(&clone));

        let reservation = budget.reserve().expect("one physical attempt available");
        assert_eq!(budget.remaining(), 0);
        drop(reservation);
        assert_eq!(clone.remaining(), 1, "pre-dispatch rejection refunds it");

        budget
            .reserve()
            .expect("refunded attempt is available")
            .commit();
        assert_eq!(budget.remaining(), 0, "dispatched attempts stay spent");
        assert!(budget.reserve().is_none());
    }

    #[test]
    fn capped_candidate_spends_and_refunds_the_parent_operation() {
        let parent = ApiAttemptsLeft::new(5);
        let candidate = parent.capped(1);
        assert!(candidate.shares_scope_with(&parent));
        let reservation = candidate.reserve().unwrap();
        assert_eq!(parent.remaining(), 4);
        assert_eq!(candidate.remaining(), 0);
        drop(reservation);
        assert_eq!(parent.remaining(), 5);
        assert_eq!(candidate.remaining(), 1);
        candidate.reserve().unwrap().commit();
        assert!(candidate.reserve().is_none());
        for _ in 0..4 {
            parent.reserve().unwrap().commit();
        }
        assert_eq!(parent.remaining(), 0);
        assert!(parent.reserve().is_none());
    }

    #[test]
    fn nested_capped_budgets_compete_for_the_same_physical_allowance() {
        let parent = ApiAttemptsLeft::new(5);
        let mut handles = Vec::new();
        for _ in 0..12 {
            let child = parent.capped(2).capped(1);
            handles.push(std::thread::spawn(move || {
                if let Some(reservation) = child.reserve() {
                    reservation.commit();
                    true
                } else {
                    false
                }
            }));
        }
        let committed = handles
            .into_iter()
            .map(|handle| handle.join().unwrap())
            .filter(|done| *done)
            .count();
        assert_eq!(committed, 5);
        assert_eq!(parent.remaining(), 0);
    }

    #[test]
    fn api_attempt_budgets_are_independent_and_zero_blocks_first_dispatch() {
        let zero = ApiAttemptsLeft::new(0);
        let independent = ApiAttemptsLeft::new(1);
        assert!(!zero.shares_scope_with(&independent));
        assert!(zero.reserve().is_none());
        assert_eq!(zero.remaining(), 0);
        assert_eq!(independent.remaining(), 1);
    }

    #[test]
    fn projection_prunes_row_checks_but_keeps_global_checks() {
        let source_id = lingxi_core::types::MessageId::new();
        let message_only =
            RequestDispatchAdmission::for_message_sources([(source_id, check(false))]);
        assert!(message_only
            .retaining_message_sources(&HashSet::new())
            .is_none());

        let mixed = RequestDispatchAdmission::with_global_and_message_sources(
            [check(true)],
            [(source_id, check(false))],
        );
        assert!(!mixed.is_admitted(), "unprojected stale row rejects");
        assert!(mixed
            .retaining_message_sources(&HashSet::new())
            .expect("global admission remains after row pruning")
            .is_admitted());

        let global_rejection = RequestDispatchAdmission::with_global_and_message_sources(
            [check(false)],
            [(source_id, check(true))],
        )
        .retaining_message_sources(&HashSet::new())
        .expect("global admission remains after row pruning");
        assert!(!global_rejection.is_admitted());
    }

    #[test]
    fn additional_global_fence_keeps_source_selection_semantics() {
        let source_id = lingxi_core::types::MessageId::new();
        let row = RequestDispatchAdmission::for_message_sources([(source_id, check(false))]);
        let combined = row.with_additional_global_check(|| true);
        assert!(
            !combined.is_admitted(),
            "the existing source guard still rejects"
        );
        assert!(
            combined
                .retaining_message_sources(&HashSet::new())
                .unwrap()
                .is_admitted(),
            "a pruned source does not become a global guard"
        );
        let global = combined.with_additional_global_check(|| false);
        assert!(
            !global
                .retaining_message_sources(&HashSet::new())
                .unwrap()
                .is_admitted(),
            "request-wide Chat authority survives canonical source pruning"
        );
    }
}

/// Request-local source of merged Anthropic cache retention settings.
pub type PromptCacheSettingsLoader = Arc<
    dyn Fn() -> Result<
            lingxi_llm_client::providers::anthropic::system_prompt::PromptCacheTtlSettings,
            crate::LlmError,
        > + Send
        + Sync,
>;

/// Host-only inputs needed to project a Native system prompt at provider
/// egress. The service supplies a live account-generation getter and a
/// scope-keyed overage lookup; `ModelRuntime` fences that generation around the
/// selected credential snapshot used by the request.
#[derive(Clone)]
pub struct PromptCacheRequestContext {
    /// The current Native system-prompt input, before provider block projection.
    pub system: Option<lingxi_llm_client::providers::anthropic::system_prompt::SystemPromptInput>,
    /// Versioned system protocol prefix and accepted query facts, captured by
    /// the host before normalization. None keeps neutral request semantics.
    pub native_system_prefix: Option<(
        lingxi_llm_client::providers::anthropic::system_prompt::NativeSystemPrefix,
        lingxi_llm_client::providers::anthropic::system_prompt::NativePromptAttribution,
    )>,
    /// SDK-owned process and host settings supplied by this request's builder.
    pub policy: lingxi_llm_client::providers::anthropic::system_prompt::CachePolicy,
    /// Read the current Host auth generation. ModelRuntime samples it before
    /// and after the one request-scoped credential load so a generation change
    /// during that await cannot pair old credential material with a new epoch.
    pub current_account_epoch: std::sync::Arc<dyn Fn() -> u64 + Send + Sync>,
    /// Native's current `CLAUDE_CODE_SIMPLE` / `--bare` subscriber disablement.
    pub native_bare_mode: bool,
    /// Native's Unix-socket OAuth source is outside this Host credential seam.
    pub native_unix_socket: bool,
    /// Reads an overage observation only for the exact credential scope and
    /// generation captured by the request.
    pub overage_for_scope:
        std::sync::Arc<dyn Fn(&crate::CredentialScope, u64) -> bool + Send + Sync>,
    /// Loads the host settings once, when an Anthropic-family attempt first needs them.
    pub ttl_settings: Option<PromptCacheSettingsLoader>,
}

/// Decoded Anthropic 429 quota state waiting for the retry driver to decide
/// whether that error became terminal.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingPromptCacheObservation {
    /// Exact selected Host credential scope for this physical request.
    pub scope: crate::CredentialScope,
    /// Auth generation bound to the prepared credential attempt. If that
    /// attempt observed a generation change during credential loading, this
    /// remains the pre-await generation and its responses are rejected.
    pub account_epoch: u64,
    /// `Iet` overage boolean decoded by the SDK from the 429 headers.
    pub is_using_overage: bool,
    /// Host response observation order, used to discard stale concurrent data.
    pub header_order: u64,
}

impl std::fmt::Debug for PromptCacheRequestContext {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("PromptCacheRequestContext")
            .field("system", &self.system)
            .field(
                "native_system_prefix",
                &self.native_system_prefix.as_ref().map(|_| "<captured>"),
            )
            .field("policy", &self.policy)
            .field("current_account_epoch", &"<host generation getter>")
            .field("native_bare_mode", &self.native_bare_mode)
            .field("native_unix_socket", &self.native_unix_socket)
            .field("overage_for_scope", &"<host state lookup>")
            .field("ttl_settings", &self.ttl_settings.is_some())
            .finish()
    }
}

impl PartialEq for PromptCacheRequestContext {
    fn eq(&self, other: &Self) -> bool {
        let left = &self.policy;
        let right = &other.policy;
        self.system == other.system
            && self.native_system_prefix == other.native_system_prefix
            && self.native_bare_mode == other.native_bare_mode
            && self.native_unix_socket == other.native_unix_socket
            && left.hipaa_tainted == right.hipaa_tainted
            && left.agent_prompt_cache_ttl_override == right.agent_prompt_cache_ttl_override
            && left.query_source_is_main == right.query_source_is_main
            && left.query_source == right.query_source
            && left.prompt_cache_ttl_settings == right.prompt_cache_ttl_settings
            && left.prompt_cache_ttl_inputs.subscriber == right.prompt_cache_ttl_inputs.subscriber
            && left.prompt_cache_ttl_inputs.is_using_overage
                == right.prompt_cache_ttl_inputs.is_using_overage
            && left.experimental_betas_disabled == right.experimental_betas_disabled
            && left.process_base_url_allowed == right.process_base_url_allowed
            && left.assume_first_party_base_url == right.assume_first_party_base_url
            && left.skip_global_cache_for_system_prompt == right.skip_global_cache_for_system_prompt
    }
}
