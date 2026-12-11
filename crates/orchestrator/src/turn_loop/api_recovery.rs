use super::tool_results::persist_keep_recent_clears;
use crate::conversation::{
    ConversationOrchestrator, SessionCompactCore, SessionCompactCoreOutput, SessionCompactDecision,
};
use crate::error::OrchestratorError;
use hooks::attachment::HookPublicationGuard;
use lingxi_core::types::{ConversationMessage, MessageId};
use llm_runtime::{HistoryResponse, LlmError};
use std::sync::Arc;

/// Apply the native request-parameter envelope at the model-input boundary.
pub(crate) fn apply_context_hint_params(
    request: &mut llm_runtime::MessagesCreateRequest,
    params: compaction::context_hint::ContextHintRequestParams,
) {
    request.opts.context_hint_beta = !params.beta.is_empty();
    request.opts.context_hint = params
        .body
        .and_then(|body| body.get("context_hint").cloned());
}

/// The current native producer carries these controls independently: a hint
/// offer does not replace an output escalation or configured model fallback.
/// Native 2.1.287 `src_185762130.js` computes the cap at bytes 2089737..2089841,
/// builds hint params at 2092426..2092502, and combines both at 2094773..2095445.
/// Retry inputs retain fallback and overload state at 2120624..2120989 and
/// 2127356..2127797. The byte ranges are half-open.
pub(crate) fn apply_main_request_options(
    request: &mut llm_runtime::MessagesCreateRequest,
    max_tokens_override: Option<u32>,
    hint_params: Option<compaction::context_hint::ContextHintRequestParams>,
    fallback_models: Option<&str>,
) {
    request.opts.max_output_tokens = max_tokens_override;
    if let Some(params) = hint_params {
        apply_context_hint_params(request, params);
    }
    request.opts.fallback = fallback_models
        .map(llm_runtime::FallbackPolicy::from_models_csv)
        .unwrap_or(llm_runtime::FallbackPolicy::Disabled);
}

/// Outcome of [`call_api_with_ptl_recovery`]: either a successful
/// `HistoryResponse`, or a signal that the prompt-too-long reactive recovery
/// (Batch 5) was exhausted and the turn should end with the byte-exact
/// [`PROMPT_TOO_LONG_ERROR_MESSAGE`].
pub(crate) enum PtlCallOutcome {
    /// The API call (or a retry after truncation/compaction) succeeded.
    Response {
        response: Box<HistoryResponse>,
        /// The exact successful physical request's messages. Recovery can
        /// rewrite or compact them; tools must not reread later session state.
        request_history: Vec<ConversationMessage>,
    },
    /// The PTL retry budget + reactive-compact fallback were all exhausted.
    /// End the turn with terminal reason `"prompt_too_long"` (the REACTIVE
    /// exhaustion path, `query.ts:1175`).
    PromptTooLong,
    /// The PROACTIVE blocking-limit preempt fired: the prompt was already at
    /// the hard blocking limit (`token_usage >= effective_window −
    /// MANUAL_COMPACT_BUFFER_TOKENS`) BEFORE the call, so the turn ends with
    /// the DISTINCT terminal reason `"blocking_limit"` — not the reactive
    /// `"prompt_too_long"`. The binary keeps these two terminals separate
    /// (`bin/claude.exe` offset ~208021400: the proactive arm returns
    /// `{reason:"blocking_limit"}` while the reactive arm returns
    /// `{reason:"prompt_too_long"}`; the terminal-reason enum lists both).
    BlockingLimit,
    /// #54: the rapid-refill (thrashing) breaker tripped on the reactive PTL
    /// path — re-compacting cannot help, so surface the byte-exact thrashing
    /// message and end the turn with `reason:"rapid_refill_breaker"`
    /// (`bin/claude.exe` offset 202942256).
    RapidRefillBreaker,
    /// Child caller cancelled a provider request before it completed.
    Cancelled,
}

fn context_recovery_exhausted(
    input_budget_error: Option<LlmError>,
) -> Result<PtlCallOutcome, OrchestratorError> {
    match input_budget_error {
        Some(error) => Err(error.into()),
        None => Ok(PtlCallOutcome::PromptTooLong),
    }
}

