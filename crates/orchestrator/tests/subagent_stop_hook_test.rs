//! tool-dispatch chokepoint (`turn_loop.rs`) after the subagent-spawning `Agent`
//! tool completes.
//!
//! Parity with claude-code: `executeStopHooks(…, subagentId, …)`
//! (`utils/hooks.ts:3653-3678`) builds `hook_event_name: 'SubagentStop'` when a
//! subagent's query loop stops, keyed on `toolUseContext.agentId` being set. The
//! unified stop chokepoint (`runStopHooks`/`stopHooks.ts`) runs at the natural
//! end of completed and failed child loops; cancellation does not fire it.
//! The `LingXi` port spawns subagents only
//! through the registered, turn_loop-dispatched `Agent` tool, so a COMPLETED
//! dispatch of that tool means the subagent's loop has stopped — the fire lives
//! in `dispatch_tool_uses` immediately after the tool returns (alongside
//! `PostToolUse`/`WorktreeCreate`). Same TIMING (subagent stopped); the
//! child runner owns its frontmatter hooks, while this chokepoint owns the
//! session and plugin hooks.
//!
//! Scenarios:
//! 1. A successful `Agent` dispatch fires `SubagentStop` with `status:"completed"`
//!    and the dispatched `subagent_type` carried on the hook context's
//!    `agent_type` (so the wire payload's `agent_type` is faithful).
//! 2. A FAILED allocated child fires `SubagentStop` with `status:"failed"` and
//!    its real identity. Admission failures have no child lifecycle.
//! 3. The removed `Task` name does not fire `SubagentStop`.
//! 4. A non-Agent tool never fires `SubagentStop`.
//! 5. A `SubagentStop` hook that itself fails does NOT break the turn
//!    (best-effort, like the `PostToolUse`/`WorktreeCreate` arms).
#[path = "common/hook_action.rs"]
mod hook_action;
use hook_action::HookAction;
#[path = "common/hook_turn.rs"]
mod hook_turn;
use hook_turn::{orch_with, two_turn_api};
#[path = "common/builtin_hook.rs"]
mod builtin_hook;
use builtin_hook::builtin_hook;
#[path = "common/unused_host.rs"]
mod unused_host;
use unused_host::{UnusedHttp, UnusedRuntime};
#[path = "common/always_ok.rs"]
mod always_ok;
use always_ok::AlwaysOkTool;

use async_trait::async_trait;
use hooks::events::{HookEvent, HookEventType};
use hooks::executor::BuiltinHookHandler;
use hooks::registry::{HookContext, HookRegistry};
use hooks::response::{HookOutcome, HookResult};
use hooks::HookExecutorImpl;
use lingxi_core::types::ToolUseId;
use orchestrator::ConversationOutcome;
use serde_json::json;
use std::sync::{Arc, Mutex};
use tokio::sync::RwLock;
use tool_api::registry::ToolRegistry;
use tool_api::tool_trait::{ToolCallResult, ToolError};

// ---- Tools ----

/// A stand-in for the real `Agent` tool: registered under a configurable name
/// so the dispatch chokepoint keys only on the current Agent name for
/// it. Skips the real spawner wiring — the `SubagentStop` fire is downstream of
/// the dispatch outcome, so a fake tool that echoes/fails is sufficient to
/// exercise it. The real tool's success result carries `subagent_type`, but the
/// fire sources `subagent_type` from the tool INPUT, so we keep the input shape.
struct FakeAgentTool {
    name: &'static str,
    fail: bool,
}

static FAKE_AGENT_CHILD_ID: once_cell::sync::Lazy<lingxi_core::types::AgentId> =
    once_cell::sync::Lazy::new(lingxi_core::types::AgentId::new);
impl HookAction for FakeAgentTool {
    const DESCRIPTION: &'static str = "run a subagent";
    const READ_ONLY: bool = false;
    fn name(&self) -> &str {
        self.name
    }

    fn run(
        &self,
        input: lingxi_core::types::utf16_json::Utf16JsonProjection,
    ) -> Result<ToolCallResult, ToolError> {
        if self.fail {
            return Err(ToolError::SubagentFailed {
                agent_id: *FAKE_AGENT_CHILD_ID,
                reason: "Agent: subagent failed".into(),
                terminal_hooks_owned: false,
            });
        }
        let subagent_type = input.string_at("/subagent_type").unwrap_or_default();
        Ok(ToolCallResult {
            data: tool_api::tool_trait::generated_builtin_result(&json!({
                "subagent_type": subagent_type,
                "result": "done",
                "agentId": FAKE_AGENT_CHILD_ID.as_uuid().to_string(),
            })),
            model_content: None,
            new_messages: vec![],
            context_modifier: None,
            is_error: false,
            subagent_hooks_fired: false,
            mcp_meta: None,
        })
    }
}

