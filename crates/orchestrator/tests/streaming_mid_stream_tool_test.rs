//!
//! Asserts that a `tool_use` block is dispatched THE MOMENT its
//! `content_block_stop` arrives — i.e. BEFORE the subsequent
//! `message_delta` + `message_stop` events.
//!
//! The visible signal is the `OutputEvent` ordering:
//!   `Text("calling tool")`, `ToolCall("AlwaysOk")`,
//!   `ToolResult("AlwaysOk")`, `Text("done")`,
//!   `EndTurn { stop_reason: "end_turn" }`.

#[path = "common/always_ok.rs"]
mod always_ok;
use always_ok::AlwaysOkTool;

use lingxi_core::host::OutputEvent;
use lingxi_core::types::ToolUseId;
use orchestrator::test_support::{
    content_block_start_text, content_block_start_tool_use, content_block_stop, input_json_delta,
    message_delta_stop, message_start, message_stop, text_delta, MockApiClient, MockOutputStream,
    MockStreamingApiClient, NoOpPermissionGate, StaticMemoryProvider,
};
use orchestrator::{scripted, ConversationOrchestrator, OrchestratorConfig};
use serde_json::json;
use std::path::PathBuf;
use std::sync::Arc;
use tool_api::registry::ToolRegistry;

#[tokio::test]
async fn tool_use_dispatched_before_message_stop() {
    let tu_id = ToolUseId::new();
    let stream = scripted![
        message_start("m1", "claude-opus-4-7"),
        content_block_start_text(0),
        text_delta(0, "calling tool"),
        content_block_stop(0),
        content_block_start_tool_use(1, tu_id, "AlwaysOk"),
        input_json_delta(1, "{}"),
        content_block_stop(1), // dispatch fires HERE
        message_delta_stop("tool_use"),
        message_stop(),
    ];

    // Turn 2: model returns "done" after seeing the tool result.
    let turn2 = scripted![
        message_start("m2", "claude-opus-4-7"),
        content_block_start_text(0),
        text_delta(0, "done"),
        content_block_stop(0),
        message_delta_stop("end_turn"),
        message_stop(),
    ];

    let api = Arc::new(MockStreamingApiClient::with_turns(vec![stream, turn2]));
    let batched = Arc::new(MockApiClient::new(Vec::new())); // unused on streaming path
    let output = Arc::new(MockOutputStream::new());

    let mut registry = ToolRegistry::new();
    registry.register_builtin(Arc::new(AlwaysOkTool {
        description: "AlwaysOk",
        data: json!({"ok": true}),
    }));
    let tools = Arc::new(registry);
    let hooks = orchestrator::test_support::noop_hook_executor();
    let perms = Arc::new(NoOpPermissionGate);
    let memory = Arc::new(StaticMemoryProvider::empty());

    let orch = ConversationOrchestrator::into_shared(ConversationOrchestrator::new_with_streaming(
        OrchestratorConfig::default(),
        batched,
        api.clone(),
        tools,
        hooks,
        perms,
        output.clone(),
        memory,
        PathBuf::from("/tmp"),
    ));

    let _outcome = orch.run_turn_streaming("call a tool").await.expect("ok");

    // Output sequence: Text("calling tool"), ToolCall("AlwaysOk"),
    // ToolResult("AlwaysOk"), Text("done"), EndTurn.
    //
    // The §0.7 "light up thinking/usage" follow-up adds additive `Usage`
    // emits (from `message_start` / `message_delta`) that interleave but
    // are orthogonal to this text/tool ordering, so filter them (and
    // `Thinking` and message identity metadata) out before the strict-iterator walk.
    let events = output.snapshot().await;
    let lifecycle: Vec<&OutputEvent> = events
        .iter()
        .filter(|e| {
            !matches!(
                e,
                OutputEvent::Usage { .. }
                    | OutputEvent::Thinking { .. }
                    | OutputEvent::MessageIdentity { .. }
            )
        })
        .collect();
    let mut iter = lifecycle.into_iter();
    assert!(
        matches!(iter.next(), Some(OutputEvent::Text { text }) if text.string_at("") == Some("calling tool")),
        "events: {events:?}"
    );
    assert!(
        matches!(iter.next(), Some(OutputEvent::ToolCall { tool, .. }) if tool == "AlwaysOk"),
        "events: {events:?}"
    );
    assert!(
        matches!(iter.next(), Some(OutputEvent::ToolResult { tool, .. }) if tool == "AlwaysOk"),
        "events: {events:?}"
    );
    assert!(
        matches!(iter.next(), Some(OutputEvent::Text { text }) if text.string_at("") == Some("done")),
        "events: {events:?}"
    );
    assert!(
        matches!(iter.next(), Some(OutputEvent::EndTurn { stop_reason, .. }) if stop_reason == "end_turn"),
        "events: {events:?}"
    );
    assert!(iter.next().is_none(), "events: {events:?}");

    assert_eq!(api.captured_calls().await.len(), 2);
}
