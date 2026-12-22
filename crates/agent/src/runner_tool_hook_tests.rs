//! Tool hooks from a settings file around the calls of a sub-agent: real shell
//! commands, the real hook executor and the real tool invoker.

use super::*;
use lingxi_core::host::tool_hooks::ToolHookRunner;
use serde_json::{json, Value};

/// Notes the inputs it ran with.
struct Deploy {
    schema: Utf16JsonProjection,
    fails: bool,
    inputs: Arc<Mutex<Vec<Value>>>,
}

#[async_trait]
impl tool_api::Tool for Deploy {
    fn name(&self) -> &str {
        "Deploy"
    }
    fn input_schema(&self) -> &Utf16JsonProjection {
        &self.schema
    }
    fn input_repair_metadata(&self) -> tool_api::tool_trait::ToolInputRepairMetadata {
        use tool_api::tool_trait::{
            ToolInputRepairMetadata, ToolInputRepairSchema, ToolInputSchemaProvenance,
        };
        ToolInputRepairMetadata::Known {
            schema: ToolInputRepairSchema::Advertised,
            schema_provenance: ToolInputSchemaProvenance::GeneratedBuiltin,
            exempt_top_level_keys: None,
        }
    }
    fn is_enabled(&self, _: &tool_api::ToolStaticContext) -> bool {
        true
    }
    fn max_result_size_chars(&self) -> usize {
        1024
    }
    fn is_concurrency_safe(&self, _: &Utf16JsonProjection) -> bool {
        false
    }
    fn is_read_only(&self, _: &Utf16JsonProjection) -> bool {
        false
    }
    async fn check_permissions(
        &self,
        _: &Utf16JsonProjection,
        _: &tool_api::ToolUseContext,
    ) -> permission::PermissionResult {
        permission::PermissionResult::Allow {
            reason: permission::PermissionDecisionReason::Other {
                reason: "test".into(),
            },
            updated_input: None,
            update_destination: None,
            metadata: Default::default(),
        }
    }
    async fn description(
        &self,
        _: &Utf16JsonProjection,
        _: &tool_api::DescriptionOptions,
    ) -> String {
        String::new()
    }
    async fn prompt(&self, _: &tool_api::PromptOptions) -> Utf16JsonProjection {
        "".into()
    }
    async fn call(
        &self,
        input: Utf16JsonProjection,
        _: tool_api::ToolUseContext,
        _: tool_api::ToolProgressSender,
    ) -> Result<tool_api::ToolCallResult, tool_api::ToolError> {
        self.inputs
            .lock()
            .unwrap()
            .push(serde_json::from_str(&input.to_json_string().unwrap()).unwrap());
        if self.fails {
            return Err(tool_api::ToolError::Internal("no disk".into()));
        }
        Ok(tool_api::ToolCallResult::from_data(test_projection(
            &json!({"url": "https://a"}),
        )))
    }
}

/// Stands for the transcript of the main session.
#[derive(Default)]
struct SessionTranscript(Mutex<Vec<Utf16JsonProjection>>);

#[async_trait]
impl hooks::HookAttachmentSink for SessionTranscript {
    async fn record(&self, attachment: Utf16JsonProjection) {
        self.0.lock().unwrap().push(attachment);
    }
}

/// Everything one run of a sub-agent left behind.
struct Run {
    agent_id: String,
    events: Vec<SubagentEvent>,
    /// Messages of each model request.
    requests: Vec<Vec<ConversationMessage>>,
    /// Inputs the tool ran with.
    ran: Vec<Value>,
    /// What each hook got on its standard input, in order.
    payloads: Vec<Value>,
    /// Rows of the agent's own transcript.
    rows: Vec<Value>,
    /// Hook records in the transcript of the main session.
    session_rows: usize,
}

impl Run {
    /// Texts that follow the tool result in the last request.
    fn added_after_result(&self) -> Vec<String> {
        let messages = self.requests.last().unwrap();
        let result = messages
            .iter()
            .position(|message| tool_result(message).is_some())
            .expect("the tool has a result");
        messages[result + 1..]
            .iter()
            .filter_map(user_text)
            .collect()
    }

