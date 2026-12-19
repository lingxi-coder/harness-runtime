use super::*;
use crate::prompt::MemoryFile;
use crate::test_support::{
    mock_message_response, noop_hook_executor, MockApiClient, MockOutputStream, NoOpPermissionGate,
    StaticMemoryProvider,
};
use lingxi_core::types::utf16_json::Utf16JsonProjection as Source;

use lingxi_core::types::ContentBlock;
use serde_json::{json, Value};
use tool_api::registry::ToolRegistry;

fn source(value: &Value) -> Source {
    Source::from_serde_value(value).expect("generated fixture JSON is valid")
}

#[test]
fn rendered_instruction_attachment_keeps_raw_utf16_in_the_user_message() {
    let attachment = Source::parse(
        r#"{"type":"instructions","files":[{"path":"<\ud800>","type":"Managed","content":"A\ud800B"}]}"#,
    )
    .expect("escaped lone surrogate remains valid source JSON");
    let message = crate::conversation::context_announcements_impl::context_attachment_projection(
        lingxi_core::types::MessageId::new(),
        &attachment,
    );
    let lingxi_core::types::ConversationMessage::User { content, .. } = &message else {
        panic!("rendered attachment is a meta user message");
    };
    let ContentBlock::TextJsUtf16 {
        utf16_code_units, ..
    } = &content[0]
    else {
        panic!("raw instruction text must use the UTF-16 sidecar");
    };
    assert!(utf16_code_units
        .windows(3)
        .any(|units| units == [b'A' as u16, 0xd800, b'B' as u16]));
    assert!(utf16_code_units
        .windows(3)
        .any(|units| units == [b'<' as u16, 0xd800, b'>' as u16]));
}

#[tokio::test]
async fn second_turn_releases_snapshot_lock_before_context_routing() {
    let dir = tempfile::tempdir().unwrap();
    let api = Arc::new(MockApiClient::new(
        (0..2)
            .map(|_| {
                mock_message_response(
                    vec![llm_runtime::ContentBlock::Text {
                        text: "answer".into(),
                        cache_control: None,
                        citations: None,
                    }],
                    Some("end_turn"),
                )
            })
            .collect(),
    ));
    let orch = ConversationOrchestrator::new(
        crate::OrchestratorConfig::default(),
        api.clone(),
        Arc::new(ToolRegistry::new()),
        noop_hook_executor(),
        Arc::new(NoOpPermissionGate),
        Arc::new(MockOutputStream::new()),
        Arc::new(StaticMemoryProvider::empty()),
        dir.path().to_owned(),
    );
    orch.run_turn("first").await.unwrap();
    assert!(orch.prompt_runtime.prompt_snapshot.lock().await.is_some());
    tokio::time::timeout(std::time::Duration::from_secs(1), orch.run_turn("second"))
        .await
        .expect("second turn must not retain the routing mutex")
        .unwrap();
    let systems = api.captured_systems().await;
    assert_eq!(systems.len(), 2);
    assert_eq!(
        systems[0], systems[1],
        "the frozen static prompt reaches both actual model calls"
    );
}

