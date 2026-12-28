//! Fires `PreToolUse`, `PostToolUse` and `PostToolUseFailure` for the tool
//! calls of a sub-agent.
//!
//! [`SubagentToolHooks`] belongs to one tool call. The invoker runs the hooks
//! through it; the runner then takes what they left behind and adds it to the
//! agent's own history. The texts and their order match the main conversation.

use crate::context::SubagentContext;
use async_trait::async_trait;
use hooks::{
    AggregateHookResult, ExactHookText, HookAttachmentIdentity, HookContext, HookDecision,
    HookEvent, HookExecutorImpl, HookMcpServerProvenance, HookModelSelection, PromptHookTranscript,
};
use lingxi_core::host::tool_hooks::{
    PreToolUseDecision, PreToolUseOutcome, ToolHookCall, ToolHookResult, ToolHookRunner,
    ToolOutputRewrite,
};
use lingxi_core::types::utf16_json::Utf16JsonProjection;
use lingxi_core::types::{ConversationMessage, MessageId, ToolUseId};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Instant;

const PRE: &str = "PreToolUse";
const POST: &str = "PostToolUse";
const POST_FAILURE: &str = "PostToolUseFailure";

/// Whether an agent fires hooks of its own. Fusion panels and memory workers
/// are internal steps of another agent's work, so they stay silent.
pub(crate) fn agent_fires_hooks(ctx: &SubagentContext) -> bool {
    !lingxi_core::host::is_fusion_panel_type(&ctx.agent_definition.agent_type)
        && !matches!(
            ctx.query_source_label.as_deref(),
            Some("extract_memories" | "auto_dream")
        )
}

/// One message that hooks add to the agent's history, with the attachment that
/// records it in the transcript.
pub(crate) struct ToolHookRow {
    pub(crate) message: ConversationMessage,
    pub(crate) attachment: Utf16JsonProjection,
    /// Type of the attachment.
    pub(crate) kind: &'static str,
    /// Hook event that produced the row.
    pub(crate) event: &'static str,
}

/// What the hooks of one tool call left behind.
#[derive(Default)]
pub(crate) struct ToolHookEffects {
    /// Transcript records that the model never sees.
    pub(crate) records: Vec<Utf16JsonProjection>,
    /// Messages in the order in which they follow the tool result.
    pub(crate) rows: Vec<ToolHookRow>,
    /// A hook returned `continue: false`: the agent stops after this batch.
    pub(crate) stop: bool,
}

#[derive(Default)]
struct RunState {
    records: Vec<Utf16JsonProjection>,
    pre_context: Option<ToolHookRow>,
    /// Shown only when the tool ran.
    pre_stopped: Option<ToolHookRow>,
    post_rows: Vec<ToolHookRow>,
    tool_ran: bool,
    stop: bool,
}

/// The hooks of one tool call.
pub(crate) struct SubagentToolHooks {
    executor: Arc<HookExecutorImpl>,
    context: HookContext,
    state: Mutex<RunState>,
}

impl std::fmt::Debug for SubagentToolHooks {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("SubagentToolHooks")
    }
}

impl SubagentToolHooks {
    /// `None` for an agent that has no hook executor or stays silent.
    pub(crate) fn for_call(
        ctx: &SubagentContext,
        model: &str,
        model_profile: Option<&str>,
    ) -> Option<Arc<Self>> {
        let executor = ctx.hook_executor.clone()?;
        if !agent_fires_hooks(ctx) {
            return None;
        }
        let context = HookContext {
            model_selection: Some(HookModelSelection {
                model: model.to_owned(),
                model_profile: model_profile.map(str::to_owned),
            }),
            agent_depth: Some(ctx.depth),
            inherit: crate::runner::subagent_hook_inheritance(ctx),
            session_id: ctx.hook_session_id,
            agent_id: Some(ctx.agent_id),
            agent_type: Some(ctx.agent_definition.agent_type.clone()),
            cwd: ctx.cwd.clone().unwrap_or_else(|| ctx.hook_cwd.clone()),
            transcript_path: session_transcript_path(&ctx.transcript_subdir).unwrap_or_default(),
            agent_transcript_path: Some(
                ctx.transcript_subdir
                    .join(ctx.agent_id.transcript_file_name()),
            ),
            defer_run_records: true,
            skip_agent_hooks: ctx.agent_spawn_provenance.spawned_by_agent_hook,
            ..Default::default()
        };
        Some(Arc::new(Self {
            executor,
            context,
            state: Mutex::default(),
        }))
    }

