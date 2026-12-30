use super::{dispatch_tool_uses_tracked, ConversationOrchestrator};
use crate::test_support::{
    noop_hook_executor, MockApiClient, MockOutputStream, NoOpPermissionGate, StaticMemoryProvider,
};
use crate::OrchestratorConfig;
use async_trait::async_trait;
use lingxi_core::types::ToolUseId;
use serde_json::json;
use std::path::PathBuf;
use std::sync::Arc;
use tool_api::context::ToolUseContext;
use tool_api::progress::ToolProgressSender;
use tool_api::registry::ToolRegistry;
use tool_api::tool_trait::{DescriptionOptions, PromptOptions, Tool, ToolCallResult, ToolError};

/// A tool whose `call` returns the requested `ToolError` immediately.
struct FailingTool {
    name: &'static str,
    abort: bool,
}

#[async_trait]
impl Tool for FailingTool {
    fn name(&self) -> &str {
        self.name
    }
    crate::test_tool::schema!({"type": "object", "properties": {}});
    crate::test_tool::metadata!(max_chars = 1024 * 1024, concurrent = true, read_only = true);

    async fn check_permissions(
        &self,
        _input: &lingxi_core::types::utf16_json::Utf16JsonProjection,
        _ctx: &ToolUseContext,
    ) -> permission::PermissionResult {
        crate::test_tool::allow("test")
    }
    async fn description(
        &self,
        _input: &lingxi_core::types::utf16_json::Utf16JsonProjection,
        _opts: &DescriptionOptions,
    ) -> String {
        "failing-tool".into()
    }
    async fn prompt(
        &self,
        _opts: &PromptOptions,
    ) -> lingxi_core::types::utf16_json::Utf16JsonProjection {
        String::new().into()
    }
    async fn call(
        &self,
        _input: lingxi_core::types::utf16_json::Utf16JsonProjection,
        _ctx: ToolUseContext,
        _tx: ToolProgressSender,
    ) -> Result<ToolCallResult, ToolError> {
        if self.abort {
            Err(ToolError::Aborted)
        } else {
            Err(ToolError::Internal("boom".into()))
        }
    }
}

fn orch_with(out: MockOutputStream) -> ConversationOrchestrator {
    let mut registry = ToolRegistry::new();
    registry.register_builtin(Arc::new(FailingTool {
        name: "AbortTool",
        abort: true,
    }) as Arc<dyn Tool>);
    registry.register_builtin(Arc::new(FailingTool {
        name: "BoomTool",
        abort: false,
    }) as Arc<dyn Tool>);
    ConversationOrchestrator::new(
        OrchestratorConfig::default(),
        Arc::new(MockApiClient::new(vec![])),
        Arc::new(registry),
        noop_hook_executor(),
        Arc::new(NoOpPermissionGate),
        Arc::new(out),
        Arc::new(StaticMemoryProvider::empty()),
        PathBuf::from("/tmp"),
    )
}

/// `ToolError::Aborted` from a tool's own `call` ⇒ `toolDenialKind:
/// "interrupted"`, both on the SDK frame and in the orchestrator's
/// persistence side-table.
#[tokio::test]
async fn aborted_tool_is_stamped_interrupted() {
    let out = MockOutputStream::new();
    let orch = orch_with(out.clone());
    let id = ToolUseId::new();
    let uses = vec![(
        id.clone(),
        "AbortTool".to_string(),
        tool_api::tool_trait::generated_builtin_result(&json!({})),
        None,
    )];
    let (blocks, _, _, _) = dispatch_tool_uses_tracked(&orch, &uses, None)
        .await
        .expect("dispatch");
    assert_eq!(blocks.len(), 1);

    let denials = out.denial_snapshot().await;
    assert_eq!(
        denials,
        vec![(id.clone(), "interrupted".to_string())],
        "an aborted tool must emit exactly one `interrupted` denial frame"
    );
    assert_eq!(
        orch.transcript
            .tool_denial_kinds
            .lock()
            .await
            .get(&id.to_string())
            .map(String::as_str),
        Some("interrupted"),
        "the kind must also be recorded for the persisted tool_result line"
    );
}

/// A NON-abort tool failure is an ordinary error result — no denial kind
/// (claude-code `YDd` returns `undefined` unless the error is an
/// AbortError / interrupted ShellError).
#[tokio::test]
async fn ordinary_tool_error_is_not_stamped() {
    let out = MockOutputStream::new();
    let orch = orch_with(out.clone());
    let id = ToolUseId::new();
    let uses = vec![(
        id.clone(),
        "BoomTool".to_string(),
        tool_api::tool_trait::generated_builtin_result(&json!({})),
        None,
    )];
    let _ = dispatch_tool_uses_tracked(&orch, &uses, None)
        .await
        .expect("dispatch");
    assert!(
        out.denial_snapshot().await.is_empty(),
        "a plain tool failure must not carry a toolDenialKind"
    );
    assert!(orch.transcript.tool_denial_kinds.lock().await.is_empty());
}
