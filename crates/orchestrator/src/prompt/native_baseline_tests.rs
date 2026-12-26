//! Complete UTF-8 bodies from scripts/tests/prompt_session_358.py.
//! No whitespace folding, substring matching or model-dependent exclusions.
use super::{
    env_block, env_meta, named_prompt_sections_with_read_access, prompt_section_slots,
    render_prompt_sections, FileTree, SystemPromptContext,
};
use lingxi_core::host::session_context::ConversationMode;
use sha2::{Digest, Sha256};
use std::path::PathBuf;

fn assert_native_bodies(variant: &str, expected_count: usize) {
    let oracle: serde_json::Value = serde_json::from_str(include_str!(
        "../../tests/fixtures/prompt_session_2_1_358.json"
    ))
    .unwrap();
    assert_eq!(oracle["version"], "2.1.358");
    let mut seen = std::collections::HashSet::new();
    let mut mismatches = Vec::new();
    for case in oracle["cases"].as_array().unwrap() {
        let Some(expected) = case.get(variant) else {
            continue;
        };
        let model = case["model"].as_str().unwrap();
        assert!(seen.insert(model));
        let mut tools = vec!["Agent", "Bash", "Edit", "Read", "Write", "TaskCreate"];
        if variant == "default" {
            tools.push("Skill");
        } else {
            tools.extend(["Glob", "Grep", "TaskGet", "TaskList", "TaskUpdate"]);
        }
        let ctx = SystemPromptContext {
            native_system_turns: None,
            prompt_policy: None,
            cwd: PathBuf::from("/repo"),
            platform: "darwin".into(),
            model: model.to_owned(),
            model_marketing_name: env_meta::marketing_name_for_model(model).map(str::to_owned),
            knowledge_cutoff: env_meta::knowledge_cutoff_for_model(model).map(str::to_owned),
            shell: "zsh".into(),
            os_version: "Darwin 27.2.0".into(),
            git_status: None,
            in_worktree: false,
            file_tree: FileTree::default(),
            memory_files: Vec::new(),
            tool_names: tools.into_iter().map(str::to_owned).collect(),
            skills_available: variant == "default",
            is_interactive: false,
            memory_dir: (variant == "on").then(|| PathBuf::from("<MEMORY_DIR>")),
            exclude_dynamic_sections: false,
        };
        assert_eq!(
            env_block::format_model_identity(&ctx),
            case["identity"],
            "{model}"
        );
        for headless in [true, false] {
            // Only the native print catalog hides the dedicated search tools.
            if variant == "default" && !headless {
                continue;
            }
            // The capture used a readable work directory with Read and Edit.
            let sections = named_prompt_sections_with_read_access(
                &ctx,
                None,
                ConversationMode::Code,
                headless,
                |_| true,
            );
            assert_eq!(sections[0].id, "header");
            assert_eq!(
                sections[0].text,
                "You are LingXi, an agentic command-line coding assistant."
            );
            let mut actual = render_prompt_sections(&sections[1..]);
            let projected = prompt_section_slots(sections.clone(), &ctx)
                .into_iter()
                .filter_map(|slot| slot.text)
                .collect::<Vec<_>>()
                .join("\n\n");
            assert_eq!(
                projected,
                render_prompt_sections(&sections),
                "{model} Mod order"
            );
            if variant == "on" {
                let directory = format!("<MEMORY_DIR>{}", std::path::MAIN_SEPARATOR);
                assert_eq!(actual.matches(&directory).count(), 1);
                actual = actual.replacen(&directory, "<MEMORY_DIR>/", 1);
            }
            let digest = format!("{:x}", Sha256::digest(actual.as_bytes()));
            if digest != expected["host_sha256"] {
                mismatches.push(format!(
                    "{model} headless={headless} {} bytes {digest}, expected {}. Sections {:?}",
                    actual.len(),
                    expected["host_sha256"],
                    sections
                        .iter()
                        .map(|s| (&s.id, s.text.len()))
                        .collect::<Vec<_>>()
                ));
            }
        }
    }
    assert_eq!(seen.len(), expected_count);
    assert!(mismatches.is_empty(), "{}", mismatches.join("\n"));
}

#[test]
fn native_358_memory_off() {
    assert_native_bodies("off", 24);
}

#[test]
fn native_358_memory_on() {
    assert_native_bodies("on", 24);
}

#[test]
fn native_358_default_tools_with_skills() {
    assert_native_bodies("default", 6);
}
