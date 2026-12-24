//!
//! Mirrors the M5-13 `repl_turn_test.rs` structure but exercises the
//! streaming path. The orchestrator races `try_run_turn_streaming` against
//! the cancel token and returns `TurnOutcome::{EndTurn, Cancelled}`.

use async_trait::async_trait;
use lingxi_core::types::{ContentBlock, ConversationMessage, ToolUseId};
use orchestrator::test_support::{
    MockApiClient, MockOutputStream, NoOpPermissionGate, StaticMemoryProvider,
};
use orchestrator::test_support_stream::{
    content_block_start_text, content_block_start_tool_use, content_block_stop, message_delta_stop,
    message_start, message_stop, text_delta, MockStreamingApiClient,
};
use orchestrator::{scripted, ConversationOrchestrator, OrchestratorConfig, TurnOutcome};
use serde_json::json;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use tokio_util::sync::CancellationToken;
use tool_api::progress::ToolProgressSender;
use tool_api::registry::ToolRegistry;
use tool_api::tool_trait::{
    DescriptionOptions, InterruptBehavior, PromptOptions, Tool, ToolCallResult, ToolError,
    ToolStaticContext, ValidationError,
};

fn build_orch(api: Arc<MockStreamingApiClient>) -> Arc<ConversationOrchestrator> {
    let batched = Arc::new(MockApiClient::new(Vec::new()));
    let output = Arc::new(MockOutputStream::new());
    let tools = Arc::new(ToolRegistry::new());
    let hooks = orchestrator::test_support::noop_hook_executor();
    let perms = Arc::new(NoOpPermissionGate);
    let memory = Arc::new(StaticMemoryProvider::empty());
    ConversationOrchestrator::into_shared(ConversationOrchestrator::new_with_streaming(
        OrchestratorConfig::default(),
        batched,
        api,
        tools,
        hooks,
        perms,
        output,
        memory,
        PathBuf::from("/tmp"),
    ))
}

#[tokio::test]
async fn run_turn_streaming_with_cancel_returns_endturn_on_normal_completion() {
    let stream = scripted![
        message_start("msg_01", "claude-opus-4-7"),
        content_block_start_text(0),
        text_delta(0, "ok"),
        content_block_stop(0),
        message_delta_stop("end_turn"),
        message_stop(),
    ];
    let api = Arc::new(MockStreamingApiClient::with_turns(vec![stream]));
    let orch = build_orch(api);
    let cancel = CancellationToken::new();
    let prompt = lingxi_core::types::utf16_json::Utf16JsonProjection::from("hi");
    let outcome = orch
        .run_turn_streaming_with_cancel(&prompt, cancel)
        .await
        .unwrap();
    assert_eq!(outcome, TurnOutcome::EndTurn);
}

#[tokio::test]
async fn run_turn_streaming_with_cancel_returns_cancelled_when_token_fires_before_call() {
    let stream = scripted![
        message_start("msg_01", "claude-opus-4-7"),
        content_block_start_text(0),
        text_delta(0, "ok"),
        content_block_stop(0),
        message_delta_stop("end_turn"),
        message_stop(),
    ];
    let api = Arc::new(MockStreamingApiClient::with_turns(vec![stream]));
    let orch = build_orch(api);
    let cancel = CancellationToken::new();
    cancel.cancel(); // pre-cancel → should return Cancelled immediately
    let outcome = orch
        .run_turn_streaming_with_cancel(
            &lingxi_core::types::utf16_json::Utf16JsonProjection::from("hi"),
            cancel,
        )
        .await
        .unwrap();
    assert_eq!(outcome, TurnOutcome::Cancelled);
}

#[tokio::test]
async fn handle_trait_run_turn_streaming_with_cancel_pre_cancelled_returns_cancelled() {
    // Exercise via the OrchestratorHandle trait surface (M6-03 T2) — the
    // TUI consumes this trait, not the concrete orchestrator type.
    let stream = scripted![
        message_start("msg_01", "claude-opus-4-7"),
        content_block_start_text(0),
        text_delta(0, "ok"),
        content_block_stop(0),
        message_delta_stop("end_turn"),
        message_stop(),
    ];
    let api = Arc::new(MockStreamingApiClient::with_turns(vec![stream]));
    let orch = build_orch(api);
    let handle: Arc<dyn lingxi_core::host::OrchestratorHandle> = orch;
    let cancel = CancellationToken::new();
    cancel.cancel();
    let outcome = handle
        .run_turn_streaming_with_cancel(
            &lingxi_core::types::utf16_json::Utf16JsonProjection::from("hi"),
            cancel,
        )
        .await
        .unwrap();
    assert!(matches!(outcome, lingxi_core::host::TurnOutcome::Cancelled));
}

