//! Test sessions without live hooks, permissions or memory files.
//! Every call owns fresh mocks so cases do not share state.

use crate::test_support::{
    noop_hook_executor, MockApiClient, MockOutputStream, NoOpPermissionGate, StaticMemoryProvider,
};
use crate::{ConversationOrchestrator, OrchestratorApiClient, OrchestratorConfig};
use lingxi_core::host::OutputStream;
use std::path::PathBuf;
use std::sync::Arc;
use tool_api::registry::ToolRegistry;

pub(crate) fn new(
    config: OrchestratorConfig,
    api: Arc<dyn OrchestratorApiClient>,
    tools: Arc<ToolRegistry>,
    output: Arc<dyn OutputStream>,
    cwd: PathBuf,
) -> ConversationOrchestrator {
    ConversationOrchestrator::new(
        config,
        api,
        tools,
        noop_hook_executor(),
        Arc::new(NoOpPermissionGate),
        output,
        Arc::new(StaticMemoryProvider::empty()),
        cwd,
    )
}

pub(crate) fn with_tools(
    tools: Arc<ToolRegistry>,
    output: Arc<dyn OutputStream>,
    cwd: PathBuf,
) -> ConversationOrchestrator {
    new(
        OrchestratorConfig::default(),
        Arc::new(MockApiClient::new(vec![])),
        tools,
        output,
        cwd,
    )
}

pub(crate) fn empty(cwd: PathBuf) -> ConversationOrchestrator {
    with_tools(
        Arc::new(ToolRegistry::new()),
        Arc::new(MockOutputStream::new()),
        cwd,
    )
}

/// One-shot prefetch tasks run on Tokio, with no simulated delay or cancellation.
pub(crate) struct InlineRuntime;
#[async_trait::async_trait]
impl lingxi_core::host::RuntimeSpawner for InlineRuntime {
    async fn spawn(
        &self,
        name: &str,
        task: std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + 'static>>,
    ) -> Result<lingxi_core::host::BackgroundTaskHandle, lingxi_core::host::RuntimeError> {
        tokio::spawn(task);
        Ok(lingxi_core::host::BackgroundTaskHandle {
            task_name: name.to_string(),
            task_id: 0,
        })
    }
    async fn sleep(&self, _d: std::time::Duration) {}
    async fn cancel(
        &self,
        _h: &lingxi_core::host::BackgroundTaskHandle,
    ) -> Result<(), lingxi_core::host::RuntimeError> {
        Ok(())
    }
}
