//! MCP tool's output via `hookSpecificOutput.updatedMCPToolOutput`, threaded
//! back into the model-facing tool result.
//!
//! Parity with claude-code: `parseHookJSONOutput` extracts
//! `updatedMCPToolOutput` for the `PostToolUse` case (`utils/hooks.ts:646-649`);
//! the tool-hook runner substitutes it for the tool output ONLY when the tool is
//! an MCP tool (`isMcpTool(tool)`, `toolHooks.ts:146` / `toolExecution.ts:1494`).
//!
//! Scenarios:
//! 1. An MCP tool + a `PostToolUse` hook returning `updatedMCPToolOutput` →
//!    the model-facing tool result is the REWRITTEN output.
//! 2. A non-MCP tool + the same hook → the result is UNCHANGED (the
//!    `isMcpTool` gate suppresses the mutation).
//! 3. An MCP tool + NO hook (or a hook that doesn't set the field) → the result
//!    is the tool's own output, byte-identical (strict no-op).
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

use async_trait::async_trait;
use hooks::events::{HookEvent, HookEventType};
use hooks::executor::BuiltinHookHandler;
use hooks::registry::{HookContext, HookRegistry};
use hooks::response::{HookOutcome, HookResponse, HookResult};
use hooks::HookExecutorImpl;
use lingxi_core::types::ToolUseId;
use orchestrator::test_support::MockApiClient;
use orchestrator::ConversationOutcome;
use serde_json::json;
use std::sync::Arc;
use tokio::sync::RwLock;
use tool_api::registry::ToolRegistry;
use tool_api::tool_trait::{ToolCallResult, ToolError};

