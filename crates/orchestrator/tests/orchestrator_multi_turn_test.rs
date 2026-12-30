//! Conversation state persists across successive turns.

#[path = "common/always_ok.rs"]
mod always_ok;
use always_ok::AlwaysOkTool;

use llm_runtime::ContentBlock as LlmContentBlock;

use lingxi_core::host::OutputEvent;
use lingxi_core::types::{ContentBlock, ConversationMessage, ToolUseId};
use orchestrator::test_support::{
    mock_message_response, MockApiClient, MockOutputStream, NoOpPermissionGate,
    StaticMemoryProvider,
};
use orchestrator::{ConversationOrchestrator, ConversationOutcome, OrchestratorConfig};
use serde_json::json;
use std::sync::Arc;
use tool_api::registry::ToolRegistry;

#[tokio::test]
async fn two_turns_with_one_tool_use_drives_loop_to_end_turn() {
    let tool_use_id = ToolUseId::new();
    let r1 = mock_message_response(
        vec![
            LlmContentBlock::Text {
                text: "let me check".into(),
                cache_control: None,
                citations: None,
            },
            LlmContentBlock::ToolCall {
                id: tool_use_id.to_string(),
                name: "AlwaysOk".into(),
                input: llm_runtime::services::sdk::protocol::JsonPayload::from_generated_value(
                    &json!({"x": 1}),
                )
                .expect("generated tool input fixture"),
            },
        ],
        Some("tool_use"),
    );
    let r2 = mock_message_response(
        vec![LlmContentBlock::Text {
            text: "all good".into(),
            cache_control: None,
            citations: None,
        }],
        Some("end_turn"),
    );
    let api = Arc::new(MockApiClient::new(vec![r1, r2]));
    let output = Arc::new(MockOutputStream::new());
    let hooks = orchestrator::test_support::noop_hook_executor();
    let perms = Arc::new(NoOpPermissionGate);
    let mut registry = ToolRegistry::new();
    registry.register_builtin(Arc::new(AlwaysOkTool {
        description: "AlwaysOk",
        data: json!({"ok": true}),
    }));
    let tools = Arc::new(registry);

    let orch = ConversationOrchestrator::new(
        OrchestratorConfig {
            // Keep this tool-loop fixture's explicit additionalContext layout;
            // announced-context persistence is covered by the JSONL tests.
            context_rendering: lingxi_core::host::instructions::InstructionRendering::Inline,
            ..Default::default()
        },
        api.clone(),
        tools,
        hooks,
        perms,
        output.clone(),
        Arc::new(StaticMemoryProvider::empty()),
        std::env::temp_dir(),
    );

    let outcome = orch.run_turn("please check").await.expect("turn loop");
    match outcome {
        ConversationOutcome::EndTurn { turn_count, .. } => {
            assert_eq!(turn_count, 2, "expected 2 turns; got {turn_count}");
        }
        _ => panic!("unexpected outcome variant"),
    }

    let events = output.snapshot().await;
    // 0: Text "let me check", 1: ToolCall, 2: ToolResult, 3: Text "all good", 4: EndTurn
    assert_eq!(events.len(), 5, "events: {events:?}");
    match &events[0] {
        OutputEvent::Text { text } => assert_eq!(text.string_at(""), Some("let me check")),
        _ => panic!("event 0 expected Text"),
    }
    match &events[1] {
        OutputEvent::ToolCall { tool, .. } => assert_eq!(tool, "AlwaysOk"),
        _ => panic!("event 1 expected ToolCall"),
    }
    match &events[2] {
        OutputEvent::ToolResult { tool, result, .. } => {
            assert_eq!(tool, "AlwaysOk");
            assert_eq!(result.to_json_string().unwrap(), r#"{"ok":true}"#);
        }
        _ => panic!("event 2 expected ToolResult"),
    }
    match &events[3] {
        OutputEvent::Text { text } => assert_eq!(text.string_at(""), Some("all good")),
        _ => panic!("event 3 expected Text"),
    }
    match &events[4] {
        OutputEvent::EndTurn { stop_reason, .. } => assert_eq!(stop_reason, "end_turn"),
        _ => panic!("event 4 expected EndTurn"),
    }

    let captured = api.captured_msgs().await;
    assert_eq!(captured.len(), 2);
    // The fixed inline prefix stays ahead of Native's full-history attachment
    // projection. The first prompt retains its environment/model/token rows,
    // and the next token reminder stays after the tool-result boundary.
    let second_call = &captured[1];
    assert_eq!(second_call.len(), 8);
    assert!(
        second_call[0].is_meta(),
        "first message is the leading additionalContext meta; got {:?}",
        second_call[0]
    );
    assert!(second_call[1].text_content().contains("# Environment\n"));
    assert!(second_call[2]
        .text_content()
        .contains("The exact model ID is "));
    assert!(second_call[3].text_content().contains("<total_tokens>"));
    assert_eq!(second_call[4].text_content(), "please check");
    assert!(matches!(
        &second_call[5],
        ConversationMessage::Assistant { .. }
    ));
    assert!(matches!(
        &second_call[6],
        ConversationMessage::User { content, .. }
            if matches!(content.first(), Some(ContentBlock::ToolResult { tool_use_id: id, .. }) if *id == tool_use_id)
    ));
    assert!(second_call[7].text_content().contains("<total_tokens>"));
}
