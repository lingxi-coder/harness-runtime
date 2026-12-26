use crate::conversation::ConversationOrchestrator;
use crate::test_support::{
    noop_hook_executor, MockApiClient, MockOutputStream, NoOpPermissionGate, StaticMemoryProvider,
};
use crate::turn_loop::dispatch_tool_uses_tracked;
use crate::OrchestratorConfig;
use async_trait::async_trait;
use hooks::events::HookEventType;
use lingxi_core::host::permission_gate::{
    PermissionDecision, PermissionGate, PermissionResolution,
};
use lingxi_core::host::tool_invoker::{SubagentInvocationContext, ToolInvoker};
use lingxi_core::types::{ContentBlock, ConversationMessage, HookId, MessageId, ToolUseId};
use serde_json::json;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use tool_api::context::ToolUseContext;
use tool_api::progress::ToolProgressSender;
use tool_api::registry::ToolRegistry;
use tool_api::tool_invoker_impl::RegistryToolInvoker;
use tool_api::tool_trait::{
    CoercedInput, DescriptionOptions, PromptOptions, Tool, ToolCallResult, ToolError,
    ToolStaticContext, ValidationError,
};

/// A gate that RESOLVES to a plain allow (the `rule_source` under test) but
/// whose prompt transport always denies — so "the ask reached the prompt" is
/// observable as a deny in the tool_result.
struct PromptSpyGate {
    rule_source: Option<String>,
}

#[tokio::test]
async fn monitor_websocket_classifier_allow_does_not_ask_again() {
    use permission::classifier::{AutoModeClassifierVerdict, LoopPermissionClassifier};
    use std::sync::atomic::{AtomicUsize, Ordering};
    struct Model(AtomicUsize);
    #[async_trait]
    impl LoopPermissionClassifier for Model {
        async fn classify(
            &self,
            _: &str,
            _: &lingxi_core::types::utf16_json::Utf16JsonProjection,
            _: &[permission::host_context::HostContextRecord],
            _: &[lingxi_core::types::utf16_json::Utf16JsonProjection],
        ) -> AutoModeClassifierVerdict {
            self.0.fetch_add(1, Ordering::SeqCst);
            AutoModeClassifierVerdict::Allow {
                score: 1.0,
                reason: "Allowed by fast classifier".into(),
            }
        }
    }
    struct NoPrompt;
    #[async_trait]
    impl PermissionGate for NoPrompt {
        async fn check(
            &self,
            _: &str,
            _: &lingxi_core::types::utf16_json::Utf16JsonProjection,
        ) -> PermissionDecision {
            panic!("approved websocket must not ask twice")
        }
    }
    struct Monitor(Arc<AtomicUsize>);
    #[async_trait]
    impl Tool for Monitor {
        fn name(&self) -> &str {
            "Monitor"
        }
        fn input_schema(&self) -> &lingxi_core::types::utf16_json::Utf16JsonProjection {
            static SCHEMA: once_cell::sync::Lazy<
                lingxi_core::types::utf16_json::Utf16JsonProjection,
            > = once_cell::sync::Lazy::new(|| {
                tool_api::tool_trait::generated_builtin_result(&json!({"type":"object"}))
            });
            &SCHEMA
        }
        fn input_repair_metadata(&self) -> tool_api::tool_trait::ToolInputRepairMetadata {
            tool_api::tool_trait::ToolInputRepairMetadata::Known {
                schema: tool_api::tool_trait::ToolInputRepairSchema::Advertised,
                schema_provenance:
                    tool_api::tool_trait::ToolInputSchemaProvenance::GeneratedBuiltin,
                exempt_top_level_keys: None,
            }
        }

        fn is_enabled(&self, _: &ToolStaticContext) -> bool {
            true
        }
        fn max_result_size_chars(&self) -> usize {
            1024
        }
        fn is_concurrency_safe(
            &self,
            _: &lingxi_core::types::utf16_json::Utf16JsonProjection,
        ) -> bool {
            true
        }
        fn is_read_only(&self, _: &lingxi_core::types::utf16_json::Utf16JsonProjection) -> bool {
            false
        }
        async fn validate_input(
            &self,
            _: &lingxi_core::types::utf16_json::Utf16JsonProjection,
            _: &ToolUseContext,
        ) -> Result<(), ValidationError> {
            Ok(())
        }
        async fn check_permissions(
            &self,
            _: &lingxi_core::types::utf16_json::Utf16JsonProjection,
            _: &ToolUseContext,
        ) -> permission::PermissionResult {
            permission::PermissionResult::Ask {
                reason: permission::PermissionDecisionReason::Other {
                    reason: "Monitor will open a WebSocket".into(),
                },
                prompt: permission::result::PermissionPrompt {
                    title: "Monitor".into(),
                    message: "Monitor will open a WebSocket".into(),
                    options: vec![],
                },
                pending_classifier_check: None,
                metadata: permission::result::PermissionMetadata::default(),
            }
        }
        async fn description(
            &self,
            _: &lingxi_core::types::utf16_json::Utf16JsonProjection,
            _: &DescriptionOptions,
        ) -> String {
            String::new()
        }
        async fn prompt(
            &self,
            _: &PromptOptions,
        ) -> lingxi_core::types::utf16_json::Utf16JsonProjection {
            String::new().into()
        }
        async fn call(
            &self,
            _: lingxi_core::types::utf16_json::Utf16JsonProjection,
            _: ToolUseContext,
            _: ToolProgressSender,
        ) -> Result<ToolCallResult, ToolError> {
            self.0.fetch_add(1, Ordering::SeqCst);
            Ok(ToolCallResult::from_data(
                tool_api::tool_trait::generated_builtin_result(&json!({"content":"ran"})),
            ))
        }
    }
    let classifier = Arc::new(Model(AtomicUsize::new(0)));
    let gate = permission::PolicyPermissionGate::new(
        Arc::new(permission::PermissionPolicy::new(
            permission::PermissionMode::Auto,
        )),
        Arc::new(NoPrompt),
    );
    assert!(gate
        .loop_classifier_handle()
        .set(classifier.clone())
        .is_ok());
    let called = Arc::new(AtomicUsize::new(0));
    let mut registry = ToolRegistry::new();
    registry.register_builtin(Arc::new(Monitor(called.clone())) as Arc<dyn Tool>);
    let orch = ConversationOrchestrator::new(
        OrchestratorConfig::default(),
        Arc::new(MockApiClient::new(vec![])),
        Arc::new(registry),
        noop_hook_executor(),
        Arc::new(gate),
        Arc::new(MockOutputStream::new()),
        Arc::new(StaticMemoryProvider::empty()),
        PathBuf::from("/tmp"),
    );
    for planning in [false, true, false] {
        orch.set_session_plan_mode(planning).await.unwrap();
        let uses = vec![(
            ToolUseId::new(),
            "Monitor".into(),
            tool_api::tool_trait::generated_builtin_result(
                &json!({"ws":{"url":"wss://events.example.com"}}),
            ),
            None,
        )];
        dispatch_tool_uses_tracked(&orch, &uses, None)
            .await
            .unwrap();
        assert_eq!(orch.permission_mode().as_deref(), Some("auto"));
        assert_eq!(classifier.0.swap(0, Ordering::SeqCst), 1);
        assert_eq!(called.swap(0, Ordering::SeqCst), 1);
    }
}

