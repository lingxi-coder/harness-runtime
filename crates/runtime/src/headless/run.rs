//! One-shot conversation: feed the prompt, run the orchestrator, print
//! results, exit. Also hosts the resume entrypoint.
//!
//! (M7-12) `--resume` is a three-way split routed by the pure [`resume_route`]:
//!   - `--resume <uuid>`            → [`run_resume_by_id`] (load by id).
//!   - `--resume` (no id) + TTY     → [`run_resume_iocraft`] (the iocraft
//!     Resume screen over the M5-08 loader).
//!   - `--resume` (no id) + non-TTY → [`run_resume_stdio_picker`] (the
//!     unchanged M5-08 `select_session_interactive` stdio fallback).

use crate::headless::config::HeadlessOptions as Argv;
use crate::headless::control_plane::StdioControlPlane;
use crate::headless::exit_codes;
use crate::headless::output::OutputSink;
use crate::headless::queued_commands::record_print_dispatch;
use crate::headless::stream_json::{
    build_init_params, permission_mode_str, StreamJsonInitHostMetadata, StreamJsonStream,
};
use crate::headless::stream_json_input::{
    content_to_prompt, emit_projected_frame_queued, emit_replay_ack_projected_queued,
    emit_replay_ack_queued, ControlPlaneWriter, StdinControlFrame, StdinReaderStatus, StreamInput,
};
use crate::headless::HeadlessRuntime as Runtime;
#[cfg(test)]
#[path = "run/catalog_snapshot_tests.rs"]
mod catalog_snapshot_tests;
#[cfg(test)]
#[path = "run/live_output_322_test.rs"]
mod live_output_322_tests;
use control::{
    dispatch_control_request, flag_settings_fast_mode_opt_in, model_capabilities,
    recover_orphaned_permission, resolve_fast_mode_disabled_reason, resolve_fast_mode_state,
};
#[cfg(test)]
use fusion::await_local_fusion_result_bounded;
use fusion::{
    await_local_fusion_result, fusion_result_exit_code, fusion_spawn_failure_exit_code,
    local_fusion_task_id_to_await,
};
pub(crate) use lifecycle::PrintAuxTaskGroup;
use lifecycle::{
    finish_print_branch, run_print_owned, run_print_owned_with_cleanup,
    stop_background_agents_at_budget, stop_print_tasks, wind_down_print_tasks,
};
use lingxi_core::host::{OrchestratorHandle, SlashDispatchResult};
use lingxi_core::types::utf16_json::Utf16JsonProjection;
use permission;
use serde_json::{json, Value};
use std::collections::HashSet;
use std::sync::Arc;
use suggestions::{SdkPromptSuggestions, StreamFileSuggestionIndex};
mod control;
mod fusion;
#[path = "run/initialize_commands.rs"]
mod initialize_commands;
mod lifecycle;
mod result_holding;
pub(super) mod suggestions;

/// A headless process may serve many SDK requests. Start spans at the request
/// dispatch boundary rather than around the long-lived input loop.
async fn with_request_span<T>(
    kind: &'static str,
    future: impl std::future::Future<Output = T>,
) -> T {
    telemetry::otel::with_operation_span(
        "lingxi.headless.request",
        telemetry::otel::Attributes::from([("request.kind".into(), kind.into())]),
        future,
    )
    .await
}

struct InitRoute {
    session_id: lingxi_core::types::SessionId,
    model: String,
    profile: Option<String>,
    source: Option<Utf16JsonProjection>,
}

impl InitRoute {
    async fn collect(runtime: &Runtime) -> Self {
        let handle = runtime.orchestrator.session();
        let session = handle.lock().await;
        Self {
            session_id: session.session_id,
            model: session.model.clone(),
            profile: session.model_profile.clone(),
            source: runtime.orchestrator.session_model_source(&session),
        }
    }
}

/// A profile may use the Anthropic protocol through a gateway. Resolve the
/// named profile instead of inheriting the process's startup API base.
fn served_by_anthropic(
    catalog: &llm_runtime::ModelRuntime,
    model: &str,
    profile: Option<&str>,
) -> bool {
    catalog
        .is_first_party_route(model, profile)
        .unwrap_or(false)
        && catalog
            .prompt_cache_profile(model, profile)
            .is_some_and(|route| {
                url::Url::parse(&route.base_url).is_ok_and(|url| {
                    url.scheme() == "https"
                        && url.host_str() == Some("api.anthropic.com")
                        && url.port().is_none()
                })
            })
}

async fn configure_agent_stream(
    runtime: &Runtime,
    stream: &StreamJsonStream,
    model: &str,
    profile: Option<&str>,
) -> (Option<bool>, Option<Value>) {
    let headless = runtime.orchestrator.use_headless_tools_for(model, profile);
    let native = runtime.services.native_agent_sdk() && headless;
    let catalog = runtime.sdk_model_catalog();
    runtime.task_registry.set_native_agent_rows(native);
    stream.configure_agent_sdk(
        native,
        runtime
            .sandbox_toggle
            .load(std::sync::atomic::Ordering::Acquire),
        served_by_anthropic(&catalog, model, profile),
    );
    let per_turn_effort = (headless
        || catalog.protocol_for_model(model, profile).ok()
            == Some(llm_runtime::ProtocolFamily::FoundryClaude))
        && catalog
            .resolve_media_route(model, profile)
            .is_ok_and(|route| {
                lingxi_llm_client::providers::anthropic::supports_per_message_effort(
                    &route.main.request_model,
                )
            });
    let memory_paths = if native && runtime.orchestrator.uses_headless_agent_catalog().await {
        runtime
            .orchestrator
            .active_memory_path()
            .map(|path| json!({"auto": path}))
    } else {
        None
    };
    (Some(per_turn_effort), memory_paths)
}

fn query_fast_mode(
    orchestrator: &orchestrator::ConversationOrchestrator,
    host: &dyn super::host::HeadlessHostServices,
    model: &str,
    profile: Option<&str>,
    opt_in: bool,
) -> (&'static str, Option<&'static str>) {
    let reason = resolve_fast_mode_disabled_reason(
        orchestrator.model_is_first_party_route(model, profile),
        opt_in,
        host,
    );
    (resolve_fast_mode_state(model, reason, opt_in), reason)
}

fn init_privacy(host: &dyn super::host::HeadlessHostServices) -> (bool, bool) {
    let present = |name: &str| {
        host.environment_variable(name)
            .is_some_and(|value| !value.is_empty())
    };
    let essential_only = present(branding::DISABLE_NONESSENTIAL_TRAFFIC_ENV)
        || present("CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC");
    let do_not_track = host.environment_variable("DO_NOT_TRACK");
    let analytics_disabled = essential_only
        || present("DISABLE_TELEMETRY")
        || lingxi_core::host::env::is_env_truthy(do_not_track.as_deref());
    (analytics_disabled, essential_only)
}

fn init_host_metadata(runtime: &Runtime) -> StreamJsonInitHostMetadata {
    let (analytics_disabled, product_feedback_disabled) = init_privacy(runtime.services.as_ref());
    let (cwd, trusted_dirs) = runtime.session_cwd.snapshot();
    let additional_directories = trusted_dirs
        .into_iter()
        .filter(|path| path != &cwd)
        .collect();
    let global = runtime.services.trust_config_path();
    StreamJsonInitHostMetadata {
        mcp_server_errors: crate::headless::stream_json::collect_scoped_mcp_server_errors(
            &cwd,
            global.as_deref(),
            runtime.mcp_setting_sources,
        ),
        original_cwd: Some(cwd.clone()),
        additional_directories: Some(additional_directories),
        ultrathink_available: Some(false),
        ultrathink_typed_raises: Some(false),
        cwd,
        analytics_disabled,
        product_feedback_disabled,
        per_turn_effort_active: Some(true),
        view_mode: Some("default".into()),
    }
}

async fn init_plugins(runtime: &Runtime) -> Vec<crate::headless::stream_json::StreamJsonPlugin> {
    let Some(plugins) = &runtime.plugin_runtime else {
        return Vec::new();
    };
    plugins
        .loaded_plugins()
        .await
        .into_iter()
        .map(|(manifest, path)| {
            let builtin = matches!(manifest.source, plugin::source::PluginSource::BuiltIn);
            // Installed marketplace plugins retain their canonical cache layout;
            // session directory plugins use the native inline source identity.
            let marketplace = path
                .parent()
                .and_then(std::path::Path::parent)
                .filter(|marketplace| {
                    marketplace
                        .parent()
                        .and_then(std::path::Path::file_name)
                        .is_some_and(|name| name == "cache")
                })
                .and_then(std::path::Path::file_name)
                .and_then(std::ffi::OsStr::to_str);
            let source = format!(
                "{}@{}",
                manifest.name,
                if builtin {
                    "builtin"
                } else if manifest.components.inline_path.is_some() {
                    "inline"
                } else {
                    marketplace.unwrap_or("inline")
                }
            );
            crate::headless::stream_json::StreamJsonPlugin {
                name: manifest.name,
                path: if builtin {
                    "builtin".into()
                } else {
                    manifest
                        .components
                        .inline_path
                        .as_deref()
                        .unwrap_or(&path)
                        .to_string_lossy()
                        .into_owned()
                },
                source,
                version: (!manifest.version.is_empty()).then_some(manifest.version),
            }
        })
        .collect()
}

async fn init_output_style(
    orchestrator: &orchestrator::ConversationOrchestrator,
) -> Utf16JsonProjection {
    orchestrator
        .active_output_style_setting()
        .await
        .filter(|style| {
            style
                .string_units("")
                .is_some_and(|units| !units.is_empty())
        })
        .unwrap_or_else(|| "default".into())
}

pub(super) async fn init_command_projections(
    runtime: &Runtime,
) -> Result<
    (
        Vec<Utf16JsonProjection>,
        Vec<Utf16JsonProjection>,
        Vec<Utf16JsonProjection>,
    ),
    String,
> {
    runtime.dispatcher.refresh_command_snapshot().await;
    let visibility = runtime
        .command_visibility_snapshot()
        .map_err(|error| error.to_string())?;
    // The SDK and the init event use the same visible, ranked descriptors.
    let session = initialize_commands::Session {
        entrypoint: runtime
            .native_catalog_user_agent
            .as_ref()
            .and_then(|ua| ua.entrypoint.as_deref()),
        workflows: runtime.orchestrator.dynamic_workflows_enabled().await,
        xhigh: None,
    };
    let registry = runtime.dispatcher.registry();
    let registry = registry.read().await;
    let mut slash_commands = Vec::new();
    let mut terminal_slash_commands = Vec::new();
    for command in initialize_commands::visible_commands(&registry, &visibility, session) {
        slash_commands.push(command.name.clone());
        if command.terminal_oriented {
            terminal_slash_commands.push(command.name.clone());
        }
    }

    // Native's skill list is built from the pre-bge prompt pool and then
    // projected by `userInvocable`; it is not the `loadedFrom === "skills"`
    // subset of slash commands. Keep exact source order and deduplicate by
    // UTF-16 identity, matching the source catalog merge without decoding
    // lone surrogates through UTF-8.
    let mut seen_skill_names = HashSet::new();
    let skills = registry
        .headless_init_skills()
        .into_iter()
        .filter(|command| session.visible(command, registry.uses_native_command_defaults()))
        .filter(|command| !visibility.command_is_off(command))
        .filter(|command| {
            command
                .name
                .string_units("")
                .is_some_and(|units| seen_skill_names.insert(units))
        })
        .filter(|command| command.user_invocable != Some(false))
        .map(|command| command.name.clone())
        .collect();

    Ok((slash_commands, terminal_slash_commands, skills))
}

fn stream_json_error_subtype(err: &orchestrator::OrchestratorError) -> &'static str {
    match err {
        orchestrator::OrchestratorError::MaxTurnsReached { .. } => "error_max_turns",
        orchestrator::OrchestratorError::MaxBudgetReached { .. } => "error_max_budget_usd",
        orchestrator::OrchestratorError::MaxStructuredOutputRetries { .. } => {
            "error_max_structured_output_retries"
        }
        _ => "error_during_execution",
    }
}

/// Render a non-negative finite `f64` like JavaScript `Number#toFixed(2)`.
/// Rust's precision formatter uses ties-to-even (`1.125 -> 1.12`), while the
/// ECMAScript rule chooses the larger decimal integer on an exact tie
/// (`1.125 -> 1.13`). Work from the exact IEEE-754 rational so nearby values
/// such as `2.675` still produce JavaScript's `2.67`.
fn js_to_fixed_2(value: f64) -> String {
    debug_assert!(value.is_finite() && value >= 0.0);

    let bits = value.to_bits();
    let raw_exponent = ((bits >> 52) & 0x7ff) as i32;
    let fraction = bits & ((1_u64 << 52) - 1);
    let (significand, exponent) = if raw_exponent == 0 {
        (u128::from(fraction), -1022 - 52)
    } else {
        (
            u128::from(fraction | (1_u64 << 52)),
            raw_exponent - 1023 - 52,
        )
    };
    let scaled = significand * 100;
    let cents = if exponent >= 0 {
        scaled << exponent.unsigned_abs()
    } else {
        let shift = exponent.unsigned_abs();
        if shift >= 128 {
            0
        } else {
            let whole = scaled >> shift;
            let remainder = scaled & ((1_u128 << shift) - 1);
            let halfway = 1_u128 << (shift - 1);
            whole + u128::from(remainder >= halfway)
        }
    };

    format!("{}.{:02}", cents / 100, cents % 100)
}

/// Per-print transport state shared by user queries and task-notification
/// queries. It publishes owner snapshots before starting an isolated SDK
/// prompt suggestion from the completed query cache.
struct NativeQueryResultPublisher<'a> {
    runtime: &'a Runtime,
    stream: &'a Arc<StreamJsonStream>,
    prompt_suggestions: Arc<SdkPromptSuggestions>,
    suggestion_turn_origin: Option<&'static str>,
    input_status: Option<tokio::sync::watch::Receiver<StdinReaderStatus>>,
    result_hold: result_holding::SdkResultHold,
    max_budget_usd: Option<f64>,
    sdk_fast_mode_opt_in: bool,
    fast_mode_state: &'a str,
    fast_mode_disabled_reason: Option<&'a str>,
    betas: &'a [String],
    next_index: u64,
    last_error_published: bool,
    last_result_failed: bool,
}

/// The Native one-shot print projection for a completed query with a typed
/// user interruption event.
#[derive(Debug, Clone, PartialEq, Eq)]
struct CancelledPrintQueryResult {
    diagnostic: String,
    num_turns: u64,
    terminal_reason: String,
    stop_reason: Option<String>,
}

impl NativeQueryResultPublisher<'_> {
    async fn should_hold_results(&mut self) -> bool {
        let input_closed = self
            .input_status
            .as_ref()
            .is_none_or(|status| !matches!(*status.borrow(), StdinReaderStatus::Reading));
        let tasks = lingxi_core::host::task_registry::TaskRegistryHandle::list(
            self.runtime.task_registry.as_ref(),
            Default::default(),
        )
        .await
        .unwrap_or_default();
        self.result_hold
            .should_hold(input_closed, &tasks, suggestions::now_ms())
    }

    async fn release_held_results(&mut self, stopping: bool) {
        if self.runtime.policy_helper_refusal.current().is_some() {
            return;
        }
        let cost = self.runtime.orchestrator.snapshot_cost().await;
        self.stream.refresh_held_result_totals(
            &cost,
            self.betas,
            self.runtime
                .agent_session_statistics()
                .await
                .map(|stats| serde_json::to_value(stats).expect("agent statistics")),
        );
        if self.runtime.policy_helper_refusal.current().is_some() {
            return;
        }
        self.stream.release_sdk_results(stopping);
        self.prompt_suggestions.emit_pending(self.stream);
        let _ = self.stream.flush().await;
    }

    async fn begin_query(&mut self) {
        self.last_error_published = false;
        self.last_result_failed = false;
        self.runtime
            .execution_interrupted
            .store(false, std::sync::atomic::Ordering::Release);
        // Controls can change the route, permission mode and sandbox between
        // queries, including on hosts without native Agent support.
        let runtime = self.runtime;
        let route = InitRoute::collect(runtime).await;
        let model = &route.model;
        let profile = route.profile.as_deref();
        let (effort, memory) = configure_agent_stream(runtime, self.stream, model, profile).await;
        (self.fast_mode_state, self.fast_mode_disabled_reason) = query_fast_mode(
            &runtime.orchestrator,
            runtime.services.as_ref(),
            model,
            profile,
            self.sdk_fast_mode_opt_in,
        );
        let source = runtime
            .orchestrator
            .model_credential_source(model, profile)
            .await
            .unwrap_or(llm_runtime::CredentialSource::Unknown);
        let style = init_output_style(&runtime.orchestrator).await;
        self.stream
            .update_init_params(|params| {
                params.per_turn_effort_active = effort;
                params.memory_paths = memory;
                params.model = route.model;
                params.model_source = route.source;
                params.api_key_source = super::stream_json::credential_source_label(&source);
                params.output_style = style;
                if let Some(mode) = runtime.orchestrator.permission_mode() {
                    params.permission_mode = mode;
                }
                params.fast_mode_state = self.fast_mode_state.into();
                params.fast_mode_disabled_reason = self.fast_mode_disabled_reason.map(String::from);
            })
            .await;
        self.stream.begin_query_timing();
        self.stream.begin_query_usage().await;
        self.stream.begin_agent_query(false);
    }

    async fn begin_notification_query(&mut self) {
        self.prompt_suggestions
            .on_command(self.runtime, true, None)
            .await;
        self.suggestion_turn_origin = Some("task_notification");
        self.begin_query().await;
        self.stream.begin_agent_query(true);
        let _ = self.stream.begin_request_markers(None, Vec::new(), false);
        self.stream.emit_live_init(self.runtime).await;
    }

    async fn publish(
        &mut self,
        result: &Result<orchestrator::TurnOutcome, orchestrator::OrchestratorError>,
        queued: usize,
    ) {
        self.publish_with_cancelled_query(result, queued, None, None)
            .await;
    }

    async fn publish_completed_query(
        &mut self,
        result: &Result<orchestrator::TurnOutcome, orchestrator::OrchestratorError>,
        queued: usize,
    ) {
        let yielded_query_users = self
            .runtime
            .orchestrator
            .completed_query_user_events()
            .map(|(yielded_users, _)| yielded_users);
        self.publish_query_result(result, queued, yielded_query_users)
            .await;
    }

    async fn publish_query_result(
        &mut self,
        result: &Result<orchestrator::TurnOutcome, orchestrator::OrchestratorError>,
        queued: usize,
        yielded_query_users: Option<u64>,
    ) {
        let cancelled_query = cancelled_print_query_result(self.runtime, result);
        let failed = cancelled_query.is_some();
        if failed && self.runtime.policy_helper_refusal.current().is_none() {
            if let Some((id, text, timestamp)) =
                self.runtime.orchestrator.completed_interruption_row()
            {
                self.stream.emit_sdk_interruption(id, text, timestamp).await;
            }
        }
        self.publish_with_cancelled_query(result, queued, cancelled_query, yielded_query_users)
            .await;
        // SDK control interruption reports a failed result. The separate
        // one-shot signal path retains its native successful SIGINT exit.
        self.last_result_failed |= failed;
    }

    /// Publish a one-shot print result using the completed query's typed
    /// interruption event. This survives transcript compaction rebuilding row
    /// IDs while the query is in flight.
    async fn publish_print_query(
        &mut self,
        result: &Result<orchestrator::TurnOutcome, orchestrator::OrchestratorError>,
        queued: usize,
    ) {
        let cancelled_print_query = cancelled_print_query_result(self.runtime, result);
        let yielded_query_users = self
            .runtime
            .orchestrator
            .completed_query_user_events()
            .map(|(yielded_users, _)| yielded_users);
        self.publish_with_cancelled_query(
            result,
            queued,
            cancelled_print_query,
            yielded_query_users,
        )
        .await;
    }

    async fn publish_with_cancelled_query(
        &mut self,
        result: &Result<orchestrator::TurnOutcome, orchestrator::OrchestratorError>,
        queued: usize,
        cancelled_print_query: Option<CancelledPrintQueryResult>,
        yielded_query_users: Option<u64>,
    ) {
        if self.runtime.policy_helper_refusal.current().is_some() {
            return;
        }
        if result.is_ok() {
            self.runtime.execution_interrupted.store(
                matches!(result, Ok(orchestrator::TurnOutcome::Cancelled)),
                std::sync::atomic::Ordering::Release,
            );
        }
        let limit_error = match result {
            Ok(orchestrator::TurnOutcome::MaxTurns) => {
                Some(Err(orchestrator::OrchestratorError::MaxTurnsReached {
                    max_turns: self.runtime.max_turns.unwrap_or_else(|| {
                        self.runtime
                            .orchestrator
                            .completed_turn_metrics()
                            .map(|metrics| metrics.num_turns)
                            .unwrap_or_default()
                    }),
                }))
            }
            _ => None,
        };
        let result = limit_error.as_ref().unwrap_or(result);
        stop_background_agents_at_budget(
            self.max_budget_usd,
            self.runtime.orchestrator.as_ref(),
            self.runtime.task_registry.as_ref(),
            &self.runtime.output,
        )
        .await;
        let cost = self.runtime.orchestrator.snapshot_cost().await;
        let hold_results = self.should_hold_results().await;
        self.stream.hold_sdk_results(hold_results);
        self.stream.refresh_held_result_totals(
            &cost,
            self.betas,
            self.runtime
                .agent_session_statistics()
                .await
                .map(|stats| serde_json::to_value(stats).expect("agent statistics")),
        );
        set_result_position(
            self.runtime,
            self.stream,
            queued,
            self.next_index,
            cancelled_print_query.as_ref(),
            yielded_query_users,
        )
        .await;
        if self.runtime.policy_helper_refusal.current().is_some() {
            return;
        }
        self.last_result_failed = cancelled_print_query.is_none()
            && (result.is_err()
                || self
                    .runtime
                    .orchestrator
                    .completed_turn_metrics()
                    .and_then(|metrics| metrics.api_error_stop_reason)
                    .is_some());
        if let Some(cancelled) = cancelled_print_query {
            // This Native result envelope is an execution-error payload, while
            // user SIGINT still exits successfully. Keep protocol error state
            // separate from the process exit decision.
            self.stream
                .emit_result_error(
                    "error_during_execution",
                    vec![cancelled.diagnostic],
                    &cost,
                    self.fast_mode_state,
                    self.fast_mode_disabled_reason,
                    self.betas,
                )
                .await;
            self.last_error_published = true;
        } else {
            match result {
                Ok(_) => {
                    let text = self.stream.get_last_result_text().await;
                    if self.last_result_failed {
                        self.runtime.record_execution_error(
                            self.runtime
                                .orchestrator
                                .session()
                                .lock()
                                .await
                                .history
                                .last()
                                .map(|message| message.text_content())
                                .unwrap_or_default(),
                        );
                    }
                    self.stream
                        .emit_result_success(
                            &text,
                            "end_turn",
                            &cost,
                            self.fast_mode_state,
                            self.fast_mode_disabled_reason,
                            self.betas,
                        )
                        .await;
                    self.last_error_published = false;
                }
                Err(error) => {
                    self.runtime.record_execution_error(error);
                    self.stream
                        .emit_result_error(
                            stream_json_error_subtype(error),
                            vec![error.to_string()],
                            &cost,
                            self.fast_mode_state,
                            self.fast_mode_disabled_reason,
                            self.betas,
                        )
                        .await;
                    self.last_error_published = true;
                }
            }
        }
        self.next_index = self.next_index.saturating_add(1);
        // Flush ordinary frames now; a result retained for delegated work stays
        // behind the SDK publication boundary with its pending suggestion.
        let _ = self.stream.flush().await;
        self.prompt_suggestions
            .after_result(self.runtime, self.stream, self.suggestion_turn_origin)
            .await;
    }
}

