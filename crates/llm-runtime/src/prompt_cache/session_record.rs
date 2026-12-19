//! Claude Code 2.1.348 local request journal for explicit bare CLI prompts.
//! Only the caller's selected system text, tool schemas and generation
//! settings go into the shape. Only post-compact text checkpoints keep bodies.
//! Never carry provider metadata, account identifiers or request headers.

use serde_json::{json, Value};
use sha2::{Digest, Sha256};

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum SessionRecording {
    #[default]
    Off,
    Digests,
    CompactCheckpoint,
}

#[derive(Clone)]
pub struct SessionRecord {
    pub shape: Value,
    pub shape_hash: String,
    pub params: Value,
    pub messages: Vec<String>,
    /// Digest and original text-only source, with cache directives detached.
    pub checkpoint: Vec<(String, Value)>,
    pub cache_control: Vec<Value>,
    pub request_digest: String,
}

impl std::fmt::Debug for SessionRecord {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SessionRecord")
            .field("message_count", &self.messages.len())
            .finish_non_exhaustive()
    }
}

fn digest(mut value: Value) -> Option<String> {
    value.sort_all_objects();
    Some(format!(
        "{:x}",
        Sha256::digest(serde_json::to_vec(&value).ok()?)
    ))
}

fn detach_control(block: &mut Value, path: Value, controls: &mut Vec<Value>) {
    if let Some(value) = block
        .as_object_mut()
        .and_then(|o| o.shift_remove("cache_control"))
    {
        controls.push(json!({"path":path,"value":value}));
    }
}

impl SessionRecord {
    pub(super) fn from_request(
        request: &crate::ProviderRequest,
        mode: SessionRecording,
    ) -> Option<Self> {
        // Apply source-string overrides with the same codec as the actual
        // request. Fail closed on any unrepresentable UTF-16, without
        // inventing a hash over replacement characters.
        let bytes = request.wire_body_bytes().ok()?;
        let body = serde_json::from_slice(&bytes).ok()?;
        let betas = request
            .headers
            .iter()
            .filter(|(key, _)| key.eq_ignore_ascii_case("anthropic-beta"))
            .flat_map(|(_, value)| value.split(',').map(str::trim))
            .filter(|item| !item.is_empty())
            .collect::<Vec<_>>();
        Self::from_wire(body, &betas, mode)
    }

    fn from_wire(mut body: Value, betas: &[&str], mode: SessionRecording) -> Option<Self> {
        let object = body.as_object_mut()?;
        object.shift_remove("metadata");
        object.shift_remove("safeguards");
        object.shift_remove("stream");
        let system = object.get_mut("system")?.as_array_mut()?;
        if !system
            .first()?
            .get("text")?
            .as_str()?
            .starts_with("x-anthropic-billing-header:")
        {
            return None;
        }
        system.remove(0);
        // Reject extra request parameters instead of persisting arbitrary
        // provider fields or reporting a digest over an incomplete request.
        let mut params = json!({"model":object.get("model")?.as_str()?, "betas":betas});
        for (key, value) in object.iter() {
            match key.as_str() {
                "model" | "system" | "tools" | "messages" => (),
                "max_tokens" | "thinking" | "context_management" | "output_config"
                | "temperature" | "tool_choice" => params[key] = value.clone(),
                _ => return None,
            }
        }
        // The transcript uses the block form even when the provider's
        // historical user messages use their shorter scalar representation.
        let mut scalars = std::collections::HashSet::new();
        for (index, message) in object
            .get_mut("messages")?
            .as_array_mut()?
            .iter_mut()
            .enumerate()
        {
            let content = message.get_mut("content")?;
            if content.is_string() {
                if mode == SessionRecording::CompactCheckpoint {
                    scalars.insert(index);
                }
                *content = json!([{"type":"text","text":content.take()}]);
            }
        }
        object.insert("betas".into(), json!(betas));
        let request_digest = digest(body.clone())?;
        let mut cache_control = Vec::new();
        for key in ["system", "tools"] {
            for (i, block) in body.get_mut(key)?.as_array_mut()?.iter_mut().enumerate() {
                detach_control(block, json!([key, i]), &mut cache_control);
            }
        }
        let shape = json!({"system":body["system"],"tools":body["tools"]});
        let shape_hash = digest(shape.clone())?;
        let mut messages = Vec::new();
        let mut checkpoint = Vec::new();
        for (i, message) in body
            .get_mut("messages")?
            .as_array_mut()?
            .iter_mut()
            .enumerate()
        {
            if let Some(content) = message.get_mut("content")?.as_array_mut() {
                for (j, block) in content.iter_mut().enumerate() {
                    detach_control(
                        block,
                        json!(["messages", i, "content", j]),
                        &mut cache_control,
                    );
                }
            }
            // Keep media, tool payloads and arbitrary provider extensions
            // out of local text checkpoints. Their digest still participates.
            if mode == SessionRecording::CompactCheckpoint
                && message.as_object()?.len() == 2
                && matches!(message["role"].as_str(), Some("assistant" | "user"))
                && message["content"].as_array()?.iter().all(|b| {
                    b["type"] == "text"
                        && b["text"].is_string()
                        && b.as_object().is_some_and(|o| o.len() == 2)
                })
            {
                let hash = digest(message.clone())?;
                if scalars.contains(&i) {
                    message["content"] = message["content"][0]["text"].take();
                }
                checkpoint.push((hash.clone(), message.take()));
                messages.push(hash);
            } else {
                messages.push(digest(message.take())?);
            }
        }
        Some(Self {
            shape,
            shape_hash,
            params,
            messages,
            checkpoint,
            cache_control,
            request_digest,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn session_receipt_is_ordered_and_discards_identity_and_message_text() {
        let body = json!({
            "model":"m","system":[{"type":"text","text":"x-anthropic-billing-header: private"},
               {"type":"text","text":"role","cache_control":{"type":"ephemeral"}}],
            "tools":[],"metadata":{"user_id":"private"},"max_tokens":16,
            "messages":[{"role":"user","content":[{"type":"text","text":"private","cache_control":{"type":"ephemeral"}}]}]
        });
        let record =
            SessionRecord::from_wire(body.clone(), &["b", "a"], SessionRecording::Digests).unwrap();
        assert_eq!(
            record.cache_control[1]["path"],
            json!(["messages", 0, "content", 0])
        );
        assert_eq!(record.params["betas"], json!(["b", "a"]));
        assert!(!format!("{record:?} {} {}", record.shape, record.params).contains("private"));
        assert_eq!(
            record.messages[0],
            digest(json!({"content":[{"text":"private","type":"text"}],"role":"user"})).unwrap()
        );
        assert!(record.checkpoint.is_empty());
        let mut protected = body.clone();
        protected["safeguards"] =
            json!([{"type":"dangerous_tool_use","classifier_context":{"data":"private"}}]);
        let checkpoint =
            SessionRecord::from_wire(protected, &["b", "a"], SessionRecording::CompactCheckpoint)
                .unwrap();
        assert_eq!(checkpoint.request_digest, record.request_digest);
        assert_eq!(checkpoint.checkpoint[0].0, record.messages[0]);
        assert_eq!(
            checkpoint.checkpoint[0].1,
            json!({"role":"user","content":[{"type":"text","text":"private"}]})
        );
        assert!(!format!("{checkpoint:?}").contains("private"));
        let mut unknown = body;
        unknown["provider_specific"] = json!("private");
        assert!(SessionRecord::from_wire(unknown, &[], SessionRecording::Digests).is_none());
    }
}
