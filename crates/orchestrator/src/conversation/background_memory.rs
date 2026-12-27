//! Main-session wiring for native file extraction and automatic consolidation.
use super::reminders_impl::{source_user_meta, wrap_system_reminder_source};
use super::*;
use lingxi_core::host::subagent_spawn::SubagentStopScope;
use lingxi_core::host::SubagentSpawnRequest;
use lingxi_core::types::utf16_json::Utf16JsonProjection;
use tasks::auto_dream::{AutoDreamRunContext, AutoDreamScheduler};

#[derive(Default)]
pub(super) struct MemoryWorkerFlags {
    pub(super) extract: bool,
    pub(super) cadence: u32,
    dream: serde_json::Value,
}

impl MemoryWorkerFlags {
    fn read_cache(path: &std::path::Path) -> serde_json::Value {
        let Ok(mut config) = migrations::global_config::read_map(path) else {
            return serde_json::Value::Null;
        };
        config
            .remove("cachedGrowthBookFeatures")
            .filter(serde_json::Value::is_object)
            .or_else(|| config.remove("cachedFeatureFlags"))
            .unwrap_or_default()
    }

    pub(super) fn resolve(mut lookup: impl FnMut(&str) -> serde_json::Value) -> Self {
        let cadence = lookup("tengu_bramble_lintel")
            .as_f64()
            .filter(|value| value.is_finite() && *value > 0.0)
            .unwrap_or(1.0)
            .ceil() as u32;
        Self {
            extract: migrations::context::js_truthy(&lookup("tengu_passport_quail")),
            cadence,
            dream: lookup("tengu_onyx_plover"),
        }
    }
}

fn background_update_message(
    update: &crate::prompt::memory_update::MemoryUpdate,
) -> ConversationMessage {
    memory_notice(
        MessageId::new(),
        &crate::prompt::memory_update::render_memory_update(update),
    )
}

fn memory_notice(id: MessageId, body: &Utf16JsonProjection) -> ConversationMessage {
    source_user_meta(id, wrap_system_reminder_source(body)).with_origin(Utf16JsonProjection::plain(
        serde_json::json!({"type":"background_memory_update"}),
    ))
}

fn memory_toggle_body(enabled: bool) -> &'static str {
    if enabled {
        "Auto-memory was turned back on, so the instructions in your system prompt to save memories apply again to what comes from here on. Do not save what was said while it was off unless the user asks."
    } else {
        "Auto-memory was turned off, so the instructions in your system prompt to save memories no longer apply. Saved memories are kept: if the user asks, look them up, edit them or delete them."
    }
}

fn memory_toggle_state(attachment: &Utf16JsonProjection) -> Option<bool> {
    if attachment.string_at("/type")? != "critical_system_reminder" {
        return None;
    }
    let enabled = attachment.at_pointer("/autoMemory")?.as_bool()?;
    (attachment.string_at("/content")? == memory_toggle_body(enabled)).then_some(enabled)
}

/// One admitted settings snapshot for the active local-memory store.
#[derive(Clone, Debug)]
pub struct MemoryPreferences {
    /// Validated directory, selected with the native source/trust precedence.
    pub directory: std::path::PathBuf,
    /// Explicit auto-memory setting before environment overrides.
    pub enabled: Option<bool>,
    /// Explicit consolidation preference before feature availability gates.
    pub auto_dream_enabled: Option<bool>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{
        noop_hook_executor, MockApiClient, MockOutputStream, NoOpPermissionGate,
        StaticMemoryProvider,
    };
    use lingxi_core::host::{BackgroundTaskHandle, RuntimeError, RuntimeSpawner};
    use std::path::PathBuf;

    struct NoBackgroundRuntime;
    #[async_trait::async_trait]
    impl RuntimeSpawner for NoBackgroundRuntime {
        async fn spawn(
            &self,
            _: &str,
            _: std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>>,
        ) -> Result<BackgroundTaskHandle, RuntimeError> {
            panic!("activation and context loading must not launch a memory selector");
        }
        async fn sleep(&self, _: std::time::Duration) {}
        async fn cancel(&self, _: &BackgroundTaskHandle) -> Result<(), RuntimeError> {
            Ok(())
        }
    }
    struct NoQueries;
    #[async_trait::async_trait]
    impl sidequery::SideQueryClient for NoQueries {
        async fn query(
            &self,
            _: sidequery::SideQueryRequest,
        ) -> Result<sidequery::SideQueryResponse, sidequery::SideQueryError> {
            panic!("activation and index loading must not issue a selector request");
        }
    }
    fn orchestrator(prefetch: Arc<memory::prefetch::MemoryPrefetch>) -> ConversationOrchestrator {
        ConversationOrchestrator::new(
            crate::OrchestratorConfig::default(),
            Arc::new(MockApiClient::new(vec![])),
            Arc::new(tool_api::registry::ToolRegistry::new()),
            noop_hook_executor(),
            Arc::new(NoOpPermissionGate),
            Arc::new(MockOutputStream::new()),
            Arc::new(StaticMemoryProvider::empty()),
            PathBuf::from("/tmp"),
        )
        .with_memory_prefetch(prefetch)
    }

    #[test]
    fn memory_worker_cache_is_scoped_and_accepts_both_native_cache_keys() {
        use serde_json::json;
        let home = tempfile::tempdir().unwrap();
        let path = home.path().join(branding::GLOBAL_CONFIG_FILE);
        assert!(MemoryWorkerFlags::read_cache(&path).is_null());
        std::fs::write(&path, "{").unwrap();
        assert!(MemoryWorkerFlags::read_cache(&path).is_null());
        let features = json!({
            "tengu_passport_quail": "false",
            "tengu_bramble_lintel": 1.5,
            "tengu_onyx_plover": {"available":true}
        });
        for key in ["cachedFeatureFlags", "cachedGrowthBookFeatures"] {
            std::fs::write(&path, json!({(key): features}).to_string()).unwrap();
            let cache = MemoryWorkerFlags::read_cache(&path);
            let flags = MemoryWorkerFlags::resolve(|key| cache[key].clone());
            assert!(flags.extract);
            assert_eq!(flags.cadence, 2);
            assert_eq!(flags.dream, features["tengu_onyx_plover"]);
        }
    }

    fn assert_memory_notice_row(
        row: ConversationMessage,
        model: &str,
        expected: &serde_json::Value,
        name: &str,
    ) {
        let user = ConversationMessage::user(MessageId::new(), "next turn".into());
        let mut messages = vec![row.clone(), user.clone()];
        let typed = [row.id()].into_iter().collect();
        llm_runtime::convert::project_memory_notices(&mut messages, &typed, || {
            lingxi_core::host::model_capabilities::prompt_system_turns_for(model)
        });
        let wire = llm_runtime::convert::normalize_messages_for_api(messages);
        let actual = if expected["role"] == "system" {
            assert_eq!(wire[0].id(), user.id(), "{name}");
            let ConversationMessage::System {
                api_system: Some(body),
                ..
            } = &wire[1]
            else {
                panic!("missing system notice in {name}");
            };
            body.content[0].visible_text().unwrap()
        } else {
            assert_eq!(wire.len(), 1, "{name}");
            let ConversationMessage::User { content, .. } = &wire[0] else {
                panic!("{name}")
            };
            assert_eq!(content[1].visible_text(), Some("next turn"));
            content[0].visible_text().unwrap()
        };
        assert_eq!(actual, expected["text"], "{name}");
    }

    #[tokio::test]
    async fn memory_358_native_toggles_keep_the_original_protocol_and_announce_changes_once() {
        for resumed in [false, true] {
            check_native_memory_toggles(resumed).await;
        }
    }

