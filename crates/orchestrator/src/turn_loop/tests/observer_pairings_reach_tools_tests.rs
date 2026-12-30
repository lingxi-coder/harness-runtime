use crate::conversation::ConversationOrchestrator;
use crate::test_support::{
    noop_hook_executor, MockApiClient, MockOutputStream, NoOpPermissionGate, StaticMemoryProvider,
};
use crate::turn_loop::dispatch_tool_uses_tracked;
use crate::OrchestratorConfig;
use async_trait::async_trait;
use lingxi_core::host::observer_pairing::ObserverPairings;
use lingxi_core::types::{ContentBlock, ToolUseId};
use serde_json::json;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use tool_api::context::ToolUseContext;
use tool_api::registry::ToolRegistry;
use tool_api::tool_trait::{DescriptionOptions, PromptOptions, Tool, ToolCallResult, ToolError};

/// Reports back whether the dispatcher handed it the session's pairing
/// table, and whether it is the SAME allocation the host installed.
struct Probe(Arc<Mutex<Option<Option<Arc<ObserverPairings>>>>>);

#[async_trait]
impl Tool for Probe {
    fn name(&self) -> &str {
        "Probe"
    }
    crate::test_tool::schema!({"type": "object"});
    crate::test_tool::metadata!(max_chars = 1024, concurrent = true, read_only = true);

    async fn check_permissions(
        &self,
        _: &lingxi_core::types::utf16_json::Utf16JsonProjection,
        _: &ToolUseContext,
    ) -> permission::PermissionResult {
        crate::test_tool::allow("probe")
    }
    async fn description(
        &self,
        _: &lingxi_core::types::utf16_json::Utf16JsonProjection,
        _: &DescriptionOptions,
    ) -> String {
        String::new()
    }
    async fn prompt(
        &self,
        _: &PromptOptions,
    ) -> lingxi_core::types::utf16_json::Utf16JsonProjection {
        String::new().into()
    }
    async fn call(
        &self,
        _: lingxi_core::types::utf16_json::Utf16JsonProjection,
        ctx: ToolUseContext,
        _: tool_api::progress::ToolProgressSender,
    ) -> Result<ToolCallResult, ToolError> {
        *self.0.lock().unwrap() = Some(ctx.observer_pairings.clone());
        Ok(ToolCallResult::from_data(
            tool_api::tool_trait::generated_builtin_result(&json!({"ok": true})),
        ))
    }
}

async fn dispatch_with(table: Option<Arc<ObserverPairings>>) -> Option<Arc<ObserverPairings>> {
    let seen = Arc::new(Mutex::new(None));
    let mut registry = ToolRegistry::new();
    registry.register_builtin(Arc::new(Probe(seen.clone())) as Arc<dyn Tool>);
    let mut orch = ConversationOrchestrator::new(
        OrchestratorConfig::default(),
        Arc::new(MockApiClient::new(vec![])),
        Arc::new(registry),
        noop_hook_executor(),
        Arc::new(NoOpPermissionGate),
        Arc::new(MockOutputStream::new()),
        Arc::new(StaticMemoryProvider::empty()),
        PathBuf::from("/tmp"),
    );
    if let Some(table) = table {
        orch = orch.with_observer_pairings(table);
    }
    let uses = vec![(
        ToolUseId::new(),
        "Probe".to_string(),
        tool_api::tool_trait::generated_builtin_result(&json!({})),
        None,
    )];
    let (blocks, ..) = dispatch_tool_uses_tracked(&orch, &uses, None)
        .await
        .expect("dispatch must succeed");
    assert!(matches!(blocks[0], ContentBlock::ToolResult { .. }));
    let got = seen.lock().unwrap().clone();
    got.expect("the probe must have run")
}

/// The host installs one table; a tool must receive THAT allocation.
///
/// Both dispatch entry points funnel through one `ToolUseContext`
/// construction, so this covers the streaming driver (mobile, desktop) as
/// well as the plain turn loop. Without it, deleting the
/// `observer_pairings:` line from that literal compiles, ships, and leaves
/// `ObserverReport` answering "not armed" forever.
#[tokio::test]
async fn a_tool_receives_the_very_table_the_host_installed() {
    let installed = Arc::new(ObserverPairings::new());
    let received = dispatch_with(Some(installed.clone()))
        .await
        .expect("the table must reach the tool");
    assert!(
        Arc::ptr_eq(&installed, &received),
        "the tool must get the host's table, not a second one"
    );
}

/// A/B twin: a host that installs nothing hands the tool nothing, which is
/// what makes `ObserverReport` refuse rather than invent a pairing. Without
/// this the assertion above would pass against a dispatcher that always
/// manufactured a table.
#[tokio::test]
async fn a_host_without_observers_hands_the_tool_nothing() {
    assert!(dispatch_with(None).await.is_none());
}
