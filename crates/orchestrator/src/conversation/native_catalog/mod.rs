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
    let mut metadata: HashMap<String, Presentation> =
        serde_json::from_str(include_str!("tools.json")).expect("valid built-in tool metadata");
    if let Some(schema) = metadata
        .get_mut("Agent")
        .and_then(|item| item.input_schema.as_mut())
    {
        lingxi_core::host::subagent_spawn::restrict_agent_isolation_schema(schema);
    }
    metadata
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

/// Desktop supplies its own interactive question schema. The extra decision
/// paragraph is present only in the native lean description.
pub(super) fn project_question_prompt(definition: &mut SourceToolWireDefinition, lean: bool) {
    let Some(text) = TOOLS
        .get("AskUserQuestion")
        .and_then(|item| item.description.as_deref())
    else {
        return;
    };
    if !lean {
        if let Some((head, tail)) = text.split_once("\n\nReserve this for decisions") {
            if let Some((_, end)) = tail.split_once("\n\n") {
                definition.description = format!("{head}\n\n{end}").into();
                return;
            }
        }
    }
    definition.description = text.into();
}

/// Update only shared instructions on a live request. The tool already
/// rendered the current permissions, shell budget, skill references and schema.
pub(super) fn project_live_prompt(
    definition: &mut SourceToolWireDefinition,
    lean: bool,
    monitor_available: bool,
    shell_search: bool,
) {
    let name = definition.name.as_str();
    if !matches!(
        name,
        "Agent" | "Bash" | "Workflow" | "Monitor" | "ListAgents"
    ) {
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
        "Bash" => live_bash_prompt(text, reference, lean, monitor_available, shell_search),
        // The live tool lists local peers. It has neither a cloud directory
        // nor a cursor, but names still come from other sessions.
        "ListAgents" if text.ends_with("an error asks you to disambiguate.") => {
            let Some((_, tail)) = reference.split_once("an error asks you to disambiguate.") else {
                return;
            };
            let Some((warning, _)) = tail.split_once(" A long listing comes in pages:") else {
                return;
            };
            let local = text.replacen(
                "other local Claude sessions",
                &format!("other local {} sessions", branding::PRODUCT_NAME),
                1,
            );
            format!("{local}{warning}")
        }
        "Workflow" => {
            // Only replace the worked example. The inline authoring guide
            // and size guideline are host-selected for the current request.
            const START: &str = "  const results = await pipeline(";
            const END: &str = "  // Dimension 'bugs' findings verify while dimension 'perf' is still reviewing. No wasted wall-clock.";
            let Some((before, old)) = text.split_once(START) else {
                return;
            };
            let Some((_, after)) = old.split_once(END) else {
                return;
            };
            let Some((_, new)) = reference.split_once(START) else {
                return;
            };
            let Some((example, _)) = new.split_once("\n\nBefore writing a script") else {
                return;
            };
            format!("{before}{START}{example}{after}")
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

/// The compact Bash-first prompt omits the conflicting dedicated-tool rule.
/// Leave the working-directory guidance, budgets and Git safety rules intact.
pub(super) fn project_bash_first(definition: &mut SourceToolWireDefinition) {
    let Some(text) = editable_description(&definition.description) else {
        return;
    };
    let Some(line) = text.split_inclusive('\n').find(|line| {
        line.starts_with("- IMPORTANT: Avoid using this tool to run ")
            && line.ends_with("this will provide a much better experience for the user.\n")
    }) else {
        return;
    };
    definition.description = text.replacen(line, "", 1).into();
}

// Preserve the actual working-directory rule, timeout, sandbox and git
// sections. In particular the host does not install macOS search wrappers.
fn live_bash_prompt(
    text: &str,
    reference: &str,
    lean: bool,
    monitor: bool,
    shell_search: bool,
) -> String {
    let mut text = text.to_owned();
    // The Git template is shared with older interactive hosts. Project only
    // the built-in lines, preserving the actual Git/attribution settings.
    if let Some(line) = reference
        .lines()
        .find(|line| line.contains("Do not commit files that likely contain secrets"))
    {
        let warning = branding::render_namespace_template(line);
        if lean {
            let anchor =
                "- Commit or push only when the user asks. If on the default branch, branch first.";
            if !text.contains(&warning) {
                text = text.replacen(anchor, &format!("{anchor}\n{warning}"), 1);
            }
        } else {
            text = text.replacen("  - Do not commit files that likely contain secrets (.env, credentials.json, etc). Warn the user if they specifically request to commit those files", &warning, 1);
        }
    }
    if !lean {
        text = text
            .replacen(
                "on the current working tree, and the compound triggers a permission prompt.",
                "on the current working tree.",
                1,
            )
            .replacen(
                "\n   Commit message here.\n   EOF\n   )\"",
                "\nCommit message here.\nEOF\n)\"",
                1,
            )
            .replacen(
                "- View comments on a Github PR:",
                "- View review comments on a Github PR:",
                1,
            );
    }
    if shell_search {
        text = text
            .replacen("to run `find`, `grep`, `cat`", "to run `cat`", 1)
            .replacen(" - File search: Use Glob (NOT find or ls)\n", "", 1)
            .replacen(" - Content search: Use Grep (NOT grep or rg)\n", "", 1);
        if !lean && !text.contains("When running `find`, search from") {
            let find = reference
                .lines()
                .filter(|s| {
                    s.starts_with(" - When running `find`")
                        || s.starts_with(" - When using `find -regex`")
                })
                .collect::<Vec<_>>();
            let end = "  - If you must sleep, keep the duration short to avoid blocking the user.";
            if find.len() == 2 {
                text = text.replacen(end, &format!("{end}\n{}", find.join("\n")), 1);
            }
        }
    }
    if monitor && !text.contains("use Monitor with an until-loop") {
        if lean {
            let anchor = "No `&` needed.";
            if let Some(hint) = reference
                .split_once(anchor)
                .and_then(|(_, tail)| tail.lines().next())
            {
                text = text.replacen(anchor, &format!("{anchor}{hint}"), 1);
            }
        } else {
            let previous = "  - If you must poll an external process, use a check command (e.g. `gh run view`) rather than sleeping first.\n  - If you must sleep, keep the duration short to avoid blocking the user.";
            if let Some(hint) = reference
                .lines()
                .find(|line| line.starts_with("  - To poll until a condition is met, use Monitor"))
            {
                text = text.replacen(previous, hint, 1);
            }
            let anchor =
                "  - Do not sleep between commands that can run immediately — just run them.";
            if let Some(hint) = reference
                .lines()
                .find(|line| line.starts_with("  - Use the Monitor tool to stream events"))
            {
                text = text.replacen(anchor, &format!("{anchor}\n{hint}"), 1);
            }
        }
    }
    text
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

/// Keep the Desktop Settings UI and the reviewer's real flags. The reference
/// client's saved-effort, stack and findings-limit switches are not available.
pub(super) fn project_desktop_skills(
    entries: &mut [crate::prompt::skill_listing::SkillListingEntry],
) {
    for entry in entries {
        if entry.is_name_only
            || entry.is_synced_skill
            || entry.plugin_name.is_some()
            || (!entry.is_bundled_prompt
                && entry.source.as_ref().and_then(|s| s.string_at("")) != Some("built-in"))
        {
            continue;
        }
        match entry.name.string_at("") {
            // Protect the same built-in descriptions as the native catalog
            // when a small context budget also has to fit Desktop-only skills.
            Some("init" | "security-review") => entry.is_bundled_prompt = true,
            Some("update-config") => {
                let Some(description) = editable_description(&entry.description) else {
                    continue;
                };
                entry.description = description
                    .replacen(
                        "\"move permission to\"), env vars (",
                        "\"move permission to\"), auto mode (\"where do I manage approvals\"), env vars (",
                        1,
                    )
                    .replacen(
                        "any changes to settings.json/settings.local.json files.",
                        "any change to settings.json/settings.local.json.",
                        1,
                    )
                    .replacen("\"move permission to user settings\", ", "", 1)
                    .into();
            }
            Some("code-review") => {
                entry.description = branding::render_namespace_template(concat!(
                    "Review the current diff, or a PR number/branch/path target, for correctness bugs ",
                    "and reuse/simplification/efficiency cleanups at the effort level given first, before ",
                    "any target (low|medium|high|xhigh|max: from few high-confidence findings to many, ",
                    "some uncertain). Pass --comment to post findings as inline PR comments, or --fix ",
                    "to apply them to the working tree after the review. - Use the max level only when ",
                    "the user, or instructions such as {{memory_file}} or a skill, explicitly ask for it, ",
                    "never on your own judgment: it is the costliest level and starts many reviewer subagents."
                )).into();
            }
            _ => {}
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

    #[test]
    fn remote_agent_unavailable_in_native_defaults() {
        for lean in [false, true] {
            let mut def = live_definition("Agent", "".into());
            project_builtin(&mut def, lean);
            let isolation = def
                .input_schema
                .subprojection("/properties/isolation")
                .unwrap();
            assert_eq!(isolation.string_at("/enum/0"), Some("worktree"));
            assert!(!isolation.to_json_string().unwrap().contains("remote"));
        }
    }

    #[test]
    fn desktop_question_descriptions_match_358_without_changing_the_schema() {
        use sha2::{Digest, Sha256};
        // SHA-256 of the interactive 2.1.358 Messages description, captured
        // with Sonnet 4.6 (standard) and Opus 5.6 (lean).
        for (lean, expected) in [
            (
                false,
                "516e0428672df4dde6f99735558af9808179a69115e323fe38d38f90ba92fc69",
            ),
            (
                true,
                "ae8cde52bf6cbe016e94880c07b04c3ac32fffbe89e508611eab637a45dc2ecf",
            ),
        ] {
            let mut def = live_definition("AskUserQuestion", "old".into());
            let schema = def.input_schema.clone();
            project_question_prompt(&mut def, lean);
            let text = def.description.string_at("").unwrap();
            assert_eq!(format!("{:x}", Sha256::digest(text.as_bytes())), expected);
            assert_eq!(def.input_schema, schema);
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
        project_live_prompt(&mut def, true, true, false);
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
    fn desktop_bash_first_only_removes_the_conflicting_lean_guidance() {
        let original = "Host timeout\n- IMPORTANT: Avoid using this tool to run test commands, as this will provide a much better experience for the user.\n- Keep Git policy.";
        let mut def = live_definition("Bash", original.into());
        project_bash_first(&mut def);
        project_bash_first(&mut def);
        assert_eq!(
            def.description.string_at(""),
            Some("Host timeout\n- Keep Git policy.")
        );
    }

    #[test]
    fn live_prompt_respects_monitor_availability_host_timeouts_and_exact_strings() {
        for (lean, source) in [
            (true, "Host timeout 1800000. No `&` needed."),
            (false, "Host timeout 1800000.\n  - If you must poll an external process, use a check command (e.g. `gh run view`) rather than sleeping first.\n  - If you must sleep, keep the duration short to avoid blocking the user."),
        ] {
            let mut def = live_definition("Bash", source.into());
            project_live_prompt(&mut def, lean, false, false);
            assert_eq!(def.description.string_at(""), Some(source));
            project_live_prompt(&mut def, lean, true, false);
            project_live_prompt(&mut def, lean, true, false);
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
    fn native_358_reference_catalog_prompt_digests_follow_model_style_and_transport() {
        // These are metadata checks. The CLI's live registry and final HTTP
        // request are exercised separately by scripts/tests/prompt_request_358.py.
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
        let mut desktop = vec![
            entry("code-review", "mcp"),
            entry("code-review", "projectSettings"),
            entry("code-review", "built-in"),
        ];
        project_desktop_skills(&mut desktop);
        assert!(desktop[..2]
            .iter()
            .all(|item| item.description.string_at("") == Some("custom")));
        let review = desktop[2].description.string_at("").unwrap();
        assert!(review.contains("PR number/branch/path target"));
        assert!(review.contains(branding::MEMORY_FILE));
        assert!(!review.contains("--max-findings"));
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
