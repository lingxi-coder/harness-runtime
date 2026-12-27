//! Native SDK projection for MCP resource helpers. Host and hook data carry
//! the scoped server and request URI, which the SDK result does not repeat.

use super::{project_json_value, Utf16JsonProjection as Json};
use serde_json::json;

/// Native resource helpers omit the default mode annotation. Explicit rule
/// decisions and rejection reasons remain visible.
pub(super) fn project_decision(tool: &str, decision: &Json) -> Json {
    let mut decision = decision.clone();
    if matches!(
        tool,
        "ReadMcpResourceTool" | "ReadMcpResourceDirTool" | "ListMcpResourcesTool"
    ) && decision.string_at("/decision") == Some("accept")
        && decision.string_at("/source") == Some("config")
        && decision.string_at("/reason_type") == Some("mode")
    {
        decision
            .remove_field("reason_type")
            .expect("permission decision");
    }
    decision
}

pub(super) fn project(frame: &mut Json, id: &str, tool: &str, text: &Json, result: &Json) {
    let data = match tool {
        "ReadMcpResourceTool" if result.array_len("/contents").is_some() => {
            // A stale URI is a successful response with an empty contents
            // array and advice in the error field, not a thrown RPC error.
            result
                .pick_object_fields(&["contents", "error"])
                .expect("resource response object")
        }
        "ListMcpResourcesTool" if result.array_len("/resources").is_some() => {
            // The model list has filtered UI resources, descriptions and the
            // native field order. Never expose the unfiltered host rows.
            match text.string_at("") {
                Some("No resources found. MCP servers may still provide tools even if they have no resources.") => {
                    project_json_value(&json!([]))
                }
                Some(raw) => {
                    let Ok(rows) = Json::parse(raw) else { return };
                    if rows.array_len("").is_none() {
                        return;
                    }
                    rows
                }
                None => return,
            }
        }
        "ReadMcpResourceDirTool" if result.array_len("/resources").is_some() => result.clone(),
        "ReadMcpResourceTool" | "ReadMcpResourceDirTool" | "ListMcpResourcesTool"
            if result.string_at("/error").is_some() =>
        {
            let mut block = project_json_value(
                &json!({"type":"tool_result","content":null,"is_error":true,"tool_use_id":id}),
            );
            block
                .set_field("content", text.clone())
                .expect("error text");
            frame
                .replace_pointer_projection("/message/content/0", block)
                .expect("resource error block");
            if result.string_at("/call_ended") == Some("target_unavailable") {
                frame
                    .set_field(
                        "tool_result_meta",
                        project_json_value(&json!([{"id":id,"call_ended":"target_unavailable"}])),
                    )
                    .expect("resource failure metadata");
            }
            let mut units: Vec<_> = "Error: ".encode_utf16().collect();
            units.extend(result.string_units("/error").expect("error string"));
            let detail = Json::root_string(String::from_utf16_lossy(&units), units)
                .expect("lossless error detail");
            frame
                .set_field("tool_use_result", detail)
                .expect("raw error");
            return;
        }
        _ => return,
    };
    let mut block = frame
        .subprojection("/message/content/0")
        .expect("tool result");
    block.remove_field("is_error").expect("resource result");
    frame
        .replace_pointer_projection("/message/content/0", block)
        .expect("resource result block");
    frame
        .set_field("tool_use_result", data)
        .expect("SDK result");
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame() -> Json {
        project_json_value(&json!({
            "message":{"role":"user","content":[{"tool_use_id":"id","type":"tool_result","content":"result","is_error":false}]},
            "tool_use_result":null
        }))
    }

    #[test]
    fn native_resource_default_grant_preserves_explicit_rules_358() {
        let mode = project_json_value(
            &json!({"decision":"accept","source":"config","reason_type":"mode"}),
        );
        let rule = project_json_value(
            &json!({"decision":"accept","source":"config","reason_type":"rule"}),
        );
        assert_eq!(
            project_decision("ReadMcpResourceTool", &mode)
                .to_json_string()
                .unwrap(),
            r#"{"decision":"accept","source":"config"}"#
        );
        assert_eq!(project_decision("ReadMcpResourceTool", &rule), rule);
        assert_eq!(project_decision("Read", &mode), mode);
    }

    #[test]
    fn native_resource_success_projects_visible_rows_and_stale_advice_358() {
        let mut row = frame();
        let list = r#"[{"name":"guide","uri":"skill://notes/\ud800","server":"local"}]"#;
        let host =
            project_json_value(&json!({"server_name":"local","resources":[{"uri":"ui://hidden"}]}));
        project(&mut row, "id", "ListMcpResourcesTool", &list.into(), &host);
        assert!(row.at_pointer("/message/content/0/is_error").is_none());
        assert_eq!(
            row.subprojection("/tool_use_result")
                .unwrap()
                .to_json_string()
                .unwrap(),
            list
        );
        let read = project_json_value(
            &json!({"server_name":"local","uri":"skill://notes","contents":[],"error":"stale"}),
        );
        let mut row = frame();
        project(
            &mut row,
            "id",
            "ReadMcpResourceTool",
            &"stale".into(),
            &read,
        );
        assert!(row.at_pointer("/message/content/0/is_error").is_none());
        assert_eq!(
            row.subprojection("/tool_use_result")
                .unwrap()
                .to_json_string()
                .unwrap(),
            r#"{"contents":[],"error":"stale"}"#
        );
    }

    #[test]
    fn native_resource_failure_requires_trusted_target_provenance_358() {
        for missing in [false, true] {
            let mut row = frame();
            let mut error = Json::parse(
                r#"{"error":"Server \"other\" not found. Available servers: fixture\ud800"}"#,
            )
            .unwrap();
            if missing {
                error
                    .set_field("call_ended", "target_unavailable".into())
                    .unwrap();
            }
            let model = error.subprojection("/error").unwrap();
            project(&mut row, "id", "ReadMcpResourceTool", &model, &error);
            assert_eq!(row.contains_property("tool_result_meta"), missing);
            assert_eq!(
                row.subprojection("/message/content/0")
                    .unwrap()
                    .to_json_string()
                    .unwrap(),
                r#"{"type":"tool_result","content":"Server \"other\" not found. Available servers: fixture\ud800","is_error":true,"tool_use_id":"id"}"#
            );
            assert_eq!(
                row.subprojection("/tool_use_result")
                    .unwrap()
                    .to_json_string()
                    .unwrap(),
                r#""Error: Server \"other\" not found. Available servers: fixture\ud800""#
            );
        }
    }
}
