//! Import a caller-selected CLI transcript as conversation history only.

use super::{
    projection_branch_error, publish_transcript, BranchError, BranchResult, PublishedBranch,
    RenderedBranch,
};
use crate::jsonl::{
    build_conversation_chain, is_transcript_message_type, session_path, JsonlMessage,
};
use lingxi_core::types::utf16_json::Utf16JsonProjection as Row;
use serde_json::json;
use std::{collections::HashSet, path::Path};
use uuid::Uuid;

/// Publish an independent code session from explicitly selected, read-only CLI
/// history. The caller owns the target lease and checks source recovery. The
/// source has no authority over the new workspace, permission or model settings.
pub async fn import_cli_session(
    home: &Path,
    cwd: &str,
    source: Uuid,
    target: Uuid,
    content: &str,
) -> Result<PublishedBranch, BranchError> {
    let rendered = render_import(home, cwd, source, target, content)?;
    let authority = publish_transcript(home, cwd, &rendered).await?;
    Ok(PublishedBranch {
        result: rendered.result,
        content: rendered.content,
        authority,
    })
}

fn invalid(detail: &str) -> BranchError {
    BranchError::Io(std::io::Error::new(std::io::ErrorKind::InvalidData, detail))
}

// Preserve the captured key order and exact UTF-16 contents. Omit live settings,
// provider routes, hook/skill activations, resources and host recovery records.
const HISTORY_FIELDS: &[&str] = &[
    "type",
    "parentUuid",
    "isSidechain",
    "uuid",
    "timestamp",
    "cwd",
    "sessionId",
    "session_id",
    "entrypoint",
    "version",
    "userType",
    "gitBranch",
    "message",
    "isCompactSummary",
    "isMeta",
    "isVisibleInTranscriptOnly",
    "sourceToolAssistantUUID",
    "toolUseResult",
    "toolResultScreened",
    "permissionDecision",
    "toolDenialKind",
    "promptId",
    "turnOrigin",
    "turnPosition",
    "turnPromptId",
    "promptSource",
    "rowSource",
    "sentAtMs",
    "apiBlockIndex",
    "toolInputStreamMs",
    "madeBy",
    "subtype",
    "level",
    "logicalParentUuid",
    "compactMetadata",
    "content",
    "durationMs",
    "messageCount",
    "attachment",
    "rendered",
    "renderedRole",
];

