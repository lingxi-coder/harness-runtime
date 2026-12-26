//! Native print-mode presentation with 2.1.358 descriptions. The resources contain
//! only built-in metadata, never conversation data, server tools or requests.
//! Keep schema insertion order when converting to the provider projection.
use lingxi_core::host::SourceToolWireDefinition;
use lingxi_core::types::utf16_json::Utf16JsonProjection as Source;
use std::collections::HashMap;
use std::sync::LazyLock;

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct Presentation {
    description: Option<String>,
    standard_description: Option<String>,
    input_schema: Option<serde_json::Value>,
}

impl Presentation {
    fn description_for(&self, name: &str, lean: bool) -> Option<&str> {
        if lean {
            self.description.as_deref()
        } else if matches!(name, "WebSearch" | "WebFetch") {
            // Full web descriptions depend on host/provider capabilities.
            None
        } else {
            self.standard_description
                .as_deref()
                .or(self.description.as_deref())
        }
    }
}

// A host may supply exact JS code units. Never round-trip a lone surrogate
// through the lossy display string while editing a different section.
fn editable_description(source: &Source) -> Option<&str> {
    let text = source.string_at("")?;
    if text.contains(char::REPLACEMENT_CHARACTER)
        && !text.encode_utf16().eq(source.string_units("")?)
    {
        return None;
    }
    Some(text)
}

static TOOLS: LazyLock<HashMap<String, Presentation>> = LazyLock::new(|| {
    serde_json::from_str(include_str!("tools.json")).expect("valid built-in tool metadata")
});

pub(super) fn project_builtin(definition: &mut SourceToolWireDefinition, lean: bool) {
    let Some(metadata) = TOOLS.get(&definition.name) else {
        return;
    };
    if let Some(text) = metadata.description_for(&definition.name, lean) {
        definition.description = if text.contains("{{config_dir}}") {
            branding::render_namespace_template(text).into()
        } else {
            Source::from(text)
        };
    }
    if let Some(schema) = &metadata.input_schema {
        definition.input_schema = tool_api::tool_trait::generated_builtin_schema(schema);
    }
}

/// Update only shared instructions on a live print request. The tool already
/// rendered the current permissions, shell budget, skill references and schema.
pub(super) fn project_live_prompt(
    definition: &mut SourceToolWireDefinition,
    lean: bool,
    monitor_available: bool,
) {
    let name = definition.name.as_str();
    if !matches!(name, "Agent" | "Bash" | "Workflow" | "Monitor") {
        return;
    }
    let Some(text) = editable_description(&definition.description) else {
        return;
    };
    let Some(reference) = TOOLS
        .get(name)
        .and_then(|metadata| metadata.description_for(name, lean))
    else {
        return;
    };
    let updated = match name {
        "Agent" => text.replacen(
            &format!("{}/*.md", branding::NATIVE_AGENT_DIRECTORY),
            &format!("{}/agents/*.md", branding::DOT_DIR),
            1,
        ),
        "Bash" if monitor_available && !text.contains("use Monitor with an until-loop") => {
            if lean {
                let anchor = "No `&` needed.";
                let Some(hint) = reference
                    .split_once(anchor)
                    .and_then(|(_, tail)| tail.lines().next())
                else {
                    return;
                };
                text.replacen(anchor, &format!("{anchor}{hint}"), 1)
            } else {
                let previous = "  - If you must poll an external process, use a check command (e.g. `gh run view`) rather than sleeping first.\n  - If you must sleep, keep the duration short to avoid blocking the user.";
                let Some(hint) = reference.lines().find(|line| {
                    line.starts_with("  - To poll until a condition is met, use Monitor")
                }) else {
                    return;
                };
                text.replacen(previous, hint, 1)
            }
        }
        "Workflow" if !text.contains("// parallel() takes functions") => {
            let Some(example) = reference
                .lines()
                .find(|s| s.starts_with("  // parallel() takes functions"))
            else {
                return;
            };
            let Some(anchor) = text
                .lines()
                .find(|s| s.starts_with("  // Dimension 'bugs' findings verify"))
            else {
                return;
            };
            text.replacen(anchor, &format!("{anchor}\n{example}"), 1)
        }
        "Monitor" => {
            // Keep the live timeout, persistent-watch and WebSocket guidance.
            let start = "    s=$(gh pr checks 123 --json name,bucket";
            let end = "\n    sleep 30\n  done";
            let Some((_, rest)) = reference.split_once(start) else {
                return;
            };
            let Some((example, _)) = rest.split_once(end) else {
                return;
            };
            let Some((before, rest)) = text.split_once(start) else {
                return;
            };
            let Some((_, after)) = rest.split_once(end) else {
                return;
            };
            format!("{before}{start}{example}{end}{after}")
        }
        _ => return,
    };
    if updated != text {
        definition.description = updated.into();
    }
}

