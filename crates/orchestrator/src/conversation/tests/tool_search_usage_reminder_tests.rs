use super::reminder_fixture::{
    deferred_tool, registry_with, reminder_orchestrator, ReminderCoordinatorMode,
};
use crate::{ConversationOrchestrator, OrchestratorConfig};
use lingxi_core::types::MessageId;
use std::path::PathBuf;
use std::sync::{Arc, Mutex as StdMutex};
use tool_api::registry::ToolRegistry;

static ENV_LOCK: StdMutex<()> = StdMutex::new(());

fn registry(deferral_enabled: bool) -> ToolRegistry {
    let mut reg = registry_with(&["ToolSearch"]);
    for name in ["Zeta", "Alpha"] {
        reg.register_builtin(deferred_tool(name));
    }
    if deferral_enabled {
        reg.set_deferral(Arc::new(tool_api::defer::DeferralState::new(
            tool_api::defer::ToolSearchMode::Enabled,
            false,
        )));
    }
    reg.refresh_tool_search_view();
    reg
}

async fn orch(reg: ToolRegistry, assistant_turns: usize) -> ConversationOrchestrator {
    let orch = reminder_orchestrator(
        OrchestratorConfig::default(),
        reg,
        PathBuf::from("/work/repo"),
    );
    {
        let mut s = orch.session.lock().await;
        for _ in 0..assistant_turns {
            s.history
                .push(lingxi_core::types::ConversationMessage::Assistant {
                    per_turn_effort: None,
                    id: MessageId::new(),
                    content: vec![lingxi_core::types::ContentBlock::Text {
                        text: "ok".into(),
                        citations: None,
                    }],
                    stop_reason: None,
                    resumable: None,
                });
        }
    }
    orch
}

#[tokio::test]
async fn the_gate_is_off_by_default() {
    let _g = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    std::env::remove_var("LINGXI_TOOL_SEARCH_REMINDER");
    let orch = orch(registry(true), 40).await;
    assert!(
        orch.tool_search_usage_reminder_message(false)
            .await
            .is_none(),
        "`Lda()` is null in a stock install ⇒ `Uzm` returns [] immediately"
    );
}

#[tokio::test]
async fn with_the_gate_on_it_lists_the_undiscovered_tools_sorted() {
    let _g = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    std::env::set_var("LINGXI_TOOL_SEARCH_REMINDER", "1");
    let mode = ReminderCoordinatorMode::enabled();
    let orch = orch(registry(true), 40)
        .await
        .with_coordinator_mode(mode.clone())
        .with_coordinator_simple_mode_for_test(false);
    assert!(orch.tools.find_by_name("ToolSearch").is_some());
    assert!(orch
        .tool_search_usage_reminder_message(false)
        .await
        .is_none());
    mode.disable();
    let msg = orch.tool_search_usage_reminder_message(false).await;
    std::env::remove_var("LINGXI_TOOL_SEARCH_REMINDER");
    let text = msg.expect("40 turns > everyNTurns=15").text_content();
    assert!(text.starts_with("<system-reminder>\n"), "got: {text}");
    assert!(
        text.contains("not loaded in this conversation yet: Alpha, Zeta."),
        "sorted, no remainder; got: {text}"
    );
    // The mark was recorded ⇒ the next call is inside the interval.
    assert!(orch
        .tool_search_usage_reminder_message(false)
        .await
        .is_none());
}

#[tokio::test]
async fn it_never_fires_alongside_a_todo_reminder_or_with_deferral_off() {
    let _g = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    std::env::set_var("LINGXI_TOOL_SEARCH_REMINDER", "1");

    let with_todo = orch(registry(true), 40).await;
    let a = with_todo.tool_search_usage_reminder_message(true).await;

    // `mBr()!=="tst"` — deferral off ⇒ mode is `Standard`.
    let no_defer = orch(registry(false), 40).await;
    let b = no_defer.tool_search_usage_reminder_message(false).await;

    // Not enough assistant turns yet.
    let too_soon = orch(registry(true), 3).await;
    let c = too_soon.tool_search_usage_reminder_message(false).await;

    std::env::remove_var("LINGXI_TOOL_SEARCH_REMINDER");
    assert!(a.is_none(), "task_reminder_same_turn");
    assert!(b.is_none(), "mode_not_tst");
    assert!(c.is_none(), "turnsSinceLastToolSearch < everyNTurns");
}