#[async_trait]
impl PermissionGate for PromptSpyGate {
    async fn check(
        &self,
        _t: &str,
        _i: &lingxi_core::types::utf16_json::Utf16JsonProjection,
    ) -> PermissionDecision {
        // Stands in for the interactive prompt. Reaching this proves the
        // tool's ask was routed to the transport instead of being
        // re-authorized (and re-allowed) from the rule layer.
        PermissionDecision::Deny {
            reason: "prompted-and-declined".into(),
        }
    }
    async fn resolve_detailed(
        &self,
        _t: &str,
        _i: &lingxi_core::types::utf16_json::Utf16JsonProjection,
    ) -> PermissionResolution {
        PermissionResolution::Allow {
            rule_source: self.rule_source.clone(),
            classifier_approved: false,
        }
    }
}

struct FixedPermissionRequestHook {
    response: hooks::HookResponse,
}

#[async_trait]
impl hooks::BuiltinHookHandler for FixedPermissionRequestHook {
    async fn handle(
        &self,
        _event: &hooks::HookEvent,
        _ctx: &hooks::HookContext,
    ) -> hooks::HookResult {
        hooks::HookResult {
            outcome: hooks::HookOutcome::Success,
            stdout: hooks::ExactHookText::from_text(""),
            stderr: hooks::ExactHookText::from_text(""),
            exit_code: Some(0),
            response: Some(self.response.clone()),
        }
    }

    fn id(&self) -> &str {
        "fixed-permission-request"
    }
}

struct UnusedHookHttp;

#[async_trait]
impl lingxi_core::host::HttpTransport for UnusedHookHttp {
    async fn request(
        &self,
        _req: lingxi_core::types::HttpRequest,
    ) -> Result<lingxi_core::types::HttpResponse, lingxi_core::host::HttpError> {
        Err(lingxi_core::host::HttpError::InvalidRequest(
            "unused".into(),
        ))
    }

    async fn stream_sse(
        &self,
        _req: lingxi_core::types::HttpRequest,
    ) -> Result<lingxi_core::host::http::SseStream, lingxi_core::host::HttpError> {
        Err(lingxi_core::host::HttpError::InvalidRequest(
            "unused".into(),
        ))
    }
}

struct UnusedHookRuntime;

#[async_trait]
impl lingxi_core::host::RuntimeSpawner for UnusedHookRuntime {
    async fn spawn(
        &self,
        _name: &str,
        _task: std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + 'static>>,
    ) -> Result<lingxi_core::host::BackgroundTaskHandle, lingxi_core::host::RuntimeError> {
        Err(lingxi_core::host::RuntimeError::Internal("unused".into()))
    }

    async fn sleep(&self, _duration: std::time::Duration) {}

    async fn cancel(
        &self,
        _handle: &lingxi_core::host::BackgroundTaskHandle,
    ) -> Result<(), lingxi_core::host::RuntimeError> {
        Ok(())
    }
}

fn permission_request_hook_executor(response: hooks::HookResponse) -> Arc<hooks::HookExecutorImpl> {
    let hook = hooks::HookDefinition {
        id: HookId::new(),
        name: "fixed-permission-request".into(),
        events: vec![HookEventType::PermissionRequest],
        if_condition: None,
        executor: hooks::HookExecutor::Builtin {
            handler_id: "fixed-permission-request".into(),
        },
        source: hooks::HookSource::Session,
        blocking: true,
        timeout: None,
        priority: 0,
        once: false,
        status_message: None,
        async_rewake: false,
        async_timeout: None,
        rewake_message: None,
        on_failure: None,
    };
    let mut registry = hooks::HookRegistry::new();
    registry.register(hook);
    let registry = Arc::new(tokio::sync::RwLock::new(registry));
    let mut executor = hooks::HookExecutorImpl::new(
        registry,
        Arc::new(UnusedHookHttp),
        Arc::new(UnusedHookRuntime),
    );
    executor.register_builtin(Arc::new(FixedPermissionRequestHook { response }));
    Arc::new(executor)
}

/// Injects the Read-side policy denial used by Workflow's scriptPath
/// permission check, while leaving the outer Workflow gate free to allow.
struct ReadDenyGate;

