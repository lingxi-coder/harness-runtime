//! Request-only lifetime for Android screenshots and accessibility observations.
//! Do not mutate the transcript, replay tool ids, or user-provided media.

use lingxi_core::types::{ContentBlock, ConversationMessage};
use std::collections::HashMap;

/// An observation is available in full until the model has made its next
/// decision. Retries of that request (and parallel results in the same round)
/// still see the same pixels and nodes. Later requests keep the paired receipt,
/// never old controls that could be mistaken for the current screen.
pub fn project_android_observations(messages: &mut [ConversationMessage]) {
    // A thinking fragment, system notice or injected reminder is not evidence
    // that the model saw the observation. A new real prompt ends the old turn.
    let Some(boundary) = messages.iter().rposition(|message| match message {
        ConversationMessage::Assistant { content, .. } => content.iter().any(|block| {
            matches!(block, ContentBlock::ToolUse { .. })
                || block
                    .visible_text()
                    .is_some_and(|text| !text.trim().is_empty())
        }),
        ConversationMessage::User {
            is_meta: false,
            content,
            ..
        } => {
            !content
                .iter()
                .any(|b| matches!(b, ContentBlock::ToolResult { .. }))
                && content.iter().any(|b| {
                    b.visible_text().is_some()
                        || matches!(
                            b,
                            ContentBlock::Image { .. } | ContentBlock::Document { .. }
                        )
                })
        }
        _ => false,
    }) else {
        return;
    };

    let mut pending = HashMap::new();
    for message in &mut messages[..boundary] {
        match message {
            ConversationMessage::Assistant { content, .. } => {
                for block in content {
                    let ContentBlock::ToolUse {
                        id, name, input, ..
                    } = block
                    else {
                        continue;
                    };
                    if name != "android_use" {
                        pending.remove(id);
                        continue;
                    }
                    let note = match input.string_at("/action") {
                        Some("screenshot") => {
                            "[Earlier Android screenshot consumed. Capture again if needed.]"
                        }
                        Some("ui_tree" | "inspect" | "find") => {
                            "[Earlier Android nodes consumed. Read the current UI before acting.]"
                        }
                        _ => {
                            pending.remove(id);
                            continue;
                        }
                    };
                    pending.insert(id.clone(), note);
                }
            }
            ConversationMessage::User { content, .. } if !pending.is_empty() => {
                for block in content {
                    let ContentBlock::ToolResult {
                        tool_use_id,
                        content,
                        content_blocks,
                        is_error,
                        ..
                    } = block
                    else {
                        continue;
                    };
                    let Some(note) = pending.remove(tool_use_id) else {
                        continue;
                    };
                    if *is_error == Some(true) {
                        continue;
                    }
                    *content = note.into();
                    *content_blocks = None;
                }
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use lingxi_core::types::{utf16_json::Utf16JsonProjection, MessageId, ToolUseId};

    fn call(id: &str, name: &str, action: &str) -> ConversationMessage {
        ConversationMessage::Assistant {
            id: MessageId::new(),
            content: vec![ContentBlock::ToolUse {
                id: ToolUseId::from(id),
                provider_id: Some(id.into()),
                name: name.into(),
                input: Utf16JsonProjection::from_serde_value(&serde_json::json!({"action":action}))
                    .unwrap(),
            }],
            stop_reason: None,
            resumable: None,
            per_turn_effort: None,
        }
    }

    fn result(id: &str, image: bool, error: bool) -> ConversationMessage {
        let mut row = ConversationMessage::user(MessageId::new(), String::new());
        if let ConversationMessage::User { content, .. } = &mut row {
            *content = vec![ContentBlock::ToolResult {
                tool_use_id: ToolUseId::from(id),
                provider_tool_use_id: Some(id.into()),
                content: "current observation".into(),
                content_blocks: image.then(|| {
                    Utf16JsonProjection::parse(
                        r#"[{"type":"image","source":{"type":"base64","data":"eA=="}}]"#,
                    )
                    .unwrap()
                }),
                is_error: Some(error),
            }];
        }
        row
    }

    #[test]
    fn only_consumed_successes_are_replaced_and_ids_survive() {
        let mut rows = vec![
            call("a", "android_use", "screenshot"),
            result("a", true, false),
            call("b", "android_use", "ui_tree"),
            result("b", false, false),
            call("c", "android_use", "find"),
            result("c", false, true),
            call("d", "other", "screenshot"),
            result("d", true, false),
            call("e", "android_use", "tap"),
            result("e", false, false),
            call("f", "android_use", "screenshot"),
            result("f", true, false),
            ConversationMessage::user_meta(MessageId::new(), "reminder".into()),
        ];
        let original = rows.clone();
        project_android_observations(&mut rows);
        for (index, row) in rows.iter().enumerate() {
            if index == 1 || index == 3 {
                let ConversationMessage::User { content, .. } = row else {
                    panic!()
                };
                let ContentBlock::ToolResult {
                    content,
                    content_blocks,
                    tool_use_id,
                    provider_tool_use_id,
                    ..
                } = &content[0]
                else {
                    panic!()
                };
                assert!(content
                    .string_at("")
                    .unwrap()
                    .starts_with("[Earlier Android"));
                assert!(content_blocks.is_none());
                assert_eq!(provider_tool_use_id.as_deref(), Some(tool_use_id.as_str()));
            } else {
                assert_eq!(*row, original[index]);
            }
        }
        let projected = rows.clone();
        project_android_observations(&mut rows);
        assert_eq!(rows, projected);
        rows.push(ConversationMessage::user(
            MessageId::new(),
            "new request".into(),
        ));
        project_android_observations(&mut rows);
        assert_ne!(rows[11], original[11]);
    }

    #[test]
    fn concurrent_observations_survive_until_next_decision() {
        let mut request = call("x", "android_use", "inspect");
        if let (
            ConversationMessage::Assistant { content, .. },
            ConversationMessage::Assistant { content: extra, .. },
        ) = (&mut request, call("y", "android_use", "screenshot"))
        {
            content.extend(extra);
        }
        let mut rows = vec![request, result("y", true, false), result("x", false, false)];
        let original = rows.clone();
        project_android_observations(&mut rows);
        assert_eq!(rows, original);
        rows.push(call("z", "android_use", "status"));
        project_android_observations(&mut rows);
        assert_ne!(rows[1], original[1]);
        assert_ne!(rows[2], original[2]);
    }
}
