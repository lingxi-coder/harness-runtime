//! P1-c parity: a PreToolUse hook's `hookSpecificOutput.additionalContext` is
//! injected as its OWN `<system-reminder>` user message — NOT folded into the
//! tool_result content. Mirrors claude-code (`toolExecution.ts:845-846` +
//! `messages.ts:4117` `hook_additional_context` attachment, wrapped via
//! `wrapInSystemReminder`, `messages.ts:3097`). The sibling `systemMessage` (the
//! UI-notice field) is kept DISTINCT: claude-code routes it to a
//! `hook_system_message` attachment whose `normalizeAttachmentForAPI` returns
//! `[]` (`messages.ts:4258`), so it is transcript/user-facing only and NEVER
//! reaches the model — neither folded into the tool_result nor surfaced as a
//! model-facing message.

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
use lingxi_core::types::{ContentBlock, ConversationMessage, ToolUseId};
use orchestrator::ConversationOutcome;
use serde_json::json;
use std::sync::Arc;
use tokio::sync::RwLock;
use tool_api::registry::ToolRegistry;
use tool_api::tool_trait::{ToolCallResult, ToolError};

struct EchoTool;
impl HookAction for EchoTool {
    const DESCRIPTION: &'static str = "echo";
    const READ_ONLY: bool = true;
    fn name(&self) -> &str {
        "Echo"
    }

    fn run(
        &self,
        _input: lingxi_core::types::utf16_json::Utf16JsonProjection,
    ) -> Result<ToolCallResult, ToolError> {
        Ok(ToolCallResult {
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

/// A PreToolUse hook that returns BOTH a systemMessage (UI notice) and an
/// additionalContext (model-facing). Only the latter should become a separate
/// `<system-reminder>` message; the former stays folded into the tool_result.
struct AddContextHook;
#[async_trait]
impl BuiltinHookHandler for AddContextHook {
    fn id(&self) -> &str {
        "add-context"
    }
    async fn handle(&self, _event: &HookEvent, _ctx: &HookContext) -> HookResult {
        HookResult {
            outcome: HookOutcome::Success,
            stdout: String::new().into(),
            stderr: String::new().into(),
            exit_code: None,
            response: Some(HookResponse {
                system_message: Some("a UI notice".into()),
                additional_context: Some("USE THE NEW API".into()),
                ..Default::default()
            }),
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
        .register(builtin_hook(handler_id, HookEventType::PreToolUse));
    let mut exec = HookExecutorImpl::new(registry, Arc::new(UnusedHttp), Arc::new(UnusedRuntime));
    exec.register_builtin(handler);
    Arc::new(exec)
}

fn has_exact_visible_text(block: &ContentBlock, expected: &str) -> bool {
    match block {
        ContentBlock::Text { text, .. } => text == expected,
        ContentBlock::TextJsUtf16 {
            text,
            utf16_code_units,
            ..
        } => text == expected && utf16_code_units.iter().copied().eq(expected.encode_utf16()),
        _ => false,
    }
}

#[tokio::test]
async fn pre_tool_use_additional_context_is_a_separate_system_reminder_message() {
    let tool_use_id = ToolUseId::new();
    let api = two_turn_api(tool_use_id, "Echo", json!({}));
    let hooks = exec_with(Arc::new(AddContextHook), "add-context").await;
    let mut tools = ToolRegistry::new();
    tools.register_builtin(EchoTool.registered());
    let orch = orch_with(api.clone(), hooks, tools);

    let outcome = orch.run_turn("use echo").await.expect("turn ok");
    assert!(matches!(outcome, ConversationOutcome::EndTurn { .. }));

    let session = orch.session();
    let s = session.lock().await;

    // The tool_result user message: its ToolResult content must NOT contain the
    // additionalContext (it is surfaced as a separate message, not folded), and
    // it must NOT contain the `systemMessage` either. claude-code routes a
    // PreToolUse `systemMessage` to a `hook_system_message` attachment whose
    // `normalizeAttachmentForAPI` returns `[]` (`messages.ts:4258`): it is
    // transcript/user-facing only and NEVER reaches the model. So neither the
    // additionalContext NOR the systemMessage may leak into the tool_result.
    let tool_result_content = s
        .history
        .iter()
        .find_map(|m| match m {
            ConversationMessage::User { content, .. } => content.iter().find_map(|b| match b {
                ContentBlock::ToolResult { content, .. } => Some(content.clone()),
                _ => None,
            }),
            _ => None,
        })
        .expect("a tool_result user message exists");
    assert!(
        !tool_result_content
            .string_at("")
            .is_some_and(|text| text.contains("hook additional context")),
        "additionalContext must NOT be folded into the tool_result content: {tool_result_content:?}"
    );
    assert!(
        !tool_result_content.string_at("").is_some_and(|text| text.contains("a UI notice")),
        "systemMessage must NOT reach the model — it is transcript-only (messages.ts:4258): {tool_result_content:?}"
    );

    // A SEPARATE user message must carry the additionalContext wrapped exactly
    // as claude-code's `hook_additional_context` attachment renders it.
    let expected = "<system-reminder>\nPreToolUse:Echo hook additional context: USE THE NEW API\n</system-reminder>";
    let found_separate = s.history.iter().any(|m| match m {
        ConversationMessage::User { content, .. } => {
            content.iter().any(|b| has_exact_visible_text(b, expected))
        }
        _ => false,
    });
    assert!(
        found_separate,
        "additionalContext must be a SEPARATE <system-reminder> user message; history: {:?}",
        s.history
    );
}
