//! WorktreeCreate belongs to the WorktreeManager lifecycle, before creation.
//! The dispatch layer must never synthesize a second after-the-fact event from
//! a tool name. Hook manager lifecycle coverage lives in hooks/worktree_manager.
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
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use tokio::sync::RwLock;
use tool_api::registry::ToolRegistry;
use tool_api::tool_trait::{ToolCallResult, ToolError};

// ---- Tools ----

/// A stand-in for the real `EnterWorktree` tool: registered under the same
/// `"EnterWorktree"` name and returning the same `{path, branch_name}` result
/// shape the real tool produces. Configurable: succeed with a fixed payload, or
/// always error (an errored create makes no worktree).
struct FakeEnterWorktreeTool {
    fail: bool,
    path: String,
    branch_name: String,
}
impl HookAction for FakeEnterWorktreeTool {
    const DESCRIPTION: &'static str = "enter worktree";
    const READ_ONLY: bool = false;
    fn name(&self) -> &str {
        "EnterWorktree"
    }

    fn run(
        &self,
        _input: lingxi_core::types::utf16_json::Utf16JsonProjection,
    ) -> Result<ToolCallResult, ToolError> {
        if self.fail {
            return Err(ToolError::Internal(
                "git error: not a git repository".into(),
            ));
        }
        Ok(ToolCallResult {
            data: tool_api::tool_trait::generated_builtin_result(
                &json!({ "path": self.path, "branch_name": self.branch_name }),
            ),
            model_content: None,
            new_messages: vec![],
            context_modifier: None,
            is_error: false,
            subagent_hooks_fired: false,
            mcp_meta: None,
        })
    }
}

// ---- Recording hook: captures every WorktreeCreate event it sees ----

#[derive(Debug, Clone, PartialEq, Eq)]
struct SeenWorktree {
    name: String,
    path: PathBuf,
    branch: String,
}