// ---- Recording hook: captures every SubagentStop event it sees ----

#[derive(Debug, Clone, PartialEq, Eq)]
struct SeenStop {
    /// `agent_id` stringified (the wire `agent:UUID` shape) — proves a real id
    /// rode on the event.
    agent_id: String,
    status: String,
    /// The hook context's `agent_type` — the dispatched `subagent_type`
    /// (claude-code's `agentType`).
    agent_type: Option<String>,
}

struct RecordingHandler {
    log: Arc<Mutex<Vec<SeenStop>>>,
}
#[async_trait]
impl BuiltinHookHandler for RecordingHandler {
    fn id(&self) -> &str {
        "record-subagent-stop"
    }
    async fn handle(&self, event: &HookEvent, ctx: &HookContext) -> HookResult {
        if let HookEvent::SubagentStop {
            agent_id, status, ..
        } = event
        {
            self.log.lock().unwrap().push(SeenStop {
                agent_id: agent_id.to_string(),
                status: status.clone(),
                agent_type: ctx.agent_type.clone(),
            });
        }
        HookResult {
            outcome: HookOutcome::Success,
            stdout: String::new().into(),
            stderr: String::new().into(),
            exit_code: None,
            response: None,
        }
    }
}

/// A `SubagentStop` hook that itself FAILS — proves the fire is best-effort.
struct FailingStopHook;
#[async_trait]
impl BuiltinHookHandler for FailingStopHook {
    fn id(&self) -> &str {
        "broken-subagent-stop-hook"
    }
    async fn handle(&self, _event: &HookEvent, _ctx: &HookContext) -> HookResult {
        HookResult {
            outcome: HookOutcome::Error,
            stdout: String::new().into(),
            stderr: "the subagent-stop hook itself blew up".into(),
            exit_code: Some(1),
            response: None,
        }
    }
}

async fn exec_recording(log: Arc<Mutex<Vec<SeenStop>>>) -> Arc<HookExecutorImpl> {
    let registry = Arc::new(RwLock::new(HookRegistry::new()));
    registry.write().await.register(builtin_hook(
        "record-subagent-stop",
        HookEventType::SubagentStop,
    ));
    let mut exec = HookExecutorImpl::new(registry, Arc::new(UnusedHttp), Arc::new(UnusedRuntime));
    exec.register_builtin(Arc::new(RecordingHandler { log }));
    Arc::new(exec)
}

#[tokio::test]
async fn successful_agent_fires_subagent_stop_completed() {
    let tool_use_id = ToolUseId::new();
    let api = two_turn_api(
        tool_use_id,
        "Agent",
        json!({ "subagent_type": "general-purpose", "prompt": "go" }),
    );
    let log = Arc::new(Mutex::new(Vec::<SeenStop>::new()));
    let hooks = exec_recording(log.clone()).await;
    let mut registry = ToolRegistry::new();
    registry.register_builtin(
        FakeAgentTool {
            name: "Agent",
            fail: false,
        }
        .registered(),
    );
    let orch = orch_with(api, hooks, registry);

    let outcome = orch.run_turn("spawn an agent").await.expect("turn ok");
    assert!(matches!(outcome, ConversationOutcome::EndTurn { .. }));

    let seen = log.lock().unwrap().clone();
    assert_eq!(
        seen.len(),
        1,
        "exactly one SubagentStop event must fire: {seen:?}"
    );
    assert_eq!(seen[0].status, "completed");
    // The dispatched `subagent_type` rides on the hook context's `agent_type`.
    assert_eq!(seen[0].agent_type.as_deref(), Some("general-purpose"));
    assert_eq!(seen[0].agent_id, FAKE_AGENT_CHILD_ID.to_string());
}