    /// Take the effects once the call has settled.
    pub(crate) fn take_effects(&self) -> ToolHookEffects {
        let state = std::mem::take(&mut *self.state());
        let mut rows = state.post_rows;
        rows.extend(state.pre_context);
        if state.tool_ran {
            rows.extend(state.pre_stopped);
        }
        ToolHookEffects {
            records: state.records,
            rows,
            stop: state.stop,
        }
    }

    fn state(&self) -> MutexGuard<'_, RunState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Run the hooks of one event, or return `None` when none is registered.
    async fn fire(
        &self,
        phase: &'static str,
        event: HookEvent,
        call: &ToolHookCall,
        interrupted: Option<bool>,
    ) -> Option<AggregateHookResult> {
        if !self.executor.has_hooks_for(&event.event_type()).await {
            return None;
        }
        let context = HookContext {
            permission_mode: Some(
                call.permission_mode
                    .clone()
                    .unwrap_or_else(|| "default".to_owned()),
            ),
            mcp_deny_aliases: call.mcp_deny_aliases.clone(),
            mcp_server: call
                .mcp_server
                .as_ref()
                .map(|server| HookMcpServerProvenance {
                    name: ExactHookText::from_utf16(server.name.clone()),
                    source: server.source.clone().into(),
                }),
            prompt_transcript: Some(Arc::new(PromptHookTranscript {
                messages: call.history.as_ref().clone(),
                ..Default::default()
            })),
            trace_context: telemetry::otel::capture_current_trace_context(),
            tool_was_interrupted: interrupted,
            ..self.context.clone()
        };
        telemetry::otel::emit_hook_lifecycle(phase, "started", &call.tool_name, None);
        let started = Instant::now();
        let result = self.executor.execute(event, context).await;
        let elapsed = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
        telemetry::otel::emit_hook_lifecycle(phase, "completed", &call.tool_name, Some(elapsed));
        Some(result)
    }
}

#[async_trait]
impl ToolHookRunner for SubagentToolHooks {
    async fn pre_tool_use(
        &self,
        call: &ToolHookCall,
        input: &Utf16JsonProjection,
    ) -> PreToolUseOutcome {
        // A Mod can run the same call again. The history gets the effects of
        // the last run; the records of every run are kept.
        {
            let mut state = self.state();
            let records = std::mem::take(&mut state.records);
            *state = RunState {
                records,
                ..Default::default()
            };
        }
        let event = HookEvent::PreToolUse {
            tool_name: call.tool_name.clone(),
            tool_input: input.clone(),
            tool_use_id: ToolUseId::from(call.tool_use_id.clone()),
        };
        let Some(result) = self.fire("pre", event, call, None).await else {
            return PreToolUseOutcome::default();
        };
        let name = &call.tool_name;
        let mut state = self.state();
        state.records.extend(result.hook_attachments);
        state.pre_context = context_row(call, PRE, &result.additional_contexts);
        if result.prevent_continuation {
            state.stop = true;
            state.pre_stopped = Some(stopped_row(
                call,
                PRE,
                result.reason.clone(),
                "Execution stopped by hook",
            ));
        }
        let decision = match result.decision {
            Some(HookDecision::Block) => PreToolUseDecision::Block {
                message: ExactHookText::wrapped(
                    &format!("{PRE}:{name} hook error: "),
                    &result.reason.unwrap_or_else(|| "Blocked by hook".into()),
                    "",
                )
                .into_projection(),
            },
            Some(HookDecision::Allow | HookDecision::Approve) => PreToolUseDecision::Allow,
            Some(HookDecision::Ask) => PreToolUseDecision::Ask {
                reason: result.reason.map(ExactHookText::into_projection),
            },
            Some(HookDecision::Defer) => {
                tracing::warn!(
                    tool_name = %name,
                    "a PreToolUse hook deferred a sub-agent's tool call; only a call of the main conversation can be resumed later, so the normal permission check applies"
                );
                PreToolUseDecision::None
            }
            Some(HookDecision::Continue) | None => PreToolUseDecision::None,
        };
        PreToolUseOutcome {
            decision,
            updated_input: result.modified_input,
        }
    }

