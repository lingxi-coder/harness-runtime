//! Interactive Auto input metadata. Only the owner of a committed typed
//! prompt can supply its authorship. A projected or rewritten row with the
//! same UUID must still match the original text.
use super::{ContentBlock, ConversationMessage, HashMap, HashSet, MessageId};
use serde::Serialize;
use session::JsonlMessage;
use sha2::{Digest, Sha256};

struct TypedInput {
    digest: [u8; 32],
    this_launch: bool,
}

#[derive(Default)]
pub(crate) struct CliInputs(HashMap<MessageId, TypedInput>);

impl CliInputs {
    pub(crate) fn observe(&mut self, row: &JsonlMessage, this_launch: bool) {
        if row.is_sidechain || row.message_type != "user" {
            return;
        }
        let Some(id) = MessageId::parse_prefixed(&row.uuid) else {
            return;
        };
        self.0.remove(&id);
        if row.extra.string_at("/promptSource") != Some("typed")
            || row
                .origin_projection
                .as_ref()
                .and_then(|source| source.string_at("/kind"))
                != Some("human")
            || row.extra.contains_property("sourceToolAssistantUUID")
            || row.extra.contains_property("textAuthors")
            || ["isMeta", "isCompactSummary", "isVisibleInTranscriptOnly"]
                .iter()
                .any(|key| row.extra.get_property(key).and_then(|v| v.as_bool()) == Some(true))
        {
            return;
        }
        let Some(text) = row.message.string_at("/content") else {
            return;
        };
        if !text.is_empty() {
            self.0.insert(
                id,
                TypedInput {
                    digest: Sha256::digest(text.as_bytes()).into(),
                    this_launch,
                },
            );
        }
    }

    pub(crate) fn retain(&mut self, retained: &HashSet<MessageId>) {
        self.0.retain(|id, _| retained.contains(id));
    }

    pub(super) fn project(&self, messages: &[ConversationMessage]) -> Provenance {
        let mut result = Provenance::default();
        if self.0.is_empty() {
            return result;
        }
        let mut tool = "";
        let mut previous = String::new();
        let mut prompts = Vec::new();
        let mut counts = HashMap::<_, (usize, usize)>::new();
        for message in messages {
            match message {
                ConversationMessage::Assistant { content, .. } => {
                    previous.clear();
                    for block in content {
                        if let ContentBlock::ToolUse {
                            id, provider_id, ..
                        } = block
                        {
                            tool = provider_id.as_deref().unwrap_or(id.as_str());
                        }
                        if let Some(text) = block.visible_text() {
                            if !previous.is_empty() {
                                previous.push_str("\n\n");
                            }
                            previous.push_str(text);
                        }
                    }
                }
                ConversationMessage::User {
                    id,
                    content,
                    is_meta: false,
                    is_compact_summary: false,
                    is_visible_in_transcript_only: false,
                    api_message_override: None,
                    ..
                } => {
                    // Fresh CLI submissions retain the JS source carrier.
                    // Cold replay canonicalizes the same content to Text.
                    let text = match content.as_slice() {
                        [ContentBlock::Text {
                            text,
                            citations: None,
                        }] => text,
                        [ContentBlock::TextJsUtf16 {
                            text,
                            utf16_code_units,
                            citations: None,
                        }] if text.encode_utf16().eq(utf16_code_units.iter().copied()) => text,
                        _ => {
                            previous.clear();
                            continue;
                        }
                    };
                    // Count the entire selected history before assigning ordinals,
                    // including a repeated prompt from an earlier process.
                    let key = (tool, text.as_str());
                    counts.entry(key).or_default().1 += 1;
                    if let Some(input) = self.0.get(id).filter(|input| {
                        input.digest == <[u8; 32]>::from(Sha256::digest(text.as_bytes()))
                    }) {
                        let body = without_message_id(text);
                        if !previous.is_empty() && !body.is_empty() {
                            result.reminders.push(Reminder {
                                id: reply_id(tool, &previous, body),
                                provenance: "human_reply",
                            });
                        }
                        prompts.push((key, (body == text).then_some(input.this_launch)));
                    } else {
                        prompts.push((key, None));
                    }
                    previous.clear();
                }
                _ => {}
            }
        }
        for (key, live) in prompts {
            let Some((ordinal, total)) = counts.get_mut(&key) else {
                continue;
            };
            if let Some(live) = live {
                let id = text_id(key.0, *ordinal, *total, key.1);
                if live {
                    result.text.typed.push(id.clone());
                }
                result.text.authors.push(Author {
                    id,
                    author: "typed",
                });
            }
            *ordinal += 1;
        }
        result
    }
}