/// Drive a one-shot conversation: either a `/slash-command` or a normal
/// prompt that runs through the orchestrator turn loop.
pub fn run_oneshot<'a>(
    argv: &'a Argv,
    runtime: &'a Runtime,
    sink: &'a dyn OutputSink,
) -> futures::future::BoxFuture<'a, i32> {
    let operation = Box::pin(run_oneshot_inner(argv, runtime, sink));
    Box::pin(with_request_span(
        "print",
        run_print_owned(runtime, operation),
    ))
}

async fn run_oneshot_inner(argv: &Argv, runtime: &Runtime, sink: &dyn OutputSink) -> i32 {
    runtime.activate_deferred_startup().await;
    let prompt = argv.prompt.clone().unwrap_or_default();
    if prompt.trim().is_empty() {
        // Byte-parity with claude-code print.ts: the empty-input error in print
        // mode is this exact line, then exit 1 (ARGV_ERROR == 1 post-flip).
        runtime.record_execution_error("Error: Input must be provided either through stdin or as a prompt argument when using --print");
        let _ = runtime.output.write_line("Error: Input must be provided either through stdin or as a prompt argument when using --print").await;
        return exit_codes::ARGV_ERROR;
    }
    if let Err(error) = runtime.flush_prepared_fork_history().await {
        runtime.record_execution_error(&error);
        if runtime.policy_helper_refusal.current().is_none() {
            sink.error("runtime", &error).await;
        }
        return exit_codes::RUNTIME_ERROR;
    }

    // This producer is the actual print-mode user prompt, before generic
    // slash dispatch (which is also used by non-human internal callers).
    let prompt_source = Utf16JsonProjection::from(prompt.as_str());
    let (command, args) = prompt
        .split_once(char::is_whitespace)
        .unwrap_or((&prompt, ""));
    if command == "/tasks" {
        if let Some(parsed) = lingxi_core::host::human_task_message::parse(args) {
            let result = match parsed {
                Ok((task_id, message)) if runtime.orchestrator.workspace_trusted().await => {
                    let message = Utf16JsonProjection::from(message);
                    runtime
                        .task_registry
                        .send_human_task_message(task_id, &message)
                        .await
                        .map(|()| format!("Message accepted for task {task_id}"))
                        .map_err(|error| error.to_string())
                }
                Ok(_) => Err("Trust this workspace before messaging a task".into()),
                Err(error) => Err(error.into()),
            };
            let code = match result {
                Ok(display) => {
                    sink.command_output(&prompt, &display).await;
                    exit_codes::SUCCESS
                }
                Err(error) => {
                    runtime.record_execution_error(&error);
                    if runtime.policy_helper_refusal.current().is_none() {
                        sink.error("task_message", &error).await;
                    }
                    exit_codes::RUNTIME_ERROR
                }
            };
            return finish_print_branch(runtime, argv.max_budget_usd, sink, code).await;
        }
    }
    // Local slash commands finish here; unknown or malformed slash input falls
    // back to a model turn through the same execution owner. Keep its large
    // child future on the heap to limit poll-time stack growth.
    if prompt.starts_with('/') {
        let code = Box::pin(run_slash_command_with_budget(
            &prompt_source,
            runtime,
            argv.max_budget_usd,
            argv.no_stream,
            sink,
        ))
        .await;
        return finish_print_branch(runtime, argv.max_budget_usd, sink, code).await;
    }

    if let Err(error) = record_print_dispatch(argv, runtime, &prompt).await {
        runtime.record_execution_error(&error);
        if runtime.policy_helper_refusal.current().is_none() {
            sink.error("runtime", &error).await;
        }
        return exit_codes::RUNTIME_ERROR;
    }

    // The turn loop enforces StructuredOutput and retries invalid schema
    // submissions even when the provider can choose another tool first.
    if let Some(slot) = runtime.structured_output_slot.clone() {
        if argv.json_schema.is_some() {
            let code = run_structured_output(
                runtime,
                &prompt,
                &slot,
                argv.prompt_images.clone(),
                argv.max_budget_usd,
                sink,
            )
            .await;
            return finish_print_branch(runtime, argv.max_budget_usd, sink, code).await;
        }
    }

    // Non-slash branch — drive the orchestrator turn loop. Without a real
    // ANTHROPIC_API_KEY this returns 401; we surface the error verbatim.
    sink.turn_start().await;
    let turn_result = if argv.no_stream {
        if argv.prompt_images.is_empty() {
            orchestrator::native_user_message_source::with_sdk_source(
                orchestrator::mod_prompt_origin::with_origin(
                    serde_json::json!({"kind":"sdk"}),
                    runtime
                        .orchestrator
                        .run_turn_with_cancel(prompt_source.clone(), runtime.turn_cancel()),
                ),
            )
            .await
        } else {
            orchestrator::native_user_message_source::with_sdk_source(
                orchestrator::mod_prompt_origin::with_origin(
                    serde_json::json!({"kind":"sdk"}),
                    runtime.orchestrator.run_turn_with_cancel_image_sources(
                        prompt_source.clone(),
                        argv.prompt_images.clone(),
                        runtime.turn_cancel(),
                    ),
                ),
            )
            .await
        }
    } else {
        orchestrator::native_user_message_source::with_sdk_source(
            orchestrator::mod_prompt_origin::with_origin(
                serde_json::json!({"kind":"sdk"}),
                runtime
                    .orchestrator
                    .run_turn_streaming_with_cancel_image_sources(
                        prompt_source.clone(),
                        argv.prompt_images.clone(),
                        runtime.turn_cancel(),
                    ),
            ),
        )
        .await
    };
    runtime.execution_interrupted.store(
        matches!(&turn_result, Ok(orchestrator::TurnOutcome::Cancelled)),
        std::sync::atomic::Ordering::Release,
    );
    let turn_result = match turn_result {
        Ok(outcome) => wind_down_print_tasks(
            runtime,
            argv.max_budget_usd,
            runtime.shutdown.child_token(),
            None,
            None,
        )
        .await
        .map(|()| outcome),
        Err(error) => {
            stop_print_tasks(runtime).await;
            Err(error)
        }
    };
    stop_background_agents_at_budget(
        argv.max_budget_usd,
        runtime.orchestrator.as_ref(),
        runtime.task_registry.as_ref(),
        &runtime.output,
    )
    .await;
    match turn_result {
        Ok(_outcome) => exit_codes::SUCCESS,
        Err(e) => {
            runtime.record_execution_error(&e);
            if runtime.policy_helper_refusal.current().is_none() {
                sink.error("runtime", &e.to_string()).await;
            }
            exit_codes::RUNTIME_ERROR
        }
    }
}

/// Recognize only the built-in /compact command, preserving its focus text.
fn compact_command_instructions(prompt: &str) -> Option<&str> {
    let tail = prompt.trim().strip_prefix("/compact")?;
    (tail.is_empty() || tail.starts_with(char::is_whitespace)).then(|| tail.trim())
}

pub(super) fn may_be_goal_prompt(text: &str) -> bool {
    use lingxi_core::host::effort::javascript_whitespace;
    text.trim_start_matches(javascript_whitespace)
        .strip_prefix("/goal")
        .is_some_and(|tail| tail.is_empty() || tail.starts_with(javascript_whitespace))
}

pub(super) fn is_goal_prompt(text: &str) -> bool {
    may_be_goal_prompt(text) && parse_goal_command(&text.into()).is_some()
}

fn goal_content_pointer(input: &Utf16JsonProjection) -> Option<&'static str> {
    const GOAL: &[u16] = &[47, 103, 111, 97, 108];
    let pointer = if input.array_len("") == Some(1) && input.string_at("/0/type") == Some("text") {
        "/0/text"
    } else {
        ""
    };
    let value = input.at_pointer(pointer)?;
    let units = value.code_units()?;
    let is_space = |unit| {
        char::from_u32(u32::from(unit))
            .is_some_and(lingxi_core::host::effort::javascript_whitespace)
    };
    let start = units.iter().position(|unit| !is_space(*unit))?;
    let tail = units[start..].strip_prefix(GOAL)?;
    tail.first()
        .is_none_or(|unit| is_space(*unit))
        .then_some(pointer)
}

fn parse_goal_command(input: &Utf16JsonProjection) -> Option<command_api::ParsedSlashCommand> {
    command_api::parse_slash_command(input)
        .filter(|parsed| parsed.name.string_at("") == Some("goal"))
}

enum StreamGoalDispatch {
    Local {
        display: Utf16JsonProjection,
        available: bool,
    },
    Kickoff(StreamGoalKickoff),
}

struct StreamGoalKickoff {
    inputs: Vec<orchestrator::QueuedPromptInput>,
    args: Utf16JsonProjection,
    display: Utf16JsonProjection,
}

async fn dispatch_stream_goal(
    runtime: &Runtime,
    stream: &StreamJsonStream,
    input: Utf16JsonProjection,
    args: Utf16JsonProjection,
    cancel: tokio_util::sync::CancellationToken,
) -> Result<StreamGoalDispatch, orchestrator::OrchestratorError> {
    let context = command_api::ModCommandRunContext {
        origin: json!({"kind":"sdk"}),
        is_fullscreen: false,
        columns: 80,
    };
    let result = command_api::builtins::goal::with_goal_notice_emitted_by_host(
        command_api::with_mod_command_context(
            context,
            runtime.dispatcher.dispatch_headless(input, cancel),
        ),
    )
    .await;
    match result {
        SlashDispatchResult::Handled { display } => {
            stream.emit_goal_command_output(Some(&args), &display).await;
            Ok(StreamGoalDispatch::Local {
                display,
                available: true,
            })
        }
        SlashDispatchResult::RunSkillAsTurn {
            command,
            body,
            hook_messages,
            skill,
        } => {
            let mut units: Vec<u16> = "Goal set: ".encode_utf16().collect();
            units.extend(args.string_units("").unwrap_or_default());
            let display = Utf16JsonProjection::root_string(String::from_utf16_lossy(&units), units)
                .expect("Goal set notice is a source string");
            Ok(StreamGoalDispatch::Kickoff(StreamGoalKickoff {
                inputs: orchestrator::skill_prompt_inputs(command, body, hook_messages, skill),
                args,
                display,
            }))
        }
        SlashDispatchResult::Unknown { .. } => {
            let display = "/goal isn't available in this environment.".into();
            stream.emit_goal_command_output(None, &display).await;
            Ok(StreamGoalDispatch::Local {
                display,
                available: false,
            })
        }
        SlashDispatchResult::Failed { diagnostic } => {
            Err(orchestrator::OrchestratorError::Internal(
                diagnostic
                    .string_at("/message")
                    .or_else(|| diagnostic.string_at(""))
                    .unwrap_or("Goal command failed")
                    .to_owned(),
            ))
        }
        _ => Err(orchestrator::OrchestratorError::Internal(
            "Goal command was not handled".into(),
        )),
    }
}

#[inline(never)]
fn run_stream_goal_kickoff(
    runtime: &Runtime,
    stream: Arc<StreamJsonStream>,
    kickoff: StreamGoalKickoff,
    cancel: tokio_util::sync::CancellationToken,
    no_stream: bool,
) -> futures::future::BoxFuture<
    '_,
    Result<orchestrator::TurnOutcome, orchestrator::OrchestratorError>,
> {
    let StreamGoalKickoff {
        inputs,
        args,
        display,
    } = kickoff;
    let kickoff_cancel = cancel.clone();
    let notification = async move {
        if !kickoff_cancel.is_cancelled() {
            stream.emit_goal_command_output(Some(&args), &display).await;
        }
    };
    let turn = async move {
        if no_stream {
            Box::pin(
                runtime
                    .orchestrator
                    .run_queued_prompt_batch_batched(inputs, cancel),
            )
            .await
        } else {
            Box::pin(runtime.orchestrator.run_queued_prompt_batch(inputs, cancel)).await
        }
    };
    Box::pin(orchestrator::native_user_message_source::with_sdk_source(
        orchestrator::mod_prompt_origin::with_origin(
            json!({"kind":"sdk"}),
            orchestrator::mod_prompt_origin::with_prompt_admitted(notification, turn),
        ),
    ))
}

async fn run_stream_compact_command(
    argv: &Argv,
    runtime: &Runtime,
    stream: &StreamJsonStream,
    instructions: &str,
    command_uuid: Option<&str>,
    cancel: tokio_util::sync::CancellationToken,
) {
    let started = std::time::Instant::now();
    let uuid = command_uuid.map_or_else(|| uuid::Uuid::new_v4().to_string(), str::to_string);
    let timestamp = format!("{:.3}", jiff::Timestamp::now());
    let instructions_source = Utf16JsonProjection::from(instructions);
    // A successful manual compact emits init from the boundary callback.
    stream.refresh_init_catalog(runtime).await;
    let mut command =
        super::stream_json::compact_command(instructions, &uuid, &timestamp, argv.verbose);
    let result = runtime
        .orchestrator
        .force_compact_with_command(
            (!instructions.is_empty()).then_some(&instructions_source),
            cancel,
            Some(&mut command),
        )
        .await;
    if runtime.policy_helper_refusal.current().is_some() {
        return;
    }
    // A successful boundary emits the init frame immediately before itself.
    // A failed attempt has no boundary but still completes a local SDK command.
    if result.is_err() {
        stream.emit_init().await;
    }
    let failure = result.err().map(|error| {
        let message = error.to_string();
        let mut display = command_api::builtins::compact::compact_failure_display(&message);
        if display == "No messages to compact" {
            display.insert_str(0, "Error: ");
        }
        (
            display,
            command_api::builtins::compact::compact_failure_is_error(&message),
        )
    });
    stream
        .emit_prepared_compact_command(
            &command,
            &uuid,
            failure
                .as_ref()
                .map(|(display, is_error)| (display.as_str(), *is_error)),
            argv.replay_user_messages,
        )
        .await;
    let cost = runtime.orchestrator.snapshot_cost().await;
    if runtime.policy_helper_refusal.current().is_some() {
        return;
    }
    stream
        .emit_compact_command_result(
            &cost,
            u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
            failure.as_ref().map(|(display, _)| display.as_str()),
        )
        .await;
}

/// Drive a one-shot stream-json conversation or local /compact command.
/// The stream is already installed as the orchestrator's output sink.
pub async fn run_stream_json_print(
    argv: &Argv,
    runtime: &Runtime,
    stream: Arc<StreamJsonStream>,
    permission_mode: permission::PermissionMode,
) -> i32 {
    with_request_span(
        "print",
        run_print_owned(runtime, async {
            let code =
                run_stream_json_print_inner(argv, runtime, stream.clone(), permission_mode).await;
            if runtime.policy_helper_refusal.current().is_some() {
                return exit_codes::RUNTIME_ERROR;
            }
            // Publish the native JSON result before entering the shared
            // shutdown barrier. Stream-json has already delivered each frame.
            let cost = runtime.orchestrator.snapshot_cost().await;
            stream.refresh_held_result_totals(
                &cost,
                &argv.betas.clone().unwrap_or_default(),
                runtime.agent_session_statistics().await.map(|stats| {
                    serde_json::to_value(stats).expect("agent statistics are JSON scalars")
                }),
            );
            if runtime.policy_helper_refusal.current().is_some() {
                return exit_codes::RUNTIME_ERROR;
            }
            if stream.publish_json().await.is_err() {
                exit_codes::RUNTIME_ERROR
            } else {
                code
            }
        }),
    )
    .await
}

