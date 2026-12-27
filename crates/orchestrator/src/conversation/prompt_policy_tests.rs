use super::*;
use crate::test_support::{
    noop_hook_executor, MockApiClient, MockOutputStream, NoOpPermissionGate, StaticMemoryProvider,
};
use lingxi_core::host::prompt_policy::{
    PromptTarget, PromptTemplateOverride, ReminderPromptBinding,
};
use lingxi_core::host::session_context::ConversationMode;
use lingxi_core::types::utf16_json::Utf16JsonProjection as Source;
use std::sync::atomic::{AtomicUsize, Ordering};

struct RoutingApi {
    inner: MockApiClient,
    resolutions: AtomicUsize,
}

impl RoutingApi {
    fn new() -> Self {
        Self {
            inner: MockApiClient::new(Vec::new()),
            resolutions: AtomicUsize::new(0),
        }
    }
}

#[async_trait]
impl OrchestratorApiClient for RoutingApi {
    fn is_first_party_route(&self, _: &str, profile: Option<&str>) -> bool {
        matches!(profile, Some("system-turns" | "desktop-inline"))
    }

    fn uses_headless_system_prompt(&self, _model: &str, profile: Option<&str>) -> bool {
        profile == Some("native-print")
    }

    fn supports_native_mid_conversation_system(&self, _: &str, profile: Option<&str>) -> bool {
        profile == Some("system-turns")
    }

    fn prompt_target(
        &self,
        model: &str,
        profile: Option<&str>,
        mode: ConversationMode,
    ) -> Result<PromptTarget, LlmError> {
        self.resolutions.fetch_add(1, Ordering::SeqCst);
        let (provider, underlying) = match profile {
            Some("claude-channel") => ("openrouter", Some("claude-sonnet-4-6")),
            Some("kimi-channel") => ("kimi", Some("kimi-k2.5")),
            Some("openai") => ("openai", None),
            _ => ("anthropic", None),
        };
        Ok(PromptTarget::from_route(
            mode, provider, model, underlying, None, profile,
        ))
    }

    async fn messages_create(
        &self,
        request: OrchestratorApiRequest,
    ) -> Result<llm_runtime::HistoryResponse, LlmError> {
        self.inner.messages_create(request).await
    }
}

fn orchestrator(
    api: Arc<dyn OrchestratorApiClient>,
    config: OrchestratorConfig,
) -> ConversationOrchestrator {
    let mut registry = tool_api::registry::ToolRegistry::new();
    let context = tool_api::test_support::ctx_for_file_tools(
        tool_api::test_support::make_dummy_fs(),
        Arc::new(telemetry::AnalyticsBus::new()),
        Vec::new(),
    );
    registry.register_builtin(Arc::new(tool_file::read::FileReadTool::new(context)));
    orchestrator_with_registry(api, config, registry)
}

fn orchestrator_with_registry(
    api: Arc<dyn OrchestratorApiClient>,
    config: OrchestratorConfig,
    registry: tool_api::registry::ToolRegistry,
) -> ConversationOrchestrator {
    ConversationOrchestrator::new(
        config,
        api,
        Arc::new(registry),
        noop_hook_executor(),
        Arc::new(NoOpPermissionGate),
        Arc::new(MockOutputStream::new()),
        Arc::new(StaticMemoryProvider::empty()),
        std::env::temp_dir(),
    )
}

fn task_registry() -> tool_api::registry::ToolRegistry {
    let context = tool_api::test_support::ctx_for_file_tools(
        tool_api::test_support::make_dummy_fs(),
        Arc::new(telemetry::AnalyticsBus::new()),
        Vec::new(),
    );
    let mut registry = tool_api::registry::ToolRegistry::new();
    registry.register_builtin(Arc::new(tool_file::read::FileReadTool::new(
        context.clone(),
    )));
    registry.register_builtin(Arc::new(tool_task::TaskCreateTool::new(context.clone())));
    registry.register_builtin(Arc::new(tool_task::TaskUpdateTool::new(context)));
    registry
}