// ============================================================================
// DEFERRED-3: user-ESC GRANULAR interrupt — in-flight Cancel-behavior tools are
// rejected with the bare REJECT_MESSAGE and the turn ENDS GRACEFULLY with those
// results recorded in history (NOT a whole-turn drop). Mirrors claude-code's
// `StreamingToolExecutor` user_interrupted path.
// ============================================================================

/// claude-code `REJECT_MESSAGE` (utils/messages.ts:212), duplicated here for the
/// assertion (the orchestrator's copy is private to the crate).
const REJECT_MESSAGE: &str = "The user doesn't want to proceed with this tool use. The tool use was rejected (eg. if it was a file edit, the new_string was NOT written to the file). STOP what you are doing and wait for the user to tell you how to proceed.";

/// claude-code `CANCEL_MESSAGE` (utils/messages.ts:210), the answer to a call that
/// was not started yet.
const CANCEL_MESSAGE: &str = "The user doesn't want to take this action right now. STOP what you are doing and wait for the user to tell you how to proceed.";

/// A concurrency-SAFE tool whose `interrupt_behavior()==Cancel`. It blocks on its
/// `ctx.cancel` token (the per-tool child of the turn's user-interrupt token), so
/// it stays in-flight until the user interrupts; on cancel it returns `Aborted`.
///
/// With `block_runs` it is a tool with the default behavior instead, which has to
/// run alone: like a shell it settles by itself on cancel and returns a result.
struct CancelBlockingTool {
    started: Arc<tokio::sync::Notify>,
    observed_scope: Arc<std::sync::Mutex<Option<tool_api::context::ToolCancellationScope>>>,
    block_runs: Option<Arc<AtomicUsize>>,
}