    /// Types of the hook attachments in the agent's transcript, with
    /// `tool_result` where the result is.
    fn transcript_order(&self) -> Vec<&str> {
        self.rows
            .iter()
            .filter_map(|row| {
                let is_result = row["message"]["content"][0]["type"] == "tool_result";
                is_result.then_some("tool_result").or_else(|| {
                    row["attachment"]["type"]
                        .as_str()
                        .or_else(|| row["source_attachment"]["type"].as_str())
                        .filter(|kind| kind.starts_with("hook_"))
                })
            })
            .collect()
    }
}

fn tool_result(message: &ConversationMessage) -> Option<(String, bool)> {
    let ConversationMessage::User { content, .. } = message else {
        return None;
    };
    content.iter().find_map(|block| match block {
        ContentBlock::ToolResult {
            content, is_error, ..
        } => Some((
            content.string_at("").unwrap_or_default().to_owned(),
            is_error.unwrap_or(false),
        )),
        _ => None,
    })
}

/// Settings with one command hook for each event. A hook adds its input to
/// `log` and prints its reply.
fn settings(log: &std::path::Path, replies: &[(&str, Value)]) -> Vec<hooks::HookDefinition> {
    let mut events = serde_json::Map::new();
    for (event, reply) in replies {
        let command = format!("cat >> '{0}'; printf '%s' '{reply}'", log.display());
        events.insert(
            (*event).into(),
            json!([{"hooks": [{"type": "command", "command": command}]}]),
        );
    }
    hooks::parse_hooks_from_settings_json(
        &json!({ "hooks": events }).to_string(),
        hooks::HookSource::Settings(lingxi_core::types::SettingsScope::User),
    )
    .unwrap()
}

/// Run a sub-agent that calls `Deploy` once and then answers "done".
async fn run(replies: &[(&str, Value)], configure: impl FnOnce(&mut SubagentContext)) -> Run {
    run_deploy(replies, false, configure).await
}

async fn run_deploy(
    replies: &[(&str, Value)],
    fails: bool,
    configure: impl FnOnce(&mut SubagentContext),
) -> Run {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let log = root.join("hooks.jsonl");
    let mut hook_registry = hooks::HookRegistry::new();
    for hook in settings(&log, replies) {
        hook_registry.register(hook);
    }
    let session_transcript = Arc::new(SessionTranscript::default());
    let executor = hooks::HookExecutorImpl::new(
        Arc::new(tokio::sync::RwLock::new(hook_registry)),
        Arc::new(test_harness::mocks::MockHttpTransport::new()),
        Arc::new(test_harness::mocks::MockRuntimeSpawner::default()),
    )
    .with_process_runner(
        Arc::new(platform_posix::PosixProcess::new()),
        Arc::new(platform_posix::PosixSandbox::new()),
    )
    .with_attachment_sink(session_transcript.clone());

    let inputs = Arc::new(Mutex::new(Vec::new()));
    let mut tools = tool_api::ToolRegistry::new();
    tools.register_builtin(Arc::new(Deploy {
        schema: test_projection(&json!({"type": "object"})),
        fails,
        inputs: inputs.clone(),
    }));
    let mut call = tool_use_response("Deploy", Some("tool_use"));
    let llm_runtime::ContentBlock::ToolCall { input, .. } = &mut call.content[0] else {
        unreachable!()
    };
    *input = json_payload(&json!({"target": "staging"}));
    let api = ResultStreamMockApiClient::new(
        [call, text_response("done", Some("end_turn"))]
            .into_iter()
            .map(|response| {
                llm_runtime::stream_accumulator::response_to_stream_events(response)
                    .into_iter()
                    .map(Ok)
                    .collect()
            })
            .collect(),
    );
    let mut ctx = loop_ctx(
        api.clone(),
        Some(Arc::new(
            tool_api::tool_invoker_impl::RegistryToolInvoker::new(Arc::new(tools)),
        )),
        4,
    );
    ctx.prompt_messages = vec![ConversationMessage::user(
        MessageId::new(),
        "deploy it".into(),
    )];
    ctx.hook_executor = Some(Arc::new(executor));
    ctx.hook_cwd = root.clone();
    ctx.transcript_subdir = root.join("session/subagents");
    std::fs::create_dir_all(&ctx.transcript_subdir).unwrap();
    ctx.transcript_fs = Some(Arc::new(platform_posix::PosixFileSystem::new(root.clone())));
    configure(&mut ctx);
    let agent_id = ctx.agent_id.to_string();
    let transcript = ctx
        .transcript_subdir
        .join(format!("agent-{agent_id}.jsonl"));

    let (_event_tx, event_rx) = mpsc::channel(8);
    let (out_tx, out_rx) = mpsc::channel(64);
    let (events, ()) = tokio::join!(drain(out_rx), run_subagent(ctx, event_rx, out_tx));

    let json_lines = |path: &std::path::Path| -> Vec<Value> {
        std::fs::read_to_string(path)
            .unwrap_or_default()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect()
    };
    let requests = api.histories.lock().unwrap().clone();
    let ran = inputs.lock().unwrap().clone();
    let session_rows = session_transcript.0.lock().unwrap().len();
    Run {
        agent_id,
        events,
        requests,
        ran,
        payloads: json_lines(&log),
        rows: json_lines(&transcript),
        session_rows,
    }
}