#[tokio::test]
async fn cold_valid_session_context_freezes_missing_git_but_invalid_latest_uses_host_probe() {
    let dir = tempfile::tempdir().unwrap();
    assert!(std::process::Command::new("git")
        .args(["init", "-q"])
        .current_dir(dir.path())
        .status()
        .unwrap()
        .success());
    assert!(std::process::Command::new("git")
        .args([
            "-c",
            "user.name=Context Fixture",
            "-c",
            "user.email=context@example.invalid",
            "-c",
            "commit.gpgsign=false",
            "commit",
            "--allow-empty",
            "-q",
            "-m",
            "fixture"
        ])
        .current_dir(dir.path())
        .status()
        .unwrap()
        .success());
    let fixture = oracle();
    for name in [
        "valid-empty-session-context-freezes-missing-git",
        "invalid-latest-context-fetches-host-without-older-fallback",
        "invalid-latest-git-value-fetches-host",
    ] {
        let case = fixture["gitSnapshotCases"]
            .as_array()
            .unwrap()
            .iter()
            .find(|case| case["name"] == name)
            .unwrap();
        let expects_git = case["expected"]["announced"]["gitStatus"].is_string();
        let orch = orchestrator(Vec::new(), dir.path());
        assert!(
            orch.cached_git_status(dir.path()).await.1.is_some(),
            "the host can provide gitStatus"
        );
        let mut payloads = case["prior"]
            .as_array()
            .unwrap()
            .iter()
            .map(|row| source(&row["attachment"]))
            .collect::<Vec<_>>();
        payloads.push(source(&json!({
            "type":"date",
            "date":crate::prompt::env_meta::current_date_string()
        })));

        let rows = payloads
            .into_iter()
            .map(|attachment| {
                let message =
                    crate::conversation::context_announcements_impl::context_attachment_projection(
                        MessageId::new(),
                        &attachment,
                    );
                let mut row = orch.to_jsonl_message(
                    &message,
                    &uuid::Uuid::nil().to_string(),
                    None,
                    None,
                    None,
                    None,
                );
                row.message_type = "attachment".into();
                row.message = Source::parse("null").unwrap();
                row.extra = Source::object(Vec::new()).unwrap();
                row.attachment_projection = Some(attachment);

                row
            })
            .collect::<Vec<_>>();
        *orch.session.lock().await = crate::resume::state_from_messages(uuid::Uuid::nil(), &rows);
        orch.restore_resume_runtime_metadata(&rows).await;
        orch.session
            .lock()
            .await
            .history
            .push(ConversationMessage::user(MessageId::new(), "hello".into()));
        let mut prepared = orch
            .prepare_turn_step(ModelCallPath::Batched, None, true, true, None)
            .await
            .unwrap();
        orch.persist_prepared_turn_attachments(&mut prepared).await;
        let new_rows = orch.context_attachment_history(&prepared.context_announcements.messages);
        if expects_git {
            assert_eq!(
                new_rows.len(),
                1,
                "invalid latest context has no older valid fallback"
            );
            assert_eq!(new_rows[0].string_at("/type"), Some("session_context"));
            assert!(new_rows[0].string_at("/context/gitStatus").is_some());
            assert_ne!(new_rows[0].string_at("/context/gitStatus"), Some("old git"));
        } else {
            assert!(
                new_rows.is_empty(),
                "valid prior empty context freezes absent gitStatus"
            );
            let request =
                llm_runtime::convert::normalize_messages_for_api(prepared.snapshot.to_vec());
            assert!(!request
                .iter()
                .filter_map(body)
                .any(|body| body.contains("# gitStatus\n")));
        }
    }
}

fn oracle() -> Value {
    serde_json::from_str(include_str!(
        "../../../../core/tests/fixtures/instruction_announcements_2_1_286.json"
    ))
    .unwrap()
}

fn orchestrator(files: Vec<MemoryFile>, cwd: &std::path::Path) -> ConversationOrchestrator {
    ConversationOrchestrator::new(
        crate::OrchestratorConfig::default(),
        Arc::new(MockApiClient::new(Vec::new())),
        Arc::new(ToolRegistry::new()),
        noop_hook_executor(),
        Arc::new(NoOpPermissionGate),
        Arc::new(MockOutputStream::new()),
        Arc::new(StaticMemoryProvider::with_files(files)),
        cwd.to_owned(),
    )
}

