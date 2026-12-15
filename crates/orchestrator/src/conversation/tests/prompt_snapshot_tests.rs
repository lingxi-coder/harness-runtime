use super::*;
use crate::test_support::{
    noop_hook_executor, MockApiClient, MockOutputStream, NoOpPermissionGate, StaticMemoryProvider,
};
use crate::OrchestratorConfig;
use lingxi_core::host::{PromptSnapshot, PromptToolDescription};
use lingxi_core::types::utf16_json::Utf16JsonProjection as Source;
use serde_json::json;
use session::jsonl::JsonlMessage;
use std::sync::{Arc, Mutex as StdMutex};
use tool_api::context::ToolUseContext;
use tool_api::progress::ToolProgressSender;
use tool_api::registry::ToolRegistry;
use tool_api::tool_trait::{
    DescriptionOptions, PromptOptions, Tool, ToolCallResult, ToolError, ToolStaticContext,
    ValidationError,
};

static ENV_LOCK: StdMutex<()> = StdMutex::new(());

struct PromptSnapshotReadTool;

#[async_trait]
impl Tool for PromptSnapshotReadTool {
    fn name(&self) -> &str {
        "Read"
    }

    fn input_schema(&self) -> &Source {
        static SCHEMA: once_cell::sync::Lazy<Source> = once_cell::sync::Lazy::new(|| {
            tool_api::tool_trait::generated_builtin_result(
                &serde_json::json!({"type":"object","properties":{}}),
            )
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

    fn is_enabled(&self, _ctx: &ToolStaticContext) -> bool {
        true
    }

    fn max_result_size_chars(&self) -> usize {
        1024
    }

    fn is_concurrency_safe(&self, _input: &Source) -> bool {
        true
    }

    fn is_read_only(&self, _input: &Source) -> bool {
        true
    }

    async fn validate_input(
        &self,
        _input: &Source,
        _ctx: &ToolUseContext,
    ) -> Result<(), ValidationError> {
        Ok(())
    }

    async fn check_permissions(
        &self,
        _input: &Source,
        _ctx: &ToolUseContext,
    ) -> permission::PermissionResult {
        permission::PermissionResult::Allow {
            reason: permission::PermissionDecisionReason::Other {
                reason: "test".into(),
            },
            updated_input: None,
            update_destination: None,
            metadata: permission::result::PermissionMetadata::default(),
        }
    }

    async fn description(&self, _input: &Source, _opts: &DescriptionOptions) -> String {
        String::new()
    }

    async fn prompt(&self, _opts: &PromptOptions) -> Source {
        String::new().into()
    }

    async fn call(
        &self,
        _input: Source,
        _ctx: ToolUseContext,
        _tx: ToolProgressSender,
    ) -> Result<ToolCallResult, ToolError> {
        Ok(ToolCallResult {
            data: tool_api::tool_trait::generated_builtin_result(&serde_json::json!({})),
            model_content: None,
            new_messages: Vec::new(),
            context_modifier: None,
            is_error: false,
            mcp_meta: None,
            subagent_hooks_fired: false,
        })
    }
}

fn wire_tool(
    name: &str,
    description: lingxi_core::types::utf16_json::Utf16JsonProjection,
    defer_loading: bool,
) -> lingxi_core::host::SourceToolWireDefinition {
    lingxi_core::host::SourceToolWireDefinition {
        name: name.to_owned(),
        description,
        input_schema: lingxi_core::types::utf16_json::Utf16JsonProjection::parse(
            r#"{"type":"object"}"#,
        )
        .unwrap(),
        strict: false,
        defer_loading,
    }
}

fn assert_recorded_host_branding_role(request: &crate::OrchestratorApiRequest) {
    use lingxi_llm_client::protocol::ProtocolFamily;
    use lingxi_llm_client::providers::anthropic::system_prompt::{
        project_system_prompt, PromptText, SystemPromptInput,
    };

    let crate::OrchestratorApiRequest::Main(request) = request else {
        panic!("the Host prompt is carried by a main request");
    };
    let system = request.system.as_ref().expect("system prompt");
    let SystemPromptInput::SourceVector {
        elements,
        host_branding_identity: Some(identity),
        ..
    } = system
    else {
        panic!("the Host source vector must carry its explicit branding identity");
    };
    let expected = PromptText::from_string(crate::prompt::locked_templates::HEADER);
    assert_eq!(identity.utf16_code_units(), expected.utf16_code_units());
    assert!(elements
        .iter()
        .any(|element| element.utf16_code_units() == expected.utf16_code_units()));

    // Feed the exact Host request object through the SDK's Anthropic projector.
    let blocks = project_system_prompt(
        system,
        None,
        &request.model,
        ProtocolFamily::AnthropicMessages,
        Default::default(),
    );
    assert_eq!(blocks.len(), 2);
    assert_eq!(
        String::from_utf16(
            &blocks[0]
                .block
                .text_payload()
                .root_string_code_units()
                .unwrap(),
        )
        .unwrap(),
        crate::prompt::locked_templates::HEADER
    );
}

fn assert_appended_source_occurs_once(
    request: &crate::OrchestratorApiRequest,
    expected_units: &[u16],
) {
    use lingxi_llm_client::providers::anthropic::system_prompt::SystemPromptInput;

    let crate::OrchestratorApiRequest::Main(request) = request else {
        panic!("the provider prompt is carried by a main request");
    };
    let Some(SystemPromptInput::SourceVector { elements, .. }) = request.system.as_ref() else {
        panic!("the appended prompt must remain in the provider source vector");
    };
    assert_eq!(
        elements
            .iter()
            .filter(|element| element.utf16_code_units() == expected_units)
            .count(),
        1,
        "the persisted prompt vector must carry the append exactly once"
    );
}

fn attachment(payload: serde_json::Value) -> JsonlMessage {
    JsonlMessage {
        message_type: "attachment".to_string(),
        uuid: "11111111-2222-4333-8444-555555555555".to_string(),
        parent_uuid: None,
        session_id: "aaaaaaaa-bbbb-4ccc-8ddd-eeeeeeeeeeee".to_string(),
        timestamp: "2026-08-30T00:00:00.000Z".to_string(),
        cwd: "/tmp/project".to_string(),
        version: "0.12.0".to_string(),
        message: Source::parse("null").unwrap(),
        is_sidechain: false,
        user_type: Some("external".to_string()),
        git_branch: None,
        entrypoint: None,
        slug: None,
        prompt_id: None,
        logical_parent_uuid: None,
        extra: Source::object(Vec::new()).unwrap(),
        attachment_projection: Some(
            Source::from_serde_value(&payload).expect("generated fixture JSON is valid"),
        ),
        tool_use_result_projection: None,
        mcp_meta_projection: None,
        turn_companion: None,
        usage_limit_note: None,
        origin_projection: None,
        turn_origin_projection: None,
    }
}

#[test]
fn prompt_snapshot_serializes_to_oracle_payload_shape() {
    let snapshot = PromptSnapshot {
        prompt_policy: None,
        append_system_prompt: None,
        context_rendering: Some(lingxi_core::host::instructions::InstructionRendering::Announced),
        system_prompt: vec!["frozen static prompt".to_string()],
        system_prompt_utf16: Vec::new(),
        tools: vec![PromptToolDescription {
            sandbox_domains: None,
            name: "Read".to_string(),
            description: "old description".into(),
        }],
    };
    let value = serde_json::to_value(snapshot).expect("snapshot serializes");
    assert_eq!(value["systemPrompt"], json!(["frozen static prompt"]));
    assert_eq!(value["contextRendering"], "announced");
    assert_eq!(value["tools"][0]["name"], "Read");
    assert_eq!(value["tools"][0]["description"], "old description");
    assert!(
        value.get("type").is_none(),
        "attachment type belongs to the envelope"
    );
}

#[test]
fn prompt_snapshot_reads_only_current_native_fields() {
    let snapshot: PromptSnapshot = serde_json::from_value(json!({
        "systemPrompt": ["current"],
        "contextRendering": "announced",
        "tools": [{"name": "Read", "description": "current"}],
        "context_rendering": "inline",
        "recordedToolDescriptions": [{"name": "Old", "description": "old"}],
        "toolDescriptions": [{"name": "OldAlias", "description": "old"}],
    }))
    .expect("unknown non-Native fields are stripped");
    assert_eq!(snapshot.system_prompt, ["current"]);
    assert_eq!(
        snapshot.context_rendering,
        Some(lingxi_core::host::instructions::InstructionRendering::Announced)
    );
    assert_eq!(snapshot.tools.len(), 1);
    assert_eq!(snapshot.tools[0].name, "Read");
    let serialized = serde_json::to_value(snapshot).expect("canonical snapshot serializes");
    assert!(serialized.get("context_rendering").is_none());
    assert!(serialized.get("recordedToolDescriptions").is_none());
    assert!(serialized.get("toolDescriptions").is_none());
}

#[test]
fn prompt_snapshot_append_source_serde_preserves_utf16_and_ignores_wrong_types() {
    let snapshot: PromptSnapshot =
        serde_json::from_str(r#"{"systemPrompt":["frozen"],"appendSystemPrompt":"append\ud800"}"#)
            .unwrap();
    let mut units = "append".encode_utf16().collect::<Vec<_>>();
    units.push(0xd800);
    assert_eq!(
        snapshot
            .append_system_prompt
            .as_ref()
            .unwrap()
            .string_units(""),
        Some(units.clone())
    );
    let serialized = Source::parse(&serde_json::to_string(&snapshot).unwrap()).unwrap();
    assert_eq!(serialized.string_units("/appendSystemPrompt"), Some(units));
    assert!(!serialized.contains_property("append_system_prompt"));

    for invalid in ["null", "false", "42", "[]", r#"{"rawSource":"untyped"}"#] {
        let snapshot: PromptSnapshot = serde_json::from_str(&format!(
            r#"{{"systemPrompt":["latest"],"appendSystemPrompt":{invalid}}}"#
        ))
        .unwrap();
        assert_eq!(snapshot.system_prompt, ["latest"]);
        assert!(snapshot.append_system_prompt.is_none());
    }
}

#[test]
fn prompt_snapshot_cold_reader_keeps_typed_append_without_policy() {
    let mut latest = attachment(json!({
        "type": "prompt_snapshot", "systemPrompt": ["opaque legacy body"]
    }));
    latest.attachment_projection = Some(
        Source::parse(
            r#"{"type":"prompt_snapshot","systemPrompt":["opaque legacy body"],"appendSystemPrompt":"append\ud800"}"#,
        )
        .unwrap(),
    );
    let snapshot = crate::resume::prompt_snapshot_from_messages(&[latest]).unwrap();
    assert!(snapshot.prompt_policy.is_none());
    let source = snapshot.append_system_prompt.unwrap();
    assert_eq!(source.string_units("").unwrap().last(), Some(&0xd800));

    for invalid in [json!(null), json!(false), json!(42), json!([]), json!({})] {
        let earlier = attachment(json!({
            "type": "prompt_snapshot", "systemPrompt": ["earlier"],
            "appendSystemPrompt": "earlier append"
        }));
        let latest = attachment(json!({
            "type": "prompt_snapshot", "systemPrompt": ["latest"],
            "appendSystemPrompt": invalid
        }));
        let snapshot = crate::resume::prompt_snapshot_from_messages(&[earlier, latest]).unwrap();
        assert_eq!(snapshot.system_prompt, ["latest"]);
        assert!(snapshot.append_system_prompt.is_none());
    }
}

#[tokio::test]
async fn prompt_snapshot_policy_rebuild_retains_only_typed_append_sources() {
    let append = Source::parse(r#""approved append\ud800""#).unwrap();
    for has_policy in [false, true] {
        let orch = ConversationOrchestrator::new(
            OrchestratorConfig::default(),
            Arc::new(MockApiClient::new(Vec::new())),
            Arc::new(ToolRegistry::new()),
            noop_hook_executor(),
            Arc::new(NoOpPermissionGate),
            Arc::new(MockOutputStream::new()),
            Arc::new(StaticMemoryProvider::empty()),
            std::env::temp_dir(),
        );
        let policy = orch.current_prompt_policy().await.unwrap();
        let mut snapshot = PromptSnapshot {
            system_prompt: vec!["opaque old system and an unclassified final section".into()],
            append_system_prompt: Some(append.clone()),
            ..Default::default()
        };
        if has_policy {
            let mut metadata = policy.metadata();
            metadata.bundle_version.push_str("-old");
            snapshot.prompt_policy = Some(metadata);
        }
        let history = ConversationMessage::user(MessageId::new(), "keep history".into());
        orch.session.lock().await.history.push(history.clone());
        *orch.prompt_runtime.prompt_snapshot.lock().await = Some(snapshot);
        orch.reconcile_prompt_snapshot_policy(&policy).await;
        assert!(orch.prompt_runtime.prompt_snapshot.lock().await.is_none());
        let prompt = orch.provider_system_prompt().await.unwrap();
        let source = ConversationOrchestrator::system_prompt_source_text(&prompt);
        assert!(source
            .string_units("")
            .unwrap()
            .ends_with(&append.string_units("").unwrap()));
        assert!(!prompt.display_text().contains("opaque old system"));
        assert_eq!(orch.session.lock().await.history, [history]);
        let typed = orch.effective_append_system_prompt().unwrap();
        assert_eq!(typed, append);
    }

    let orch = ConversationOrchestrator::new(
        OrchestratorConfig {
            append_system_prompt: Some("current explicit append".into()),
            ..Default::default()
        },
        Arc::new(MockApiClient::new(Vec::new())),
        Arc::new(ToolRegistry::new()),
        noop_hook_executor(),
        Arc::new(NoOpPermissionGate),
        Arc::new(MockOutputStream::new()),
        Arc::new(StaticMemoryProvider::empty()),
        std::env::temp_dir(),
    );
    orch.prompt_runtime
        .restore_prompt_snapshot_append_source(Some(&PromptSnapshot {
            append_system_prompt: Some(append),
            ..Default::default()
        }));
    assert_eq!(
        orch.effective_append_system_prompt().unwrap().string_at(""),
        Some("current explicit append")
    );
}

#[tokio::test]
async fn snapshot_restores_the_provider_cache_boundary_as_its_own_source_block() {
    let _env = ENV_LOCK.lock().unwrap_or_else(|error| error.into_inner());
    std::env::remove_var("CLAUDE_CODE_SIMPLE");

    lingxi_core::host::session_flags::set_system_prompt_snapshot(None);
    let orch = ConversationOrchestrator::new(
        OrchestratorConfig::default(),
        Arc::new(MockApiClient::new(Vec::new())),
        Arc::new(ToolRegistry::new()),
        noop_hook_executor(),
        Arc::new(NoOpPermissionGate),
        Arc::new(MockOutputStream::new()),
        Arc::new(StaticMemoryProvider::empty()),
        std::env::temp_dir(),
    );
    let marker = lingxi_llm_client::providers::anthropic::system_prompt::DYNAMIC_BOUNDARY;
    *orch
        .prompt_runtime
        .pending_prompt_source_vector
        .lock()
        .await = Some(vec!["shared".into(), marker.into(), "session".into()]);
    let provider_prompt =
        lingxi_llm_client::providers::anthropic::system_prompt::SystemPromptInput::source_vector(
            vec![
                lingxi_llm_client::providers::anthropic::system_prompt::PromptText::from_string(
                    "shared",
                ),
                lingxi_llm_client::providers::anthropic::system_prompt::PromptText::from_string(
                    marker,
                ),
                lingxi_llm_client::providers::anthropic::system_prompt::PromptText::from_string(
                    "session",
                ),
            ],
            Some(
                lingxi_llm_client::providers::anthropic::system_prompt::PromptText::from_string(
                    "live context",
                ),
            ),
            None,
        );
    orch.record_prompt_snapshot_if_needed(Some(&provider_prompt), &[])
        .await;
    let snapshot = orch
        .prompt_runtime
        .prompt_snapshot
        .lock()
        .await
        .clone()
        .unwrap();
    assert_eq!(
        snapshot.system_prompt,
        vec!["shared".to_owned(), marker.to_owned(), "session".to_owned()]
    );
    let persisted = serde_json::to_value(&snapshot).unwrap();
    assert_eq!(
        persisted["systemPrompt"],
        json!(["shared", marker, "session"])
    );
    assert!(persisted.get("sharedBoundary").is_none());
    let restored = crate::resume::prompt_snapshot_from_messages(&[attachment(json!({
        "type": "prompt_snapshot",
        "systemPrompt": snapshot.system_prompt,
    }))])
    .unwrap();
    assert_eq!(
        restored.system_prompt,
        vec!["shared".to_owned(), marker.to_owned(), "session".to_owned()]
    );
    let raw = orch.effective_system_prompt().await.unwrap();
    let provider = orch.provider_system_prompt().await.unwrap().display_text();
    assert!(raw.starts_with(&format!("shared\n\n{marker}\n\nsession")));
    assert!(provider.starts_with(&format!("shared\n\n{marker}\n\nsession")));
}

#[test]
fn prompt_snapshot_resume_uses_last_valid_attachment() {
    let valid = attachment(json!({
        "type": "prompt_snapshot",
        "systemPrompt": ["first static"],
        "tools": [{"name": "Read", "description": "v1"}],
    }));
    let invalid = attachment(json!({
        "type": "prompt_snapshot",
        "systemPrompt": [7],
    }));
    let snapshot = crate::resume::prompt_snapshot_from_messages(&[valid, invalid])
        .expect("the last valid snapshot should be recovered");
    assert_eq!(snapshot.system_prompt, vec!["first static"]);
    assert_eq!(snapshot.tools[0].name, "Read");
    assert_eq!(snapshot.tools[0].description.string_at(""), Some("v1"));
}

#[test]
fn sandbox_347_inline_shape_round_trips_without_storing_a_network_grant() {
    for enabled in [true, false] {
        let mut tool = wire_tool("Bash", "shell".into(), false);
        if enabled {
            tool.input_schema =
                Source::parse(r#"{"properties":{"allowed_domains":{"type":"array"}}}"#).unwrap();
        }
        let descriptions = super::super::prompt_impl::prompt_tool_descriptions(&[tool]);
        let message = attachment(json!({
            "type": "prompt_snapshot", "systemPrompt": ["frozen"], "tools":descriptions
        }));
        let restored = crate::resume::prompt_snapshot_from_messages(&[message]).unwrap();
        assert_eq!(restored.tools[0].sandbox_domains, Some(enabled));
    }
}

#[tokio::test]
async fn prompt_snapshot_appends_only_new_inline_tools_after_success() {
    let _env = ENV_LOCK.lock().unwrap_or_else(|error| error.into_inner());
    std::env::remove_var(branding::SIMPLE_ENV);
    let orch = ConversationOrchestrator::new(
        OrchestratorConfig::default(),
        Arc::new(MockApiClient::new(Vec::new())),
        Arc::new(ToolRegistry::new()),
        noop_hook_executor(),
        Arc::new(NoOpPermissionGate),
        Arc::new(MockOutputStream::new()),
        Arc::new(StaticMemoryProvider::empty()),
        std::env::temp_dir(),
    );
    *orch.prompt_runtime.prompt_snapshot.lock().await = Some(PromptSnapshot {
        prompt_policy: None,
        append_system_prompt: None,
        context_rendering: None,
        system_prompt: vec!["frozen".to_string()],
        system_prompt_utf16: Vec::new(),
        tools: vec![PromptToolDescription {
            sandbox_domains: None,
            name: "Read".to_string(),
            description: "frozen Read".into(),
        }],
    });
    orch.record_inline_prompt_tools_after_success(&[
        wire_tool("Read", "live Read".into(), false),
        wire_tool("Deferred", "not inline".into(), true),
        wire_tool("Write", "new Write".into(), false),
    ])
    .await;
    let snapshot = orch
        .prompt_runtime
        .prompt_snapshot
        .lock()
        .await
        .clone()
        .unwrap();
    assert_eq!(
        snapshot
            .tools
            .iter()
            .map(|tool| (tool.name.as_str(), tool.description.string_at("")))
            .collect::<Vec<_>>(),
        vec![("Read", Some("frozen Read")), ("Write", Some("new Write"))]
    );
}

#[tokio::test]
async fn resumed_session_without_snapshot_never_creates_one() {
    let _env = ENV_LOCK.lock().unwrap_or_else(|error| error.into_inner());
    std::env::remove_var(branding::SIMPLE_ENV);
    let orch = ConversationOrchestrator::new(
        OrchestratorConfig::default(),
        Arc::new(MockApiClient::new(Vec::new())),
        Arc::new(ToolRegistry::new()),
        noop_hook_executor(),
        Arc::new(NoOpPermissionGate),
        Arc::new(MockOutputStream::new()),
        Arc::new(StaticMemoryProvider::empty()),
        std::env::temp_dir(),
    );
    orch.prompt_runtime
        .prompt_snapshot_resume
        .store(true, std::sync::atomic::Ordering::Release);
    let rendered = orch.provider_system_prompt().await.unwrap();
    orch.record_prompt_snapshot_if_needed(Some(&rendered), &[])
        .await;
    assert!(orch.prompt_runtime.prompt_snapshot.lock().await.is_none());
}

/// Oracle `lje(e)`'s truth table. `explicit` is the `--system-prompt-snapshot`
/// choice, which is THREE-valued: absent defers to the disjuncts, `off`
/// overrules all of them, `on` forces the feature regardless of session kind.
#[test]
fn the_snapshot_gate_matches_the_oracle_truth_table() {
    use ConversationOrchestrator as O;
    // `if (e.systemPromptSnapshot === false) return false` comes FIRST, so an
    // explicit `off` beats every disjunct that would otherwise enable it.
    assert!(!O::snapshot_gate(Some(false), true, false));
    assert!(!O::snapshot_gate(Some(false), false, false));
    assert!(!O::snapshot_gate(Some(false), true, true));

    // An explicit `on` forces it even in simple mode.
    assert!(O::snapshot_gate(Some(true), false, true));

    // Absent: `SESSION_KIND === "bg" || !LINGXI_SIMPLE`.
    assert!(O::snapshot_gate(None, true, true), "bg wins over simple");
    assert!(
        !O::snapshot_gate(None, false, true),
        "simple alone disables"
    );
    assert!(
        O::snapshot_gate(None, false, false),
        "the DEFAULT is on: 2.1.270 has no rollout flag left to wait for"
    );
}

/// The regression this fixes: with no env set and no flag passed, the snapshot
/// must be ELIGIBLE. The port used to require `tengu_carved_slate` /
/// `CLAUDE_CODE_CARVED_SLATE`, a 2.1.252 rollout flag that no longer exists
/// anywhere in the 2.1.270 binary — so the whole recorded-prompt feature was
/// implemented, tested, restored on resume, and unreachable.
#[tokio::test]
async fn a_plain_session_records_its_prompt_without_any_env_opt_in() {
    let _env = ENV_LOCK.lock().unwrap_or_else(|error| error.into_inner());
    std::env::remove_var(branding::SIMPLE_ENV);
    std::env::remove_var("CLAUDE_CODE_CARVED_SLATE");
    std::env::remove_var("LINGXI_SESSION_KIND");
    lingxi_core::host::session_flags::set_system_prompt_snapshot(None);

    let orch = ConversationOrchestrator::new(
        OrchestratorConfig::default(),
        Arc::new(MockApiClient::new(Vec::new())),
        Arc::new(ToolRegistry::new()),
        noop_hook_executor(),
        Arc::new(NoOpPermissionGate),
        Arc::new(MockOutputStream::new()),
        Arc::new(StaticMemoryProvider::empty()),
        std::env::temp_dir(),
    );
    assert!(
        orch.prompt_snapshot_eligible(),
        "no env, no flag — 2.1.270 records by default"
    );
    let rendered = orch.provider_system_prompt().await.unwrap();
    orch.record_prompt_snapshot_if_needed(Some(&rendered), &[])
        .await;
    assert!(
        orch.prompt_runtime.prompt_snapshot.lock().await.is_some(),
        "an eligible session must actually record, not merely qualify"
    );
}

/// `--system-prompt-snapshot off` is the escape hatch the flag exists for:
/// "never record; the prompt is rendered fresh every request (for iterating on
/// prompt text)". It must beat the default that the test above pins.
#[tokio::test]
async fn the_off_flag_stops_recording_a_session_that_would_otherwise_record() {
    let _env = ENV_LOCK.lock().unwrap_or_else(|error| error.into_inner());
    std::env::remove_var(branding::SIMPLE_ENV);
    std::env::remove_var("LINGXI_SESSION_KIND");
    lingxi_core::host::session_flags::set_system_prompt_snapshot(Some(false));

    let orch = ConversationOrchestrator::new(
        OrchestratorConfig::default(),
        Arc::new(MockApiClient::new(Vec::new())),
        Arc::new(ToolRegistry::new()),
        noop_hook_executor(),
        Arc::new(NoOpPermissionGate),
        Arc::new(MockOutputStream::new()),
        Arc::new(StaticMemoryProvider::empty()),
        std::env::temp_dir(),
    );
    assert!(!orch.prompt_snapshot_eligible());
    let rendered = orch.provider_system_prompt().await.unwrap();
    orch.record_prompt_snapshot_if_needed(Some(&rendered), &[])
        .await;
    assert!(
        orch.prompt_runtime.prompt_snapshot.lock().await.is_none(),
        "`off` must mean no record at all"
    );
    lingxi_core::host::session_flags::set_system_prompt_snapshot(None);
}

#[tokio::test]
async fn prompt_snapshot_writer_rendering_survives_disk_cold_resume_and_actual_request() {
    use lingxi_core::host::instructions::InstructionRendering;
    use lingxi_core::host::FileSystem;
    use platform_posix::fs::PosixFileSystem;
    use session::jsonl::{reader::JsonlReader, writer::JsonlWriter};

    let _env = ENV_LOCK.lock().unwrap_or_else(|error| error.into_inner());
    struct RestoreSnapshotChoice(Option<bool>);
    impl Drop for RestoreSnapshotChoice {
        fn drop(&mut self) {
            lingxi_core::host::session_flags::set_system_prompt_snapshot(self.0);
            telemetry::test_clear_flag("tengu_foamy_spring");
        }
    }
    let _restore =
        RestoreSnapshotChoice(lingxi_core::host::session_flags::system_prompt_snapshot());
    lingxi_core::host::session_flags::set_system_prompt_snapshot(Some(true));
    telemetry::test_set_flag("tengu_foamy_spring", true);

    let append_units = "managed helper append".encode_utf16().collect::<Vec<_>>();
    let append_source =
        Source::root_string("managed helper append".to_owned(), append_units.clone()).unwrap();

    let response = || {
        crate::test_support::mock_message_response(
            vec![llm_runtime::ContentBlock::Text {
                text: "answer".into(),
                cache_control: None,
                citations: None,
            }],
            Some("end_turn"),
        )
    };
    for rendering in [
        InstructionRendering::Inline,
        InstructionRendering::Announced,
    ] {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path().join("project");
        tokio::fs::create_dir_all(&cwd).await.unwrap();
        let cwd_string = cwd.to_string_lossy().into_owned();
        let home = dir.path().join("home");
        let fs: Arc<dyn FileSystem> = Arc::new(PosixFileSystem::new(dir.path().to_owned()));
        let warm_api = Arc::new(MockApiClient::new(vec![response()]));
        let warm = ConversationOrchestrator::new(
            OrchestratorConfig {
                context_rendering: rendering,
                append_system_prompt: Some(append_source.clone()),
                ..OrchestratorConfig::default()
            },
            warm_api.clone(),
            Arc::new(ToolRegistry::new()),
            noop_hook_executor(),
            Arc::new(NoOpPermissionGate),
            Arc::new(MockOutputStream::new()),
            Arc::new(StaticMemoryProvider::empty()),
            cwd.clone(),
        )
        .with_config_home(home.clone());
        let session_id = warm.session.lock().await.session_id;
        let path =
            session::jsonl::session_path(&home, &cwd_string, &session_id.as_uuid().to_string());
        let authority = home.join("writer-authority");
        std::fs::create_dir_all(&authority).unwrap();
        let writer = JsonlWriter::new(path.clone(), fs.clone()).with_durable_lock(Arc::new(
            session::jsonl::DurableTranscriptWriter::open(authority).unwrap(),
        ));
        writer
            .activate_session_target(session_id, path.clone(), cwd.clone())
            .unwrap();
        let warm = warm.with_jsonl_writer(Arc::new(writer));
        warm.initialize_conversation_mode().await.unwrap();
        warm.run_turn("warm prompt").await.unwrap();
        let warm_requests = warm_api.captured_requests().await;
        assert_eq!(warm_requests.len(), 1);
        assert_recorded_host_branding_role(&warm_requests[0]);
        assert_appended_source_occurs_once(&warm_requests[0], &append_units);
        // Exercise the same writer a second time through the successful inline
        // tool update path; both persisted versions must retain the hint.
        warm.record_inline_prompt_tools_after_success(&[wire_tool(
            "LateInline",
            "new inline description".into(),
            false,
        )])
        .await;
        let expected_snapshot = warm
            .prompt_runtime
            .prompt_snapshot
            .lock()
            .await
            .clone()
            .unwrap();
        assert_eq!(
            expected_snapshot
                .system_prompt
                .iter()
                .filter(|section| section.as_str() == "managed helper append")
                .count(),
            1,
            "the persisted source vector must include the append exactly once"
        );
        assert_eq!(expected_snapshot.context_rendering, Some(rendering));
        drop(warm);

        let rows = JsonlReader::new(path, fs.clone()).read_all().await.unwrap();
        let snapshots = rows
            .iter()
            .filter_map(|row| row.attachment_projection.clone())
            .filter(|payload| payload.string_at("/type") == Some("prompt_snapshot"))
            .collect::<Vec<_>>();
        assert_eq!(snapshots.len(), 2);
        for payload in snapshots {
            assert_eq!(
                payload.string_units("/appendSystemPrompt"),
                Some(append_units.clone())
            );
            assert_eq!(
                payload.string_at("/contextRendering"),
                Some(match rendering {
                    InstructionRendering::Inline => "inline",
                    InstructionRendering::Announced => "announced",
                })
            );
            assert!(!payload.contains_property("hostBrandingIdentity"));
            assert!(!payload.contains_property("brandingIdentity"));
            assert!(!payload.contains_property("systemPromptUtf16"));
        }

        let cold_marker = "policy loaded only after cold resume";
        let cold_api = Arc::new(MockApiClient::new(vec![response()]));
        let cold = ConversationOrchestrator::with_resume(
            OrchestratorConfig::default(),
            session_id.as_uuid(),
            home,
            cwd_string,
            fs,
            cold_api.clone(),
            Arc::new(ToolRegistry::new()),
            noop_hook_executor(),
            Arc::new(NoOpPermissionGate),
            Arc::new(MockOutputStream::new()),
            Arc::new(StaticMemoryProvider::with_files(vec![
                crate::prompt::MemoryFile {
                    source_content: None,
                    parent: None,
                    path: cwd.join(branding::MEMORY_FILE),
                    body: cold_marker.into(),
                    raw_content: cold_marker.into(),
                    is_local_override: false,
                    tier: memory::lingxi_md::LingxiMdTier::Project,
                    globs: None,
                    content_differs_from_disk: false,
                },
            ])),
            cwd,
            None,
        )
        .await
        .unwrap();
        assert_eq!(
            *cold.prompt_runtime.context_rendering_hint.lock().await,
            Some(rendering),
            "the disk loader must recover the real writer's hint"
        );
        let cold_snapshot = cold
            .prompt_runtime
            .prompt_snapshot
            .lock()
            .await
            .clone()
            .expect("the Native prompt snapshot is restored");
        assert_eq!(cold_snapshot.system_prompt, expected_snapshot.system_prompt);
        assert_eq!(cold_snapshot.tools, expected_snapshot.tools);
        assert_eq!(
            cold_snapshot.append_system_prompt,
            Some(append_source.clone()),
            "cold resume must retain the source without repeating startup configuration"
        );
        assert_eq!(
            cold_snapshot.context_rendering,
            expected_snapshot.context_rendering
        );
        assert!(expected_snapshot
            .system_prompt_utf16
            .iter()
            .all(Option::is_none));
        assert_eq!(
            cold_snapshot.system_prompt_utf16,
            vec![None; cold_snapshot.system_prompt.len()],
            "valid strings use parallel empty slots only in memory"
        );
        assert_eq!(cold.current_context_rendering().await, rendering);
        if rendering == InstructionRendering::Inline {
            cold.prompt_runtime
                .prompt_snapshot
                .lock()
                .await
                .as_mut()
                .unwrap()
                .prompt_policy
                .as_mut()
                .unwrap()
                .bundle_version
                .push_str("-old");
        }
        cold.run_turn("cold prompt").await.unwrap();
        let cold_requests = cold_api.captured_requests().await;
        assert_eq!(cold_requests.len(), 1);
        assert_recorded_host_branding_role(&cold_requests[0]);
        assert_appended_source_occurs_once(&cold_requests[0], &append_units);
        let captured = cold_api.captured_msgs().await;
        assert_eq!(captured.len(), 1);
        let policy_messages = captured[0]
            .iter()
            .filter_map(|message| match message {
                ConversationMessage::User { content, .. } => Some((
                    message.id(),
                    content
                        .iter()
                        .filter_map(lingxi_core::types::ContentBlock::visible_text)
                        .collect::<Vec<_>>()
                        .join("\n"),
                )),
                _ => None,
            })
            .filter(|(_, text)| text.contains(cold_marker))
            .collect::<Vec<_>>();
        assert_eq!(policy_messages.len(), 1);
        match rendering {
            InstructionRendering::Inline => assert!(policy_messages[0].1.contains(
                "As you answer the user's questions, you can use the following context:"
            )),
            InstructionRendering::Announced => {
                let raw_attachment = cold
                    .transcript
                    .model_reminder_attachments
                    .lock()
                    .unwrap_or_else(|error| error.into_inner())
                    .get(&policy_messages[0].0)
                    .cloned()
                    .expect("announced policy retains its typed attachment");
                assert_eq!(raw_attachment.string_at("/type"), Some("instructions"));

                let expected_units = policy_messages[0].1.encode_utf16().collect::<Vec<_>>();
                let rendered =
                    lingxi_core::host::instruction_announcements::render_instruction_attachment(
                        &raw_attachment,
                    )
                    .expect("the fixture's instruction attachment renders");
                assert_eq!(rendered.string_units(""), Some(expected_units));
                assert!(!policy_messages[0]
                    .1
                    .contains("As you answer the user's questions"));
            }
        }
    }
}

#[tokio::test]
async fn prompt_snapshot_writer_omits_absent_rendering_on_legacy_tool_update() {
    use lingxi_core::host::FileSystem;
    use platform_posix::fs::PosixFileSystem;
    use session::jsonl::{reader::JsonlReader, writer::JsonlWriter};

    let _env = ENV_LOCK.lock().unwrap_or_else(|error| error.into_inner());
    struct RestoreSnapshotChoice(Option<bool>);
    impl Drop for RestoreSnapshotChoice {
        fn drop(&mut self) {
            lingxi_core::host::session_flags::set_system_prompt_snapshot(self.0);
        }
    }
    let _restore =
        RestoreSnapshotChoice(lingxi_core::host::session_flags::system_prompt_snapshot());
    lingxi_core::host::session_flags::set_system_prompt_snapshot(Some(true));
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("legacy.jsonl");
    let fs: Arc<dyn FileSystem> = Arc::new(PosixFileSystem::new(dir.path().to_owned()));
    let orch = ConversationOrchestrator::new(
        OrchestratorConfig::default(),
        Arc::new(MockApiClient::new(Vec::new())),
        Arc::new(ToolRegistry::new()),
        noop_hook_executor(),
        Arc::new(NoOpPermissionGate),
        Arc::new(MockOutputStream::new()),
        Arc::new(StaticMemoryProvider::empty()),
        dir.path().to_owned(),
    )
    .with_jsonl_writer(Arc::new(JsonlWriter::new(path.clone(), fs.clone())));
    *orch.prompt_runtime.prompt_snapshot.lock().await = Some(PromptSnapshot {
        prompt_policy: None,
        append_system_prompt: None,
        system_prompt: vec!["legacy static prefix".into()],
        system_prompt_utf16: Vec::new(),
        tools: Vec::new(),
        context_rendering: None,
    });
    orch.record_inline_prompt_tools_after_success(&[wire_tool(
        "Read",
        "new inline description".into(),
        false,
    )])
    .await;
    let rows = JsonlReader::new(path, fs).read_all().await.unwrap();
    let payload = rows
        .iter()
        .filter_map(|row| row.attachment_projection.clone())
        .find(|payload| payload.string_at("/type") == Some("prompt_snapshot"))
        .unwrap();
    assert!(!payload.contains_property("contextRendering"));
    assert_eq!(
        payload.string_at("/systemPrompt/0"),
        Some("legacy static prefix")
    );
    assert_eq!(payload.string_at("/tools/0/name"), Some("Read"));
}

#[tokio::test]
async fn provider_prompt_keeps_live_git_context_after_app_agent_profile() {
    let _env = ENV_LOCK.lock().unwrap_or_else(|error| error.into_inner());
    struct RestoreSnapshotChoice(Option<bool>);
    impl Drop for RestoreSnapshotChoice {
        fn drop(&mut self) {
            lingxi_core::host::session_flags::set_system_prompt_snapshot(self.0);
        }
    }
    let _restore =
        RestoreSnapshotChoice(lingxi_core::host::session_flags::system_prompt_snapshot());
    std::env::remove_var("CLAUDE_CODE_SIMPLE");

    std::env::remove_var("LINGXI_SESSION_KIND");
    lingxi_core::host::session_flags::set_system_prompt_snapshot(None);

    let repo = tempfile::tempdir().unwrap();
    let git = |args: &[&str]| {
        std::process::Command::new("git")
            .args(args)
            .current_dir(repo.path())
            .status()
            .expect("git is available")
            .success()
    };
    assert!(git(&["init", "-q"]));
    assert!(git(&["config", "user.name", "Prompt Snapshot Test"]));
    assert!(git(&[
        "config",
        "user.email",
        "prompt-snapshot@example.invalid"
    ]));
    assert!(git(&["config", "commit.gpgsign", "false"]));
    std::fs::write(repo.path().join("tracked.txt"), "before").unwrap();
    assert!(git(&["add", "tracked.txt"]));
    assert!(git(&["commit", "-q", "-m", "seed"]));
    std::fs::write(repo.path().join("tracked.txt"), "live git context marker").unwrap();

    let cwd = repo.path().to_path_buf();
    let orch = ConversationOrchestrator::new(
        OrchestratorConfig {
            context_rendering: lingxi_core::host::instructions::InstructionRendering::Inline,
            ..OrchestratorConfig::default()
        },
        Arc::new(MockApiClient::new(Vec::new())),
        Arc::new(ToolRegistry::new()),
        noop_hook_executor(),
        Arc::new(NoOpPermissionGate),
        Arc::new(MockOutputStream::new()),
        Arc::new(StaticMemoryProvider::empty()),
        cwd.clone(),
    )
    .with_session_cwd(tool_api::SessionCwd::new(cwd, Vec::new()));
    orch.set_app_agent_prompt_profile(1, "APP_PROFILE_MARKER".to_owned())
        .unwrap();

    let provider_prompt = orch.provider_system_prompt().await.unwrap().display_text();
    let profile_at = provider_prompt
        .find("APP_PROFILE_MARKER")
        .expect("app profile remains in the provider prompt");
    let git_at = provider_prompt
        .find("gitStatus: This is the git status at the start of the conversation.")
        .expect("live git context remains in the provider prompt");
    assert!(
        profile_at < git_at,
        "dynamic systemContext must follow the full static source vector"
    );
    assert!(provider_prompt.contains("M tracked.txt"));
}

#[tokio::test]
async fn prompt_snapshot_keeps_raw_utf16_on_disk_but_cold_domain_uses_native_display() {
    use lingxi_core::host::FileSystem;
    use platform_posix::fs::PosixFileSystem;
    use session::jsonl::{exact_json, reader::JsonlReader, writer::JsonlWriter};

    let _env = ENV_LOCK.lock().unwrap_or_else(|error| error.into_inner());
    struct RestoreSnapshotChoice(Option<bool>);
    impl Drop for RestoreSnapshotChoice {
        fn drop(&mut self) {
            lingxi_core::host::session_flags::set_system_prompt_snapshot(self.0);
            telemetry::test_clear_flag("tengu_foamy_spring");
        }
    }
    let _restore =
        RestoreSnapshotChoice(lingxi_core::host::session_flags::system_prompt_snapshot());
    lingxi_core::host::session_flags::set_system_prompt_snapshot(Some(true));
    telemetry::test_set_flag("tengu_foamy_spring", true);

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("prompt-utf16.jsonl");
    let fs: Arc<dyn FileSystem> = Arc::new(PosixFileSystem::new(dir.path().to_owned()));
    let mut tools = ToolRegistry::new();
    tools.register_builtin(Arc::new(PromptSnapshotReadTool));
    let orch = ConversationOrchestrator::new(
        OrchestratorConfig::default(),
        Arc::new(MockApiClient::new(Vec::new())),
        Arc::new(tools),
        noop_hook_executor(),
        Arc::new(NoOpPermissionGate),
        Arc::new(MockOutputStream::new()),
        Arc::new(StaticMemoryProvider::empty()),
        dir.path().to_owned(),
    )
    .with_jsonl_writer(Arc::new(JsonlWriter::new(path.clone(), fs.clone())));
    let units = vec![0xd800, 0x03a9, 0xdc00];
    let tool_units = vec![b'R' as u16, 0xd800, 0x03a9, 0xdc00];

    let prompt_text =
        lingxi_llm_client::providers::anthropic::system_prompt::PromptText::from_utf16(
            units.clone(),
        );
    *orch
        .prompt_runtime
        .pending_prompt_source_vector
        .lock()
        .await = Some(vec![prompt_text.clone()]);
    let input =
        lingxi_llm_client::providers::anthropic::system_prompt::SystemPromptInput::source_vector(
            vec![prompt_text],
            None,
            None,
        );
    let tool_description = lingxi_core::types::utf16_json::Utf16JsonProjection::root_string(
        String::from_utf16_lossy(&tool_units),
        tool_units.clone(),
    )
    .unwrap();
    orch.record_prompt_snapshot_if_needed(
        Some(&input),
        &[wire_tool("Read", tool_description, false)],
    )
    .await;

    let raw = tokio::fs::read_to_string(&path).await.unwrap();
    assert!(
        raw.contains("\\ud800"),
        "raw JSONL must retain the lone high surrogate"
    );
    assert!(
        raw.contains("\\udc00"),
        "raw JSONL must retain the lone low surrogate"
    );
    assert!(
        !raw.contains("lingxi_exact_json_utf16"),
        "private data must not leak on disk"
    );

    let rows = JsonlReader::new(path, fs).read_all().await.unwrap();
    let snapshot_row = rows
        .iter()
        .find(|row| {
            row.attachment_projection
                .as_ref()
                .is_some_and(|payload| payload.string_at("/type") == Some("prompt_snapshot"))
        })
        .unwrap();
    let attachment = snapshot_row.attachment_projection.as_ref().unwrap();
    assert_eq!(attachment.string_at("/systemPrompt/0"), Some("�Ω�"));

    assert_eq!(
        exact_json::message_utf16_overrides(snapshot_row)["/attachment/systemPrompt/0"],
        units
    );
    let cold = crate::resume::prompt_snapshot_from_messages(&rows).unwrap();
    assert_eq!(cold.system_prompt, vec!["�Ω�"]);
    assert_eq!(cold.system_prompt_utf16, vec![Some(units.clone())]);
    assert_eq!(cold.tools.len(), 1);
    assert_eq!(
        cold.tools[0].description.string_units(""),
        Some(tool_units.clone())
    );

    *orch.prompt_runtime.prompt_snapshot.lock().await = Some(cold);
    let (next_wire, _) = orch.build_wire_tools().await.unwrap();
    let declarations = llm_runtime::convert::to_tool_declarations(next_wire).unwrap();
    assert_eq!(
        declarations[0]
            .description
            .root_string_code_units()
            .unwrap(),
        tool_units,
        "the resumed snapshot description must reach the next typed SDK request exactly"
    );
}

#[tokio::test]
async fn app_agent_profile_updates_and_clear_preserve_the_frozen_request_base() {
    let _env = ENV_LOCK.lock().unwrap_or_else(|error| error.into_inner());
    struct RestoreSnapshotChoice(Option<bool>);
    impl Drop for RestoreSnapshotChoice {
        fn drop(&mut self) {
            lingxi_core::host::session_flags::set_system_prompt_snapshot(self.0);
        }
    }
    let _restore =
        RestoreSnapshotChoice(lingxi_core::host::session_flags::system_prompt_snapshot());
    lingxi_core::host::session_flags::set_system_prompt_snapshot(Some(true));

    for attach_before_first_request in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let append = Source::parse(r#""APPEND_AFTER_PROFILE\ud800""#).unwrap();
        let append_units = append.string_units("").unwrap();
        let response = || {
            crate::test_support::mock_message_response(
                vec![llm_runtime::ContentBlock::Text {
                    text: "answer".into(),
                    cache_control: None,
                    citations: None,
                }],
                Some("end_turn"),
            )
        };
        let api = Arc::new(MockApiClient::new((0..4).map(|_| response()).collect()));
        let orch = ConversationOrchestrator::new(
            OrchestratorConfig {
                append_system_prompt: Some(append),
                ..OrchestratorConfig::default()
            },
            api.clone(),
            Arc::new(ToolRegistry::new()),
            noop_hook_executor(),
            Arc::new(NoOpPermissionGate),
            Arc::new(MockOutputStream::new()),
            Arc::new(StaticMemoryProvider::empty()),
            dir.path().to_path_buf(),
        );
        if attach_before_first_request {
            orch.set_app_agent_prompt_profile(1, "APP_REVISION_ONE".into())
                .unwrap();
        }
        orch.run_turn("first request").await.unwrap();
        let frozen_base = orch
            .prompt_runtime
            .prompt_snapshot
            .lock()
            .await
            .clone()
            .unwrap();
        assert!(!frozen_base
            .system_prompt
            .iter()
            .any(|text| text.contains("App Agent Profile")));
        assert_eq!(
            frozen_base.system_prompt_utf16.last(),
            Some(&Some(append_units.clone()))
        );

        if !attach_before_first_request {
            orch.set_app_agent_prompt_profile(1, "APP_REVISION_ONE".into())
                .unwrap();
            orch.run_turn("attach after the first successful request")
                .await
                .unwrap();
        }
        let owned_prompt = orch.provider_system_prompt().await.unwrap();
        let owned_source = ConversationOrchestrator::system_prompt_source_text(&owned_prompt);
        assert!(owned_prompt.display_text().contains("APP_REVISION_ONE"));

        orch.set_app_agent_prompt_profile(2, "APP_REVISION_TWO".into())
            .unwrap();
        orch.run_turn("updated revision").await.unwrap();
        assert_eq!(
            ConversationOrchestrator::system_prompt_source_text(&owned_prompt),
            owned_source,
            "an already-built request owns its original profile revision"
        );
        assert!(owned_prompt.display_text().contains("APP_REVISION_ONE"));
        assert!(!owned_prompt.display_text().contains("APP_REVISION_TWO"));
        orch.clear_app_agent_prompt_profile().unwrap();
        orch.run_turn("ordinary conversation again").await.unwrap();

        let sent = api.captured_systems().await;
        let profile_one_index = usize::from(!attach_before_first_request);
        assert!(sent[profile_one_index]
            .as_deref()
            .unwrap()
            .contains("APP_REVISION_ONE"));
        let updated = sent[sent.len() - 2].as_deref().unwrap();
        assert!(updated.contains("Revision: 2\nAPP_REVISION_TWO"));
        assert!(!updated.contains("APP_REVISION_ONE"));
        assert!(
            updated.find("APP_REVISION_TWO").unwrap()
                < updated.find("APPEND_AFTER_PROFILE").unwrap()
        );
        assert!(!sent
            .last()
            .unwrap()
            .as_deref()
            .unwrap()
            .contains("App Agent Profile"));
        if !attach_before_first_request {
            assert!(!sent[0].as_deref().unwrap().contains("App Agent Profile"));
        }
        for request in api.captured_requests().await {
            assert_appended_source_occurs_once(&request, &append_units);
        }
        assert_eq!(
            *orch.prompt_runtime.prompt_snapshot.lock().await,
            Some(frozen_base),
            "profile changes must not rebuild or mutate unrelated frozen base members"
        );
    }
}