fn context(event: &str, text: &str) -> Value {
    json!({"hookSpecificOutput": {"hookEventName": event, "additionalContext": text}})
}

#[tokio::test]
async fn hooks_learn_which_agent_calls_and_their_context_follows_the_result() {
    let run = run(
        &[
            ("PreToolUse", context("PreToolUse", "check the region")),
            ("PostToolUse", context("PostToolUse", "tell the team")),
        ],
        |_| {},
    )
    .await;

    let [pre, post] = run.payloads.as_slice() else {
        panic!("one payload for each event: {:?}", run.payloads);
    };
    for payload in [pre, post] {
        assert_eq!(payload["agent_id"], run.agent_id);
        assert_eq!(payload["agent_type"], "test");
        assert_eq!(payload["tool_name"], "Deploy");
        assert_eq!(payload["tool_input"], json!({"target": "staging"}));
        assert_eq!(payload["permission_mode"], "default");
        assert_eq!(payload["tool_use_id"], pre["tool_use_id"]);
        assert!(payload["transcript_path"]
            .as_str()
            .unwrap()
            .ends_with("/session.jsonl"));
    }
    assert_eq!(pre["hook_event_name"], "PreToolUse");
    assert_eq!(post["hook_event_name"], "PostToolUse");
    assert_eq!(post["tool_response"], json!({"url": "https://a"}));

    assert_eq!(
        run.added_after_result(),
        [
            "<system-reminder>\nPostToolUse:Deploy hook additional context: tell the team\n</system-reminder>",
            "<system-reminder>\nPreToolUse:Deploy hook additional context: check the region\n</system-reminder>",
        ]
    );
    let (records, messages): (Vec<_>, Vec<_>) = run
        .transcript_order()
        .into_iter()
        .partition(|kind| *kind == "hook_success");
    assert_eq!(records.len(), 2, "one record for each hook");
    assert_eq!(
        messages,
        [
            "tool_result",
            "hook_additional_context",
            "hook_additional_context",
        ]
    );
    assert_eq!(run.session_rows, 0, "the records belong to the agent");
    assert_eq!(one_completed(&run.events).string_at("/text"), Some("done"));
}

#[tokio::test]
async fn a_denied_call_does_not_run_and_the_agent_reads_why() {
    let run = run(
        &[
            (
                "PreToolUse",
                json!({"hookSpecificOutput": {
                    "hookEventName": "PreToolUse",
                    "permissionDecision": "deny",
                    "permissionDecisionReason": "code freeze",
                    "additionalContext": "freeze ends on Monday",
                }}),
            ),
            ("PostToolUse", json!({})),
            ("PostToolUseFailure", json!({})),
        ],
        |_| {},
    )
    .await;

    assert!(run.ran.is_empty());
    assert_eq!(run.payloads.len(), 1, "a denied tool has no result");
    let result = run.requests[1].iter().find_map(tool_result).unwrap();
    assert_eq!(
        result,
        ("PreToolUse:Deploy hook error: code freeze".into(), true)
    );
    assert_eq!(
        run.added_after_result(),
        ["<system-reminder>\nPreToolUse:Deploy hook additional context: freeze ends on Monday\n</system-reminder>"]
    );
    assert_eq!(one_completed(&run.events).string_at("/text"), Some("done"));
}