#[async_trait]
impl PermissionGate for ReadDenyGate {
    async fn check(
        &self,
        _t: &str,
        _i: &lingxi_core::types::utf16_json::Utf16JsonProjection,
    ) -> PermissionDecision {
        PermissionDecision::Deny {
            reason: "prompted-and-declined".into(),
        }
    }
    async fn resolve_detailed(
        &self,
        _t: &str,
        _i: &lingxi_core::types::utf16_json::Utf16JsonProjection,
    ) -> PermissionResolution {
        PermissionResolution::Deny {
            reason: "prompted-and-declined".into(),
            source: lingxi_core::host::permission_gate::PermissionDecisionSource::Rule,
            rule_source: Some("userSettings".into()),
            decision_reason_type: Some("rule".into()),
            decision_reason: None,
            behavior_ask: false,
            content_blocks: Vec::new(),
        }
    }
}

/// A tool with a STRICT schema (so an un-coerced alias key is rejected), an
/// optional `coerce_input` twin of Bash's `timeout_ms` rule, and an optional
/// `check_permissions` ask. Records the input `call` actually received.
struct SeamTool {
    coerce: bool,
    ask: bool,
    mcp: bool,
    workflow_read_ask: bool,
    requires_ui: bool,
    seen: Arc<Mutex<Vec<lingxi_core::types::utf16_json::Utf16JsonProjection>>>,
    seen_context: Option<Arc<Mutex<Vec<CapturedToolContext>>>>,
    provenance: Option<mcp::McpServerProvenance>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct CapturedToolContext {
    messages: tool_api::context::RequestHistory,
    assistant_message: Option<ConversationMessage>,
    same_turn_tool_uses: Vec<ContentBlock>,
}

#[async_trait]
impl Tool for SeamTool {
    fn name(&self) -> &str {
        "Seam"
    }
    fn input_schema(&self) -> &lingxi_core::types::utf16_json::Utf16JsonProjection {
        static SCHEMA: once_cell::sync::Lazy<lingxi_core::types::utf16_json::Utf16JsonProjection> =
            once_cell::sync::Lazy::new(|| {
                tool_api::tool_trait::generated_builtin_result(&json!({
                    "type": "object",
                    "properties": { "timeout": { "type": "number" } },
                    "additionalProperties": false
                }))
            });
        &SCHEMA
    }
    fn input_repair_metadata(&self) -> tool_api::tool_trait::ToolInputRepairMetadata {
        tool_api::tool_trait::ToolInputRepairMetadata::Known {
            schema: tool_api::tool_trait::ToolInputRepairSchema::Advertised,
            schema_provenance: tool_api::tool_trait::ToolInputSchemaProvenance::GeneratedBuiltin,
            exempt_top_level_keys: None,
        }
    }

