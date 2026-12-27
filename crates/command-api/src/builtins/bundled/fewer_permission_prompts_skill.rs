//! The 2.1.358 `/fewer-permission-prompts` body with host paths and the runtime read-only command validator.

use crate::model::{source_concat, BundledPromptFn, PromptPart};

const FEWER_PERMISSION_PROMPTS_BODY: &str = include_str!("fewer_permission_prompts_body.md");

/// The skill's `description`, verbatim (with `.claude/settings.json` rebranded).
pub(crate) const FEWER_PERMISSION_PROMPTS_DESCRIPTION: &str = "Scan your transcripts for common read-only Bash and MCP tool calls, then add a prioritized allowlist to project .lingxi/settings.json to reduce permission prompts.";

/// Dynamic prompt builder for `/fewer-permission-prompts`.
pub struct FewerPermissionPromptsPromptFn;

impl BundledPromptFn for FewerPermissionPromptsPromptFn {
    fn skip_shell_expansion(&self) -> bool {
        true
    }

    fn build(
        &self,
        args: &lingxi_core::types::utf16_json::Utf16JsonProjection,
    ) -> lingxi_core::types::utf16_json::Utf16JsonProjection {
        // Reference: `t=Ynb(); if(e) t+="\n\n## Additional instructions from the
        // user\n\n"+e`. Note the header differs from the file-based skills'
        // `## User Request`, and the reference tests raw truthiness (not trim).
        if args.string_units("").is_some_and(|units| units.is_empty()) {
            FEWER_PERMISSION_PROMPTS_BODY.into()
        } else {
            let prefix = format!(
                "{FEWER_PERMISSION_PROMPTS_BODY}\n\n## Additional instructions from the user\n\n"
            );
            source_concat([PromptPart::Text(&prefix), PromptPart::Source(args)])
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn body_is_inline_and_branded() {
        assert!(FEWER_PERMISSION_PROMPTS_BODY.starts_with("# Fewer Permission Prompts"));
        assert!(!FEWER_PERMISSION_PROMPTS_BODY.contains(".claude/"));
        assert!(!FEWER_PERMISSION_PROMPTS_BODY.contains("Claude Code"));
        assert!(FEWER_PERMISSION_PROMPTS_BODY.contains(".lingxi/settings.json"));
    }

    #[test]
    fn build_appends_additional_instructions_header() {
        assert_eq!(
            FewerPermissionPromptsPromptFn
                .build(&"".into())
                .string_at(""),
            Some(FEWER_PERMISSION_PROMPTS_BODY)
        );
        let out = FewerPermissionPromptsPromptFn.build(&"prefer git read-only".into());
        let expected = format!(
            "{FEWER_PERMISSION_PROMPTS_BODY}\n\n## Additional instructions from the user\n\nprefer git read-only"
        );
        assert_eq!(out.string_at(""), Some(expected.as_str()));
    }
}
