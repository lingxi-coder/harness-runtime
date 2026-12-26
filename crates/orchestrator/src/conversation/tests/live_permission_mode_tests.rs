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
    orchestrator_at(std::path::PathBuf::from("/work/repo"))
}

fn orchestrator_at(cwd: std::path::PathBuf) -> ConversationOrchestrator {
    ConversationOrchestrator::new(
        crate::OrchestratorConfig::default(),
        Arc::new(MockApiClient::new(vec![])),
        Arc::new(tool_api::registry::ToolRegistry::new()),
        noop_hook_executor(),
        Arc::new(LivePermissionGate(std::sync::RwLock::new("default".into()))),
        Arc::new(MockOutputStream::new()),
        Arc::new(StaticMemoryProvider::with_files(vec![])),
        cwd,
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
        orch.set_permission_mode(mode).await.unwrap();
        for active in [true, true, false, false] {
            orch.set_plan_mode(active).await.unwrap();
            let controls = orch.conversation_controls().await.unwrap();
            assert_eq!(controls.plan_active, active);
            assert!(controls
                .permission
                .modes
                .iter()
                .all(|item| item.mode != "plan"));
            assert_eq!(controls.permission.effective, mode);
            assert_eq!(controls.permission.requested, mode);
            assert_eq!(orch.permission_mode().as_deref(), Some(mode));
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
    orch.set_permission_mode("bypassPermissions").await.unwrap();
    orch.set_plan_mode(true).await.unwrap();
    for mode in ["default", "auto"] {
        orch.set_permission_mode(mode).await.unwrap();
        assert!(orch.plan_mode().await);
        assert_eq!(orch.permission_mode().as_deref(), Some(mode));
    }
    orch.set_plan_mode(false).await.unwrap();
    assert_eq!(orch.permission_mode().as_deref(), Some("auto"));
}

#[tokio::test]
async fn plan_reminders_rearm_only_on_transition() {
    let orch = orchestrator();
    orch.set_session_plan_mode(true).await.unwrap();
    assert!(orch.session.lock().await.plan_mode);
    assert!(!orch.plan_mode_turn_messages().await.is_empty());
    assert!(orch.session.lock().await.plan_reminder_shown);
    orch.set_session_plan_mode(true).await.unwrap();
    assert!(orch.session.lock().await.plan_reminder_shown);

    orch.set_session_plan_mode(false).await.unwrap();
    orch.set_session_plan_mode(true).await.unwrap();
    let session = orch.session.lock().await;
    assert!(session.plan_mode);
    assert!(!session.plan_reminder_shown);
    assert!(!session.plan_mode_exit_pending);
}

#[tokio::test]
async fn rejected_live_permission_mode_preserves_plan_state() {
    let orch = orchestrator();
    orch.set_session_plan_mode(true).await.unwrap();
    assert!(orch.set_permission_mode("invalid").await.is_err());
    assert_eq!(orch.permission_mode().as_deref(), Some("default"));
    let session = orch.session.lock().await;
    assert!(session.plan_mode);
    assert!(!session.plan_mode_exit_pending);
}

#[cfg(unix)]
#[tokio::test]
async fn manual_plan_changes_survive_immediate_cold_and_hot_resume_without_a_prompt() {
    use lingxi_core::host::{session_context::ConversationMode, OrchestratorHandle};
    use lingxi_core::types::SessionId;
    use platform_posix::fs::PosixFileSystem;
    use session::jsonl::JsonlWriter;

    let root = tempfile::tempdir().unwrap();
    let cwd = root.path().canonicalize().unwrap();
    let owner = SessionId::new();
    let sid = owner.as_uuid();
    let path = session::jsonl::session_path(&cwd, cwd.to_str().unwrap(), &sid.to_string());
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    let state_dir = cwd.join("state");
    std::fs::create_dir(&state_dir).unwrap();
    let durable = Arc::new(session::jsonl::DurableTranscriptWriter::open(state_dir).unwrap());
    let writer = Arc::new(
        JsonlWriter::new(path.clone(), Arc::new(PosixFileSystem::new(cwd.clone())))
            .with_durable_lock(durable),
    );
    writer
        .activate_session_target(owner, path.clone(), cwd.clone())
        .unwrap();
    let mut live = orchestrator_at(cwd.clone())
        .with_session_id(owner)
        .with_jsonl_writer(writer.clone())
        .without_host_environment_probes();
    live.config.interactive_session = true;
    live.bind_interactive_session_name(None);
    live.initialize_conversation_mode().await.unwrap();
    assert!(!std::fs::read_to_string(&path)
        .unwrap()
        .contains("mobileEmptySession"));
    let previous = SessionId::new();
    let previous_path = cwd.join(format!("{}.jsonl", previous.as_uuid()));
    let hot = orchestrator()
        .with_session_id(previous)
        .with_jsonl_writer(Arc::new(JsonlWriter::new(
            previous_path.clone(),
            Arc::new(PosixFileSystem::new(cwd.clone())),
        )))
        .without_host_environment_probes();
    hot.initialize_conversation_mode().await.unwrap();
    let previous_source = std::fs::read_to_string(&previous_path).unwrap();
    for (index, active) in [true, false, true, false, true].into_iter().enumerate() {
        if index == 3 {
            live.persist_message_to_jsonl(&ConversationMessage::user(
                lingxi_core::types::MessageId::new(),
                "only turn".into(),
            ))
            .await;
        }
        live.set_plan_mode(active).await.unwrap();
        live.set_plan_mode(active).await.unwrap();
        let source = std::fs::read_to_string(&path).unwrap();
        assert_eq!(source.matches("plan-workflow").count(), index + 1);
        assert_eq!(source.matches("mobileEmptySession").count(), 1);
        let loaded =
            session::jsonl::loader::route_captured_session_source(&path, sid, &source).unwrap();
        assert!(
            loaded.custom_titles.is_empty(),
            "an unnamed draft must not override the first prompt"
        );
        if index < 3 {
            assert_eq!(
                session::jsonl::validated_empty_draft_cwd(&source, &sid.to_string()).as_ref(),
                Some(&cwd)
            );
            assert_eq!(
                session::jsonl::loader::transcript_workspace_path(&path, &loaded).as_deref(),
                cwd.to_str()
            );
        }
        assert_eq!(loaded.malformed_line_count, 0);
        assert_eq!(loaded.messages_in_order.len(), usize::from(index >= 3));
        let replayed =
            crate::resume::replay_prepared_session(path.clone(), &source, &loaded, sid).unwrap();
        assert_eq!(replayed.state.plan_mode, active);
        assert_eq!(replayed.last_message_uuid.is_some(), index >= 3);

        let cold = orchestrator()
            .with_session_id(owner)
            .with_jsonl_writer(writer.clone())
            .without_host_environment_probes();
        cold.restore_captured_session_history(
            sid,
            &replayed.messages,
            &loaded.messages_in_order,
            false,
            permission::PermissionMode::Default,
            ConversationMode::Code,
            &source,
        )
        .await
        .unwrap();
        assert_eq!(cold.plan_mode().await, active);
        let snapshot = replayed.handle_runtime_snapshot();
        hot.resume_session(
            owner,
            replayed.state.history,
            replayed.last_message_uuid.map(|id| id.to_string()),
            None,
            snapshot,
        )
        .await
        .unwrap();
        assert_eq!(hot.plan_mode().await, active);
        for restored in [&cold, &hot] {
            assert_eq!(
                restored.plan_mode_exit_message().await.is_some(),
                index == 3
            );
            assert!(restored.plan_mode_exit_message().await.is_none());
        }
        assert_eq!(std::fs::read_to_string(&path).unwrap(), source);
        assert_eq!(
            std::fs::read_to_string(&previous_path).unwrap(),
            previous_source
        );
    }
}

#[test]
fn manual_plan_draft_with_session_start_hook_is_resumable() {
    use serde_json::json;
    let sid = uuid::Uuid::new_v4();
    let source = [
        json!({"type":"fixed-session-mode","sessionId":sid,"sessionMode":"code","instructionEpoch":0}),
        json!({"type":"attachment","sessionId":sid,"cwd":"/tmp","version":"1","timestamp":"2026-12-01T00:00:00Z",
            "uuid":uuid::Uuid::new_v4(),"parentUuid":null,"isSidechain":false,
            "attachment":{"type":"hook_additional_context","hookEvent":"SessionStart","hookName":"SessionStart",
                "toolUseID":"SessionStart","content":["startup"]}}),
        json!({"type":"custom-title","sessionId":sid,"customTitle":"Existing","mobileEmptySession":1,"cwd":"/tmp"}),
        json!({"type":"plan-workflow","sessionId":sid,"planActive":true}),
    ].into_iter().map(|row| format!("{row}\n")).collect::<String>();
    let loaded = session::jsonl::route_lines(&source);
    assert_eq!(loaded.messages_in_order.len(), 1);
    let replayed = crate::resume::replay_prepared_session(
        format!("/tmp/{sid}.jsonl").into(),
        &source,
        &loaded,
        sid,
    )
    .unwrap();
    assert!(replayed.handle_runtime_snapshot().plan_mode);
    assert_eq!(replayed.state.real_user_turns(), 0);
}

#[test]
fn manual_plan_exit_is_not_rearmed_after_a_later_turn() {
    use serde_json::json;
    let sid = uuid::Uuid::new_v4();
    let first = uuid::Uuid::new_v4();
    let source = [
        json!({"type":"user","sessionId":sid,"uuid":first,"parentUuid":null,"planActive":true,
            "message":{"role":"user","content":"make a plan"}}),
        json!({"type":"plan-workflow","sessionId":sid,"planActive":false}),
        json!({"type":"user","sessionId":sid,"uuid":uuid::Uuid::new_v4(),"parentUuid":first,
            "message":{"role":"user","content":"continue"}}),
    ]
    .into_iter()
    .map(|row| format!("{row}\n"))
    .collect::<String>();
    let loaded = session::jsonl::route_lines(&source);
    let state =
        crate::resume::state_from_messages_with_source(sid, &loaded.messages_in_order, &source);
    assert!(!state.plan_mode);
    assert!(!state.plan_mode_exit_pending);
}

#[test]
fn manual_plan_markers_observe_session_identity_and_later_successful_tools() {
    use serde_json::json;
    use uuid::Uuid;
    let sid = Uuid::new_v4();
    let select =
        |owner, active| json!({"type":"plan-workflow", "sessionId":owner, "planActive":active});
    for (tool, entering) in [("EnterPlanMode", true), ("ExitPlanMode", false)] {
        for failed in [false, true] {
            let call = Uuid::new_v4();
            let mut source = [
                select(sid, !entering),
                json!({"type":"assistant","sessionId":sid,"uuid":call,"parentUuid":null,
                    "message":{"role":"assistant","content":[{"type":"tool_use","id":"toolu_plan","name":tool,"input":{}}]}}),
                json!({"type":"user","sessionId":sid,"uuid":Uuid::new_v4(),"parentUuid":call,
                    "message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"toolu_plan","content":"done","is_error":failed}]}}),
                select(Uuid::new_v4(), entering == failed),
                json!({"type":"plan-workflow","sessionId":sid,"planActive":"true"}),
                json!({"type":"plan-workflow","sessionId":sid,"planActive":entering == failed,"isSidechain":true}),
            ].into_iter().map(|row| format!("{row}\n")).collect::<String>();
            let messages = session::jsonl::route_lines(&source).messages_in_order;
            assert_eq!(messages.len(), 2);
            let replay = |source: &str| {
                crate::resume::state_from_messages_with_source(sid, &messages, source).plan_mode
            };
            assert_eq!(replay(&source), entering != failed);
            source.push_str(&format!("{}\n", select(sid, entering == failed)));
            assert_eq!(replay(&source), entering == failed);
        }
    }
}

#[cfg(unix)]
#[tokio::test]
async fn manual_plan_change_rejects_another_sessions_writer_without_publishing() {
    use lingxi_core::host::OrchestratorHandle;
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join(format!("{}.jsonl", uuid::Uuid::new_v4()));
    let writer = Arc::new(session::jsonl::JsonlWriter::new(
        path.clone(),
        Arc::new(platform_posix::fs::PosixFileSystem::new(
            root.path().to_owned(),
        )),
    ));
    let orch = orchestrator().with_jsonl_writer(writer);
    assert!(orch.set_plan_mode(true).await.is_err());
    assert!(!orch.plan_mode().await);
    assert!(!path.exists());
}
