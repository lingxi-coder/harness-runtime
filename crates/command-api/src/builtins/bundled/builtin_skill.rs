//! Prompt adapter for a Skill API desktop builtin.

use crate::model::{BundledPromptContext, BundledPromptFn};
use lingxi_core::types::utf16_json::Utf16JsonProjection;

/// A slash registration that shares its prompt body and metadata with the
/// desktop `SkillRegistry` entry of the same name.
pub struct DesktopBuiltinSkillPromptFn {
    name: &'static str,
}

impl DesktopBuiltinSkillPromptFn {
    /// Construct a prompt adapter for a registered desktop skill name.
    pub const fn new(name: &'static str) -> Self {
        Self { name }
    }
}

impl BundledPromptFn for DesktopBuiltinSkillPromptFn {
    fn skip_shell_expansion(&self) -> bool {
        matches!(
            self.name,
            "decision"
                | "create-bot"
                | "lingxi-api"
                | "document-authoring"
                | "artifact-design"
                | "plan-artifact"
        )
    }

    fn try_build_at(
        &self,
        args: &Utf16JsonProjection,
        context: BundledPromptContext<'_>,
    ) -> std::io::Result<Utf16JsonProjection> {
        if let ("lingxi-api", Some(names)) = (self.name, context.available_tool_names) {
            return Ok(skill::builtin::lingxi_api_prompt_with_tools(args, names));
        }
        Ok(self.build(args))
    }

    fn build(&self, args: &Utf16JsonProjection) -> Utf16JsonProjection {
        skill::desktop_builtin_skill_prompt(self.name, args)
            .expect("slash builtin is registered in the desktop SkillRegistry")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn device_guide_uses_only_the_callers_effective_control_tools() {
        let prompt = DesktopBuiltinSkillPromptFn::new("lingxi-api");
        let cwd = std::path::Path::new(".");
        let expand = |args: &str, names: Option<&[Utf16JsonProjection]>| {
            prompt
                .try_build_at(
                    &args.into(),
                    BundledPromptContext {
                        project_root: cwd,
                        cwd,
                        is_preload: false,
                        main_loop_model: None,
                        available_tool_names: names,
                        workflow_authoring_base_allowed: false,
                    },
                )
                .unwrap()
        };
        let args = "devices";
        assert_eq!(expand(args, None), prompt.build(&args.into()));
        for (pool, expected) in [
            (vec![], "none"),
            (vec!["android_use"], "Android (android_use)"),
            (
                vec!["mcp__computer-use__screenshot"],
                "desktop (computer-use MCP)",
            ),
            (vec!["mcp__claude-in-chrome__tabs_context_mcp"], "browser"),
            (
                vec!["browser", "android_use"],
                "Android (android_use), browser",
            ),
            (
                vec!["mcp__third-party__android_use", "untrusted-name"],
                "none",
            ),
        ] {
            let names: Vec<_> = pool.into_iter().map(Utf16JsonProjection::from).collect();
            let result = expand(args, Some(&names));
            let text = result.string_at("").unwrap();
            assert!(text.contains(&format!("session's catalog: {expected}.")));
            assert!(!text.contains("untrusted-name"));
            assert_eq!(expand("teams", Some(&names)), prompt.build(&"teams".into()));
        }
    }

    #[test]
    fn slash_bodies_share_the_registered_skill_source() {
        for (name, expected_marker) in [
            ("create-bot", "# Create a Bot".to_owned()),
            (
                "document-authoring",
                format!("Document authoring in {}", branding::PRODUCT_NAME),
            ),
            (
                "lingxi-api",
                format!("{} API guide", branding::PRODUCT_NAME),
            ),
            (
                "plugin-authoring",
                ".lingxi-plugin/\n    plugin.json".to_owned(),
            ),
            (
                "artifact-design",
                "Publish a private page on this computer with the `Page` tool".to_owned(),
            ),
            (
                "plan-artifact",
                "Approval of an implementation plan still uses `ExitPlanMode`".to_owned(),
            ),
        ] {
            let prompt = DesktopBuiltinSkillPromptFn::new(name).build(&"".into());
            let skill = skill::desktop_builtin_skill(name).expect("desktop builtin skill");

            assert_eq!(prompt, skill.content);
            assert!(
                prompt
                    .string_at("")
                    .is_some_and(|body| body.contains(expected_marker.as_str())),
                "the shared body for {name} contains its expected content"
            );
        }
    }
}
