#![cfg(feature = "builtin-handlers")]
//! Captured with 2.1.358 single-shot print, an isolated home and a loopback
//! Messages endpoint. TSV rows are command, variant, byte length and SHA-256
//! of the final UTF-8 user text block. File-backed skills omit the temporary
//! base-directory header. Host differences are product and config names, the
//! local Rust permission validator reference, and the scheduler's seven-day
//! lifetime (the reference advertises thirty). No trimming or line folding.

use command_api::{builtins::bundled, BundledPromptContext, CommandRegistry, SlashCommandKind};
use sha2::{Digest, Sha256};

#[test]
fn bundled_prompt_bodies_match_print_358() {
    // This integration test owns its process, including the Monitor timeout.
    lingxi_core::host::session_flags::set_single_shot_print_session(true);
    let workspace = tempfile::tempdir().unwrap();
    let mut registry = CommandRegistry::new();
    bundled::register_for_host(&mut registry, true, true);
    let fixture = include_str!("fixtures/bundled_358.tsv");
    assert_eq!(fixture.lines().count(), 27);
    for line in fixture.lines() {
        let columns = line.split('\t').collect::<Vec<_>>();
        let [name, variant, bytes, sha] = columns.as_slice() else {
            panic!("invalid fixture row {line}");
        };
        let cmd = registry.resolve(&(*name).into()).unwrap();
        let SlashCommandKind::Bundled {
            prompt_fn: Some(builder),
            ..
        } = &cmd.kind
        else {
            panic!("missing bundled command {name}");
        };
        let args = match *variant {
            "raw" => "",
            "arg" | "outside" => "inspect Δ 🐉",
            "literal" | "hook" => "inspect !`echo WORD`",
            "interval" => "10m",
            "hooks" => "[hooks-only] inspect Δ 🐉",
            _ => panic!("unexpected variant {variant}"),
        }
        .into();
        assert!(
            builder.skip_shell_expansion(),
            "{name} must preserve literal arguments"
        );
        let body = match *variant {
            "outside" | "hook" => {
                builder.outside_worktree_prompt().unwrap()(&args, *variant == "hook")
            }
            _ => builder
                .try_build_at(
                    &args,
                    BundledPromptContext {
                        project_root: workspace.path(),
                        cwd: workspace.path(),
                        is_preload: false,
                        main_loop_model: Some("claude-sonnet-4-6"),
                        available_tool_names: None,
                        workflow_authoring_base_allowed: false,
                    },
                )
                .unwrap(),
        };
        let text = body.string_at("").unwrap();
        assert_eq!(
            text.len(),
            bytes.parse::<usize>().unwrap(),
            "{name}/{variant}"
        );
        assert_eq!(
            format!("{:x}", Sha256::digest(text)),
            *sha,
            "{name}/{variant}"
        );
    }
}