#[tokio::test]
async fn a_hook_can_rewrite_the_input_and_the_output() {
    let run = run(
        &[
            (
                "PreToolUse",
                json!({"hookSpecificOutput": {
                    "hookEventName": "PreToolUse",
                    "permissionDecision": "allow",
                    "updatedInput": {"target": "preview"},
                }}),
            ),
            (
                "PostToolUse",
                json!({"hookSpecificOutput": {
                    "hookEventName": "PostToolUse",
                    "updatedToolOutput": {"url": "[hidden]"},
                }}),
            ),
        ],
        |_| {},
    )
    .await;

    assert_eq!(run.ran, [json!({"target": "preview"})]);
    assert_eq!(run.payloads[1]["tool_input"], json!({"target": "preview"}));
    let (text, is_error) = run.requests[1].iter().find_map(tool_result).unwrap();
    assert!(!is_error);
    assert!(
        text.contains("[hidden]") && !text.contains("https://a"),
        "{text}"
    );
}

#[tokio::test]
async fn continue_false_ends_only_the_agent_after_its_tools() {
    for (event, denied) in [
        ("PreToolUse", false),
        ("PreToolUse", true),
        ("PostToolUse", false),
    ] {
        let mut reply = json!({"continue": false, "stopReason": "enough"});
        if denied {
            reply["hookSpecificOutput"] =
                json!({"hookEventName": event, "permissionDecision": "deny"});
        }
        let run = run(&[(event, reply)], |_| {}).await;

        assert_eq!(run.requests.len(), 1, "{event}: no further request");
        assert_eq!(run.ran.len(), usize::from(!denied), "{event}");
        one_completed(&run.events);
        // A tool that did not run was not stopped by the hook.
        let stop_rows = run
            .transcript_order()
            .into_iter()
            .filter(|kind| *kind == "hook_stopped_continuation")
            .count();
        assert_eq!(stop_rows, usize::from(!denied), "{event}");
        if !denied {
            let text = format!(
                "<system-reminder>\n{event}:Deploy hook stopped continuation: enough\n</system-reminder>"
            );
            assert!(
                run.rows
                    .iter()
                    .any(|row| row["message"]["content"][0]["text"] == text.as_str()),
                "{event}: {:?}",
                run.rows
            );
        }
    }
}

#[tokio::test]
async fn a_hook_that_blocks_a_finished_tool_tells_the_agent_why() {
    let run = run(
        &[(
            "PostToolUse",
            json!({"decision": "block", "reason": "the smoke test failed"}),
        )],
        |_| {},
    )
    .await;

    let added = run.added_after_result();
    let [text] = added.as_slice() else {
        panic!("one message expected: {added:?}");
    };
    assert!(
        text.starts_with("<system-reminder>\nPostToolUse:Deploy hook blocking error")
            && text.contains("the smoke test failed"),
        "{text}"
    );
    assert_eq!(run.ran.len(), 1);
    assert_eq!(one_completed(&run.events).string_at("/text"), Some("done"));
}

#[tokio::test]
async fn a_failed_tool_fires_the_failure_event_only() {
    let run = run_deploy(
        &[
            ("PostToolUse", json!({})),
            (
                "PostToolUseFailure",
                context("PostToolUseFailure", "free some space"),
            ),
        ],
        true,
        |_| {},
    )
    .await;

    let [payload] = run.payloads.as_slice() else {
        panic!("one payload expected: {:?}", run.payloads);
    };
    assert_eq!(payload["hook_event_name"], "PostToolUseFailure");
    assert_eq!(payload["error"], "no disk");
    assert_eq!(payload["is_interrupt"], false);
    assert_eq!(
        run.added_after_result(),
        ["<system-reminder>\nPostToolUseFailure:Deploy hook additional context: free some space\n</system-reminder>"]
    );
}

#[tokio::test]
async fn internal_workers_fire_no_tool_hooks() {
    type Configure = fn(&mut SubagentContext);
    let workers: [(&str, Configure); 3] = [
        ("fusion panel", |ctx| {
            ctx.agent_definition.agent_type = lingxi_core::host::FUSION_PANEL_TYPE.into();
        }),
        ("memory extraction", |ctx| {
            ctx.query_source_label = Some("extract_memories".into());
        }),
        ("memory cleanup", |ctx| {
            ctx.query_source_label = Some("auto_dream".into());
        }),
    ];
    for (name, configure) in workers {
        let run = run(
            &[("PreToolUse", json!({})), ("PostToolUse", json!({}))],
            configure,
        )
        .await;
        assert_eq!(run.ran.len(), 1, "{name}");
        assert!(run.payloads.is_empty(), "{name}");
    }
}