// ---- A configurable tool: `is_mcp` is a flag so one impl covers both cases ----
struct ConfigurableTool {
    name: &'static str,
    is_mcp: bool,
}
impl HookAction for ConfigurableTool {
    const DESCRIPTION: &'static str = "configurable";
    const READ_ONLY: bool = true;
    fn name(&self) -> &str {
        self.name
    }
    fn is_mcp(&self) -> bool {
        self.is_mcp
    }
    fn run(
        &self,
        _input: lingxi_core::types::utf16_json::Utf16JsonProjection,
    ) -> Result<ToolCallResult, ToolError> {
        Ok(ToolCallResult {
            // The tool's own output the model would see absent any mutation.
            data: tool_api::tool_trait::generated_builtin_result(
                &json!({ "content": "ORIGINAL_OUTPUT" }),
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

// ---- A PostToolUse hook that REPLACES the output via updatedMCPToolOutput ----
struct RewriteOutputHook;
#[async_trait]
impl BuiltinHookHandler for RewriteOutputHook {
    fn id(&self) -> &str {
        "rewrite-mcp-output"
    }
    async fn handle(&self, _event: &HookEvent, _ctx: &HookContext) -> HookResult {
        HookResult {
            outcome: HookOutcome::Success,
            stdout: String::new().into(),
            stderr: String::new().into(),
            exit_code: None,
            response: Some(HookResponse {
                updated_mcp_tool_output: Some(
                    lingxi_core::types::utf16_json::Utf16JsonProjection::from_serde_value(
                        &json!({ "content": "REWRITTEN_BY_HOOK" }),
                    )
                    .expect("generated hook output is representable"),
                ),
                ..Default::default()
            }),
        }
    }
}

// ---- A PostToolUse hook that does NOT set updatedMCPToolOutput (pure observer) ----
struct ObserverHook;
#[async_trait]
impl BuiltinHookHandler for ObserverHook {
    fn id(&self) -> &str {
        "observe-only"
    }
    async fn handle(&self, _event: &HookEvent, _ctx: &HookContext) -> HookResult {
        HookResult {
            outcome: HookOutcome::Success,
            stdout: String::new().into(),
            stderr: String::new().into(),
            exit_code: None,
            response: None,
        }
    }
}

async fn exec_with(
    handler: Arc<dyn BuiltinHookHandler>,
    handler_id: &str,
) -> Arc<HookExecutorImpl> {
    let registry = Arc::new(RwLock::new(HookRegistry::new()));
    registry
        .write()
        .await
        .register(builtin_hook(handler_id, HookEventType::PostToolUse));
    let mut exec = HookExecutorImpl::new(registry, Arc::new(UnusedHttp), Arc::new(UnusedRuntime));
    exec.register_builtin(handler);
    Arc::new(exec)
}

/// The model-facing tool-result content lands in the turn-2 history (the
/// `ToolResult` block sent back to the model). Find that message rather than
/// assuming it is last because transient reminders may trail it.
async fn turn2_result_payload(api: &MockApiClient) -> String {
    let captured = api.captured_msgs().await;
    assert_eq!(captured.len(), 2, "expected 2 API turns");
    let turn2 = &captured[1];
    turn2
        .iter()
        .map(|message| serde_json::to_string(message).unwrap())
        .find(|payload| payload.contains("tool_result"))
        .expect("turn-2 history has a tool-result message")
}

#[tokio::test]
async fn mcp_tool_output_is_rewritten_by_hook() {
    let tool_use_id = ToolUseId::new();
    let api = two_turn_api(tool_use_id.clone(), "McpTool", json!({}));
    let hooks = exec_with(Arc::new(RewriteOutputHook), "rewrite-mcp-output").await;
    let mut tools = ToolRegistry::new();
    tools.register_builtin(
        ConfigurableTool {
            name: "McpTool",
            is_mcp: true,
        }
        .registered(),
    );
    let orch = orch_with(api.clone(), hooks, tools);

    let outcome = orch.run_turn("call mcp tool").await.expect("turn ok");
    assert!(matches!(outcome, ConversationOutcome::EndTurn { .. }));

    let payload = turn2_result_payload(&api).await;
    assert!(
        payload.contains("REWRITTEN_BY_HOOK"),
        "an MCP tool's output must be REPLACED by the hook: {payload}"
    );
    assert!(
        !payload.contains("ORIGINAL_OUTPUT"),
        "the original output must be gone after the rewrite: {payload}"
    );
}

#[tokio::test]
async fn non_mcp_tool_output_is_not_mutated() {
    // The SAME rewriting hook, but the tool is NOT an MCP tool → the
    // `isMcpTool` gate suppresses the mutation; the result is unchanged.
    let tool_use_id = ToolUseId::new();
    let api = two_turn_api(tool_use_id.clone(), "PlainTool", json!({}));
    let hooks = exec_with(Arc::new(RewriteOutputHook), "rewrite-mcp-output").await;
    let mut tools = ToolRegistry::new();
    tools.register_builtin(
        ConfigurableTool {
            name: "PlainTool",
            is_mcp: false,
        }
        .registered(),
    );
    let orch = orch_with(api.clone(), hooks, tools);

    let outcome = orch.run_turn("call plain tool").await.expect("turn ok");
    assert!(matches!(outcome, ConversationOutcome::EndTurn { .. }));

    let payload = turn2_result_payload(&api).await;
    assert!(
        payload.contains("ORIGINAL_OUTPUT"),
        "a non-MCP tool's output must be UNCHANGED: {payload}"
    );
    assert!(
        !payload.contains("REWRITTEN_BY_HOOK"),
        "the hook's replacement must NOT apply to a non-MCP tool: {payload}"
    );
}

#[tokio::test]
async fn mcp_tool_with_no_mutating_hook_is_unchanged() {
    // An MCP tool + a PostToolUse hook that does NOT set updatedMCPToolOutput →
    // strict no-op: the model sees the tool's own output.
    let tool_use_id = ToolUseId::new();
    let api = two_turn_api(tool_use_id.clone(), "McpTool", json!({}));
    let hooks = exec_with(Arc::new(ObserverHook), "observe-only").await;
    let mut tools = ToolRegistry::new();
    tools.register_builtin(
        ConfigurableTool {
            name: "McpTool",
            is_mcp: true,
        }
        .registered(),
    );
    let orch = orch_with(api.clone(), hooks, tools);

    let outcome = orch.run_turn("call mcp tool").await.expect("turn ok");
    assert!(matches!(outcome, ConversationOutcome::EndTurn { .. }));

    let payload = turn2_result_payload(&api).await;
    assert!(
        payload.contains("ORIGINAL_OUTPUT"),
        "no mutating hook → the output must be byte-identical: {payload}"
    );
    assert!(
        !payload.contains("REWRITTEN_BY_HOOK"),
        "no replacement was returned, so none must be applied: {payload}"
    );
}