/// Recover a rejected main request, or handle a prompt-too-long result from
/// the initial batched request.
///
/// TS refs: `query.ts:628-648` (blocking-limit preempt),
/// Claude Code 2.1.261 retries context-collapse projections first, then makes
/// one reactive compaction attempt against the unchanged conversation. The
/// summary call moves complete trailing API rounds out of its request on PTL;
/// only a successful summary commits a replacement history. An unwired or
/// failed compactor surfaces `PromptTooLong` without deleting prior messages.
pub(crate) async fn call_api_with_ptl_recovery(
    orch: &ConversationOrchestrator,
    system: Option<&lingxi_llm_client::providers::anthropic::system_prompt::SystemPromptInput>,
    skip_global_cache_for_system_prompt: bool,
    model: &str,
    profile: Option<&str>,
    mut history_snapshot: Vec<ConversationMessage>,
    outgoing_history_rewriter: Option<Arc<dyn crate::conversation::OutgoingHistoryRewriter>>,
    tools: Vec<lingxi_core::host::SourceToolWireDefinition>,
    max_tokens_override: Option<u32>,
    // This step's transient deferred-tool delta. Like the date-change reminder,
    // it must be reattached when a retry rebuilds from raw session history.
    deferred_tools_reminder: Option<ConversationMessage>,
    // This step's transient `date_change` reminder (first on desktop, directly
    // after the fixed runtime snapshot on mobile). Retry/fallback paths rebuild
    // from raw `session.history`, so it is reattached there too.
    date_change_reminder: Option<ConversationMessage>,
    // This step's per-turn transient reminders (skill listing, conditional
    // rules, nested memory, diagnostics, …), already appended to
    // `history_snapshot`. Computing them ADVANCES session state — sent-sets,
    // delta trackers, consume-once drains — so they can never be recomputed for
    // a retry; recomputing returns `None` and the reminder is lost for the rest
    // of the session. Re-appended below wherever the request is rebuilt from
    // raw `session.history`.
    mut turn_reminders: Vec<ConversationMessage>,
    tool_result_reminder_suffixes: Vec<llm_runtime::convert::AnthropicToolResultReminderSuffix>,
    guarded_async_hook_reminders: &mut Vec<(MessageId, Arc<dyn HookPublicationGuard>)>,
    context_announcements: &crate::conversation::PreparedContextAnnouncements,
    // Exact originating-session accounting authority captured before the
    // first provider dispatch. Explicit recovery calls reuse it rather than
    // resolving whichever session happens to be active later.
    cost_scope: Option<&cost::CostSessionScope>,
    // The main request's once-captured Native policy context. Every PTL retry
    // reuses this exact projection instead of re-running host filesystem/git
    // producers during recovery.
    native_anthropic_request_context: Option<lingxi_llm_client::NativeAnthropicRequestContext>,
    side_cancel: Option<&tokio_util::sync::CancellationToken>,
    // The exact source captured by the physical request's owner. Recovery
    // retains it without reconstructing a Native selection from a model name.
    model_source: Option<lingxi_core::types::utf16_json::Utf16JsonProjection>,
    prior_context_error: Option<LlmError>,
) -> Result<PtlCallOutcome, OrchestratorError> {
    let request_dispatch_observer = orch.turn_request_dispatch_observer();
    macro_rules! side_request {
        ($request:expr) => {{
            orch.ensure_transcript_rewrite_resolved()?;
            if let Some(cancel) = side_cancel.filter(|_| orch.side_chat) {
                tokio::select! {
                    biased;
                    () = cancel.cancelled() => return Ok(PtlCallOutcome::Cancelled),
                    response = $request => response,
                }
            } else {
                $request.await
            }
        }};
    }
    crate::prompt::async_hook_response::retain_current_async_hook_reminders(
        &mut history_snapshot,
        &mut turn_reminders,
        guarded_async_hook_reminders,
    );
    orch.sync_thinking_signature_strip_flag_to_api().await;
    // A first request after resume may overflow before any successful call
    // has populated the summary fork's cache-safe slot.
    orch.save_cache_safe_params_for_request(
        system,
        model,
        &tools,
        &history_snapshot,
        context_announcements.inline_context.as_ref(),
    )
    .await?;
    let tools =
        llm_runtime::convert::to_tool_declarations(tools).map_err(OrchestratorError::ApiCall)?;
    // SC-04: the compaction-failure detail is per-CALL state (the oracle reads
    // it off THIS iteration's `precomputeOutcome`), so clear any leftover before
    // the preempt — a failure recorded for an earlier call must never colour
    // this call's prompt-too-long surface.
    orch.compaction_runtime
        .compaction_tracking
        .lock()
        .await
        .last_compact_failure_detail = None;

    crate::prompt::async_hook_response::retain_current_async_hook_reminders(
        &mut history_snapshot,
        &mut turn_reminders,
        guarded_async_hook_reminders,
    );

    // (1) Blocking-limit preempt. Context collapse bypasses this proactive
    // guard so a real overflow can first drain its staged summaries. When the
    // feature is off, `is_at_blocking_limit` is
    // `token_usage >= effective_window − MANUAL_COMPACT_BUFFER_TOKENS`
    // (`autoCompact.ts` `calculateTokenWarningState`). `auto_compact_enabled`
    // is `true` to mirror the always-on default of this port (no GrowthBook).
    let estimate = orch
        .current_live_context_usage_for_route(&history_snapshot, model, profile)
        .await;
    let active_betas = orch.api.active_betas();
    let (auto_compact_enabled, settings_window) = orch.auto_compact_settings_for(model, profile);
    // With an enabled compactor, reuse the streaming request's context
    // rejection and compact before dispatching another generation request.
    let prior_context_error = prior_context_error
        .filter(|_| auto_compact_enabled && orch.compaction_runtime.compaction.is_some());
    let warning = orch
        .api
        .compact_warning(
            estimate,
            model,
            profile,
            settings_window,
            auto_compact_enabled,
        )
        .unwrap_or_else(|error| {
            tracing::warn!(%error, "context pressure is unavailable");
            compaction::thresholds::warning_for_input_budget(estimate, None)
        });

    // SC-06: the one-shot unknown-model auto-compact notice (`Pk0`
    // @306646044). Upstream emits it from the REPL launcher (@306693668) as
    // `cz(<notice>)` when interactive, or `T("[autocompact] <notice>",
    // {level:"warn"})` when the output is json/stream-json or the session kind
    // is `bg`. The port emits it HERE, on the first window resolution of the
    // session, because LingXi's model registry is populated at catalog-assembly
    // time — i.e. AFTER the launcher — so at the oracle's emit point every
    // third-party model still looks unrecognized. `_once` latches it, so this
    // costs one relaxed atomic load per turn afterwards.
    //
    // Landed on the warn log, which is the oracle's own non-interactive branch
    // verbatim; the port has no `cz`-equivalent console-notice channel for the
    // interactive branch.
    if matches!(orch.api.context_budget(model, profile), Ok(None)) {
        if let Some(notice) = compaction::thresholds::unknown_model_window_notice_once(
            model,
            &active_betas,
            settings_window,
            auto_compact_enabled,
        ) {
            tracing::warn!("[autocompact] {notice}");
        }
    }

    // Push the live context-pressure banner to the UI — the orchestrator-side
    // twin of claude-code's `<TokenWarning>` render
    // (`PromptInput/Notifications.tsx:321`), which recomputes
    // `calculateTokenWarningState` as `tokenUsage` grows. We reuse the SAME
    // `estimate` the auto-compact gate uses (claude-code's `tokenUsage`), so the
    // banner's thresholds match the gate exactly. `None` clears a previously
    // shown banner once the context drops back below the warning threshold
    // (e.g. after a compaction). Default no-op for non-interactive sinks.
    let banner = compaction::token_warning_banner(
        &warning,
        auto_compact_enabled,
        compaction::is_compact_warning_suppressed(),
        None,
    )
    .map(|b| lingxi_core::host::ContextPressureBanner {
        text: b.text,
        level: match b.color {
            compaction::TokenWarningColor::Dim => lingxi_core::host::ContextPressureLevel::Dim,
            compaction::TokenWarningColor::Warning => {
                lingxi_core::host::ContextPressureLevel::Warning
            }
            compaction::TokenWarningColor::Error => lingxi_core::host::ContextPressureLevel::Error,
        },
    });
    // Context usage as a 0-1 fraction of the model's effective context window
    // (claude-code `calculateContextPercentages(currentUsage, contextWindowSize)`),
    // emitted every turn — even when no warning banner shows — so the custom
    // statusline's `context_window.used_percentage` is always live. Reuses the
    // SAME `estimate` and active request betas as the banner/auto-compact gate.
    let context_window = orch.api.input_context_budget(model, profile).unwrap_or(0);
    let used_fraction = if context_window == 0 {
        0.0
    } else {
        (estimate as f64 / context_window as f64) as f32
    };
    orch.output
        .emit_context_pressure(banner, used_fraction, estimate, context_window)
        .await;

    if prior_context_error.is_none()
        && warning.is_at_blocking_limit
        && !compaction::is_context_collapse_enabled()
    {
        tracing::warn!(
            estimate,
            model,
            "prompt at blocking limit — preempting before API call"
        );
        // PROACTIVE preempt ⇒ terminal reason `"blocking_limit"` (distinct from
        // the reactive-exhausted `PromptTooLong` returned at the tail). No
        // request is issued, so the `date_change` reminder stays UNCOMMITTED and
        // the next step re-emits it.
        return Ok(PtlCallOutcome::BlockingLimit);
    }
    // Context-hint negotiation (oracle `e1y`): offer the server a compact we
    // could perform, and act on a 422/424 asking us to. `None` unless BOTH the
    // route allows first-party betas and the controller's own env gate is on —
    // and the latter is off by default because the oracle's server-delivered
    // `tengu_hazel_osprey` is false. So this is inert on every ordinary turn.
    //
    // `repl_main_thread` is this driver by definition: `call_api_with_ptl_recovery`
    // is the MAIN turn's API seam. Subagents and side queries run their own
    // paths and never reach here, which is what the oracle's querySource prefix
    // check expresses.
    let mut hint_controller = compaction::context_hint::create_context_hint_controller(
        orch.config.include_first_party_betas,
        "repl_main_thread",
    );

    if let Some(scope) = cost_scope {
        scope.preflight().await.map_err(|error| {
            OrchestratorError::Internal(format!("cost durability preflight failed: {error}"))
        })?;
    }
    let mut output_observation = orch.capture_main_output().await?;
    crate::prompt::async_hook_response::retain_current_async_hook_reminders(
        &mut history_snapshot,
        &mut turn_reminders,
        guarded_async_hook_reminders,
    );
    let hint_params = hint_controller
        .as_mut()
        .and_then(|controller| controller.build_request_params(&history_snapshot));
    let mut request = llm_runtime::MessagesCreateRequest::new(
        model,
        profile,
        system.cloned(),
        history_snapshot,
        tools.clone(),
    );
    request.opts.native_anthropic_request_context = native_anthropic_request_context.clone();
    request.opts.model_source = model_source.clone();
    request.opts.request_dispatch_observer = request_dispatch_observer.clone();
    request.opts.skip_global_cache_for_system_prompt = skip_global_cache_for_system_prompt;
    request.opts.tool_result_reminder_suffixes = tool_result_reminder_suffixes;
    request.opts.query_source =
        Some(crate::config::sanitize_query_source(&orch.config.query_source).to_string());
    apply_main_request_options(
        &mut request,
        max_tokens_override,
        hint_params,
        orch.config.fallback_model.as_deref(),
    );
    crate::prompt::async_hook_response::retain_current_async_hook_reminders(
        &mut request.messages,
        &mut turn_reminders,
        guarded_async_hook_reminders,
    );
    request.opts.typed_attachment_ids = orch.typed_attachment_ids_for_snapshot(&request.messages);
    request.opts.task_deliveries = orch.task_deliveries_for_snapshot(&request.messages).await;
    request.opts.scalar_user_content_ids = orch
        .session
        .lock()
        .await
        .native_request_history
        .scalar_user_content_ids
        .clone();
    request.opts.request_dispatch_admission = orch.main_request_dispatch_admission(
        &request.messages,
        guarded_async_hook_reminders,
        side_cancel,
    );
    let request_history = request.messages.clone();
    let first = match prior_context_error {
        Some(error) => Err(error),
        None => {
            let result = side_request!(
                orch.scope_main_request(crate::native_computer::call_model(orch, request))
            );
            orch.record_native_afk_beta_rejection_if_any();
            result
        }
    };

    // An assembled request can cross its local soft budget before the
    // history-only proactive estimate reaches the compaction threshold. Give
    // that case the same summary-preserving rescue as provider overflow,
    // without presenting its estimated count as an exact provider token gap.
    let mut input_budget_error = None;
    let token_gap: u64 = match first {
        Ok(resp) => {
            if let Some(observation) = &mut output_observation {
                observation.observe(&resp.usage);
                let _ = observation.finish();
            }
            return Ok(PtlCallOutcome::Response {
                response: Box::new(resp),
                request_history,
            });
        }
        Err(error) if !error.allows_automatic_replay() => return Err(error.into()),
        Err(error) if error.context_recovery_token_gap().is_some() => {
            let gap = error.context_recovery_token_gap().expect("context failure");
            if matches!(
                error.classification_source(),
                LlmError::InputBudgetExceeded { .. }
            ) {
                input_budget_error = Some(error);
            }
            gap
        }
        Err(other) => {
            // Context-hint error half (oracle `onRequestError`). A 422/424 is
            // the server asking for the compact we offered: apply the edits and
            // re-issue ONCE. Every other outcome (beta unsupported, 409, 529)
            // falls through to the normal error return, exactly as the oracle
            // does — those branches edit nothing.
            //
            // The status is recoverable because the decoder writes it into the
            // message (`providers::api_error_message`); before that, a 422 and a
            // 400 were the same `LlmError`.
            if let Some(c) = hint_controller.as_mut() {
                let facts = compaction::context_hint::HttpErrorFacts::from_error(&other);
                // Re-snapshot rather than clone the history up front: the
                // snapshot was moved into the call, and every other recovery
                // path here rebuilds the same way.
                let raw_history = {
                    let s = orch.session.lock().await;
                    s.model_context_history()
                };
                // CMP-2 / TL-6: write the about-to-be-cleared tool results to
                // the session's `tool-results/` directory FIRST, so the clear
                // leaves the model a file it can `Read` instead of only
                // "[Old tool result content cleared]". Upstream's `Sir` awaits
                // `persist` per candidate and hands `lCt` the resulting map;
                // this is that map, built ahead of the (sync) controller call.
                //
                // Gated on `is_hint_reject`, because every OTHER error outcome
                // clears nothing — persisting there would write files for
                // results that stay in the conversation.
                let persisted_clears = if compaction::context_hint::is_hint_reject(&facts) {
                    persist_keep_recent_clears(orch, &raw_history).await
                } else {
                    std::collections::HashMap::new()
                };
                if let compaction::context_hint::HintErrorOutcome::Reject(edits, _event) =
                    c.on_request_error_with_persisted(&facts, raw_history, &persisted_clears)
                {
                    let retry_raw = edits.messages.clone();
                    {
                        let mut s = orch.session.lock().await;
                        s.replace_model_context_history(edits.messages.clone());
                    }
                    orch.expect_prompt_cache_rebuild().await;
                    let mut retry = orch
                        .rewrite_outgoing_history(retry_raw, outgoing_history_rewriter.as_ref())
                        .await?;
                    orch.reattach_outgoing_context(
                        &mut retry,
                        deferred_tools_reminder.as_ref(),
                        date_change_reminder.as_ref(),
                        &mut turn_reminders,
                        guarded_async_hook_reminders,
                        context_announcements,
                        false,
                    )
                    .await;
                    if let Some(scope) = cost_scope {
                        scope.preflight().await.map_err(|error| {
                            OrchestratorError::Internal(format!(
                                "cost durability preflight failed: {error}"
                            ))
                        })?;
                    }
                    crate::prompt::async_hook_response::retain_current_async_hook_reminders(
                        &mut retry,
                        &mut turn_reminders,
                        guarded_async_hook_reminders,
                    );
                    let retry_hint_params = c.build_request_params(&retry);
                    let mut request = llm_runtime::MessagesCreateRequest::new(
                        model,
                        profile,
                        system.cloned(),
                        retry,
                        tools.clone(),
                    );
                    request.opts.native_anthropic_request_context =
                        native_anthropic_request_context.clone();
                    request.opts.model_source = model_source.clone();
                    request.opts.request_dispatch_observer = request_dispatch_observer.clone();
                    request.opts.skip_global_cache_for_system_prompt =
                        skip_global_cache_for_system_prompt;
                    request.opts.query_source = Some(
                        crate::config::sanitize_query_source(&orch.config.query_source).to_string(),
                    );
                    apply_main_request_options(
                        &mut request,
                        max_tokens_override,
                        retry_hint_params,
                        orch.config.fallback_model.as_deref(),
                    );
                    crate::prompt::async_hook_response::retain_current_async_hook_reminders(
                        &mut request.messages,
                        &mut turn_reminders,
                        guarded_async_hook_reminders,
                    );
                    request.opts.typed_attachment_ids =
                        orch.typed_attachment_ids_for_snapshot(&request.messages);
                    request.opts.task_deliveries =
                        orch.task_deliveries_for_snapshot(&request.messages).await;
                    request.opts.scalar_user_content_ids = orch
                        .session
                        .lock()
                        .await
                        .native_request_history
                        .scalar_user_content_ids
                        .clone();
                    request.opts.request_dispatch_admission = orch.main_request_dispatch_admission(
                        &request.messages,
                        guarded_async_hook_reminders,
                        side_cancel,
                    );
                    let request_history = request.messages.clone();
                    let retry_result =
                        side_request!(orch
                            .scope_main_request(crate::native_computer::call_model(orch, request)));
                    orch.record_native_afk_beta_rejection_if_any();
                    return match retry_result {
                        Ok(resp) => {
                            if let Some(observation) = &mut output_observation {
                                observation.observe(&resp.usage);
                                let _ = observation.finish();
                            }
                            Ok(PtlCallOutcome::Response {
                                response: Box::new(resp),
                                request_history,
                            })
                        }
                        Err(e) => Err(e.into()),
                    };
                }
            }
            return Err(other.into());
        }
    };

    // Context-collapse overflow recovery: drain every already-summarized staged
    // span, persist the resulting append-only commits + last-wins snapshot, and
    // retry once with the read-time projection before reactive compaction.
    // A second overflow falls through to
    // the established recovery chain; the staged queue is now empty, so the
    // drain is naturally one-shot.
    if compaction::is_context_collapse_enabled() {
        if let Some(compactor) = orch.compaction_runtime.compaction.as_ref() {
            let raw_history = {
                let session = orch.session.lock().await;
                session.model_context_history()
            };
            let drained = compactor
                .context_collapse
                .recover_from_overflow(raw_history.clone());
            if !drained.commits.is_empty() {
                orch.persist_context_collapse_drain(&drained).await;
                let mut retry = orch
                    .rewrite_outgoing_history(raw_history, outgoing_history_rewriter.as_ref())
                    .await?;
                orch.reattach_outgoing_context(
                    &mut retry,
                    deferred_tools_reminder.as_ref(),
                    date_change_reminder.as_ref(),
                    &mut turn_reminders,
                    guarded_async_hook_reminders,
                    context_announcements,
                    false,
                )
                .await;
                if let Some(scope) = cost_scope {
                    scope.preflight().await.map_err(|error| {
                        OrchestratorError::Internal(format!(
                            "cost durability preflight failed: {error}"
                        ))
                    })?;
                }
                crate::prompt::async_hook_response::retain_current_async_hook_reminders(
                    &mut retry,
                    &mut turn_reminders,
                    guarded_async_hook_reminders,
                );
                let retry_hint_params = hint_controller
                    .as_mut()
                    .and_then(|controller| controller.build_request_params(&retry));
                let mut request = llm_runtime::MessagesCreateRequest::new(
                    model,
                    profile,
                    system.cloned(),
                    retry,
                    tools.clone(),
                );
                request.opts.native_anthropic_request_context =
                    native_anthropic_request_context.clone();
                request.opts.model_source = model_source.clone();
                request.opts.request_dispatch_observer = request_dispatch_observer.clone();
                request.opts.query_source = Some(
                    crate::config::sanitize_query_source(&orch.config.query_source).to_string(),
                );
                apply_main_request_options(
                    &mut request,
                    max_tokens_override,
                    retry_hint_params,
                    orch.config.fallback_model.as_deref(),
                );
                crate::prompt::async_hook_response::retain_current_async_hook_reminders(
                    &mut request.messages,
                    &mut turn_reminders,
                    guarded_async_hook_reminders,
                );
                request.opts.typed_attachment_ids =
                    orch.typed_attachment_ids_for_snapshot(&request.messages);
                request.opts.task_deliveries =
                    orch.task_deliveries_for_snapshot(&request.messages).await;
                request.opts.scalar_user_content_ids = orch
                    .session
                    .lock()
                    .await
                    .native_request_history
                    .scalar_user_content_ids
                    .clone();
                request.opts.request_dispatch_admission = orch.main_request_dispatch_admission(
                    &request.messages,
                    guarded_async_hook_reminders,
                    side_cancel,
                );
                let request_history = request.messages.clone();
                let retry_result = side_request!(
                    orch.scope_main_request(crate::native_computer::call_model(orch, request))
                );
                orch.record_native_afk_beta_rejection_if_any();
                match retry_result {
                    Ok(resp) => {
                        if let Some(observation) = &mut output_observation {
                            observation.observe(&resp.usage);
                            let _ = observation.finish();
                        }
                        return Ok(PtlCallOutcome::Response {
                            response: Box::new(resp),
                            request_history,
                        });
                    }
                    Err(error)
                        if error.allows_automatic_replay()
                            && error.context_recovery_token_gap().is_some() =>
                    {
                        if matches!(
                            error.classification_source(),
                            LlmError::InputBudgetExceeded { .. }
                        ) {
                            input_budget_error = Some(error);
                        }
                    }
                    Err(other) => return Err(other.into()),
                }
            }
        }
    }

    // A provider overflow is recovered by summarizing a prefix and preserving
    // its recent rounds. Never delete live history before that summary succeeds.
    // (4) Reactive-compact fallback: one full compact, then retry once more.
    if let Some(compactor) = orch
        .compaction_runtime
        .compaction
        .clone()
        .filter(|_| auto_compact_enabled)
    {
        let snapshot = orch.session.lock().await.model_context_history();
        let original_snapshot = snapshot.clone();
        // hooks compaction lifecycle: PreCompact fires before the reactive
        // summary pass. The reactive 413/PTL fallback is part of the automatic
        // recovery pipeline, so the trigger is `auto` (TS treats reactive
        // overflow recovery as a non-manual compact). TS reactive arm: a
        // blocking PreCompact hook logs `Reactive compact blocked by PreCompact
        // hook: <blockedBy>` and aborts recovery — with no compaction the prompt
        // is still over the limit, so we surface the prompt-too-long outcome
        // (the same value this fn falls through to).
        match input_budget_error
            .as_ref()
            .map(LlmError::classification_source)
        {
            Some(LlmError::InputBudgetExceeded {
                input_tokens,
                budget,
                estimated,
            }) => {
                tracing::info!(
                    model,
                    profile,
                    trigger = "input_budget",
                    input_tokens,
                    budget,
                    estimated,
                    "automatic compaction triggered"
                );
            }
            _ => tracing::info!(
                model,
                profile,
                trigger = "context_overflow",
                token_gap,
                "automatic compaction triggered"
            ),
        }
        let compact_started = std::time::Instant::now();
        orch.output.emit_compaction_started().await;
        let pre_compact = orch.fire_pre_compact("auto", None).await;
        if let Some(detail) = pre_compact.blocked_by {
            let detail = String::from_utf16_lossy(
                &detail
                    .string_units("")
                    .expect("PreCompact block reason is a source string"),
            );
            tracing::warn!("Reactive compact blocked by PreCompact hook: {detail}");
            orch.output
                .emit_compaction_finished(Some(&format!(
                    "Compaction blocked by PreCompact hook: {detail}"
                )))
                .await;
            return context_recovery_exhausted(input_budget_error);
        }
        // Cost preflight precedes any core call. The Mod may skip without
        // calling next(e); only the callback below starts the summarizer.
        let _reactive_cost_scope = orch.compaction_cost_scope().await.map_err(|error| {
            OrchestratorError::Internal(format!(
                "reactive compaction cost preflight failed: {error}"
            ))
        })?;
        let tracking = Arc::new(tokio::sync::Mutex::new(
            orch.compaction_runtime
                .compaction_tracking
                .lock()
                .await
                .clone(),
        ));
        let core_error = Arc::new(tokio::sync::Mutex::new(None));
        let compact_for_core = compactor.clone();
        let tracking_for_core = tracking.clone();
        let error_for_core = core_error.clone();
        let phase_output = orch.output.clone();
        let side_token = side_cancel.filter(|_| orch.side_chat).cloned();
        let usage_metadata = orch.session.lock().await.native_request_history.clone();
        let core: SessionCompactCore = Arc::new(move |source_messages, instructions| {
            let cancel = side_token.clone();
            let compactor = compact_for_core.clone();
            let tracking = tracking_for_core.clone();
            let core_error = error_for_core.clone();
            let output = phase_output.clone();
            let tokens_before = crate::conversation::context_usage::live_context_tokens(
                &source_messages,
                &usage_metadata,
            );
            Box::pin(async move {
                output.emit_compaction_phase("summarizing").await;
                let api_started = std::time::Instant::now();
                let result = {
                    let mut tracking = tracking.lock().await;
                    let request = compactor.process_reactive_tracked(
                        source_messages.clone(),
                        &mut tracking,
                        instructions.as_ref(),
                        (token_gap > 0).then_some(token_gap),
                        Some(ConversationOrchestrator::new_compaction_api_budget()),
                    );
                    if let Some(cancel) = cancel.as_ref() {
                        tokio::select! {
                            biased;
                            () = cancel.cancelled() => return Err(hooks::mods::ModError::Native("compaction cancelled".into())),
                            result = request => result,
                        }
                    } else {
                        request.await
                    }
                };
                match result {
                    Ok(result) => Ok(SessionCompactCoreOutput::new(
                        result,
                        source_messages,
                        api_started.elapsed(),
                    )
                    .with_context_tokens(tokens_before)),
                    Err(error) => {
                        *core_error.lock().await = Some(error.clone());
                        Err(hooks::mods::ModError::Native(error.to_string()))
                    }
                }
            })
        });
        let compacted = orch
            .dispatch_session_compact_mods(
                "auto",
                snapshot,
                pre_compact.additional_instructions.as_ref(),
                core,
            )
            .await;
        if side_cancel.is_some_and(|cancel| orch.side_chat && cancel.is_cancelled()) {
            orch.output
                .emit_compaction_finished(Some("Compaction canceled."))
                .await;
            return Ok(PtlCallOutcome::Cancelled);
        }
        *orch.compaction_runtime.compaction_tracking.lock().await = tracking.lock().await.clone();
        let (compact_result, _compact_duration, source_messages) = match compacted {
            Ok(SessionCompactDecision::Continue {
                result,
                source_messages,
                api_duration,
                ..
            }) => (Ok(result), api_duration, source_messages),
            Ok(SessionCompactDecision::Skip { reason, .. }) => {
                tracing::warn!(%reason, "Reactive compact skipped by session.compact Mod");
                orch.output.emit_compaction_finished(Some(&reason)).await;
                return context_recovery_exhausted(input_budget_error);
            }
            Err(error) => {
                let error =
                    core_error.lock().await.take().unwrap_or_else(|| {
                        compaction::CompactionError::Internal(error.to_string())
                    });
                (Err(error), std::time::Duration::ZERO, original_snapshot)
            }
        };
        // A Mod may rewrite the source rows before next(e). Boundary facts
        // describe the rows that the real compactor received.
        let messages_before = u32::try_from(source_messages.len()).unwrap_or(u32::MAX);
        let bytes_before: u64 = source_messages
            .iter()
            .map(lingxi_core::types::text_byte_size)
            .sum();
        let pre_tokens_estimate = orch.current_live_context_usage_for(&source_messages).await;
        // dispatch_session_compact_mods transferred each completed core
        // response before returning to the outer middleware.
        // SC-04 (oracle `Fol`, cc-238.js @228433532): a FAILED rescue compact is
        // what upgrades the bare `Prompt is too long` into
        // `Prompt is too long · automatic compaction failed: <detail>`. Stash the
        // detail so `surface_prompt_too_long` can render the composed copy the
        // way the oracle's `ep({content:Fol(qn)??_V,…})` does; it is consumed
        // once, and cleared on entry to this fn, so it can never leak into a
        // later turn's preempt.
        if let Err(err) = &compact_result {
            orch.compaction_runtime
                .compaction_tracking
                .lock()
                .await
                .last_compact_failure_detail = Some(err.to_string());
            orch.output
                .emit_compaction_finished(Some(&err.to_string()))
                .await;
        }
        if let Ok(result) = compact_result {
            // #54 reactive rapid-refill (thrashing) breaker: if the reactive
            // compact tripped the breaker, re-compacting cannot help (a single
            // file/tool output is too large). Emit telemetry + surface the
            // byte-exact thrashing message and end the turn — mirroring the
            // binary's reactive arm (`bin/claude.exe` offset 202942256).
            if result.rapid_refill_breaker_tripped {
                let turns_since = {
                    let tracking = orch.compaction_runtime.compaction_tracking.lock().await;
                    i64::from(tracking.turn_counter)
                };
                orch.fire_rapid_refill_breaker_telemetry_reactive(
                    result.consecutive_rapid_refills,
                    turns_since,
                )
                .await;
                orch.output
                    .emit_compaction_finished(Some(compaction::RAPID_REFILL_THRASHING_MESSAGE))
                    .await;
                return Ok(PtlCallOutcome::RapidRefillBreaker);
            }
            if !result.was_compacted {
                // Close progress-aware clients even when the reactive pass was
                // skipped. This callback leaves the legacy SDK sequence intact.
                orch.output.emit_compaction_phase("skipped").await;
            }
            if result.was_compacted {
                let pending_acks = orch.pending_step_acknowledgements(&turn_reminders);
                // Apply the post-compact transition (history swap + boundary
                // marker + CompactionCompleted) via the shared helper.
                // `cancel: None` — the reactive PTL fallback has no
                // user-cancellable surface, so the apply is infallible.
                orch.apply_post_compact(
                    result,
                    compaction::CompactTrigger::Auto,
                    pre_tokens_estimate,
                    messages_before,
                    bytes_before,
                    compact_started,
                    None,
                )
                .await;
                orch.restore_step_acknowledgements(pending_acks);
                let history_raw = {
                    let s = orch.session.lock().await;
                    s.model_context_history()
                };
                let mut history = orch
                    .rewrite_outgoing_history(history_raw, outgoing_history_rewriter.as_ref())
                    .await?;
                orch.reattach_outgoing_context(
                    &mut history,
                    deferred_tools_reminder.as_ref(),
                    date_change_reminder.as_ref(),
                    &mut turn_reminders,
                    guarded_async_hook_reminders,
                    context_announcements,
                    true,
                )
                .await;
                if let Some(scope) = cost_scope {
                    scope.preflight().await.map_err(|error| {
                        OrchestratorError::Internal(format!(
                            "cost durability preflight failed: {error}"
                        ))
                    })?;
                }
                crate::prompt::async_hook_response::retain_current_async_hook_reminders(
                    &mut history,
                    &mut turn_reminders,
                    guarded_async_hook_reminders,
                );
                let retry_hint_params = hint_controller
                    .as_mut()
                    .and_then(|controller| controller.build_request_params(&history));
                let mut request = llm_runtime::MessagesCreateRequest::new(
                    model,
                    profile,
                    system.cloned(),
                    history,
                    tools,
                );
                request.opts.native_anthropic_request_context =
                    native_anthropic_request_context.clone();
                request.opts.model_source = model_source.clone();
                request.opts.request_dispatch_observer = request_dispatch_observer.clone();
                request.opts.query_source = Some(
                    crate::config::sanitize_query_source(&orch.config.query_source).to_string(),
                );
                apply_main_request_options(
                    &mut request,
                    max_tokens_override,
                    retry_hint_params,
                    orch.config.fallback_model.as_deref(),
                );
                crate::prompt::async_hook_response::retain_current_async_hook_reminders(
                    &mut request.messages,
                    &mut turn_reminders,
                    guarded_async_hook_reminders,
                );
                request.opts.typed_attachment_ids =
                    orch.typed_attachment_ids_for_snapshot(&request.messages);
                request.opts.task_deliveries =
                    orch.task_deliveries_for_snapshot(&request.messages).await;
                request.opts.scalar_user_content_ids = orch
                    .session
                    .lock()
                    .await
                    .native_request_history
                    .scalar_user_content_ids
                    .clone();
                request.opts.request_dispatch_admission = orch.main_request_dispatch_admission(
                    &request.messages,
                    guarded_async_hook_reminders,
                    side_cancel,
                );
                let request_history = request.messages.clone();
                let retry_result = side_request!(
                    orch.scope_main_request(crate::native_computer::call_model(orch, request))
                );
                orch.record_native_afk_beta_rejection_if_any();
                match retry_result {
                    Ok(resp) => {
                        if let Some(observation) = &mut output_observation {
                            observation.observe(&resp.usage);
                            let _ = observation.finish();
                        }
                        return Ok(PtlCallOutcome::Response {
                            response: Box::new(resp),
                            request_history,
                        });
                    }
                    Err(error)
                        if error.allows_automatic_replay()
                            && error.context_recovery_token_gap().is_some() =>
                    {
                        if matches!(
                            error.classification_source(),
                            LlmError::InputBudgetExceeded { .. }
                        ) {
                            input_budget_error = Some(error);
                        }
                    }
                    Err(other) => return Err(other.into()),
                }
            }
        }
    }

    // Keep a local policy failure actionable if summarization cannot help;
    // it is not evidence that the provider rejected the context.
    context_recovery_exhausted(input_budget_error)
}

