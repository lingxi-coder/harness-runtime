//! Common test doubles for tool visibility and reminder delivery.

use crate::test_support::{
    noop_hook_executor, MockApiClient, MockOutputStream, NoOpPermissionGate, StaticMemoryProvider,
};
use crate::{ConversationOrchestrator, OrchestratorConfig};
use async_trait::async_trait;
use lingxi_core::types::utf16_json::Utf16JsonProjection;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use tool_api::context::ToolUseContext;
use tool_api::progress::ToolProgressSender;
use tool_api::registry::ToolRegistry;
use tool_api::tool_trait::{DescriptionOptions, PromptOptions, Tool, ToolCallResult, ToolError};

pub(super) fn reminder_orchestrator(
    config: OrchestratorConfig,
    tools: ToolRegistry,
    cwd: PathBuf,
) -> ConversationOrchestrator {
    ConversationOrchestrator::new(
        config,
        Arc::new(MockApiClient::new(vec![])),
        Arc::new(tools),
        noop_hook_executor(),
        Arc::new(NoOpPermissionGate),
        Arc::new(MockOutputStream::new()),
        Arc::new(StaticMemoryProvider::empty()),
        cwd,
    )
}

pub(super) fn registry_with(names: &[&'static str]) -> ToolRegistry {
    let mut registry = ToolRegistry::new();
    for &name in names {
        registry.register_builtin(named_tool(name));
    }
    registry
}

pub(super) fn named_tool(name: &'static str) -> Arc<dyn Tool> {
    Arc::new(ReminderTool { name, defer: false })
}

pub(super) fn deferred_tool(name: &'static str) -> Arc<dyn Tool> {
    Arc::new(ReminderTool { name, defer: true })
}

struct ReminderTool {
    name: &'static str,
    defer: bool,
}

#[async_trait]
impl Tool for ReminderTool {
    fn name(&self) -> &str {
        self.name
    }
    fn should_defer(&self) -> bool {
        self.defer
    }
    crate::test_tool::schema!({"type": "object", "properties": {}});
    crate::test_tool::metadata!(max_chars = 1024, concurrent = true, read_only = true);

    async fn check_permissions(
        &self,
        _input: &Utf16JsonProjection,
        _ctx: &ToolUseContext,
    ) -> permission::PermissionResult {
        crate::test_tool::allow("t")
    }
    async fn description(
        &self,
        _input: &Utf16JsonProjection,
        _opts: &DescriptionOptions,
    ) -> String {
        String::new()
    }
    async fn prompt(&self, _opts: &PromptOptions) -> Utf16JsonProjection {
        String::new().into()
    }
    async fn call(
        &self,
        _input: Utf16JsonProjection,
        _ctx: ToolUseContext,
        _tx: ToolProgressSender,
    ) -> Result<ToolCallResult, ToolError> {
        Ok(ToolCallResult {
            data: tool_api::tool_trait::generated_builtin_result(&serde_json::json!({})),
            model_content: None,
            new_messages: vec![],
            context_modifier: None,
            is_error: false,
            mcp_meta: None,
            subagent_hooks_fired: false,
        })
    }
}

pub(super) struct ReminderCoordinatorMode(AtomicBool);

impl lingxi_core::host::coordinator_mode::CoordinatorModeHandle for ReminderCoordinatorMode {
    fn is_enabled(&self) -> bool {
        self.0.load(Ordering::SeqCst)
    }
}

impl ReminderCoordinatorMode {
    pub(super) fn enabled() -> Arc<Self> {
        Arc::new(Self(AtomicBool::new(true)))
    }

    pub(super) fn disable(&self) {
        self.0.store(false, Ordering::SeqCst);
    }
}
