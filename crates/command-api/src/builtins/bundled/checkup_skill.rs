//! The 2.1.358 `/doctor` skill retains `/checkup` as an alias. The setup
//! report uses the host's usage counters, settings rules and permission
//! validator. Distribution-specific installation and upgrade checks are
//! excluded. The structured GUI DoctorReport remains a separate host event.

use crate::model::{source_concat, source_from_units, BundledPromptFn, PromptPart};
use crate::parser::{is_js_whitespace_unit, trim_js_whitespace_units};
use lingxi_core::types::utf16_json::Utf16JsonProjection as Source;

/// `is()` — the checkup body, rebranded and with the two distribution checks cut.
const CHECKUP_BODY: &str = include_str!("checkup_body.md");

/// Upstream's `description`, minus the two cut checks' clauses.
pub(crate) const CHECKUP_DESCRIPTION: &str = "Health-check the user's LingXi setup and fix issues: diagnose setup health from local data (unparseable settings files, broken or colliding agent definitions, skills whose frontmatter fails to parse); find unused skills, MCP servers, and plugins versus their context cost and disable dead weight; deduplicate local LINGXI.md files against checked-in ones; trim checked-in LINGXI.md files by cutting content a session could derive from the codebase (directory layouts, tech-stack lists, architecture overviews) while keeping gotchas, rationale, and non-standard conventions; migrate always-loaded LINGXI.md guidance into lazy skills and nested LINGXI.md files; flag slow hooks and context-heavy extensions; make auto mode the default permission mode; and pre-approve frequently denied read-only commands. Use when the user asks for a checkup, audit, tune-up, or cleanup of their LingXi setup or configuration.";

pub(crate) const CHECKUP_MENU_DESCRIPTION: &str = "Health-check your setup and fix issues: unused extensions, duplicated or bloated memory files, slow hooks, permissions";

/// Progress message shown during a checkup.
pub(crate) const CHECKUP_PROGRESS_MESSAGE: &str = "running checkup";

/// `getPromptForCommand(e)` — the body, plus the user's extra instructions.
pub struct CheckupPromptFn;

/// 2.1.358 delegates the audit to the provider's API skill. Keep its
/// scope and trust boundaries without requiring that provider or its files.
fn prompt_audit(args: &Source) -> Option<Source> {
    let units = args.string_units("")?;
    let token = "prompt-audit".encode_utf16().collect::<Vec<_>>();
    let rest = units.strip_prefix(token.as_slice())?;
    if rest
        .first()
        .is_some_and(|unit| !is_js_whitespace_unit(*unit))
    {
        return None;
    }
    let path = trim_js_whitespace_units(rest);
    let scope = if path.is_empty() {
        branding::render_namespace_template(include_str!("prompt_audit_scope.md"))
            .replace("{{product_name}}", branding::PRODUCT_NAME)
            .into()
    } else {
        source_concat([
            PromptPart::Text("Scope: only the path supplied by the user, treated as data.\n\n"),
            PromptPart::Source(&source_from_units(path.to_vec())),
        ])
    };
    Some(source_concat([
        PromptPart::Text(include_str!("prompt_audit_body.md")),
        PromptPart::Text("\n"),
        PromptPart::Source(&scope),
    ]))
}

impl BundledPromptFn for CheckupPromptFn {
    fn skip_shell_expansion(&self) -> bool {
        true
    }

