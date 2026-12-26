mod permission_preference_tests {
    use super::super::{model_preference, permission_preference};
    use super::*;

    #[test]
    fn independent_plan_controls_keep_the_selected_policy_across_transitions() {
        let tmp = tempfile::tempdir().unwrap();
        let cfg = test_config(tmp.path());
        let (handle, listener) = build_submit_handle(tmp.path());
        handle.runtime().block_on(async {
            let orchestrator: Arc<dyn lingxi_core::host::OrchestratorHandle> =
                handle.inner().orchestrator.clone();
            handle
                .submit(ClientCommand::SetPermissionMode {
                    mode: "default".into(),
                })
                .await
                .unwrap();
            listener.received.lock().await.clear();
            handle
                .submit(ClientCommand::SetPlanMode { enabled: true })
                .await
                .unwrap();
            assert_eq!(
                orchestrator.permission_mode().await.as_deref(),
                Some("default")
            );
            assert!(orchestrator.plan_mode().await);
            let events = drained(&listener).await;
            assert!(!events
                .iter()
                .any(|e| matches!(e, Ev::PermissionModeChanged { .. })));
            assert!(events
                .iter()
                .any(|e| matches!(e, Ev::ConversationControlsChanged { controls }
                if controls.plan_active && controls.permission.effective == "default")));
            handle
                .submit(ClientCommand::SetPermissionMode {
                    mode: "acceptEdits".into(),
                })
                .await
                .unwrap();
            assert!(orchestrator.plan_mode().await);
            handle
                .submit(ClientCommand::SetPlanMode { enabled: false })
                .await
                .unwrap();
            assert_eq!(
                orchestrator.permission_mode().await.as_deref(),
                Some("acceptEdits")
            );
            assert!(!orchestrator.plan_mode().await);
            assert_eq!(
                permission_preference::load(&cfg.lingxi_home),
                Some(permission::PermissionMode::AcceptEdits)
            );
        });
        drop(handle);
        let (restarted, _) = build_submit_handle(tmp.path());
        restarted.runtime().block_on(async {
            let orchestrator: Arc<dyn lingxi_core::host::OrchestratorHandle> =
                restarted.inner().orchestrator.clone();
            assert_eq!(
                orchestrator.permission_mode().await.as_deref(),
                Some("acceptEdits")
            );
            assert!(!orchestrator.plan_mode().await);
            restarted
                .submit(ClientCommand::SetPlanMode { enabled: true })
                .await
                .unwrap();
            assert!(orchestrator.plan_mode().await);
            assert_eq!(
                orchestrator.permission_mode().await.as_deref(),
                Some("acceptEdits")
            );
            restarted
                .submit(ClientCommand::NewSession {
                    cwd: None,
                    model: None,
                    mode: client::protocol::listings::SessionModeDto::Code,
                })
                .await
                .unwrap();
            assert_eq!(
                orchestrator.permission_mode().await.as_deref(),
                Some("acceptEdits")
            );
            assert!(!orchestrator.plan_mode().await);
        });
    }

    #[test]
    fn permission_preference_auto_uses_restored_model_before_controls() {
        let supported = "claude-sonnet-5";
        // Boot resolves the registered request ID, not the display alias.
        let unsupported = "claude-haiku-4-5-20251001";
        for (boot, historical, saved_auto, keep_model, effective) in [
            (supported, unsupported, false, false, "default"),
            (supported, unsupported, true, false, "default"),
            (unsupported, supported, false, false, "auto"),
            (unsupported, supported, true, false, "auto"),
            (supported, unsupported, true, true, "auto"),
            (unsupported, supported, true, true, "default"),
        ] {
            let target = if keep_model { boot } else { historical };
            for cold in [false, true] {
                let tmp = tempfile::tempdir().unwrap();
                let (id, _) = seed_replay_valid_session(tmp.path());
                let mut cfg = test_config(tmp.path());
                cfg.default_model = format!("anthropic/{boot}");
                let path =
                    session::jsonl::session_path(&cfg.lingxi_home, &cfg.cwd.to_string_lossy(), &id);
                let transcript = std::fs::read_to_string(&path)
                    .unwrap()
                    .lines()
                    .map(|line| {
                        let mut row: serde_json::Value = serde_json::from_str(line).unwrap();
                        if row["type"] == "assistant" {
                            row["message"]["model"] = historical.into();
                            row["modelProfile"] = "anthropic".into();
                        } else if row["type"] == "user" {
                            row["planActive"] = true.into();
                        }
                        format!("{row}\n")
                    })
                    .collect::<String>();
                std::fs::write(&path, transcript).unwrap();
                if saved_auto {
                    permission_preference::save(&cfg.lingxi_home, "auto").unwrap();
                }
                let saved_model = keep_model.then(|| format!("anthropic/{boot}"));
                if let Some(model) = &saved_model {
                    cfg.default_model = format!("anthropic/{historical}");
                    model_preference::save(&cfg.lingxi_home, model).unwrap();
                }
                if cold {
                    cfg.initial_session_id = Some(id.clone());
                    cfg.initial_session_transcript_path = Some(path);
                }
                let home = cfg.lingxi_home.clone();
                let (handle, listener) = build_submit_handle_with_config(cfg, tmp.path());
                handle.runtime().block_on(async {
                    let orch: Arc<dyn lingxi_core::host::OrchestratorHandle> =
                        handle.inner().orchestrator.clone();
                    if cold {
                        handle
                            .submit(ClientCommand::GetConversationControls)
                            .await
                            .unwrap();
                    } else {
                        assert_eq!(orch.get_status_snapshot().await.model, boot);
                        listener.received.lock().await.clear();
                        handle.resume_seeded_test_session(id.clone()).await.unwrap();
                    }
                    assert_eq!(orch.get_status_snapshot().await.model, target);
                    assert_eq!(orch.permission_mode().await.as_deref(), Some(effective));
                    assert_eq!(model_preference::load(&home), saved_model);
                    let events = drained(&listener).await;
                    let qualified = format!("anthropic/{target}");
                    let controls_index = events
                        .iter()
                        .position(|event| {
                            matches!(event,
                                Ev::ConversationControlsChanged { controls }
                                    if controls.qualified_model == qualified && controls.plan_active
                                    && controls.permission.requested == "auto"
                                    && controls.permission.effective == effective
                            )
                        })
                        .expect("restored model, Plan, and effective permission");
                    if !cold {
                        let resumed = events
                            .iter()
                            .position(|event| {
                                matches!(event,
                                    Ev::SessionResumed { session_id, .. } if session_id == &id
                                )
                            })
                            .unwrap();
                        let model = events
                            .iter()
                            .position(|event| {
                                matches!(event,
                                    Ev::ModelChanged { model, .. } if model == &qualified
                                )
                            })
                            .expect("publish the target model even without a saved preference");
                        assert!(resumed < model && model < controls_index);
                    }
                });
            }
        }
    }

    #[test]
    fn permission_preference_cold_resume_validates_full_access_before_replaying_plan() {
        for (saved, disabled, expected) in [
            (Some("bypassPermissions"), false, "bypassPermissions"),
            (Some("bypassPermissions"), true, "default"),
            (Some("acceptEdits"), false, "acceptEdits"),
            (None, false, "default"),
        ] {
            let tmp = tempfile::tempdir().unwrap();
            let (id, _) = seed_replay_valid_session(tmp.path());
            let mut cfg = test_config(tmp.path());
            let path =
                session::jsonl::session_path(&cfg.lingxi_home, &cfg.cwd.to_string_lossy(), &id);
            let mut settings = serde_json::json!({"permissions":{"defaultMode":"default"}});
            if disabled {
                settings["permissions"]["disableBypassPermissionsMode"] = "disable".into();
            }
            std::fs::write(cfg.lingxi_home.join("settings.json"), settings.to_string()).unwrap();
            if let Some(mode) = saved {
                permission_preference::save(&cfg.lingxi_home, mode).unwrap();
            }
            let mut transcript = String::new();
            for line in std::fs::read_to_string(&path).unwrap().lines() {
                let mut row: serde_json::Value = serde_json::from_str(line).unwrap();
                if row["type"] == "user" {
                    let metadata = serde_json::json!({
                        "type": "permission-mode", "sessionId": id,
                        "permissionMode": "bypassPermissions",
                    });
                    transcript.push_str(&format!("{metadata}\n"));
                    row["permissionMode"] = "bypassPermissions".into();
                    row["planActive"] = true.into();
                }
                transcript.push_str(&format!("{row}\n"));
            }
            std::fs::write(&path, transcript).unwrap();
            cfg.initial_session_id = Some(id.clone());
            cfg.initial_session_transcript_path = Some(path);
            let (handle, listener) = build_submit_handle_with_config(cfg, tmp.path());
            handle.runtime().block_on(async {
                let orchestrator: Arc<dyn lingxi_core::host::OrchestratorHandle> =
                    handle.inner().orchestrator.clone();
                assert_eq!(
                    orchestrator.permission_mode().await.as_deref(),
                    Some(expected)
                );
                assert!(orchestrator.plan_mode().await);
                let events = drained(&listener).await;
                assert!(events.iter().any(|event| matches!(event,
                    Ev::SessionResumed { session_id, messages, .. }
                        if session_id == &id && messages.len() == 2
                )));
                assert!(events.iter().any(|event| matches!(event,
                    Ev::PermissionModeChanged { mode } if mode == expected
                )));
                // Switching sessions in the same process must enforce the
                // same trust boundary even when the device has no choice.
                handle
                    .submit(ClientCommand::NewSession {
                        cwd: None,
                        model: None,
                        mode: SessionModeDto::Code,
                    })
                    .await
                    .unwrap();
                handle.resume_seeded_test_session(id).await.unwrap();
                assert_eq!(
                    orchestrator.permission_mode().await.as_deref(),
                    Some(expected)
                );
                assert!(orchestrator.plan_mode().await);
            });
        }
    }

    #[test]
    fn empty_plan_toggle_survives_hot_and_cold_resume_without_a_prompt() {
        for enabled in [true, false] {
            let tmp = tempfile::tempdir().unwrap();
            let mut cfg = test_config(tmp.path());
            let (handle, _) = build_submit_handle(tmp.path());
            let state = handle.runtime().block_on(async {
                let orchestrator: Arc<dyn lingxi_core::host::OrchestratorHandle> =
                    handle.inner().orchestrator.clone();
                handle
                    .submit(ClientCommand::SetPlanMode { enabled: true })
                    .await
                    .unwrap();
                if !enabled {
                    handle
                        .submit(ClientCommand::SetPlanMode { enabled })
                        .await
                        .unwrap();
                }
                let state = handle.workspace_state().await;
                handle
                    .submit(ClientCommand::NewSession {
                        cwd: None,
                        model: None,
                        mode: SessionModeDto::Code,
                    })
                    .await
                    .unwrap();
                assert!(!orchestrator.plan_mode().await);
                handle
                    .resume_seeded_test_session(state.session_id.clone())
                    .await
                    .unwrap();
                assert_eq!(orchestrator.plan_mode().await, enabled);
                state
            });
            drop(handle);
            super::session_owner_tests::wait_for_session_release(
                &cfg.lingxi_home,
                &state.session_id,
            );
            cfg.initial_session_id = Some(state.session_id);
            cfg.initial_session_transcript_path = Some(state.transcript_path.into());
            let (restarted, _) = build_submit_handle_with_config(cfg, tmp.path());
            restarted.runtime().block_on(async {
                let orchestrator: Arc<dyn lingxi_core::host::OrchestratorHandle> =
                    restarted.inner().orchestrator.clone();
                assert_eq!(orchestrator.plan_mode().await, enabled);
            });
        }
    }

    #[test]
    fn resuming_plan_does_not_overwrite_the_selected_policy() {
        let tmp = tempfile::tempdir().unwrap();
        let (session_id, _) = seed_replay_valid_session(tmp.path());
        let cfg = test_config(tmp.path());
        let path =
            session::jsonl::session_path(&cfg.lingxi_home, &cfg.cwd.to_string_lossy(), &session_id);
        let transcript = std::fs::read_to_string(&path)
            .unwrap()
            .lines()
            .map(|line| {
                let mut row: serde_json::Value = serde_json::from_str(line).unwrap();
                if row["type"] == "user" {
                    row["planActive"] = true.into();
                    row["permissionMode"] = "bypassPermissions".into();
                }
                format!("{row}\n")
            })
            .collect::<String>();
        std::fs::write(&path, transcript).unwrap();
        let (handle, _) = build_submit_handle(tmp.path());
        handle.runtime().block_on(async {
            let orchestrator: Arc<dyn lingxi_core::host::OrchestratorHandle> =
                handle.inner().orchestrator.clone();
            handle
                .submit(ClientCommand::SetPermissionMode {
                    mode: "default".into(),
                })
                .await
                .unwrap();
            handle.resume_seeded_test_session(session_id).await.unwrap();
            assert!(orchestrator.plan_mode().await);
            assert_eq!(
                orchestrator.permission_mode().await.as_deref(),
                Some("default")
            );
            handle
                .submit(ClientCommand::SetPlanMode { enabled: false })
                .await
                .unwrap();
            assert!(!orchestrator.plan_mode().await);
            assert_eq!(
                orchestrator.permission_mode().await.as_deref(),
                Some("default")
            );
        });
    }

    #[test]
    fn permission_preference_rejected_selection_keeps_previous_saved_choice() {
        let tmp = tempfile::tempdir().unwrap();
        let cfg = test_config(tmp.path());
        std::fs::create_dir_all(&cfg.lingxi_home).unwrap();
        std::fs::write(
            cfg.lingxi_home.join("settings.json"),
            r#"{"permissions":{"disableBypassPermissionsMode":"disable"}}"#,
        )
        .unwrap();
        let (handle, listener) = build_submit_handle(tmp.path());
        handle.runtime().block_on(async {
            handle
                .submit(ClientCommand::SetPermissionMode {
                    mode: "default".into(),
                })
                .await
                .unwrap();
            handle
                .submit(ClientCommand::SetPlanMode { enabled: true })
                .await
                .unwrap();
            listener.received.lock().await.clear();
            assert!(handle
                .submit(ClientCommand::SetPermissionMode {
                    mode: "bypassPermissions".into()
                })
                .await
                .is_err());
            assert_eq!(
                permission_preference::load(&cfg.lingxi_home),
                Some(permission::PermissionMode::Default)
            );
            let orchestrator: Arc<dyn lingxi_core::host::OrchestratorHandle> =
                handle.inner().orchestrator.clone();
            assert_eq!(
                orchestrator.permission_mode().await.as_deref(),
                Some("default")
            );
            assert!(orchestrator.plan_mode().await);
            assert!(!drained(&listener)
                .await
                .iter()
                .any(|event| matches!(event, Ev::PermissionModeChanged { .. })));
        });
    }

    #[test]
    fn permission_preference_save_failure_rolls_back_without_success_event() {
        let tmp = tempfile::tempdir().unwrap();
        let cfg = test_config(tmp.path());
        let (handle, listener) = build_submit_handle(tmp.path());
        handle.runtime().block_on(async {
            handle
                .submit(ClientCommand::SetPermissionMode {
                    mode: "default".into(),
                })
                .await
                .unwrap();
            handle
                .submit(ClientCommand::SetPlanMode { enabled: true })
                .await
                .unwrap();
            let path = cfg.lingxi_home.join("last-permission-mode.json");
            std::fs::remove_file(&path).unwrap();
            std::fs::create_dir(&path).unwrap();
            listener.received.lock().await.clear();
            assert!(handle
                .submit(ClientCommand::SetPermissionMode {
                    mode: "acceptEdits".into()
                })
                .await
                .is_err());
            let orchestrator: Arc<dyn lingxi_core::host::OrchestratorHandle> =
                handle.inner().orchestrator.clone();
            assert_eq!(
                orchestrator.permission_mode().await.as_deref(),
                Some("default")
            );
            assert!(orchestrator.plan_mode().await);
            assert!(!drained(&listener)
                .await
                .iter()
                .any(|event| matches!(event, Ev::PermissionModeChanged { .. })));
        });
    }
    #[test]
    fn permission_preference_default_and_dont_ask_survive_real_restart() {
        for mode in ["default", "dontAsk"] {
            let tmp = tempfile::tempdir().unwrap();
            let (handle, _) = build_submit_handle(tmp.path());
            handle.runtime().block_on(async {
                handle
                    .submit(ClientCommand::SetPermissionMode { mode: mode.into() })
                    .await
                    .unwrap();
            });
            drop(handle);
            let (restarted, _) = build_submit_handle(tmp.path());
            restarted.runtime().block_on(async {
                let orchestrator: Arc<dyn lingxi_core::host::OrchestratorHandle> =
                    restarted.inner().orchestrator.clone();
                assert_eq!(orchestrator.permission_mode().await.as_deref(), Some(mode));
            });
        }
    }

    #[test]
    fn permission_preference_disabled_bypass_does_not_block_new_session() {
        let tmp = tempfile::tempdir().unwrap();
        let cfg = test_config(tmp.path());
        permission_preference::save(&cfg.lingxi_home, "bypassPermissions").unwrap();
        std::fs::write(
            cfg.lingxi_home.join("settings.json"),
            r#"{"permissions":{"disableBypassPermissionsMode":"disable"}}"#,
        )
        .unwrap();
        let (handle, _) = build_submit_handle(tmp.path());
        handle.runtime().block_on(async {
            let orchestrator: Arc<dyn lingxi_core::host::OrchestratorHandle> =
                handle.inner().orchestrator.clone();
            assert_ne!(
                orchestrator.permission_mode().await.as_deref(),
                Some("bypassPermissions")
            );
            handle
                .submit(ClientCommand::NewSession {
                    cwd: None,
                    model: None,
                    mode: client::protocol::listings::SessionModeDto::Code,
                })
                .await
                .unwrap();
            assert_ne!(
                orchestrator.permission_mode().await.as_deref(),
                Some("bypassPermissions")
            );
            assert!(handle
                .submit(ClientCommand::SetPermissionMode {
                    mode: "bypassPermissions".into()
                })
                .await
                .is_err());
        });
    }
    #[test]
    fn permission_preference_headless_neither_inherits_nor_overwrites_user_choice() {
        let tmp = tempfile::tempdir().unwrap();
        let mut cfg = test_config(tmp.path());
        permission_preference::save(&cfg.lingxi_home, "dontAsk").unwrap();
        cfg.host_environment = Some(lingxi_core::host::MobileHostEnvironment::new(
            lingxi_core::host::MobileHostOs::Ios,
            None,
            lingxi_core::host::MobileDeviceClass::Phone,
            lingxi_core::host::MobileExecutionTarget::PhysicalDevice,
            lingxi_core::host::MobileLaunchMode::ScheduledHeadless,
        ));
        let home = cfg.lingxi_home.clone();
        let (handle, _) = build_submit_handle_with_config(cfg, tmp.path());
        handle.runtime().block_on(async {
            let orchestrator: Arc<dyn lingxi_core::host::OrchestratorHandle> =
                handle.inner().orchestrator.clone();
            assert_ne!(
                orchestrator.permission_mode().await.as_deref(),
                Some("dontAsk")
            );
            assert!(!orchestrator.plan_mode().await);
            assert!(handle
                .submit(ClientCommand::SetPlanMode { enabled: true })
                .await
                .is_err());
            assert!(!orchestrator.plan_mode().await);
            handle
                .submit(ClientCommand::SetPermissionMode {
                    mode: "acceptEdits".into(),
                })
                .await
                .unwrap();
            assert_eq!(
                orchestrator.permission_mode().await.as_deref(),
                Some("acceptEdits")
            );
            assert!(!orchestrator.plan_mode().await);
            assert_eq!(
                permission_preference::load(&home),
                Some(permission::PermissionMode::DontAsk)
            );
            handle
                .submit(ClientCommand::NewSession {
                    cwd: None,
                    model: None,
                    mode: client::protocol::listings::SessionModeDto::Code,
                })
                .await
                .unwrap();
            assert_ne!(
                orchestrator.permission_mode().await.as_deref(),
                Some("dontAsk")
            );
            assert!(!orchestrator.plan_mode().await);
            assert_eq!(
                permission_preference::load(&home),
                Some(permission::PermissionMode::DontAsk)
            );
        });
    }
    #[test]
    fn permission_preference_failed_save_preserves_requested_and_effective_modes() {
        let tmp = tempfile::tempdir().unwrap();
        let cfg = test_config(tmp.path());
        std::fs::create_dir_all(&cfg.lingxi_home).unwrap();
        std::fs::write(
            cfg.lingxi_home.join("settings.json"),
            r#"{"disableAutoMode":"disable"}"#,
        )
        .unwrap();
        let (handle, _) = build_submit_handle(tmp.path());
        handle.runtime().block_on(async {
            let orchestrator: Arc<dyn lingxi_core::host::OrchestratorHandle> =
                handle.inner().orchestrator.clone();
            let previous_effective = orchestrator.permission_mode().await;
            let previous_requested = handle
                .inner()
                .requested_permission_mode
                .lock()
                .unwrap()
                .clone();
            assert_eq!(previous_requested, "auto");
            assert_eq!(previous_effective.as_deref(), Some("default"));
            std::fs::create_dir_all(cfg.lingxi_home.join("last-permission-mode.json")).unwrap();
            assert!(handle
                .submit(ClientCommand::SetPermissionMode {
                    mode: "acceptEdits".into()
                })
                .await
                .is_err());
            assert_eq!(orchestrator.permission_mode().await, previous_effective);
            assert_eq!(
                *handle.inner().requested_permission_mode.lock().unwrap(),
                previous_requested
            );
            assert!(!orchestrator.plan_mode().await);
        });
    }
}