fn without_message_id(text: &str) -> &str {
    let trimmed = text.trim_end();
    if let Some((body, suffix)) = trimmed
        .strip_suffix(']')
        .and_then(|s| s.rsplit_once("[id:"))
    {
        if !suffix.is_empty() && suffix.bytes().all(|b| b.is_ascii_digit()) {
            return body.trim_end();
        }
    }
    trimmed
}

fn finish(hash: Sha256) -> String {
    let mut hex = format!("{:x}", hash.finalize());
    hex.truncate(32);
    hex
}

fn text_id(tool: &str, ordinal: usize, total: usize, text: &str) -> String {
    let mut hash = Sha256::new();
    hash.update(format!(
        "vouched_text:{}:{tool}#{ordinal}/{total}:",
        tool.len()
    ));
    hash.update(text.as_bytes());
    finish(hash)
}

fn reply_id(tool: &str, assistant: &str, reply: &str) -> String {
    let mut hash = Sha256::new();
    hash.update(format!("{}:{tool}{}:", tool.len(), assistant.len()));
    hash.update(assistant.as_bytes());
    hash.update(reply.as_bytes());
    finish(hash)
}

#[derive(Serialize)]
struct Reminder {
    id: String,
    provenance: &'static str,
}

#[derive(Serialize)]
struct Author {
    id: String,
    author: &'static str,
}

#[derive(Default, Serialize)]
struct TextProvenance {
    typed: Vec<String>,
    instructions: Vec<String>,
    authors: Vec<Author>,
}

#[derive(Default)]
pub(super) struct Provenance {
    reminders: Vec<Reminder>,
    text: TextProvenance,
}