#[tokio::test]
async fn failed_agent_still_fires_subagent_stop_failed() {
    // The subagent STOPPED even though the dispatch errored — claude-code's stop
    // chokepoint runs at the loop's natural end regardless of outcome.
    let tool_use_id = ToolUseId::new();
    let api = two_turn_api(
        tool_use_id,
        "Agent",
        json!({ "subagent_type": "code-reviewer", "prompt": "go" }),
    );
    let log = Arc::new(Mutex::new(Vec::<SeenStop>::new()));
    let hooks = exec_recording(log.clone()).await;
    let mut registry = ToolRegistry::new();
    registry.register_builtin(
        FakeAgentTool {
            name: "Agent",
            fail: true,
        }
        .registered(),
    );
    let orch = orch_with(api, hooks, registry);

    let outcome = orch.run_turn("spawn an agent").await.expect("turn ok");
    assert!(matches!(outcome, ConversationOutcome::EndTurn { .. }));

    let seen = log.lock().unwrap().clone();
    assert_eq!(
        seen.len(),
        1,
        "a failed Agent dispatch must STILL fire SubagentStop: {seen:?}"
    );
    assert_eq!(seen[0].status, "failed");
    assert_eq!(seen[0].agent_id, FAKE_AGENT_CHILD_ID.to_string());
    assert_eq!(seen[0].agent_type.as_deref(), Some("code-reviewer"));
}

#[tokio::test]
async fn removed_task_alias_does_not_fire_subagent_stop() {
    let tool_use_id = ToolUseId::new();
    let api = two_turn_api(
        tool_use_id,
        "Task",
        json!({ "subagent_type": "general-purpose", "prompt": "go" }),
    );
    let log = Arc::new(Mutex::new(Vec::<SeenStop>::new()));
    let hooks = exec_recording(log.clone()).await;
    let mut registry = ToolRegistry::new();
    registry.register_builtin(
        FakeAgentTool {
            name: "Task",
            fail: false,
        }
        .registered(),
    );
    let orch = orch_with(api, hooks, registry);

    let outcome = orch.run_turn("spawn a task").await.expect("turn ok");
    assert!(matches!(outcome, ConversationOutcome::EndTurn { .. }));

    let seen = log.lock().unwrap().clone();
    assert!(
        seen.is_empty(),
        "removed Task name must not fire SubagentStop: {seen:?}"
    );
}

#[tokio::test]
async fn non_agent_tool_does_not_fire_subagent_stop() {
    let tool_use_id = ToolUseId::new();
    let api = two_turn_api(tool_use_id.clone(), "AlwaysOk", json!({}));
    let log = Arc::new(Mutex::new(Vec::<SeenStop>::new()));
    let hooks = exec_recording(log.clone()).await;
    let mut registry = ToolRegistry::new();
    registry.register_builtin(Arc::new(AlwaysOkTool {
        description: "ok",
        data: json!({"content": "all good"}),
    }));
    let orch = orch_with(api, hooks, registry);

    let outcome = orch.run_turn("do it").await.expect("turn ok");
    assert!(matches!(outcome, ConversationOutcome::EndTurn { .. }));

    assert!(
        log.lock().unwrap().is_empty(),
        "a non-Agent tool must not fire SubagentStop"
    );
}

#[tokio::test]
async fn failing_subagent_stop_hook_does_not_break_turn() {
    // The successful Agent dispatch fires SubagentStop; the registered hook
    // itself returns a non-success outcome. The turn must STILL complete
    // (best-effort, identical to the PostToolUse / WorktreeCreate arms).
    let tool_use_id = ToolUseId::new();
    let api = two_turn_api(
        tool_use_id,
        "Agent",
        json!({ "subagent_type": "general-purpose", "prompt": "go" }),
    );

    let registry = Arc::new(RwLock::new(HookRegistry::new()));
    registry.write().await.register(builtin_hook(
        "broken-subagent-stop-hook",
        HookEventType::SubagentStop,
    ));
    let mut exec = HookExecutorImpl::new(registry, Arc::new(UnusedHttp), Arc::new(UnusedRuntime));
    exec.register_builtin(Arc::new(FailingStopHook));
    let hooks = Arc::new(exec);

    let mut tools = ToolRegistry::new();
    tools.register_builtin(
        FakeAgentTool {
            name: "Agent",
            fail: false,
        }
        .registered(),
    );
    let orch = orch_with(api.clone(), hooks, tools);

    let outcome = orch
        .run_turn("spawn an agent")
        .await
        .expect("turn must succeed despite the subagent-stop hook itself failing");
    assert!(
        matches!(outcome, ConversationOutcome::EndTurn { .. }),
        "a failing SubagentStop hook must not break the turn: {outcome:?}"
    );
    assert_eq!(
        api.captured_msgs().await.len(),
        2,
        "the loop still reaches the terminating turn (2 API calls)"
    );
}
