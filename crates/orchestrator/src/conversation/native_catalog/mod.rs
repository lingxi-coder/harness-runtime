//! Native 2.1.347 print-mode presentation. The versioned resources contain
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
    input_schema: Option<serde_json::Value>,
}

static TOOLS: LazyLock<HashMap<String, Presentation>> = LazyLock::new(|| {
    serde_json::from_str(include_str!("tools.json")).expect("valid built-in tool metadata")
});

pub(super) fn project_builtin(definition: &mut SourceToolWireDefinition) {
    let Some(metadata) = TOOLS.get(&definition.name) else {
        return;
    };
    if let Some(text) = &metadata.description {
        definition.description = Source::from(text.as_str());
    }
    if let Some(schema) = &metadata.input_schema {
        definition.input_schema = tool_api::tool_trait::generated_builtin_schema(schema);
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
            project_builtin(&mut def);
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