async fn run_stream_json_print_inner(
    argv: &Argv,
    runtime: &Runtime,
    stream: Arc<StreamJsonStream>,
    permission_mode: permission::PermissionMode,
) -> i32 {
    let prompt = argv.prompt.clone().unwrap_or_default();
    if prompt.trim().is_empty() {
        // Byte-parity with claude-code print.ts (see run_oneshot).
        runtime.record_execution_error("Error: Input must be provided either through stdin or as a prompt argument when using --print");
        let _ = runtime.output.write_line("Error: Input must be provided either through stdin or as a prompt argument when using --print").await;
        return exit_codes::ARGV_ERROR;
    }
    if let Err(error) = runtime.flush_prepared_fork_history().await {
        runtime.record_execution_error(&error);
        let _ = runtime.output.write_line(&error).await;
        return exit_codes::RUNTIME_ERROR;
    }
    stream.begin_query_timing();
    let _ = stream.begin_request_markers(None, Vec::new(), false);

    let goal_command = may_be_goal_prompt(&prompt)
        .then(|| Utf16JsonProjection::from(prompt.as_str()))
        .and_then(|source| parse_goal_command(&source).map(|goal| (source, goal.raw_args)));
    if prompt.starts_with('/')
        && compact_command_instructions(&prompt).is_none()
        && goal_command.is_none()
    {
        let _ = runtime
            .output
            .write_line("lingxi-cli: slash commands not supported in stream-json mode")
            .await;
        return exit_codes::ARGV_ERROR;
    }

    // Collect the real session_id and model from the orchestrator after build.
    let InitRoute {
        session_id,
        model: model_str,
        profile: model_profile,
        source: model_source,
    } = InitRoute::collect(runtime).await;
    let session_id_str = session_id.as_uuid().to_string();

    // Advertise the current registry tool names.
    let tool_names = runtime.orchestrator.advertised_tool_names().await;

    // ── P2b: real init-frame population ─────────────────────────────────────

    let (slash_commands, terminal_slash_commands, skills) =
        match init_command_projections(runtime).await {
            Ok(projections) => projections,
            Err(error) => {
                let message = format!("Error: Failed to load command visibility settings: {error}");
                runtime.record_execution_error(&message);
                let _ = runtime.output.write_line(&message).await;
                return exit_codes::RUNTIME_ERROR;
            }
        };

    // Agents: names from the agent catalog via the orchestrator handle.
    let agents: Vec<String> = runtime
        .orchestrator
        .list_agents()
        .await
        .into_iter()
        .map(|a| a.name)
        .collect();
    // list_agents already sorts; no re-sort needed.

    let plugins = init_plugins(runtime).await;

    // 2.1.219 `JW()`: why fast mode is unavailable here. The `-p` surface is
    // the Agent SDK, so without the `--settings` `fastMode:true` opt-in this
    // resolves `sdk_opt_in_required` (live 2.1.220 init/result capture).
    let sdk_fast_mode_opt_in = flag_settings_fast_mode_opt_in(argv.settings.as_deref());
    let (fast_mode_state, fast_mode_disabled_reason) = query_fast_mode(
        &runtime.orchestrator,
        runtime.services.as_ref(),
        &model_str,
        model_profile.as_deref(),
        sdk_fast_mode_opt_in,
    );
    let credential_source = runtime
        .orchestrator
        .model_credential_source(&model_str, model_profile.as_deref())
        .await
        .unwrap_or(llm_runtime::CredentialSource::Unknown);

    // Build the init parameters now that the runtime is available.
    let mut init_params = build_init_params(
        &session_id_str,
        tool_names,
        Vec::new(),
        &model_str,
        &credential_source,
        permission_mode_str(permission_mode),
        slash_commands,
        agents,
        skills,
        plugins,
        "default", // output_style
        None,      // memory_auto_path
        fast_mode_state,
        fast_mode_disabled_reason,
        init_host_metadata(runtime),
    );
    init_params.mcp_servers = runtime.orchestrator.sdk_mcp_init_servers().await;
    init_params.terminal_slash_commands = terminal_slash_commands;
    init_params.output_style = init_output_style(&runtime.orchestrator).await;
    init_params.model_source = model_source;

    if let Err(error) = record_print_dispatch(argv, runtime, &prompt).await {
        runtime.record_execution_error(&error);
        let _ = runtime.output.write_line(&error).await;
        return exit_codes::RUNTIME_ERROR;
    }

    // Thread the real params + session_id into the stream.
    (init_params.per_turn_effort_active, init_params.memory_paths) =
        configure_agent_stream(runtime, &stream, &model_str, model_profile.as_deref()).await;
    stream.set_init_params(init_params).await;

    // Phase 0 (0a): start the single-writer stdout drain task before any frames
    // are emitted. All subsequent emit_* calls push onto the mpsc channel;
    // the drain task is the sole stdout writer.
    stream.ensure_drain_started().await;
    if let Some(title) = runtime.services.agent_session_title() {
        stream.emit_agent_title(&session_id_str, title);
    }

    if let Some(instructions) = compact_command_instructions(&prompt) {
        run_stream_compact_command(
            argv,
            runtime,
            &stream,
            instructions,
            None,
            runtime.turn_cancel(),
        )
        .await;
        runtime.activate_deferred_startup().await;
        let _ = stream.flush().await;
        return exit_codes::SUCCESS;
    }

    // The print SDK publishes UserPromptSubmit before init. Goal kickoff
    // owns its own admission callback and local commands publish directly.
    let init_on_admission = argv.include_hook_events && goal_command.is_none();
    if !init_on_admission {
        stream.emit_init().await;
    }
    runtime.activate_deferred_startup().await;

    // ③ Run the turn — streaming callbacks (emit_text / emit_tool_call /
    //    emit_message_start / emit_message_boundary) fire on the stream.
    // Preserve the prompt row identity for transcript and queue correlation.
    // Cancellation result selection is query-local and does not depend on this
    // ID, which a Mod compaction may rebuild while the turn is running.
    let turn_message_id = if !argv.no_stream
        && !(runtime.structured_output_slot.is_some() && argv.json_schema.is_some())
    {
        Some(lingxi_core::types::MessageId::new())
    } else {
        None
    };
    let turn_result = if let Some((goal_source, goal_args)) = goal_command {
        let started = std::time::Instant::now();
        let cancel = runtime.turn_cancel();
        match dispatch_stream_goal(runtime, &stream, goal_source, goal_args, cancel.clone()).await {
            Ok(StreamGoalDispatch::Local { display, available }) => {
                stream
                    .emit_goal_command_result(
                        &runtime.orchestrator.snapshot_cost().await,
                        u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
                        &display,
                        available,
                    )
                    .await;
                let _ = stream.flush().await;
                return exit_codes::SUCCESS;
            }
            Ok(StreamGoalDispatch::Kickoff(kickoff)) => {
                run_stream_goal_kickoff(runtime, stream.clone(), kickoff, cancel, argv.no_stream)
                    .await
            }
            Err(error) => Err(error),
        }
    } else {
        let turn = async {
            if argv.no_stream {
                let prompt_source = Utf16JsonProjection::from(prompt.as_str());
                if argv.prompt_images.is_empty() {
                    runtime
                        .orchestrator
                        .run_turn_with_cancel(prompt_source, runtime.turn_cancel())
                        .await
                } else {
                    runtime
                        .orchestrator
                        .run_turn_with_cancel_image_sources(
                            prompt_source,
                            argv.prompt_images.clone(),
                            runtime.turn_cancel(),
                        )
                        .await
                }
            } else {
                runtime
                    .orchestrator
                    .run_turn_streaming_with_cancel_image_sources_and_message_id(
                        &prompt,
                        argv.prompt_images.clone(),
                        runtime.turn_cancel(),
                        turn_message_id,
                    )
                    .await
            }
        };
        let turn = orchestrator::native_user_message_source::with_sdk_source(
            orchestrator::mod_prompt_origin::with_origin(json!({"kind":"sdk"}), turn),
        );
        if init_on_admission {
            let once = Arc::new(tokio::sync::OnceCell::new());
            let admitted = {
                let stream = stream.clone();
                let once = once.clone();
                async move {
                    once.get_or_init(|| stream.emit_init()).await;
                }
            };
            let result =
                orchestrator::mod_prompt_origin::with_prompt_admitted(admitted, turn).await;
            // Blocked or cancelled prompts can return without admission.
            once.get_or_init(|| stream.emit_init()).await;
            result
        } else {
            turn.await
        }
    };
    let betas = argv.betas.clone().unwrap_or_default();
    let prompt_suggestions = runtime.prompt_suggestions.clone();
    let mut publisher = NativeQueryResultPublisher {
        runtime,
        stream: &stream,
        prompt_suggestions: prompt_suggestions.clone(),
        suggestion_turn_origin: None,
        input_status: None,
        result_hold: Default::default(),
        max_budget_usd: argv.max_budget_usd,
        sdk_fast_mode_opt_in,
        fast_mode_state,
        fast_mode_disabled_reason,
        betas: &betas,
        next_index: 0,
        last_error_published: false,
        last_result_failed: false,
    };
    // Native holds closed-input results while delegated agents/workflows or
    // their completion notifications remain; suggestions share this boundary.
    // The one-shot print driver already ran the schema tool in this query.
    // Transfer its validated source without starting another model turn or
    // replacing the driver's cancellation, budget or turn-limit outcome.
    if let (Some(slot), Some(_)) = (&runtime.structured_output_slot, &argv.json_schema) {
        let captured = slot.lock().ok().and_then(|mut value| value.take());
        stream.set_structured_output(captured).await;
    }
    publisher.publish_print_query(&turn_result, 0).await;
    if publisher.last_result_failed {
        prompt_suggestions.discard();
        stop_print_tasks(runtime).await;
        publisher.release_held_results(true).await;
        prompt_suggestions.settle().await;
        return exit_codes::RUNTIME_ERROR;
    }
    let wind_down = wind_down_print_tasks(
        runtime,
        argv.max_budget_usd,
        runtime.shutdown.child_token(),
        None,
        Some(&mut publisher),
    )
    .await;
    publisher
        .release_held_results(wind_down.is_err() || runtime.shutdown.is_cancelled())
        .await;
    if runtime.policy_helper_refusal.current().is_none() {
        prompt_suggestions.settle().await;
        if runtime.policy_helper_refusal.current().is_none() {
            prompt_suggestions.emit_pending(&stream);
        }
    }
    match wind_down {
        Ok(()) if !publisher.last_result_failed => exit_codes::SUCCESS,
        Ok(()) => exit_codes::RUNTIME_ERROR,
        Err(_) => exit_codes::RUNTIME_ERROR,
    }
}

/// Drive a multi-turn `--input-format stream-json` conversation (P3).
///
/// Reads user turns from stdin (one JSON line per turn), deduplicates by uuid,
/// and feeds each turn sequentially through `run_turn`. Emits `system/init` +
/// `system/status` before the first turn and a `result` frame after the last.
///
/// Under `--replay-user-messages`, duplicate-uuid acks (`isReplay:true`) are
/// emitted when a dup is detected.
///
/// This function is called from `run_cli` when BOTH `--output-format stream-json`
/// AND `--input-format stream-json` are set. The stream is already installed as
/// the orchestrator's `OutputStream`.
pub async fn run_stream_json_input_loop(
    argv: &Argv,
    runtime: &Runtime,
    stream: Arc<StreamJsonStream>,
    permission_mode: permission::PermissionMode,
    control_plane: Arc<StdioControlPlane>,
    prepared_stdio: super::stdio::PreparedStdio,
) -> i32 {
    let auxiliary_tasks = Arc::new(PrintAuxTaskGroup::default());
    run_print_owned_with_cleanup(
        runtime,
        run_stream_json_input_loop_inner(
            argv,
            runtime,
            stream,
            permission_mode,
            control_plane.clone(),
            auxiliary_tasks.clone(),
            prepared_stdio,
        ),
        async {
            control_plane.shutdown("Session ended").await;
            auxiliary_tasks.abort_and_join().await;
        },
    )
    .await
}

async fn fail_prepared_stream_startup(
    runtime: &Runtime,
    stream: &StreamJsonStream,
    prepared: &mut super::stdio::PreparedStdio,
    message: String,
    journal: super::stdio::FailedStartupJournal,
) -> i32 {
    runtime.record_execution_error(&message);
    let cleanup_errors = prepared
        .shutdown_after_assembly_failure("Session ended", journal)
        .await;
    let _ = runtime.output.write_line(&message).await;
    for error in cleanup_errors {
        runtime.record_execution_error(&error);
        let _ = runtime.output.write_line(&error).await;
    }
    // The caller closes the writer, but accepted UUID terminals must reach its
    // FIFO boundary before the run loop returns.
    let _ = stream.flush().await;
    exit_codes::RUNTIME_ERROR
}