/// The transport of the listing is independent of both catalog and style.
/// For example Opus 4.8 uses short descriptions with reminder tags.
pub(super) fn project_reminder_format(
    definition: &mut SourceToolWireDefinition,
    system_turns: bool,
) {
    let (tagged, native, count) = match definition.name.as_str() {
        "Agent" => (
            "Available agent types are listed in <system-reminder> messages",
            "Available agent types are listed in messages from the system",
            1,
        ),
        "Skill" => (
            "Available skills appear in a system-reminder listing",
            "Available skills appear in a listing from the system",
            1,
        ),
        "Workflow" => ("a system-reminder", "a message from the system", 2),
        "ToolSearch" => (
            "Deferred tools appear by name in <system-reminder> messages.",
            "Deferred tools appear by name in a message from the system.",
            1,
        ),
        _ => return,
    };
    let (from, to) = if system_turns {
        (tagged, native)
    } else {
        (native, tagged)
    };
    if let Some(text) = editable_description(&definition.description).filter(|s| s.contains(from)) {
        definition.description = text.replacen(from, to, count).into();
    }
}

pub(super) fn project_agents(defs: &mut Vec<agent::AgentDefinition>) {
    static DESCRIPTIONS: LazyLock<HashMap<String, String>> = LazyLock::new(|| {
        serde_json::from_str(include_str!("agents.json")).expect("valid built-in agents")
    });
    defs.retain(|def| def.agent_type != "lingxi-code-guide");
    for def in defs {
        if let Some(description) = DESCRIPTIONS.get(&def.agent_type) {
            def.when_to_use.clone_from(description);
        }
    }
}