#[tokio::test]
async fn headless_git_drops_only_typed_history_on_other_provider_routes() {
    let tmp = tempfile::tempdir().unwrap();
    let mut orch = orchestrator(vec![], tmp.path());
    orch.config.print = true;
    let text = "<system-reminder>\nAttribution for git commits\n</system-reminder>";
    let saved = ConversationMessage::user_meta(lingxi_core::types::MessageId::new(), text.into());
    let user = ConversationMessage::user(lingxi_core::types::MessageId::new(), text.into());
    let other = ConversationMessage::user_meta(lingxi_core::types::MessageId::new(), text.into());
    orch.transcript
        .model_reminder_attachments
        .lock()
        .unwrap()
        .insert(
            saved.id(),
            source(&json!({"type":"remote_session_change","commit":"earlier","pr":""})),
        );
    let tools = [lingxi_core::host::SourceToolWireDefinition {
        name: "Bash".into(),
        description: "shell".into(),
        input_schema: source(&json!({"type":"object"})),
        strict: false,
        defer_loading: false,
    }];
    let mut staged = Vec::new();
    let mut snapshot = vec![saved.clone(), other.clone(), user.clone()];
    orch.project_headless_git(
        &mut snapshot,
        &mut staged,
        "claude-sonnet-5-5",
        Some("openai"),
        &tools,
    )
    .await;
    assert_eq!(
        snapshot
            .iter()
            .map(ConversationMessage::id)
            .collect::<Vec<_>>(),
        [other.id(), user.id()]
    );
    assert!(staged.is_empty());
    assert!(orch
        .transcript
        .model_reminder_attachments
        .lock()
        .unwrap()
        .contains_key(&saved.id()));
}

fn fixture_files(case: &Value) -> Vec<MemoryFile> {
    case["current"]
        .as_array()
        .unwrap()
        .iter()
        .map(|file| {
            let tier = match file["type"].as_str().unwrap() {
                "Managed" => memory::lingxi_md::LingxiMdTier::Managed,
                "User" => memory::lingxi_md::LingxiMdTier::User,
                "Project" => memory::lingxi_md::LingxiMdTier::Project,
                "Local" => memory::lingxi_md::LingxiMdTier::Local,
                _ => unreachable!(),
            };
            MemoryFile {
                source_content: None,
                parent: None,
                path: file["path"].as_str().unwrap().into(),
                body: file["content"].as_str().unwrap().into(),
                is_local_override: tier == memory::lingxi_md::LingxiMdTier::Local,
                tier,
                globs: None,
                raw_content: file["content"].as_str().unwrap().into(),
                content_differs_from_disk: false,
            }
        })
        .collect()
}

fn body(message: &ConversationMessage) -> Option<String> {
    match message {
        ConversationMessage::User { content, .. } => Some(
            content
                .iter()
                .filter_map(ContentBlock::visible_text)
                .collect(),
        ),
        _ => None,
    }
}

