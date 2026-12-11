//! Read the current session goal through the local goal-tools host.

use super::propose_goal::PROPOSE_GOAL_FLAG;
use async_trait::async_trait;
use lingxi_core::host::goal::GoalProposalHost;
use lingxi_core::types::utf16_json::Utf16JsonProjection;
use once_cell::sync::Lazy;
use permission::{PermissionDecisionReason, PermissionResult};
use serde_json::json;
use std::sync::Arc;
use tool_api::context::ToolUseContext;
use tool_api::progress::ToolProgressSender;
use tool_api::tool_trait::{
    generated_builtin_schema, source_text_projection_units, DescriptionOptions, PromptOptions,
    Tool, ToolCallResult, ToolError, ToolInputRepairMetadata, ToolInputRepairSchema,
    ToolInputSchemaProvenance, ToolStaticContext,
};

const DESCRIPTION: &str =
    "Read the /goal stop check's condition and the evaluator's last reason it isn't met";
const PROMPT: &str = "Read the session goal — the stop check that keeps you working until a separate evaluator confirms its condition is met — and the evaluator's last reason it isn't met. Says so when no goal is active. Use this when you have lost track of the goal, for example after the conversation was summarized.";

static INPUT_SCHEMA: Lazy<Utf16JsonProjection> = Lazy::new(|| {
    generated_builtin_schema(&json!({
        "$schema": "https://json-schema.org/draft/2020-12/schema",
        "type": "object",
        "properties": {},
        "additionalProperties": false
    }))
});
static OUTPUT_SCHEMA: Lazy<Utf16JsonProjection> = Lazy::new(|| {
    generated_builtin_schema(&json!({
        "type": "object",
        "properties": {
            "condition": {
                "type": ["string", "null"],
                "description": "The goal condition, or null when no goal is active"
            },
            "lastReason": {
                "type": "string",
                "description": "The evaluator's last reason the goal isn't met"
            },
            "paused": {
                "type": "boolean",
                "description": "Whether the goal is paused until the user's next message"
            }
        },
        "required": ["condition"]
    }))
});

pub(crate) struct GetGoalTool {
    pub(crate) host: Option<Arc<dyn GoalProposalHost>>,
}

#[async_trait]
impl Tool for GetGoalTool {
    fn name(&self) -> &str {
        "GetGoal"
    }

    fn search_hint(&self) -> Option<Utf16JsonProjection> {
        Some("read the current session goal and its last check (get_goal)".into())
    }

    fn input_schema(&self) -> &Utf16JsonProjection {
        &INPUT_SCHEMA
    }

    fn input_repair_metadata(&self) -> ToolInputRepairMetadata {
        ToolInputRepairMetadata::Known {
            schema: ToolInputRepairSchema::Advertised,
            schema_provenance: ToolInputSchemaProvenance::GeneratedBuiltin,
            exempt_top_level_keys: None,
        }
    }

    fn native_input_validation(&self) -> bool {
        true
    }

    fn output_schema(&self) -> Option<&Utf16JsonProjection> {
        Some(&OUTPUT_SCHEMA)
    }

    fn is_enabled(&self, ctx: &ToolStaticContext) -> bool {
        ctx.feature_flags
            .get(PROPOSE_GOAL_FLAG)
            .copied()
            .unwrap_or_else(|| telemetry::flag_bool(PROPOSE_GOAL_FLAG, false))
            && self.host.as_ref().is_some_and(|host| host.is_available())
    }

    fn should_defer(&self) -> bool {
        true
    }

    fn max_result_size_chars(&self) -> usize {
        50_000
    }

    fn is_concurrency_safe(&self, _: &Utf16JsonProjection) -> bool {
        true
    }

    fn is_read_only(&self, _: &Utf16JsonProjection) -> bool {
        true
    }

    async fn check_permissions(
        &self,
        _: &Utf16JsonProjection,
        _: &ToolUseContext,
    ) -> PermissionResult {
        PermissionResult::Allow {
            reason: PermissionDecisionReason::Other {
                reason: "GetGoal reads only the owning session goal".into(),
            },
            updated_input: None,
            update_destination: None,
            metadata: Default::default(),
        }
    }

    async fn description(&self, _: &Utf16JsonProjection, _: &DescriptionOptions) -> String {
        DESCRIPTION.into()
    }

    async fn prompt(&self, _: &PromptOptions) -> Utf16JsonProjection {
        PROMPT.into()
    }

    fn map_result_text(&self, result: &Utf16JsonProjection) -> Option<Utf16JsonProjection> {
        let Some(condition) = result.string_units("/condition") else {
            return Some("No goal set with /goal or SetGoal is active.".into());
        };
        let mut units: Vec<u16> = "Session goal: ".encode_utf16().collect();
        units.extend(condition);
        if result
            .get_property("paused")
            .and_then(|value| value.as_bool())
            == Some(true)
        {
            units.extend("\nIt is paused until the user's next message.".encode_utf16());
        }
        if let Some(reason) = result.string_units("/lastReason") {
            units.extend("\nThe evaluator's last reason it isn't met: ".encode_utf16());
            units.extend(reason);
        }
        Some(source_text_projection_units(&units))
    }

    async fn call(
        &self,
        _: Utf16JsonProjection,
        ctx: ToolUseContext,
        _: ToolProgressSender,
    ) -> Result<ToolCallResult, ToolError> {
        let host = self
            .host
            .as_ref()
            .filter(|host| !ctx.is_scheduled_turn && host.is_available())
            .ok_or_else(|| {
                ToolError::InvalidInput(
                    "Goal tools are only available in interactive local sessions.".into(),
                )
            })?;
        let goal = host.active_goal().await;
        let mut fields = vec![(
            "condition".into(),
            goal.as_ref().map_or_else(
                || Utf16JsonProjection::parse("null").expect("valid JSON null"),
                |goal| goal.condition.clone(),
            ),
        )];
        if let Some(goal) = goal {
            if let Some(reason) = goal.last_reason {
                fields.push(("lastReason".into(), reason));
            }
            if host.pause_reason(goal.set_at).await.is_some() {
                fields.push(("paused".into(), Utf16JsonProjection::parse("true").unwrap()));
            }
        }
        let data = Utf16JsonProjection::object(fields).expect("goal fields are valid JSON");
        let model_content = self.map_result_text(&data);
        let mut result = ToolCallResult::from_data(data);
        result.model_content = model_content;
        Ok(result)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn goal_read_result_preserves_its_source_text() {
        let tool = GetGoalTool { host: None };
        let input = Utf16JsonProjection::parse(
            r#"{"condition":"a\ud800b","lastReason":"first\nsecond","paused":true}"#,
        )
        .unwrap();
        let output = tool
            .map_result_text(&input)
            .unwrap()
            .string_units("")
            .unwrap();
        let mut expected: Vec<u16> = "Session goal: a".encode_utf16().collect();
        expected.push(0xd800);
        expected.extend("b\nIt is paused until the user's next message.\nThe evaluator's last reason it isn't met: first\nsecond".encode_utf16());
        assert_eq!(output, expected);

        let absent = Utf16JsonProjection::parse(r#"{"condition":null}"#).unwrap();
        assert_eq!(
            tool.map_result_text(&absent).unwrap().string_at(""),
            Some("No goal set with /goal or SetGoal is active.")
        );
    }
}
