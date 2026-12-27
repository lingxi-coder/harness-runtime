//! Shared rendering and transcript attribution of completed Agent tool results.
use lingxi_core::host::handback::{handback_indent_units, HANDBACK_FRAME};
use lingxi_core::types::utf16_json::Utf16JsonProjection;

/// These agents omit the trailer unless they kept a worktree.
pub const ONE_SHOT_BUILTIN_AGENT_TYPES: &[&str] = &["Explore", "Plan"];

/// Format the exact optional continuation and usage block.
#[must_use]
pub fn completed_trailer(
    agent_id: &str,
    agent_type: &str,
    total_tokens: u64,
    total_tool_use_count: u64,
    total_duration_ms: u64,
    worktree_info: Option<(&str, &str)>,
    can_continue_agent: bool,
) -> Option<String> {
    // One-shot built-ins skip the trailer when there is no worktree info
    // (AgentTool.tsx:1356). A KEPT worktree (the agent made changes) appends its
    // path + branch (byte-exact `\nworktreePath: …\nworktreeBranch: …`,
    // AgentTool.tsx:1368-1370) right before the `<usage>` block; `None` (no
    // worktree, or a clean one that was removed) keeps the trailer empty.
    let worktree_info_text = match worktree_info {
        Some((path, branch)) if !path.is_empty() => {
            let branch = if branch.is_empty() {
                String::new()
            } else {
                format!("\nworktreeBranch: {branch}")
            };
            format!("\nworktreePath: {path}{branch}")
        }
        _ => String::new(),
    };
    let is_one_shot = ONE_SHOT_BUILTIN_AGENT_TYPES.contains(&agent_type);
    if is_one_shot && worktree_info_text.is_empty() {
        return None;
    }

    // Trailer (AgentTool.tsx:1366-1372): agentId/SendMessage hint + worktree +
    // <usage> block, appended after the content blocks. v2.1.185 renamed the
    // token key `total_tokens` → `subagent_tokens` (binary off 202120031;
    // confirmed live in subagent result trailers); the leaked TS still shows the
    // old `total_tokens`, so the binary is canonical here.
    let continuation = if can_continue_agent {
        format!(" (use SendMessage with to: '{agent_id}', summary: '<5-10 word recap>' to continue this agent)")
    } else {
        String::new()
    };
    let trailer = format!(
        "agentId: {agent_id}{continuation}{worktree_info_text}\n<usage>subagent_tokens: {total_tokens}\ntool_uses: {total_tool_use_count}\nduration_ms: {total_duration_ms}</usage>"
    );
    Some(trailer)
}

