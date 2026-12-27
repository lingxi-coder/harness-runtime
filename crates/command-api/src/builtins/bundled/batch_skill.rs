//! `/batch` plans parallel work in isolated worktrees. Dispatch checks Git and
//! the registered WorktreeCreate hook before giving workers instructions.

use crate::model::{source_concat, trim_source_text, BundledPromptFn, PromptPart};
use lingxi_core::types::utf16_json::Utf16JsonProjection as Source;

const BATCH_TEMPLATE: &str = include_str!("batch_body.md");

const NO_WORKTREE: &str = "The `/batch` command runs each agent in its own isolated worktree, and none can be created here: this directory is not in a git repository and no WorktreeCreate hook is configured. Run `/batch` from inside a git repository, or configure WorktreeCreate and WorktreeRemove hooks in settings.json for another version-control system.";

const HOOK_VERSION_CONTROL: &str = r#"## Version control

This directory is not a git repository: worker worktrees come from a WorktreeCreate hook, so `isolation: "worktree"` works as above, but git and `gh` commands do not. Say so in every worker prompt, and when you copy the worker instructions, replace step 4 with: commit and publish the change with this project's own version-control commands, and end with `PR: none — <what was published instead>` when no pull request can be opened. In Phase 3, a worker that reports what it published instead of a PR URL counts as done; show that report in the PR column.

"#;

/// No-argument usage message.
const BATCH_USAGE: &str = "Provide an instruction describing the batch change you want to make.\n\nExamples:\n  /batch migrate from react to vue\n  /batch replace all uses of lodash with native equivalents\n  /batch add type annotations to all untyped function parameters";

/// The skill's `description`, verbatim from the binary.
pub(crate) const BATCH_DESCRIPTION: &str = "Research and plan a large-scale change, then execute it in parallel across 5–30 isolated worktree agents that each open a PR.";

/// The skill's `whenToUse`, verbatim from the binary.
pub(crate) const BATCH_WHEN_TO_USE: &str = "Use when the user wants to make a sweeping, mechanical change across many files (migrations, refactors, bulk renames) that can be decomposed into independent parallel units.";

/// The skill's `argumentHint`, verbatim from the binary.
pub(crate) const BATCH_ARGUMENT_HINT: &str = "<instruction>";

/// Dynamic prompt builder for `/batch` (reference `getPromptForCommand`).
pub struct BatchPromptFn;

impl BundledPromptFn for BatchPromptFn {
    fn skip_shell_expansion(&self) -> bool {
        true
    }

    fn outside_worktree_prompt(&self) -> Option<crate::OutsideWorktreePrompt> {
        Some(|args, has_hook| {
            if has_hook {
                render(args, HOOK_VERSION_CONTROL)
            } else {
                NO_WORKTREE.into()
            }
        })
    }

    fn build(&self, args: &Source) -> Source {
        render(args, "")
    }
}

fn render(args: &Source, version_control: &str) -> Source {
    let target = trim_source_text(args);
    if target
        .string_units("")
        .is_some_and(|units| units.is_empty())
    {
        BATCH_USAGE.into()
    } else {
        let (prefix, suffix) = BATCH_TEMPLATE
            .split_once("${e}")
            .expect("batch template has one instruction interpolation");
        let (workers, progress) = suffix
            .split_once("## Phase 3:")
            .expect("batch template has a progress section");
        source_concat([
            PromptPart::Text(prefix),
            PromptPart::Source(&target),
            PromptPart::Text(workers),
            PromptPart::Text(version_control),
            PromptPart::Text("## Phase 3:"),
            PromptPart::Text(progress),
        ])
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::SourceTextTestExt;

    #[test]
    fn template_is_resolved_except_the_instruction() {
        // Every interpolation but the `${e}` instruction is pre-resolved.
        assert!(BATCH_TEMPLATE.contains("${e}"));
        assert_eq!(BATCH_TEMPLATE.matches("${").count(), 1);
        assert!(BATCH_TEMPLATE.contains("`ExitPlanMode`"));
        // Tool names resolved to LingXi's own.
        assert!(BATCH_TEMPLATE.contains("`Agent`") || BATCH_TEMPLATE.contains("Agent"));
        assert!(BATCH_TEMPLATE.contains("EnterPlanMode"));
        assert!(BATCH_TEMPLATE.contains("AskUserQuestion"));
        assert!(BATCH_TEMPLATE.contains("skill: \"code-review\""));
        // 5–30 unit bounds inlined.
        assert!(BATCH_TEMPLATE.contains('5') && BATCH_TEMPLATE.contains("30"));
    }

    #[test]
    fn empty_arg_returns_usage() {
        assert_eq!(
            BatchPromptFn.build(&"".into()).string_at(""),
            Some(BATCH_USAGE)
        );
        assert_eq!(
            BatchPromptFn.build(&"   ".into()).string_at(""),
            Some(BATCH_USAGE)
        );
        assert!(BatchPromptFn
            .build(&"".into())
            .starts_with("Provide an instruction"));
    }

    #[test]
    fn instruction_is_substituted_into_the_template() {
        let out = BatchPromptFn.build(&"migrate lodash to native".into());
        assert!(!out.contains("${e}"));
        assert!(out.contains("## User Instruction\n\nmigrate lodash to native"));
        assert!(out.starts_with("# Batch: Parallel Work Orchestration"));
    }
}