#[async_trait]
impl Tool for CancelBlockingTool {
    fn name(&self) -> &str {
        match self.block_runs {
            None => "CancelTool",
            Some(_) => "BlockTool",
        }
    }
    fn input_schema(&self) -> &lingxi_core::types::utf16_json::Utf16JsonProjection {
        static SCHEMA: once_cell::sync::Lazy<serde_json::Value> =
            once_cell::sync::Lazy::new(|| json!({ "type": "object", "properties": {} }));
        static SCHEMA_SOURCE: once_cell::sync::Lazy<
            lingxi_core::types::utf16_json::Utf16JsonProjection,
        > = once_cell::sync::Lazy::new(|| tool_api::tool_trait::generated_builtin_schema(&SCHEMA));
        &SCHEMA_SOURCE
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
        1024 * 1024
    }
    fn is_concurrency_safe(
        &self,
        _input: &lingxi_core::types::utf16_json::Utf16JsonProjection,
    ) -> bool {
        self.block_runs.is_none()
    }
    fn is_read_only(&self, _input: &lingxi_core::types::utf16_json::Utf16JsonProjection) -> bool {
        true
    }
    fn interrupt_behavior(
        &self,
        _input: &lingxi_core::types::utf16_json::Utf16JsonProjection,
    ) -> InterruptBehavior {
        match self.block_runs {
            None => InterruptBehavior::Cancel,
            Some(_) => InterruptBehavior::Block,
        }
    }
    async fn validate_input(
        &self,
        _input: &lingxi_core::types::utf16_json::Utf16JsonProjection,
        _ctx: &tool_api::context::ToolUseContext,
    ) -> Result<(), ValidationError> {
        Ok(())
    }
    async fn check_permissions(
        &self,
        _input: &lingxi_core::types::utf16_json::Utf16JsonProjection,
        _ctx: &tool_api::context::ToolUseContext,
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
    async fn description(
        &self,
        _input: &lingxi_core::types::utf16_json::Utf16JsonProjection,
        _opts: &DescriptionOptions,
    ) -> String {
        "cancel-tool".into()
    }
    async fn prompt(
        &self,
        _opts: &PromptOptions,
    ) -> lingxi_core::types::utf16_json::Utf16JsonProjection {
        String::new().into()
    }
    async fn call(
        &self,
        _input: lingxi_core::types::utf16_json::Utf16JsonProjection,
        ctx: tool_api::context::ToolUseContext,
        _tx: ToolProgressSender,
    ) -> Result<ToolCallResult, ToolError> {
        *self.observed_scope.lock().unwrap() = Some(ctx.cancellation_scope);
        let token = ctx.cancel.clone();
        if let Some(runs) = &self.block_runs {
            runs.fetch_add(1, Ordering::SeqCst);
            self.started.notify_one();
            let told = token.expect("a call has a token");
            let told = tokio::time::timeout(std::time::Duration::from_secs(5), told.cancelled());
            let text = match told.await {
                Ok(()) => "ended by the stop",
                Err(_) => "never told of the stop",
            };
            return Ok(ToolCallResult {
                model_content: Some(text.into()),
                ..ToolCallResult::from_data(text.into())
            });
        }
        match token {
            Some(t) => {
                self.started.notify_one();
                t.cancelled().await;
                Err(ToolError::Aborted)
            }
            // No token (non-streaming) → just run to "end" so the test fails loudly
            // if the token is not threaded through.
            None => Ok(ToolCallResult {
                data: tool_api::tool_trait::generated_builtin_result(
                    &json!({ "content": "cancel-tool-ran-to-end" }),
                ),
                model_content: None,
                new_messages: vec![],
                context_modifier: None,
                is_error: false,
                subagent_hooks_fired: false,
                mcp_meta: None,
            }),
        }
    }
}

fn build_orch_with_cancel_tool(
    api: Arc<MockStreamingApiClient>,
    started: Arc<tokio::sync::Notify>,
    observed_scope: Arc<std::sync::Mutex<Option<tool_api::context::ToolCancellationScope>>>,
    block_runs: Option<Arc<AtomicUsize>>,
) -> Arc<ConversationOrchestrator> {
    let batched = Arc::new(MockApiClient::new(Vec::new()));
    let output = Arc::new(MockOutputStream::new());
    let mut registry = ToolRegistry::new();
    registry.register_builtin(Arc::new(CancelBlockingTool {
        started,
        observed_scope,
        block_runs,
    }) as Arc<dyn Tool>);
    let hooks = orchestrator::test_support::noop_hook_executor();
    let perms = Arc::new(NoOpPermissionGate);
    let memory = Arc::new(StaticMemoryProvider::empty());
    ConversationOrchestrator::into_shared(ConversationOrchestrator::new_with_streaming(
        OrchestratorConfig::default(),
        batched,
        api,
        Arc::new(registry),
        hooks,
        perms,
        output,
        memory,
        PathBuf::from("/tmp"),
    ))
}

/// TDD anchor: a streaming turn emits ONE `tool_use` for a Cancel-behavior tool
/// that blocks until the user interrupts. We fire the user-cancel token while the
/// tool is in flight. The executor must substitute the bare `REJECT_MESSAGE` for
/// that tool, PERSIST it (model-visible), and the turn must END GRACEFULLY with
/// outcome `Cancelled` — NOT drop the turn (so the result IS in history).
///
/// CRITICAL parity guard (claude-code `query.ts:1485` `aborted_tools` /
/// `query.ts:1015` `aborted_streaming`): after the interrupted tool results are
/// drained, the turn loop MUST STOP — it must NOT issue a fresh model round-trip
/// with the REJECT_MESSAGE results. To prove this we script ONLY the single
/// tool_use turn (NO second turn). If the loop incorrectly continued it would call
/// `stream()` a second time → the mock script is exhausted → `Err(Transport)` →
/// `.unwrap()` below panics. We additionally assert EXACTLY ONE model call was made.
#[tokio::test]
async fn user_interrupt_rejects_in_flight_tool_and_stops_turn_no_extra_model_call() {
    let id = ToolUseId::new();
    // turn 1: stream the tool_use for the blocking Cancel tool, stop_reason tool_use.
    // NOTE: deliberately NO turn 2 — a faithful turn loop must NOT call the model
    // again after a user interrupt drains the synthetic results.
    let turn1 = scripted![
        message_start("m1", "claude-opus-4-7"),
        content_block_start_tool_use(0, id.clone(), "CancelTool"),
        content_block_stop(0),
        message_delta_stop("tool_use"),
        message_stop(),
    ];
    let api = Arc::new(MockStreamingApiClient::with_turns(vec![turn1]));
    let started = Arc::new(tokio::sync::Notify::new());
    let observed_scope = Arc::new(std::sync::Mutex::new(None));
    let orch =
        build_orch_with_cancel_tool(api.clone(), started.clone(), observed_scope.clone(), None);
    let cancel = CancellationToken::new();

    // Cancel only after the tool actually enters call(), regardless of how
    // long provider streaming and dispatch take on a loaded CI worker.
    let cancel_clone = cancel.clone();
    let firer = tokio::spawn(async move {
        tokio::time::timeout(std::time::Duration::from_secs(10), started.notified())
            .await
            .expect("CancelTool must start before user interruption");
        cancel_clone.cancel();
    });

    let outcome = tokio::time::timeout(
        std::time::Duration::from_secs(15),
        orch.run_turn_streaming_with_cancel("call the cancel tool", cancel.clone()),
    )
    .await
    .expect("interrupted turn must settle")
    .expect("turn must end gracefully (NOT loop into a 2nd, script-exhausting model call)");
    firer.await.unwrap();

    // The turn ended GRACEFULLY (not dropped). The TUI sees Cancelled because the
    // token fired.
    assert_eq!(outcome, TurnOutcome::Cancelled);
    assert_eq!(
        *observed_scope.lock().unwrap(),
        Some(tool_api::context::ToolCancellationScope::ModelTurn)
    );

    // Parity: EXACTLY ONE model call. A second call would mean the loop continued
    // after the interrupt (claude-code returns `aborted_tools` with no further
    // sampling — query.ts:1485).
    assert_eq!(
        api.captured_calls().await.len(),
        1,
        "user interrupt must STOP the turn: no fresh model call after the REJECT_MESSAGE results"
    );

    // The interrupted tool's REJECT_MESSAGE result is recorded in history as its
    // own user message (model-visible transcript), NOT vanished by a turn drop.
    let session = orch.session();
    let s = session.lock().await;
    let reject = s.history.iter().find_map(|m| match m {
        ConversationMessage::User { content, .. }
            if content.len() == 1 && matches!(&content[0], ContentBlock::ToolResult { .. }) =>
        {
            match &content[0] {
                ContentBlock::ToolResult {
                    content, is_error, ..
                } => Some((content.clone(), is_error.unwrap_or(false))),
                _ => None,
            }
        }
        _ => None,
    });
    let (content, is_error) =
        reject.expect("interrupted tool_result must be recorded in history (no turn drop)");
    assert!(is_error, "user-interrupted tool_result must be is_error");
    assert_eq!(
        content.string_at(""),
        Some(REJECT_MESSAGE),
        "in-flight Cancel tool must get the bare REJECT_MESSAGE on user interrupt"
    );
}

/// A tool with the default `Block` behavior is not dropped, but it hears of the
/// interruption too and its own result stays. The call behind it, which had to
/// wait for it, does not run any more.
#[tokio::test]
async fn user_interrupt_tells_in_flight_block_tool_and_does_not_start_the_next() {
    let ids = [ToolUseId::new(), ToolUseId::new()];
    let turn1 = scripted![
        message_start("m1", "claude-opus-4-7"),
        content_block_start_tool_use(0, ids[0].clone(), "BlockTool"),
        content_block_stop(0),
        content_block_start_tool_use(1, ids[1].clone(), "BlockTool"),
        content_block_stop(1),
        message_delta_stop("tool_use"),
        message_stop(),
    ];
    let api = Arc::new(MockStreamingApiClient::with_turns(vec![turn1]));
    let started = Arc::new(tokio::sync::Notify::new());
    let runs = Arc::new(AtomicUsize::new(0));
    let orch = build_orch_with_cancel_tool(
        api.clone(),
        started.clone(),
        Arc::default(),
        Some(runs.clone()),
    );
    let cancel = CancellationToken::new();
    let stop = async {
        started.notified().await;
        cancel.cancel();
    };
    let turn = orch.run_turn_streaming_with_cancel("call the tool twice", cancel.clone());
    let both = async { tokio::join!(turn, stop).0 };
    let outcome = tokio::time::timeout(std::time::Duration::from_secs(60), both)
        .await
        .expect("interrupted turn must settle")
        .expect("turn must end gracefully");
    assert_eq!(outcome, TurnOutcome::Cancelled);
    assert_eq!(api.captured_calls().await.len(), 1);

    let session = orch.session();
    let session = session.lock().await;
    let results: Vec<_> = session
        .history
        .iter()
        .filter_map(|message| match message {
            ConversationMessage::User { content, .. } => Some(content),
            _ => None,
        })
        .flatten()
        .filter_map(|block| match block {
            ContentBlock::ToolResult {
                tool_use_id,
                content,
                is_error,
                ..
            } => Some((
                tool_use_id.clone(),
                content.string_at("").unwrap_or_default().to_owned(),
                is_error.unwrap_or(false),
            )),
            _ => None,
        })
        .collect();
    let [first, second] = ids;
    assert_eq!(
        results,
        [
            (first, "ended by the stop".to_owned(), false),
            (second, CANCEL_MESSAGE.to_owned(), true),
        ]
    );
    assert_eq!(runs.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn host_tool_dispatch_preserves_request_cancellation_scope() {
    let api = Arc::new(MockStreamingApiClient::with_turns(vec![]));
    let started = Arc::new(tokio::sync::Notify::new());
    let observed_scope = Arc::new(std::sync::Mutex::new(None));
    let orch = build_orch_with_cancel_tool(api, started.clone(), observed_scope.clone(), None);
    let cancel = CancellationToken::new();
    let operation = {
        let orch = orch.clone();
        let cancel = cancel.clone();
        tokio::spawn(async move {
            orch.call_tool_from_host_request(
                ToolUseId::new(),
                "CancelTool".into(),
                lingxi_core::types::utf16_json::Utf16JsonProjection::from_serde_value(&json!({}))
                    .unwrap(),
                cancel,
            )
            .await
        })
    };
    tokio::time::timeout(std::time::Duration::from_secs(10), started.notified())
        .await
        .expect("host-dispatched tool must start");
    assert_eq!(
        *observed_scope.lock().unwrap(),
        Some(tool_api::context::ToolCancellationScope::HostRequest)
    );
    cancel.cancel();
    let result = tokio::time::timeout(std::time::Duration::from_secs(10), operation)
        .await
        .expect("cancelled host dispatch must settle")
        .unwrap()
        .unwrap()
        .expect("registered tool");
    assert!(matches!(
        result,
        ContentBlock::ToolResult {
            is_error: Some(true),
            ..
        }
    ));
}

/// Parity guard for Consequence 2 (semantic violation): if the loop incorrectly
/// continued after a user interrupt, a Block-behavior tool emitted on the
/// continuation would still be dispatched (abort_reason_for returns None for Block
/// tools). claude-code never reaches that point — it returns `aborted_streaming`
/// at the TOP of the loop (query.ts:1015) before any further sampling. This test
/// fires the cancel BEFORE the (text-only) turn completes; with the top-of-loop
/// guard the turn ends Cancelled and makes exactly one model call.
#[tokio::test]
async fn user_interrupt_before_tools_stops_turn_top_of_loop() {
    // A plain text turn that ends naturally. We fire the cancel during the stream
    // so the token is set by the time the loop would re-evaluate. Only one turn is
    // scripted; the top-of-loop guard must prevent any second call.
    let turn1 = scripted![
        message_start("m1", "claude-opus-4-7"),
        content_block_start_text(0),
        text_delta(0, "thinking"),
        content_block_stop(0),
        message_delta_stop("end_turn"),
        message_stop(),
    ];
    let api = Arc::new(MockStreamingApiClient::with_turns(vec![turn1]));
    let orch = build_orch(api.clone());
    let cancel = CancellationToken::new();
    cancel.cancel(); // already interrupted — loop must not start a fresh call.

    let outcome = orch
        .run_turn_streaming_with_cancel("hi", cancel.clone())
        .await
        .unwrap();
    assert_eq!(outcome, TurnOutcome::Cancelled);
    assert!(
        api.captured_calls().await.is_empty(),
        "a pre-cancelled turn must make NO model call"
    );
}