#[cfg(test)]
mod scalar_user_content_tests {
    use super::*;
    use crate::test_support::{
        mock_message_response, noop_hook_executor, MockApiClient, MockOutputStream,
        NoOpPermissionGate, StaticMemoryProvider,
    };

    #[tokio::test]
    async fn ordinary_nonstream_turn_carries_restored_scalar_user_sources() {
        let api = Arc::new(MockApiClient::new(vec![mock_message_response(
            vec![llm_runtime::ContentBlock::Text {
                text: "done".into(),
                cache_control: None,
                citations: None,
            }],
            Some("end_turn"),
        )]));
        let orch = ConversationOrchestrator::into_shared(ConversationOrchestrator::new(
            crate::OrchestratorConfig::default(),
            api.clone(),
            Arc::new(tool_api::registry::ToolRegistry::new()),
            noop_hook_executor(),
            Arc::new(NoOpPermissionGate),
            Arc::new(MockOutputStream::new()),
            Arc::new(StaticMemoryProvider::empty()),
            std::env::temp_dir(),
        ));
        let scalar_id = MessageId::new();
        {
            let mut state = orch.session.lock().await;
            state
                .history
                .push(ConversationMessage::user(scalar_id, "older prompt".into()));
            state.history.push(ConversationMessage::Assistant {
                per_turn_effort: None,
                id: MessageId::new(),
                content: vec![lingxi_core::types::ContentBlock::Text {
                    text: "older response".into(),
                    citations: None,
                }],
                stop_reason: Some("end_turn".into()),
                resumable: None,
            });
            state
                .native_request_history
                .scalar_user_content_ids
                .insert(scalar_id);
        }
        orch.run_turn("next prompt").await.expect("nonstream turn");
        let requests = api.captured_requests().await;
        assert_eq!(requests.len(), 1);
        let crate::OrchestratorApiRequest::Main(request) = &requests[0] else {
            panic!("expected the ordinary main request");
        };
        assert!(request
            .messages
            .iter()
            .any(|message| message.id() == scalar_id));
        assert_eq!(
            request.opts.scalar_user_content_ids,
            std::collections::HashSet::from([scalar_id])
        );
    }
}
