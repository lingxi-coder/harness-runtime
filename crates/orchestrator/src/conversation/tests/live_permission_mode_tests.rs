use super::*;
use crate::test_support::{
    noop_hook_executor, MockApiClient, MockOutputStream, StaticMemoryProvider,
};

struct LivePermissionGate(std::sync::RwLock<String>);

#[async_trait::async_trait]
impl lingxi_core::host::PermissionGate for LivePermissionGate {
    async fn check(
        &self,
        _tool_name: &str,
        _input: &lingxi_core::types::utf16_json::Utf16JsonProjection,
    ) -> lingxi_core::host::PermissionDecision {
        lingxi_core::host::PermissionDecision::Allow
    }

    async fn set_permission_mode(&self, mode: &str) -> Result<(), String> {
        if !matches!(
            mode,
            "default" | "auto" | "dontAsk" | "acceptEdits" | "bypassPermissions"
        ) {
            return Err("invalid permission mode".into());
        }
        *self.0.write().unwrap() = mode.to_owned();
        Ok(())
    }

    fn permission_mode(&self) -> Option<String> {
        Some(self.0.read().unwrap().clone())
    }
}

fn orchestrator() -> ConversationOrchestrator {
    ConversationOrchestrator::new(
        crate::OrchestratorConfig::default(),
        Arc::new(MockApiClient::new(vec![])),
        Arc::new(tool_api::registry::ToolRegistry::new()),
        noop_hook_executor(),
        Arc::new(LivePermissionGate(std::sync::RwLock::new("default".into()))),
        Arc::new(MockOutputStream::new()),
        Arc::new(StaticMemoryProvider::with_files(vec![])),
        std::path::PathBuf::from("/work/repo"),
    )
}

#[tokio::test]
async fn plan_controls_preserve_the_live_policy_across_repeated_entries_and_exits() {
    use lingxi_core::host::OrchestratorHandle;
    let orch = orchestrator();
    for mode in [
        "default",
        "auto",
        "bypassPermissions",
        "acceptEdits",
        "dontAsk",
    ] {
        orch.set_chat_permission_mode(mode).await.unwrap();
        for active in [true, true, false, false] {
            orch.set_plan_mode(active).await.unwrap();
            let controls = orch.conversation_controls().await.unwrap();
            assert_eq!(controls.plan_active, active);
            assert_eq!(controls.permission.effective, mode);
            assert_eq!(controls.permission.requested, mode);
            assert_eq!(orch.permission_mode().as_deref(), Some(mode));
            assert_eq!(orch.chat_permission_mode().await.as_deref(), Some(mode));
        }
        assert!(orch.plan_mode_turn_messages().await.is_empty());
        assert!(orch.plan_mode_exit_message().await.is_some());
        assert!(orch.plan_mode_exit_message().await.is_none());
    }
}

#[tokio::test]
async fn changing_policy_inside_plan_survives_exit() {
    use lingxi_core::host::OrchestratorHandle;
    let orch = orchestrator();
    orch.set_chat_permission_mode("bypassPermissions")
        .await
        .unwrap();
    orch.set_plan_mode(true).await.unwrap();
    for mode in ["default", "auto"] {
        orch.set_chat_permission_mode(mode).await.unwrap();
        assert!(orch.plan_mode().await);
        assert_eq!(orch.permission_mode().as_deref(), Some(mode));
    }
    orch.set_plan_mode(false).await.unwrap();
    assert_eq!(orch.permission_mode().as_deref(), Some("auto"));
}

#[tokio::test]
async fn live_permission_mode_enters_plan_and_rearms_reminders_only_on_transition() {
    let orch = orchestrator();
    orch.set_permission_mode("plan").await.unwrap();
    assert!(orch.session.lock().await.plan_mode);
    assert!(!orch.plan_mode_turn_messages().await.is_empty());
    assert!(orch.session.lock().await.plan_reminder_shown);
    orch.set_permission_mode("plan").await.unwrap();
    assert!(orch.session.lock().await.plan_reminder_shown);

    orch.set_session_plan_mode(false).await;
    orch.set_permission_mode("plan").await.unwrap();
    let session = orch.session.lock().await;
    assert!(session.plan_mode);
    assert!(!session.plan_reminder_shown);
    assert!(!session.plan_mode_exit_pending);
}

#[tokio::test]
async fn rejected_live_permission_mode_preserves_plan_state() {
    let orch = orchestrator();
    orch.set_permission_mode("plan").await.unwrap();
    assert!(orch.set_permission_mode("invalid").await.is_err());
    assert_eq!(orch.permission_mode().as_deref(), Some("default"));
    let session = orch.session.lock().await;
    assert!(session.plan_mode);
    assert!(!session.plan_mode_exit_pending);
}
