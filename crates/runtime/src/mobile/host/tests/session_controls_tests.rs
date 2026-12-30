use super::*;
use client::protocol::events::{CostDto, TurnOutcomeDto};
use lingxi_core::host::{rooted_fs, FileHistorySink, OrchestratorHandle};

#[test]
fn mobile_turn_files_use_only_live_commits_and_reject_edits_after_publication() {
    let tmp = tempfile::tempdir().unwrap();
    let (handle, _) = build_submit_handle(tmp.path());
    handle.runtime().block_on(async {
        let session = handle.active_session_id();
        let root = tmp.path().canonicalize().unwrap();
        let name = Path::new("created.txt");
        let path = root.join(name);
        *handle.active_cancel.lock().await = Some(Arc::new(super::super::ActiveTurn::new_owned(
            None,
            session.clone(),
            1,
        )));
        handle
            .event_sink
            .emit(Ev::TurnStarted { turn_id: None })
            .await;
        let history = handle.inner.turn_files.as_ref().unwrap();
        let receipt = rooted_fs::write_file_after_permission_checked(
            &root,
            name,
            &path,
            &path,
            b"change",
            &rooted_fs::RootedWriteExpectation::Missing,
        )
        .unwrap();
        history.committed_edit("write", &path, None, b"change".to_vec(), &receipt);
        assert!(handle.turn_file_snapshots(session.clone()).await.is_empty());
        handle
            .event_sink
            .emit(Ev::TurnEnded {
                outcome: TurnOutcomeDto::EndTurn,
                stop_reason: None,
                cost: CostDto {
                    total_usd: 0.0,
                    input_tokens: 0,
                    output_tokens: 0,
                    api_calls: 0,
                    session_duration_secs: 0,
                    formatted: String::new(),
                    by_account: vec![],
                },
            })
            .await;
        let snapshots = handle.turn_file_snapshots(session.clone()).await;
        assert_eq!(snapshots.len(), 1);
        assert_eq!(snapshots[0].files, ["created.txt"]);
        assert_eq!(snapshots[0].action, "undo");
        let token = snapshots[0].token.clone();
        assert_eq!(
            handle
                .apply_turn_file_action(session.clone(), token.clone(), true)
                .await,
            "conflict"
        );
        *handle.active_cancel.lock().await = None;
        assert_eq!(
            handle
                .apply_turn_file_action(uuid::Uuid::new_v4().to_string(), token.clone(), true)
                .await,
            "unavailable"
        );
        assert_eq!(
            handle
                .apply_turn_file_action(session.clone(), token.clone(), true)
                .await,
            "redo"
        );
        assert!(!path.exists());
        assert_eq!(
            handle
                .apply_turn_file_action(session.clone(), token.clone(), false)
                .await,
            "undo"
        );
        assert_eq!(std::fs::read(&path).unwrap(), b"change");
        std::fs::write(&path, b"user").unwrap();
        assert_eq!(
            handle.apply_turn_file_action(session, token, true).await,
            "conflict"
        );
        assert_eq!(std::fs::read(&path).unwrap(), b"user");
    });
}

#[test]
fn mobile_session_account_rejects_missing_owner_and_busy_session_before_mutation() {
    let tmp = tempfile::tempdir().unwrap();
    let (handle, _) = build_submit_handle(tmp.path());
    handle.runtime().block_on(async {
        let session = handle.active_session_id();
        let status = handle.inner.orchestrator.get_status_snapshot().await;
        let current = lingxi_core::host::qualified_model_ref(&status.model, status.model_profile.as_deref());
        let scope = crate::provider_accounts::account_store_scope(
            &handle.lingxi_home, &format!("{:?}", handle.inner.credentials.account_storage_backend()));
        let request = serde_json::json!({
            "action":"set_session_account", "expectedRevision":0, "selection":null,
            "expectedModel":current, "targetModel":current, "storeScope":scope, "confirmMetered":false,
        }).to_string();
        assert_eq!(handle.session_account(session.clone()).await.unwrap(),"null");
        assert!(handle.session_account(String::new()).await.is_err());
        assert!(handle.set_session_account(uuid::Uuid::new_v4().to_string(),request.clone()).await.is_err());
        let locked = handle.loop_transition.lock().await;
        assert!(handle.set_session_account(session.clone(),request.clone()).await.is_err());
        drop(locked);
        assert!(!handle.lingxi_home.join("provider-accounts/sessions").exists());
        handle.set_session_account(session.clone(),request).await.unwrap();
        assert_eq!(handle.session_account(session).await.unwrap(),"null");
    });
}