async fn run_stream_json_input_loop_inner(
    argv: &Argv,
    runtime: &Runtime,
    stream: Arc<StreamJsonStream>,
    permission_mode: permission::PermissionMode,
    control_plane: Arc<StdioControlPlane>,
    auxiliary_tasks: Arc<PrintAuxTaskGroup>,
    mut prepared_stdio: super::stdio::PreparedStdio,
) -> i32 {
    control_plane.set_auxiliary_tasks(Arc::downgrade(&auxiliary_tasks));
    // Collect the real session_id and model from the orchestrator after build.
    let InitRoute {
        session_id,
        model: model_str,
        profile: model_profile,
        source: model_source,
    } = InitRoute::collect(runtime).await;
    let session_id_str = session_id.as_uuid().to_string();

    // Collect tool names, MCP servers, slash commands, agents, etc. — same as
    // run_stream_json_print's init-frame population.
    // Streaming init refreshes tools and MCP membership immediately before emission.

    let (slash_commands, terminal_slash_commands, skills) =
        match init_command_projections(runtime).await {
            Ok(projections) => projections,
            Err(error) => {
                let message = format!("Error: Failed to load command visibility settings: {error}");
                return fail_prepared_stream_startup(
                    runtime,
                    &stream,
                    &mut prepared_stdio,
                    message,
                    super::stdio::FailedStartupJournal::Unbound(
                        runtime.orchestrator.session_transcript_writer(),
                    ),
                )
                .await;
            }
        };

    let agents: Vec<String> = runtime
        .orchestrator
        .list_agents()
        .await
        .into_iter()
        .map(|a| a.name)
        .collect();

    let plugins = init_plugins(runtime).await;

    // 2.1.219 `JW()`: fast-mode unavailability reason for this SDK surface —
    // threaded into system/init, the `initialize` control_response, and every
    // result frame (all live-verified 2.1.220 emission sites).
    let sdk_fast_mode_opt_in = flag_settings_fast_mode_opt_in(argv.settings.as_deref());
    let (fast_mode_state, fast_mode_disabled_reason) = query_fast_mode(
        &runtime.orchestrator,
        runtime.services.as_ref(),
        &model_str,
        model_profile.as_deref(),
        sdk_fast_mode_opt_in,
    );
    let credential_source = runtime
        .orchestrator
        .model_credential_source(&model_str, model_profile.as_deref())
        .await
        .unwrap_or(llm_runtime::CredentialSource::Unknown);

    let mut init_params = build_init_params(
        &session_id_str,
        Vec::new(),
        Vec::new(),
        &model_str,
        &credential_source,
        permission_mode_str(permission_mode),
        slash_commands,
        agents,
        skills,
        plugins,
        "default",
        None,
        fast_mode_state,
        fast_mode_disabled_reason,
        init_host_metadata(runtime),
    );
    init_params.terminal_slash_commands = terminal_slash_commands;
    init_params.output_style = init_output_style(&runtime.orchestrator).await;
    init_params.model_source = model_source;

    (init_params.per_turn_effort_active, init_params.memory_paths) =
        configure_agent_stream(runtime, &stream, &model_str, model_profile.as_deref()).await;
    stream.set_init_params(init_params).await;

    // Phase 0 (0a): start the single-writer stdout drain task before any frames
    // are emitted. All subsequent emit_* calls push onto the mpsc channel;
    // the drain task is the sole stdout writer.
    stream.ensure_drain_started().await;
    if let Some(title) = runtime.services.agent_session_title() {
        stream.emit_agent_title(&session_id_str, title);
    }

    // Phase 0 (0b): spawn the streaming stdin router. Frames arrive AS THEY
    // ARE SENT (not buffered to EOF), routed by type onto three channels:
    // - input_rx    → ordered user/history/bash frames consumed below.
    // - control_req_rx → control_request frames: dispatched to control-plane and cancel.
    // - control_resp_rx → control_response frames: resolved by `resolver_task`.
    //
    // The owned async reader remains cancellable and is joined on cleanup.
    // Data-plane intake is shared with the driver's post-tool fold; controls
    // retain their independent resolver/dispatcher lanes.
    let journal_ready = match prepared_stdio
        .queue_lifecycle
        .bind_journal(runtime.orchestrator.session_transcript_writer())
    {
        Ok(()) => prepared_stdio.queue_lifecycle.flush_journal().await,
        Err(error) => Err(error),
    };
    if let Err(error) = journal_ready {
        return fail_prepared_stream_startup(
            runtime,
            &stream,
            &mut prepared_stdio,
            format!("Failed to initialize queued input journal: {error}"),
            super::stdio::FailedStartupJournal::AlreadyFailed,
        )
        .await;
    }
    let super::stdio::PreparedStdio {
        input_rx,
        input_pending,
        mut control_req_rx,
        reader_status,
        reader,
        queue_lifecycle,
        mut orphan_rx,
        auxiliary_tasks: prepared_tasks,
        stop: transport_stop,
        plane: _,
    } = prepared_stdio;
    for task in prepared_tasks {
        auxiliary_tasks.push(task);
    }
    let input_rx = Arc::new(super::queued_commands::SdkInputQueue::new(
        input_rx,
        input_pending,
        queue_lifecycle.clone(),
        stream.clone(),
        runtime.orchestrator.clone(),
        argv.replay_user_messages,
        session_id_str.clone(),
    ));
    runtime.orchestrator.set_mid_turn_input(input_rx.clone());

    // ③ Phase 1: pre-collect initialization data for the `initialize` handler.
    // These require async access to runtime — must be collected here before the
    // move into the spawned ctrl-dispatcher task.

    // Native Og invokes T5(getCommands()) for each initialize request.
    // Retain current registry/settings sources instead of a startup snapshot.
    let init_commands_registry = runtime.dispatcher.registry();
    let init_entrypoint = runtime
        .native_catalog_user_agent
        .as_ref()
        .and_then(|ua| ua.entrypoint.clone());
    let init_commands_dispatcher = runtime.dispatcher.clone_shared();
    let init_command_visibility = runtime.command_visibility_snapshot_loader();

    // Agents for the initialize response.
    let init_agents: Vec<serde_json::Value> = runtime
        .orchestrator
        .list_agents()
        .await
        .into_iter()
        .map(|a| json!({"name": a.name, "description": a.description}))
        .collect();

    // Models for the initialize response. Use the live model listings from the
    // orchestrator; map known request_model strings to capability flags.
    let init_models: Vec<serde_json::Value> = {
        let listings = runtime.orchestrator.list_model_listings().await;
        listings
            .into_iter()
            .map(|m| {
                // Capability mapping for known Anthropic models.
                let (
                    supports_effort,
                    supported_effort_levels,
                    supports_adaptive_thinking,
                    supports_fast_mode,
                    supports_auto_mode,
                ) = model_capabilities(&m.request_model);
                let mut obj = json!({
                    "value": m.request_model,
                    "displayName": m.display_model,
                    "description": m.provider_label,
                    "supportsEffort": supports_effort,
                    "supportsAdaptiveThinking": supports_adaptive_thinking,
                    "supportsFastMode": supports_fast_mode,
                    "supportsAutoMode": supports_auto_mode,
                });
                if !supported_effort_levels.is_empty() {
                    obj["supportedEffortLevels"] = serde_json::Value::Array(
                        supported_effort_levels
                            .into_iter()
                            .map(|s| serde_json::Value::String(s.to_string()))
                            .collect(),
                    );
                }
                obj
            })
            .collect()
    };

    // Account: emit what we can; full auth integration is deferred (Phase 3+).
    let init_account = runtime.services.account_metadata();

    // ③ Phase 1: cancel watch channel for interrupt support.
    // The cancel_tx is shared with the ctrl-dispatcher task; each turn
    // subscribes so it can abort an in-flight turn on `interrupt`.
    // `_cancel_anchor_rx` is never read — it exists because
    // `watch::Sender::send` is a no-op at zero receivers, and BETWEEN turns
    // (no subscriber) an `interrupt` would otherwise be silently dropped.
    let (cancel_tx, _cancel_anchor_rx) = tokio::sync::watch::channel(false);
    let cancel_tx_clone = cancel_tx.clone();

    // ③ Drain control-request/control-cancel and control-response channels
    //    concurrently with the turn loop.
    //
    // The dispatcher handles both server-initiated control requests and
    // inbound `control_cancel_request` frames for host-origin UI renders.
    let outbound_tx = stream.outbound_tx();
    let ctrl_plane = ControlPlaneWriter::new(outbound_tx.clone());
    let ctrl_orch = runtime.orchestrator.clone();
    let ctrl_tasks = runtime.task_registry.clone();
    let ctrl_sandbox = runtime.sandbox_toggle.clone();
    // `set_cwd` moves the live session; it needs the cwd cell to swap and the
    // control plane to know whether a turn is in flight.
    let ctrl_session_cwd = runtime.session_cwd.clone();
    let ctrl_plane_busy = control_plane.clone();
    // `end_session` signals the turn loop to drain + exit (the loop selects on it).
    let end_notify = Arc::new(tokio::sync::Notify::new());
    let end_notify_ctrl = end_notify.clone();
    let resolver_plane_for_cancel = control_plane.clone();
    let ctrl_lifecycle = queue_lifecycle.clone();
    let ctrl_file_suggestions = StreamFileSuggestionIndex::default();
    let ctrl_services = runtime.services.clone();
    let ctrl_execution_errors = runtime.execution_errors.clone();
    let ctrl_auxiliary_tasks = auxiliary_tasks.clone();
    let prompt_suggestions = runtime.prompt_suggestions.clone();
    let ctrl_prompt_suggestions = prompt_suggestions.clone();
    let mut startup_dials = Some(runtime.mcp_registry.clone());
    auxiliary_tasks.push(tokio::spawn(async move {
        // Answer an initialize queued during assembly before starting CLI
        // servers. A client can also send a user turn without initialize,
        // so never wait for a control request to release discovery.
        let mut first = control_req_rx.try_recv().ok();
        loop {
            let queued = first.take();
            if !matches!(&queued, Some(StdinControlFrame::Request(frame))
                if frame.string_at("/request/subtype") == Some("initialize"))
            {
                if let Some(registry) = startup_dials.take() {
                    registry.end_background_connects();
                }
            }
            let frame = match queued {
                Some(frame) => frame,
                None => match control_req_rx.recv().await {
                    Some(frame) => frame,
                    None => break,
                },
            };
            match frame {
                StdinControlFrame::UserInputStarted => {
                    ctrl_prompt_suggestions.input_started();
                    continue;
                }
                StdinControlFrame::UpdateEnvironmentVariables(values) => {
                    if let Err(error) = ctrl_services.update_environment_variables(values) {
                        ctrl_execution_errors
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .push(error.clone());
                        ctrl_plane_busy.shutdown(&error).await;
                        end_notify_ctrl.notify_one();
                        break;
                    }
                    continue;
                }
                StdinControlFrame::Cancel(request_id) => {
                    resolver_plane_for_cancel.cancel_inbound_request(&request_id);
                    continue;
                }
                StdinControlFrame::Request(frame) => {
                    let request_id = frame.string_at("/request_id").unwrap_or("").to_owned();
                    let subtype = frame.string_at("/request/subtype").unwrap_or("").to_owned();
                    let init_commands = if subtype == "initialize" {
                        match init_command_visibility() {
                            Ok(visibility) => {
                                init_commands_dispatcher.refresh_command_snapshot().await;
                                let session = initialize_commands::Session::for_control(
                                    init_entrypoint.as_deref(),
                                    ctrl_orch.as_ref(),
                                )
                                .await;
                                let registry = init_commands_registry.read().await;
                                initialize_commands::collect(&registry, &visibility, session)
                            }
                            Err(error) => {
                                let request_source = frame
                                    .subprojection("/request_id")
                                    .unwrap_or_else(|_| request_id.clone().into());
                                if let Err(delivery_error) = ctrl_plane.reply_error_projected(
                                    request_source,
                                    format!("Failed to load command visibility settings: {error}")
                                        .into(),
                                ) {
                                    ctrl_execution_errors
                                        .lock()
                                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                                        .push(delivery_error.to_string());
                                    ctrl_plane_busy.shutdown(&delivery_error.to_string()).await;
                                    end_notify_ctrl.notify_one();
                                    break;
                                }
                                continue;
                            }
                        }
                    } else {
                        Vec::new()
                    };
                    let (fast_mode_state, fast_mode_disabled_reason) = if subtype == "initialize" {
                        let session = ctrl_orch.session();
                        let session = session.lock().await;
                        query_fast_mode(
                            &ctrl_orch,
                            ctrl_services.as_ref(),
                            &session.model,
                            session.model_profile.as_deref(),
                            sdk_fast_mode_opt_in,
                        )
                    } else {
                        (fast_mode_state, fast_mode_disabled_reason)
                    };
                    if let Err(error) = dispatch_control_request(
                        &subtype,
                        &request_id,
                        &frame,
                        &ctrl_plane,
                        &cancel_tx_clone,
                        &ctrl_lifecycle,
                        &ctrl_orch,
                        &ctrl_tasks,
                        &ctrl_session_cwd,
                        &ctrl_plane_busy,
                        &end_notify_ctrl,
                        &init_commands,
                        &init_agents,
                        &init_models,
                        &init_account,
                        ctrl_sandbox.load(std::sync::atomic::Ordering::Acquire),
                        fast_mode_state,
                        fast_mode_disabled_reason,
                        &ctrl_file_suggestions,
                        &ctrl_prompt_suggestions,
                        ctrl_services.as_ref(),
                        &ctrl_auxiliary_tasks,
                        &ctrl_execution_errors,
                    )
                    .await
                    {
                        ctrl_execution_errors
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .push(error.to_string());
                        ctrl_plane_busy.shutdown(&error.to_string()).await;
                        end_notify_ctrl.notify_one();
                        break;
                    }
                    if subtype == "end_session" {
                        break;
                    }
                }
            }
        }
    }));

    // ④ Consume user turns sequentially through the orchestrator.
    let betas = argv.betas.clone().unwrap_or_default();
    let mut last_turn_err: Option<orchestrator::OrchestratorError> = None;
    let mut had_any_turn = false;
    let mut publisher = NativeQueryResultPublisher {
        runtime,
        stream: &stream,
        prompt_suggestions: prompt_suggestions.clone(),
        suggestion_turn_origin: None,
        input_status: Some(reader_status.clone()),
        result_hold: Default::default(),
        max_budget_usd: argv.max_budget_usd,
        sdk_fast_mode_opt_in,
        fast_mode_state,
        fast_mode_disabled_reason,
        betas: &betas,
        next_index: 0,
        last_error_published: false,
        last_result_failed: false,
    };
    // Per-toolUseID orphaned-permission dedup (twin of claude-code's
    // `handledOrphanedToolUseIds` Set, print.ts:2766/5272/5287): each DISTINCT
    // unresolved tool_use recovers once; a same-id re-delivery is skipped. NOT a
    // session-wide single-shot — a `--resume` that lost several `can_use_tool`
    // requests recovers each of them, matching claude-code (whose
    // `hasHandledOrphanedPermission` boolean is a per-command QueryEngine field,
    // not a cross-command cap).
    let mut handled_orphans: std::collections::HashSet<lingxi_core::types::ToolUseId> =
        std::collections::HashSet::new();
    // Disable the orphan `select!` branch once its channel closes (all senders
    // dropped) so a perpetually-ready `recv() → None` can't busy-spin the loop.
    let mut orphan_closed = false;

    let mut explicit_end_session = false;
    let mut mcp_startup = Some(runtime.watch_mcp_startup());
    loop {
        if let StdinReaderStatus::Failed(error) = reader_status.borrow().clone() {
            last_turn_err = Some(orchestrator::OrchestratorError::Internal(error.to_string()));
            break;
        }
        let turn = tokio::select! {
            _ = tokio::time::sleep(std::time::Duration::from_millis(100)) => {
                if runtime.task_registry.has_pending_task_notifications_for(None).await {
                    let _operation = control_plane.lock_operation().await;
                    let cancel = runtime.turn_cancel();
                    publisher.begin_notification_query().await;
                    control_plane.set_active_turn(cancel.clone()).await;
                    let result = runtime.orchestrator.run_task_notification_rewake(runtime.task_registry.as_ref(), cancel).await;
                    control_plane.clear_active_turn().await;
                    let yielded_query_users = runtime
                        .orchestrator
                        .completed_query_user_events()
                        .map(|(yielded_users, _)| yielded_users);
                    if yielded_query_users.is_some() {
                        publisher
                            .publish_query_result(&result, input_rx.len().await, yielded_query_users)
                            .await;
                    } else {
                        // A notification consumed while this wake waited for
                        // turn_gate never started a query. Preserve the
                        // existing no-work result path and don't reuse a stale
                        // query-row count.
                        publisher.publish(&result, input_rx.len().await).await;
                    }
                    if let Err(error) = result { last_turn_err = Some(error); break; }
                } else if had_any_turn && stream.agent_input_replay(runtime.services.as_ref())
                    && input_rx.len().await == 0
                {
                    // Idle wakeups are reserved for the explicitly addressed
                    // socket. The inbox has already checked process identity,
                    // Mod interception, sender permission class and message ID.
                    let _operation = control_plane.lock_operation().await;
                    let session = runtime.orchestrator.current_session_id().await.to_string();
                    if let Some(wake) = super::stream_json::PeerWake::take(&session) {
                        let cancel = runtime.turn_cancel();
                        publisher.begin_query().await;
                        publisher.suggestion_turn_origin = None;
                        let _ = stream.begin_request_markers(None, Vec::new(), false);
                        stream.emit_peer_command(&wake, &session_id_str, "started");
                        stream.emit_init().await;
                        stream.emit_peer_replay(&wake, &session_id_str);
                        control_plane.set_active_turn(cancel.clone()).await;
                        let result = runtime.orchestrator.run_admitted_peer_turn(wake.id, &wake.prompt, cancel).await;
                        control_plane.clear_active_turn().await;
                        publisher.publish_completed_query(&result, input_rx.len().await).await;
                        stream.emit_peer_command(&wake, &session_id_str, "completed");
                        if let Err(error) = result { last_turn_err = Some(error); break; }
                    }
                }
                continue;
            },
            // `end_session` (§2.2 #2): the host asked us to drain + exit.
            _ = end_notify.notified() => { explicit_end_session = true; break; },
            _ = runtime.shutdown.cancelled() => { explicit_end_session = true; break; },
            // ORPHANED PERMISSION recovery, drained BETWEEN turns (the `select!`
            // is not polled while `run_turn_streaming_with_cancel` runs, so an
            // orphan that arrives mid-turn is buffered and recovered after — never
            // concurrently with a turn, since both mutate `session.history`).
            recv = orphan_rx.recv(), if !orphan_closed => match recv {
                Some(cmd) => {
                    let _operation = control_plane.lock_operation().await;
                    let cancel = runtime.turn_cancel();
                    control_plane.set_active_turn(cancel.clone()).await;
                    recover_orphaned_permission(runtime, cmd, &mut handled_orphans, cancel).await;
                    // Cancel tools have unwound; Block tools and result writes
                    // have completed before this owner releases cwd/admission.
                    control_plane.clear_active_turn().await;
                    continue;
                }
                None => {
                    orphan_closed = true;
                    continue;
                }
            },
            recv = input_rx.recv() => match recv {
                Some(StreamInput::User(t)) => t,
                Some(StreamInput::History(history)) => {
                    runtime
                        .orchestrator
                        .append_external_history_message(history.message)
                        .await;
                    if argv.replay_user_messages && history.replay_frame.is_some() {
                        let _ = emit_projected_frame_queued(&outbound_tx, &history.frame_projection);
                    }
                    continue;
                }
                Some(StreamInput::Bash(command)) => {
                    let input = format!("<bash-input>{}</bash-input>", command.command);
                    let _operation = control_plane.lock_operation().await;
                    let cancel = runtime.turn_cancel();
                    control_plane.set_active_turn(cancel.clone()).await;
                    let output = runtime.bash_runner
                        .run_with_cancel(&command.command, cancel).await;
                    // Oracle frame:
                    // `<bash-stdout>..</bash-stdout><bash-stderr>..</bash-stderr>
                    //  <bash-exit-code>N</bash-exit-code>`
                    let result = format!(
                        "<bash-stdout>{}</bash-stdout><bash-stderr>{}</bash-stderr><bash-exit-code>{}</bash-exit-code>",
                        output.stdout, output.stderr, output.exit_code
                    );
                    for content in [input, result] {
                        runtime
                            .orchestrator
                            .append_external_history_message(lingxi_core::types::ConversationMessage::user(
                                lingxi_core::types::MessageId::new(),
                                content.clone(),
                            ))
                            .await;
                        // Match the other history replay paths: this echo is best-effort.
                        let _ = emit_replay_ack_queued(
                            &outbound_tx,
                            &uuid::Uuid::new_v4().to_string(),
                            &Value::String(content),
                            None,
                            &session_id_str,
                        );
                    }
                    // Retain busy and the cwd lease through child settlement
                    // AND its ordered transcript/output publication.
                    control_plane.clear_active_turn().await;
                    continue;
                }
                None => break, // stdin closed or fatal error — exit the loop.
            },
        };
        // Controls remain serviceable while the platform connects. The
        // watcher publishes after replacing both tools and prompt commands,
        // then closes. Its initial zero alone does not mean it has run.
        if let Some(mut startup) = mcp_startup.take() {
            tokio::select! {
                _ = async {
                    while startup.changed().await.is_ok() {
                        if startup.borrow_and_update().pending == 0 { break; }
                    }
                } => {},
                _ = end_notify.notified() => { explicit_end_session = true; break; }
                _ = runtime.shutdown.cancelled() => { explicit_end_session = true; break; }
            }
        }
        // interrupt_cancel_queued_v1: a uuid cancelled while queue-resident
        // must not run — its terminal `cancelled` lifecycle already went out
        // with the interrupt receipt. `on_dequeued` also retires the uuid from
        // the `still_queued` shadow registry.
        queue_lifecycle.record_dequeued();
        if let Err(error) = queue_lifecycle.flush_journal().await {
            last_turn_err = Some(orchestrator::OrchestratorError::Internal(error));
            break;
        }
        if let Some(uuid) = turn.uuid.as_deref() {
            if !queue_lifecycle.queued.on_dequeued(uuid) {
                continue;
            }
        }
        let prompt = content_to_prompt(&turn.content);
        let mut external_message_id = turn
            .uuid
            .as_deref()
            .and_then(lingxi_core::types::MessageId::parse_prefixed);

        if let Some(uuid) = turn.uuid.as_deref() {
            if should_skip_persisted_user_turn(&runtime.orchestrator, uuid).await {
                if argv.replay_user_messages {
                    let _ = emit_replay_ack_projected_queued(
                        &outbound_tx,
                        &turn.frame_projection,
                        &session_id_str,
                    );
                }
                if let Err(error) = emit_dedup_skip_terminal(&queue_lifecycle, uuid) {
                    last_turn_err =
                        Some(orchestrator::OrchestratorError::Internal(error.to_string()));
                    break;
                }
                let _ = queue_lifecycle.queued.take_current_turn_uuids();
                continue;
            }
        }

        if let Err(error) = runtime.flush_prepared_fork_history().await {
            last_turn_err = Some(orchestrator::OrchestratorError::Internal(error));
            break;
        }
        publisher.begin_query().await;
        let primary = turn
            .frame_projection
            .subprojection("/uuid")
            .ok()
            .filter(|value| value.string_at("").is_some_and(|uuid| !uuid.is_empty()));
        let consumed = primary.iter().cloned().collect();
        if let Err(error) = stream.begin_request_markers(primary, consumed, false) {
            last_turn_err = Some(orchestrator::OrchestratorError::Internal(error));
            break;
        }

        // UUID replays are discarded by Claude Code before they reach the
        // query loop. Only a genuinely new query aborts the prior suggestion
        // and makes this a non-empty session.
        had_any_turn = true;
        prompt_suggestions
            .on_command(
                runtime,
                compact_command_instructions(&prompt).is_none(),
                Some(&turn.content),
            )
            .await;
        publisher.suggestion_turn_origin = None;

        // msg_lifecycle_v1: the dequeued command's turn is now dispatching.
        if let Some(uuid) = turn.uuid.as_deref() {
            if let Err(error) =
                queue_lifecycle.emit(uuid, crate::headless::queued_commands::LIFECYCLE_STARTED)
            {
                last_turn_err = Some(orchestrator::OrchestratorError::Internal(error.to_string()));
                break;
            }
        }

        // Manual compact emits its own init at the compaction boundary.
        if compact_command_instructions(&prompt).is_none() {
            stream.emit_live_init(runtime).await;
            runtime.activate_deferred_startup().await;
        }

        // Under --replay-user-messages, re-emit the inbound user frame as
        // isReplay:true (the initial-prompt ack for each new turn). Echo the
        // ORIGINAL uuid + content so the host can correlate the ack.
        if (argv.replay_user_messages || stream.agent_input_replay(runtime.services.as_ref()))
            && compact_command_instructions(&prompt).is_none()
        {
            let mut frame = turn.frame_projection.clone();
            // Use the same generated identity for the public replay and
            // accepted transcript. It is not a client-supplied request marker.
            if turn.uuid.is_none() {
                let id = lingxi_core::types::MessageId::new();
                external_message_id = Some(id);
                frame
                    .set_field("uuid", id.as_uuid().to_string().into())
                    .expect("SDK replay input");
            }
            let _ = emit_replay_ack_projected_queued(&outbound_tx, &frame, &session_id_str);
        }

        // Phase 1: use cancel-aware turn entry point so `interrupt` can abort
        // the in-flight SSE stream. A watcher task bridges the watch channel
        // to the CancellationToken that `run_turn_streaming_with_cancel` consumes.
        //
        // `subscribe()` — NOT `cancel_rx.clone()`: a watch Receiver clone
        // inherits the version its source last SAW, and `cancel_rx` is never
        // awaited, so from turn 2 on (after the end-of-turn `send(false)`
        // below) a clone would satisfy `changed()` immediately with `false`,
        // the bridge would exit, and no later `interrupt` could reach the
        // token. Loop rather than await a single change so a `false` reset
        // racing the turn start does not retire the bridge either.
        let _operation = control_plane.lock_operation().await;
        let cancel = runtime.turn_cancel();
        let cancel_clone = cancel.clone();
        let mut cancel_rx2 = cancel_tx.subscribe();
        let cancel_bridge = tokio::spawn(async move {
            loop {
                if *cancel_rx2.borrow_and_update() {
                    cancel_clone.cancel();
                    return;
                }
                if cancel_rx2.changed().await.is_err() {
                    return;
                }
            }
        });

        // P5 Phase 2: register this turn's token so a `can_use_tool`
        // `deny+interrupt` response (§3.4) can abort the whole turn.
        control_plane.set_active_turn(cancel.clone()).await;

        if let Some(instructions) = compact_command_instructions(&prompt) {
            // A compact command uses zero model turns, but the SDK result
            // still acknowledges the inbound command and its queue position.
            set_result_position(
                runtime,
                &stream,
                input_rx.len().await,
                publisher.next_index,
                None,
                None,
            )
            .await;
            run_stream_compact_command(
                argv,
                runtime,
                &stream,
                instructions,
                turn.uuid.as_deref(),
                cancel.clone(),
            )
            .await;
            runtime.activate_deferred_startup().await;
            publisher.next_index = publisher.next_index.saturating_add(1);
            control_plane.clear_active_turn().await;
            cancel_bridge.abort();
            let _ = queue_lifecycle.queued.take_current_turn_uuids();
            if let Some(uuid) = turn.uuid.as_deref() {
                if let Err(error) = queue_lifecycle
                    .emit(uuid, crate::headless::queued_commands::LIFECYCLE_COMPLETED)
                {
                    let _ = cancel_tx.send(false);
                    last_turn_err =
                        Some(orchestrator::OrchestratorError::Internal(error.to_string()));
                    break;
                }
            }
            let _ = cancel_tx.send(false);
            last_turn_err = None;
            continue;
        }

        // Probe handle: after the turn, `is_cancelled()` distinguishes an
        // interrupt-aborted turn from a completed one (binary `mCo(reason)`).
        let cancel_probe = cancel.clone();
        let goal = goal_content_pointer(&turn.content_projection).and_then(|pointer| {
            let source = if pointer.is_empty() {
                turn.content_projection.clone()
            } else {
                turn.content_projection.subprojection(pointer).ok()?
            };
            parse_goal_command(&source).map(|parsed| (source, parsed.raw_args))
        });
        let goal_started = std::time::Instant::now();
        let goal_dispatch = if let Some((source, args)) = goal {
            Some(dispatch_stream_goal(runtime, &stream, source, args, cancel.clone()).await)
        } else {
            None
        };
        let goal_dispatch = match goal_dispatch {
            Some(Ok(StreamGoalDispatch::Local { display, available })) => {
                let _ = stream.begin_request_markers(None, Vec::new(), false);
                set_result_position(
                    runtime,
                    &stream,
                    input_rx.len().await,
                    publisher.next_index,
                    None,
                    None,
                )
                .await;
                stream
                    .emit_goal_command_result(
                        &runtime.orchestrator.snapshot_cost().await,
                        u64::try_from(goal_started.elapsed().as_millis()).unwrap_or(u64::MAX),
                        &display,
                        available,
                    )
                    .await;
                publisher.next_index = publisher.next_index.saturating_add(1);
                control_plane.clear_active_turn().await;
                cancel_bridge.abort();
                let _ = queue_lifecycle.queued.take_current_turn_uuids();
                if let Some(uuid) = turn.uuid.as_deref() {
                    if let Err(error) = queue_lifecycle
                        .emit(uuid, crate::headless::queued_commands::LIFECYCLE_COMPLETED)
                    {
                        let _ = cancel_tx.send(false);
                        last_turn_err =
                            Some(orchestrator::OrchestratorError::Internal(error.to_string()));
                        break;
                    }
                }
                let _ = cancel_tx.send(false);
                last_turn_err = None;
                continue;
            }
            other => other,
        };
        let turn_result = with_request_span("stream_json", async {
            if let Some(goal) = goal_dispatch {
                match goal {
                    Ok(StreamGoalDispatch::Kickoff(kickoff)) => {
                        run_stream_goal_kickoff(runtime, stream.clone(), kickoff, cancel, false)
                            .await
                    }
                    Err(error) => Err(error),
                    Ok(StreamGoalDispatch::Local { .. }) => {
                        unreachable!("local Goal was already published")
                    }
                }
            } else if let (Some(slot), Some(_schema)) =
                (&runtime.structured_output_slot, &argv.json_schema)
            {
                match execute_structured_output(
                    runtime,
                    &prompt,
                    Vec::new(),
                    Some(&turn),
                    external_message_id,
                    slot,
                    argv.max_budget_usd,
                    cancel,
                    None,
                )
                .await
                {
                    Ok((outcome, value)) => {
                        stream.set_structured_output(value).await;
                        Ok(outcome)
                    }
                    Err(error) => Err(error),
                }
            } else {
                orchestrator::native_user_message_source::with_sdk_frame(
                    turn.uuid.as_ref().and(external_message_id),
                    orchestrator::mod_prompt_origin::with_origin(
                        json!({"kind":"sdk"}),
                        runtime
                            .orchestrator
                            .run_turn_streaming_with_cancel_projected_content(
                                &turn.content_projection,
                                cancel,
                                external_message_id,
                            ),
                    ),
                )
                .await
            }
        })
        .await;
        // The control plane's token is also its busy flag. Release it only
        // after the orchestrator future has naturally completed so Block tools
        // remain protected, but always release it before accepting between-turn
        // control operations such as set_cwd.
        control_plane.clear_active_turn().await;
        // The bridge outlives the turn otherwise (it parks on `changed()`),
        // and the next turn subscribes its own.
        cancel_bridge.abort();
        let consumed_uuids = queue_lifecycle.queued.take_current_turn_uuids();
        let mut terminal_delivery_error = None;
        for uuid in consumed_uuids
            .iter()
            .filter(|uuid| turn.uuid.as_deref() != Some(uuid.as_str()))
        {
            if let Err(error) = emit_turn_terminal_lifecycle(
                &queue_lifecycle,
                Some(uuid),
                &turn_result,
                cancel_probe.is_cancelled(),
            ) {
                terminal_delivery_error = Some(error);
                break;
            }
        }
        if let Some(error) = terminal_delivery_error {
            let _ = cancel_tx.send(false);
            last_turn_err = Some(orchestrator::OrchestratorError::Internal(error.to_string()));
            break;
        }
        publisher
            .publish_completed_query(&turn_result, input_rx.len().await)
            .await;
        if let Err(error) = emit_turn_terminal_lifecycle(
            &queue_lifecycle,
            turn.uuid.as_deref(),
            &turn_result,
            cancel_probe.is_cancelled(),
        ) {
            let _ = cancel_tx.send(false);
            last_turn_err = Some(orchestrator::OrchestratorError::Internal(error.to_string()));
            break;
        }
        match turn_result {
            Ok(_) => {
                // Reset the cancel signal for the next turn.
                let _ = cancel_tx.send(false);
                last_turn_err = None;
            }
            Err(e) => {
                // Reset cancel state regardless.
                let _ = cancel_tx.send(false);
                last_turn_err = Some(e);
                break;
            }
        }
    }

    let malformed_startup_input = match reader_status.borrow().clone() {
        StdinReaderStatus::Failed(error) => {
            let malformed = matches!(error, super::stream_json_input::InputError::MalformedJson);
            last_turn_err = Some(orchestrator::OrchestratorError::Internal(error.to_string()));
            malformed && !had_any_turn && publisher.next_index == 0
        }
        _ => false,
    };
    if explicit_end_session || last_turn_err.is_some() {
        prompt_suggestions.discard();
        stop_print_tasks(runtime).await;
    } else {
        let shutdown = runtime.shutdown.child_token();
        let winding_down = wind_down_print_tasks(
            runtime,
            argv.max_budget_usd,
            shutdown.clone(),
            Some(&control_plane),
            Some(&mut publisher),
        );
        tokio::pin!(winding_down);
        let result = tokio::select! {
            result = &mut winding_down => result,
            _ = end_notify.notified() => {
                shutdown.cancel();
                control_plane.cancel_active_turn().await;
                // Keep polling so Block tools unwind under their normal policy.
                winding_down.await
            }
        };
        if let Err(error) = result {
            last_turn_err = Some(error);
        }
    }

    publisher
        .release_held_results(
            explicit_end_session || last_turn_err.is_some() || runtime.shutdown.is_cancelled(),
        )
        .await;
    // Native HS.settle runs before auxiliary/control-owner teardown.
    if runtime.policy_helper_refusal.current().is_none() {
        prompt_suggestions.settle().await;
        if runtime.policy_helper_refusal.current().is_none() {
            prompt_suggestions.emit_pending(&stream);
        }
    }

    input_rx.close().await;
    reader.stop();
    let _ = reader.join().await;
    if let Err(error) = queue_lifecycle.flush_journal().await {
        last_turn_err = Some(orchestrator::OrchestratorError::Internal(error));
    }
    transport_stop.cancel();
    control_plane.shutdown("Session ended").await;
    if explicit_end_session || last_turn_err.is_some() {
        auxiliary_tasks.abort_and_join().await;
    } else {
        auxiliary_tasks.join().await;
    }

    // Stream teardown (binary `Hkm`): every uuid still queue-resident gets a
    // terminal `discarded` lifecycle — covers both stdin EOF and `end_session`.
    for uuid in queue_lifecycle.queued.drain_for_discard() {
        if let Err(error) =
            queue_lifecycle.emit(&uuid, crate::headless::queued_commands::LIFECYCLE_DISCARDED)
        {
            last_turn_err.get_or_insert_with(|| {
                orchestrator::OrchestratorError::Internal(error.to_string())
            });
        }
    }

    if runtime.policy_helper_refusal.current().is_none()
        && !had_any_turn
        && publisher.next_index == 0
        && last_turn_err.is_none()
    {
        // No user turns received — emit an empty-result envelope.
        let cost = runtime.orchestrator.snapshot_cost().await;
        if runtime.policy_helper_refusal.current().is_some() {
            return exit_codes::RUNTIME_ERROR;
        }
        stream
            .emit_result_success(
                &Utf16JsonProjection::from(""),
                "end_turn",
                &cost,
                fast_mode_state,
                fast_mode_disabled_reason,
                &betas,
            )
            .await;
        let _ = stream.flush().await;
        return exit_codes::SUCCESS;
    }

    if let Some(err) = last_turn_err {
        if malformed_startup_input {
            // The parser has already reported the error to stderr. No query
            // was admitted, so there is no terminal result to publish.
            runtime.record_execution_error(&err.to_string());
        } else if !publisher.last_error_published {
            publisher.publish(&Err(err), input_rx.len().await).await;
        }
        exit_codes::RUNTIME_ERROR
    } else {
        // Every admitted query, including EOF notification wakes, was already
        // published. Closing input does not create a duplicate terminal frame.
        let _ = stream.flush().await;
        if publisher.last_result_failed {
            exit_codes::RUNTIME_ERROR
        } else {
            exit_codes::SUCCESS
        }
    }
}

