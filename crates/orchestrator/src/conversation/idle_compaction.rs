//! Session-scoped idle compaction scheduling and its eligibility ticket.
//!
//! This controller is opt-in at the host boundary. It keeps the timer in
//! memory, fences one logical main request separately from the provider's
//! cache-expiry timestamp, and invokes the existing automatic compaction path.

use crate::ConversationOrchestrator;
use cost::prompt_cache_ledger::{CacheSummary, CacheTtl};
use futures::future::{BoxFuture, FutureExt, Shared};
use lingxi_core::types::SessionId;
use llm_runtime::prompt_cache::RequestSnapshot;
use std::future::Future;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio_util::sync::CancellationToken;

#[cfg(test)]
const ONE_HOUR_MS: u64 = 60 * 60 * 1_000;
const IDLE_FIRE_FRACTION_NUMERATOR: u64 = 9;
const IDLE_FIRE_FRACTION_DENOMINATOR: u64 = 10;
const MIN_CONTEXT_TOKENS: u64 = 200_000;
/// Below this a rewrite is too cheap to justify losing detail.
const MIN_OPT_IN_CONTEXT_TOKENS: u64 = 50_000;
const MAX_LATE_MS: u64 = 60_000;

#[derive(Clone)]
struct IdleCompactionTicket {
    session_id: SessionId,
    model: String,
    model_profile: Option<String>,
    request: Option<RequestSnapshot>,
    dispatch_ms: u64,
    fire_at_ms: u64,
}

struct IdleTaskState {
    generation: u64,
    closed: bool,
    cancel: Option<CancellationToken>,
    // Replacements and shutdown callers can vanish while the task is cleaning up.
    // Keep the join in the controller so every waiter observes the same completion.
    completion: Option<Shared<BoxFuture<'static, ()>>>,
}

/// One timer at a time. A replaced task receives cancellation before it is
/// joined, so it cannot race an in-flight summary with the newer ticket.
pub(crate) struct IdleCompactionState {
    inner: Mutex<IdleTaskState>,
}

impl Default for IdleCompactionState {
    fn default() -> Self {
        Self {
            inner: Mutex::new(IdleTaskState {
                generation: 0,
                closed: false,
                cancel: None,
                completion: None,
            }),
        }
    }
}

impl IdleCompactionState {
    pub(crate) fn cancel(&self) {
        let mut state = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.generation = state.generation.wrapping_add(1);
        if let Some(cancel) = state.cancel.as_ref() {
            cancel.cancel();
        }
    }

    pub(crate) async fn replace<F, Fut>(&self, task: F)
    where
        F: FnOnce(CancellationToken) -> Fut,
        Fut: Future<Output = ()> + Send + 'static,
    {
        let (generation, previous) = {
            let mut state = self
                .inner
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if state.closed {
                return;
            }
            state.generation = state.generation.wrapping_add(1);
            if let Some(cancel) = state.cancel.take() {
                cancel.cancel();
            }
            (state.generation, state.completion.clone())
        };
        if let Some(previous) = previous {
            previous.await;
        }

        let mut state = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if state.closed || state.generation != generation {
            return;
        }
        let cancel = CancellationToken::new();
        let handle = tokio::spawn(task(cancel.clone()));
        state.cancel = Some(cancel);
        state.completion = Some(handle.map(|_| ()).boxed().shared());
    }

    pub(crate) async fn shutdown_and_drain(&self) {
        let completion = {
            let mut state = self
                .inner
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            state.closed = true;
            state.generation = state.generation.wrapping_add(1);
            if let Some(cancel) = state.cancel.take() {
                cancel.cancel();
            }
            state.completion.clone()
        };
        if let Some(completion) = completion {
            completion.await;
        }
    }
}

impl Drop for IdleCompactionState {
    fn drop(&mut self) {
        let state = self
            .inner
            .get_mut()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.closed = true;
        state.generation = state.generation.wrapping_add(1);
        if let Some(cancel) = state.cancel.take() {
            cancel.cancel();
        }
    }
}

fn request_context_tokens(summary: &CacheSummary) -> Option<u64> {
    let facts = &summary.last_request.as_ref()?.facts;
    Some(
        facts
            .input_tokens
            .saturating_add(facts.cache_read_tokens)
            .saturating_add(facts.cache_creation_tokens),
    )
}

/// The smallest context worth compacting while idle, or `None` when this cache
/// must be left alone. `choice` is the `idleCompaction` setting.
///
/// OpenAI API keys are opt-in: measured savings are small. Their models may
/// auto-compact below 200K, so the floor follows half of that limit. A cache
/// with no stated lifetime is never compacted on a guess.
fn min_context_tokens(
    ttl: CacheTtl,
    choice: Option<bool>,
    auto_compact_limit: Option<u64>,
) -> Option<u64> {
    if choice == Some(false) {
        return None;
    }
    match ttl {
        CacheTtl::FiveMinutes | CacheTtl::OneHour => Some(MIN_CONTEXT_TOKENS),
        CacheTtl::ThirtyMinutes => (choice == Some(true)).then(|| {
            auto_compact_limit.map_or(MIN_CONTEXT_TOKENS, |limit| {
                (limit / 2).clamp(MIN_OPT_IN_CONTEXT_TOKENS, MIN_CONTEXT_TOKENS)
            })
        }),
        CacheTtl::Unknown => None,
    }
}

/// The user came back after the cache expired and no idle summary ran, for
/// example because the computer slept.
fn missed_expiry(summary: &CacheSummary, now_ms: u64, min_tokens: u64) -> bool {
    summary.expires_at.is_some_and(|at| now_ms >= at)
        && request_context_tokens(summary).unwrap_or(0) >= min_tokens
}

fn eligible_cache(summary: &CacheSummary, responses: bool, min_tokens: u64) -> bool {
    summary.warm
        && request_context_tokens(summary).unwrap_or(0) >= min_tokens
        && summary.last_request.as_ref().is_some_and(|entry| {
            entry.facts.cache_read_tokens > 0
                || (!responses && entry.facts.cache_creation_tokens > 0)
        })
}

fn fire_at_ms(summary: &CacheSummary) -> Option<u64> {
    let request = summary.last_request.as_ref()?;
    let activity_at = summary.last_activity_at?;
    let expires_at = summary.expires_at?;
    let ttl_window = expires_at.checked_sub(activity_at)?;
    if Some(ttl_window) != request.facts.ttl.window_ms() {
        return None;
    }
    Some(activity_at.saturating_add(
        ttl_window.saturating_mul(IDLE_FIRE_FRACTION_NUMERATOR) / IDLE_FIRE_FRACTION_DENOMINATOR,
    ))
}

fn idle_timer_is_late(now_ms: u64, fire_at_ms: u64) -> bool {
    now_ms.saturating_sub(fire_at_ms) > MAX_LATE_MS
}

fn rate_limit_status_allows_idle_compaction(
    info: Option<llm_runtime::model::rate_limit::RateLimitInfo>,
) -> bool {
    info.is_none_or(|info| info.status.as_deref().unwrap_or("allowed") == "allowed")
}

impl ConversationOrchestrator {
    /// Cancel the timer before any new turn or session mutation waits for the
    /// shared turn gate. This makes user work win even if the timer woke first.
    pub fn cancel_idle_compaction(&self) {
        self.idle_compaction.cancel();
    }