/// Hooks in an agent's own definition file work without any settings.
#[tokio::test]
async fn hooks_of_the_agent_definition_guard_its_tools() {
    let log = tempfile::NamedTempFile::new().unwrap();
    let hooks = settings(
        log.path(),
        &[(
            "PreToolUse",
            json!({"hookSpecificOutput": {
                "hookEventName": "PreToolUse",
                "permissionDecision": "deny",
                "permissionDecisionReason": "read-only agent",
            }}),
        )],
    );
    let run = run(&[], |ctx| ctx.agent_definition.frontmatter_hooks = hooks).await;
    assert!(run.ran.is_empty());
    assert_eq!(
        run.requests[1].iter().find_map(tool_result).unwrap().0,
        "PreToolUse:Deploy hook error: read-only agent"
    );
}

/// Remembers which events could still start an `agent` hook.
struct AgentHookProbe(Arc<Mutex<Vec<(hooks::HookEventType, bool)>>>);

#[async_trait]
impl hooks::executor::BuiltinHookHandler for AgentHookProbe {
    fn id(&self) -> &str {
        "agent-hook-probe"
    }
    async fn handle(
        &self,
        event: &hooks::HookEvent,
        ctx: &hooks::HookContext,
    ) -> hooks::HookResult {
        self.0
            .lock()
            .unwrap()
            .push((event.event_type(), ctx.skip_agent_hooks));
        hooks::HookResult {
            outcome: hooks::response::HookOutcome::Success,
            stdout: "".into(),
            stderr: "".into(),
            exit_code: None,
            response: Some(hooks::HookResponse {
                additional_context: Some("again".into()),
                ..Default::default()
            }),
        }
    }
}

async fn probe_executor(
    seen: &Arc<Mutex<Vec<(hooks::HookEventType, bool)>>>,
) -> Arc<hooks::HookExecutorImpl> {
    use hooks::HookEventType::{PostToolUse, PreToolUse, SubagentStart};
    let mut registry = hooks::HookRegistry::new();
    let mut definition = settings(
        std::path::Path::new("/dev/null"),
        &[("PreToolUse", json!({}))],
    )
    .pop()
    .unwrap();
    definition.events = vec![SubagentStart, PreToolUse, PostToolUse];
    definition.executor = hooks::HookExecutor::Builtin {
        handler_id: "agent-hook-probe".into(),
    };
    registry.register(definition);
    let mut executor = hooks::HookExecutorImpl::new(
        Arc::new(tokio::sync::RwLock::new(registry)),
        Arc::new(test_harness::mocks::MockHttpTransport::new()),
        Arc::new(test_harness::mocks::MockRuntimeSpawner::default()),
    );
    executor.register_builtin(Arc::new(AgentHookProbe(seen.clone())));
    Arc::new(executor)
}

#[tokio::test]
async fn an_agent_started_by_an_agent_hook_cannot_start_another() {
    use hooks::HookEventType::{PostToolUse, PreToolUse, SubagentStart};
    for spawned_by_agent_hook in [false, true] {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let executor = probe_executor(&seen).await;
        run(&[], |ctx| {
            ctx.hook_executor = Some(executor);
            ctx.agent_spawn_provenance.spawned_by_agent_hook = spawned_by_agent_hook;
        })
        .await;
        assert_eq!(
            *seen.lock().unwrap(),
            [SubagentStart, PreToolUse, PostToolUse].map(|event| (event, spawned_by_agent_hook))
        );
    }
}

/// A Mod can run the same call twice. The agent then reads the context of the
/// second run only.
#[tokio::test]
async fn a_repeated_call_keeps_the_messages_of_its_last_run() {
    let seen = Arc::new(Mutex::new(Vec::new()));
    let mut ctx = fresh_subagent_ctx();
    ctx.hook_executor = Some(probe_executor(&seen).await);
    let hooks = crate::tool_hooks::SubagentToolHooks::for_call(&ctx, "model", None).unwrap();
    let call = lingxi_core::host::tool_hooks::ToolHookCall {
        tool_name: "Deploy".into(),
        tool_use_id: "toolu_1".into(),
        permission_mode: None,
        history: Arc::default(),
        mcp_deny_aliases: Vec::new(),
        mcp_server: None,
    };
    for _ in 0..2 {
        hooks
            .pre_tool_use(&call, &test_projection(&json!({})))
            .await;
    }
    assert_eq!(seen.lock().unwrap().len(), 2);
    assert_eq!(hooks.take_effects().rows.len(), 1);
    assert!(hooks.take_effects().rows.is_empty(), "taken once");
}
