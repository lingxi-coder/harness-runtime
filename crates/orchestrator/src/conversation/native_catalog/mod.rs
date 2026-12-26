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

static TOOLS: LazyLock<HashMap<String, Presentation>> = LazyLock::new(|| {
    serde_json::from_str(include_str!("tools.json")).expect("valid built-in tool metadata")
});

pub(super) fn project_builtin(definition: &mut SourceToolWireDefinition, lean: bool) {
    let Some(metadata) = TOOLS.get(&definition.name) else {
        return;
    };
    let description = if lean {
        metadata.description.as_deref()
    } else if matches!(definition.name.as_str(), "WebSearch" | "WebFetch") {
        // The full web descriptions depend on host/provider capabilities.
        None
    } else {
        metadata
            .standard_description
            .as_deref()
            .or(metadata.description.as_deref())
    };
    if let Some(text) = description {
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
    if let Some(text) = definition
        .description
        .string_at("")
        .filter(|s| s.contains(from))
    {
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
                let mut def = SourceToolWireDefinition {
                    name: name.clone(),
                    description: description.into(),
                    input_schema: tool_api::tool_trait::generated_builtin_schema(
                        &serde_json::json!({"type": "object"}),
                    ),
                    strict: false,
                    defer_loading: false,
                };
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