pub(super) fn project_skills(entries: &mut Vec<crate::prompt::skill_listing::SkillListingEntry>) {
    static DESCRIPTIONS: LazyLock<HashMap<String, String>> = LazyLock::new(|| {
        serde_json::from_str(include_str!("skills.json")).expect("valid built-in skills")
    });
    entries.retain_mut(|entry| {
        if !entry.is_bundled_prompt
            && entry.source.as_ref().and_then(|v| v.string_at("")) != Some("built-in")
        {
            return true;
        }
        let Some(name) = entry.name.string_at("") else {
            return true;
        };
        if matches!(
            name,
            "explain-usage"
                | "lingxi-api"
                | "document-authoring"
                | "artifact-design"
                | "plan-artifact"
                | "create-bot"
                | "statusline"
        ) {
            return false;
        }
        if let Some(description) = DESCRIPTIONS.get(name) {
            // Native protects built-in prompt commands from budget truncation
            // alongside bundled prompts. Explicit name-only settings still win.
            entry.is_bundled_prompt = true;
            entry.description = Source::from(description.as_str());
            entry.when_to_use = None;
        }
        true
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::prompt::skill_listing::SkillListingEntry;

    fn live_definition(name: &str, description: Source) -> SourceToolWireDefinition {
        SourceToolWireDefinition {
            name: name.to_owned(),
            description,
            input_schema: tool_api::tool_trait::generated_builtin_schema(
                &serde_json::json!({"type": "object"}),
            ),
            strict: false,
            defer_loading: false,
        }
    }

    #[tokio::test]
    async fn live_monitor_prompt_keeps_the_actual_watch_options_and_schema() {
        use tool_api::Tool;
        let context = tool_api::test_support::ctx_for_file_tools(
            tool_api::test_support::make_dummy_fs(),
            std::sync::Arc::new(telemetry::AnalyticsBus::new()),
            Vec::new(),
        );
        let monitor = tool_task::monitor::MonitorTool::new(context);
        let prompt = monitor.prompt(&Default::default()).await;
        let mut def = live_definition("Monitor", prompt.clone());
        def.input_schema = monitor.input_schema().clone();
        project_live_prompt(&mut def, true, true);
        let text = def.description.string_at("").unwrap();
        assert!(text.contains("gh pr checks 123 --json name,bucket --jq"));
        let original = prompt.string_at("").unwrap();
        for marker in ["    s=$(gh pr checks", "\n    sleep 30\n  done"] {
            assert!(text.contains(marker) && original.contains(marker));
        }
        assert_eq!(
            text.split_once("    s=$(gh pr checks").unwrap().0,
            original.split_once("    s=$(gh pr checks").unwrap().0
        );
        assert_eq!(
            text.split_once("\n    sleep 30\n  done").unwrap().1,
            original.split_once("\n    sleep 30\n  done").unwrap().1
        );
        assert_eq!(&def.input_schema, monitor.input_schema());
    }

    #[test]
    fn live_prompt_respects_monitor_availability_host_timeouts_and_exact_strings() {
        for (lean, source) in [
            (true, "Host timeout 1800000. No `&` needed."),
            (false, "Host timeout 1800000.\n  - If you must poll an external process, use a check command (e.g. `gh run view`) rather than sleeping first.\n  - If you must sleep, keep the duration short to avoid blocking the user."),
        ] {
            let mut def = live_definition("Bash", source.into());
            project_live_prompt(&mut def, lean, false);
            assert_eq!(def.description.string_at(""), Some(source));
            project_live_prompt(&mut def, lean, true);
            project_live_prompt(&mut def, lean, true);
            let text = def.description.string_at("").unwrap();
            assert!(text.starts_with("Host timeout 1800000."));
            assert_eq!(text.matches("use Monitor with an until-loop").count(), 1);
            assert!(!text.contains("If you must sleep"));
        }
        let exact =
            Source::parse(r#""Available skills appear in a system-reminder listing \ud800""#)
                .unwrap();
        let mut def = live_definition("Skill", exact.clone());
        project_reminder_format(&mut def, true);
        assert_eq!(def.description.string_units(""), exact.string_units(""));
    }

    #[test]
    fn native_358_default_tool_prompts_follow_model_style_and_reminder_transport() {
        use sha2::{Digest, Sha256};
        let fixture: serde_json::Value = serde_json::from_str(include_str!(
            "../../../tests/fixtures/prompt_session_2_1_358.json"
        ))
        .unwrap();
        let mut checked = 0;
        for (model, cases) in fixture["tools"]["catalog"].as_object().unwrap() {
            let lean = lingxi_core::host::model_capabilities::claude_lean_prompt_for(model);
            let system_turns =
                lingxi_core::host::model_capabilities::prompt_system_turns_for(model);
            for (name, expected) in cases.as_object().unwrap() {
                let description = if name == "ToolSearch" {
                    tool_meta::tool_search::tool_search_description(false).replacen(
                        "in <system-reminder> messages.",
                        "in a message from the system.",
                        1,
                    )
                } else {
                    String::new()
                };
                let mut def = live_definition(name, description.into());
                project_builtin(&mut def, lean);
                project_reminder_format(&mut def, system_turns);
                let mut actual = def.description.string_at("").unwrap().to_owned();
                if matches!(name.as_str(), "Agent" | "Bash") {
                    let directory = format!("{}/", branding::DOT_DIR);
                    assert_eq!(actual.matches(&directory).count(), 1);
                    let reference = branding::NATIVE_AGENT_DIRECTORY
                        .strip_suffix("agents")
                        .unwrap();
                    actual = actual.replacen(&directory, reference, 1);
                }
                assert_eq!(
                    format!("{:x}", Sha256::digest(actual.as_bytes())),
                    expected.as_str().unwrap(),
                    "{model} {name}"
                );
                checked += 1;
            }
        }
        assert_eq!(checked, 33);
    }

    #[test]
    fn agent_projection_preserves_read_only_tool_exclusions() {
        let mut defs = agent::builtin_agent_definitions();
        project_agents(&mut defs);
        for def in defs {
            if let agent::AgentToolPolicy::Except(names) = &def.tools {
                for tool in ["ArtifactComments", "ArtifactData", "ArtifactCheck"] {
                    assert!(names.iter().filter(|name| name.as_str() == tool).count() <= 1);
                }
            }
        }
    }

    #[test]
    fn mcp_and_unknown_definitions_keep_their_entire_wire_projection() {
        for name in ["mcp__server__Bash", "PluginTool"] {
            let mut def = SourceToolWireDefinition {
                name: name.into(),
                description: "custom".into(),
                input_schema: tool_api::tool_trait::generated_builtin_schema(
                    &serde_json::json!({"type":"object"}),
                ),
                strict: true,
                defer_loading: true,
            };
            let original = def.clone();
            project_builtin(&mut def, false);
            project_reminder_format(&mut def, true);
            assert_eq!(def, original);
        }
    }

    #[test]
    fn mcp_and_project_skills_shadowing_builtins_keep_their_descriptions() {
        let entry = |name: &str, source: &str| SkillListingEntry {
            name: name.into(),
            display_name: name.into(),
            user_facing_name: None,
            unqualified_name: None,
            is_synced_skill: false,
            bare_name_reserved: false,
            aliases: Vec::new(),
            source: Some(source.into()),
            plugin_name: None,
            description: "custom".into(),
            when_to_use: None,
            is_bundled_prompt: false,
            is_name_only: false,
            priority: 0.0,
        };
        let mut entries = vec![
            entry("init", "mcp"),
            entry("statusline", "projectSettings"),
            entry("init", "built-in"),
            entry("statusline", "built-in"),
        ];
        project_skills(&mut entries);
        assert_eq!(entries.len(), 3);
        assert!(entries[..2]
            .iter()
            .all(|entry| entry.description.string_at("") == Some("custom")));
        assert!(entries[2].is_bundled_prompt);
        assert!(entries[2]
            .description
            .string_at("")
            .unwrap()
            .contains("CLAUDE.md"));
    }
}