#[tokio::test]
async fn desktop_announcements_respect_route_model_and_typed_source_boundaries() {
    let orch = orchestrator(
        Arc::new(RoutingApi::new()),
        OrchestratorConfig {
            mod_render_surface: Some(crate::config::ModRenderSurface::Desktop),
            ..Default::default()
        },
    );
    let text = "<system-reminder>\n# Environment\n</system-reminder>";
    let meta = ConversationMessage::user_meta(MessageId::new(), text.into());
    let user = ConversationMessage::user(MessageId::new(), text.into());
    let payload = Source::parse(r#"{"type":"environment"}"#).unwrap();
    let source = [(meta.clone(), payload)];
    for (model, profile, grouped, tagged) in [
        ("claude-sonnet-4-6", "system-turns", false, true),
        ("claude-sonnet-5", "system-turns", true, true),
        ("claude-opus-4-8", "system-turns", true, false),
        ("claude-sonnet-5-6", "system-turns", true, false),
        ("claude-sonnet-5-6", "desktop-inline", false, true),
        ("claude-sonnet-5-6", "claude-channel", false, true),
    ] {
        for mode in [ConversationMode::Code, ConversationMode::Chat] {
            let policy = orch
                .prompt_policy_for_mode_route(model, Some(profile), mode)
                .await
                .unwrap();
            let mut rows = vec![meta.clone(), user.clone()];
            orch.project_request_announcements(
                &mut rows,
                &source,
                model,
                Some(profile),
                &policy,
                &[],
            );
            assert_eq!(rows.len(), 2);
            let (prompt, user_index) = if grouped {
                let ConversationMessage::System {
                    api_system: Some(row),
                    ..
                } = &rows[1]
                else {
                    panic!("missing system row for {model}");
                };
                (
                    crate::streaming_loop::visible_text_projection(&row.content[0])
                        .unwrap()
                        .string_at("")
                        .unwrap()
                        .to_owned(),
                    0,
                )
            } else {
                (rows[0].text_content().to_string(), 1)
            };
            assert_eq!(rows[user_index].id(), user.id());
            assert_eq!(rows[user_index].text_content(), text);
            assert_eq!(prompt.starts_with("<system-reminder>"), tagged);
            assert_eq!(
                prompt.contains("--form-string"),
                profile != "claude-channel"
            );
        }
    }
}

#[tokio::test]
async fn desktop_side_catalog_keeps_the_parent_user_and_system_turn_in_order() {
    let orch = orchestrator(
        Arc::new(RoutingApi::new()),
        OrchestratorConfig {
            mod_render_surface: Some(crate::config::ModRenderSurface::Desktop),
            ..Default::default()
        },
    );
    let user = ConversationMessage::user(MessageId::new(), "parent".into());
    let catalog = ConversationMessage::user_meta(
        MessageId::new(),
        "<system-reminder>\nlist\n</system-reminder>".into(),
    );
    let assistant = ConversationMessage::Assistant {
        per_turn_effort: None,
        id: MessageId::new(),
        content: vec![lingxi_core::types::ContentBlock::Text {
            text: "done".into(),
            citations: None,
        }],
        stop_reason: Some("end_turn".into()),
        resumable: None,
    };
    orch.transcript
        .model_reminder_attachments
        .lock()
        .unwrap()
        .insert(
            catalog.id(),
            Source::parse(r#"{"type":"side_catalog"}"#).unwrap(),
        );
    for (model, grouped) in [("claude-opus-5-6", true), ("claude-sonnet-4-6", false)] {
        let profile = Some("system-turns");
        let policy = orch
            .prompt_policy_for_mode_route(model, profile, ConversationMode::Code)
            .await
            .unwrap();
        let mut rows = vec![user.clone(), catalog.clone(), assistant.clone()];
        orch.project_typed_attachment_order(&mut rows, &[], &[], grouped)
            .await;
        orch.project_request_announcements(&mut rows, &[], model, profile, &policy, &[]);
        assert_eq!(rows.len(), 3);
        assert_eq!(rows[2], assistant);
        if grouped {
            assert_eq!(rows[0], user);
            let ConversationMessage::System {
                api_system: Some(row),
                ..
            } = &rows[1]
            else {
                panic!("expected grouped catalog before assistant")
            };
            assert_eq!(
                crate::streaming_loop::visible_text_projection(&row.content[0])
                    .unwrap()
                    .string_at(""),
                Some("list")
            );
        } else {
            assert_eq!(rows[0], catalog);
            assert_eq!(rows[1], user);
        }
    }
}

#[tokio::test]
async fn default_print_prompt_reaches_live_tools_without_changing_the_selected_catalog() {
    async fn workflow(
        selection: Option<&str>,
        bare: bool,
        profile: &str,
    ) -> lingxi_core::host::SourceToolWireDefinition {
        let mut registry = tool_api::registry::ToolRegistry::new();
        registry.register_builtin(Arc::new(tool_workflow::WorkflowTool::new(None)));
        if let Some(selection) = selection {
            registry.set_restricted_builtin_filter(Some(&[selection.to_owned()]));
        }
        assert!(!registry.native_headless_defaults());
        let orch = orchestrator_with_registry(
            Arc::new(RoutingApi::new()),
            OrchestratorConfig {
                model: if profile == "openai" {
                    "gpt-test"
                } else {
                    "claude-opus-5-6"
                }
                .into(),
                print: true,
                bare,
                ..Default::default()
            },
            registry,
        );
        orch.session.lock().await.model_profile = Some(profile.into());
        crate::request_context::scope_if_missing(&orch, async {
            let (_, _, mut all, _) = orch.build_wire_tools_with_complete().await?;
            assert_eq!(all.len(), 1);
            let tool = all.pop().unwrap();
            assert_eq!(tool.name, "Workflow");
            Ok(tool)
        })
        .await
        .unwrap()
    }

    let explicit = workflow(Some("Workflow"), false, "native-print").await;
    let original = explicit.description.string_at("").unwrap();
    let example = "  // parallel() takes functions, not promises: await parallel(items.map(x => () => agent(...)))\n";
    assert!(!original.contains(example));
    for selection in [None, Some("default")] {
        let actual = workflow(selection, false, "native-print").await;
        assert_eq!(actual.input_schema, explicit.input_schema);
        let text = actual.description.string_at("").unwrap();
        assert_eq!(text.matches(example).count(), 1);
        let (head, appendix) = text.split_once(example).unwrap();
        assert!(head.contains("// One verifier per reviewer"));
        assert!(head.contains("return results.filter(Boolean)"));
        assert!(!head.contains("review.findings.map("));
        assert_eq!(
            appendix,
            original.split_once("No wasted wall-clock.\n").unwrap().1
        );
    }
    for (bare, profile) in [(true, "native-print"), (false, "openai")] {
        let actual = workflow(None, bare, profile).await;
        assert!(!actual.description.string_at("").unwrap().contains(example));
    }
}

#[tokio::test]
async fn native_prompt_reminder_wording_follows_transport_in_embedded_and_side_chat() {
    for (model, profile, system_turns) in [
        ("claude-opus-5-6", "system-turns", true),
        ("claude-opus-5-6", "tagged", false),
        ("claude-opus-4-8", "system-turns", false),
        ("gpt-test", "system-turns", false),
    ] {
        for side_chat in [false, true] {
            let mut registry = tool_api::registry::ToolRegistry::new();
            registry.register_builtin(Arc::new(tool_workflow::WorkflowTool::new(None)));
            let mut orch = orchestrator_with_registry(
                Arc::new(RoutingApi::new()),
                OrchestratorConfig {
                    model: model.into(),
                    print: false,
                    ..Default::default()
                },
                registry,
            );
            orch.side_chat = side_chat;
            orch.session.lock().await.model_profile = Some(profile.into());
            crate::request_context::scope_if_missing(&orch, async {
                let (_, _, all, _) = orch.build_wire_tools_with_complete().await?;
                let workflow = all.iter().find(|t| t.name == "Workflow").unwrap();
                let prompt = workflow.description.string_at("").unwrap();
                assert_eq!(
                    prompt.contains("a message from the system confirming it"),
                    system_turns,
                    "{model} {profile} {side_chat}"
                );
                assert_eq!(
                    prompt.contains("a system-reminder confirming it"),
                    !system_turns
                );
                Ok(())
            })
            .await
            .unwrap();
        }
    }
}

#[tokio::test]
async fn finishing_work_prompt_uses_the_owning_session_gate() {
    fn session(denied: bool) -> ConversationOrchestrator {
        let context = tool_api::test_support::ctx_for_file_tools(
            tool_api::test_support::make_dummy_fs(),
            Arc::new(telemetry::AnalyticsBus::new()),
            Vec::new(),
        );
        let mut registry = tool_api::registry::ToolRegistry::new();
        registry.register_builtin(Arc::new(tool_file::FileReadTool::new(context.clone())));
        registry.register_builtin(Arc::new(tool_file::FileEditTool::new(context)));
        let mut rule = permission::PermissionRule::allow_tool_session("Read");
        if denied {
            rule.behavior = permission::PermissionBehavior::Deny;
        }
        let policy =
            permission::PermissionPolicy::from_rules(permission::PermissionMode::Default, [rule]);
        let gate =
            permission::PolicyPermissionGate::new(Arc::new(policy), Arc::new(NoOpPermissionGate));
        ConversationOrchestrator::new(
            OrchestratorConfig {
                model: "claude-fable-5-2".into(),
                ..Default::default()
            },
            Arc::new(RoutingApi::new()),
            Arc::new(registry),
            noop_hook_executor(),
            Arc::new(gate),
            Arc::new(MockOutputStream::new()),
            Arc::new(StaticMemoryProvider::empty()),
            std::env::temp_dir(),
        )
    }
    let allowed = session(false);
    let denied = session(true);
    let (a, b) = tokio::join!(
        allowed.assemble_system_prompt_preview(),
        denied.assemble_system_prompt_preview()
    );
    let (a, b) = (a.unwrap(), b.unwrap());
    assert!(a.contains("Edit works there without a prior Read"));
    assert!(a.contains("notebooks or files with Read restrictions"));
    assert!(b.contains("# Finishing work"));
    assert!(!b.contains("Edit works there without a prior Read"));
}

struct OnceTaskNotifications {
    calls: AtomicUsize,
}

#[async_trait]
impl crate::prompt::task_notification::TaskNotificationProvider for OnceTaskNotifications {
    async fn take_pending_task_notifications(
        &self,
    ) -> Vec<lingxi_core::host::task_registry::TaskNotification> {
        if self.calls.fetch_add(1, Ordering::SeqCst) != 0 {
            return Vec::new();
        }
        vec![lingxi_core::host::task_registry::TaskNotification {
            task_id: "bprompt-fallback".into(),
            task_type: "local_bash".into(),
            status: "completed".into(),
            description: "ONE SHOT COMPLETION".into(),
            output_path: Some("/tmp/tasks/bprompt-fallback.output".into()),
            exit_code: Some(0),
            ..Default::default()
        }]
    }
}

#[tokio::test]
async fn prompt_policy_is_resolved_once_per_request_and_profile() {
    let api = Arc::new(RoutingApi::new());
    let orch = orchestrator(api.clone(), OrchestratorConfig::default());
    crate::request_context::scope_if_missing(&orch, async {
        let (first, retry) = tokio::join!(
            orch.prompt_policy_for_route("shared-alias", Some("claude-channel")),
            orch.prompt_policy_for_route("shared-alias", Some("claude-channel")),
        );
        let first = first.unwrap();
        assert!(Arc::ptr_eq(&first, &retry.unwrap()));
        assert_eq!(api.resolutions.load(Ordering::SeqCst), 1);
        assert!(first.tools.is_native());
        let other = orch
            .prompt_policy_for_route("shared-alias", Some("kimi-channel"))
            .await?;
        assert_eq!(other.target.provider_id, "kimi");
        assert!(!other.tools.is_native());
        assert_ne!(first.fingerprint(), other.fingerprint());
        assert_eq!(api.resolutions.load(Ordering::SeqCst), 2);
        Ok(())
    })
    .await
    .unwrap();
    crate::request_context::scope_if_missing(&orch, async {
        orch.prompt_policy_for_route("shared-alias", Some("claude-channel"))
            .await?;
        Ok(())
    })
    .await
    .unwrap();
    assert_eq!(
        api.resolutions.load(Ordering::SeqCst),
        3,
        "a new request re-evaluates the route"
    );
}

#[tokio::test]
async fn prompt_policy_concurrent_requests_do_not_share_routes_or_pending_sources() {
    let orch = orchestrator(Arc::new(RoutingApi::new()), OrchestratorConfig::default());
    let request = |profile: &'static str, marker: &'static str| {
        let orch = &orch;
        async move {
            crate::request_context::scope_if_missing(orch, async {
                let policy = orch
                    .prompt_policy_for_route("shared-alias", Some(profile))
                    .await?;
                crate::request_context::set_pending_prompt_source_vector(Some(vec![marker.into()]));
                tokio::task::yield_now().await;
                let vector = crate::request_context::take_pending_prompt_source_vector()
                    .unwrap()
                    .unwrap();
                assert_eq!(vector[0].display_text(), marker);
                Ok(policy)
            })
            .await
            .unwrap()
        }
    };
    let (claude, kimi) = tokio::join!(
        request("claude-channel", "native"),
        request("kimi-channel", "portable")
    );
    assert!(claude.tools.is_native());
    assert!(!kimi.tools.is_native());
}

#[tokio::test]
async fn prompt_policy_invalidates_legacy_and_changed_snapshots_without_changing_history() {
    let orch = orchestrator(Arc::new(RoutingApi::new()), OrchestratorConfig::default());
    let message = ConversationMessage::user(MessageId::new(), "preserve this request".into());
    orch.session.lock().await.history.push(message.clone());
    let native = orch
        .prompt_policy_for_route("alias", Some("claude-channel"))
        .await
        .unwrap();
    let mut snapshot = lingxi_core::host::PromptSnapshot {
        system_prompt: vec!["old source".into()],
        ..Default::default()
    };
    *orch.prompt_runtime.prompt_snapshot.lock().await = Some(snapshot.clone());
    orch.prompt_runtime
        .prompt_snapshot_resume
        .store(true, Ordering::Release);
    orch.reconcile_prompt_snapshot_policy(&native).await;
    assert!(orch.prompt_runtime.prompt_snapshot.lock().await.is_none());
    assert!(!orch.prompt_snapshot_resume());
    snapshot.prompt_policy = Some(native.metadata());
    *orch.prompt_runtime.prompt_snapshot.lock().await = Some(snapshot.clone());
    orch.reconcile_prompt_snapshot_policy(&native).await;
    assert_eq!(
        orch.prompt_runtime.prompt_snapshot.lock().await.as_ref(),
        Some(&snapshot)
    );
    // Same route restored from the preceding host renderer must rebuild.
    let mut old_native = native.as_ref().clone();
    old_native.bundle_version = "2.1.319-lingxi.1";
    snapshot.prompt_policy = Some(old_native.metadata());
    *orch.prompt_runtime.prompt_snapshot.lock().await = Some(snapshot.clone());
    orch.prompt_runtime
        .prompt_snapshot_resume
        .store(true, Ordering::Release);
    orch.reconcile_prompt_snapshot_policy(&native).await;
    assert!(orch.prompt_runtime.prompt_snapshot.lock().await.is_none());
    assert!(!orch.prompt_snapshot_resume());
    let portable = orch
        .prompt_policy_for_route("alias", Some("kimi-channel"))
        .await
        .unwrap();
    orch.reconcile_prompt_snapshot_policy(&portable).await;
    assert!(orch.prompt_runtime.prompt_snapshot.lock().await.is_none());
    assert_eq!(orch.session.lock().await.history, vec![message]);
    let malformed: lingxi_core::host::PromptSnapshot = serde_json::from_value(serde_json::json!({
        "systemPrompt": ["retained for migration"], "promptPolicy": "old-or-invalid"
    }))
    .unwrap();
    assert!(malformed.prompt_policy.is_none());
}

struct SwitchingPreparer(std::sync::Mutex<(String, Option<String>)>);

#[async_trait]
impl ModelCallPreparer for SwitchingPreparer {
    async fn prepare(
        &self,
        _orch: &ConversationOrchestrator,
        _path: ModelCallPath,
        _system: Option<&lingxi_llm_client::providers::anthropic::system_prompt::SystemPromptInput>,
        _cancel: Option<&CancellationToken>,
        mut draft: PreparedModelCall,
    ) -> Result<PreparedModelCall, OrchestratorError> {
        (draft.model, draft.model_profile) = self.0.lock().unwrap().clone();
        Ok(draft)
    }
}

#[tokio::test]
async fn prompt_policy_fallback_removes_unavailable_task_reminders_without_redraining() {
    let preparer = Arc::new(SwitchingPreparer(std::sync::Mutex::new((
        "gpt-test".into(),
        Some("openai".into()),
    ))));
    let notifications = Arc::new(OnceTaskNotifications {
        calls: AtomicUsize::new(0),
    });
    let orch = orchestrator_with_registry(
        Arc::new(RoutingApi::new()),
        OrchestratorConfig {
            model: "gpt-test".into(),
            ..Default::default()
        },
        task_registry(),
    )
    .with_model_call_preparer(preparer.clone())
    .with_task_notifications(notifications.clone());
    {
        let mut session = orch.session.lock().await;
        session.history.push(ConversationMessage::user(
            MessageId::new(),
            "continue the task".into(),
        ));
        session.turns_since_last_todo_write = tool_task::reminder::TURNS_SINCE_WRITE;
        session.turns_since_last_reminder = tool_task::reminder::TURNS_BETWEEN_REMINDERS;
    }
    crate::request_context::scope_if_missing(&orch, async {
        let baseline = orch.provider_system_prompt().await?;
        let step = orch
            .prepare_turn_step(ModelCallPath::Streaming, Some(&baseline), true, true, None)
            .await?;
        assert!(step.wire_tools.iter().any(|tool| tool.name == "TaskCreate"));
        assert!(step.wire_tools.iter().any(|tool| tool.name == "TaskUpdate"));
        let task_reminder = step
            .turn_reminders
            .iter()
            .find(|message| {
                message
                    .text_content()
                    .contains("The task tools haven't been used")
            })
            .expect("the generic model has an eligible task reminder");
        let completion = step
            .snapshot
            .iter()
            .find(|message| message.text_content().contains("bprompt-fallback"))
            .expect("the task completion was drained once")
            .clone();
        let retry = orch
            .reprepare_model_fallback(step.effective_system_prompt.as_ref(), None, &step)
            .await?;
        assert_eq!(retry.turn_reminders, step.turn_reminders);
        *preparer.0.lock().unwrap() = ("claude-opus-5".into(), None);
        let fallback = orch
            .reprepare_model_fallback(retry.effective_system_prompt.as_ref(), None, &retry)
            .await?;
        assert!(fallback.prompt_policy.tools.is_native());
        for tool in ["TaskCreate", "TaskUpdate"] {
            assert!(!fallback.wire_tools.iter().any(|entry| entry.name == tool));
        }
        assert!(!fallback
            .turn_reminders
            .iter()
            .any(|message| message.id() == task_reminder.id()));
        assert!(!fallback.snapshot.iter().any(|message| message
            .text_content()
            .contains("The task tools haven't been used")));
        assert_eq!(
            fallback
                .snapshot
                .iter()
                .filter(|message| message.id() == completion.id())
                .count(),
            1,
        );
        assert!(fallback.snapshot.contains(&completion));
        assert_eq!(notifications.calls.load(Ordering::SeqCst), 1);
        assert_eq!(orch.session.lock().await.turns_since_last_reminder, 0);
        Ok(())
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn prompt_policy_fallback_rerenders_reminder_overrides_from_original_sources() {
    const OLD: &[PromptTemplateOverride] = &[PromptTemplateOverride {
        key: "todo_reminder",
        template: "OLD BUNDLE TASK GUIDANCE",
    }];
    const NEW: &[PromptTemplateOverride] = &[PromptTemplateOverride {
        key: "todo_reminder",
        template: "NEW BUNDLE TASK GUIDANCE",
    }];
    let preparer = Arc::new(SwitchingPreparer(std::sync::Mutex::new((
        "gpt-test".into(),
        Some("openai".into()),
    ))));
    let orch = orchestrator_with_registry(
        Arc::new(RoutingApi::new()),
        OrchestratorConfig {
            model: "gpt-test".into(),
            ..Default::default()
        },
        task_registry(),
    )
    .with_model_call_preparer(preparer.clone());
    {
        let mut session = orch.session.lock().await;
        session.history.push(ConversationMessage::user(
            MessageId::new(),
            "continue".into(),
        ));
        session.turns_since_last_todo_write = tool_task::reminder::TURNS_SINCE_WRITE;
        session.turns_since_last_reminder = tool_task::reminder::TURNS_BETWEEN_REMINDERS;
    }
    crate::request_context::scope_if_missing(&orch, async {
        let mut old_policy = (*orch
            .prompt_policy_for_route("gpt-test", Some("openai"))
            .await?)
            .clone();
        old_policy.reminders = ReminderPromptBinding::Portable {
            base: &[],
            overrides: OLD,
        };
        let route = crate::query_model::ModelRoute {
            model: "gpt-test".into(),
            profile: Some("openai".into()),
        };
        let step = super::prompt_selection::PROMPT_POLICY_OVERRIDE
            .scope((route, Arc::new(old_policy)), async {
                orch.prepare_turn_step(ModelCallPath::Streaming, None, true, true, None)
                    .await
            })
            .await?;
        let original = step
            .turn_reminders
            .iter()
            .find(|message| message.text_content().contains("OLD BUNDLE TASK GUIDANCE"))
            .expect("the first policy renders its own reminder");
        *preparer.0.lock().unwrap() = ("kimi-k2.5".into(), Some("kimi-channel".into()));
        let mut new_policy = (*orch
            .prompt_policy_for_route("kimi-k2.5", Some("kimi-channel"))
            .await?)
            .clone();
        new_policy.reminders = ReminderPromptBinding::Portable {
            base: &[],
            overrides: NEW,
        };
        let route = crate::query_model::ModelRoute {
            model: "kimi-k2.5".into(),
            profile: Some("kimi-channel".into()),
        };
        let fallback = super::prompt_selection::PROMPT_POLICY_OVERRIDE
            .scope((route, Arc::new(new_policy)), async {
                orch.reprepare_model_fallback(step.effective_system_prompt.as_ref(), None, &step)
                    .await
            })
            .await?;
        let replacement = fallback
            .turn_reminders
            .iter()
            .find(|message| message.id() == original.id())
            .expect("the eligible reminder retains its original identity");
        assert!(replacement
            .text_content()
            .contains("NEW BUNDLE TASK GUIDANCE"));
        assert!(!fallback
            .snapshot
            .iter()
            .any(|message| message.text_content().contains("OLD BUNDLE TASK GUIDANCE")));
        assert_eq!(orch.session.lock().await.turns_since_last_reminder, 0);
        Ok(())
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn prompt_policy_model_preparation_and_fallback_rebuild_the_actual_system() {
    let preparer = Arc::new(SwitchingPreparer(std::sync::Mutex::new((
        "claude-sonnet-4-6".into(),
        None,
    ))));
    let orch = orchestrator(
        Arc::new(RoutingApi::new()),
        OrchestratorConfig {
            model: "claude-sonnet-4-6".into(),
            ..Default::default()
        },
    )
    .with_model_call_preparer(preparer.clone());
    crate::request_context::scope_if_missing(&orch, async {
        let announced = orch
            .model_prompt_ingress_attachment_for("claude-sonnet-4-6", None)
            .await
            .unwrap();
        let announced_id = announced.message.id();
        orch.persist_prompt_ingress_reminder(&announced).await;
        let baseline = orch.provider_system_prompt().await?;
        let step = orch
            .prepare_turn_step(ModelCallPath::Streaming, Some(&baseline), true, true, None)
            .await?;
        assert!(step.prompt_policy.tools.is_native());
        assert!(
            step.deferred_context_announcement_rows
                .iter()
                .all(|(_, payload)| payload.string_at("/type") != Some("model")),
            "same-route Claude preparation keeps the captured identity bytes"
        );
        assert_eq!(
            ConversationOrchestrator::system_prompt_source_text(
                step.effective_system_prompt.as_ref().unwrap()
            ),
            ConversationOrchestrator::system_prompt_source_text(&baseline),
            "same-route retries preserve the original source vector",
        );
        *preparer.0.lock().unwrap() = ("gpt-test".into(), Some("openai".into()));
        let mut fallback = orch
            .reprepare_model_fallback(step.effective_system_prompt.as_ref(), None, &step)
            .await?;
        assert_eq!(fallback.prompt_policy.bundle_id, "generic-code-lean-v1");
        assert_eq!(fallback.prompt_policy.target.provider_id, "openai");
        assert_eq!(fallback.model, "gpt-test");
        let actual_model = fallback
            .deferred_context_announcement_rows
            .iter()
            .rev()
            .find(|(_, payload)| payload.string_at("/type") == Some("model"))
            .unwrap();
        assert_eq!(
            actual_model.1.string_at("/identity/modelId"),
            Some("gpt-test")
        );
        assert_eq!(fallback.snapshot.last().unwrap().id(), actual_model.0.id());
        let actual_model_id = actual_model.0.id();
        assert!(
            fallback
                .snapshot
                .iter()
                .any(|message| message.id() == announced_id),
            "the earlier typed identity remains in history"
        );
        orch.persist_prepared_turn_attachments(&mut fallback).await;
        assert_eq!(
            orch.transcript
                .model_reminder_attachments
                .lock()
                .unwrap()
                .get(&actual_model_id)
                .unwrap()
                .string_at("/identity/modelId"),
            Some("gpt-test")
        );
        assert_eq!(step.wire_tools[0].name, "Read");
        assert_eq!(fallback.wire_tools[0].name, "Read");
        assert_ne!(
            step.wire_tools[0].description,
            fallback.wire_tools[0].description
        );
        assert!(!fallback.wire_tools[0]
            .description
            .string_at("")
            .unwrap()
            .contains("Claude"));
        let text = fallback.effective_system_prompt.unwrap().display_text();
        assert!(text.contains("# Tools and actions"));
        assert!(!text.contains("Claude"));
        assert_ne!(
            step.prompt_policy.fingerprint(),
            fallback.prompt_policy.fingerprint()
        );
        Ok(())
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn prompt_policy_model_preparer_projects_actual_identity_before_the_first_request() {
    let orch = orchestrator(
        Arc::new(RoutingApi::new()),
        OrchestratorConfig {
            model: "claude-sonnet-4-6".into(),
            ..Default::default()
        },
    )
    .with_model_call_preparer(Arc::new(SwitchingPreparer(std::sync::Mutex::new((
        "gpt-test".into(),
        Some("openai".into()),
    )))));
    crate::request_context::scope_if_missing(&orch, async {
        let announced = orch
            .model_prompt_ingress_attachment_for("claude-sonnet-4-6", None)
            .await
            .unwrap();
        orch.persist_prompt_ingress_reminder(&announced).await;
        let baseline = orch.provider_system_prompt().await?;
        let step = orch
            .prepare_turn_step(ModelCallPath::Streaming, Some(&baseline), true, true, None)
            .await?;
        assert_eq!(step.model, "gpt-test");
        let actual = step
            .deferred_context_announcement_rows
            .iter()
            .rev()
            .find(|(_, payload)| payload.string_at("/type") == Some("model"))
            .unwrap();
        assert_eq!(actual.1.string_at("/identity/modelId"), Some("gpt-test"));
        assert_eq!(step.snapshot.last().unwrap().id(), actual.0.id());
        assert!(step
            .snapshot
            .iter()
            .any(|message| message.id() == announced.message.id()));
        assert!(step
            .snapshot
            .last()
            .unwrap()
            .text_content()
            .contains("gpt-test"));
        Ok(())
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn prompt_policy_preserves_custom_system_utf16_and_append_instructions() {
    let orch = orchestrator(
        Arc::new(RoutingApi::new()),
        OrchestratorConfig {
            system_prompt_override: Some(Source::parse(r#""custom\ud800""#).unwrap()),
            append_system_prompt: Some("user and project additions".into()),
            ..Default::default()
        },
    );
    let source = ConversationOrchestrator::system_prompt_source_text(
        &orch.provider_system_prompt().await.unwrap(),
    );
    let mut expected: Vec<u16> = "custom".encode_utf16().collect();
    expected.push(0xd800);
    expected.extend("\n\nuser and project additions".encode_utf16());
    assert_eq!(source.string_units(""), Some(expected));
}

#[tokio::test]
async fn prompt_policy_reminder_override_reaches_the_real_attachment_pipeline() {
    const OVERRIDES: &[PromptTemplateOverride] = &[
        PromptTemplateOverride {
            key: "plan_mode",
            template: "Portable plan constraints",
        },
        PromptTemplateOverride {
            key: "unused",
            template: "",
        },
    ];
    let orch = orchestrator(Arc::new(RoutingApi::new()), OrchestratorConfig::default());
    let (model, profile) = orch.current_prompt_route().await;
    let mut policy = (*orch.current_prompt_policy().await.unwrap()).clone();
    policy.reminders = ReminderPromptBinding::Portable {
        base: &[],
        overrides: OVERRIDES,
    };
    let route = crate::query_model::ModelRoute { model, profile };
    super::prompt_selection::PROMPT_POLICY_OVERRIDE
        .scope((route, Arc::new(policy)), async {
            let original = ConversationMessage::user_meta(
                MessageId::new(),
                "<system-reminder>\nnative body\n</system-reminder>".into(),
            );
            let replacement = orch
                .mod_prompt_attachment("plan_mode", original.clone(), serde_json::json!({}))
                .await
                .unwrap();
            assert_eq!(replacement.id(), original.id());
            assert_eq!(
                replacement.text_content(),
                "<system-reminder>\nPortable plan constraints\n</system-reminder>"
            );
            assert_eq!(
                orch.mod_prompt_attachment("unrelated", original.clone(), serde_json::json!({}))
                    .await,
                Some(original.clone())
            );
            assert!(orch
                .mod_prompt_attachment("unused", original, serde_json::json!({}))
                .await
                .is_none());
        })
        .await;
}