struct RecordingHandler {
    log: Arc<Mutex<Vec<SeenWorktree>>>,
}
#[async_trait]
impl BuiltinHookHandler for RecordingHandler {
    fn id(&self) -> &str {
        "record-worktree"
    }
    async fn handle(&self, event: &HookEvent, _ctx: &HookContext) -> HookResult {
        if let HookEvent::WorktreeCreate { name, path, branch } = event {
            self.log.lock().unwrap().push(SeenWorktree {
                name: name.clone(),
                path: path.clone(),
                branch: branch.clone(),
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

/// A hook must remain unreachable through a tool that only impersonates the name.
struct FailingWorktreeHook;
#[async_trait]
impl BuiltinHookHandler for FailingWorktreeHook {
    fn id(&self) -> &str {
        "broken-worktree-hook"
    }
    async fn handle(&self, _event: &HookEvent, _ctx: &HookContext) -> HookResult {
        HookResult {
            outcome: HookOutcome::Error,
            stdout: String::new().into(),
            stderr: "the worktree hook itself blew up".into(),
            exit_code: Some(1),
            response: None,
        }
    }
}

async fn exec_recording(log: Arc<Mutex<Vec<SeenWorktree>>>) -> Arc<HookExecutorImpl> {
    let registry = Arc::new(RwLock::new(HookRegistry::new()));
    registry.write().await.register(builtin_hook(
        "record-worktree",
        HookEventType::WorktreeCreate,
    ));
    let mut exec = HookExecutorImpl::new(registry, Arc::new(UnusedHttp), Arc::new(UnusedRuntime));
    exec.register_builtin(Arc::new(RecordingHandler { log }));
    Arc::new(exec)
}

#[tokio::test]
async fn successful_enter_worktree_does_not_synthesize_after_creation_hook() {
    let tool_use_id = ToolUseId::new();
    let api = two_turn_api(
        tool_use_id,
        "EnterWorktree",
        json!({ "slug": "user/feature" }),
    );
    let log = Arc::new(Mutex::new(Vec::<SeenWorktree>::new()));
    let hooks = exec_recording(log.clone()).await;
    let mut registry = ToolRegistry::new();
    registry.register_builtin(
        FakeEnterWorktreeTool {
            fail: false,
            path: "/tmp/repo-A/.lingxi/worktrees/user+feature".into(),
            branch_name: "worktree-user+feature".into(),
        }
        .registered(),
    );
    let orch = orch_with(api, hooks, registry);

    let outcome = orch.run_turn("make a worktree").await.expect("turn ok");
    assert!(matches!(outcome, ConversationOutcome::EndTurn { .. }));

    assert!(
        log.lock().unwrap().is_empty(),
        "the manager, not tool dispatch, owns WorktreeCreate"
    );
}

#[tokio::test]
async fn failed_enter_worktree_does_not_fire_worktree_create() {
    let tool_use_id = ToolUseId::new();
    let api = two_turn_api(
        tool_use_id.clone(),
        "EnterWorktree",
        json!({ "slug": "user/feature" }),
    );
    let log = Arc::new(Mutex::new(Vec::<SeenWorktree>::new()));
    let hooks = exec_recording(log.clone()).await;
    let mut registry = ToolRegistry::new();
    registry.register_builtin(
        FakeEnterWorktreeTool {
            fail: true,
            path: String::new(),
            branch_name: String::new(),
        }
        .registered(),
    );
    let orch = orch_with(api, hooks, registry);

    let outcome = orch.run_turn("make a worktree").await.expect("turn ok");
    assert!(matches!(outcome, ConversationOutcome::EndTurn { .. }));

    let seen = log.lock().unwrap().clone();
    assert!(
        seen.is_empty(),
        "an errored EnterWorktree must NOT fire WorktreeCreate: {seen:?}"
    );
}

#[tokio::test]
async fn non_worktree_tool_does_not_fire_worktree_create() {
    let tool_use_id = ToolUseId::new();
    let api = two_turn_api(tool_use_id.clone(), "AlwaysOk", json!({}));
    let log = Arc::new(Mutex::new(Vec::<SeenWorktree>::new()));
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
        "a non-worktree tool must not fire WorktreeCreate"
    );
}

#[tokio::test]
async fn tool_name_cannot_trigger_an_unrelated_worktree_create_hook() {
    // This fake tool does not create through WorktreeManager. Its name cannot
    // trigger a lifecycle hook, including one which would fail real creation.
    let tool_use_id = ToolUseId::new();
    let api = two_turn_api(
        tool_use_id,
        "EnterWorktree",
        json!({ "slug": "user/feature" }),
    );

    let registry = Arc::new(RwLock::new(HookRegistry::new()));
    registry.write().await.register(builtin_hook(
        "broken-worktree-hook",
        HookEventType::WorktreeCreate,
    ));
    let mut exec = HookExecutorImpl::new(registry, Arc::new(UnusedHttp), Arc::new(UnusedRuntime));
    exec.register_builtin(Arc::new(FailingWorktreeHook));
    let hooks = Arc::new(exec);

    let mut tools = ToolRegistry::new();
    tools.register_builtin(
        FakeEnterWorktreeTool {
            fail: false,
            path: "/tmp/repo-A/.lingxi/worktrees/user+feature".into(),
            branch_name: "worktree-user+feature".into(),
        }
        .registered(),
    );
    let orch = orch_with(api.clone(), hooks, tools);

    let outcome = orch
        .run_turn("make a worktree")
        .await
        .expect("turn must succeed despite the worktree hook itself failing");
    assert!(
        matches!(outcome, ConversationOutcome::EndTurn { .. }),
        "a failing WorktreeCreate hook must not break the turn: {outcome:?}"
    );
    assert_eq!(
        api.captured_msgs().await.len(),
        2,
        "the loop still reaches the terminating turn (2 API calls)"
    );
}
