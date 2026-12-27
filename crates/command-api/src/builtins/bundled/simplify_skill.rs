//! The 2.1.358 `/simplify` body takes a trimmed review target before its instructions.

use crate::model::{source_concat, trim_source_text, BundledPromptFn, PromptPart};

const SIMPLIFY_BODY: &str = include_str!("simplify_body.md");

/// The skill's `description`, verbatim from the binary (`—` → `—`).
pub(crate) const SIMPLIFY_DESCRIPTION: &str = "Review the changed code for reuse, simplification, efficiency, and altitude cleanups, then apply the fixes. Quality only — it does not hunt for bugs; use /code-review for that.";

/// The skill's `argumentHint`, verbatim from the binary.
pub(crate) const SIMPLIFY_ARGUMENT_HINT: &str = "[<target>]";

/// Dynamic prompt builder for `/simplify` (reference `getPromptForCommand`).
pub struct SimplifyPromptFn;

impl BundledPromptFn for SimplifyPromptFn {
    fn skip_shell_expansion(&self) -> bool {
        true
    }

    fn build(
        &self,
        args: &lingxi_core::types::utf16_json::Utf16JsonProjection,
    ) -> lingxi_core::types::utf16_json::Utf16JsonProjection {
        // Reference: `t=e.trim(); `${t?`Review target: \`${t}\`\n\n`:""}${Sob}``
        // — a non-empty (post-trim) argument PREPENDS a `Review target:` line;
        // an empty one returns the body unchanged.
        let target = trim_source_text(args);
        if target
            .string_units("")
            .is_some_and(|units| units.is_empty())
        {
            SIMPLIFY_BODY.into()
        } else {
            source_concat([
                PromptPart::Text("Review target: `"),
                PromptPart::Source(&target),
                PromptPart::Text("`\n\n"),
                PromptPart::Text(SIMPLIFY_BODY),
            ])
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn body_is_the_resolved_inline_template() {
        // Opens with the literal backtick-quoted tagline (an inline-code span in
        // the markdown, not the template delimiter) and every interpolation is
        // resolved — no `${` remains, and the shared `Agent` tool name is inlined.
        assert!(SIMPLIFY_BODY
            .starts_with("`/simplify → 4 cleanup agents in parallel → apply the fixes`"));
        assert!(!SIMPLIFY_BODY.contains("${"));
        assert!(SIMPLIFY_BODY.contains("via the Agent tool"));
        // The four angles are present.
        for h in [
            "### Reuse",
            "### Simplification",
            "### Efficiency",
            "### Altitude",
        ] {
            assert!(SIMPLIFY_BODY.contains(h), "missing angle {h}");
        }
    }

    #[test]
    fn build_empty_arg_returns_body_verbatim() {
        assert_eq!(
            SimplifyPromptFn.build(&"".into()).string_at(""),
            Some(SIMPLIFY_BODY)
        );
        // A whitespace-only arg trims to empty ⇒ still just the body.
        assert_eq!(
            SimplifyPromptFn.build(&"   ".into()).string_at(""),
            Some(SIMPLIFY_BODY)
        );
    }

    #[test]
    fn build_with_target_prepends_review_target_line() {
        // Reference PREPENDS (contrast verify/run which append `## User Request`).
        let out = SimplifyPromptFn.build(&"pull/42".into());
        assert_eq!(
            out.string_at(""),
            Some(format!("Review target: `pull/42`\n\n{SIMPLIFY_BODY}").as_str())
        );
        // The arg is trimmed before wrapping.
        assert_eq!(SimplifyPromptFn.build(&"  pull/42  ".into()), out);
    }
}