#[tokio::test]
async fn prepared_main_request_and_raw_jsonl_match_native_initial_announcements() {
    let fixture = oracle();
    let case = &fixture["cases"]
        .as_array()
        .unwrap()
        .iter()
        .find(|case| case["name"] == "initial-four-file-kinds")
        .unwrap();
    for path in [ModelCallPath::Batched, ModelCallPath::Streaming] {
        let dir = tempfile::tempdir().unwrap();
        let orch = orchestrator(fixture_files(case), dir.path());
        let user = ConversationMessage::user(MessageId::new(), "hello".into());
        orch.session.lock().await.history.push(user.clone());
        let mut prepared = orch
            .prepare_turn_step(path, None, true, true, None)
            .await
            .unwrap();
        orch.persist_prepared_turn_attachments(&mut prepared).await;
        let messages = &prepared.context_announcements.messages;
        assert_eq!(messages.len(), 3);
        assert_eq!(prepared.turn_reminders.len(), 1);
        assert_eq!(prepared.snapshot[0], prepared.turn_reminders[0]);
        assert_eq!(&prepared.snapshot[1..4], messages);
        assert_eq!(prepared.snapshot[4], user);
        assert!(prepared.date_change_reminder.is_none());
        let today = crate::prompt::env_meta::current_date_string();
        for (message, expected) in messages.iter().zip(case["expected"].as_array().unwrap()) {
            let row = orch.to_jsonl_message(
                message,
                &uuid::Uuid::nil().to_string(),
                None,
                None,
                None,
                None,
            );
            let mut expected_attachment = expected["attachment"].clone();
            let expected_bodies = expected["rendered"].as_array().unwrap();
            if expected_attachment["type"] == "date" {
                expected_attachment["date"] = json!(today);
            }
            assert_eq!(row.message_type, "attachment");
            assert!(row
                .message
                .at_pointer("")
                .is_some_and(|value| value.is_null()));
            assert_eq!(
                row.attachment_projection
                    .as_ref()
                    .expect("raw attachment carrier"),
                &source(&expected_attachment)
            );

            assert_eq!(row.uuid, message.id().as_uuid().to_string());
            if expected_bodies.is_empty() {
                assert!(
                    matches!(message, ConversationMessage::System { content, subtype, .. }
                    if content.string_at("").is_some_and(str::is_empty)
                        && subtype.as_deref() == Some("model_reminder_attachment"))
                );
                assert_eq!(
                    compaction::grouping::estimate_tokens_for_range(std::slice::from_ref(message)),
                    0
                );
            } else {
                let expected_body = expected_bodies[0]
                    .as_str()
                    .unwrap()
                    .replace("2026-09-30", &today);
                assert_eq!(body(message).as_deref(), Some(expected_body.as_str()));
            }
        }
        // Retry uses original bytes/IDs even after the host's eager snapshot
        // changes; no second producer invocation is needed.
        let mut retry = orch.session.lock().await.model_context_history();
        let mut turn_reminders = prepared.turn_reminders.clone();
        let mut guarded_async_hook_reminders = prepared.guarded_async_hook_reminders.clone();
        orch.reattach_outgoing_context(
            &mut retry,
            prepared.deferred_reminder.as_ref(),
            prepared.date_change_reminder.as_ref(),
            &mut turn_reminders,
            &mut guarded_async_hook_reminders,
            &prepared.context_announcements,
            false,
        )
        .await;
        assert_eq!(retry[0], prepared.turn_reminders[0]);
        assert_eq!(
            &retry[1..4],
            prepared.context_announcements.messages.as_slice(),
            "retry preserves context-before-user ordering"
        );
        assert_eq!(retry[4], user);
        assert_eq!(retry, *prepared.snapshot);
        // The ordinary producer also persisted the stock total-token suffix.
        // Replay the whole durable step, including that attachment.
        let total_tokens = &prepared.turn_reminders[0];
        let total_row = orch.to_jsonl_message(
            total_tokens,
            &uuid::Uuid::nil().to_string(),
            None,
            None,
            None,
            None,
        );
        assert_eq!(
            total_row
                .attachment_projection
                .as_ref()
                .unwrap()
                .string_at("/type"),
            Some("total_tokens_reminder")
        );
        let durable_history = orch.session.lock().await.history.clone();
        let durable_order = orch
            .context_attachment_history(&durable_history)
            .iter()
            .filter_map(|attachment| attachment.string_at("/type").map(str::to_owned))
            .collect::<Vec<_>>();
        let mut expected_durable_order = vec!["total_tokens_reminder".to_owned()];
        expected_durable_order.extend(
            orch.context_attachment_history(messages)
                .iter()
                .filter_map(|attachment| attachment.string_at("/type").map(str::to_owned)),
        );
        assert_eq!(durable_order, expected_durable_order);
        let rows = durable_history
            .iter()
            .map(|message| {
                orch.to_jsonl_message(
                    message,
                    &uuid::Uuid::nil().to_string(),
                    None,
                    None,
                    None,
                    None,
                )
            })
            .collect::<Vec<_>>();
        let cold = orchestrator(fixture_files(case), dir.path());
        let decoded: Vec<session::JsonlMessage> =
            serde_json::from_str(&serde_json::to_string(&rows).unwrap()).unwrap();
        *cold.session.lock().await =
            crate::resume::state_from_messages(uuid::Uuid::nil(), &decoded);
        cold.restore_resume_runtime_metadata(&decoded).await;
        assert_eq!(
            cold.session.lock().await.history,
            orch.session.lock().await.history
        );
        assert!(
            cold.context_announcement_messages().await.is_empty(),
            "cold raw empty anchor must dedupe"
        );
        let captured = cold.instruction_context_snapshot().await;
        assert_eq!(captured.announcement_history.len(), 4);
        assert_eq!(
            captured.announcement_history[0].string_at("/type"),
            Some("total_tokens_reminder")
        );
    }
}