    /// Cancel and join the session-owned idle compaction job during host shutdown.
    pub async fn shutdown_idle_compaction(&self) {
        self.idle_compaction.shutdown_and_drain().await;
    }

    /// Arm from a completed main-request usage record. The logical request
    /// anchor is carried separately from ledger `at_ms`: the latter measures
    /// cache activity; the former fences a newer request at timer fire.
    pub(crate) async fn arm_idle_compaction_after_request(
        &self,
        request: Option<RequestSnapshot>,
        responses_dispatch_ms: Option<u64>,
    ) {
        if !self.idle_compaction_enabled || self.side_chat {
            return;
        }
        // Responses counts only a lifetime we asked for on the wire. Require a
        // real cache hit on this dispatch.
        let dispatch_ms = match (&request, responses_dispatch_ms) {
            (Some(snapshot), None) if snapshot.request_anchor_at_ms.is_some() => snapshot.at_ms,
            (None, Some(at)) => at,
            _ => return,
        };

        let (session_id, model, model_profile) = {
            let session = self.session.lock().await;
            (
                session.session_id,
                session.model.clone(),
                session.model_profile.clone(),
            )
        };
        let now_ms = epoch_ms();
        let diagnostics = self.current_prompt_cache_ledger().await;
        let Some((latest, summary)) = diagnostics.idle_request_summary(session_id, now_ms) else {
            return;
        };
        if latest != request
            || summary.last_request.as_ref().map(|entry| entry.facts.at_ms) != Some(dispatch_ms)
            || !self
                .idle_min_context_tokens(&summary, &model, model_profile.as_deref())
                .is_some_and(|min| eligible_cache(&summary, request.is_none(), min))
        {
            return;
        }
        let Some(fire_at_ms) = fire_at_ms(&summary) else {
            return;
        };

        let Some(owner) = self.upgrade_streaming_tool_dispatch_owner() else {
            return;
        };
        let owner = Arc::downgrade(&owner);
        let ticket = IdleCompactionTicket {
            session_id,
            model,
            model_profile,
            request,
            dispatch_ms,
            fire_at_ms,
        };
        let wait_ms = fire_at_ms.saturating_sub(now_ms);
        self.idle_compaction
            .replace(move |cancel| async move {
                tokio::select! {
                    biased;
                    () = cancel.cancelled() => return,
                    () = tokio::time::sleep(Duration::from_millis(wait_ms)) => {}
                }
                let Some(owner) = owner.upgrade() else {
                    return;
                };
                owner.run_idle_compaction_if_current(ticket, cancel).await;
            })
            .await;
    }

    async fn run_idle_compaction_if_current(
        &self,
        ticket: IdleCompactionTicket,
        cancel: CancellationToken,
    ) {
        let _turn_guard = tokio::select! {
            biased;
            () = cancel.cancelled() => return,
            guard = self.turn_gate.lock() => guard,
        };
        if cancel.is_cancelled() || !self.idle_compaction_enabled || self.side_chat {
            return;
        }
        let now_ms = epoch_ms();
        let (session_id, model, model_profile) = {
            let session = self.session.lock().await;
            (
                session.session_id,
                session.model.clone(),
                session.model_profile.clone(),
            )
        };
        if session_id != ticket.session_id
            || model != ticket.model
            || model_profile != ticket.model_profile
        {
            return;
        }
        let diagnostics = self.current_prompt_cache_ledger().await;
        let Some((latest, summary)) = diagnostics.idle_request_summary(session_id, now_ms) else {
            return;
        };
        if latest != ticket.request
            || fire_at_ms(&summary) != Some(ticket.fire_at_ms)
            || idle_timer_is_late(now_ms, ticket.fire_at_ms)
            || summary.last_request.as_ref().map(|entry| entry.facts.at_ms)
                != Some(ticket.dispatch_ms)
            || !self
                .idle_min_context_tokens(&summary, &model, model_profile.as_deref())
                .is_some_and(|min| eligible_cache(&summary, ticket.request.is_none(), min))
            || !rate_limit_status_allows_idle_compaction(self.api.last_rate_limit_full())
        {
            return;
        }
        drop(diagnostics);
        if cancel.is_cancelled() {
            return;
        }
        self.maybe_compact_for_idle(&cancel).await;
    }

    fn idle_min_context_tokens(
        &self,
        summary: &CacheSummary,
        model: &str,
        profile: Option<&str>,
    ) -> Option<u64> {
        let ttl = summary.last_request.as_ref()?.facts.ttl;
        let choice = self.idle_compaction_choice();
        let limit = (ttl == CacheTtl::ThirtyMinutes && choice == Some(true))
            .then(|| {
                let (enabled, window) = self.auto_compact_settings_for(model, profile);
                self.resolve_compact_token_limit(model, profile, window, enabled)
                    .ok()
                    .flatten()
            })
            .flatten();
        min_context_tokens(ttl, choice, limit)
    }

    fn idle_compaction_choice(&self) -> Option<bool> {
        self.model_runtime
            .native_model_settings
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .auto_compact
            .idle_compaction()
    }

    /// Before the first request after a missed expiry, clear old tool results.
    /// The whole prefix is written again anyway, so this only makes it smaller.
    /// It calls no model; cleared results stay readable on disk.
    pub(crate) async fn clear_tool_results_after_missed_idle(&self) {
        if !self.idle_compaction_enabled
            || self.side_chat
            || self.idle_compaction_choice() != Some(true)
        {
            return;
        }
        let (session_id, model, profile, history) = {
            let session = self.session.lock().await;
            (
                session.session_id,
                session.model.clone(),
                session.model_profile.clone(),
                session.model_context_history(),
            )
        };
        let now_ms = epoch_ms();
        let Some((_, summary)) = self
            .current_prompt_cache_ledger()
            .await
            .idle_request_summary(session_id, now_ms)
        else {
            return;
        };
        if summary
            .last_request
            .as_ref()
            .is_none_or(|entry| entry.facts.ttl != CacheTtl::ThirtyMinutes)
            || !self
                .idle_min_context_tokens(&summary, &model, profile.as_deref())
                .is_some_and(|min| missed_expiry(&summary, now_ms, min))
        {
            return;
        }
        let persisted = crate::turn_loop::persist_keep_recent_clears(self, &history).await;
        let edits = compaction::context_hint::apply_hint_edits_with_persisted(history, &persisted);
        if !edits.mc_applied {
            return;
        }
        tracing::info!(
            tokens_saved = edits.mc_tokens_saved,
            "cleared old tool results after the prompt cache expired"
        );
        self.session
            .lock()
            .await
            .replace_model_context_history(edits.messages);
    }
}

