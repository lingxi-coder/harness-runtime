use super::unused_host::{UnusedHttp, UnusedRuntime};
use hooks::{registry::HookRegistry, HookExecutorImpl};
use orchestrator::test_support::{
    MockApiClient, MockOutputStream, NoOpPermissionGate, StaticMemoryProvider,
};
use orchestrator::{ConversationOrchestrator, OrchestratorConfig};
use std::sync::Arc;
use tokio::sync::RwLock;
use tool_api::registry::ToolRegistry;

pub(super) fn orch_with(hooks: Arc<HookExecutorImpl>) -> ConversationOrchestrator {
    ConversationOrchestrator::new(
        OrchestratorConfig::default(),
        Arc::new(MockApiClient::new(vec![])),
        Arc::new(ToolRegistry::new()),
        hooks,
        Arc::new(NoOpPermissionGate),
        Arc::new(MockOutputStream::new()),
        Arc::new(StaticMemoryProvider::empty()),
        std::env::temp_dir(),
    )
}

pub(super) async fn load_session_mod(
    id: &str,
    dir: &tempfile::TempDir,
    module: &std::path::Path,
) -> Arc<hooks::mods::ModHost> {
    let host = hooks::mods::ModHost::start(None).await.unwrap();
    host.load(
        id,
        dir.path(),
        module,
        lingxi_core::types::utf16_json::Utf16JsonProjection::from_serde_value(&serde_json::json!(
            {}
        ))
        .expect("generated Mod options are representable"),
    )
    .await
    .unwrap();
    host
}

pub(super) fn with_session_mod(
    host: Arc<hooks::mods::ModHost>,
) -> (ConversationOrchestrator, Arc<MockOutputStream>) {
    let mut registry = HookRegistry::new();
    registry.set_mod_host(host);
    let registry = Arc::new(RwLock::new(registry));
    let exec = Arc::new(HookExecutorImpl::new(
        registry.clone(),
        Arc::new(UnusedHttp),
        Arc::new(UnusedRuntime),
    ));
    let output = Arc::new(MockOutputStream::new());
    let orch = ConversationOrchestrator::new(
        OrchestratorConfig::default(),
        Arc::new(MockApiClient::new(vec![])),
        Arc::new(ToolRegistry::new()),
        exec,
        Arc::new(NoOpPermissionGate),
        output.clone(),
        Arc::new(StaticMemoryProvider::empty()),
        std::env::temp_dir(),
    )
    .with_hook_registry(registry);
    (orch, output)
}