/// Native 2.1.358 transcript and SDK spans for a single foreground report.
/// Only attribute a report that still matches the final, post-hook text.
#[must_use]
pub fn agent_report_parts(
    result: &Utf16JsonProjection,
    model_text: &Utf16JsonProjection,
) -> Option<Utf16JsonProjection> {
    use serde_json::json;
    if result.string_at("/status") != Some("completed")
        || result.contains_property("error")
        || result.number_at("/harnessNoteCount") != Some(0.0)
        || result.number_at("/harnessTailCount") != Some(0.0)
        || result.array_len("/content") != Some(1)
        || result.string_at("/content/0/type") != Some("text")
    {
        return None;
    }
    let id = result.string_at("/agentId")?;
    let prefix: Vec<_> = HANDBACK_FRAME
        .encode_utf16()
        .chain([u16::from(b'\n')])
        .collect();
    let report = handback_indent_units(result.at_pointer("/content/0/text")?.code_units()?);
    let suffix = model_text
        .at_pointer("")?
        .code_units()?
        .strip_prefix(prefix.as_slice())?
        .strip_prefix(report.as_slice())?;
    let mut parts = vec![
        json!({"kind":"note","length":0}),
        json!({"kind":"wording","length":prefix.len()}),
        json!({"kind":"report","length":report.len()}),
    ];
    let role = result.string_at("/agentType")?;
    let path = result
        .string_at("/worktreePath")
        .filter(|path| !path.is_empty());
    if ONE_SHOT_BUILTIN_AGENT_TYPES.contains(&role) && path.is_none() {
        if !suffix.is_empty() {
            return None;
        }
    } else {
        let count = |field| {
            let n = result.number_at(field)?;
            (n >= 0.0 && n.fract() == 0.0 && n <= 9_007_199_254_740_991.0).then_some(n as u64)
        };
        let expected = completed_trailer(
            id,
            role,
            count("/totalTokens")?,
            count("/totalToolUseCount")?,
            count("/totalDurationMs")?,
            path.map(|path| {
                (
                    path,
                    result.string_at("/worktreeBranch").unwrap_or_default(),
                )
            }),
            result.at_pointer("/canContinueAgent")?.as_bool()?,
        )?;
        let trailer = suffix.strip_prefix(&[u16::from(b'\n')])?;
        if !trailer.iter().copied().eq(expected.encode_utf16()) {
            return None;
        }
        parts.push(json!({"kind":"other","length":1}));
        parts.push(json!({"kind":"wording","length":trailer.len()}));
    }
    Some(Utf16JsonProjection::plain(serde_json::Value::Array(parts)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use lingxi_core::host::handback::handback_frame;

    #[test]
    fn native_358_agent_report_parts_reject_modified_usage_and_wrong_worktree() {
        let mut result = Utf16JsonProjection::plain(serde_json::json!({
            "status":"completed", "agentId":"a", "agentType":"Plan",
            "harnessNoteCount":0, "harnessTailCount":0,
            "content":[{"type":"text","text":"ok"}], "canContinueAgent":true,
            "totalTokens":10, "totalToolUseCount":1, "totalDurationMs":99
        }));
        let trailer =
            completed_trailer("a", "Plan", 10, 1, 99, Some(("/work", "topic")), true).unwrap();
        let text = format!("{}\n{trailer}", handback_frame("ok"));
        assert!(agent_report_parts(&result, &text.clone().into()).is_none());
        result.set_field("worktreePath", "/work".into()).unwrap();
        result.set_field("worktreeBranch", "topic".into()).unwrap();
        assert!(agent_report_parts(&result, &text.clone().into()).is_some());
        for changed in [
            text.replace("99", "98"),
            text.replace("/work", "/other"),
            text.replace("topic", "other"),
            text.replace("to: 'a'", "to: 'b'"),
        ] {
            assert!(agent_report_parts(&result, &changed.into()).is_none());
        }
    }
    #[test]
    fn native_358_agent_report_parts_cover_one_shot_and_exact_utf16() {
        let mut result = Utf16JsonProjection::parse(
            r#"{"status":"completed","agentId":"a1","agentType":"Explore","harnessNoteCount":0,"harnessTailCount":0,"content":[{"type":"text","text":"CHILD Ω 😀 e\u0301\r\nSecond line."}]}"#,
        )
        .unwrap();
        let text =
            Utf16JsonProjection::from(handback_frame("CHILD Ω 😀 e\u{0301}\r\nSecond line."));
        for role in ["Explore", "Plan"] {
            result.set_field("agentType", role.into()).unwrap();
            assert_eq!(
                agent_report_parts(&result, &text)
                    .unwrap()
                    .to_json_string()
                    .unwrap(),
                r#"[{"kind":"note","length":0},{"kind":"wording","length":475},{"kind":"report","length":30}]"#
            );
        }
        result.set_field("agentType", "custom".into()).unwrap();
        assert!(agent_report_parts(&result, &text).is_none());
        result.set_field("agentType", "Plan".into()).unwrap();
        result
            .set_string_units("/content/0/text", &[0xd800])
            .unwrap();
        let mut rendered = Utf16JsonProjection::from(handback_frame("\u{fffd}"));
        assert!(agent_report_parts(&result, &rendered).is_none());
        let mut units = rendered.string_units("").unwrap();
        *units.last_mut().unwrap() = 0xd800;
        rendered.set_string_units("", &units).unwrap();
        let parts = agent_report_parts(&result, &rendered).unwrap();
        assert_eq!(parts.number_at("/2/length"), Some(3.0));
    }
}