fn render_import(
    home: &Path,
    cwd: &str,
    source: Uuid,
    target: Uuid,
    content: &str,
) -> Result<RenderedBranch, BranchError> {
    let src = source.to_string();
    let dst = target.to_string();
    let mut lines = vec![json!({
        "type":"fixed-session-mode","sessionId":dst,"sessionMode":"code","instructionEpoch":0
    })
    .to_string()];
    let mut seen = HashSet::new();
    let mut pending = HashSet::new();
    let mut title = String::new();
    let mut has_user = false;
    for line in crate::jsonl::reader::strip_transcript_bom(content).lines() {
        if line.trim().is_empty() {
            continue;
        }
        let raw = Row::parse(line).map_err(projection_branch_error)?;
        let kind = raw
            .string_at("/type")
            .ok_or_else(|| invalid("missing transcript row type"))?;
        if matches!(kind, "fixed-session-mode" | "session-mode") {
            return Err(invalid(
                "use the owning product catalog for a mode-bound session",
            ));
        }
        if raw.contains_property("sessionId") && raw.string_at("/sessionId") != Some(src.as_str()) {
            return Err(invalid("mixed session identities in CLI history"));
        }
        if !is_transcript_message_type(kind) {
            if matches!(kind, "custom-title" | "ai-title" | "agent-name") {
                let key = match kind {
                    "custom-title" => "customTitle",
                    "ai-title" => "aiTitle",
                    _ => "agentName",
                };
                if let Some(label) = raw.get_property(key).and_then(|v| v.as_str()) {
                    if kind == "custom-title" || (kind == "ai-title" && title.is_empty()) {
                        title = label.to_owned();
                    }
                    lines.push(json!({"type":kind,(key):label,"sessionId":dst}).to_string());
                }
            }
            continue;
        }
        let id = raw
            .string_at("/uuid")
            .ok_or_else(|| invalid("missing message UUID"))?;
        if !crate::jsonl::validate_uuid(id)
            || seen.contains(id)
            || raw.string_at("/sessionId") != Some(src.as_str())
            || raw.string_at("/cwd") != Some(cwd)
            || !matches!(raw.string_at("/entrypoint"), Some("cli" | "sdk-cli"))
            || !raw
                .string_at("/version")
                .is_some_and(|v| v.starts_with("2.1."))
            || raw.get_property("isSidechain").and_then(|v| v.as_bool()) != Some(false)
            || !raw
                .get_property("parentUuid")
                .is_some_and(|p| p.is_null() || p.as_str().is_some_and(|id| seen.contains(id)))
        {
            return Err(invalid(
                "CLI history has a foreign workspace, invalid identity or missing parent",
            ));
        }
        if matches!(kind, "user" | "assistant") {
            if raw.string_at("/message/role") != Some(kind)
                || raw.at_pointer("/message/content").is_none()
            {
                return Err(invalid("invalid CLI message envelope"));
            }
            has_user |= kind == "user" && raw.string_at("/turnOrigin") != Some("task_notification");
            for i in 0..raw.array_len("/message/content").unwrap_or(0) {
                let prefix = format!("/message/content/{i}");
                match raw.string_at(&format!("{prefix}/type")) {
                    Some("tool_use") => {
                        let key = raw
                            .string_at(&format!("{prefix}/id"))
                            .filter(|id| !id.is_empty())
                            .ok_or_else(|| invalid("missing tool call ID"))?;
                        if kind != "assistant" || !pending.insert(key.to_owned()) {
                            return Err(invalid("ambiguous tool call"));
                        }
                    }
                    Some("tool_result") => {
                        let key = raw
                            .string_at(&format!("{prefix}/tool_use_id"))
                            .ok_or_else(|| invalid("missing tool result ID"))?;
                        if kind != "user" || !pending.remove(key) {
                            return Err(invalid("unmatched tool result"));
                        }
                    }
                    Some(k) if k.starts_with("lingxi_") => {
                        return Err(invalid("host-only content in CLI history"))
                    }
                    _ => {}
                }
            }
        } else if kind == "system"
            && !matches!(
                raw.string_at("/subtype"),
                Some("turn_duration" | "compact_boundary")
            )
        {
            return Err(invalid("unsupported system record in CLI history"));
        }
        // Keep the chain UUID and parent but discard the other installation's
        // prompt, catalog, token budget, rendered text and environment.
        let context_marker = if kind == "attachment" {
            match raw.string_at("/attachment/type") {
                Some("date" | "session_context") => None,
                Some(
                    name @ ("prompt_snapshot"
                    | "agent_listing_delta"
                    | "model"
                    | "environment"
                    | "total_tokens_reminder"),
                ) => Some(name),
                _ => return Err(invalid("unsupported attachment in CLI history")),
            }
        } else {
            None
        };
        let fields = raw
            .object_entries()
            .ok_or_else(|| invalid("invalid transcript row"))?
            .into_iter()
            .map(|field| field.display_key)
            .filter(|f| HISTORY_FIELDS.contains(f))
            .filter(|f| {
                context_marker.is_none()
                    || matches!(
                        *f,
                        "type"
                            | "parentUuid"
                            | "isSidechain"
                            | "uuid"
                            | "timestamp"
                            | "cwd"
                            | "sessionId"
                            | "entrypoint"
                            | "version"
                            | "userType"
                            | "gitBranch"
                    )
            })
            .collect::<Vec<_>>();
        let mut row = raw
            .pick_object_fields(&fields)
            .map_err(projection_branch_error)?;
        if let Some(name) = context_marker {
            row.set_field(
                "attachment",
                Row::plain(json!({"type":"imported_cli_context","sourceType":name})),
            )
            .map_err(projection_branch_error)?;
        }
        if kind == "user" && raw.string_at("/turnOrigin") == Some("task_notification") {
            // Retain non-human provenance only. Never import a live run ID,
            // delivery state, or other fields supplied by the origin object.
            if raw.string_at("/origin/kind") != Some("task-notification")
                || raw.string_at("/origin/producer") != Some("session-task")
                || raw.string_at("/promptSource") != Some("system")
                || raw.string_at("/message/content").is_none()
                || raw.contains_property("sourceToolAssistantUUID")
                || raw.contains_property("isCompactSummary")
            {
                return Err(invalid("invalid task notification in CLI history"));
            }
            row.set_field(
                "origin",
                Row::plain(json!({"kind":"task-notification","producer":"session-task"})),
            )
            .map_err(projection_branch_error)?;
            row.set_field("isMeta", Row::plain(json!(true)))
                .map_err(projection_branch_error)?;
        }
        if kind == "assistant" {
            // Keep the actual historical model for display without selecting
            // it as the current provider, model, profile or reasoning effort.
            row.set_field("perTurnSettings", Row::parse("true").unwrap())
                .map_err(projection_branch_error)?;
        }
        for key in ["sessionId", "session_id"] {
            if row.contains_property(key) {
                row.set_field(key, dst.as_str().into())
                    .map_err(projection_branch_error)?;
            }
        }
        if target != source {
            row.set_field(
                "forkedFrom",
                Row::from_serde_value(&json!({"sessionId":src,"messageUuid":id}))
                    .map_err(projection_branch_error)?,
            )
            .map_err(projection_branch_error)?;
        }
        JsonlMessage::from_projection(&row).map_err(projection_branch_error)?;
        seen.insert(id.to_owned());
        lines.push(row.to_json_string().map_err(projection_branch_error)?);
    }
    if !has_user {
        return Err(BranchError::NoMessages);
    }
    if !pending.is_empty() {
        return Err(invalid("incomplete tool exchange in CLI history"));
    }
    let content = format!("{}\n", lines.join("\n"));
    let loaded = crate::jsonl::loader::route_captured_session_source(
        &session_path(home, cwd, &dst),
        target,
        &content,
    )
    .map_err(projection_branch_error)?;
    let (chain, _) = build_conversation_chain(&loaded, &dst);
    if chain.is_empty() || loaded.messages_in_order.len() != seen.len() {
        return Err(invalid("incomplete imported transcript"));
    }
    Ok(RenderedBranch {
        result: BranchResult {
            new_session_id: target,
            source_session_id: source,
            title,
            message_count: seen.len(),
        },
        content,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Value;

    fn history(id: Uuid) -> [Value; 2] {
        let user = Uuid::new_v4();
        [
            json!({"type":"user","message":{"role":"user","content":"保留💬"},"uuid":user,
                "cwd":"/project","entrypoint":"cli","version":"2.1.348","isSidechain":false,
                "timestamp":"2026-12-16T00:00:00.000Z","parentUuid":null,"sessionId":id,
                "origin":{"type":"skill_activation","context_epoch":0},"permissionMode":"acceptEdits"}),
            json!({"type":"assistant","message":{"role":"assistant","model":"historical",
                "content":[{"type":"text","text":"你好"}]},"uuid":Uuid::new_v4(),
                "cwd":"/project","entrypoint":"cli","version":"2.1.348","isSidechain":false,
                "timestamp":"2026-12-16T00:00:01.000Z","parentUuid":user,"sessionId":id,
                "modelProfile":"previous","reasoningSelection":"previous"}),
        ]
    }

    #[test]
    fn cli_import_keeps_history_separate_from_local_settings() {
        let id = Uuid::new_v4();
        let [user, assistant] = history(id);
        let mode = json!({"type":"permission-mode","permissionMode":"acceptEdits","sessionId":id});
        let backup =
            json!({"type":"file-history-snapshot","snapshot":{"trackedFileBackups":{"file":{}}}});
        let content = format!("{mode}\n{user}\n{backup}\n{assistant}\n");
        for target in [id, Uuid::new_v4()] {
            let out =
                render_import(Path::new("/catalog"), "/project", id, target, &content).unwrap();
            let rows = out
                .content
                .lines()
                .map(|x| serde_json::from_str::<Value>(x).unwrap())
                .collect::<Vec<_>>();
            assert_eq!(rows.len(), 3);
            assert_eq!(rows[0]["sessionMode"], "code");
            assert_eq!(rows[0]["type"], "fixed-session-mode");
            assert!(rows.iter().all(|r| r["sessionId"] == target.to_string()));
            assert_eq!(rows[1]["message"], user["message"]);
            assert_eq!(rows[2]["message"], assistant["message"]);
            assert_eq!(rows[2]["perTurnSettings"], true);
            for field in [
                "origin",
                "permissionMode",
                "modelProfile",
                "reasoningSelection",
            ] {
                assert!(rows.iter().all(|r| r.get(field).is_none()));
            }
            assert_eq!(rows[1].get("forkedFrom").is_some(), target != id);
        }
    }

    #[test]
    fn cli_import_retains_task_provenance_without_remote_runtime_state() {
        let id = Uuid::new_v4();
        let [user, mut marker] = history(id);
        marker["type"] = json!("attachment");
        marker["attachment"] = json!({"type":"prompt_snapshot","systemPrompt":"foreign"});
        marker["rendered"] = json!([{"content":"foreign"}]);
        let mut task = user.clone();
        task["uuid"] = json!(Uuid::new_v4());
        task["parentUuid"] = marker["uuid"].clone();
        task["turnOrigin"] = json!("task_notification");
        task["promptSource"] = json!("system");
        task["origin"] =
            json!({"kind":"task-notification","producer":"session-task","runId":"foreign"});
        let import = |marker: &Value, task: &Value| {
            render_import(
                Path::new("/catalog"),
                "/project",
                id,
                id,
                &format!("{user}\n{marker}\n{task}"),
            )
        };
        let out = import(&marker, &task).unwrap();
        assert!(!out.content.contains("foreign"));
        let rows = crate::jsonl::route_lines(&out.content).messages_in_order;
        assert_eq!(rows.len(), 3);
        assert_eq!(
            rows[1]
                .attachment_projection
                .as_ref()
                .unwrap()
                .string_at("/type"),
            Some("imported_cli_context")
        );
        assert_eq!(
            rows[2]
                .origin_projection
                .as_ref()
                .unwrap()
                .string_at("/producer"),
            Some("session-task")
        );
        assert_eq!(
            rows[2].extra.get_property("isMeta").unwrap().as_bool(),
            Some(true)
        );
        let mut alone = task.clone();
        alone["parentUuid"] = Value::Null;
        assert!(matches!(
            render_import(
                Path::new("/catalog"),
                "/project",
                id,
                id,
                &alone.to_string()
            ),
            Err(BranchError::NoMessages)
        ));
        let mut unknown = marker.clone();
        unknown["attachment"]["type"] = json!("unknown");
        assert!(import(&unknown, &task).is_err());
        task["origin"] = Value::Null;
        assert!(import(&marker, &task).is_err());
    }

    #[test]
    fn cli_import_refuses_broken_chains_incomplete_tools_and_local_mode_markers() {
        let id = Uuid::new_v4();
        let [user, assistant] = history(id);
        let bad_header = json!({"type":"fixed-session-mode","sessionMode":"chat","sessionId":id});
        let mut unfinished = assistant.clone();
        unfinished["message"]["content"] =
            json!([{"type":"tool_use","id":"unsettled","name":"Read","input":{}}]);
        let mut orphan = assistant.clone();
        orphan["parentUuid"] = json!(Uuid::new_v4());
        let mut foreign = assistant.clone();
        foreign["sessionId"] = json!(Uuid::new_v4());
        for content in [
            format!("{bad_header}\n{user}"),
            format!("{user}\n{bad_header}"),
            format!("{user}\n{unfinished}"),
            format!("{user}\n{orphan}"),
            format!("{user}\n{foreign}"),
            format!("{user}\n{user}"),
            format!("{user}\n{{"),
        ] {
            assert!(render_import(Path::new("/catalog"), "/project", id, id, &content).is_err());
        }
        assert!(render_import(Path::new("/catalog"), "/other", id, id, &user.to_string()).is_err());
    }

    #[tokio::test]
    async fn cli_import_never_overwrites_an_existing_transcript() {
        let dir = tempfile::tempdir().unwrap();
        let id = Uuid::new_v4();
        let [user, assistant] = history(id);
        let content = format!("{user}\n{assistant}\n");
        let imported = import_cli_session(dir.path(), "/project", id, id, &content)
            .await
            .unwrap();
        let original = imported.authority.read_checked().unwrap();
        assert!(
            import_cli_session(dir.path(), "/project", id, id, &user.to_string())
                .await
                .is_err()
        );
        assert_eq!(imported.authority.read_checked().unwrap(), original);
        assert_eq!(original, imported.content.as_bytes());
    }
}