/// The oracle terminal reason (`In` at the stream-json call site @240906553)
/// for a port turn outcome, so the `command_lifecycle` terminal can run
/// through the real `Njo`/`mCo` split instead of a bare cancel probe.
/// `Cancelled` is the interrupt arm `Wpt` reports as `aborted_streaming`;
/// `MaxTurns` and `EndTurn` are two of `Bxs`'s `completed` arms.
fn turn_outcome_terminal_reason(outcome: &orchestrator::TurnOutcome) -> &'static str {
    match outcome {
        orchestrator::TurnOutcome::Cancelled => "aborted_streaming",
        orchestrator::TurnOutcome::MaxTurns => "max_turns",
        orchestrator::TurnOutcome::EndTurn => "completed",
    }
}

/// A persisted UUID is a duplicate only after its turn has been answered.
/// Cold `--resume` can redeliver a still-unanswered row, including a Native
/// shutdown-marker tail; that query reuses the existing row in the orchestrator.
pub(super) async fn should_skip_persisted_user_turn(
    orchestrator: &orchestrator::ConversationOrchestrator,
    uuid: &str,
) -> bool {
    orchestrator.session_contains_message_uuid(uuid).await
        && !orchestrator.session_message_turn_is_unanswered(uuid).await
}

/// msg_lifecycle_v1 terminal for a command the resume dedup skipped — the
/// binary's stdin dedup arm @246492139, right after the replay ack:
///
/// ```js
/// if(bi&&!Ma&&!Br) e.onCommandLifecycle?.(dt.uuid,"completed"),Qwt.delete(dt.uuid)
/// ```
///
/// `bi` is `mUo` (the message is already in the session file). Without this the
/// uuid would get `queued` and nothing else: `on_dequeued` already retired it
/// from the shadow registry, so teardown's `discarded` sweep can no longer see
/// it and a host awaiting the terminal hangs. The `!Br` guard (`hUo` = turn
/// UNANSWERED ⇒ re-execute) has no port surface — this branch skips the turn
/// unconditionally, so the command is terminal either way.
pub(super) fn emit_dedup_skip_terminal(
    lifecycle: &crate::headless::queued_commands::QueueLifecycle,
    uuid: &str,
) -> Result<(), crate::headless::stream_json_input::InputError> {
    lifecycle.emit(uuid, crate::headless::queued_commands::LIFECYCLE_COMPLETED)
}

/// msg_lifecycle_v1 terminal for a finished turn's own uuid — the stream-json
/// call site @240906553:
///
/// ```js
/// if(gt.uuid!==void 0)_r=Fe(gt.uuid, rn!==null?"cancelled":Njo(In,Nn))
/// ```
///
/// `rn` is a THROWN turn error, `In` the turn's terminal reason, `Nn` the
/// abort-signal state. A turn that threw is `cancelled` outright; otherwise
/// the reason runs through `Njo`/`mCo`. `Err(_)` is the thrown arm here —
/// `MaxTurnsReached` never reaches it (conversation.rs folds it into
/// `Ok(TurnOutcome::MaxTurns)`), which is why `max_turns` keeps `completed`.
fn emit_turn_terminal_lifecycle(
    lifecycle: &crate::headless::queued_commands::QueueLifecycle,
    uuid: Option<&str>,
    turn_result: &Result<orchestrator::TurnOutcome, orchestrator::OrchestratorError>,
    aborted: bool,
) -> Result<(), crate::headless::stream_json_input::InputError> {
    let Some(uuid) = uuid else { return Ok(()) };
    let state = match turn_result {
        Err(_) => crate::headless::queued_commands::LIFECYCLE_CANCELLED,
        Ok(outcome) => crate::headless::queued_commands::terminal_lifecycle_state(
            Some(turn_outcome_terminal_reason(outcome)),
            aborted,
        ),
    };
    lifecycle.emit(uuid, state)
}

/// Render the validated capture from the existing query driver in text mode.
async fn run_structured_output(
    runtime: &Runtime,
    prompt: &str,
    slot: &orchestrator::structured_output::StructuredOutputSlot,
    images: Vec<lingxi_core::types::ImageSource>,
    max_budget_usd: Option<f64>,
    sink: &dyn OutputSink,
) -> i32 {
    match execute_structured_output(
        runtime,
        prompt,
        images,
        None,
        None,
        slot,
        max_budget_usd,
        runtime.turn_cancel(),
        Some(sink),
    )
    .await
    {
        Ok((_, Some(value))) => match value.to_json_string() {
            Ok(json) => {
                let _ = runtime.stdout.write_line(&json).await;
                exit_codes::SUCCESS
            }
            Err(error) => {
                runtime.record_execution_error(&error);
                if runtime.policy_helper_refusal.current().is_none() {
                    sink.error("structured_output", &error.to_string()).await;
                }
                exit_codes::RUNTIME_ERROR
            }
        },
        Ok((_, None)) => exit_codes::SUCCESS,
        Err(error) => {
            runtime.record_execution_error(&error);
            if runtime.policy_helper_refusal.current().is_none() {
                sink.error(
                    if stream_json_error_subtype(&error) == "error_max_structured_output_retries" {
                        "structured_output"
                    } else {
                        "runtime"
                    },
                    &error.to_string(),
                )
                .await;
            }
            exit_codes::RUNTIME_ERROR
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn execute_structured_output(
    runtime: &Runtime,
    prompt: &str,
    images: Vec<lingxi_core::types::ImageSource>,
    sdk_turn: Option<&super::stream_json_input::UserTurn>,
    message_id: Option<lingxi_core::types::MessageId>,
    slot: &orchestrator::structured_output::StructuredOutputSlot,
    max_budget_usd: Option<f64>,
    cancel: tokio_util::sync::CancellationToken,
    sink: Option<&dyn OutputSink>,
) -> Result<(orchestrator::TurnOutcome, Option<Utf16JsonProjection>), orchestrator::OrchestratorError>
{
    if let Ok(mut value) = slot.lock() {
        *value = None;
    }
    if let Some(sink) = sink {
        sink.turn_start().await;
    }
    // Schema validation and retry admission belong to the existing query
    // driver. Re-entering run_turn here would create another user message,
    // rerun UserPromptSubmit, and reset the query's limits and identity.
    let outcome = if let Some(turn) = sdk_turn {
        orchestrator::native_user_message_source::with_sdk_frame(
            turn.uuid.as_ref().and(message_id),
            orchestrator::mod_prompt_origin::with_origin(
                json!({"kind":"sdk"}),
                runtime
                    .orchestrator
                    .run_turn_streaming_with_cancel_projected_content(
                        &turn.content_projection,
                        cancel.clone(),
                        message_id,
                    ),
            ),
        )
        .await
    } else {
        orchestrator::native_user_message_source::with_sdk_source(
            orchestrator::mod_prompt_origin::with_origin(
                json!({"kind":"sdk"}),
                runtime
                    .orchestrator
                    .run_turn_streaming_with_cancel_image_sources_and_message_id(
                        prompt,
                        images,
                        cancel.clone(),
                        message_id,
                    ),
            ),
        )
        .await
    };
    stop_background_agents_at_budget(
        max_budget_usd,
        runtime.orchestrator.as_ref(),
        runtime.task_registry.as_ref(),
        &runtime.output,
    )
    .await;
    let interrupted =
        matches!(outcome, Ok(orchestrator::TurnOutcome::Cancelled)) || cancel.is_cancelled();
    runtime
        .execution_interrupted
        .store(interrupted, std::sync::atomic::Ordering::Release);
    let captured = slot.lock().ok().and_then(|mut value| value.take());
    if interrupted {
        // A cancelled SDK turn may be followed by other queued requests.
        // Preserve the normal interruption result and discard any partial schema.
        if sdk_turn.is_some() && outcome.is_ok() {
            return Ok((orchestrator::TurnOutcome::Cancelled, None));
        }
        return Err(orchestrator::OrchestratorError::Internal(
            "Structured output execution interrupted".into(),
        ));
    }
    Ok((outcome?, captured))
}

#[inline(never)]
fn run_slash_dispatch_future<'a>(
    input: &'a Utf16JsonProjection,
    runtime: &'a Runtime,
) -> futures::future::BoxFuture<'a, SlashDispatchResult> {
    let context = command_api::ModCommandRunContext {
        origin: serde_json::json!({"kind":"sdk"}),
        is_fullscreen: false,
        columns: 80,
    };
    let cancellation = runtime.turn_cancel();
    Box::pin(command_api::with_mod_command_context(
        context,
        runtime
            .dispatcher
            .dispatch_headless(input.clone(), cancellation),
    ))
}

#[inline(never)]
fn run_fallback_prompt_turn_future<'a>(
    runtime: &'a Runtime,
    prompt: Utf16JsonProjection,
    request_context: Vec<Utf16JsonProjection>,
    transcript_attachment: Option<orchestrator::RequestContextTranscriptAttachment>,
    max_budget_usd: Option<f64>,
    no_stream: bool,
    sink: &'a dyn OutputSink,
) -> futures::future::BoxFuture<'a, i32> {
    Box::pin(run_fallback_prompt_turn(
        runtime,
        prompt,
        request_context,
        transcript_attachment,
        max_budget_usd,
        no_stream,
        sink,
    ))
}

#[inline(never)]
fn run_slash_as_turn_future<'a>(
    runtime: &'a Runtime,
    prompt: Utf16JsonProjection,
    max_budget_usd: Option<f64>,
    no_stream: bool,
    sink: &'a dyn OutputSink,
) -> futures::future::BoxFuture<'a, i32> {
    Box::pin(async move {
        sink.turn_start().await;
        let cancel = runtime.turn_cancel();
        let turn_result = if no_stream {
            Box::pin(orchestrator::native_user_message_source::with_sdk_source(
                orchestrator::mod_prompt_origin::with_origin(
                    serde_json::json!({"kind":"sdk"}),
                    runtime.orchestrator.run_turn_with_cancel(prompt, cancel),
                ),
            ))
            .await
        } else {
            Box::pin(orchestrator::native_user_message_source::with_sdk_source(
                orchestrator::mod_prompt_origin::with_origin(
                    serde_json::json!({"kind":"sdk"}),
                    runtime
                        .orchestrator
                        .run_turn_streaming_with_cancel_image_sources(&prompt, Vec::new(), cancel),
                ),
            ))
            .await
        };
        stop_background_agents_at_budget(
            max_budget_usd,
            runtime.orchestrator.as_ref(),
            runtime.task_registry.as_ref(),
            &runtime.output,
        )
        .await;
        runtime.execution_interrupted.store(
            matches!(&turn_result, Ok(orchestrator::TurnOutcome::Cancelled)),
            std::sync::atomic::Ordering::Release,
        );
        match turn_result {
            Ok(_outcome) => exit_codes::SUCCESS,
            Err(error) => {
                runtime.record_execution_error(&error);
                if runtime.policy_helper_refusal.current().is_none() {
                    sink.error("runtime", &error.to_string()).await;
                }
                exit_codes::RUNTIME_ERROR
            }
        }
    })
}