impl Provenance {
    pub(super) fn wire_fields(&self) -> (String, String) {
        let mut reminders = String::new();
        let mut provenance = String::new();
        if !self.reminders.is_empty() {
            let list = serde_json::to_string(&self.reminders).expect("reply IDs serialize");
            reminders = format!(r#","system_reminders":{list}"#);
        }
        if !self.text.authors.is_empty() {
            let text = serde_json::to_string(&self.text).expect("author IDs serialize");
            provenance = format!(r#","text_provenance":{text}"#);
        }
        (reminders, provenance)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn record(inputs: &mut CliInputs, id: MessageId, text: &str, live: bool) {
        let row = serde_json::json!({"type":"user","sessionId":"s","uuid":id.as_uuid(),
            "promptSource":"typed","origin":{"kind":"human"},"turnOrigin":"human",
            "message":{"role":"user","content":text}});
        let rows = session::jsonl::route_lines(&format!("{row}\n"));
        inputs.observe(&rows.messages_in_order[0], live);
    }

    fn assistant(text: &str) -> ConversationMessage {
        ConversationMessage::Assistant {
            id: MessageId::new(),
            content: vec![ContentBlock::Text {
                text: text.to_owned(),
                citations: None,
            }],
            stop_reason: None,
            resumable: None,
            per_turn_effort: None,
        }
    }

    #[test]
    fn repeated_text_renumbers_previous_occurrences_including_cold_history() {
        let mut inputs = CliInputs::default();
        let old = MessageId::new();
        let new = MessageId::new();
        record(&mut inputs, old, "hello", false);
        record(&mut inputs, new, "hello", true);
        let messages = [
            ConversationMessage::user(old, "hello".into()),
            assistant("MOCK_OK SESSION_REPLY"),
            ConversationMessage::user(new, "hello".into()),
        ];
        let first = inputs.project(&messages[..1]);
        assert!(first.text.typed.is_empty());
        assert_eq!(first.text.authors[0].id, "09a13213b98d0a6f42af0020d39bfc2d");
        let (reminders, text) = inputs.project(&messages).wire_fields();
        assert_eq!(
            reminders,
            r#","system_reminders":[{"id":"43f376fa2c503c7d2cc1a58957353fa2","provenance":"human_reply"}]"#
        );
        assert_eq!(
            text,
            r#","text_provenance":{"typed":["944d7b98a7b1b86d4e813a4d51632809"],"instructions":[],"authors":[{"id":"618af5bcf53d05c03a345f40935a3fa8","author":"typed"},{"id":"944d7b98a7b1b86d4e813a4d51632809","author":"typed"}]}"#
        );
    }

    #[test]
    fn fresh_js_prompt_requires_exact_source_units() {
        let mut inputs = CliInputs::default();
        let id = MessageId::new();
        let text = "雪🌕";
        record(&mut inputs, id, text, true);
        let message = |units| {
            let mut msg = ConversationMessage::user(id, text.into());
            if let ConversationMessage::User { content, .. } = &mut msg {
                content[0] = ContentBlock::TextJsUtf16 {
                    text: text.into(),
                    utf16_code_units: units,
                    citations: None,
                };
            }
            msg
        };
        let projected = inputs.project(&[message(text.encode_utf16().collect())]);
        assert_eq!(projected.text.typed, ["92b76d6c804b3ea5b184c53fdfc82c7a"]);
        assert!(inputs
            .project(&[message(vec![0xd800])])
            .text
            .authors
            .is_empty());
    }

    #[test]
    fn native_unicode_and_read_followup_ids_match_captured_bytes() {
        assert_eq!(
            text_id("", 0, 1, "雪🌕"),
            "92b76d6c804b3ea5b184c53fdfc82c7a"
        );
        assert_eq!(
            reply_id("", "MOCK_OK SESSION_REPLY", "雪🌕"),
            "2945237b5098dc7101d3f3279f3b1b71"
        );
        assert_eq!(
            text_id("toolu_live_read", 0, 1, "SESSION_UI_READ_AGAIN"),
            "5c106797b7864fba1f19219f43633c35"
        );
        assert_eq!(
            reply_id(
                "toolu_live_read",
                "MOCK_OK SESSION_TOOL_FILE_MARKER_321",
                "SESSION_UI_READ_AGAIN"
            ),
            "e4b494b0f28d72f88a2c334ceaf89a92"
        );
    }

    #[test]
    fn omitted_and_rewritten_rows_cannot_inherit_typed_marks() {
        let mut inputs = CliInputs::default();
        let id = MessageId::new();
        record(&mut inputs, id, "user", true);
        for message in [
            ConversationMessage::user_meta(id, "user".into()),
            ConversationMessage::user(id, "changed".into()),
            ConversationMessage::user(MessageId::new(), "user".into()),
        ] {
            assert_eq!(
                inputs.project(&[assistant("A"), message]).wire_fields(),
                Default::default()
            );
        }
        inputs.retain(&HashSet::new());
        assert_eq!(
            inputs
                .project(&[ConversationMessage::user(id, "user".into())])
                .wire_fields(),
            Default::default()
        );
    }

    #[test]
    fn message_id_suffix_is_stripped_for_reply_only() {
        let mut inputs = CliInputs::default();
        let id = MessageId::new();
        record(&mut inputs, id, "文档 [id:0]", true);
        let result = inputs.project(&[
            assistant("MOCK_OK SESSION_REPLY"),
            ConversationMessage::user(id, "文档 [id:0]".into()),
        ]);
        assert_eq!(result.reminders[0].id, "df4242fc85f5bee7e85a26943ed0a1bf");
        assert!(result.text.typed.is_empty() && result.text.authors.is_empty());
    }
}