    async fn check_native_memory_toggles(resumed: bool) {
        use lingxi_core::host::instructions::InstructionRendering;
        let captures: serde_json::Value = serde_json::from_str(include_str!(
            "../../../../scripts/tests/fixtures/memory_toggle_358.json"
        ))
        .unwrap();
        let mut checked = 0;
        for case in captures["cases"].as_array().unwrap() {
            let model = case["model"].as_str().unwrap();
            let initial = case["initial"].as_bool().unwrap();
            let temp = tempfile::tempdir().unwrap();
            let mut roots = memory::memdir::paths::memdir_roots_at(temp.path(), temp.path(), false);
            let directory = temp.path().join("memory");
            roots.user_memdir = directory.clone();
            std::fs::create_dir(&directory).unwrap();
            if !resumed {
                std::fs::write(directory.join("MEMORY.md"), "fixture memory index").unwrap();
            }
            let prefetch = Arc::new(memory::prefetch::MemoryPrefetch::new(
                Arc::new(memory::selector::MemorySelector::new(Arc::new(NoQueries))),
                Arc::new(NoBackgroundRuntime),
                roots,
            ));
            prefetch.set_enabled(initial);
            let preferences = Arc::new(std::sync::Mutex::new(MemoryPreferences {
                directory,
                enabled: Some(initial),
                auto_dream_enabled: None,
            }));
            let state = preferences.clone();
            let mut orch = orchestrator(prefetch.clone()).with_memory_preferences_provider(
                Arc::new(move |_| {
                    let value = state.lock().unwrap().clone();
                    Box::pin(async move { Ok(value) })
                }),
            );
            orch.session.lock().await.model = model.into();
            orch.config.context_rendering = InstructionRendering::Announced;
            for (i, turn) in case["turns"].as_array().unwrap().iter().enumerate() {
                let enabled = turn["enabled"].as_bool().unwrap();
                preferences.lock().unwrap().enabled = Some(enabled);
                if resumed && i > 0 {
                    // A new host already loaded the new setting when the
                    // saved session's prompt and attachment chain mount.
                    prefetch.set_enabled(enabled);
                    orch.prompt_runtime
                        .prompt_snapshot_resume
                        .store(true, std::sync::atomic::Ordering::Release);
                    orch.prompt_runtime
                        .memory_resume_prompt_checked
                        .store(false, std::sync::atomic::Ordering::Release);
                    orch.refresh_instruction_context(
                        lingxi_core::host::instructions::InstructionRefreshReason::SessionStart,
                    );
                }
                // A preview sees the change but cannot consume its notice.
                let _ = orch.provider_system_prompt().await.unwrap();
                let system = orch
                    .provider_system_prompt_for_main_request()
                    .await
                    .unwrap();
                orch.record_prompt_snapshot_if_needed(Some(&system), &[])
                    .await;
                assert_eq!(prefetch.is_enabled(), enabled);
                assert_eq!(orch.active_memory_path().is_some(), enabled);
                let text = system.display_text();
                assert_eq!(
                    text.contains("# auto memory\n") || text.contains("# Memory\n"),
                    turn["systemMemory"],
                    "{model} initial={initial} turn={i}"
                );
                let announcements = orch.context_announcement_messages().await;
                assert_eq!(
                    announcements
                        .iter()
                        .any(|message| message.text_content().contains("fixture memory index")),
                    !resumed && initial && i == 0
                );
                if !turn["notice"].is_null() {
                    let [notice] = announcements.as_slice() else {
                        panic!("{model} turn={i} unexpected announcements: {announcements:?}")
                    };
                    assert_memory_notice_row(notice.clone(), model, &turn["notice"], model);
                    let history = orch.session.lock().await.model_context_history();
                    let attachments = orch.context_attachment_history(&history);
                    let payload = attachments.last().unwrap();
                    assert_eq!(
                        serde_json::from_str::<serde_json::Value>(
                            &payload.to_json_string().unwrap()
                        )
                        .unwrap(),
                        turn["attachment"]
                    );
                    let restored =
                        ConversationOrchestrator::memory_toggle_projection(notice.id(), payload)
                            .unwrap();
                    assert_eq!(&restored, notice);
                } else if i > 0 {
                    assert!(
                        announcements.is_empty(),
                        "unexpected file announcement: {announcements:?}"
                    );
                }
                assert!(orch.context_announcement_messages().await.is_empty());
                checked += 1;
            }
            // Two previews that cancel each other need no model notice.
            for enabled in [!initial, initial] {
                preferences.lock().unwrap().enabled = Some(enabled);
                orch.refresh_memory_activation().await;
            }
            assert!(orch.context_announcement_messages().await.is_empty());
        }
        assert_eq!(checked, 16);
    }

    #[tokio::test]
    async fn memory_358_update_envelopes_match_the_next_user_turn() {
        use crate::prompt::memory_update::{MemoryUpdate, MemoryUpdateSource};
        let captures: serde_json::Value = serde_json::from_str(include_str!(
            "../../../../scripts/tests/fixtures/memory_workers_358.json"
        ))
        .unwrap();
        let root = PathBuf::from(captures["directory"].as_str().unwrap());
        let mut checked = 0;
        for case in captures["records"].as_array().unwrap() {
            let Some(expected) = case["reminders"].get(0) else {
                continue;
            };
            let name = case["name"].as_str().unwrap();
            let paths = match case["action"].as_str().unwrap() {
                "mixed" => vec![root.join("MEMORY.md"), root.join("a<1>&b.md")],
                "index" => vec![root.join("MEMORY.md")],
                "prune" => vec![root.join("file.md")],
                "topic" => vec![root.join("a<1>&b.md")],
                _ => unreachable!(),
            };
            let (source, summary) = if case["dreams"].as_array().unwrap().is_empty() {
                (
                    MemoryUpdateSource::Extract,
                    memory::auto_memory_extract::extraction_write_summary(&paths),
                )
            } else {
                let update =
                    tasks::auto_dream::AutoDreamUpdate::from_touched_paths(paths.clone()).unwrap();
                (MemoryUpdateSource::Dream, update.summary)
            };
            let row = background_update_message(&MemoryUpdate {
                source,
                summary: summary.into(),
                paths: paths
                    .iter()
                    .map(|p| p.to_string_lossy().into_owned())
                    .collect(),
                in_context_paths: paths
                    .iter()
                    .filter(|p| p.ends_with("MEMORY.md"))
                    .map(|p| p.to_string_lossy().into_owned())
                    .collect(),
            });
            assert_memory_notice_row(row, case["model"].as_str().unwrap(), expected, name);
            checked += 1;
        }
        assert_eq!(checked, 7);
    }

    #[tokio::test]
    async fn recorded_memory_prompt_tracks_live_enable_disable_and_retarget_on_resume() {
        for exclude in [false, true] {
            check_recorded_memory_prompt_transitions(exclude).await;
        }
    }