fn epoch_ms() -> u64 {
    u64::try_from(jiff::Timestamp::now().as_millisecond()).unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use async_trait::async_trait;
    use cost::prompt_cache_ledger::{PromptCacheLedger, RequestFacts};
    use std::sync::Arc;

    #[derive(Default)]
    struct RecordingSummaryClient {
        budgets: Mutex<Vec<llm_runtime::ApiAttemptsLeft>>,
    }

    #[async_trait]
    impl sidequery::SideQueryClient for RecordingSummaryClient {
        async fn query(
            &self,
            request: sidequery::SideQueryRequest,
        ) -> Result<sidequery::SideQueryResponse, sidequery::SideQueryError> {
            if let Some(budget) = request.api_attempts_left {
                self.budgets.lock().unwrap().push(budget);
            }
            Ok(sidequery::SideQueryResponse {
                text: Some("<summary>Keep the latest project state.</summary>".into()),
                structured: None,
                tool_calls: Vec::new(),
                usage: cost::Usage::default(),
                stop_reason: Some("end_turn".into()),
                retry_count: 0,
            })
        }
    }

    struct BlockingSummaryClient {
        started: tokio::sync::mpsc::UnboundedSender<()>,
    }

    #[async_trait]
    impl sidequery::SideQueryClient for BlockingSummaryClient {
        async fn query(
            &self,
            _request: sidequery::SideQueryRequest,
        ) -> Result<sidequery::SideQueryResponse, sidequery::SideQueryError> {
            let _ = self.started.send(());
            std::future::pending::<Result<sidequery::SideQueryResponse, sidequery::SideQueryError>>(
            )
            .await
        }
    }

    struct UnusedIdleHookHttp;

    #[async_trait]
    impl lingxi_core::host::HttpTransport for UnusedIdleHookHttp {
        async fn request(
            &self,
            _request: lingxi_core::types::HttpRequest,
        ) -> Result<lingxi_core::types::HttpResponse, lingxi_core::host::HttpError> {
            Err(lingxi_core::host::HttpError::InvalidRequest(
                "idle PreCompact fixture has no HTTP hooks".into(),
            ))
        }

        async fn stream_sse(
            &self,
            _request: lingxi_core::types::HttpRequest,
        ) -> Result<lingxi_core::host::http::SseStream, lingxi_core::host::HttpError> {
            Err(lingxi_core::host::HttpError::InvalidRequest(
                "idle PreCompact fixture has no SSE hooks".into(),
            ))
        }
    }

    struct UnusedIdleHookRuntime;

    #[async_trait]
    impl lingxi_core::host::RuntimeSpawner for UnusedIdleHookRuntime {
        async fn spawn(
            &self,
            _name: &str,
            _task: std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + 'static>>,
        ) -> Result<lingxi_core::host::BackgroundTaskHandle, lingxi_core::host::RuntimeError>
        {
            Err(lingxi_core::host::RuntimeError::Internal(
                "idle PreCompact fixture does not spawn background hooks".into(),
            ))
        }

        async fn sleep(&self, _duration: Duration) {}

        async fn cancel(
            &self,
            _handle: &lingxi_core::host::BackgroundTaskHandle,
        ) -> Result<(), lingxi_core::host::RuntimeError> {
            Ok(())
        }
    }

    struct BlockingPreCompactHandler {
        started: Arc<tokio::sync::Notify>,
    }

    #[async_trait]
    impl hooks::BuiltinHookHandler for BlockingPreCompactHandler {
        async fn handle(
            &self,
            _event: &hooks::HookEvent,
            ctx: &hooks::HookContext,
        ) -> hooks::HookResult {
            self.started.notify_one();
            if let Some(cancellation) = &ctx.idle_compaction_cancellation {
                cancellation.cancelled().await;
            } else {
                std::future::pending::<()>().await;
            }
            hooks::HookResult {
                outcome: hooks::HookOutcome::Cancelled,
                stdout: hooks::response::ExactHookText::default(),
                stderr: hooks::response::ExactHookText::default(),
                exit_code: None,
                response: None,
            }
        }

        fn id(&self) -> &str {
            "idle-blocking-pre-compact"
        }
    }

    #[test]
    fn openai_key_is_opt_in_and_follows_its_auto_compact_limit() {
        let half_hour = CacheTtl::ThirtyMinutes;
        assert_eq!(min_context_tokens(half_hour, None, Some(178_000)), None);
        assert_eq!(
            min_context_tokens(half_hour, Some(true), Some(178_000)),
            Some(89_000)
        );
        assert_eq!(
            min_context_tokens(half_hour, Some(true), Some(60_000)),
            Some(50_000)
        );
        for limit in [Some(900_000), None] {
            assert_eq!(
                min_context_tokens(half_hour, Some(true), limit),
                Some(200_000)
            );
        }
    }

    #[test]
    fn unknown_lifetime_never_compacts_and_claude_keeps_its_default() {
        for choice in [None, Some(true), Some(false)] {
            assert_eq!(
                min_context_tokens(CacheTtl::Unknown, choice, Some(178_000)),
                None
            );
        }
        for ttl in [CacheTtl::FiveMinutes, CacheTtl::OneHour] {
            assert_eq!(min_context_tokens(ttl, None, None), Some(200_000));
            assert_eq!(min_context_tokens(ttl, Some(false), None), None);
        }
    }

    fn set_choice(orchestrator: &ConversationOrchestrator, settings: &str) {
        orchestrator
            .model_runtime
            .native_model_settings
            .write()
            .unwrap()
            .auto_compact
            .layers = vec![
            lingxi_core::host::auto_compact::AutoCompactSettingsLayer::from_projection(
                lingxi_core::settings::tracer::Source::User,
                &lingxi_core::types::utf16_json::Utf16JsonProjection::parse(settings).unwrap(),
            ),
        ];
    }

    fn big_tool_history() -> Vec<lingxi_core::types::ConversationMessage> {
        let mut history = Vec::new();
        for index in 0..12 {
            history.extend(
                serde_json::from_value::<Vec<lingxi_core::types::ConversationMessage>>(
                    serde_json::json!([
                        {"role":"assistant","id":uuid::Uuid::new_v4(),"content":[
                            {"type":"tool_use","id":format!("toolu_{index}"),"name":"Read","input":{}}]},
                        {"role":"user","id":uuid::Uuid::new_v4(),"content":[
                            {"type":"tool_result","tool_use_id":format!("toolu_{index}"),
                             "content":"x".repeat(40_000)}]}
                    ]),
                )
                .expect("synthetic tool history"),
            );
        }
        history
    }

    async fn history_after_pause(choice: &str, ttl: CacheTtl, idle_ms: u64) -> (usize, usize) {
        let orchestrator = ConversationOrchestrator::new(
            crate::OrchestratorConfig::default(),
            Arc::new(crate::test_support::MockApiClient::new(Vec::new())),
            Arc::new(tool_api::registry::ToolRegistry::new()),
            crate::test_support::noop_hook_executor(),
            Arc::new(crate::test_support::NoOpPermissionGate),
            Arc::new(crate::test_support::MockOutputStream::new()),
            Arc::new(crate::test_support::StaticMemoryProvider::empty()),
            std::env::temp_dir(),
        )
        .with_idle_compaction_enabled(true);
        set_choice(&orchestrator, choice);
        orchestrator.session.lock().await.history = big_tool_history();
        orchestrator
            .current_prompt_cache_ledger()
            .await
            .ledger
            .record(RequestFacts {
                at_ms: epoch_ms() - idle_ms,
                input_tokens: 0,
                cache_read_tokens: 240_000,
                cache_creation_tokens: 10,
                ttl,
            });
        orchestrator.clear_tool_results_after_missed_idle().await;
        let history = orchestrator.session.lock().await.history.clone();
        let cleared = history
            .iter()
            .filter(|message| {
                serde_json::to_string(message)
                    .unwrap()
                    .contains(compaction::microcompact::TIME_BASED_MC_CLEARED_MESSAGE)
            })
            .count();
        (history.len(), cleared)
    }

    #[tokio::test]
    async fn missed_expiry_clears_old_tool_results_and_keeps_the_recent_ones() {
        let on = r#"{"idleCompaction":true}"#;
        let (messages, cleared) =
            history_after_pause(on, CacheTtl::ThirtyMinutes, 31 * 60_000).await;
        assert_eq!(messages, 24);
        assert_eq!(
            cleared,
            12 - compaction::context_hint::CONTEXT_HINT_KEEP_RECENT
        );
        for (choice, ttl, idle_ms) in [
            (on, CacheTtl::ThirtyMinutes, 20 * 60_000),
            (on, CacheTtl::Unknown, 600 * 60_000),
            ("{}", CacheTtl::ThirtyMinutes, 31 * 60_000),
        ] {
            assert_eq!(history_after_pause(choice, ttl, idle_ms).await.1, 0);
        }
    }

    #[test]
    fn responses_explicit_half_hour_window_fires_at_27_minutes() {
        let mut ledger = PromptCacheLedger::new();
        ledger.record(RequestFacts {
            at_ms: 10_000,
            input_tokens: 509,
            cache_read_tokens: 199_239,
            cache_creation_tokens: 828,
            ttl: cost::prompt_cache_ledger::CacheTtl::ThirtyMinutes,
        });
        let summary = ledger.summary(10_000);
        assert_eq!(fire_at_ms(&summary), Some(10_000 + 27 * 60_000));
        assert!(eligible_cache(&summary, true, MIN_CONTEXT_TOKENS));
    }

    #[test]
    fn short_cache_fires_before_expiry_only_for_a_consistent_window() {
        let mut ledger = PromptCacheLedger::new();
        ledger.record(RequestFacts {
            at_ms: 10_000,
            input_tokens: 600,
            cache_read_tokens: 200_000,
            cache_creation_tokens: 0,
            ttl: cost::prompt_cache_ledger::CacheTtl::FiveMinutes,
        });
        let mut summary = ledger.summary(10_000);
        assert_eq!(fire_at_ms(&summary), Some(280_000));
        assert_eq!(request_context_tokens(&summary), Some(200_600));
        assert!(eligible_cache(&summary, true, MIN_CONTEXT_TOKENS));
        assert!(!eligible_cache(
            &ledger.summary(310_001),
            true,
            MIN_CONTEXT_TOKENS
        ));
        summary.expires_at = Some(310_001);
        assert_eq!(fire_at_ms(&summary), None);
    }

    #[test]
    fn one_hour_fire_target_is_based_on_cache_activity_not_request_anchor() {
        let mut ledger = PromptCacheLedger::new();
        ledger.record(RequestFacts {
            at_ms: 10_000,
            input_tokens: 200_001,
            cache_read_tokens: 0,
            cache_creation_tokens: 1,
            ttl: cost::prompt_cache_ledger::CacheTtl::OneHour,
        });
        let summary = ledger.summary(10_000);
        assert_eq!(fire_at_ms(&summary), Some(10_000 + 3_600_000 * 9 / 10));
        assert!(summary.warm);
        assert_eq!(request_context_tokens(&summary), Some(200_002));
        assert!(!eligible_cache(&summary, true, MIN_CONTEXT_TOKENS));
        assert!(eligible_cache(&summary, false, MIN_CONTEXT_TOKENS));
    }

    #[test]
    fn one_hour_fire_target_uses_ledger_activity_and_late_window_is_inclusive() {
        let mut ledger = PromptCacheLedger::new();
        ledger.record(RequestFacts {
            at_ms: 42_000,
            input_tokens: 1,
            cache_read_tokens: 0,
            cache_creation_tokens: 1,
            ttl: cost::prompt_cache_ledger::CacheTtl::OneHour,
        });
        let summary = ledger.summary(42_000);
        let target = fire_at_ms(&summary).expect("one-hour ledger has an expiry target");
        assert_eq!(target, 42_000 + ONE_HOUR_MS * 9 / 10);
        assert!(!idle_timer_is_late(target + MAX_LATE_MS, target));
        assert!(idle_timer_is_late(target + MAX_LATE_MS + 1, target));
        assert!(!idle_timer_is_late(target - 1, target));
    }

    #[test]
    fn absent_provider_status_uses_native_allowed_default_but_explicit_warnings_block() {
        assert!(rate_limit_status_allows_idle_compaction(None));
        let mut info = llm_runtime::model::rate_limit::RateLimitInfo::default();
        assert!(rate_limit_status_allows_idle_compaction(Some(info.clone())));
        info.status = Some("allowed_warning".into());
        assert!(!rate_limit_status_allows_idle_compaction(Some(
            info.clone()
        )));
        info.status = Some("rejected".into());
        assert!(!rate_limit_status_allows_idle_compaction(Some(info)));
    }

    #[tokio::test(start_paused = true)]
    async fn replacement_and_shutdown_cancel_and_join_the_previous_timer() {
        let state = IdleCompactionState::default();
        let (started_tx, mut started_rx) = tokio::sync::mpsc::unbounded_channel();
        let (stopped_tx, mut stopped_rx) = tokio::sync::mpsc::unbounded_channel();
        let first_started = started_tx.clone();
        let first_stopped = stopped_tx.clone();
        state
            .replace(move |cancel| async move {
                first_started.send(1).unwrap();
                cancel.cancelled().await;
                first_stopped.send(1).unwrap();
            })
            .await;
        assert_eq!(started_rx.recv().await, Some(1));
        state
            .replace(|cancel| async move {
                started_tx.send(2).unwrap();
                cancel.cancelled().await;
                stopped_tx.send(2).unwrap();
            })
            .await;
        assert_eq!(stopped_rx.recv().await, Some(1));
        assert_eq!(started_rx.recv().await, Some(2));
        state.shutdown_and_drain().await;
        assert_eq!(stopped_rx.recv().await, Some(2));
    }

    async fn install_timer_with_held_cleanup(
        state: &IdleCompactionState,
    ) -> (
        tokio::sync::oneshot::Receiver<()>,
        tokio::sync::oneshot::Sender<()>,
    ) {
        let (started, cleanup_started) = tokio::sync::oneshot::channel();
        let (release_cleanup, release) = tokio::sync::oneshot::channel();
        state
            .replace(move |cancel| async move {
                cancel.cancelled().await;
                started.send(()).unwrap();
                release.await.unwrap();
            })
            .await;
        (cleanup_started, release_cleanup)
    }

    #[tokio::test]
    async fn overlapping_drains_still_wait_after_the_first_waiter_is_dropped() {
        let state = IdleCompactionState::default();
        let (cleanup_started, release_cleanup) = install_timer_with_held_cleanup(&state).await;
        let mut first = Box::pin(state.shutdown_and_drain());
        assert!(futures::poll!(&mut first).is_pending());
        cleanup_started.await.unwrap();

        let mut overlapping = Box::pin(state.shutdown_and_drain());
        assert!(futures::poll!(&mut overlapping).is_pending());
        drop(first);
        let mut retry = Box::pin(state.shutdown_and_drain());
        assert!(futures::poll!(&mut retry).is_pending());

        release_cleanup.send(()).unwrap();
        tokio::join!(overlapping, retry);
    }

    #[tokio::test]
    async fn overlapping_replacements_start_only_the_latest_timer_after_cleanup() {
        let state = IdleCompactionState::default();
        let (cleanup_started, release_cleanup) = install_timer_with_held_cleanup(&state).await;
        let mut abandoned = Box::pin(state.replace(|_| std::future::ready(())));
        assert!(futures::poll!(&mut abandoned).is_pending());
        cleanup_started.await.unwrap();
        drop(abandoned);

        let (started, mut timers) = tokio::sync::mpsc::unbounded_channel();
        let first_started = started.clone();
        let mut superseded = Box::pin(state.replace(move |_| async move {
            first_started.send(1).unwrap();
        }));
        assert!(futures::poll!(&mut superseded).is_pending());
        let mut latest = Box::pin(state.replace(move |_| async move {
            started.send(2).unwrap();
        }));
        assert!(futures::poll!(&mut latest).is_pending());

        release_cleanup.send(()).unwrap();
        tokio::join!(superseded, latest);
        state.shutdown_and_drain().await;
        assert_eq!(timers.recv().await, Some(2));
        assert_eq!(timers.recv().await, None);
    }

    #[tokio::test(start_paused = true)]
    async fn fake_clock_waits_for_the_ledger_deadline_and_cancellation_suppresses_fire() {
        let state = IdleCompactionState::default();
        let (fired_tx, mut fired_rx) = tokio::sync::oneshot::channel();
        let mut ledger = PromptCacheLedger::new();
        ledger.record(RequestFacts {
            at_ms: 0,
            input_tokens: 1,
            cache_read_tokens: 0,
            cache_creation_tokens: 1,
            ttl: cost::prompt_cache_ledger::CacheTtl::OneHour,
        });
        let target = fire_at_ms(&ledger.summary(0)).expect("eligible ledger target");
        let wait = Duration::from_millis(target);
        state
            .replace(move |cancel| async move {
                tokio::select! {
                    biased;
                    () = cancel.cancelled() => return,
                    () = tokio::time::sleep(wait) => {}
                }
                let _ = fired_tx.send(());
            })
            .await;
        tokio::task::yield_now().await;
        tokio::time::advance(wait - Duration::from_millis(1)).await;
        tokio::task::yield_now().await;
        assert!(fired_rx.try_recv().is_err());
        tokio::time::advance(Duration::from_millis(1)).await;
        tokio::task::yield_now().await;
        assert_eq!(fired_rx.await, Ok(()));

        let (cancelled_tx, cancelled_rx) = tokio::sync::oneshot::channel();
        state
            .replace(move |cancel| async move {
                tokio::select! {
                    biased;
                    () = cancel.cancelled() => { let _ = cancelled_tx.send(()); }
                    () = tokio::time::sleep(wait) => panic!("cancelled idle compaction fired"),
                }
            })
            .await;
        tokio::task::yield_now().await;
        state.cancel();
        assert_eq!(cancelled_rx.await, Ok(()));
        state.shutdown_and_drain().await;
    }

    #[tokio::test]
    async fn idle_compaction_runs_auto_transition_with_one_operation_budget() {
        let summary_client = Arc::new(RecordingSummaryClient::default());
        let cache_safe_slot = Arc::new(sidequery::CacheSafeParamsSlot::new());
        let runner = Arc::new(
            sidequery::ForkedAgentRunner::new()
                .with_side_query_client(summary_client.clone(), "test-compact-model".into()),
        );
        let compactor = Arc::new(compaction::CompactionOrchestrator::with_autocompactor(
            compaction::Autocompactor::with_forked_runner(runner, cache_safe_slot.clone()),
            1_000_000,
        ));
        let orchestrator = ConversationOrchestrator::new(
            crate::OrchestratorConfig::default(),
            Arc::new(crate::test_support::MockApiClient::new(Vec::new())),
            Arc::new(tool_api::registry::ToolRegistry::new()),
            crate::test_support::noop_hook_executor(),
            Arc::new(crate::test_support::NoOpPermissionGate),
            Arc::new(crate::test_support::MockOutputStream::new()),
            Arc::new(crate::test_support::StaticMemoryProvider::empty()),
            std::env::temp_dir(),
        )
        .with_compaction(compactor)
        .with_cache_safe_slot(cache_safe_slot)
        .with_idle_compaction_enabled(true);
        let original_history = vec![
            lingxi_core::types::ConversationMessage::user(
                lingxi_core::types::MessageId::new(),
                "We need to preserve the repository decision.".into(),
            ),
            assistant_message("I will keep the decision in context."),
            lingxi_core::types::ConversationMessage::user(
                lingxi_core::types::MessageId::new(),
                "The source data lives in the local project folder.".into(),
            ),
            assistant_message("The local project folder is the source of truth."),
        ];
        orchestrator.session.lock().await.history = original_history.clone();
        // Main-turn preparation publishes the cache-safe request prefix before
        // compaction. The forked summarizer requires that same snapshot.
        orchestrator
            .seed_compact_cache_safe_params(None)
            .await
            .expect("seed the main-request cache-safe snapshot");
        assert!(orchestrator.idle_compaction_enabled);

        orchestrator
            .maybe_compact_for_idle(&CancellationToken::new())
            .await;

        let budgets = summary_client.budgets.lock().unwrap();
        assert_eq!(
            budgets.len(),
            1,
            "idle compaction must send one summary request"
        );
        assert_eq!(budgets[0].remaining(), 1);
        drop(budgets);
        let history = orchestrator.session.lock().await.history.clone();
        assert_ne!(
            history, original_history,
            "automatic compact transition applies"
        );
        assert!(history.iter().any(|message| matches!(
            message,
            lingxi_core::types::ConversationMessage::System { content, .. }
                if content.string_at("") == Some(compaction::BOUNDARY_CONTENT)
        )));
        let trigger = history.iter().find_map(|message| match message {
            lingxi_core::types::ConversationMessage::System {
                compact_metadata: Some(metadata),
                ..
            } => Some(metadata.trigger),
            _ => None,
        });
        assert_eq!(trigger, Some(lingxi_core::types::CompactTrigger::Auto));
    }

    /// The timer fires at minute 27 of an OpenAI API-key pause. Returns whether
    /// the history was compacted and which notices were shown.
    async fn fire_openai_idle_timer(choice: &str, ttl: CacheTtl) -> (bool, Vec<String>) {
        let slot = Arc::new(sidequery::CacheSafeParamsSlot::new());
        let runner = Arc::new(sidequery::ForkedAgentRunner::new().with_side_query_client(
            Arc::new(RecordingSummaryClient::default()),
            "test-compact-model".into(),
        ));
        let compactor = Arc::new(compaction::CompactionOrchestrator::with_autocompactor(
            compaction::Autocompactor::with_forked_runner(runner, slot.clone()),
            1_000_000,
        ));
        let output = Arc::new(crate::test_support::MockOutputStream::new());
        let orchestrator = ConversationOrchestrator::new(
            crate::OrchestratorConfig::default(),
            Arc::new(crate::test_support::MockApiClient::new(Vec::new())),
            Arc::new(tool_api::registry::ToolRegistry::new()),
            crate::test_support::noop_hook_executor(),
            Arc::new(crate::test_support::NoOpPermissionGate),
            output.clone(),
            Arc::new(crate::test_support::StaticMemoryProvider::empty()),
            std::env::temp_dir(),
        )
        .with_compaction(compactor)
        .with_cache_safe_slot(slot)
        .with_idle_compaction_enabled(true);
        set_choice(&orchestrator, choice);
        let original = vec![
            lingxi_core::types::ConversationMessage::user(
                lingxi_core::types::MessageId::new(),
                "Keep the repository decision.".into(),
            ),
            assistant_message("Kept."),
        ];
        let (session_id, model, model_profile) = {
            let mut session = orchestrator.session.lock().await;
            session.history = original.clone();
            (
                session.session_id,
                session.model.clone(),
                session.model_profile.clone(),
            )
        };
        orchestrator
            .seed_compact_cache_safe_params(None)
            .await
            .expect("seed the main-request cache-safe snapshot");
        let window = 27 * 60_000;
        let dispatch_ms = epoch_ms() - window - 1_000;
        orchestrator
            .current_prompt_cache_ledger()
            .await
            .ledger
            .record(RequestFacts {
                at_ms: dispatch_ms,
                input_tokens: 0,
                cache_read_tokens: 210_000,
                cache_creation_tokens: 10,
                ttl,
            });
        orchestrator
            .run_idle_compaction_if_current(
                IdleCompactionTicket {
                    session_id,
                    model,
                    model_profile,
                    request: None,
                    dispatch_ms,
                    fire_at_ms: dispatch_ms + window,
                },
                CancellationToken::new(),
            )
            .await;
        let compacted = orchestrator.session.lock().await.history != original;
        let notices = output
            .snapshot()
            .await
            .iter()
            .filter_map(|event| match event {
                lingxi_core::host::OutputEvent::SystemNotice { body, .. } => {
                    body.string_at("").map(str::to_owned)
                }
                _ => None,
            })
            .collect();
        (compacted, notices)
    }

    #[tokio::test]
    async fn opted_in_openai_pause_compacts_and_tells_the_user() {
        let (compacted, notices) =
            fire_openai_idle_timer(r#"{"idleCompaction":true}"#, CacheTtl::ThirtyMinutes).await;
        assert!(compacted);
        assert_eq!(notices.len(), 1);
        assert!(notices[0].contains("Compacted while idle"));
        for (choice, ttl) in [
            ("{}", CacheTtl::ThirtyMinutes),
            (r#"{"idleCompaction":false}"#, CacheTtl::ThirtyMinutes),
            (r#"{"idleCompaction":true}"#, CacheTtl::Unknown),
        ] {
            assert_eq!(
                fire_openai_idle_timer(choice, ttl).await,
                (false, Vec::new())
            );
        }
    }

    #[tokio::test]
    async fn cancellation_during_idle_summary_leaves_history_unapplied() {
        let (started_tx, mut started_rx) = tokio::sync::mpsc::unbounded_channel();
        let cache_safe_slot = Arc::new(sidequery::CacheSafeParamsSlot::new());
        let runner = Arc::new(sidequery::ForkedAgentRunner::new().with_side_query_client(
            Arc::new(BlockingSummaryClient {
                started: started_tx,
            }),
            "test-compact-model".into(),
        ));
        let compactor = Arc::new(compaction::CompactionOrchestrator::with_autocompactor(
            compaction::Autocompactor::with_forked_runner(runner, cache_safe_slot.clone()),
            1_000_000,
        ));
        let orchestrator = ConversationOrchestrator::new(
            crate::OrchestratorConfig::default(),
            Arc::new(crate::test_support::MockApiClient::new(Vec::new())),
            Arc::new(tool_api::registry::ToolRegistry::new()),
            crate::test_support::noop_hook_executor(),
            Arc::new(crate::test_support::NoOpPermissionGate),
            Arc::new(crate::test_support::MockOutputStream::new()),
            Arc::new(crate::test_support::StaticMemoryProvider::empty()),
            std::env::temp_dir(),
        )
        .with_compaction(compactor)
        .with_cache_safe_slot(cache_safe_slot)
        .with_idle_compaction_enabled(true);
        let original_history = vec![
            lingxi_core::types::ConversationMessage::user(
                lingxi_core::types::MessageId::new(),
                "Preserve the first user request.".into(),
            ),
            assistant_message("The first reply is settled."),
            lingxi_core::types::ConversationMessage::user(
                lingxi_core::types::MessageId::new(),
                "Preserve the second user request.".into(),
            ),
            assistant_message("The second reply is settled."),
        ];
        orchestrator.session.lock().await.history = original_history.clone();
        // Exercise the real forked summary path instead of returning early on
        // the empty slot used only while assembling this fixture.
        orchestrator
            .seed_compact_cache_safe_params(None)
            .await
            .expect("seed the main-request cache-safe snapshot");
        let cancel = CancellationToken::new();
        let compact = orchestrator.maybe_compact_for_idle(&cancel);
        tokio::pin!(compact);
        tokio::select! {
            biased;
            result = &mut compact => panic!("idle summary completed before cancellation: {result:?}"),
            started = started_rx.recv() => assert_eq!(started, Some(())),
        }
        cancel.cancel();
        compact.await;
        assert_eq!(orchestrator.session.lock().await.history, original_history);
    }

    #[tokio::test]
    async fn cancelling_blocked_idle_pre_compact_hook_releases_gate_without_applying_history() {
        let started = Arc::new(tokio::sync::Notify::new());
        let mut registry = hooks::HookRegistry::new();
        registry.register(hooks::HookDefinition {
            id: lingxi_core::types::HookId::new(),
            name: "idle-pre-compact-blocker".into(),
            events: vec![hooks::events::HookEventType::PreCompact],
            if_condition: None,
            executor: hooks::definition::HookExecutor::Builtin {
                handler_id: "idle-blocking-pre-compact".into(),
            },
            source: hooks::definition::HookSource::Settings(
                lingxi_core::types::SettingsScope::User,
            ),
            blocking: true,
            timeout: None,
            priority: 0,
            once: false,
            status_message: None,
            async_rewake: false,
            async_timeout: None,
            rewake_message: None,
            on_failure: None,
        });
        let mut hook_executor = hooks::HookExecutorImpl::new(
            Arc::new(tokio::sync::RwLock::new(registry)),
            Arc::new(UnusedIdleHookHttp),
            Arc::new(UnusedIdleHookRuntime),
        );
        hook_executor.register_builtin(Arc::new(BlockingPreCompactHandler {
            started: started.clone(),
        }));

        let summary_client = Arc::new(RecordingSummaryClient::default());
        let cache_safe_slot = Arc::new(sidequery::CacheSafeParamsSlot::new());
        let runner = Arc::new(
            sidequery::ForkedAgentRunner::new()
                .with_side_query_client(summary_client.clone(), "test-compact-model".into()),
        );
        let compactor = Arc::new(compaction::CompactionOrchestrator::with_autocompactor(
            compaction::Autocompactor::with_forked_runner(runner, cache_safe_slot.clone()),
            1_000_000,
        ));
        let orchestrator = Arc::new(
            ConversationOrchestrator::new(
                crate::OrchestratorConfig::default(),
                Arc::new(crate::test_support::MockApiClient::new(Vec::new())),
                Arc::new(tool_api::registry::ToolRegistry::new()),
                Arc::new(hook_executor),
                Arc::new(crate::test_support::NoOpPermissionGate),
                Arc::new(crate::test_support::MockOutputStream::new()),
                Arc::new(crate::test_support::StaticMemoryProvider::empty()),
                std::env::temp_dir(),
            )
            .with_compaction(compactor)
            .with_cache_safe_slot(cache_safe_slot)
            .with_idle_compaction_enabled(true),
        );
        let original_history = vec![
            lingxi_core::types::ConversationMessage::user(
                lingxi_core::types::MessageId::new(),
                "Keep the first accepted message.".into(),
            ),
            assistant_message("The first settled reply."),
            lingxi_core::types::ConversationMessage::user(
                lingxi_core::types::MessageId::new(),
                "Keep the second accepted message.".into(),
            ),
            assistant_message("The second settled reply."),
        ];
        orchestrator.session.lock().await.history = original_history.clone();

        orchestrator
            .idle_compaction
            .replace({
                let orchestrator = orchestrator.clone();
                move |cancel| async move {
                    let _turn_guard = orchestrator.turn_gate.lock().await;
                    orchestrator.maybe_compact_for_idle(&cancel).await;
                }
            })
            .await;
        tokio::time::timeout(Duration::from_secs(5), started.notified())
            .await
            .expect("idle PreCompact hook starts and blocks");

        let (admitted_tx, admitted_rx) = tokio::sync::oneshot::channel();
        let new_turn = tokio::spawn({
            let orchestrator = orchestrator.clone();
            async move {
                orchestrator.cancel_idle_compaction();
                let _turn_guard = orchestrator.turn_gate.lock().await;
                let _ = admitted_tx.send(());
            }
        });
        tokio::time::timeout(Duration::from_secs(1), admitted_rx)
            .await
            .expect("new turn acquires the gate after cancelling idle PreCompact")
            .expect("new turn admission signal is sent");
        new_turn.await.unwrap();
        orchestrator.shutdown_idle_compaction().await;

        assert_eq!(orchestrator.session.lock().await.history, original_history);
        assert!(
            summary_client.budgets.lock().unwrap().is_empty(),
            "cancelled PreCompact hook must not start the compaction callback"
        );
    }

    #[tokio::test]
    async fn cancelling_blocked_idle_session_compact_mod_releases_gate_without_applying_history() {
        let dir = tempfile::tempdir().unwrap();
        let module = dir.path().join("idle-session-compact.js");
        std::fs::write(
            &module,
            r#"export function register(on) {
              on('session.compact', async ($, event, next) => {
                if (event.instructions === 'probe') return { skip: 'worker-responsive' };
                $.ui.log('idle-session-compact-started');
                await new Promise(resolve => {
                  next.signal.addEventListener('abort', resolve, { once: true });
                });
                $.ui.log('idle-session-compact-aborted');
                return { skip: 'cancelled idle compact' };
              });
            }"#,
        )
        .unwrap();
        let host = hooks::mods::ModHost::start(None).await.unwrap();
        host.load(
            "idle-session-compact",
            dir.path(),
            &module,
            lingxi_core::types::utf16_json::Utf16JsonProjection::parse("{}")
                .expect("empty options JSON"),
        )
        .await
        .unwrap();
        let mod_host = host.clone();
        let mut registry = hooks::HookRegistry::new();
        registry.set_mod_host(host);

        let summary_client = Arc::new(RecordingSummaryClient::default());
        let cache_safe_slot = Arc::new(sidequery::CacheSafeParamsSlot::new());
        let runner = Arc::new(
            sidequery::ForkedAgentRunner::new()
                .with_side_query_client(summary_client.clone(), "test-compact-model".into()),
        );
        let compactor = Arc::new(compaction::CompactionOrchestrator::with_autocompactor(
            compaction::Autocompactor::with_forked_runner(runner, cache_safe_slot.clone()),
            1_000_000,
        ));
        let output = Arc::new(crate::test_support::MockOutputStream::new());
        let orchestrator = Arc::new(
            ConversationOrchestrator::new(
                crate::OrchestratorConfig::default(),
                Arc::new(crate::test_support::MockApiClient::new(Vec::new())),
                Arc::new(tool_api::registry::ToolRegistry::new()),
                crate::test_support::noop_hook_executor(),
                Arc::new(crate::test_support::NoOpPermissionGate),
                output.clone(),
                Arc::new(crate::test_support::StaticMemoryProvider::empty()),
                dir.path().to_path_buf(),
            )
            .with_hook_registry(Arc::new(tokio::sync::RwLock::new(registry)))
            .with_compaction(compactor)
            .with_cache_safe_slot(cache_safe_slot)
            .with_idle_compaction_enabled(true),
        );
        let original_history = vec![
            lingxi_core::types::ConversationMessage::user(
                lingxi_core::types::MessageId::new(),
                "Keep the first accepted message.".into(),
            ),
            assistant_message("The first settled reply."),
            lingxi_core::types::ConversationMessage::user(
                lingxi_core::types::MessageId::new(),
                "Keep the second accepted message.".into(),
            ),
            assistant_message("The second settled reply."),
        ];
        orchestrator.session.lock().await.history = original_history.clone();

        orchestrator
            .idle_compaction
            .replace({
                let orchestrator = orchestrator.clone();
                move |cancel| async move {
                    let _turn_guard = orchestrator.turn_gate.lock().await;
                    orchestrator.maybe_compact_for_idle(&cancel).await;
                }
            })
            .await;
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if output.snapshot().await.iter().any(|event| {
                    matches!(
                        event,
                        lingxi_core::host::OutputEvent::ModLog { plugin, text }
                            if plugin == "idle-session-compact"
                                && text.string_at("") == Some("idle-session-compact-started")
                    )
                }) {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("real session.compact Mod reaches its blocked handler");

        let (admitted_tx, admitted_rx) = tokio::sync::oneshot::channel();
        let new_turn = tokio::spawn({
            let orchestrator = orchestrator.clone();
            async move {
                orchestrator.cancel_idle_compaction();
                let _turn_guard = orchestrator.turn_gate.lock().await;
                let _ = admitted_tx.send(());
            }
        });
        tokio::time::timeout(Duration::from_secs(1), admitted_rx)
            .await
            .expect("new turn must acquire the gate promptly after cancellation")
            .expect("new turn admission signal is sent");
        new_turn.await.unwrap();
        orchestrator.shutdown_idle_compaction().await;

        assert_eq!(orchestrator.session.lock().await.history, original_history);
        assert!(
            summary_client.budgets.lock().unwrap().is_empty(),
            "a cancelled Mod must not enter the summary callback"
        );
        let probe = lingxi_core::types::utf16_json::Utf16JsonProjection::parse(
            r#"{"trigger":"probe","instructions":"probe","messages":[{"role":"user","text":"probe"}]}"#,
        )
        .expect("probe event JSON");
        let response = tokio::time::timeout(
            Duration::from_secs(1),
            mod_host.dispatch("session.compact", probe, |_| async {
                panic!("responsive probe must skip before next")
            }),
        )
        .await
        .expect("Mod worker must remain responsive after request cancellation")
        .expect("probe dispatch succeeds");
        assert_eq!(response.string_at("/skip"), Some("worker-responsive"));
    }

    fn assistant_message(text: &str) -> lingxi_core::types::ConversationMessage {
        lingxi_core::types::ConversationMessage::Assistant {
            id: lingxi_core::types::MessageId::new(),
            content: vec![lingxi_core::types::ContentBlock::Text {
                text: text.into(),
                citations: None,
            }],
            stop_reason: Some("end_turn".into()),
            resumable: None,
            per_turn_effort: None,
        }
    }

    #[derive(Default)]
    struct HeldManualPreCompactProcess {
        started: tokio::sync::Notify,
        cleanup_started: tokio::sync::Notify,
        cleanup_release: CancellationToken,
        cleaned: std::sync::atomic::AtomicBool,
    }

    #[async_trait]
    impl lingxi_core::host::ProcessRunner for HeldManualPreCompactProcess {
        fn is_available(&self) -> bool {
            true
        }

        async fn run(
            &self,
            command: &lingxi_core::host::SandboxedCommand,
        ) -> Result<mobile_linux_api::ProcessOutput, mobile_linux_api::ProcessError> {
            assert!(command
                .process_owner()
                .is_some_and(|owner| owner.starts_with("manual-compact:")));
            self.started.notify_one();
            std::future::pending().await
        }

        async fn spawn_background(
            &self,
            _: &lingxi_core::host::SandboxedCommand,
        ) -> Result<lingxi_core::host::ProcessHandle, mobile_linux_api::ProcessError> {
            Err(mobile_linux_api::ProcessError::Unsupported)
        }

        async fn kill(
            &self,
            _: &lingxi_core::host::ProcessHandle,
        ) -> Result<(), mobile_linux_api::ProcessError> {
            Ok(())
        }

        async fn kill_owner_processes(&self, owner: &str) -> Vec<u32> {
            assert!(owner.starts_with("manual-compact:"));
            self.cleanup_started.notify_one();
            self.cleanup_release.cancelled().await;
            self.cleaned
                .store(true, std::sync::atomic::Ordering::Release);
            vec![73]
        }
    }

    #[tokio::test]
    async fn manual_and_selector_cancel_active_precompact_and_wait_for_owned_cleanup() {
        for selector in [false, true] {
            let process = Arc::new(HeldManualPreCompactProcess::default());
            let mut registry = hooks::HookRegistry::new();
            registry.register(hooks::HookDefinition {
                id: lingxi_core::types::HookId::new(),
                name: "manual-owned-precompact".into(),
                events: vec![hooks::events::HookEventType::PreCompact],
                if_condition: None,
                executor: hooks::definition::HookExecutor::Command {
                    command: "owned-precompact-fixture".into(),
                    args: vec!["run".into()],
                    env: Default::default(),
                    cwd: None,
                    shell: None,
                },
                source: hooks::HookSource::Settings(lingxi_core::types::SettingsScope::User),
                blocking: true,
                timeout: None,
                priority: 0,
                once: false,
                status_message: None,
                async_rewake: false,
                async_timeout: None,
                rewake_message: None,
                on_failure: None,
            });
            let hook_executor = hooks::HookExecutorImpl::new(
                Arc::new(tokio::sync::RwLock::new(registry)),
                Arc::new(UnusedIdleHookHttp),
                Arc::new(UnusedIdleHookRuntime),
            )
            .with_process_runner(
                process.clone(),
                Arc::new(tool_api::test_support::BypassSandbox),
            );
            let summary_client = Arc::new(RecordingSummaryClient::default());
            let slot = Arc::new(sidequery::CacheSafeParamsSlot::new());
            let runner = Arc::new(
                sidequery::ForkedAgentRunner::new()
                    .with_side_query_client(summary_client.clone(), "test-compact-model".into()),
            );
            let compactor = Arc::new(compaction::CompactionOrchestrator::with_autocompactor(
                compaction::Autocompactor::with_forked_runner(runner, slot.clone()),
                1_000_000,
            ));
            let orchestrator = ConversationOrchestrator::new(
                crate::OrchestratorConfig::default(),
                Arc::new(crate::test_support::MockApiClient::new(Vec::new())),
                Arc::new(tool_api::ToolRegistry::new()),
                Arc::new(hook_executor),
                Arc::new(crate::test_support::NoOpPermissionGate),
                Arc::new(crate::test_support::MockOutputStream::new()),
                Arc::new(crate::test_support::StaticMemoryProvider::empty()),
                std::env::temp_dir(),
            )
            .with_compaction(compactor)
            .with_cache_safe_slot(slot);
            let selected = lingxi_core::types::MessageId::new();
            let original = vec![
                lingxi_core::types::ConversationMessage::user(
                    selected,
                    "first accepted question".into(),
                ),
                assistant_message("first accepted answer"),
                lingxi_core::types::ConversationMessage::user(
                    lingxi_core::types::MessageId::new(),
                    "second question".into(),
                ),
                assistant_message("second accepted answer"),
            ];
            orchestrator.session.lock().await.history = original.clone();
            let cancel = CancellationToken::new();
            // The selector consumes the canonical MessageId string used by
            // picker rows, rather than the bare durable JSONL UUID.
            let selected_uuid = selected.to_string();
            let compact = async {
                if selector {
                    orchestrator
                        .summarize_at(
                            &selected_uuid,
                            None,
                            compaction::prompt::SummarizeDirection::From,
                            cancel.clone(),
                        )
                        .await
                } else {
                    orchestrator.force_compact_with_cancel(cancel.clone()).await
                }
            };
            tokio::pin!(compact);
            tokio::time::timeout(Duration::from_secs(5), async {
                tokio::select! {
                    result = &mut compact => panic!("compact finished before PreCompact cancellation: {result:?}"),
                    () = process.started.notified() => {}
                }
            }).await.expect("active command PreCompact starts");
            cancel.cancel();
            tokio::time::timeout(Duration::from_secs(5), async {
                tokio::select! {
                    result = &mut compact => panic!("compact released its owner before cleanup: {result:?}"),
                    () = process.cleanup_started.notified() => {}
                }
            }).await.expect("cancellation signals the captured hook child owner");
            assert!(
                orchestrator.turn_gate.try_lock().is_err(),
                "cleanup still owns the turn gate"
            );
            assert!(!process.cleaned.load(std::sync::atomic::Ordering::Acquire));
            process.cleanup_release.cancel();
            let result = tokio::time::timeout(Duration::from_secs(5), compact)
                .await
                .expect("cancelled PreCompact settles after child cleanup");
            assert!(
                matches!(result, Err(lingxi_core::host::HandleError::ActionFailed(reason)) if reason == "Compaction canceled.")
            );
            assert!(process.cleaned.load(std::sync::atomic::Ordering::Acquire));
            assert!(orchestrator.turn_gate.try_lock().is_ok());
            assert_eq!(orchestrator.session.lock().await.history, original);
            assert!(
                summary_client.budgets.lock().unwrap().is_empty(),
                "cancelled hook must not start a summary request"
            );
        }
    }
}