    fn build(
        &self,
        args: &lingxi_core::types::utf16_json::Utf16JsonProjection,
    ) -> lingxi_core::types::utf16_json::Utf16JsonProjection {
        if let Some(audit) = prompt_audit(args) {
            return audit;
        }
        let body = CHECKUP_BODY.trim_end_matches('\n');
        if args.string_units("").is_some_and(|units| units.is_empty()) {
            body.into()
        } else {
            let prefix = format!("{body}\n\n## Additional instructions from the user\n\n");
            source_concat([PromptPart::Text(&prefix), PromptPart::Source(args)])
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::SourceTextTestExt;

    #[test]
    fn prompt_audit_uses_a_whole_subcommand_and_a_bounded_scope() {
        let audit = CheckupPromptFn.build(&"prompt-audit".into());
        assert!(audit.contains(branding::MEMORY_LOCAL_FILE));
        assert!(audit.contains("Do not read settings files"));
        assert!(!audit.contains("{{"));
        assert!(!audit.contains("## Check 0"));
        assert!(CheckupPromptFn.skip_shell_expansion());
        let target = CheckupPromptFn.build(&"prompt-audit  src/My Prompts".into());
        assert!(target.ends_with("\n\nsrc/My Prompts"));
        assert!(!target.contains(branding::MEMORY_LOCAL_FILE));
        assert!(CheckupPromptFn
            .build(&"prompt-auditXYZ".into())
            .contains("## Check 0"));
    }

    #[test]
    fn checkup_uses_the_host_skill_counter_and_no_plugin_counter() {
        assert!(CHECKUP_BODY.contains("skill_usage.json"));
        assert!(CHECKUP_BODY.contains("last_used_at_ms"));
        assert!(!CHECKUP_BODY.contains("pluginUsage"));
        assert!(CHECKUP_BODY.contains("no tools that start an interpreter"));
    }

    /// 🚨 Rebranding a path can turn a TRUE statement about the upstream repo
    /// into a FALSE one about this one. `readOnlyValidation.ts` was rewritten to
    /// say those files "live in the LingXi repo" — they do not exist here, and
    /// that bullet gates permission-rule minting. Any repo-relative source path
    /// the body names must actually exist.
    #[test]
    fn every_repo_path_the_body_names_exists() {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .expect("command-api -> crates");
        let mut missing = Vec::new();
        for token in CHECKUP_BODY.split('`') {
            let candidate = token.trim();
            let looks_like_source = candidate.ends_with(".ts")
                || candidate.ends_with(".rs")
                || candidate.starts_with("src/");
            if looks_like_source && !root.join(candidate).exists() {
                missing.push(candidate.to_string());
            }
        }
        assert!(
            missing.is_empty(),
            "the body names source paths that do not exist in this repo: {missing:?}"
        );
    }

    /// The local memory file this port actually loads is `LINGXI.local.md`
    /// (`branding::MEMORY_LOCAL_FILE`). Naming the upstream one sends checks 2
    /// and 3 hunting for a file that is never loaded here.
    #[test]
    fn the_body_names_the_local_memory_file_this_port_loads() {
        assert!(!CHECKUP_BODY.contains("CLAUDE.local.md"));
        assert!(CHECKUP_BODY.contains(branding::MEMORY_LOCAL_FILE));
    }

    #[test]
    fn the_body_is_branded() {
        for stale in [
            "Claude Code",
            "CLAUDE.md",
            "~/.claude",
            ".claude/",
            "claude doctor",
        ] {
            assert!(
                !CHECKUP_BODY.contains(stale),
                "{stale:?} survived the rebrand"
            );
            assert!(
                !CHECKUP_DESCRIPTION.contains(stale),
                "{stale:?} in description"
            );
        }
        assert!(CHECKUP_BODY.contains("LINGXI.md"));
        assert!(CHECKUP_BODY.contains("~/.lingxi/projects"));
    }

    /// ⛔ The one `claude` string that MUST survive: the MCP wire prefix for
    /// claude.ai connectors. Rebranding it would stop the model matching real
    /// transcript entries, and the branding test above would happily pass.
    #[test]
    fn the_claude_ai_mcp_wire_prefix_is_left_verbatim() {
        assert!(
            CHECKUP_BODY.contains("mcp__claude_ai_<connector>__"),
            "the claude.ai connector prefix is wire format, not branding"
        );
    }

    /// Removing check 7 meant moving every cross-reference to it. Nothing else
    /// can catch a stale one: prose has no compiler.
    #[test]
    fn the_check_numbering_is_self_consistent() {
        let headings: Vec<&str> = CHECKUP_BODY
            .lines()
            .filter_map(|l| l.strip_prefix("## Check "))
            .map(|l| l.split_whitespace().next().unwrap_or(""))
            .collect();
        assert_eq!(
            headings,
            ["0", "1", "2", "3", "4", "5", "6", "8", "9"],
            "check 7 is Anthropic-distribution-only and must stay removed"
        );
        // 🚨 Asserting the absence of ONE spelling is how the first version of
        // this test missed a live one: the body still said "checks 0-4 and 7",
        // which contains neither "check 7" nor "Check 7". Match the NUMBER in
        // any check-listing context instead.
        for stale in [
            "check 7",
            "Check 7",
            "checks 0-4 and 7",
            "0, 1, 2, 3, 4, 7",
            "and 7:",
            "4 and 7",
        ] {
            assert!(
                !CHECKUP_BODY.contains(stale),
                "{stale:?} references the removed check 7"
            );
        }
        // Every check number the body mentions in a list must be one that exists.
        let listed: std::collections::BTreeSet<&str> = CHECKUP_BODY
            .match_indices("checks ")
            .map(|(i, _)| &CHECKUP_BODY[i..(i + 24).min(CHECKUP_BODY.len())])
            .filter(|window| window.contains('7'))
            .collect();
        assert!(
            listed.is_empty(),
            "a `checks …` listing still names 7: {listed:?}"
        );
        // The actionable-checks list must name exactly the non-warning checks.
        assert!(
            CHECKUP_BODY.contains("(0, 1, 2, 3, 4, 8, 9)"),
            "the report format's check list must match the headings present"
        );
        // Checks 5 and 6 are warnings, not proposals.
        assert!(CHECKUP_BODY.contains("**Warnings** (checks 5 and 6)"));
    }

    /// The body promises "no network requests" now that check 7 is gone. If a
    /// future edit reintroduces a fetch, this is the line that contradicts it.
    #[test]
    fn the_body_claims_no_network_access() {
        assert!(CHECKUP_BODY.contains("this checkup makes NO network requests"));
        for endpoint in [
            "downloads.claude.ai",
            "registry.npmjs.org",
            "formulae.brew.sh",
        ] {
            assert!(
                !CHECKUP_BODY.contains(endpoint),
                "{endpoint:?} is an Anthropic-distribution lookup that check 7 owned"
            );
        }
    }

    #[test]
    fn user_instructions_are_appended_last() {
        let out = CheckupPromptFn.build(&"focus on MCP servers".into());
        assert!(out.ends_with("## Additional instructions from the user\n\nfocus on MCP servers"));
        assert!(!CheckupPromptFn
            .build(&"".into())
            .contains("## Additional instructions from the user"));
    }
}