#[inline(never)]
fn run_slash_skill_as_turn_future<'a>(
    runtime: &'a Runtime,
    command: Utf16JsonProjection,
    body: Utf16JsonProjection,
    hook_messages: Vec<Utf16JsonProjection>,
    skill: Option<lingxi_core::host::SlashSkillIdentity>,
    max_budget_usd: Option<f64>,
    no_stream: bool,
    sink: &'a dyn OutputSink,
) -> futures::future::BoxFuture<'a, i32> {
    Box::pin(async move {
        sink.turn_start().await;
        let cancel = runtime.turn_cancel();
        let inputs = orchestrator::skill_prompt_inputs(command, body, hook_messages, skill);
        let turn_result = if no_stream {
            Box::pin(orchestrator::native_user_message_source::with_sdk_source(
                orchestrator::mod_prompt_origin::with_origin(
                    serde_json::json!({"kind":"sdk"}),
                    runtime
                        .orchestrator
                        .run_queued_prompt_batch_batched(inputs, cancel),
                ),
            ))
            .await
        } else {
            Box::pin(orchestrator::native_user_message_source::with_sdk_source(
                orchestrator::mod_prompt_origin::with_origin(
                    serde_json::json!({"kind":"sdk"}),
                    runtime.orchestrator.run_queued_prompt_batch(inputs, cancel),
                ),
            ))
            .await
        };
        stop_background_agents_at_budget(
            max_budget_usd,
            runtime.orchestrator.as_ref(),
            runtime.task_registry.as_ref(),
            &runtime.output,
        )
        .await;
        runtime.execution_interrupted.store(
            matches!(&turn_result, Ok(orchestrator::TurnOutcome::Cancelled)),
            std::sync::atomic::Ordering::Release,
        );
        match turn_result {
            Ok(_outcome) => exit_codes::SUCCESS,
            Err(error) => {
                runtime.record_execution_error(&error);
                if runtime.policy_helper_refusal.current().is_none() {
                    sink.error("runtime", &error.to_string()).await;
                }
                exit_codes::RUNTIME_ERROR
            }
        }
    })
}

#[inline(never)]
fn run_unknown_slash_fallback_future<'a>(
    runtime: &'a Runtime,
    input: Utf16JsonProjection,
    name: Utf16JsonProjection,
    suggestion: Option<Utf16JsonProjection>,
    max_budget_usd: Option<f64>,
    no_stream: bool,
    sink: &'a dyn OutputSink,
) -> futures::future::BoxFuture<'a, i32> {
    Box::pin(async move {
        let catalog = runtime.headless_command_catalog().await;
        let reminder =
            command_api::render_unknown_command_reminder(&name, suggestion.as_ref(), &catalog);
        let attachment = unknown_command_fallback_attachment(
            &name,
            suggestion.as_ref(),
            &catalog,
            reminder.clone(),
        );
        run_fallback_prompt_turn_future(
            runtime,
            input,
            vec![reminder],
            Some(attachment),
            max_budget_usd,
            no_stream,
            sink,
        )
        .await
    })
}

/// Dispatch a `/command [args]` line through the registry with the print-mode budget.
async fn run_slash_command_with_budget(
    input: &Utf16JsonProjection,
    runtime: &Runtime,
    max_budget_usd: Option<f64>,
    no_stream: bool,
    sink: &dyn OutputSink,
) -> i32 {
    // Unknown headless commands normally fall back to a model turn. A stale
    // invocation of a disabled feature must never submit the user's prompt.
    if !lingxi_core::host::fusion::FUSION_AVAILABLE && fusion::dispatches_to_fusion_command(input) {
        sink.error("command", "This command is unavailable.").await;
        return exit_codes::RUNTIME_ERROR;
    }
    match run_slash_dispatch_future(input, runtime).await {
        SlashDispatchResult::Failed { diagnostic } => {
            let message = diagnostic
                .string_at("/message")
                .or_else(|| diagnostic.string_at(""))
                .unwrap_or("command settings failed");
            runtime.record_execution_error(message);
            sink.error("command", message).await;
            exit_codes::RUNTIME_ERROR
        }
        SlashDispatchResult::Handled { display } => {
            let display_text = display.string_at("").unwrap_or_default();
            sink.command_output_source("", &display).await;
            // G002: `/fusion` spawns a background `local_fusion` task and
            // returns `Handled` immediately (design: no auto-turn). In print
            // mode nothing else keeps the process alive, so without this the
            // worker (and every dispatched panel) died with the process and
            // the user got only a 9-char task id for a run that may never
            // have produced output. `SlashDispatchResult` carries no
            // structured task id (§0: not this package's type to widen), so
            // recover it from the `/fusion` `Done` display's own format
            // (`fusion_command.rs`: `"{task_id}  {preset}  {scope}"`) and
            // await that one task to a terminal status before returning.
            match local_fusion_task_id_to_await(input, display_text) {
                Some(task_id) => {
                    let outcome = Box::pin(await_local_fusion_result(
                        task_id,
                        runtime.task_registry.as_ref(),
                        sink,
                    ))
                    .await;
                    fusion_result_exit_code(outcome.as_ref())
                }
                None => fusion_spawn_failure_exit_code(input, display_text),
            }
        }
        // A prompt-expanding command (`/loop`, Markdown/Plugin): run the expanded
        // prompt AS a turn through the orchestrator (claude-code `type: "prompt"`)
        // instead of just printing it, so a `/loop` invocation actually schedules
        // + executes.
        SlashDispatchResult::RunAsTurn { prompt } => {
            run_slash_as_turn_future(runtime, prompt, max_budget_usd, no_stream, sink).await
        }
        SlashDispatchResult::RunSkillAsTurn {
            command,
            body,
            hook_messages,
            skill,
        } => {
            run_slash_skill_as_turn_future(
                runtime,
                command,
                body,
                hook_messages,
                skill,
                max_budget_usd,
                no_stream,
                sink,
            )
            .await
        }
        SlashDispatchResult::Unknown {
            name, suggestion, ..
        } => {
            run_unknown_slash_fallback_future(
                runtime,
                input.clone(),
                name,
                suggestion,
                max_budget_usd,
                no_stream,
                sink,
            )
            .await
        }
        SlashDispatchResult::ParseFailure { input } => {
            run_fallback_prompt_turn_future(
                runtime,
                input,
                Vec::new(),
                None,
                max_budget_usd,
                no_stream,
                sink,
            )
            .await
        }
        SlashDispatchResult::NotASlashCommand => {
            // Defensive: only reached when caller violated the slash-prefix
            // contract.
            runtime.record_execution_error("not a slash command (internal error)");
            if runtime.policy_helper_refusal.current().is_none() {
                sink.error("runtime", "not a slash command (internal error)")
                    .await;
            }
            exit_codes::RUNTIME_ERROR
        }
    }
}

fn unknown_command_fallback_attachment(
    command_name: &Utf16JsonProjection,
    suggestion: Option<&Utf16JsonProjection>,
    catalog: &command_api::HeadlessCommandCatalog,
    rendered: Utf16JsonProjection,
) -> orchestrator::RequestContextTranscriptAttachment {
    let available_names = Utf16JsonProjection::array(
        command_api::native_unknown_command_fallback_available_names(catalog),
    )
    .expect("command catalog names form a JSON array");
    let available_count = Utf16JsonProjection::parse(&catalog.available_command_count.to_string())
        .expect("command count is a JSON number");
    let mut fields = vec![
        ("type".to_owned(), "unknown_command_fallback".into()),
        ("commandName".to_owned(), command_name.clone()),
    ];
    if let Some(suggestion) = command_api::native_unknown_command_fallback_suggestion(suggestion) {
        fields.push(("suggestion".to_owned(), suggestion));
    }
    fields.extend([
        ("availableCommandNames".to_owned(), available_names),
        ("availableCommandCount".to_owned(), available_count),
    ]);
    let payload =
        Utf16JsonProjection::object(fields).expect("unknown command fallback is a JSON object");
    let rendered = Utf16JsonProjection::object(vec![("content".to_owned(), rendered)])
        .and_then(|line| Utf16JsonProjection::array(vec![line]))
        .expect("unknown command rendered view is a content array");
    orchestrator::RequestContextTranscriptAttachment {
        message_id: lingxi_core::types::MessageId::new(),
        payload,
        rendered,
        // Native keeps renderedRole=user; isMeta is mapped independently from the payload type.
        rendered_role: "user",
    }
}

async fn run_fallback_prompt_turn(
    runtime: &Runtime,
    prompt: Utf16JsonProjection,
    request_context: Vec<Utf16JsonProjection>,
    transcript_attachment: Option<orchestrator::RequestContextTranscriptAttachment>,
    max_budget_usd: Option<f64>,
    no_stream: bool,
    sink: &dyn OutputSink,
) -> i32 {
    sink.turn_start().await;
    let cancel = runtime.turn_cancel();
    let result = if no_stream {
        Box::pin(orchestrator::native_user_message_source::with_sdk_source(
            orchestrator::mod_prompt_origin::with_origin(
                json!({"kind":"sdk"}),
                runtime.orchestrator.run_turn_with_request_context(
                    prompt,
                    request_context,
                    transcript_attachment,
                    cancel,
                ),
            ),
        ))
        .await
    } else {
        Box::pin(orchestrator::native_user_message_source::with_sdk_source(
            orchestrator::mod_prompt_origin::with_origin(
                json!({"kind":"sdk"}),
                runtime
                    .orchestrator
                    .run_turn_streaming_with_request_context(
                        prompt,
                        request_context,
                        transcript_attachment,
                        cancel,
                    ),
            ),
        ))
        .await
    };
    stop_background_agents_at_budget(
        max_budget_usd,
        runtime.orchestrator.as_ref(),
        runtime.task_registry.as_ref(),
        &runtime.output,
    )
    .await;
    runtime.execution_interrupted.store(
        matches!(&result, Ok(orchestrator::TurnOutcome::Cancelled)),
        std::sync::atomic::Ordering::Release,
    );
    match result {
        Ok(_) => exit_codes::SUCCESS,
        Err(error) => {
            runtime.record_execution_error(&error);
            if runtime.policy_helper_refusal.current().is_none() {
                sink.error("runtime", &error.to_string()).await;
            }
            exit_codes::RUNTIME_ERROR
        }
    }
}

/// Request normal cancellation of retained print tasks without dropping their
/// execution futures. The owning service continues polling settlement.
pub(super) async fn shutdown_tasks(runtime: &Runtime) {
    runtime.orchestrator.cancel_sdk_mcp_authentication();
    stop_print_tasks(runtime).await;
}

#[cfg(test)]
#[path = "run/tests.rs"]
mod tests;

#[cfg(test)]
#[path = "run/init_command_projection_test.rs"]
mod init_command_projection_test;

#[cfg(test)]
#[path = "run/orphan_lifecycle_tests.rs"]
mod orphan_lifecycle_tests;

#[cfg(test)]
#[path = "run/stdio_lifecycle_tests.rs"]
mod stdio_lifecycle_tests;

#[cfg(test)]
#[path = "run/ui_lifecycle_tests.rs"]
mod ui_lifecycle_tests;

#[cfg(test)]
#[path = "run/native_proactivity_control_tests.rs"]
mod native_proactivity_control_tests;

#[cfg(test)]
#[path = "run/native_commands_295_replay_test.rs"]
mod native_commands_295_replay_tests;

#[cfg(test)]
#[path = "run/prompt_suggestion_tests.rs"]
mod prompt_suggestion_tests;

async fn set_result_position(
    runtime: &Runtime,
    stream: &StreamJsonStream,
    queued: usize,
    index: u64,
    cancelled_print_query: Option<&CancelledPrintQueryResult>,
    yielded_query_users: Option<u64>,
) {
    let metrics = runtime.orchestrator.completed_turn_metrics();
    let subagent_stats = runtime.agent_session_statistics().await;
    let api_error_stop_reason = metrics
        .as_ref()
        .and_then(|metrics| metrics.api_error_stop_reason.clone());
    let api_error = api_error_stop_reason.is_some();
    let terminal_reason = api_error.then(|| {
        metrics
            .as_ref()
            .and_then(|metrics| metrics.api_error_terminal_reason.clone())
            .unwrap_or_else(|| "api_error".into())
    });
    stream
        .set_result_metadata(crate::headless::stream_json::StreamJsonResultMetadata {
            is_error: api_error || cancelled_print_query.is_some(),
            terminal_reason: cancelled_print_query
                .map(|result| result.terminal_reason.clone())
                .or(terminal_reason),
            queued_turn_count: u64::try_from(queued).unwrap_or(u64::MAX),
            result_index: index,
            num_turns: cancelled_print_query
                .map(|result| result.num_turns)
                .or_else(|| {
                    native_print_query_num_turns(
                        yielded_query_users,
                        metrics.as_ref().map(|value| u64::from(value.num_turns)),
                    )
                }),
            api_error_status: metrics.as_ref().and_then(|value| value.api_error_status),
            stop_reason: if let Some(cancelled) = cancelled_print_query {
                // Preserve Native's null stop reason for cancellation; do not
                // fall through to unrelated API-error metadata.
                cancelled.stop_reason.clone()
            } else {
                api_error_stop_reason.or_else(|| metrics.and_then(|value| value.model_stop_reason))
            },
            subagent_stats: subagent_stats.map(|stats| {
                serde_json::to_value(stats).expect("agent statistics are JSON scalars")
            }),
            ..Default::default()
        })
        .await;
}

fn cancelled_print_query_result(
    runtime: &Runtime,
    result: &Result<orchestrator::TurnOutcome, orchestrator::OrchestratorError>,
) -> Option<CancelledPrintQueryResult> {
    let query_user_events = runtime.orchestrator.completed_query_user_events();
    let stop_reason = runtime
        .orchestrator
        .completed_turn_metrics()
        .and_then(|metrics| metrics.model_stop_reason);
    cancelled_print_query_result_from_events(result, query_user_events, stop_reason)
}

fn cancelled_print_query_result_from_events(
    result: &Result<orchestrator::TurnOutcome, orchestrator::OrchestratorError>,
    query_user_events: Option<(u64, Option<orchestrator::QueryUserInterruptionKind>)>,
    stop_reason: Option<String>,
) -> Option<CancelledPrintQueryResult> {
    if !matches!(result, Ok(orchestrator::TurnOutcome::Cancelled)) {
        return None;
    }
    let (yielded_users, interruption) = query_user_events?;
    let terminal_reason = match interruption? {
        orchestrator::QueryUserInterruptionKind::Streaming => "aborted_streaming",
        orchestrator::QueryUserInterruptionKind::Tools => "aborted_tools",
    };
    let num_turns = native_print_query_num_turns(Some(yielded_users), None)?;
    // Native ZVo deliberately suppresses the execution diagnostic when the
    // final query stop reason was end_turn.
    if stop_reason.as_deref() == Some("end_turn") {
        return None;
    }
    Some(CancelledPrintQueryResult {
        diagnostic: format!(
            "[ede_diagnostic] result_type=user last_content_type=n/a stop_reason={}",
            stop_reason.as_deref().unwrap_or("null")
        ),
        num_turns,
        terminal_reason: terminal_reason.to_owned(),
        stop_reason,
    })
}

/// Native's public print result count is query-local: start at one, then add
/// each yielded user row. It is distinct from the orchestrator's admitted
/// model-turn count, which may stay unchanged for an in-place refusal retry.
fn native_print_query_num_turns(
    yielded_query_users: Option<u64>,
    fallback_turn_count: Option<u64>,
) -> Option<u64> {
    yielded_query_users
        .and_then(|yielded_users| yielded_users.checked_add(1))
        .or(fallback_turn_count)
}

