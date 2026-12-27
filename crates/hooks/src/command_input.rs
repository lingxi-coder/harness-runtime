//! Stream-JSON command hooks use the base-first field order observed in
//! Claude Code 2.1.358. Keep other transports' payloads and the actual hook
//! context independent from this external view.

use crate::{HookContext, HookEvent};
use lingxi_core::types::utf16_json::Utf16JsonProjection as Json;

pub(super) fn project(event: &HookEvent, ctx: &HookContext, body: String) -> Option<String> {
    let model_event = matches!(
        event,
        HookEvent::PreToolUse { .. }
            | HookEvent::PostToolUse { .. }
            | HookEvent::PostToolUseFailure { .. }
            | HookEvent::PermissionRequest { .. }
            | HookEvent::SubagentStop { .. }
    );
    let omit_mode = matches!(
        event,
        HookEvent::SessionStart { .. }
            | HookEvent::SessionEnd { .. }
            | HookEvent::SubagentStart { .. }
    );
    if !model_event && !omit_mode && !matches!(event, HookEvent::UserPromptSubmit { .. }) {
        return Some(body);
    }

    let mut source = Json::parse(&body).ok()?;
    // The SDK task and tool result use the bare UUID. Keep the actual
    // transcript path, which can contain the prefixed product file name.
    if let Some(agent) = source
        .string_at("/agent_id")
        .and_then(lingxi_core::types::AgentId::parse_prefixed)
    {
        source
            .set_field("agent_id", agent.as_uuid().to_string().into())
            .ok()?;
    }
    if omit_mode {
        source.remove_field("permission_mode").ok()?;
    }
    if matches!(event, HookEvent::PostToolUse { tool_name, .. } if matches!(tool_name.as_str(), "Agent" | "Task"))
        && source.string_at("/tool_response/status") == Some("completed")
        && source.string_at("/tool_response/agentId").is_some()
    {
        let data = source.subprojection("/tool_response").ok()?;
        source
            .set_field("tool_response", crate::agent_result::completed(&data))
            .ok()?;
    }
    let mut ordered = source
        .pick_object_fields(&[
            "session_id",
            "transcript_path",
            "cwd",
            "scratchpad_dir",
            "prompt_id",
            "permission_mode",
            "agent_id",
            "agent_type",
            "effort",
        ])
        .ok()?;
    if model_event {
        if let Some(selection) = &ctx.model_selection {
            ordered
                .set_field("model", selection.model.as_str().into())
                .ok()?;
        }
        if let Some(size) = ctx.stop_context_window_tokens {
            ordered
                .set_field(
                    "context_window",
                    Json::plain(serde_json::json!({"context_window_size": size})),
                )
                .ok()?;
        }
    }
    // Existing keys retain their positions. Preserve all event extensions
    // and exact nested tool input/output, including unpaired UTF-16 units.
    ordered.merge_object_projection(&source).ok()?;
    ordered.to_json_string().ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{hook_payload::EffortLevel, HookModelSelection};
    use lingxi_core::types::{AgentId, SessionId, ToolUseId};

    fn input(event: HookEvent, ctx: &HookContext) -> String {
        let (_, body) = super::super::build_envelope_body(&event, ctx).unwrap();
        project(&event, ctx, body).unwrap()
    }

    #[test]
    fn native_358_eight_command_inputs_match_capture() {
        let lines = include_str!("../../../scripts/tests/fixtures/agent_sdk_358/hook-inputs.jsonl");
        let recorded: Vec<_> = lines
            .lines()
            .map(|line| Json::parse(line).unwrap())
            .collect();
        let session_id =
            SessionId::parse_prefixed(recorded[0].string_at("/session_id").unwrap()).unwrap();
        let agent_id = AgentId::new();
        // LingXi owns the child ID. Substitute only that identity, including
        // its occurrence inside the captured transcript filename.
        let native_id = recorded[3].string_at("/agent_id").unwrap();
        let expected = lines.replace(native_id, &agent_id.as_uuid().to_string());
        let tool_input = recorded[2].subprojection("/tool_input").unwrap();
        let tool_use_id = ToolUseId::from("tool_headless_1");
        let post = Json::parse(expected.lines().nth(5).unwrap()).unwrap();
        let mut tool_output = post.subprojection("/tool_response").unwrap();
        let duration = serde_json::from_str(
            &post
                .subprojection("/duration_ms")
                .unwrap()
                .to_json_string()
                .unwrap(),
        )
        .unwrap();
        for key in ["subagentStopHooksOwned", "subagentHooksFired"] {
            tool_output
                .set_field(key, Json::plain(serde_json::json!(true)))
                .unwrap();
        }
        let mut ctx = HookContext {
            session_id,
            cwd: recorded[0].string_at("/cwd").unwrap().into(),
            transcript_path: recorded[0].string_at("/transcript_path").unwrap().into(),
            permission_mode: Some("dontAsk".into()),
            model_selection: Some(HookModelSelection {
                model: "claude-sonnet-5-5".into(),
                model_profile: None,
            }),
            ..Default::default()
        };
        let mut actual = Vec::new();
        actual.push(input(
            HookEvent::SessionStart {
                session_id,
                source: "startup".into(),
            },
            &ctx,
        ));
        ctx.prompt_id = Some(recorded[1].string_at("/prompt_id").unwrap().to_owned());
        actual.push(input(
            HookEvent::UserPromptSubmit {
                prompt: "AGENT_PARENT: delegate and finish.".into(),
            },
            &ctx,
        ));
        ctx.effort = Some(EffortLevel::new("medium"));
        ctx.stop_context_window_tokens = Some(1_000_000);
        actual.push(input(
            HookEvent::PreToolUse {
                tool_name: "Agent".into(),
                tool_input: tool_input.clone(),
                tool_use_id: tool_use_id.clone(),
            },
            &ctx,
        ));
        ctx.agent_id = Some(agent_id);
        ctx.agent_type = Some("general-purpose".into());
        ctx.effort = None;
        actual.push(input(
            HookEvent::SubagentStart {
                agent_id,
                agent_type: "general-purpose".into(),
                parent_agent_id: None,
            },
            &ctx,
        ));
        ctx.effort = Some(EffortLevel::new("medium"));
        ctx.agent_transcript_path = Some(
            recorded[4]
                .string_at("/agent_transcript_path")
                .unwrap()
                .replace(native_id, &agent_id.as_uuid().to_string())
                .into(),
        );
        ctx.background_tasks = Some(vec![]);
        ctx.session_crons = Some(vec![]);
        ctx.last_assistant_message = Some("CHILD Ω 😀 e\u{301}\r\nSecond line.".into());
        actual.push(input(
            HookEvent::SubagentStop {
                agent_id,
                agent_type: "general-purpose".into(),
                status: "completed".into(),
            },
            &ctx,
        ));
        ctx.agent_id = None;
        ctx.agent_type = None;
        ctx.agent_transcript_path = None;
        actual.push(input(
            HookEvent::PostToolUse {
                tool_name: "Agent".into(),
                tool_input,
                tool_output,
                tool_use_id,
                duration_ms: Some(duration),
            },
            &ctx,
        ));
        ctx.last_assistant_message = Some("PARENT_DONE".into());
        actual.push(input(
            HookEvent::Stop {
                reason: "end_turn".into(),
            },
            &ctx,
        ));
        ctx.effort = None;
        actual.push(input(
            HookEvent::SessionEnd {
                session_id,
                reason: "other".into(),
            },
            &ctx,
        ));
        assert_eq!(format!("{}\n", actual.join("\n")), expected);
    }

    #[test]
    fn native_358_command_base_and_optional_route_fields() {
        let ctx = HookContext {
            session_id: SessionId::new(),
            transcript_path: "/t".into(),
            cwd: "/work".into(),
            permission_mode: Some("dontAsk".into()),
            model_selection: Some(HookModelSelection {
                model: "selected".into(),
                model_profile: Some("private-profile".into()),
            }),
            ..Default::default()
        };
        let base = format!(
            r#"{{"session_id":"{}","transcript_path":"/t","cwd":"/work""#,
            ctx.session_id.as_uuid()
        );
        let start = HookEvent::SessionStart {
            session_id: ctx.session_id,
            source: "startup".into(),
        };
        let (_, ordinary) = super::super::build_envelope_body(&start, &ctx).unwrap();
        assert!(ordinary.contains(r#""permission_mode":"dontAsk""#));
        assert_eq!(
            input(start, &ctx),
            format!(r#"{base},"hook_event_name":"SessionStart","source":"startup"}}"#)
        );
        let ctx = HookContext {
            prompt_id: Some("pid".into()),
            ..ctx
        };
        let base = format!(r#"{base},"prompt_id":"pid""#);
        assert_eq!(
            input(
                HookEvent::SessionEnd {
                    session_id: ctx.session_id,
                    reason: "other".into()
                },
                &ctx
            ),
            format!(r#"{base},"hook_event_name":"SessionEnd","reason":"other"}}"#)
        );
        assert_eq!(
            input(
                HookEvent::UserPromptSubmit {
                    prompt: "hello 🌿".into()
                },
                &ctx
            ),
            format!(
                r#"{base},"permission_mode":"dontAsk","hook_event_name":"UserPromptSubmit","prompt":"hello 🌿"}}"#
            )
        );
        let agent_id = AgentId::new();
        let agent = agent_id.as_uuid();
        assert_eq!(
            input(
                HookEvent::SubagentStart {
                    agent_id,
                    agent_type: "general-purpose".into(),
                    parent_agent_id: None
                },
                &ctx
            ),
            format!(
                r#"{base},"agent_id":"{agent}","agent_type":"general-purpose","hook_event_name":"SubagentStart"}}"#
            )
        );
        let ctx = HookContext {
            effort: Some(EffortLevel::new("medium")),
            stop_context_window_tokens: Some(123456),
            agent_transcript_path: Some("/child".into()),
            ..ctx
        };
        let route = r#""effort":{"level":"medium"},"model":"selected","context_window":{"context_window_size":123456}"#;
        assert_eq!(
            input(
                HookEvent::SubagentStop {
                    agent_id,
                    agent_type: "general-purpose".into(),
                    status: "completed".into()
                },
                &ctx
            ),
            format!(
                r#"{base},"permission_mode":"dontAsk","agent_id":"{agent}","agent_type":"general-purpose",{route},"hook_event_name":"SubagentStop","stop_hook_active":false,"agent_transcript_path":"/child"}}"#
            )
        );
        let permission = HookEvent::PermissionRequest {
            tool_name: "Bash".into(),
            tool_input: Json::parse(r#"{"command":"printf HOOK_TOOL_OK"}"#).unwrap(),
            reason: "local permission prompt".into(),
        };
        let permission_ctx = HookContext {
            permission_mode: Some("default".into()),
            ..ctx.clone()
        };
        let (_, ordinary) =
            super::super::build_envelope_body(&permission, &permission_ctx).unwrap();
        assert!(!ordinary.contains(r#""context_window""#));
        assert_eq!(
            input(permission, &permission_ctx),
            format!(
                r#"{base},"permission_mode":"default",{route},"hook_event_name":"PermissionRequest","tool_name":"Bash","tool_input":{{"command":"printf HOOK_TOOL_OK"}}}}"#
            )
        );
        let failure = HookEvent::PostToolUseFailure {
            tool_name: "Bash".into(),
            tool_input: Json::parse(r#"{"command":"exit 7"}"#).unwrap(),
            tool_use_id: ToolUseId::from("tool_headless_1"),
            error: "Exit code 7".into(),
            duration_ms: Some(199),
        };
        assert_eq!(
            input(
                failure,
                &HookContext {
                    tool_was_interrupted: Some(false),
                    ..ctx.clone()
                }
            ),
            format!(
                r#"{base},"permission_mode":"dontAsk",{route},"hook_event_name":"PostToolUseFailure","tool_name":"Bash","tool_input":{{"command":"exit 7"}},"tool_use_id":"tool_headless_1","error":"Exit code 7","is_interrupt":false,"duration_ms":199}}"#
            )
        );
        let tool_input = Json::parse(r#"{"description":"\ud800","isolation":"remote"}"#).unwrap();
        let pre = HookEvent::PreToolUse {
            tool_name: "Agent".into(),
            tool_input: tool_input.clone(),
            tool_use_id: ToolUseId::from("tool"),
        };
        assert_eq!(
            input(pre, &ctx),
            format!(
                r#"{base},"permission_mode":"dontAsk",{route},"hook_event_name":"PreToolUse","tool_name":"Agent","tool_input":{{"description":"\ud800","isolation":"remote"}},"tool_use_id":"tool"}}"#
            )
        );
        let post = HookEvent::PostToolUse {
            tool_name: "Agent".into(),
            tool_input,
            tool_use_id: ToolUseId::from("tool"),
            tool_output: Json::parse(r#"{"content":"\udfff"}"#).unwrap(),
            duration_ms: Some(3),
        };
        assert_eq!(
            input(post, &ctx),
            format!(
                r#"{base},"permission_mode":"dontAsk",{route},"hook_event_name":"PostToolUse","tool_name":"Agent","tool_input":{{"description":"\ud800","isolation":"remote"}},"tool_response":{{"content":"\udfff"}},"tool_use_id":"tool","duration_ms":3}}"#
            )
        );
    }
}