#[tokio::test]
async fn nonempty_session_context_reaches_the_model_request_with_source_units() {
    let _after_user_turn = crate::request_context::staging_tests::TotalTokenTestEnv::enabled();
    let dir = tempfile::tempdir().unwrap();
    let email = "source-🧭@example.test";
    let expected_user_email_context = format!(
        "The user's email address is {email}. Use it only to identify the user, such as for authorship, attribution, or filtering their own work. Never send it to an unrelated service, such as in a request header, URL, or payload, unless the user explicitly asks."
    );
    let mut config = crate::OrchestratorConfig::default();
    config.user_email = Some(email.to_owned());
    let api = Arc::new(MockApiClient::new(vec![mock_message_response(
        vec![llm_runtime::ContentBlock::Text {
            text: "answer".into(),
            cache_control: None,
            citations: None,
        }],
        Some("end_turn"),
    )]));
    let orch = ConversationOrchestrator::new(
        config,
        api.clone(),
        Arc::new(ToolRegistry::new()),
        noop_hook_executor(),
        Arc::new(NoOpPermissionGate),
        Arc::new(MockOutputStream::new()),
        Arc::new(StaticMemoryProvider::empty()),
        dir.path().to_owned(),
    );

    orch.run_turn("hello").await.unwrap();

    let calls = api.captured_msgs().await;
    assert_eq!(calls.len(), 1, "the prompt reaches the model exactly once");
    let request = &calls[0];
    let context_rows = request
        .iter()
        .filter_map(|message| {
            orch.context_attachment_history(std::slice::from_ref(message))
                .into_iter()
                .find(|attachment| attachment.string_at("/type") == Some("session_context"))
                .map(|attachment| (message.id(), attachment))
        })
        .collect::<Vec<_>>();
    assert_eq!(
        context_rows.len(),
        1,
        "one typed session_context sidecar is attached to the outgoing request row"
    );
    let (context_id, context_payload) = &context_rows[0];
    let source_email_units = context_payload
        .string_units("/context/userEmail")
        .expect("the durable context contains the configured email");
    assert_eq!(
        source_email_units,
        expected_user_email_context.encode_utf16().collect::<Vec<_>>(),
        "the durable source attachment retains the exact Native instruction and JavaScript UTF-16 field"
    );

    let matching_rows = request
        .iter()
        .filter_map(|message| match message {
            ConversationMessage::User {
                id,
                content,
                is_meta,
                ..
            } if id == context_id => {
                let text_units = content.iter().find_map(|block| match block {
                    ContentBlock::Text { text, .. } => Some(text.encode_utf16().collect()),
                    ContentBlock::TextJsUtf16 {
                        utf16_code_units, ..
                    } => Some(utf16_code_units.clone()),
                    _ => None,
                });
                Some((*is_meta, text_units))
            }
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(
        matching_rows.len(),
        1,
        "the nonempty durable context reaches the actual model request once"
    );
    let (is_meta, text_units) = &matching_rows[0];
    assert!(*is_meta, "session_context is a meta user row");
    let text_units = text_units
        .as_ref()
        .expect("the rendered context request row contains text");
    assert!(
        text_units
            .windows(source_email_units.len())
            .any(|window| window == source_email_units.as_slice()),
        "the model row retains the context field's exact UTF-16 source units"
    );

    let reminder_ids = request
        .iter()
        .filter_map(|message| {
            orch.context_attachment_history(std::slice::from_ref(message))
                .into_iter()
                .find(|attachment| attachment.string_at("/type") == Some("total_tokens_reminder"))
                .map(|_| message.id())
        })
        .collect::<Vec<_>>();
    assert_eq!(
        reminder_ids.len(),
        1,
        "one NAr reminder precedes context rows"
    );
    let reminder_index = request
        .iter()
        .position(|message| message.id() == reminder_ids[0])
        .unwrap();
    let context_index = request
        .iter()
        .position(|message| message.id() == *context_id)
        .unwrap();
    assert!(
        reminder_index < context_index,
        "Native NAr rows precede Wi session-context announcements in the request"
    );
}

#[tokio::test]
async fn successful_empty_provider_and_compaction_use_actual_durable_baseline() {
    let dir = tempfile::tempdir().unwrap();
    let orch = orchestrator(Vec::new(), dir.path());
    let initial = orch.context_announcement_messages().await;
    assert_eq!(
        initial.len(),
        2,
        "known empty files: session_context then date"
    );
    assert!(orch.context_announcement_messages().await.is_empty());
    // History replacement drops the zero projection along with the old chain;
    // the side table alone must never suppress a new chain's initial rows.
    orch.session.lock().await.history = vec![ConversationMessage::user(
        MessageId::new(),
        "summary".into(),
    )];
    let reannounced = orch.context_announcement_messages().await;
    assert_eq!(reannounced.len(), 2);
    assert!(reannounced
        .iter()
        .zip(initial.iter())
        .all(|(new, old)| new.id() != old.id()));
}

#[tokio::test]
async fn ptl_history_replacement_reannounces_frozen_files_without_resurrecting_old_ids() {
    let fixture = oracle();
    let case = fixture["cases"]
        .as_array()
        .unwrap()
        .iter()
        .find(|case| case["name"] == "initial-four-file-kinds")
        .unwrap();
    let dir = tempfile::tempdir().unwrap();
    let orch = orchestrator(fixture_files(case), dir.path());
    orch.session
        .lock()
        .await
        .history
        .push(ConversationMessage::user(MessageId::new(), "hello".into()));
    let mut prepared = orch
        .prepare_turn_step(ModelCallPath::Batched, None, true, true, None)
        .await
        .unwrap();
    orch.persist_prepared_turn_attachments(&mut prepared).await;
    let old_ids = prepared
        .context_announcements
        .messages
        .iter()
        .map(ConversationMessage::id)
        .collect::<HashSet<_>>();
    let replacement = vec![ConversationMessage::user(
        MessageId::new(),
        "compacted summary".into(),
    )];
    orch.session
        .lock()
        .await
        .replace_model_context_history(replacement.clone());
    let mut retry = replacement;
    let mut turn_reminders = prepared.turn_reminders.clone();
    let mut guarded_async_hook_reminders = prepared.guarded_async_hook_reminders.clone();
    orch.reattach_outgoing_context(
        &mut retry,
        None,
        None,
        &mut turn_reminders,
        &mut guarded_async_hook_reminders,
        &prepared.context_announcements,
        true,
    )
    .await;
    assert!(retry.iter().all(|message| !old_ids.contains(&message.id())));
    let current = orch.instruction_context_snapshot().await;
    let payloads = current
        .announcement_history
        .iter()
        .filter(|attachment| {
            matches!(
                attachment.string_at("/type"),
                Some("instructions" | "session_context" | "date")
            )
        })
        .collect::<Vec<_>>();
    assert_eq!(payloads.len(), 3);
    assert_eq!(
        payloads[0].subprojection("/files").unwrap(),
        source(&case["expected"][0]["attachment"]["files"])
    );
    assert!(orch
        .context_announcements_from_frozen_snapshot()
        .await
        .is_empty());
}

#[tokio::test]
async fn cold_raw_snapshot_routing_matches_native_and_invalid_latest_cannot_revive_older_inline() {
    let fixture = oracle();
    for name in [
        "valid-inline-empty-system-prompt",
        "invalid-latest-does-not-fall-back-to-older-inline",
        "invalid-context-rendering-is-caught-undefined",
    ] {
        let case = fixture["snapshotCases"]
            .as_array()
            .unwrap()
            .iter()
            .find(|case| case["name"] == name)
            .unwrap();
        let dir = tempfile::tempdir().unwrap();
        let orch = orchestrator(Vec::new(), dir.path());
        let rows = case["prior"]
            .as_array()
            .unwrap()
            .iter()
            .map(|prior| {
                let metadata = ConversationMessage::user_meta(MessageId::new(), String::new());
                let mut row = orch.to_jsonl_message(
                    &metadata,
                    &uuid::Uuid::nil().to_string(),
                    None,
                    None,
                    None,
                    None,
                );
                row.message_type = "attachment".into();
                row.message = Source::parse("null").unwrap();
                row.extra = Source::object(Vec::new()).unwrap();
                row.attachment_projection = Some(source(&prior["attachment"]));

                row
            })
            .collect::<Vec<_>>();
        orch.restore_resume_runtime_metadata(&rows).await;
        // Native selects the last valid static prefix independently of context
        // routing. Check that before the host's first-request bundle migration
        // deliberately rebuilds this legacy snapshot without policy metadata.
        if name == "invalid-latest-does-not-fall-back-to-older-inline" {
            assert_eq!(
                orch.prompt_runtime
                    .prompt_snapshot
                    .lock()
                    .await
                    .as_ref()
                    .unwrap()
                    .system_prompt,
                vec![case["prior"][0]["attachment"]["systemPrompt"][0]
                    .as_str()
                    .unwrap()
                    .to_owned()],
                "static prefix restoration keeps its independent last-valid behavior"
            );
        }

        let expected_inline = case["expected"]["selectedRendering"] == "inline";
        assert_eq!(
            !orch.uses_announced_context().await,
            expected_inline,
            "{name}"
        );
        let original = ConversationMessage::user(MessageId::new(), "hello".into());
        orch.session.lock().await.history.push(original.clone());
        let mut prepared = orch
            .prepare_turn_step(ModelCallPath::Batched, None, true, true, None)
            .await
            .unwrap();
        orch.persist_prepared_turn_attachments(&mut prepared).await;
        if expected_inline {
            assert!(prepared.context_announcements.messages.is_empty());
            assert!(body(&prepared.snapshot[0])
                .unwrap()
                .contains("# currentDate\n"));
            assert_eq!(prepared.turn_reminders.len(), 1);
            assert_eq!(prepared.snapshot[1], prepared.turn_reminders[0]);
            assert_eq!(prepared.snapshot[2], original);
            assert_eq!(
                orch.context_attachment_history(&prepared.turn_reminders)[0].string_at("/type"),
                Some("total_tokens_reminder")
            );
            assert_eq!(
                orch.session.lock().await.history,
                vec![original.clone(), prepared.turn_reminders[0].clone()],
                "only the human prompt and durable total-token attachment enter history"
            );
            assert_ne!(prepared.snapshot[0].id(), original.id());
        } else {
            assert_eq!(prepared.turn_reminders.len(), 1);
            assert_eq!(prepared.context_announcements.messages.len(), 2);
            assert_eq!(
                orch.context_attachment_history(&prepared.turn_reminders)[0].string_at("/type"),
                Some("total_tokens_reminder")
            );
            let context_payloads =
                orch.context_attachment_history(&prepared.context_announcements.messages);
            assert_eq!(
                context_payloads
                    .iter()
                    .filter_map(|payload| payload.string_at("/type"))
                    .collect::<Vec<_>>(),
                vec!["session_context", "date"],
                "the empty context baseline is followed by the current date"
            );
            assert_eq!(prepared.snapshot.len(), 4);
            assert_eq!(prepared.snapshot[0], prepared.turn_reminders[0]);
            assert_eq!(
                &prepared.snapshot[1..3],
                prepared.context_announcements.messages.as_slice(),
                "Native full-history projection puts turn reminders and context rows before the user"
            );
            assert_eq!(prepared.snapshot[3], original);
            let durable = orch.session.lock().await.history.clone();
            assert_eq!(durable[0], original);
            assert_eq!(
                orch.context_attachment_history(&durable)
                    .iter()
                    .filter_map(|payload| payload.string_at("/type"))
                    .collect::<Vec<_>>(),
                vec!["total_tokens_reminder", "session_context", "date"],
                "durable rows keep the user first and append typed reminders in source order"
            );
        }
        assert!(
            orch.prompt_runtime
                .prompt_snapshot
                .lock()
                .await
                .as_ref()
                .is_none_or(|snapshot| snapshot.prompt_policy == Some(prepared.prompt_policy.metadata())),
            "request preparation invalidates legacy snapshots; any replacement has current bundle metadata"
        );
    }
}

#[tokio::test]
async fn auto_kept_tail_places_missing_native_announcements_before_summary_and_skips_empty_api_projection(
) {
    let fixture = oracle();
    let case = fixture["cases"]
        .as_array()
        .unwrap()
        .iter()
        .find(|case| case["name"] == "initial-four-file-kinds")
        .unwrap();
    for keep_announcements in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let orch = orchestrator(fixture_files(case), dir.path());
        let announced = orch.context_announcement_messages().await;
        let tail = ConversationMessage::user(MessageId::new(), "kept human prompt".into());
        orch.session.lock().await.history.push(tail.clone());
        let summary =
            ConversationMessage::compact_summary(MessageId::new(), "compacted summary".into());
        let mut kept = if keep_announcements {
            announced.clone()
        } else {
            Vec::new()
        };
        kept.push(tail.clone());
        let result = compaction::IterationCompactionResult {
            messages: vec![summary.clone()],
            messages_to_preserve: kept,
            media_analysis_to_preserve: Vec::new(),
            raw_summary_text: "compacted summary".into(),
            layers_applied: vec![compaction::CompactionLayer::Autocompact],
            total_tokens_freed: 1,
            cache_hit: false,
            consecutive_failures: 0,
            was_compacted: true,
            rapid_refill_breaker_tripped: false,
            consecutive_rapid_refills: 0,
            compaction_usage: None,
            compaction_model: None,
            compaction_profile: None,
        };
        orch.apply_post_compact(
            result,
            compaction::CompactTrigger::Auto,
            1000,
            4,
            1000,
            std::time::Instant::now(),
            None,
        )
        .await
        .unwrap();
        let history = orch.session.lock().await.model_context_history();
        assert!(
            matches!(&history[0], ConversationMessage::System { subtype, .. }
            if subtype.as_deref() == Some("compact_boundary"))
        );
        let summary_index = history
            .iter()
            .position(|message| message.id() == summary.id())
            .unwrap();
        if keep_announcements {
            assert_eq!(
                summary_index, 1,
                "families already in kept tail are not inserted again"
            );
            assert_eq!(&history[2..5], announced.as_slice());
        } else {
            assert_eq!(summary_index, 4, "Cn inserts all three rows before summary");
            let attachments = orch.context_attachment_history(&history[1..4]);
            assert_eq!(
                attachments
                    .iter()
                    .map(|attachment| attachment.string_at("/type").unwrap())
                    .collect::<Vec<_>>(),
                vec!["instructions", "session_context", "date"]
            );
            assert_eq!(attachments[0], source(&case["expected"][0]["attachment"]));

            assert!(history[1..4]
                .iter()
                .zip(announced.iter())
                .all(|(new, old)| new.id() != old.id()));
        }
        assert_eq!(history.last(), Some(&tail));
        let normalized = llm_runtime::convert::normalize_messages_for_api(history);
        assert!(!normalized
            .iter()
            .any(|message| matches!(message, ConversationMessage::System { .. })));
        assert!(normalized
            .iter()
            .any(|message| body(message).is_some_and(|body| body.contains("managed policy"))));
        assert!(orch
            .context_announcements_from_frozen_snapshot()
            .await
            .is_empty());
    }
}