#[cfg(test)]
mod result_publication_tests {
    use super::*;
    use crate::headless::io::Output;
    use lingxi_core::host::task_registry::{TaskCreateInput, TaskRegistryHandle};
    use orchestrator::test_support::*;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt};

    const USER_INTERRUPTION_MESSAGE: &str = "[Request interrupted by user]";
    const USER_INTERRUPTION_FOR_TOOL_USE_MESSAGE: &str =
        "[Request interrupted by user for tool use]";

    #[test]
    fn print_result_num_turns_counts_yielded_users_not_admitted_model_turns() {
        // A same-model refusal retry yields the meta nudge as a user row but
        // does not consume a second admitted model turn.
        assert_eq!(native_print_query_num_turns(Some(1), Some(1)), Some(2));
        assert_eq!(native_print_query_num_turns(Some(0), Some(1)), Some(1));
        assert_eq!(native_print_query_num_turns(Some(2), Some(4)), Some(3));
        assert_eq!(native_print_query_num_turns(None, Some(4)), Some(4));
        assert_eq!(native_print_query_num_turns(None, None), None);
    }

    #[test]
    fn print_cancellation_projection_uses_yielded_user_events_and_native_guards() {
        let cancelled = Ok(orchestrator::TurnOutcome::Cancelled);
        let streaming = cancelled_print_query_result_from_events(
            &cancelled,
            Some((2, Some(orchestrator::QueryUserInterruptionKind::Streaming))),
            None,
        )
        .expect("streaming interruption is an execution diagnostic");
        assert_eq!(streaming.terminal_reason, "aborted_streaming");
        assert_eq!(streaming.num_turns, 3);
        assert_eq!(
            streaming.diagnostic,
            "[ede_diagnostic] result_type=user last_content_type=n/a stop_reason=null"
        );

        let tools = cancelled_print_query_result_from_events(
            &cancelled,
            Some((1, Some(orchestrator::QueryUserInterruptionKind::Tools))),
            Some("tool_use".into()),
        )
        .expect("tool interruption retains the provider stop reason");
        assert_eq!(tools.terminal_reason, "aborted_tools");
        assert_eq!(tools.num_turns, 2);
        assert_eq!(tools.stop_reason.as_deref(), Some("tool_use"));
        assert!(tools.diagnostic.ends_with("stop_reason=tool_use"));

        assert!(
            cancelled_print_query_result_from_events(&cancelled, Some((1, None)), None).is_none()
        );
        assert!(cancelled_print_query_result_from_events(
            &cancelled,
            Some((1, Some(orchestrator::QueryUserInterruptionKind::Streaming))),
            Some("end_turn".into()),
        )
        .is_none());
        assert!(cancelled_print_query_result_from_events(
            &Ok(orchestrator::TurnOutcome::EndTurn),
            Some((1, Some(orchestrator::QueryUserInterruptionKind::Streaming))),
            None,
        )
        .is_none());
    }

    #[tokio::test]
    async fn cancelled_structured_sdk_turn_is_not_a_fatal_protocol_error() {
        let root = tempfile::tempdir().unwrap();
        let stream = Arc::new(StreamJsonStream::new_placeholder(Output::new(
            tokio::io::sink(),
        )));
        let runtime = super::tests::fixture_runtime(stream, root.path()).await;
        let turn = crate::headless::stream_json_input::UserTurn {
            content: json!("cancel me"),
            content_projection: "cancel me".into(),
            frame_projection: Utf16JsonProjection::plain(json!({
                "type":"user","message":{"role":"user","content":"cancel me"}
            })),
            uuid: None,
            queue_delivery: None,
        };
        let slot = orchestrator::structured_output::StructuredOutputSlot::default();
        let cancel = tokio_util::sync::CancellationToken::new();
        cancel.cancel();
        let outcome = execute_structured_output(
            &runtime,
            "cancel me",
            vec![],
            Some(&turn),
            None,
            &slot,
            None,
            cancel,
            None,
        )
        .await;
        assert!(
            matches!(outcome, Ok((orchestrator::TurnOutcome::Cancelled, None))),
            "{outcome:?}"
        );
        assert!(slot.lock().unwrap().is_none());
    }

    #[test]
    fn sdk_service_identity_follows_the_selected_profile() {
        let profile = |name: &str, endpoint: &str| {
            json!({
                "provider_id":"anthropic_first_party", "profile_name":name, "base_url":endpoint,
                "protocol":"anthropic_messages", "auth":"api_key", "credential":{"type":"host_managed","id":"key"},
                "models":[{"display_model":"claude-test","request_model":"claude-test","billing_model":"claude-test",
                    "capabilities":{"streaming":true,"tools":false,"vision":false,"documents":false,
                        "reasoning":false,"structured_output":false}}]
            })
        };
        let catalog = llm_runtime::ModelRuntime::from_config(serde_json::from_value(json!({
            "providers":[profile("direct","https://api.anthropic.com/"),profile("gateway","https://gateway.example.com")]
        })).unwrap()).unwrap();
        assert!(served_by_anthropic(&catalog, "claude-test", Some("direct")));
        assert!(!served_by_anthropic(
            &catalog,
            "claude-test",
            Some("gateway")
        ));
    }

    #[tokio::test]
    async fn sdk_init_refreshes_route_and_sandbox_between_queries() {
        let root = tempfile::tempdir().unwrap();
        let (output, receive) = tokio::io::duplex(128 * 1024);
        let stream = Arc::new(StreamJsonStream::new_placeholder(Output::new(output)));
        let runtime = super::tests::fixture_runtime(stream.clone(), root.path()).await;
        let session = runtime.orchestrator.session();
        let session_id = session.lock().await.session_id.as_uuid().to_string();
        stream
            .set_init_params(build_init_params(
                &session_id,
                vec![],
                vec![],
                "stale",
                &llm_runtime::CredentialSource::Unknown,
                "default",
                vec![],
                vec![],
                vec![],
                vec![],
                "default",
                None,
                "on",
                None,
                init_host_metadata(&runtime),
            ))
            .await;
        stream.ensure_drain_started().await;
        let mut publisher = NativeQueryResultPublisher {
            runtime: &runtime,
            stream: &stream,
            prompt_suggestions: runtime.prompt_suggestions.clone(),
            suggestion_turn_origin: None,
            input_status: None,
            result_hold: Default::default(),
            max_budget_usd: None,
            sdk_fast_mode_opt_in: false,
            fast_mode_state: "on",
            fast_mode_disabled_reason: None,
            betas: &[],
            next_index: 0,
            last_error_published: false,
            last_result_failed: false,
        };
        let mut lines = tokio::io::BufReader::new(receive).lines();
        for (model, sandbox) in [("test-model-a", false), ("test-model-b", true)] {
            session.lock().await.model = model.into();
            runtime
                .sandbox_toggle
                .store(sandbox, std::sync::atomic::Ordering::Release);
            publisher.begin_query().await;
            stream.emit_init().await;
            stream.flush().await.unwrap();
            let frame: Value =
                serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
            assert_eq!(frame["model"], model);
            assert_eq!(frame["sandbox_enabled"], sandbox);
            assert_eq!(frame["served_by_anthropic"], false);
            assert_eq!(frame["fast_mode_state"], "off");
            assert_eq!(frame["fast_mode_state"], publisher.fast_mode_state);
        }
        stream.finish().await.unwrap();
    }

    #[tokio::test]
    async fn compact_rebuilt_prompt_ids_do_not_hide_cancelled_print_projection() {
        let root = tempfile::tempdir().unwrap();
        let (output, receive) = tokio::io::duplex(128 * 1024);
        let stream = Arc::new(StreamJsonStream::new_placeholder(Output::new(output)));
        let runtime = super::tests::fixture_runtime(stream.clone(), root.path()).await;
        let session_handle = runtime.orchestrator.session();
        let turn_message_id = lingxi_core::types::MessageId::new();
        {
            let mut session = session_handle.lock().await;
            session
                .history
                .push(lingxi_core::types::ConversationMessage::user(
                    lingxi_core::types::MessageId::new(),
                    "older context row".into(),
                ));
            let interruption_id = lingxi_core::types::MessageId::new();
            session
                .history
                .push(lingxi_core::types::ConversationMessage::user(
                    turn_message_id,
                    "query prompt".into(),
                ));
            session
                .history
                .push(lingxi_core::types::ConversationMessage::user(
                    interruption_id,
                    USER_INTERRUPTION_MESSAGE.into(),
                ));

            // Model a Mod compaction that rebuilds every message ID in the
            // query while its cancellation facts remain query-local.
            session.history = vec![
                lingxi_core::types::ConversationMessage::compact_summary(
                    lingxi_core::types::MessageId::new(),
                    "compacted older context".into(),
                ),
                lingxi_core::types::ConversationMessage::user(
                    lingxi_core::types::MessageId::new(),
                    "query prompt".into(),
                ),
                lingxi_core::types::ConversationMessage::user(
                    lingxi_core::types::MessageId::new(),
                    USER_INTERRUPTION_MESSAGE.into(),
                ),
            ];
        }
        let mut publisher = NativeQueryResultPublisher {
            runtime: &runtime,
            stream: &stream,
            prompt_suggestions: SdkPromptSuggestions::new(false),
            suggestion_turn_origin: None,
            input_status: None,
            result_hold: Default::default(),
            max_budget_usd: None,
            sdk_fast_mode_opt_in: false,
            fast_mode_state: "off",
            fast_mode_disabled_reason: None,
            betas: &[],
            next_index: 0,
            last_error_published: false,
            last_result_failed: false,
        };

        let result = Ok(orchestrator::TurnOutcome::Cancelled);
        let cancelled_projection = cancelled_print_query_result_from_events(
            &result,
            Some((1, Some(orchestrator::QueryUserInterruptionKind::Streaming))),
            None,
        )
        .expect("a typed interruption produces the Native print error projection");
        publisher
            .publish_with_cancelled_query(&result, 0, Some(cancelled_projection), None)
            .await;

        assert!(runtime
            .execution_interrupted
            .load(std::sync::atomic::Ordering::Acquire));
        assert!(publisher.last_error_published);
        assert!(
            !publisher.last_result_failed,
            "an interrupted result is an error frame but Native print mode exits 0"
        );
        stream.finish().await.unwrap();
        let mut lines = tokio::io::BufReader::new(receive).lines();
        let result = next_result(&mut lines, &mut Vec::new()).await;
        assert_eq!(result["type"], "result");
        assert_eq!(result["is_error"], true);
        assert_eq!(result["terminal_reason"], "aborted_streaming");
        assert_eq!(result["subtype"], "error_during_execution");
        assert_eq!(result["stop_reason"], serde_json::Value::Null);
        assert_eq!(result["num_turns"], 2);
        assert_eq!(
            result["errors"][0],
            "[ede_diagnostic] result_type=user last_content_type=n/a stop_reason=null"
        );
    }

    #[tokio::test]
    async fn partial_assistant_and_tool_use_interruptions_use_native_error_projection() {
        // Native selects the final non-turn-companion row. A preceding partial
        // assistant does not suppress the error projection when that row is a
        // text interruption marker; tool-result user rows also contribute to
        // the Native engine's num_turns counter.
        for (
            assistant_before_interrupt,
            meta_user_before_interrupt,
            tool_result_before_interrupt,
            interruption,
            terminal_reason,
            expected_num_turns,
        ) in [
            (
                true,
                true,
                false,
                USER_INTERRUPTION_MESSAGE,
                "aborted_streaming",
                3,
            ),
            (
                true,
                false,
                false,
                USER_INTERRUPTION_FOR_TOOL_USE_MESSAGE,
                "aborted_tools",
                2,
            ),
            (
                true,
                false,
                true,
                USER_INTERRUPTION_FOR_TOOL_USE_MESSAGE,
                "aborted_tools",
                3,
            ),
        ] {
            let root = tempfile::tempdir().unwrap();
            let (output, receive) = tokio::io::duplex(128 * 1024);
            let stream = Arc::new(StreamJsonStream::new_placeholder(Output::new(output)));
            let runtime = super::tests::fixture_runtime(stream.clone(), root.path()).await;
            let session_handle = runtime.orchestrator.session();
            let turn_message_id = lingxi_core::types::MessageId::new();
            {
                let mut session = session_handle.lock().await;
                session
                    .history
                    .push(lingxi_core::types::ConversationMessage::user(
                        turn_message_id,
                        "turn prompt".into(),
                    ));
                if assistant_before_interrupt {
                    session
                        .history
                        .push(lingxi_core::types::ConversationMessage::Assistant {
                            id: lingxi_core::types::MessageId::new(),
                            content: vec![lingxi_core::types::ContentBlock::Text {
                                text: "partial answer".into(),
                                citations: None,
                            }],
                            stop_reason: None,
                            resumable: None,
                            per_turn_effort: None,
                        });
                }
                if meta_user_before_interrupt {
                    session
                        .history
                        .push(lingxi_core::types::ConversationMessage::user_meta(
                            lingxi_core::types::MessageId::new(),
                            "meta event".into(),
                        ));
                }
                if tool_result_before_interrupt {
                    session
                        .history
                        .push(lingxi_core::types::ConversationMessage::User {
                            id: lingxi_core::types::MessageId::new(),
                            content: vec![lingxi_core::types::ContentBlock::ToolResult {
                                tool_use_id: lingxi_core::types::ToolUseId::from(
                                    "toolu-interrupted",
                                ),
                                content: lingxi_core::types::utf16_json::Utf16JsonProjection::from(
                                    "interrupted tool result",
                                ),
                                is_error: None,
                                provider_tool_use_id: Some("toolu-interrupted".into()),
                                content_blocks: None,
                            }],
                            is_meta: false,
                            is_compact_summary: false,
                            is_visible_in_transcript_only: false,
                            turn_companion: None,
                            usage_limit_note: None,
                            origin: None,
                            turn_origin: None,
                            api_message_override: None,
                            interrupted_by_shutdown: None,
                            refused_message_id: None,
                        });
                }
                session
                    .history
                    .push(lingxi_core::types::ConversationMessage::user(
                        lingxi_core::types::MessageId::new(),
                        interruption.into(),
                    ));
            }
            let mut publisher = NativeQueryResultPublisher {
                runtime: &runtime,
                stream: &stream,
                prompt_suggestions: SdkPromptSuggestions::new(false),
                suggestion_turn_origin: None,
                input_status: None,
                result_hold: Default::default(),
                max_budget_usd: None,
                sdk_fast_mode_opt_in: false,
                fast_mode_state: "off",
                fast_mode_disabled_reason: None,
                betas: &[],
                next_index: 0,
                last_error_published: false,
                last_result_failed: false,
            };
            publisher
                .publish_with_cancelled_query(
                    &Ok(orchestrator::TurnOutcome::Cancelled),
                    0,
                    cancelled_print_query_result_from_events(
                        &Ok(orchestrator::TurnOutcome::Cancelled),
                        Some((
                            expected_num_turns - 1,
                            Some(if terminal_reason == "aborted_tools" {
                                orchestrator::QueryUserInterruptionKind::Tools
                            } else {
                                orchestrator::QueryUserInterruptionKind::Streaming
                            }),
                        )),
                        None,
                    ),
                    None,
                )
                .await;

            assert!(!publisher.last_result_failed);
            assert!(publisher.last_error_published);
            stream.finish().await.unwrap();
            let mut lines = tokio::io::BufReader::new(receive).lines();
            let result = next_result(&mut lines, &mut Vec::new()).await;
            assert_eq!(result["subtype"], "error_during_execution");
            assert_eq!(result["terminal_reason"], terminal_reason);
            assert_eq!(result["is_error"], true);
            assert_eq!(result["num_turns"], expected_num_turns);
            assert_eq!(result["stop_reason"], serde_json::Value::Null);
            assert_eq!(
                result["errors"][0],
                "[ede_diagnostic] result_type=user last_content_type=n/a stop_reason=null"
            );
        }
    }

    #[test]
    fn goal_headless_kickoff_matches_345_at_the_provider_boundary() {
        // Match the production CLI's stack for the full debug-mode run loop.
        std::thread::Builder::new()
            .stack_size(64 * 1024 * 1024)
            .spawn(|| {
                tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .unwrap()
                    .block_on(Box::pin(check_goal_headless_kickoff(false)));
            })
            .unwrap()
            .join()
            .unwrap();
    }

    #[test]
    fn interrupted_goal_kickoff_skips_the_success_notice() {
        std::thread::Builder::new()
            .stack_size(64 * 1024 * 1024)
            .spawn(|| {
                tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .unwrap()
                    .block_on(Box::pin(check_goal_headless_kickoff(true)));
            })
            .unwrap()
            .join()
            .unwrap();
    }

    async fn check_goal_headless_kickoff(interrupt_before_hook_completion: bool) {
        use lingxi_core::types::{ContentBlock, ConversationMessage};
        let fixture: Value = serde_json::from_str(include_str!(
            "../../../command-api/tests/fixtures/goal_2_1_345_live.json"
        ))
        .unwrap();
        let root = tempfile::tempdir().unwrap();
        let (output, receive) = tokio::io::duplex(128 * 1024);
        let stream = Arc::new(StreamJsonStream::new_placeholder(Output::new(output)));
        let mut runtime = super::tests::fixture_runtime(stream.clone(), root.path()).await;
        let api = Arc::new(MockStreamingApiClient::with_turns(vec![vec![
            message_start("msg_fixture", "claude-sonnet-4-6"),
            content_block_start_text(0),
            text_delta(0, "Fixture progress."),
            content_block_stop(0),
            message_delta_stop("end_turn"),
            message_stop(),
        ]]));
        let orchestrator = orchestrator::ConversationOrchestrator::into_shared(
            orchestrator::ConversationOrchestrator::new_with_streaming(
                Default::default(),
                Arc::new(MockApiClient::new(vec![])),
                api.clone(),
                Arc::new(tool_api::ToolRegistry::new()),
                noop_hook_executor(),
                Arc::new(NoOpPermissionGate),
                stream.clone(),
                Arc::new(StaticMemoryProvider::empty()),
                root.path().join("project"),
            )
            .with_workspace_trusted(true),
        );
        runtime
            .dispatcher
            .registry()
            .write()
            .await
            .register_builtin_handler(Arc::new(command_api::builtins::GoalHandler::new(
                orchestrator.clone(),
            )));
        runtime.inner.orchestrator = orchestrator;
        if interrupt_before_hook_completion {
            let cancel = tokio_util::sync::CancellationToken::new();
            let dispatch = dispatch_stream_goal(
                &runtime,
                &stream,
                "/goal make it work".into(),
                "make it work".into(),
                cancel.clone(),
            )
            .await
            .unwrap();
            let StreamGoalDispatch::Kickoff(kickoff) = dispatch else {
                panic!("expected a Goal kickoff");
            };
            cancel.cancel();
            let _ = run_stream_goal_kickoff(&runtime, stream.clone(), kickoff, cancel, false).await;
            assert!(api.captured_calls().await.is_empty());
            stream.finish().await.unwrap();
            let mut lines = tokio::io::BufReader::new(receive).lines();
            // finish drains all queued frames. The fixture still owns the
            // output handle, so read available lines without waiting for EOF.
            while let Some(result) = futures::FutureExt::now_or_never(lines.next_line()) {
                let Some(line) = result.unwrap() else { break };
                let frame: Value = serde_json::from_str(&line).unwrap();
                assert_ne!(frame["local_command_run"]["command"], "goal");
            }
            return;
        }
        let code = Box::pin(run_stream_json_print(
            &Argv {
                prompt: Some("/goal make it work".into()),
                ..Default::default()
            },
            &runtime,
            stream.clone(),
            permission::PermissionMode::Default,
        ))
        .await;
        assert_eq!(code, exit_codes::SUCCESS);
        let calls = api.captured_calls().await;
        assert_eq!(calls.len(), 1);
        let request = llm_runtime::convert::normalize_messages_for_api(calls[0].messages.clone());
        let Some(ConversationMessage::User { content, .. }) = request.last() else {
            panic!("expected a goal kickoff user request");
        };
        let actual: Vec<&str> = content
            .iter()
            .map(|block| match block {
                ContentBlock::Text { text, .. } | ContentBlock::TextJsUtf16 { text, .. } => {
                    text.as_str()
                }
                _ => panic!("expected a goal kickoff text block"),
            })
            .collect();
        let expected: Vec<&str> = fixture["kickoff_blocks"]
            .as_array()
            .unwrap()
            .iter()
            .map(|text| text.as_str().unwrap())
            .collect();
        assert!(
            actual.ends_with(&expected),
            "expected the native kickoff blocks, got {actual:?}"
        );
        stream.finish().await.unwrap();
        let mut lines = tokio::io::BufReader::new(receive).lines();
        let mut rows = Vec::new();
        let result = next_result(&mut lines, &mut rows).await;
        let notices: Vec<_> = rows
            .iter()
            .filter(|row| row["local_command_run"]["command"] == "goal")
            .collect();
        assert_eq!(notices.len(), 1);
        assert_eq!(
            notices[0]["message"]["content"][0]["text"],
            fixture["set_notice"]
        );
        assert_eq!(result["result"], "Fixture progress.");
    }

    #[tokio::test]
    async fn graceful_model_error_keeps_success_envelope_but_fails_execution() {
        let root = tempfile::tempdir().unwrap();
        let (output, receive) = tokio::io::duplex(128 * 1024);
        let stream = Arc::new(StreamJsonStream::new_placeholder(Output::new(output)));
        let mut runtime = super::tests::fixture_runtime(stream.clone(), root.path()).await;
        let api = Arc::new(MockStreamingApiClient::with_open_error(
            llm_runtime::LlmError::InvalidRequest {
                message: "400 HEADLESS_LOCAL_PROVIDER_ERROR".into(),
            },
            vec![],
        ));
        runtime.inner.orchestrator = orchestrator::ConversationOrchestrator::into_shared(
            orchestrator::ConversationOrchestrator::new_with_streaming(
                Default::default(),
                Arc::new(MockApiClient::new(vec![])),
                api,
                Arc::new(tool_api::ToolRegistry::new()),
                noop_hook_executor(),
                Arc::new(NoOpPermissionGate),
                stream.clone(),
                Arc::new(StaticMemoryProvider::empty()),
                root.path().join("project"),
            ),
        );
        let code = run_stream_json_print(
            &Argv {
                prompt: Some("go".into()),
                ..Default::default()
            },
            &runtime,
            stream.clone(),
            permission::PermissionMode::Default,
        )
        .await;
        assert_eq!(code, exit_codes::RUNTIME_ERROR);
        stream.finish().await.unwrap();
        let mut lines = tokio::io::BufReader::new(receive).lines();
        let result = next_result(&mut lines, &mut Vec::new()).await;
        assert_eq!(result["subtype"], "success");
        assert_eq!(result["is_error"], true);
        assert_eq!(result["terminal_reason"], "api_error");
        assert_eq!(result["stop_reason"], "stop_sequence");
        assert_eq!(result["result"], "400 HEADLESS_LOCAL_PROVIDER_ERROR");
        assert_eq!(result["api_error_status"], 400);
        let errors = runtime.execution_errors.lock().unwrap();
        assert_eq!(errors.len(), 1);
        assert!(errors[0].contains("HEADLESS_LOCAL_PROVIDER_ERROR"));
    }

    #[tokio::test]
    async fn request_too_large_keeps_terminal_reason_separate_from_inner_stop_reason() {
        let root = tempfile::tempdir().unwrap();
        let (output, receive) = tokio::io::duplex(128 * 1024);
        let stream = Arc::new(StreamJsonStream::new_placeholder(Output::new(output)));
        let mut runtime = super::tests::fixture_runtime(stream.clone(), root.path()).await;
        let api = Arc::new(MockStreamingApiClient::with_open_error(
            llm_runtime::LlmError::RequestTooLarge,
            vec![],
        ));
        runtime.inner.orchestrator = orchestrator::ConversationOrchestrator::into_shared(
            orchestrator::ConversationOrchestrator::new_with_streaming(
                Default::default(),
                Arc::new(MockApiClient::new(vec![])),
                api,
                Arc::new(tool_api::ToolRegistry::new()),
                noop_hook_executor(),
                Arc::new(NoOpPermissionGate),
                stream.clone(),
                Arc::new(StaticMemoryProvider::empty()),
                root.path().join("project"),
            ),
        );

        let code = run_stream_json_print(
            &Argv {
                prompt: Some("go".into()),
                ..Default::default()
            },
            &runtime,
            stream.clone(),
            permission::PermissionMode::Default,
        )
        .await;

        assert_eq!(code, exit_codes::RUNTIME_ERROR);
        stream.finish().await.unwrap();
        let mut lines = tokio::io::BufReader::new(receive).lines();
        let result = next_result(&mut lines, &mut Vec::new()).await;
        assert_eq!(result["subtype"], "success");
        assert_eq!(result["is_error"], true);
        assert_eq!(result["terminal_reason"], "image_error");
        assert_eq!(result["stop_reason"], "stop_sequence");
        let metrics = runtime
            .inner
            .orchestrator
            .completed_turn_metrics()
            .expect("completed request-too-large turn metrics");
        assert_eq!(metrics.stop_reason.as_deref(), Some("model_error"));
        assert_eq!(
            metrics.api_error_terminal_reason.as_deref(),
            Some("image_error")
        );
        assert_eq!(
            metrics.api_error_stop_reason.as_deref(),
            Some("stop_sequence")
        );
    }

    #[tokio::test]
    async fn execution_errors_are_recorded_separately_from_shutdown_failures() {
        let root = tempfile::tempdir().unwrap();
        let stream = Arc::new(StreamJsonStream::new_placeholder(Output::new(
            tokio::io::sink(),
        )));
        let runtime = super::tests::fixture_runtime(stream.clone(), root.path()).await;
        assert_eq!(runtime.agent_session_statistics().await.unwrap().spawned, 0);
        let mut publisher = NativeQueryResultPublisher {
            runtime: &runtime,
            stream: &stream,
            prompt_suggestions: SdkPromptSuggestions::new(false),
            suggestion_turn_origin: None,
            input_status: None,
            result_hold: Default::default(),
            max_budget_usd: None,
            sdk_fast_mode_opt_in: false,
            fast_mode_state: "off",
            fast_mode_disabled_reason: None,
            betas: &[],
            next_index: 0,
            last_error_published: false,
            last_result_failed: false,
        };
        publisher
            .publish(
                &Err(orchestrator::OrchestratorError::Internal(
                    "controlled failure".into(),
                )),
                0,
            )
            .await;
        assert_eq!(
            *runtime.execution_errors.lock().unwrap(),
            vec!["orchestrator internal error: controlled failure"]
        );
        assert!(runtime.failures.lock().unwrap().is_empty());
        assert!(publisher.last_result_failed);
        publisher
            .publish(&Ok(orchestrator::TurnOutcome::Cancelled), 0)
            .await;
        assert!(runtime
            .execution_interrupted
            .load(std::sync::atomic::Ordering::Acquire));
        publisher
            .publish(&Ok(orchestrator::TurnOutcome::EndTurn), 0)
            .await;
        assert!(
            !runtime
                .execution_interrupted
                .load(std::sync::atomic::Ordering::Acquire),
            "a later completed query has its own execution outcome"
        );
        stream.finish().await.unwrap();
    }

    #[tokio::test]
    async fn max_turns_public_outcome_keeps_its_native_error_result() {
        let root = tempfile::tempdir().unwrap();
        let (output, receive) = tokio::io::duplex(16 * 1024);
        let stream = Arc::new(StreamJsonStream::new_placeholder(Output::new(output)));
        let mut runtime = super::tests::fixture_runtime(stream.clone(), root.path()).await;
        runtime.max_turns = Some(3);
        let mut publisher = NativeQueryResultPublisher {
            runtime: &runtime,
            stream: &stream,
            prompt_suggestions: SdkPromptSuggestions::new(false),
            suggestion_turn_origin: None,
            input_status: None,
            result_hold: Default::default(),
            max_budget_usd: None,
            sdk_fast_mode_opt_in: false,
            fast_mode_state: "off",
            fast_mode_disabled_reason: None,
            betas: &[],
            next_index: 0,
            last_error_published: false,
            last_result_failed: false,
        };
        publisher
            .publish(&Ok(orchestrator::TurnOutcome::MaxTurns), 0)
            .await;
        let mut lines = tokio::io::BufReader::new(receive).lines();
        let result = next_result(&mut lines, &mut Vec::new()).await;
        assert_eq!(result["subtype"], "error_max_turns");
        assert_eq!(result["is_error"], true);
        assert!(publisher.last_result_failed);
        assert!(publisher.last_error_published);
        assert_eq!(runtime.execution_errors.lock().unwrap().len(), 1);
        stream.finish().await.unwrap();
    }

    #[tokio::test]
    async fn one_shot_uses_streaming_by_default_and_batched_api_for_no_stream() {
        for no_stream in [false, true] {
            let root = tempfile::tempdir().unwrap();
            let stream = Arc::new(StreamJsonStream::new_placeholder(Output::new(
                tokio::io::sink(),
            )));
            let mut runtime = super::tests::fixture_runtime(stream.clone(), root.path()).await;
            let batched = Arc::new(MockApiClient::new(vec![mock_message_response(
                vec![llm_runtime::ContentBlock::Text {
                    text: "batched answer".into(),
                    cache_control: None,
                    citations: None,
                }],
                Some("end_turn"),
            )]));
            let streaming = Arc::new(MockStreamingApiClient::with_turns(vec![vec![
                message_start("streamed", "claude-opus-4-7"),
                content_block_start_text(0),
                text_delta(0, "streamed answer"),
                content_block_stop(0),
                message_delta_stop("end_turn"),
                message_stop(),
            ]]));
            runtime.inner.orchestrator = orchestrator::ConversationOrchestrator::into_shared(
                orchestrator::ConversationOrchestrator::new_with_streaming(
                    Default::default(),
                    batched.clone(),
                    streaming.clone(),
                    Arc::new(tool_api::ToolRegistry::new()),
                    noop_hook_executor(),
                    Arc::new(NoOpPermissionGate),
                    stream.clone(),
                    Arc::new(StaticMemoryProvider::empty()),
                    root.path().join("project"),
                )
                .with_task_registry(runtime.task_registry.clone()),
            );
            let sink = crate::headless::output::PlainSink::new(
                Output::new(tokio::io::sink()),
                Output::new(tokio::io::sink()),
            );
            let code = run_oneshot_inner(
                &Argv {
                    prompt: Some("say hello".into()),
                    no_stream,
                    ..Default::default()
                },
                &runtime,
                &sink,
            )
            .await;
            assert_eq!(code, exit_codes::SUCCESS);
            if no_stream {
                assert_eq!(batched.captured_msgs().await.len(), 1);
                assert!(streaming.captured_calls().await.is_empty());
            } else {
                assert!(batched.captured_msgs().await.is_empty());
                assert_eq!(streaming.captured_calls().await.len(), 1);
            }
            stream.finish().await.unwrap();
        }
    }

    #[tokio::test]
    async fn no_stream_json_uses_batched_api_and_publishes_result() {
        let root = tempfile::tempdir().unwrap();
        let (output, receive) = tokio::io::duplex(128 * 1024);
        let stream = Arc::new(StreamJsonStream::new_json_mode_placeholder(Output::new(
            output,
        )));
        let mut runtime = super::tests::fixture_runtime(stream.clone(), root.path()).await;
        let batched = Arc::new(MockApiClient::new(vec![mock_message_response(
            vec![llm_runtime::ContentBlock::Text {
                text: "batched answer".into(),
                cache_control: None,
                citations: None,
            }],
            Some("end_turn"),
        )]));
        let streaming = Arc::new(MockStreamingApiClient::with_turns(vec![vec![
            message_start("streamed", "claude-opus-4-7"),
            content_block_start_text(0),
            text_delta(0, "streamed answer"),
            content_block_stop(0),
            message_delta_stop("end_turn"),
            message_stop(),
        ]]));
        runtime.inner.orchestrator = orchestrator::ConversationOrchestrator::into_shared(
            orchestrator::ConversationOrchestrator::new_with_streaming(
                Default::default(),
                batched.clone(),
                streaming.clone(),
                Arc::new(tool_api::ToolRegistry::new()),
                noop_hook_executor(),
                Arc::new(NoOpPermissionGate),
                stream.clone(),
                Arc::new(StaticMemoryProvider::empty()),
                root.path().join("project"),
            )
            .with_task_registry(runtime.task_registry.clone()),
        );

        let code = run_stream_json_print(
            &Argv {
                prompt: Some("say hello".into()),
                no_stream: true,
                ..Default::default()
            },
            &runtime,
            stream.clone(),
            permission::PermissionMode::Default,
        )
        .await;

        assert_eq!(code, exit_codes::SUCCESS);
        assert_eq!(batched.captured_msgs().await.len(), 1);
        assert!(streaming.captured_calls().await.is_empty());
        stream.finish().await.unwrap();
        let mut lines = tokio::io::BufReader::new(receive).lines();
        let result = next_result(&mut lines, &mut Vec::new()).await;
        assert_eq!(result["type"], "result");
        assert_eq!(result["result"], "batched answer");
    }

    #[tokio::test]
    async fn unknown_slash_persists_typed_user_fallback_and_request_context() {
        use lingxi_core::host::FileSystem;
        use platform_posix::fs::PosixFileSystem;
        use session::jsonl::{reader::JsonlReader, writer::JsonlWriter};

        let root = tempfile::tempdir().unwrap();
        let cwd = root.path().join("project");
        std::fs::create_dir_all(&cwd).unwrap();
        let transcript = root.path().join("session.jsonl");
        let filesystem: Arc<dyn FileSystem> =
            Arc::new(PosixFileSystem::new(root.path().to_owned()));
        let stream = Arc::new(StreamJsonStream::new_placeholder(Output::new(
            tokio::io::sink(),
        )));
        let mut runtime = super::tests::fixture_runtime(stream.clone(), root.path()).await;
        let api = Arc::new(MockStreamingApiClient::with_turns(vec![vec![
            message_start("unknown-slash", "claude-opus-4-7"),
            content_block_start_text(0),
            text_delta(0, "I can help with that request."),
            content_block_stop(0),
            message_delta_stop("end_turn"),
            message_stop(),
        ]]));
        runtime.inner.orchestrator = orchestrator::ConversationOrchestrator::into_shared(
            orchestrator::ConversationOrchestrator::new_with_streaming(
                Default::default(),
                Arc::new(MockApiClient::new(Vec::new())),
                api.clone(),
                Arc::new(tool_api::ToolRegistry::new()),
                noop_hook_executor(),
                Arc::new(NoOpPermissionGate),
                stream.clone(),
                Arc::new(StaticMemoryProvider::empty()),
                cwd,
            )
            .with_task_registry(runtime.task_registry.clone())
            .with_jsonl_writer(Arc::new(JsonlWriter::new(
                transcript.clone(),
                filesystem.clone(),
            ))),
        );
        let input = Utf16JsonProjection::from("/__missing_command__ keep this prompt");
        let sink = crate::headless::output::PlainSink::new(
            Output::new(tokio::io::sink()),
            Output::new(tokio::io::sink()),
        );

        let code = run_slash_command_with_budget(&input, &runtime, None, false, &sink).await;

        assert_eq!(code, exit_codes::SUCCESS);
        let calls = api.captured_calls().await;
        assert_eq!(calls.len(), 1);
        assert!(calls[0].messages.iter().any(|message| {
            matches!(
                message,
                lingxi_core::types::ConversationMessage::User { is_meta: false, .. }
            ) && message.text_content() == "/__missing_command__ keep this prompt"
        }));
        // Native 2.1.295 `unknown_command_fallback` at src_194447854.js byte 198866158 sets
        // isMeta:true while the JSONL sidecar keeps renderedRole:user.
        assert!(calls[0].messages.iter().any(|message| {
            matches!(
                message,
                lingxi_core::types::ConversationMessage::User { is_meta: true, .. }
            ) && message
                .text_content()
                .contains("The user's message starts with the slash command")
        }));
        let outbound_fallback = calls[0]
            .messages
            .iter()
            .find(|message| {
                matches!(
                    message,
                    lingxi_core::types::ConversationMessage::User { is_meta: true, .. }
                ) && message
                    .text_content()
                    .contains("The user's message starts with the slash command")
            })
            .expect("the request includes the typed fallback as a user row");
        let fallback_request_index = calls[0]
            .messages
            .iter()
            .position(|message| message.id() == outbound_fallback.id())
            .unwrap();
        let prompt_request_index = calls[0]
            .messages
            .iter()
            .position(|message| message.text_content() == "/__missing_command__ keep this prompt")
            .expect("the original slash prompt remains in the request");
        assert!(fallback_request_index < prompt_request_index);
        let history = runtime.orchestrator.session().lock().await.history.clone();
        assert!(history.iter().any(|message| {
            matches!(
                message,
                lingxi_core::types::ConversationMessage::User { is_meta: false, .. }
            ) && message.text_content() == "/__missing_command__ keep this prompt"
        }));
        let history_fallback = history
            .iter()
            .find(|message| {
                matches!(
                    message,
                    lingxi_core::types::ConversationMessage::User { is_meta: true, .. }
                ) && message
                    .text_content()
                    .contains("The user's message starts with the slash command")
            })
            .expect("the fallback remains in live model history");
        assert_eq!(history_fallback.id(), outbound_fallback.id());
        assert_eq!(
            history
                .iter()
                .filter(|message| {
                    message.id() == outbound_fallback.id()
                        && message
                            .text_content()
                            .contains("The user's message starts with the slash command")
                })
                .count(),
            1
        );

        let rows = JsonlReader::new(transcript, filesystem)
            .read_all()
            .await
            .unwrap();
        let persisted_fallback = rows
            .iter()
            .find(|row| {
                row.message_type == "attachment"
                    && row
                        .attachment_projection
                        .as_ref()
                        .and_then(|payload| payload.string_at("/type"))
                        == Some("unknown_command_fallback")
            })
            .expect("the typed fallback is persisted in the transcript");
        assert_eq!(
            persisted_fallback.uuid,
            outbound_fallback.id().as_uuid().to_string()
        );
        assert_eq!(
            persisted_fallback.extra.string_at("/renderedRole"),
            Some("user")
        );
        assert!(persisted_fallback
            .extra
            .string_at("/rendered/0/content")
            .is_some_and(|content| content == outbound_fallback.text_content()));
        stream.finish().await.unwrap();
    }

    #[tokio::test]
    async fn auxiliary_join_retains_children_registered_by_an_admitted_task() {
        let group = Arc::new(PrintAuxTaskGroup::default());
        let child_group = group.clone();
        let (started, admitted) = tokio::sync::oneshot::channel();
        let (release, wait) = tokio::sync::oneshot::channel();
        group.push(tokio::spawn(async move {
            child_group.push(tokio::spawn(async move {
                let _ = wait.await;
            }));
            let _ = started.send(());
        }));
        let drain_group = group.clone();
        let drain = tokio::spawn(async move {
            drain_group.join().await;
        });
        admitted.await.unwrap();
        tokio::task::yield_now().await;
        assert!(
            !drain.is_finished(),
            "the child remains owned after the parent batch joins"
        );
        release.send(()).unwrap();
        drain.await.unwrap();
        assert!(group.tasks.lock().unwrap().is_empty());
    }

    async fn next_result(
        lines: &mut tokio::io::Lines<tokio::io::BufReader<tokio::io::DuplexStream>>,
        observed: &mut Vec<Value>,
    ) -> Value {
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                let line = lines
                    .next_line()
                    .await
                    .unwrap()
                    .expect("output remains open");
                let frame: Value = serde_json::from_str(&line).unwrap();
                observed.push(frame.clone());
                if frame["type"] == "result" {
                    return frame;
                }
            }
        })
        .await
        .expect("result must not wait for the still-running delegated task")
    }

    async fn background_result_case(sdk_eof: bool) {
        let root = tempfile::tempdir().unwrap();
        let (output, receive) = tokio::io::duplex(128 * 1024);
        let stream = Arc::new(StreamJsonStream::new_placeholder(Output::new(output)));
        let mut runtime = super::tests::fixture_runtime(stream.clone(), root.path()).await;
        let responses = ["parent", "after child"]
            .into_iter()
            .enumerate()
            .map(|(index, text)| {
                vec![
                    message_start(&format!("result-{index}"), "claude-opus-4-7"),
                    content_block_start_text(0),
                    text_delta(0, text),
                    content_block_stop(0),
                    message_delta_stop("end_turn"),
                    message_stop(),
                ]
            })
            .collect();
        let api = Arc::new(MockStreamingApiClient::with_turns(responses));
        runtime.inner.orchestrator = orchestrator::ConversationOrchestrator::into_shared(
            orchestrator::ConversationOrchestrator::new_with_streaming(
                Default::default(),
                Arc::new(MockApiClient::new(vec![])),
                api.clone(),
                Arc::new(tool_api::ToolRegistry::new()),
                noop_hook_executor(),
                Arc::new(NoOpPermissionGate),
                stream.clone(),
                Arc::new(StaticMemoryProvider::empty()),
                root.path().join("project"),
            )
            .with_task_registry(runtime.task_registry.clone())
            .with_task_notifications(Arc::new(
                orchestrator::task_notifications_provider::RegistryTaskNotifications::new(
                    runtime.task_registry.clone(),
                    orchestrator::task_notifications_provider::TaskDeliveryHostFacts {
                        windows_or_wsl: cfg!(windows)
                            || matches!(
                                platform_posix::wsl_detect::detect(),
                                platform_posix::wsl_detect::WslKind::WslOne
                                    | platform_posix::wsl_detect::WslKind::WslTwo
                            ),
                        strict_tool_result_pairing: false,
                        bare_mode: false,
                    },
                ),
            )),
        );
        let task = TaskRegistryHandle::create(
            runtime.task_registry.as_ref(),
            TaskCreateInput {
                task_type: "local_agent".into(),
                description: "controlled late completion".into(),
            },
        )
        .await
        .unwrap();
        let runtime = Arc::new(runtime);
        let owned_runtime = runtime.clone();
        let owned_stream = stream.clone();
        let worker = tokio::spawn(async move {
            let argv = Argv {
                prompt: Some("go".into()),
                ..Default::default()
            };
            if sdk_eof {
                let plane = StdioControlPlane::new(owned_stream.outbound_tx());
                let (mut sender, input) = tokio::io::duplex(4096);
                sender
                    .write_all(
                        b"{\"type\":\"user\",\"message\":{\"role\":\"user\",\"content\":\"go\"}}\n",
                    )
                    .await
                    .unwrap();
                sender.shutdown().await.unwrap();
                let lifecycle = Arc::new(crate::headless::queued_commands::QueueLifecycle::new(
                    owned_stream.outbound_tx(),
                    "fixture".into(),
                ));
                let channels = crate::headless::stream_json_input::spawn_stdin_router_from_reader(
                    input,
                    Output::new(tokio::io::sink()),
                    false,
                    "fixture".into(),
                    owned_stream.outbound_tx(),
                    lifecycle.clone(),
                );
                let prepared = crate::headless::stdio::PreparedStdio::from_channels(
                    channels,
                    lifecycle,
                    plane.clone(),
                    owned_runtime.shutdown.child_token(),
                )
                .await;
                run_stream_json_input_loop(
                    &Argv::default(),
                    &owned_runtime,
                    owned_stream,
                    permission::PermissionMode::Default,
                    plane,
                    prepared,
                )
                .await
            } else {
                run_stream_json_print(
                    &argv,
                    &owned_runtime,
                    owned_stream,
                    permission::PermissionMode::Default,
                )
                .await
            }
        });
        let mut lines = tokio::io::BufReader::new(receive).lines();
        let mut observed = Vec::new();
        let first = next_result(&mut lines, &mut observed).await;
        assert_eq!(first["result"], "parent");
        assert_eq!(first["result_index"], 0);
        assert!(
            !worker.is_finished(),
            "first result precedes delegated completion"
        );
        assert_eq!(api.captured_calls().await.len(), 1);
        runtime
            .task_registry
            .set_status(&task.task_id, tasks::state::TaskStatus::Completed)
            .await
            .unwrap();
        let second = next_result(&mut lines, &mut observed).await;
        assert_eq!(second["result"], "after child");
        assert_eq!(second["result_index"], 1);
        assert_eq!(second["num_turns"], 1);
        assert_eq!(
            observed
                .iter()
                .filter(|frame| frame["type"] == "system" && frame["subtype"] == "init")
                .count(),
            2
        );
        assert_eq!(
            tokio::time::timeout(std::time::Duration::from_secs(5), worker)
                .await
                .unwrap()
                .unwrap(),
            exit_codes::SUCCESS
        );
        assert_eq!(api.captured_calls().await.len(), 2);
        let history = runtime.orchestrator.session().lock().await.history.clone();
        assert_eq!(
            history
                .iter()
                .filter(|row| matches!(
                    row,
                    lingxi_core::types::ConversationMessage::User { is_meta: false, .. }
                ))
                .count(),
            1,
            "a notification query does not fabricate another human prompt"
        );
        stream.finish().await.unwrap();
    }

    #[tokio::test]
    async fn print_publishes_parent_before_wait_and_notification_query_after_completion() {
        background_result_case(false).await;
    }

    #[tokio::test]
    async fn sdk_eof_publishes_notification_query_result_before_teardown() {
        background_result_case(true).await;
    }
}