    async fn post_tool_use(
        &self,
        call: &ToolHookCall,
        input: &Utf16JsonProjection,
        result: ToolHookResult,
        duration_ms: u64,
    ) -> Vec<ToolOutputRewrite> {
        self.state().tool_ran = true;
        let tool_use_id = ToolUseId::from(call.tool_use_id.clone());
        let (event_name, event, interrupted) = match result {
            ToolHookResult::Success { output } => (
                POST,
                HookEvent::PostToolUse {
                    tool_name: call.tool_name.clone(),
                    tool_input: input.clone(),
                    tool_output: output,
                    tool_use_id,
                    duration_ms: Some(duration_ms),
                },
                false,
            ),
            ToolHookResult::Failure { error, interrupted } => (
                POST_FAILURE,
                HookEvent::PostToolUseFailure {
                    tool_name: call.tool_name.clone(),
                    tool_input: input.clone(),
                    error,
                    tool_use_id,
                    duration_ms: Some(duration_ms),
                },
                interrupted,
            ),
        };
        let Some(result) = self.fire("post", event, call, Some(interrupted)).await else {
            return Vec::new();
        };
        let mut state = self.state();
        state.records.extend(result.hook_attachments);
        if result.decision == Some(HookDecision::Block) {
            let error = hooks::BlockingError {
                blocking_error: result
                    .reason
                    .clone()
                    .unwrap_or_else(|| "Blocked by hook".into()),
                command: result.block_command.unwrap_or_else(|| "".into()),
            };
            state.post_rows.push(blocking_row(call, event_name, &error));
        }
        if result.prevent_continuation {
            state.stop = true;
            let default = format!("Execution stopped by {event_name} hook");
            state
                .post_rows
                .push(stopped_row(call, event_name, result.reason, &default));
        }
        state
            .post_rows
            .extend(context_row(call, event_name, &result.additional_contexts));
        result
            .output_rewrites
            .into_iter()
            .map(|rewrite| ToolOutputRewrite {
                output: rewrite.value,
                mcp_only: rewrite.legacy_mcp_only,
            })
            .collect()
    }

    fn rewrite_rejected(&self, call: &ToolHookCall, message: Utf16JsonProjection) {
        tracing::warn!(
            tool_name = %call.tool_name,
            "{}",
            message.string_at("").unwrap_or_default()
        );
        self.state()
            .records
            .push(hooks::error_during_execution_attachment(
                &message,
                &hook_name(call, POST),
                &call.tool_use_id,
                POST,
            ));
    }
}

/// Path of the session transcript that owns an agent's transcript folder:
/// `<session>.jsonl` beside the folder `<session>/subagents/…`.
pub(crate) fn session_transcript_path(transcript_subdir: &Path) -> Option<PathBuf> {
    let subagents = transcript_subdir
        .ancestors()
        .find(|path| path.file_name().is_some_and(|name| name == "subagents"))?;
    Some(subagents.parent()?.with_extension("jsonl"))
}

fn hook_name(call: &ToolHookCall, event: &str) -> String {
    format!("{event}:{}", call.tool_name)
}

fn identity(call: &ToolHookCall, event: &str) -> HookAttachmentIdentity {
    HookAttachmentIdentity {
        hook_name: hook_name(call, event),
        hook_event: event.to_owned(),
        tool_use_id: call.tool_use_id.clone(),
    }
}

fn reminder(prefix: &str, body: &ExactHookText) -> ConversationMessage {
    let text = ExactHookText::wrapped(
        &format!("<system-reminder>\n{prefix}"),
        body,
        "\n</system-reminder>",
    );
    ConversationMessage::user_meta_js_utf16(MessageId::new(), text.display, text.utf16_code_units)
}

/// `additionalContext` of the hooks, or `None` when they returned none.
fn context_row(
    call: &ToolHookCall,
    event: &'static str,
    contexts: &[ExactHookText],
) -> Option<ToolHookRow> {
    if contexts.is_empty() {
        return None;
    }
    let name = hook_name(call, event);
    Some(ToolHookRow {
        message: reminder(
            &format!("{name} hook additional context: "),
            &ExactHookText::join(contexts, "\n"),
        ),
        attachment: hooks::additional_context_attachment(&name, &call.tool_use_id, event, contexts),
        kind: "hook_additional_context",
        event,
    })
}

/// A hook returned `continue: false`.
fn stopped_row(
    call: &ToolHookCall,
    event: &'static str,
    reason: Option<ExactHookText>,
    default_reason: &str,
) -> ToolHookRow {
    let reason = reason.unwrap_or_else(|| default_reason.into());
    ToolHookRow {
        message: reminder(
            &format!("{} hook stopped continuation: ", hook_name(call, event)),
            &reason,
        ),
        attachment: hooks::stopped_continuation_attachment(
            &identity(call, event),
            &reason.into_projection(),
        ),
        kind: "hook_stopped_continuation",
        event,
    }
}

/// A hook blocked after the tool had run: the model reads why.
fn blocking_row(
    call: &ToolHookCall,
    event: &'static str,
    error: &hooks::BlockingError,
) -> ToolHookRow {
    ToolHookRow {
        message: reminder(
            "",
            &hooks::blocking_error_prose(&hook_name(call, event), error),
        ),
        attachment: hooks::blocking_error_attachment(&identity(call, event), error),
        kind: "hook_blocking_error",
        event,
    }
}
