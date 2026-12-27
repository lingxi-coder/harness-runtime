//! Per-query accounting for the native SDK result after a hook refuses a tool.
//! Retain only IDs and classifications, never tool input or command output.
use super::{json, Utf16JsonProjection, Value};
use std::collections::HashMap;

#[derive(Clone, Copy)]
enum Effect {
    ReadOnly,
    Sent,
    MayChange,
}

impl Effect {
    fn classify(tool: &str, input: &Utf16JsonProjection) -> Self {
        match tool {
            "Read" | "Glob" | "Grep" | "ToolSearch" | "TaskGet" | "TaskList" => Self::ReadOnly,
            "SendMessage" => Self::Sent,
            "Bash"
                if input.string_at("/command").is_some_and(|command| {
                    use tool_shell::read_only::{check_read_only, command_has_any_cd};
                    check_read_only(command, command_has_any_cd(command)).is_read_only()
                }) =>
            {
                Self::ReadOnly
            }
            _ => Self::MayChange,
        }
    }
}

#[derive(Default)]
pub(super) struct HookCalls {
    calls: HashMap<String, Effect>,
    hook_refused: bool,
}

impl HookCalls {
    pub(super) fn observe(&mut self, id: &str, name: &str, input: &Utf16JsonProjection) {
        self.calls
            .insert(id.to_owned(), Effect::classify(name, input));
    }

    pub(super) fn refused(&mut self) {
        self.hook_refused = true;
    }

    pub(super) fn summary(&self, denials: &Value) -> Option<Value> {
        if !self.hook_refused {
            return None;
        }
        let mut calls = self.calls.clone();
        let mut refused = [0usize; 3];
        let mut accepted = [0usize; 3];
        for denial in denials.as_array()? {
            let id = denial["tool_use_id"].as_str()?;
            let effect = calls.remove(id).unwrap_or_else(|| {
                Effect::classify(
                    denial["tool_name"].as_str().unwrap_or_default(),
                    &Utf16JsonProjection::plain(denial["tool_input"].clone()),
                )
            });
            refused[effect as usize] += 1;
        }
        for effect in calls.into_values() {
            accepted[effect as usize] += 1;
        }
        let counts = |[read_only, sent, may_change]: [usize; 3]| json!({"read_only":read_only,"sent":sent,"may_change":may_change});
        Some(json!({"refused":counts(refused),"not_refused":counts(accepted)}))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hook_summary_separates_refused_and_executed_calls() {
        let mut calls = HookCalls::default();
        let input = json!({"command":"printf HOOK_TOOL_OK"});
        let denials = json!([{"tool_use_id":"a","tool_name":"Bash","tool_input":input}]);
        assert!(calls.summary(&denials).is_none());
        calls.refused();
        calls.observe("a", "Bash", &Utf16JsonProjection::plain(input));
        calls.observe("b", "Write", &Utf16JsonProjection::plain(json!({})));
        let report = calls.summary(&denials).unwrap();
        assert_eq!(
            report.to_string(),
            r#"{"refused":{"read_only":1,"sent":0,"may_change":0},"not_refused":{"read_only":0,"sent":0,"may_change":1}}"#
        );
    }
}