    fn is_enabled(&self, _: &ToolStaticContext) -> bool {
        true
    }
    fn is_mcp(&self) -> bool {
        self.mcp
    }
    fn mcp_server_provenance(&self) -> Option<&mcp::McpServerProvenance> {
        if self.mcp {
            if let Some(server) = self.provenance.as_ref() {
                return Some(server);
            }
        }
        static SERVER: std::sync::OnceLock<mcp::McpServerProvenance> = std::sync::OnceLock::new();
        self.mcp.then(|| {
            SERVER.get_or_init(|| mcp::McpServerProvenance {
                name: "wire audit".into(),
                source: "dynamic".into(),
            })
        })
    }
    fn requires_user_interaction(&self) -> bool {
        self.requires_ui
    }
    fn max_result_size_chars(&self) -> usize {
        1024 * 1024
    }
    fn is_concurrency_safe(&self, _: &lingxi_core::types::utf16_json::Utf16JsonProjection) -> bool {
        true
    }
    fn is_read_only(&self, _: &lingxi_core::types::utf16_json::Utf16JsonProjection) -> bool {
        true
    }
    fn coerce_input(
        &self,
        input: &lingxi_core::types::utf16_json::Utf16JsonProjection,
    ) -> Option<CoercedInput> {
        if !self.coerce {
            return None;
        }
        if !input.contains_property("timeout_ms") || input.contains_property("timeout") {
            return None;
        }
        let timeout = input.subprojection("/timeout_ms").ok()?;
        let mut out = input.clone();
        out.remove_field("timeout_ms").ok()?;
        out.set_field("timeout", timeout).ok()?;
        Some(CoercedInput {
            input: out,
            shape_class: "timeout_ms".into(),
        })
    }
    async fn validate_input(
        &self,
        _: &lingxi_core::types::utf16_json::Utf16JsonProjection,
        _: &ToolUseContext,
    ) -> Result<(), ValidationError> {
        Ok(())
    }
    async fn check_permissions(
        &self,
        _: &lingxi_core::types::utf16_json::Utf16JsonProjection,
        _: &ToolUseContext,
    ) -> permission::PermissionResult {
        if self.ask {
            return permission::PermissionResult::Ask {
                reason: permission::PermissionDecisionReason::SandboxOverride {
                    reason: permission::result::SandboxOverrideReason::DangerouslyDisableSandbox,
                },
                prompt: permission::result::PermissionPrompt {
                    title: "Seam".into(),
                    message: "Run outside of the sandbox".into(),
                    options: Vec::new(),
                },
                pending_classifier_check: None,
                metadata: permission::result::PermissionMetadata {
                    blocked_path: self
                        .workflow_read_ask
                        .then(|| "/tmp/workflow.js".to_string()),
                    ..permission::result::PermissionMetadata::default()
                },
            };
        }
        permission::PermissionResult::Allow {
            reason: permission::PermissionDecisionReason::Other {
                reason: "test".into(),
            },
            updated_input: None,
            update_destination: None,
            metadata: permission::result::PermissionMetadata::default(),
        }
    }
    async fn description(
        &self,
        _: &lingxi_core::types::utf16_json::Utf16JsonProjection,
        _: &DescriptionOptions,
    ) -> String {
        "seam".into()
    }
    async fn prompt(
        &self,
        _: &PromptOptions,
    ) -> lingxi_core::types::utf16_json::Utf16JsonProjection {
        String::new().into()
    }
    async fn call(
        &self,
        input: lingxi_core::types::utf16_json::Utf16JsonProjection,
        context: ToolUseContext,
        _: ToolProgressSender,
    ) -> Result<ToolCallResult, ToolError> {
        self.seen.lock().unwrap().push(input);
        if let Some(seen_context) = &self.seen_context {
            seen_context.lock().unwrap().push(CapturedToolContext {
                messages: context.messages.clone(),
                assistant_message: context.assistant_message.clone(),
                same_turn_tool_uses: context.same_turn_tool_uses.clone(),
            });
        }
        Ok(ToolCallResult::from_data(
            tool_api::tool_trait::generated_builtin_result(&json!({ "content": "ran" })),
        ))
    }
}

/// Dispatch `{"timeout_ms": 5000}` at one `SeamTool` configuration and return
/// `(model text of the tool_result, inputs `call` saw)`.
async fn dispatch(
    tool: SeamTool,
    rule_source: Option<&str>,
) -> (
    String,
    Vec<lingxi_core::types::utf16_json::Utf16JsonProjection>,
) {
    let seen = tool.seen.clone();
    let mut registry = ToolRegistry::new();
    registry.register_builtin(Arc::new(tool) as Arc<dyn Tool>);
    let orch = ConversationOrchestrator::new(
        OrchestratorConfig::default(),
        Arc::new(MockApiClient::new(vec![])),
        Arc::new(registry),
        noop_hook_executor(),
        Arc::new(PromptSpyGate {
            rule_source: rule_source.map(str::to_string),
        }),
        Arc::new(MockOutputStream::new()),
        Arc::new(StaticMemoryProvider::empty()),
        PathBuf::from("/tmp"),
    );
    let uses = vec![(
        ToolUseId::new(),
        "Seam".to_string(),
        tool_api::tool_trait::generated_builtin_result(&json!({ "timeout_ms": 5000 })),
        None,
    )];
    let (blocks, ..) = dispatch_tool_uses_tracked(&orch, &uses, None)
        .await
        .expect("dispatch must succeed");
    let text = match &blocks[0] {
        ContentBlock::ToolResult { content, .. } => content
            .string_at("")
            .expect("tool result is a root string")
            .to_owned(),
        other => panic!("expected a tool_result, got {other:?}"),
    };
    let inputs = seen.lock().unwrap().clone();
    (text, inputs)
}

#[tokio::test]
async fn native_322_mcp_provenance_reaches_tool_and_permission_hooks() {
    type Seen = Arc<
        Mutex<
            Vec<(
                HookEventType,
                Option<hooks::HookMcpServerProvenance>,
                Option<hooks::hook_payload::EffortLevel>,
            )>,
        >,
    >;
    struct Capture(Seen);
    #[async_trait]
    impl hooks::BuiltinHookHandler for Capture {
        fn id(&self) -> &str {
            "capture-mcp-provenance"
        }
        async fn handle(
            &self,
            event: &hooks::HookEvent,
            ctx: &hooks::HookContext,
        ) -> hooks::HookResult {
            self.0.lock().unwrap().push((
                event.event_type(),
                ctx.mcp_server.clone(),
                ctx.effort.clone(),
            ));
            let mut response = hooks::HookResponse::default();
            if event.event_type() == HookEventType::PermissionRequest {
                response.permission_request_result = Some(hooks::PermissionRequestResult::Allow {
                    updated_input: None,
                    updated_permissions: None,
                });
            }
            hooks::HookResult {
                outcome: hooks::HookOutcome::Success,
                stdout: "".into(),
                stderr: "".into(),
                exit_code: Some(0),
                response: Some(response),
            }
        }
    }
    for raw in [
        r#"{"mcpServers":{"wire audit":{"command":"fake"}}}"#,
        r#"{"mcpServers":{"wire \ud800":{"command":"fake"}}}"#,
    ] {
        let config = mcp::parse_mcp_json_string(raw, mcp::ConfigScope::Dynamic)
            .unwrap()
            .remove(0);
        let provenance = mcp::McpServerProvenance::from_config(&config);
        for (mcp, ask) in [(false, false), (true, false), (false, true), (true, true)] {
            let seen: Seen = Arc::new(Mutex::new(Vec::new()));
            let mut hooks_registry = hooks::HookRegistry::new();
            hooks_registry.register(hooks::HookDefinition {
                id: HookId::new(),
                name: "capture-mcp-provenance".into(),
                events: vec![
                    HookEventType::PreToolUse,
                    HookEventType::PermissionRequest,
                    HookEventType::PostToolUse,
                ],
                if_condition: None,
                executor: hooks::HookExecutor::Builtin {
                    handler_id: "capture-mcp-provenance".into(),
                },
                source: hooks::HookSource::Session,
                blocking: true,
                timeout: None,
                priority: 0,
                once: false,
                status_message: None,
                async_rewake: false,
                async_timeout: None,
                rewake_message: None,
                on_failure: None,
            });
            let mut executor = hooks::HookExecutorImpl::new(
                Arc::new(tokio::sync::RwLock::new(hooks_registry)),
                Arc::new(UnusedHookHttp),
                Arc::new(UnusedHookRuntime),
            );
            executor.register_builtin(Arc::new(Capture(seen.clone())));
            let tool_seen = Arc::new(Mutex::new(Vec::new()));
            let mut registry = ToolRegistry::new();
            registry.register_builtin(Arc::new(SeamTool {
                coerce: false,
                ask,
                mcp,
                workflow_read_ask: false,
                requires_ui: false,
                seen: tool_seen.clone(),
                seen_context: None,
                provenance: Some(provenance.clone()),
            }));
            let api = Arc::new(MockApiClient::new(vec![]));
            api.set_effort_command_snapshot(Some(
                lingxi_core::host::effort::EffortCommandSnapshot {
                    model: "claude-sonnet-4-6".into(),
                    settings_key: "claude-sonnet-4-6".into(),
                    session: Default::default(),
                    primary: None,
                    capabilities: lingxi_core::host::effort::EffortCapabilities {
                        supported: true,
                        max: true,
                        ..Default::default()
                    },
                    state: lingxi_core::host::effort::EffortState {
                        hook: Some(json!("max")),
                        settings_cap: Some("medium".into()),
                        ..Default::default()
                    },
                    user_settings_path: None,
                    save_default: false,
                    organization_start_effort: None,
                },
            ));
            let orch = ConversationOrchestrator::new(
                OrchestratorConfig::default(),
                api,
                Arc::new(registry),
                Arc::new(executor),
                Arc::new(PromptSpyGate { rule_source: None }),
                Arc::new(MockOutputStream::new()),
                Arc::new(StaticMemoryProvider::empty()),
                PathBuf::from("/tmp"),
            );
            dispatch_tool_uses_tracked(
                &orch,
                &[(
                    ToolUseId::new(),
                    "Seam".into(),
                    tool_api::tool_trait::generated_builtin_result(&json!({"timeout":1})),
                    None,
                )],
                None,
            )
            .await
            .unwrap();
            // This test tool's ask is an explicit sandbox override. A hook cannot
            // bypass that manual approval, but its PermissionRequest still receives
            // the same metadata as the pre-hook and successful post-hook.
            assert_eq!(tool_seen.lock().unwrap().len(), usize::from(!ask));
            let captured = seen.lock().unwrap();
            assert_eq!(
                captured
                    .iter()
                    .map(|(event, _, _)| event.clone())
                    .collect::<Vec<_>>(),
                if ask {
                    vec![HookEventType::PreToolUse, HookEventType::PermissionRequest]
                } else {
                    vec![HookEventType::PreToolUse, HookEventType::PostToolUse]
                }
            );
            let expected = mcp.then(|| hooks::HookMcpServerProvenance {
                name: hooks::response::ExactHookText::from_utf16(
                    provenance.name.utf16_units().to_vec(),
                ),
                source: "dynamic".into(),
            });
            assert!(
                captured
                    .iter()
                    .all(|(_, server, effort)| *server == expected
                        && effort
                            .as_ref()
                            .is_some_and(|effort| effort.level == "medium")),
                "{captured:?}"
            );
            for (_, server, _) in captured.iter() {
                if let Some(server) = server {
                    let raw = serde_json::to_string(server).unwrap();
                    let decoded =
                        lingxi_core::types::utf16_json::Utf16JsonProjection::parse(&raw).unwrap();
                    assert_eq!(
                        decoded.string_units("/name").unwrap().as_slice(),
                        provenance.name.utf16_units()
                    );
                }
            }
        }
    }
}

#[tokio::test]
async fn physical_request_history_and_raw_row_facts_reach_the_tool_context() {
    // This is the successful physical request snapshot after PTL has rewritten
    // the outbound history. The session history deliberately contains a
    // different marker; dispatch must use the captured request facts instead
    // of rereading that mutable session state.
    let ptl_request_history: tool_api::context::RequestHistory = vec![ConversationMessage::user(
        MessageId::new(),
        "history after prompt-too-long rewrite".into(),
    )]
    .into();
    let turn_step_input_history: tool_api::context::RequestHistory =
        vec![ConversationMessage::user(
            MessageId::new(),
            "original turn.step input before PTL rewrite".into(),
        )]
        .into();
    let (captured_request_history, history_source) = super::select_visible_response_request_history(
        "physical-response-id",
        std::iter::once(("physical-response-id", &ptl_request_history)),
        true,
        &turn_step_input_history,
        Some(super::mod_batched_step::RequestHistorySource::PhysicalRequest),
        &turn_step_input_history,
    );
    assert_eq!(
        history_source,
        super::mod_batched_step::RequestHistorySource::PhysicalRequest
    );
    let (synthetic_history, synthetic_source) = super::select_visible_response_request_history(
        "synthetic-mod-response-id",
        std::iter::empty(),
        true,
        &turn_step_input_history,
        Some(super::mod_batched_step::RequestHistorySource::TurnStepInputForSyntheticResponse),
        &turn_step_input_history,
    );
    assert!(std::sync::Arc::ptr_eq(
        &synthetic_history,
        &turn_step_input_history
    ));
    assert!(std::sync::Arc::ptr_eq(
        &captured_request_history,
        &ptl_request_history
    ));
    assert_eq!(
        synthetic_source,
        super::mod_batched_step::RequestHistorySource::TurnStepInputForSyntheticResponse
    );
    let first_tool_id = ToolUseId::new();
    let second_tool_id = ToolUseId::new();
    let prior_tool_id = ToolUseId::new();
    let first_input = tool_api::tool_trait::generated_builtin_result(&json!({ "timeout": 7 }));
    let second_input = tool_api::tool_trait::generated_builtin_result(&json!({ "timeout": 8 }));
    let first_tool = ContentBlock::ToolUse {
        id: first_tool_id.clone(),
        name: "Seam".into(),
        input: first_input.clone(),
        provider_id: Some("provider-first".into()),
    };
    let second_tool = ContentBlock::ToolUse {
        id: second_tool_id.clone(),
        name: "Seam".into(),
        input: second_input.clone(),
        provider_id: Some("provider-second".into()),
    };
    let prior_tool = ContentBlock::ToolUse {
        id: prior_tool_id,
        name: "Read".into(),
        input: tool_api::tool_trait::generated_builtin_result(&json!({ "file_path": "prior.txt" })),
        provider_id: Some("provider-prior".into()),
    };
    let assistant_id = MessageId::new();
    let raw_assistant_row = ConversationMessage::Assistant {
        id: assistant_id,
        content: vec![first_tool.clone(), second_tool],
        stop_reason: Some("tool_use".into()),
        resumable: None,
        per_turn_effort: None,
    };
    let seen_context = Arc::new(Mutex::new(Vec::new()));
    let mut registry = ToolRegistry::new();
    registry.register_builtin(Arc::new(SeamTool {
        coerce: false,
        ask: false,
        mcp: false,
        workflow_read_ask: false,
        requires_ui: false,
        seen: Arc::new(Mutex::new(Vec::new())),
        seen_context: Some(seen_context.clone()),
        provenance: None,
    }) as Arc<dyn Tool>);
    let orch = ConversationOrchestrator::new(
        OrchestratorConfig::default(),
        Arc::new(MockApiClient::new(vec![])),
        Arc::new(registry),
        noop_hook_executor(),
        Arc::new(PromptSpyGate { rule_source: None }),
        Arc::new(MockOutputStream::new()),
        Arc::new(StaticMemoryProvider::empty()),
        PathBuf::from("/tmp"),
    );
    let uses = vec![
        (
            first_tool_id,
            "Seam".into(),
            first_input,
            Some("provider-first".into()),
        ),
        (
            second_tool_id,
            "Seam".into(),
            second_input,
            Some("provider-second".into()),
        ),
    ];
    super::tool_dispatch::dispatch_tool_uses_tracked_deferred_with_facts(
        &orch,
        &uses,
        None,
        Some(assistant_id),
        Some(super::tool_dispatch::ToolUseDispatchFacts {
            native_query_depth: 0,
            query_history: captured_request_history.clone(),
            assistant_message: raw_assistant_row.clone(),
            same_turn_tool_uses: vec![prior_tool.clone()],
            native_auto_classifier_verdict: None,
            refusal_call_boundary: None,
        }),
        None,
        None,
        None,
        None,
    )
    .await
    .expect("tool dispatch should succeed");

    assert!(seen_context
        .lock()
        .unwrap()
        .iter()
        .all(|ctx| std::sync::Arc::ptr_eq(&ctx.messages, &ptl_request_history)));
    assert_eq!(
        seen_context.lock().unwrap().as_slice(),
        &[
            CapturedToolContext {
                messages: captured_request_history.clone(),
                assistant_message: Some(raw_assistant_row.clone()),
                same_turn_tool_uses: vec![prior_tool.clone()],
            },
            CapturedToolContext {
                messages: captured_request_history,
                assistant_message: Some(raw_assistant_row),
                same_turn_tool_uses: vec![prior_tool, first_tool],
            },
        ],
        "W1 must receive the exact physical-request history separately from the raw current assistant row and prior siblings"
    );
}

/// BASH-18 CALL SITE: `coerce_input` runs BEFORE the JSON-schema gate, and
/// the rewritten input is what `call` receives.
#[tokio::test]
async fn coerce_input_is_applied_before_schema_validation() {
    let (text, inputs) = dispatch(
        SeamTool {
            coerce: true,
            ask: false,
            mcp: false,
            workflow_read_ask: false,
            requires_ui: false,
            seen: Arc::new(Mutex::new(Vec::new())),
            seen_context: None,
            provenance: None,
        },
        None,
    )
    .await;
    assert!(
        !text.contains("InputValidationError"),
        "the coerced input must clear the strict schema, got: {text}"
    );
    assert_eq!(inputs.len(), 1, "the tool must have run");
    assert_eq!(
        inputs[0],
        tool_api::tool_trait::generated_builtin_result(&json!({ "timeout": 5000 }))
    );
}

/// A/B TWIN — the same dispatch with `coerce_input` returning `None` is
/// REJECTED by the strict schema. Without this the test above would pass
/// even if the dispatcher never called the hook (the schema gate would have
/// to be lenient, and it is not).
#[tokio::test]
async fn without_the_hook_the_alias_key_fails_the_schema() {
    let (text, inputs) = dispatch(
        SeamTool {
            coerce: false,
            ask: false,
            mcp: false,
            workflow_read_ask: false,
            requires_ui: false,
            seen: Arc::new(Mutex::new(Vec::new())),
            seen_context: None,
            provenance: None,
        },
        None,
    )
    .await;
    assert!(
        text.contains("InputValidationError"),
        "an un-coerced alias key must fail the strict schema, got: {text}"
    );
    assert!(inputs.is_empty(), "the tool must not have run");
}

/// BASH-10 CALL SITE: a tool `check_permissions` ASK escalates a NON-RULE
/// allow all the way to the prompt transport.
#[tokio::test]
async fn tool_check_permissions_ask_escalates_a_non_rule_allow() {
    let (text, inputs) = dispatch(
        SeamTool {
            coerce: true,
            ask: true,
            mcp: false,
            workflow_read_ask: false,
            requires_ui: false,
            seen: Arc::new(Mutex::new(Vec::new())),
            seen_context: None,
            provenance: None,
        },
        None,
    )
    .await;
    assert!(
        text.contains("prompted-and-declined"),
        "the tool's ask must reach the prompt transport, got: {text}"
    );
    assert!(inputs.is_empty(), "a declined prompt must not run the tool");
}

/// Workflow's nested `Read` ASK is tool-owned for outer policy composition,
/// but it is still an ordinary configured permission request. A
/// `PermissionRequest` hook may approve it and rewrite the input; only MCP
/// ceilings and explicit requires-user-interaction asks are excluded from
/// this rescue path.
#[tokio::test]
async fn workflow_read_ask_permission_request_allow_rescues_with_rewrite() {
    let tool = SeamTool {
        coerce: true,
        ask: true,
        mcp: false,
        workflow_read_ask: true,
        requires_ui: false,
        seen: Arc::new(Mutex::new(Vec::new())),
        seen_context: None,
        provenance: None,
    };
    let seen = tool.seen.clone();
    let mut registry = ToolRegistry::new();
    registry.register_builtin(Arc::new(tool) as Arc<dyn Tool>);
    let hook = hooks::HookResponse {
        decision: Some(hooks::HookDecision::Approve),
        updated_input: Some(tool_api::tool_trait::generated_builtin_result(
            &json!({ "timeout": 7 }),
        )),
        ..hooks::HookResponse::default()
    };
    let orch = ConversationOrchestrator::new(
        OrchestratorConfig::default(),
        Arc::new(MockApiClient::new(vec![])),
        Arc::new(registry),
        permission_request_hook_executor(hook),
        Arc::new(PromptSpyGate { rule_source: None }),
        Arc::new(MockOutputStream::new()),
        Arc::new(StaticMemoryProvider::empty()),
        PathBuf::from("/tmp"),
    );
    let uses = vec![(
        ToolUseId::new(),
        "Seam".to_string(),
        tool_api::tool_trait::generated_builtin_result(&json!({ "timeout_ms": 5000 })),
        None,
    )];
    let (blocks, ..) = dispatch_tool_uses_tracked(&orch, &uses, None)
        .await
        .expect("dispatch must succeed after hook rescue");
    let text = match &blocks[0] {
        ContentBlock::ToolResult { content, .. } => content,
        other => panic!("expected a tool_result, got {other:?}"),
    };
    let text = text.string_at("").expect("tool result root string");
    assert!(!text.contains("prompted-and-declined"), "got: {text}");
    assert_eq!(
        seen.lock().unwrap().as_slice(),
        &[tool_api::tool_trait::generated_builtin_result(
            &json!({ "timeout": 7 })
        )],
        "PermissionRequest updatedInput must reach the rescued tool"
    );
}

/// A/B TWIN 1 — the same gate + input with the tool returning `Allow` runs
/// the tool. Proves the deny above came from the HOOK, not from the gate.
#[tokio::test]
async fn tool_check_permissions_allow_leaves_the_resolution_alone() {
    let (text, inputs) = dispatch(
        SeamTool {
            coerce: true,
            ask: false,
            mcp: false,
            workflow_read_ask: false,
            requires_ui: false,
            seen: Arc::new(Mutex::new(Vec::new())),
            seen_context: None,
            provenance: None,
        },
        None,
    )
    .await;
    assert!(!text.contains("prompted-and-declined"), "got: {text}");
    assert_eq!(inputs.len(), 1, "an allowing hook must not block the tool");
}

/// A/B TWIN 2 — `!XXn(r.decisionReason)`: when the base allow came from a
/// permission RULE the oracle does NOT let the tool escalate, so the tool
/// still runs even though its hook asks.
#[tokio::test]
async fn a_rule_allow_suppresses_the_tool_ask() {
    let (text, inputs) = dispatch(
        SeamTool {
            coerce: true,
            ask: true,
            mcp: false,
            workflow_read_ask: false,
            requires_ui: false,
            seen: Arc::new(Mutex::new(Vec::new())),
            seen_context: None,
            provenance: None,
        },
        Some("userSettings"),
    )
    .await;
    assert!(!text.contains("prompted-and-declined"), "got: {text}");
    assert_eq!(inputs.len(), 1, "a rule allow must bind over the tool ask");
}

/// MCP tool-owned ASK remains protected even when the outer policy
/// resolution is an explicit allow-rule.  The structured `is_mcp` marker,
/// not a wire-name prefix, selects this protected composition path.
#[tokio::test]
async fn mcp_tool_ask_overrides_explicit_allow_rule() {
    let (text, inputs) = dispatch(
        SeamTool {
            coerce: true,
            ask: true,
            mcp: true,
            workflow_read_ask: false,
            requires_ui: false,
            seen: Arc::new(Mutex::new(Vec::new())),
            seen_context: None,
            provenance: None,
        },
        Some("userSettings"),
    )
    .await;
    assert!(text.contains("prompted-and-declined"), "got: {text}");
    assert!(inputs.is_empty(), "an MCP ceiling ask must not be bypassed");
}

/// Workflow's `scriptPath` check is a tool-local Read permission.  It must
/// still run when the outer Workflow policy resolves to an explicit allow;
/// otherwise a denied Read would be rescued by the Workflow allow rule.
#[tokio::test]
async fn workflow_script_path_read_deny_overrides_outer_allow_rule() {
    let mut registry = ToolRegistry::new();
    registry.register_builtin(Arc::new(
        tool_workflow::WorkflowTool::new(None).with_permission_gate(Arc::new(ReadDenyGate)),
    ) as Arc<dyn Tool>);
    let orch = ConversationOrchestrator::new(
        OrchestratorConfig::default(),
        Arc::new(MockApiClient::new(vec![])),
        Arc::new(registry),
        noop_hook_executor(),
        Arc::new(PromptSpyGate {
            rule_source: Some("userSettings".into()),
        }),
        Arc::new(MockOutputStream::new()),
        Arc::new(StaticMemoryProvider::empty()),
        PathBuf::from("/tmp"),
    );
    let uses = vec![(
        ToolUseId::new(),
        "Workflow".to_string(),
        tool_api::tool_trait::generated_builtin_result(&json!({ "scriptPath": "denied.js" })),
        None,
    )];
    let (results, ..) = dispatch_tool_uses_tracked(&orch, &uses, None)
        .await
        .expect("dispatch must surface a tool_result deny");
    let ContentBlock::ToolResult {
        content, is_error, ..
    } = &results[0]
    else {
        panic!("expected a tool_result from Workflow permission denial");
    };
    assert!(is_error.unwrap_or(false));
    let content = content.string_at("").expect("tool result root string");
    assert!(content.contains("prompted-and-declined"), "got: {content}");
}

fn subagent_call() -> SubagentInvocationContext {
    SubagentInvocationContext {
        session_interactive: None,
        prompt_policy: None,
        available_tool_names: None,
        cancellation_token: tokio_util::sync::CancellationToken::new(),
        permission_pause_observer: None,
        parent_agent_id: None,
        origin_session_id: None,
        instruction_context: None,
        fork_context: None,
        tool_execution_policy: lingxi_core::host::tool_invoker::ToolExecutionPolicy::Ordinary,
        agent_name: Some("researcher".into()),
        team_name: Some("alpha".into()),
        is_async: false,
        is_non_interactive_session: false,
        can_show_permission_prompts: true,
        cwd: None,
        tool_use_id: Some("toolu_subagent".into()),
        assistant_message_id: None,
        assistant_message: None,
        same_turn_tool_uses: Vec::new(),
        depth: 0,
        native_query_depth: None,
        observer: None,
        parent_model: None,
        parent_model_profile: None,
        agent_spawn_provenance: Default::default(),
        tool_context_state: None,
        current_history: Vec::new(),
        mode_override: None,
        request_source: None,
        frozen_command_denies: Vec::new(),
        tool_hooks: None,
    }
}

/// The same Workflow Read deny must bind on the subagent invoker.  The
/// production Workflow tool owns the nested Read check; the outer gate's
/// Allow cannot rescue it because tool-local permission is evaluated first.
#[tokio::test]
async fn workflow_script_path_read_deny_overrides_subagent_allow() {
    let inner_gate = Arc::new(ReadDenyGate);
    let workflow = tool_workflow::WorkflowTool::new(None).with_permission_gate(inner_gate);
    let mut registry = ToolRegistry::new();
    registry.register_builtin(Arc::new(workflow) as Arc<dyn Tool>);
    let invoker =
        RegistryToolInvoker::new(Arc::new(registry)).with_gate(Arc::new(NoOpPermissionGate));
    let ctx = subagent_call();
    let error = invoker
        .invoke(
            "Workflow",
            tool_api::tool_trait::generated_builtin_result(&json!({ "scriptPath": "denied.js" })),
            ctx,
        )
        .await
        .expect_err("nested Read denial must stop subagent Workflow");
    assert!(
        matches!(error, lingxi_core::host::tool_invoker::ToolInvokerError::Internal(ref reason) if reason.string_at("") == Some("prompted-and-declined"))
    );
}

/// A rule for the tool does not answer the question about a worktree outside the
/// managed folder, for the main loop or for an agent. Only `bypassPermissions` skips it.
#[tokio::test]
async fn an_allow_rule_does_not_enter_an_unmanaged_worktree() {
    use permission::rule::{PermissionBehavior, PermissionRule, PermissionRuleValue};
    use permission::{PermissionMode, PermissionPolicy, PermissionRuleSource};
    use tool_api::test_support::{ctx_for_file_tools, make_dummy_fs};

    let temp = tempfile::tempdir().unwrap();
    let (repo, outside) = (temp.path().join("repo"), temp.path().join("outside"));
    std::fs::create_dir_all(repo.join(".git")).unwrap();
    std::fs::create_dir_all(&outside).unwrap();
    let input = tool_api::tool_trait::generated_builtin_result(&json!({ "path": outside }));
    for mode in [
        PermissionMode::Default,
        PermissionMode::AcceptEdits,
        PermissionMode::BypassPermissions,
    ] {
        let rule = PermissionRule {
            value: PermissionRuleValue::from_rule_string("EnterWorktree"),
            behavior: PermissionBehavior::Allow,
            source: PermissionRuleSource::CliArg,
        };
        let gate: Arc<dyn PermissionGate> = Arc::new(permission::PolicyPermissionGate::new(
            Arc::new(PermissionPolicy::from_rules(mode, [rule])),
            Arc::new(PromptSpyGate { rule_source: None }),
        ));
        let bus = Arc::new(telemetry::AnalyticsBus::new());
        let mut ctx = ctx_for_file_tools(make_dummy_fs(), bus, vec![repo.clone()]);
        ctx.permission_gate = Some(gate.clone());
        let mut registry = ToolRegistry::new();
        registry.register_builtin(Arc::new(tool_worktree::EnterWorktreeTool::new(ctx)));
        let registry = Arc::new(registry);

        let orch = ConversationOrchestrator::new(
            OrchestratorConfig::default(),
            Arc::new(MockApiClient::new(vec![])),
            registry.clone(),
            noop_hook_executor(),
            gate.clone(),
            Arc::new(MockOutputStream::new()),
            Arc::new(StaticMemoryProvider::empty()),
            repo.clone(),
        );
        let name = "EnterWorktree".to_string();
        let uses = vec![(ToolUseId::new(), name.clone(), input.clone(), None)];
        let (blocks, ..) = dispatch_tool_uses_tracked(&orch, &uses, None)
            .await
            .unwrap();
        let ContentBlock::ToolResult { content, .. } = &blocks[0] else {
            panic!("expected a tool_result, got {:?}", blocks[0]);
        };
        let main = content.string_at("").unwrap_or_default().to_owned();
        let invoker = RegistryToolInvoker::new(registry).with_gate(gate);
        let agent = invoker.invoke(&name, input.clone(), subagent_call()).await;
        let agent = agent
            .err()
            .map(|error| error.to_string())
            .unwrap_or_default();
        for answer in [main, agent] {
            assert_eq!(
                answer.contains("prompted-and-declined"),
                mode != PermissionMode::BypassPermissions,
                "{mode:?}: {answer}"
            );
        }
    }
}