    async fn check_recorded_memory_prompt_transitions(exclude: bool) {
        use lingxi_core::host::{FileSystem, PromptToolDescription};
        use platform_posix::fs::PosixFileSystem;
        use session::jsonl::writer::JsonlWriter;
        let temp = tempfile::tempdir().unwrap();
        let first = temp.path().join("first");
        let second = temp.path().join("second");
        let mut roots = memory::memdir::paths::memdir_roots_at(temp.path(), temp.path(), false);
        roots.user_memdir = first.clone();
        let prefetch = Arc::new(memory::prefetch::MemoryPrefetch::new(
            Arc::new(memory::selector::MemorySelector::new(Arc::new(NoQueries))),
            Arc::new(NoBackgroundRuntime),
            roots,
        ));
        prefetch.set_enabled(false);
        let preferences = Arc::new(std::sync::Mutex::new(MemoryPreferences {
            directory: first.clone(),
            enabled: Some(false),
            auto_dream_enabled: None,
        }));
        let state = preferences.clone();
        let provider: Arc<MemoryPreferencesProvider> = Arc::new(move |_| {
            let value = state.lock().unwrap().clone();
            Box::pin(async move { Ok(value) })
        });
        let transcript = temp.path().join("memory-snapshots.jsonl");
        let fs: Arc<dyn FileSystem> = Arc::new(PosixFileSystem::new(temp.path().to_owned()));
        let slot = Arc::new(sidequery::CacheSafeParamsSlot::new());
        let mut orch = orchestrator(prefetch.clone())
            .with_cache_safe_slot(slot)
            .with_memory_preferences_provider(provider)
            .with_jsonl_writer(Arc::new(JsonlWriter::new(transcript.clone(), fs.clone())));
        orch.config.exclude_dynamic_system_prompt_sections = exclude;
        orch.config.context_rendering =
            lingxi_core::host::instructions::InstructionRendering::Inline;
        orch.session.lock().await.model = "gpt-4o".into();
        let initial = orch
            .provider_system_prompt_for_main_request()
            .await
            .unwrap();
        orch.record_prompt_snapshot_if_needed(Some(&initial), &[])
            .await;
        let mut previous_inline = orch.additional_context_message().await.unwrap();
        orch.save_cache_safe_params_for_request(
            Some(&initial),
            "gpt-4o",
            &[],
            &[],
            previous_inline.as_ref(),
        )
        .await
        .unwrap();
        let mut previous = initial;
        let mut snapshot_a = None;
        let tools = vec![PromptToolDescription {
            sandbox_domains: None,
            name: "Read".into(),
            description: Utf16JsonProjection::parse(r#""frozen \ud800 description""#).unwrap(),
        }];
        orch.prompt_runtime
            .prompt_snapshot
            .lock()
            .await
            .as_mut()
            .unwrap()
            .tools = tools.clone();
        // Existing resumed snapshots may change memory state, while the
        // established missing-snapshot resume behavior remains untouched.
        orch.prompt_runtime
            .prompt_snapshot_resume
            .store(true, std::sync::atomic::Ordering::Release);
        for (directory, enabled) in [
            (first.clone(), true),
            (second.clone(), true),
            (second.clone(), false),
        ] {
            *preferences.lock().unwrap() = MemoryPreferences {
                directory: directory.clone(),
                enabled: Some(enabled),
                auto_dream_enabled: None,
            };
            let next = orch.provider_system_prompt().await.unwrap();
            let text = next.display_text();
            assert!(
                orch.prompt_runtime
                    .memory_prompt_dirty
                    .load(std::sync::atomic::Ordering::Acquire),
                "a render/preview cannot release old wire state"
            );
            orch.save_cache_safe_params_for_request(
                Some(&previous),
                "gpt-4o",
                &[],
                &[],
                previous_inline.as_ref(),
            )
            .await
            .unwrap();
            assert!(
                orch.prompt_runtime
                    .memory_prompt_dirty
                    .load(std::sync::atomic::Ordering::Acquire),
                "an older in-flight reply cannot publish the new memory prefix"
            );
            let next = orch
                .provider_system_prompt_for_main_request()
                .await
                .unwrap();
            let next_inline = orch.additional_context_message().await.unwrap();
            // A prepared request may be dropped before dispatch. A later
            // compaction save still carries the previous physical prefix.
            orch.save_cache_safe_params(Some(&previous), "gpt-4o", &[])
                .await
                .unwrap();
            assert!(
                orch.prompt_runtime
                    .memory_prompt_dirty
                    .load(std::sync::atomic::Ordering::Acquire),
                "compaction cannot acknowledge a prepared main prompt"
            );
            orch.save_cache_safe_params_for_request(
                Some(&next),
                "gpt-4o",
                &[],
                &[],
                next_inline.as_ref(),
            )
            .await
            .unwrap();
            assert!(!orch
                .prompt_runtime
                .memory_prompt_dirty
                .load(std::sync::atomic::Ordering::Acquire));
            if enabled {
                let policy = orch.current_prompt_policy().await.unwrap();
                let lingxi_core::host::prompt_policy::MemoryPromptBinding::Template(template) =
                    policy.memory
                else {
                    panic!("gpt-4o uses the generic memory protocol")
                };
                assert!(
                    text.contains(&template.replace("{memory_path}", &directory.to_string_lossy()))
                );
            } else {
                assert!(!text.contains("# Memory\nThe host provides persistent memory files"));
            }
            if directory == second {
                assert!(!text.contains(&first.to_string_lossy().to_string()));
            }
            let snapshot = orch
                .prompt_runtime
                .prompt_snapshot
                .lock()
                .await
                .clone()
                .unwrap();
            if directory == first && enabled {
                snapshot_a = Some(snapshot.clone());
            }
            assert_eq!(snapshot.tools, tools);
            assert!(orch
                .prompt_runtime
                .pending_memory_prompt_snapshot
                .lock()
                .await
                .is_none());
            let repeated = orch.provider_system_prompt().await.unwrap();
            assert_eq!(repeated.display_text(), text);
            previous = next;
            previous_inline = next_inline;
        }
        let rows = session::jsonl::reader::JsonlReader::new(transcript, fs)
            .read_all()
            .await
            .unwrap();
        let cold = crate::resume::prompt_snapshot_from_messages(&rows).unwrap();
        assert_eq!(cold.tools, tools);
        assert!(!cold
            .system_prompt
            .join("\n")
            .contains("# Memory\nThe host provides persistent memory files"));
        *orch.prompt_runtime.prompt_snapshot.lock().await = None;
        preferences.lock().unwrap().enabled = Some(true);
        let next = orch.provider_system_prompt().await.unwrap();
        orch.record_prompt_snapshot_if_needed(Some(&next), &[])
            .await;
        assert!(orch.prompt_runtime.prompt_snapshot.lock().await.is_none());
        assert!(orch
            .prompt_runtime
            .memory_prompt_dirty
            .load(std::sync::atomic::Ordering::Acquire));
        let next = orch
            .provider_system_prompt_for_main_request()
            .await
            .unwrap();
        let inline = orch.additional_context_message().await.unwrap();
        orch.save_cache_safe_params_for_request(Some(&next), "gpt-4o", &[], &[], inline.as_ref())
            .await
            .unwrap();
        assert!(!orch
            .prompt_runtime
            .memory_prompt_dirty
            .load(std::sync::atomic::Ordering::Acquire));

        // Offline settings changes are already reflected in composition;
        // only the restored snapshot still points at the old store.
        let snapshot_a = snapshot_a.unwrap();
        for enabled in [true, false] {
            let mut roots = memory::memdir::paths::memdir_roots_at(temp.path(), temp.path(), false);
            roots.user_memdir = second.clone();
            let prefetch = Arc::new(memory::prefetch::MemoryPrefetch::new(
                Arc::new(memory::selector::MemorySelector::new(Arc::new(NoQueries))),
                Arc::new(NoBackgroundRuntime),
                roots,
            ));
            prefetch.set_enabled(enabled);
            let directory = second.clone();
            let provider: Arc<MemoryPreferencesProvider> = Arc::new(move |_| {
                let directory = directory.clone();
                Box::pin(async move {
                    Ok(MemoryPreferences {
                        directory,
                        enabled: Some(enabled),
                        auto_dream_enabled: None,
                    })
                })
            });
            let mut cold = orchestrator(prefetch).with_memory_preferences_provider(provider);
            cold.config.exclude_dynamic_system_prompt_sections = exclude;
            cold.session.lock().await.model = "gpt-4o".into();
            *cold.prompt_runtime.prompt_snapshot.lock().await = Some(snapshot_a.clone());
            cold.prompt_runtime
                .prompt_snapshot_resume
                .store(true, std::sync::atomic::Ordering::Release);
            let rebuilt = cold.provider_system_prompt().await.unwrap().display_text();
            assert!(!rebuilt.contains(&first.to_string_lossy().to_string()));
            assert_eq!(
                rebuilt.contains("# Memory\nThe host provides persistent memory files"),
                enabled
            );
            assert_eq!(rebuilt.contains(second.to_string_lossy().as_ref()), enabled);
            let context = cold
                .additional_context_message()
                .await
                .unwrap()
                .unwrap()
                .text_content();
            assert!(!context.contains(&first.to_string_lossy().to_string()));
            assert!(!context.contains(second.to_string_lossy().as_ref()));
            assert_eq!(
                cold.prompt_runtime
                    .prompt_snapshot
                    .lock()
                    .await
                    .as_ref()
                    .unwrap()
                    .tools,
                tools
            );
        }
    }

    #[tokio::test]
    async fn memory_347_live_fork_counts_only_dialogue_and_inherits_the_date_once() {
        use lingxi_core::host::instruction_announcements::context_attachments;
        use lingxi_core::host::instructions::InstructionRendering;
        use lingxi_core::types::ContentBlock;
        let temp = tempfile::tempdir().unwrap();
        let roots = memory::memdir::paths::memdir_roots_at(temp.path(), temp.path(), false);
        let prefetch = Arc::new(memory::prefetch::MemoryPrefetch::new(
            Arc::new(memory::selector::MemorySelector::new(Arc::new(NoQueries))),
            Arc::new(NoBackgroundRuntime),
            roots,
        ));
        let mut orch = orchestrator(prefetch)
            .with_cache_safe_slot(Arc::new(sidequery::CacheSafeParamsSlot::new()));
        orch.config.context_rendering = InstructionRendering::Announced;
        orch.session.lock().await.model = "claude-sonnet-4-6".into();
        let system = orch
            .provider_system_prompt_for_main_request()
            .await
            .unwrap();
        let prompt = ConversationMessage::user(MessageId::new(), "Review this release note".into());
        let mut rows = vec![prompt.clone()];
        for kind in ["environment", "model", "auto_mode", "date"] {
            let id = MessageId::new();
            let payload = Utf16JsonProjection::plain(serde_json::json!({
                "type":kind, "date":"2026-12-15"
            }));
            orch.transcript
                .model_reminder_attachments
                .lock()
                .unwrap()
                .insert(id, payload);
            rows.push(ConversationMessage::user_meta(id, kind.to_owned()));
        }
        let mut physical = rows.clone();
        physical.rotate_left(1);
        orch.save_cache_safe_params_for_request(
            Some(&system),
            "claude-sonnet-4-6",
            &[],
            &physical,
            None,
        )
        .await
        .unwrap();
        let reply = ConversationMessage::Assistant {
            id: MessageId::new(),
            content: vec![ContentBlock::Text {
                text: "Approved".into(),
                citations: None,
            }],
            stop_reason: None,
            per_turn_effort: None,
            resumable: None,
        };
        rows.push(reply.clone());
        orch.session.lock().await.history = rows.clone();
        let (fork, history, wire, _) = orch.background_memory_snapshot().await.unwrap();
        assert_eq!(history, [prompt, reply]);
        assert_eq!(wire.typed_attachment_ids.len(), 4);
        physical.push(rows.last().unwrap().clone());
        assert_eq!(fork.fork_context_messages.unwrap(), physical);
        // Replacing text while retaining its id must not replay the old row.
        rows[0] = ConversationMessage::user(rows[0].id(), "Rewritten".into());
        orch.session.lock().await.history = rows.clone();
        let (rewritten, _, _, _) = orch.background_memory_snapshot().await.unwrap();
        assert_eq!(rewritten.fork_context_messages.unwrap(), rows);
        let context = fork.instruction_context.unwrap();
        assert_eq!(context.announcement_history.len(), 4);
        let announces_date = |date| {
            context_attachments(&context, date, "session_start")
                .iter()
                .any(|a| a.string_at("/type") == Some("date"))
        };
        assert!(!announces_date("2026-12-15"));
        assert!(announces_date("2026-12-16"));
    }

    #[tokio::test]
    async fn excluded_memory_directory_reaches_inline_announced_and_fork_context() {
        use lingxi_core::host::instructions::InstructionRendering;
        let temp = tempfile::tempdir().unwrap();
        for rendering in [
            InstructionRendering::Inline,
            InstructionRendering::Announced,
        ] {
            let mut systems = Vec::new();
            for name in ["first", "second"] {
                let directory = temp.path().join(name);
                let mut roots =
                    memory::memdir::paths::memdir_roots_at(temp.path(), temp.path(), false);
                roots.user_memdir = directory.clone();
                let prefetch = Arc::new(memory::prefetch::MemoryPrefetch::new(
                    Arc::new(memory::selector::MemorySelector::new(Arc::new(NoQueries))),
                    Arc::new(NoBackgroundRuntime),
                    roots,
                ));
                let slot = Arc::new(sidequery::CacheSafeParamsSlot::new());
                let mut orch = orchestrator(prefetch).with_cache_safe_slot(slot);
                orch.config.exclude_dynamic_system_prompt_sections = true;
                orch.config.context_rendering = rendering;
                orch.session.lock().await.model = "claude-sonnet-4-6".into();
                let system = orch
                    .provider_system_prompt_for_main_request()
                    .await
                    .unwrap();
                assert!(system
                    .display_text()
                    .contains(&crate::prompt::memory_section::render_auto_static()));
                assert!(!system
                    .display_text()
                    .contains(directory.to_string_lossy().as_ref()));
                systems.push(system.display_text());
                let expected = crate::prompt::memory_section::render_auto_directory(
                    &memory::memdir::paths::memory_directory_prompt_path(&directory),
                );
                let scalar = orch.additional_context_message().await.unwrap();
                let mut messages = vec![ConversationMessage::user(
                    MessageId::new(),
                    "request".into(),
                )];
                orch.session.lock().await.history = messages.clone();
                orch.project_dynamic_memory_context(&mut messages).await;
                let row = messages
                    .iter()
                    .find(|message| message.text_content().contains(&expected))
                    .unwrap()
                    .clone();
                assert_eq!(
                    messages
                        .iter()
                        .map(|message| message.text_content())
                        .collect::<String>()
                        .matches(directory.to_string_lossy().as_ref())
                        .count(),
                    1
                );
                assert!(orch
                    .instruction_context_snapshot()
                    .await
                    .user_context_utf8("auto memory")
                    .is_none());
                orch.save_cache_safe_params_for_request(
                    Some(&system),
                    "claude-sonnet-4-6",
                    &[],
                    &messages,
                    scalar.as_ref(),
                )
                .await
                .unwrap();
                let (fork, _, _, _) = orch.background_memory_snapshot().await.unwrap();
                let prefix = fork.fork_context_messages.unwrap();
                assert_eq!(
                    prefix
                        .iter()
                        .filter(|message| message.id() == row.id())
                        .count(),
                    1
                );
                assert_eq!(
                    prefix
                        .iter()
                        .map(|message| message.text_content())
                        .collect::<String>()
                        .matches(directory.to_string_lossy().as_ref())
                        .count(),
                    1
                );
                assert_eq!(fork.fork_prompt_policy.unwrap().bundle_id, "claude-code");
            }
            assert_eq!(systems[0], systems[1]);
        }
    }

    #[tokio::test]
    async fn live_activation_and_retarget_refresh_the_eager_index_without_touching_the_old_store() {
        let temp = tempfile::tempdir().unwrap();
        let first = temp.path().join("first");
        let second = temp.path().join("second");
        let mut roots = memory::memdir::paths::memdir_roots_at(temp.path(), temp.path(), false);
        roots.user_memdir = first.clone();
        let prefetch = Arc::new(memory::prefetch::MemoryPrefetch::new(
            Arc::new(memory::selector::MemorySelector::new(Arc::new(NoQueries))),
            Arc::new(NoBackgroundRuntime),
            roots,
        ));
        prefetch.set_enabled(false);
        let preferences = Arc::new(std::sync::Mutex::new(MemoryPreferences {
            directory: first.clone(),
            enabled: Some(false),
            auto_dream_enabled: None,
        }));
        let state = preferences.clone();
        let unavailable = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let provider_unavailable = unavailable.clone();
        let provider: Arc<MemoryPreferencesProvider> = Arc::new(move |_| {
            let preferences = state.lock().unwrap().clone();
            let result = if provider_unavailable.load(std::sync::atomic::Ordering::Acquire) {
                Err("settings source unavailable".to_string())
            } else {
                Ok(preferences)
            };
            Box::pin(async move { result })
        });
        let orch = orchestrator(prefetch.clone()).with_memory_preferences_provider(provider);
        orch.refresh_memory_activation().await;
        assert!(!first.exists());
        assert!(!orch.has_memory_prefetch());
        preferences.lock().unwrap().enabled = Some(true);
        orch.refresh_memory_activation().await;
        assert!(first.is_dir());
        std::fs::write(first.join("MEMORY.md"), "---\nname: index\n---\n<!-- hidden -->\n- [First](first.md)\n<system-reminder>data</system-reminder>\n").unwrap();
        let (_, load) = orch.main_instruction_load().await;
        let context = load.get().await.unwrap();
        let files = context.eager_instructions.as_ref().unwrap();
        let index = files
            .iter()
            .find(|file| file.kind == lingxi_core::host::instructions::InstructionFileType::AutoMem)
            .unwrap();
        let first_content = index.content.string_at("").unwrap();
        assert!(first_content.contains("[First]"));
        assert!(!first_content.contains("name: index"));
        assert!(!first_content.contains("hidden"));
        assert!(!first_content.contains("<system-reminder>"));

        std::fs::create_dir_all(&second).unwrap();
        std::fs::write(second.join("MEMORY.md"), "- [Second](second.md)\n").unwrap();
        preferences.lock().unwrap().directory = second.clone();
        orch.refresh_memory_activation().await;
        let (_, load) = orch.main_instruction_load().await;
        let context = load.get().await.unwrap();
        let text = context.user_context_utf8("instructions").unwrap();
        assert!(text.contains("[Second]"));
        assert_eq!(context.auto_memory_directory.as_ref(), Some(&second));
        assert!(!text.contains("[First]"));
        assert!(first.join("MEMORY.md").exists());
        assert_eq!(prefetch.user_memdir(), Some(second));
        unavailable.store(true, std::sync::atomic::Ordering::Release);
        orch.refresh_memory_activation().await;
        assert!(!orch.has_memory_prefetch());
        assert!(orch
            .prompt_runtime
            .memory_preferences
            .lock()
            .await
            .is_none());
        unavailable.store(false, std::sync::atomic::Ordering::Release);
        orch.refresh_memory_activation().await;
        assert!(orch.has_memory_prefetch());
        preferences.lock().unwrap().enabled = Some(false);
        orch.refresh_memory_activation().await;
        assert!(!orch.has_memory_prefetch());
        let (_, load) = orch.main_instruction_load().await;
        assert!(load.get().await.unwrap().auto_memory_directory.is_none());
        assert!(
            !load
                .get()
                .await
                .unwrap()
                .eager_instructions
                .as_ref()
                .unwrap()
                .iter()
                .any(|file| file.kind
                    == lingxi_core::host::instructions::InstructionFileType::AutoMem)
        );
    }
}

/// Host-owned resolver. Its argument is the live host working directory.
pub type MemoryPreferencesProvider = dyn Fn(
        std::path::PathBuf,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = Result<MemoryPreferences, String>> + Send>,
    > + Send
    + Sync;

pub(crate) struct AutoDreamBinding {
    pub(crate) scheduler: Arc<AutoDreamScheduler>,
    context: AutoDreamRunContext,
}

/// The physical request moves typed reminders ahead of their user message.
/// Preserve that exact order only when this is the same live prefix, allowing
/// only typed rows to move. A rewrite or compaction invalidates the snapshot.
fn extend_worker_prefix(
    prefix: &mut Vec<ConversationMessage>,
    history: &[ConversationMessage],
    typed: &std::collections::HashSet<MessageId>,
) {
    if let Some(head) = history.get(..prefix.len()) {
        let ordinary = |row: &&ConversationMessage| !typed.contains(&row.id());
        if !typed.is_empty()
            && prefix
                .iter()
                .filter(ordinary)
                .eq(head.iter().filter(ordinary))
        {
            let mut attachments = head
                .iter()
                .filter(|row| !ordinary(row))
                .map(|row| (row.id(), row))
                .collect::<std::collections::HashMap<_, _>>();
            if prefix
                .iter()
                .filter(|row| !ordinary(row))
                .all(|row| attachments.remove(&row.id()) == Some(row))
                && attachments.is_empty()
            {
                prefix.extend_from_slice(&history[head.len()..]);
                return;
            }
        }
    }
    extend_session_memory_fork_context(prefix, history);
}

impl ConversationOrchestrator {
    /// Resolve live memory settings using the host's admitted source layers.
    pub fn with_memory_preferences_provider(
        mut self,
        provider: Arc<MemoryPreferencesProvider>,
    ) -> Self {
        self.prompt_runtime.memory_preferences_provider = Some(provider);
        self
    }

    /// Report the active SDK memory directory without touching the filesystem.
    pub fn active_memory_path(&self) -> Option<String> {
        let directory = self
            .prompt_runtime
            .memory_prefetch
            .as_ref()?
            .user_memdir()?;
        Some(memory::memdir::paths::memory_directory_prompt_path(
            &directory,
        ))
    }

    /// Restore only the two native auto-memory notices. Other critical
    /// reminders and arbitrary transcript text are not memory-toggle events.
    pub(crate) fn memory_toggle_projection(
        id: MessageId,
        attachment: &Utf16JsonProjection,
    ) -> Option<ConversationMessage> {
        let enabled = memory_toggle_state(attachment)?;
        Some(memory_notice(id, &memory_toggle_body(enabled).into()))
    }

    /// Compare against durable, visible attachments. Previews, cancellation
    /// before persistence, and request retries cannot consume a pending change.
    pub(super) async fn memory_toggle_announcement(
        &self,
        history: &[Utf16JsonProjection],
    ) -> Option<(ConversationMessage, Utf16JsonProjection)> {
        let enabled = self.prompt_runtime.memory_prefetch.as_ref()?.is_enabled();
        let previous = history
            .iter()
            .rev()
            .find_map(memory_toggle_state)
            .unwrap_or(true);
        if enabled == previous || self.frozen_native_memory_protocol().await != Some(true) {
            return None;
        }
        let body = memory_toggle_body(enabled);
        let attachment = Utf16JsonProjection::object(vec![
            ("type".into(), "critical_system_reminder".into()),
            ("content".into(), body.into()),
            (
                "autoMemory".into(),
                Utf16JsonProjection::plain(enabled.into()),
            ),
        ])
        .expect("static attachment has unique keys");
        Some((memory_notice(MessageId::new(), &body.into()), attachment))
    }

    /// The SDK keeps a native session's initial instructions when toggling
    /// the same store. A session started without the protocol has no advice
    /// to retract. Other bindings and changed roots rebuild the prompt.
    pub(super) async fn frozen_native_memory_protocol(&self) -> Option<bool> {
        use crate::prompt::memory_section::snapshot_matches_directory;
        use lingxi_core::host::prompt_policy::MemoryPromptBinding;
        if !self.prompt_snapshot_eligible()
            || self.config.bare
            || self.is_persistent_app_chat()
            || self.config.exclude_dynamic_system_prompt_sections
            || self
                .lifecycle_runtime
                .main_thread_agent
                .read()
                .await
                .is_some()
        {
            return None;
        }
        let policy = self.current_prompt_policy().await.ok()?;
        if !matches!(policy.memory, MemoryPromptBinding::ClaudeNative) {
            return None;
        }
        let directory = self
            .prompt_runtime
            .memory_prefetch
            .as_ref()?
            .configured_user_memdir()?;
        let slot = self.prompt_runtime.prompt_snapshot.lock().await;
        let snapshot = slot.as_ref().filter(|snapshot| {
            snapshot.prompt_policy.as_ref() == Some(&policy.metadata())
                && !snapshot.system_prompt.is_empty()
        })?;
        if snapshot_matches_directory(snapshot, Some(&directory), false, &policy) {
            Some(true)
        } else {
            snapshot_matches_directory(snapshot, None, false, &policy).then_some(false)
        }
    }

    /// Refresh the admitted memory switch before assembling an outer prompt.
    /// Dormant stores retain their configured root without reading or creating it.
    pub(crate) async fn refresh_memory_activation(&self) {
        let _lifecycle = self.prompt_runtime.background_memory_lifecycle.lock().await;
        let Some(prefetch) = &self.prompt_runtime.memory_prefetch else {
            return;
        };
        let Some(mut directory) = prefetch.configured_user_memdir() else {
            return;
        };
        let mut retargeted = false;
        let was_active = prefetch.is_enabled();
        let mut settings_available = true;
        let setting = if let Some(provider) = &self.prompt_runtime.memory_preferences_provider {
            match provider(self.prompt_probe_cwd(&self.session_cwd.cwd())).await {
                Ok(preferences) => {
                    if preferences.directory != directory {
                        self.retire_memory_prompt_snapshot().await;
                        prefetch.set_enabled(false);
                        *self.prompt_runtime.pending_memory_prefetch.lock().await = None;
                        if let Some(handle) = &self.prompt_runtime.auto_memory {
                            handle.retarget(preferences.directory.clone()).await;
                        }
                        if let Some(binding) = &self.prompt_runtime.auto_dream {
                            binding.scheduler.shutdown().await;
                            let _ = binding.scheduler.drain_updates().await;
                        }
                        directory = preferences.directory.clone();
                        prefetch.retarget_user_memdir(directory.clone());
                        retargeted = true;
                    }
                    let enabled = preferences.enabled;
                    *self.prompt_runtime.memory_preferences.lock().await = Some(preferences);
                    enabled
                }
                Err(error) => {
                    tracing::debug!(%error, "memory preferences unavailable");
                    settings_available = false;
                    *self.prompt_runtime.memory_preferences.lock().await = None;
                    Some(false)
                }
            }
        } else if let Some(reader) = &self.mod_settings_reader {
            match reader
                .read(Utf16JsonProjection::plain(serde_json::json!({})))
                .await
            {
                Ok(settings) => settings
                    .at_pointer("/autoMemoryEnabled")
                    .and_then(|value| value.as_bool()),
                Err(error) => {
                    tracing::debug!(%error, "memory activation settings unavailable");
                    settings_available = false;
                    Some(false)
                }
            }
        } else {
            Some(prefetch.is_enabled())
        };
        let mut enabled = settings_available
            && memory::auto_memory_enabled(&memory::AutoMemoryEnv::from_process_env(), setting);
        if enabled {
            if let Err(error) = tokio::fs::create_dir_all(&directory).await {
                tracing::warn!(%error, "could not prepare memory directory");
                enabled = false;
            }
        }
        if retargeted || enabled != prefetch.is_enabled() {
            if !retargeted {
                if settings_available && self.frozen_native_memory_protocol().await.is_some() {
                    self.invalidate_memory_prefix();
                } else {
                    self.retire_memory_prompt_snapshot().await;
                }
            }
            prefetch.set_enabled(enabled);
            self.discard_pending_step_reminder("relevant_memories");
            if retargeted {
                self.prompt_runtime
                    .surfaced_memory_paths
                    .lock()
                    .await
                    .clear();
            }
            *self.prompt_runtime.pending_memory_prefetch.lock().await = None;
            self.refresh_instruction_context(if retargeted {
                lingxi_core::host::instructions::InstructionRefreshReason::SettingsSync
            } else if enabled {
                lingxi_core::host::instructions::InstructionRefreshReason::AutoMemoryBackOn
            } else {
                lingxi_core::host::instructions::InstructionRefreshReason::AutoMemoryOff
            });
        }
        if retargeted || (was_active && !enabled) {
            self.compaction_runtime.reset_session_memory().await;
        }
        // Composition has current settings before a cold resume mounts its
        // historical snapshot, so there may be no live root transition.
        if self.prompt_snapshot_resume()
            && !self
                .prompt_runtime
                .memory_resume_prompt_checked
                .load(std::sync::atomic::Ordering::Acquire)
        {
            let snapshot = self.prompt_runtime.prompt_snapshot.lock().await.clone();
            let custom_agent = self
                .lifecycle_runtime
                .main_thread_agent
                .read()
                .await
                .as_ref()
                .filter(|agent| agent.system_prompt.is_some())
                .map(|agent| agent.memory);
            let policy = self.current_prompt_policy().await.ok();
            // A same-store native resume also retains its initial protocol.
            // The durable toggle row, not the current setting, records which
            // of those instructions the model was last told to follow.
            if self.config.system_prompt_override.is_none()
                && (!settings_available || self.frozen_native_memory_protocol().await.is_none())
                && snapshot.as_ref().is_some_and(|snapshot| {
                    // Scoped indices are embedded in the role, so a cold
                    // resume must bind the current root and contents once.
                    if let Some(scope) = custom_agent {
                        return scope.is_some();
                    }
                    policy.as_ref().is_none_or(|policy| {
                        !crate::prompt::memory_section::snapshot_matches_directory(
                            snapshot,
                            enabled.then_some(directory.as_path()),
                            self.config.exclude_dynamic_system_prompt_sections,
                            policy,
                        )
                    })
                })
            {
                self.retire_memory_prompt_snapshot().await;
            }
            self.prompt_runtime
                .memory_resume_prompt_checked
                .store(true, std::sync::atomic::Ordering::Release);
        }
        if !enabled {
            if let Some(handle) = &self.prompt_runtime.auto_memory {
                handle.cancel().await;
            }
            if let Some(binding) = &self.prompt_runtime.auto_dream {
                binding.scheduler.shutdown().await;
            }
        }
    }

    /// A preview cannot release admission. Only a matching committed main
    /// prefix makes a changed memory store available to background forks.
    pub(crate) async fn publish_memory_cache_safe_params(
        &self,
        slot: &sidequery::CacheSafeParamsSlot,
        params: sidequery::CacheSafeParams,
        main_request: bool,
    ) {
        let _lifecycle = self.prompt_runtime.background_memory_lifecycle.lock().await;
        // The main turn holds turn_gate through response capture. A later
        // epoch-owning main request cannot overlap the request saved here.
        let current = main_request
            && self
                .prompt_runtime
                .main_memory_prompt_generation
                .load(std::sync::atomic::Ordering::Acquire)
                == self
                    .prompt_runtime
                    .memory_prompt_generation
                    .load(std::sync::atomic::Ordering::Acquire);
        slot.save(params).await;
        if current {
            self.prompt_runtime
                .memory_prompt_dirty
                .store(false, std::sync::atomic::Ordering::Release);
        }
    }

    /// Attach the tool-executing native file-memory extractor.
    pub fn with_auto_memory(mut self, handle: Arc<super::auto_memory::AutoMemoryHandle>) -> Self {
        self.prompt_runtime.auto_memory = Some(handle);
        self
    }

    /// Attach the project-scoped automatic dream scheduler.
    pub fn with_auto_dream(
        mut self,
        scheduler: Arc<AutoDreamScheduler>,
        context: AutoDreamRunContext,
    ) -> Self {
        self.prompt_runtime.auto_dream = Some(AutoDreamBinding { scheduler, context });
        self
    }

    /// Cancel and join background memory work before the host drops a session.
    pub async fn shutdown_background_memory(&self) {
        let _lifecycle = self.prompt_runtime.background_memory_lifecycle.lock().await;
        if let Some(handle) = &self.prompt_runtime.auto_memory {
            handle.cancel().await;
        }
        if let Some(binding) = &self.prompt_runtime.auto_dream {
            binding.scheduler.shutdown().await;
        }
    }

    pub(crate) async fn reset_background_memory(&self) {
        let _lifecycle = self.prompt_runtime.background_memory_lifecycle.lock().await;
        if let Some(handle) = &self.prompt_runtime.auto_memory {
            handle.reset().await;
        }
        if let Some(binding) = &self.prompt_runtime.auto_dream {
            binding.scheduler.shutdown().await;
            let _ = binding.scheduler.drain_updates().await;
        }
    }

    /// Capture the current route, rendered prefix and instructions. The caller
    /// appends its directive once; a cold session never starts an unrelated fork.
    async fn background_memory_snapshot(
        &self,
    ) -> Option<(
        SubagentSpawnRequest,
        Vec<ConversationMessage>,
        Arc<agent::memory_fork::MemoryForkProjection>,
        Option<std::path::PathBuf>,
    )> {
        let mut params = self
            .model_runtime
            .cache_safe_slot
            .as_ref()?
            .get_last()
            .await?;
        let (session_id, model, profile, mut history, tool_invoker) = {
            let session = self.session.lock().await;
            (
                session.session_id,
                session.model.clone(),
                session.model_profile.clone(),
                session.model_context_history(),
                self.prompt_runtime
                    .auto_memory
                    .as_ref()
                    .and_then(|handle| handle.snapshot_tool_invoker()),
            )
        };
        // Live history excludes request-transient context. Preserve the exact
        // route-specific memory row from the committed physical request when
        // extending its history, including its durable message identity.
        let dynamic_memory = params.fork_context_messages.iter().find(|message| {
            matches!(message, ConversationMessage::User { is_meta: true, origin: Some(origin), .. }
                if origin.string_at("/type") == Some("dynamic_memory_context"))
        }).cloned();
        if dynamic_memory.is_some() {
            params.fork_context_messages.retain(|message| {
                !matches!(message, ConversationMessage::User { is_meta: true, origin: Some(origin), .. }
                    if origin.string_at("/type") == Some("dynamic_memory_context"))
            });
        }
        extend_worker_prefix(
            &mut params.fork_context_messages,
            &history,
            &params.typed_attachment_ids,
        );
        let transcript_directory = params
            .transcript_path
            .as_ref()
            .and_then(|path| path.parent())
            .map(std::path::Path::to_path_buf);
        let mut wire = agent::memory_fork::MemoryForkProjection::from_cache_params(&params);
        wire.tool_invoker = tool_invoker;
        let wire = Arc::new(wire);
        let mut prefix = Vec::new();
        if let Some(context) = params.user_context_message {
            prefix.push(context);
        }
        prefix.extend(params.fork_context_messages);
        if let Some(memory) = dynamic_memory {
            self.prepend_transient_leading_context(&mut prefix, memory);
        }
        // A worker inherits the full prompt, including announcements the
        // parent already sent. Carry their baseline too, so the child does
        // not append another date to its extraction or Dream directive.
        let instruction_context = self.instruction_context_snapshot().await;
        // Native counts conversation rows, not the host's user-shaped
        // attachment projections. Only filter the extraction cursor view.
        let attachments = self.typed_attachment_ids_for_snapshot(&history);
        history.retain(|row| !attachments.contains(&row.id()));
        let model = if !params.tool_use_options.main_loop_model.is_empty() {
            params.tool_use_options.main_loop_model.clone()
        } else {
            model
        };
        let profile = if params.tool_use_options.main_loop_model.is_empty() {
            profile
        } else {
            params.tool_use_options.model_profile.clone()
        };
        let request = SubagentSpawnRequest {
            subagent_type: lingxi_core::host::fork_subagent::FORK_SUBAGENT_TYPE.into(),
            stop_hook_scope: SubagentStopScope::AgentScoped,
            origin_session_id: Some(session_id),
            cwd: Some(self.session_cwd.cwd().to_string_lossy().into_owned()),
            parent_model_override: Some(model),
            parent_model_profile_override: profile,
            parent_permission_mode: self.permission_mode(),
            fork_parent_system_prompt: Some((*params.system_prompt).clone()),
            fork_prompt_policy: params
                .tool_use_options
                .prompt_policy
                .as_ref()
                .map(|policy| policy.metadata()),
            fork_custom_system_prompt: self.config.system_prompt_override.clone(),
            fork_append_system_prompt: self.effective_append_system_prompt(),
            fork_role_system_prompt: self
                .lifecycle_runtime
                .main_thread_agent
                .read()
                .await
                .as_ref()
                .and_then(|agent| agent.system_prompt.clone()),
            fork_context_messages: Some(prefix),
            instruction_context: Some(instruction_context),
            effort: params.effort,
            ..Default::default()
        };
        Some((request, history, wire, transcript_directory))
    }

    async fn background_memory_writes_permitted(&self, directory: &std::path::Path) -> bool {
        use lingxi_core::host::permission_gate::{ModToolCheckDecision, PermissionCheckContext};
        // Native YGr inspects configured Write/Edit deny and ask rules without
        // prompting, executing a tool, or advancing the consolidation clock.
        let input = Utf16JsonProjection::plain(serde_json::json!({
            "file_path": directory.join("MEMORY.md").to_string_lossy(), "content": ""
        }));
        for name in ["Write", "Edit"] {
            if let Some(check) = self
                .perms
                .check_mod_query(
                    name,
                    &input,
                    &PermissionCheckContext {
                        mode_override: self.permission_mode(),
                        is_non_interactive_session: true,
                        background_owned: true,
                        ..Default::default()
                    },
                )
                .await
            {
                if check.verdict.rule.is_some()
                    && check.verdict.decision != ModToolCheckDecision::Allow
                {
                    return false;
                }
            }
        }
        true
    }

    async fn memory_worker_flags(&self) -> MemoryWorkerFlags {
        use lingxi_core::host::env::{is_env_truthy, var_with_legacy};
        let switch = |suffix: &str| {
            is_env_truthy(
                var_with_legacy(
                    &format!("{}{suffix}", branding::ENV_PREFIX),
                    &format!("CLAUDE_CODE_{suffix}"),
                )
                .as_deref(),
            )
        };
        if switch("DISABLE_FEATURE_FLAGS")
            || is_env_truthy(std::env::var("DISABLE_GROWTHBOOK").ok().as_deref())
        {
            return MemoryWorkerFlags::default();
        }
        // Only the active host's opt-in cache can supply a missing rollout.
        // Do not seed the process-wide snapshot from one session's home.
        let mut cached = serde_json::Value::Null;
        if switch("GB_DISK_CACHE_WHEN_TELEMETRY_OFF") {
            if let Some(path) = self.session_global_config_path() {
                cached = tokio::task::spawn_blocking(move || MemoryWorkerFlags::read_cache(&path))
                    .await
                    .unwrap_or_default();
            }
        }
        MemoryWorkerFlags::resolve(|key| {
            telemetry::feature_flags::flag_value(key, cached.get(key).cloned().unwrap_or_default())
        })
    }

    /// Called once for a successful outer main turn, including streaming turns.
    pub(crate) async fn maybe_start_background_memory(&self) {
        // A settings change may have landed during a long foreground call.
        self.refresh_memory_activation().await;
        let _lifecycle = self.prompt_runtime.background_memory_lifecycle.lock().await;
        if self.config.bare || self.is_persistent_app_chat() {
            return;
        }
        // A change during the last foreground request invalidates its wire
        // prefix. Wait for the next main request to publish the new protocol
        // before a worker inherits that prefix with the new store.
        if self
            .prompt_runtime
            .memory_prompt_dirty
            .load(std::sync::atomic::Ordering::Acquire)
        {
            return;
        }
        if self
            .prompt_runtime
            .memory_prefetch
            .as_ref()
            .is_some_and(|prefetch| !prefetch.is_enabled())
        {
            return;
        }
        let dream = self.prompt_runtime.auto_dream.as_ref();
        if self.prompt_runtime.auto_memory.is_none() && dream.is_none() {
            return;
        }
        let flags = self.memory_worker_flags().await;
        let extract = self
            .prompt_runtime
            .auto_memory
            .as_ref()
            .filter(|_| flags.extract);
        let dream_flag = flags.dream;
        if extract.is_none()
            && dream.is_none_or(|_| {
                dream_flag
                    .get("enabled")
                    .and_then(serde_json::Value::as_bool)
                    != Some(true)
                    && dream_flag
                        .get("available")
                        .and_then(serde_json::Value::as_bool)
                        != Some(true)
            })
        {
            return;
        }
        // Read only the host's admitted settings view; a read failure must not
        // enable writes that may have just been disabled by a policy change.
        let preferences = self.prompt_runtime.memory_preferences.lock().await.clone();
        let settings = if preferences.is_some() {
            None
        } else if let Some(reader) = &self.mod_settings_reader {
            match reader
                .read(Utf16JsonProjection::plain(serde_json::json!({})))
                .await
            {
                Ok(settings) => Some(settings),
                Err(error) => {
                    tracing::debug!(%error, "background memory settings unavailable");
                    return;
                }
            }
        } else {
            None
        };
        let enabled = preferences
            .as_ref()
            .and_then(|value| value.enabled)
            .or_else(|| {
                settings
                    .as_ref()
                    .and_then(|settings| settings.at_pointer("/autoMemoryEnabled"))
                    .and_then(|v| v.as_bool())
            });
        if !memory::auto_memory_enabled(&memory::AutoMemoryEnv::from_process_env(), enabled) {
            if let Some(handle) = &self.prompt_runtime.auto_memory {
                handle.cancel().await;
            }
            if let Some(binding) = dream {
                binding.scheduler.shutdown().await;
            }
            return;
        }
        let memory_directory = self
            .prompt_runtime
            .memory_prefetch
            .as_ref()
            .and_then(|prefetch| prefetch.user_memdir())
            .or_else(|| extract.map(|handle| handle.memory_dir()))
            .or_else(|| {
                dream.map(|binding| {
                    std::path::PathBuf::from(&binding.context.prompt_context.memory_directory)
                })
            });
        if let Some(directory) = memory_directory {
            if !self.background_memory_writes_permitted(&directory).await {
                return;
            }
        }
        let generation = extract.map(|handle| handle.generation());
        let Some((request, history, wire, transcript_directory)) =
            self.background_memory_snapshot().await
        else {
            return;
        };
        if let Some(handle) = extract {
            handle.set_every_n_turns(flags.cadence);
            handle
                .submit(super::auto_memory::AutoMemorySnapshot {
                    request: request.clone(),
                    history,
                    wire: Some(wire.clone()),
                    generation: generation.expect("captured extractor generation"),
                })
                .await;
        }
        if let Some(binding) = dream {
            let mut context = binding.context.clone();
            context.current_session_id = request
                .origin_session_id
                .expect("captured session")
                .as_uuid()
                .to_string();
            context.fork_request = Some(Box::new(request));
            context.fork_wire = Some(wire);
            let memory_directory = self
                .prompt_runtime
                .memory_prefetch
                .as_ref()
                .and_then(|prefetch| prefetch.user_memdir());
            context.bind_directories(memory_directory.as_deref(), transcript_directory.as_deref());
            context.gates = context.gates.with_flag(&dream_flag);
            // The outer turn has just admitted the live auto-memory switch.
            // The composition-time value may predate a settings change.
            context.gates.auto_memory_enabled = true;
            if let Some(preferences) = &preferences {
                context.gates.setting = preferences.auto_dream_enabled;
            } else if let Some(settings) = &settings {
                context.gates.setting = settings
                    .at_pointer("/autoDreamEnabled")
                    .and_then(|v| v.as_bool());
            }
            context.config = tasks::auto_dream::AutoDreamConfig::from_flag(&dream_flag);
            if let Err(error) = binding.scheduler.enqueue(context).await {
                tracing::debug!(%error, "could not schedule background consolidation");
            }
        }
    }

    pub(crate) async fn native_memory_update_reminders(&self) -> Vec<ConversationMessage> {
        use crate::prompt::memory_update::{MemoryUpdate, MemoryUpdateSource};
        // Finish the only asynchronous source operation before draining the
        // synchronous extractor. Once either drain returns, rendering and the
        // caller's pending publication run in the same poll.
        let dream_updates = if let Some(binding) = &self.prompt_runtime.auto_dream {
            binding.scheduler.drain_updates().await
        } else {
            Vec::new()
        };
        let mut updates = Vec::new();
        if let Some(handle) = &self.prompt_runtime.auto_memory {
            updates.extend(
                handle
                    .drain_updates()
                    .into_iter()
                    .map(|update| (MemoryUpdateSource::Extract, update.summary, update.paths)),
            );
        }
        updates.extend(
            dream_updates
                .into_iter()
                .map(|update| (MemoryUpdateSource::Dream, update.summary, update.paths)),
        );
        let index_path = self
            .prompt_runtime
            .memory_prefetch
            .as_ref()
            .and_then(|p| p.user_memdir())
            .map(|p| p.join("MEMORY.md"));
        let read_state = self
            .prompt_runtime
            .read_state_map
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        updates
            .into_iter()
            .map(|(source, summary, paths)| {
                let in_context_paths = paths
                    .iter()
                    .filter(|path| read_state.contains(path) || index_path.as_ref() == Some(path))
                    .map(|path| path.to_string_lossy().into_owned())
                    .collect();
                background_update_message(&MemoryUpdate {
                    source,
                    summary: summary.into(),
                    in_context_paths,
                    paths: paths
                        .into_iter()
                        .map(|path| path.to_string_lossy().into_owned())
                        .collect(),
                })
            })
            .collect()
    }
}
