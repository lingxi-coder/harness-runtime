//! Skill text for inline visualizations.
//!
//! The bundled command has no on-disk skill root. Keep its offline rendering
//! and Dataset guidance self-contained. The optional validation step names
//! the host's shell tool only when that tool is available.

const SKILL: &str = include_str!("../assets/skill/SKILL.md");
const DATASET_MARKER: &str = "<!-- dataset-reference -->\n";

fn sections() -> (&'static str, &'static str) {
    SKILL
        .split_once(DATASET_MARKER)
        .expect("missing Dataset reference")
}

/// Explicit topic lookup works without a skill directory on both mobile and desktop.
#[must_use]
pub fn dataset_guide(request: &str) -> Option<&'static str> {
    let needs_data = request
        .split(|c: char| !c.is_ascii_alphanumeric())
        .any(|word| {
            [
                "dataset",
                "datasets",
                "teamvisualization",
                "teamdataset",
                "channel",
                "dm",
            ]
            .iter()
            .any(|key| word.eq_ignore_ascii_case(key))
        })
        || [
            "数据集",
            "云端表单",
            "云端数据表",
            "数据权限",
            "会话数据",
            "可视化数据卡片",
            "频道",
            "私聊",
            "共享卡片",
            "lingxi.data",
            "共享数据",
            "绑定数据",
        ]
        .iter()
        .any(|key| request.contains(key));
    needs_data.then(|| sections().1)
}
const SHELL_TOOL: &str = "{{SHELL_TOOL}}";
const IF_SHELL: &str = "<!-- if-shell -->\n";
const END_IF_SHELL: &str = "<!-- end-if-shell -->\n";

/// Skill name, `/visualize`.
pub const SKILL_NAME: &str = "visualize";

/// The skill Markdown (frontmatter included) for a host whose shell tool is
/// `shell_tool` (`Bash` on desktop, `Shell` on mobile), or none.
#[must_use]
pub fn skill_markdown(shell_tool: Option<&str>) -> String {
    let (mut rest, _) = sections();
    let mut out = String::with_capacity(rest.len());
    while let Some(start) = rest.find(IF_SHELL) {
        out.push_str(&rest[..start]);
        let after = &rest[start + IF_SHELL.len()..];
        let end = after
            .find(END_IF_SHELL)
            .expect("unterminated if-shell block in SKILL.md");
        if let Some(tool) = shell_tool {
            out.push_str(&after[..end].replace(SHELL_TOOL, tool));
        }
        rest = &after[end + END_IF_SHELL.len()..];
    }
    out.push_str(rest);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frontmatter(markdown: &str) -> &str {
        markdown
            .strip_prefix("---\n")
            .and_then(|rest| rest.split_once("\n---\n"))
            .map(|(frontmatter, _)| frontmatter)
            .unwrap()
    }

    /// Display columns: CJK and other wide characters count double.
    fn columns(text: &str) -> usize {
        text.chars()
            .map(|c| {
                if (c as u32) >= 0x1100 && !c.is_ascii() {
                    2
                } else {
                    1
                }
            })
            .sum()
    }

    #[test]
    fn frontmatter_follows_the_skill_contract() {
        let markdown = skill_markdown(Some("Bash"));
        let frontmatter = frontmatter(&markdown);
        assert!(frontmatter.contains("name: visualize\n"));
        assert!(frontmatter.contains("session-modes: chat, code"));
        for forbidden in [
            "allowed-tools",
            "context:",
            "agent:",
            "shell:",
            "background:",
        ] {
            assert!(!frontmatter.contains(forbidden), "{forbidden}");
        }
        let description = frontmatter
            .lines()
            .find_map(|line| line.strip_prefix("description: "))
            .unwrap();
        assert!(columns(description) <= 180, "{}", columns(description));
    }

    #[test]
    fn shell_step_is_substituted_or_omitted() {
        let desktop = skill_markdown(Some("Bash"));
        assert!(desktop.contains("with the `Bash` tool"));
        assert!(!desktop.contains("{{"), "no placeholder survives");
        assert!(!desktop.contains("if-shell"));
        let mobile = skill_markdown(Some("Shell"));
        assert!(mobile.contains("with the `Shell` tool"));
        let none = skill_markdown(None);
        assert!(!none.contains("file_path"));
        assert!(!none.contains("if-shell") && !none.contains("{{"));
        assert!(none.contains("3. Fix whatever the tool reports"));
    }

    #[test]
    fn body_has_no_embedded_shell_syntax() {
        for markdown in [skill_markdown(Some("Shell")), skill_markdown(None)] {
            assert!(!markdown.contains("```!"));
            assert!(!markdown.contains("!`"));
        }
    }

    #[test]
    fn dataset_guide_is_only_loaded_for_related_requests() {
        for request in ["", "compare latency", "画饼图", "datasetting"] {
            assert!(dataset_guide(request).is_none());
        }
        for request in [
            "datasets",
            "Dataset",
            "频道库存",
            "数据集",
            "云端表单",
            "云端数据表",
            "会话数据",
            "可视化数据卡片",
            "DM",
            "lingxi.data",
        ] {
            let guide = dataset_guide(request).unwrap();
            assert!(guide.contains("lingxi.data.watch("));
            assert!(guide.contains("lingxi.data.form("));
            assert!(guide.contains("lingxi.data.patch("));
            assert!(guide.contains("lingxi.data.insert(alias, { changes, partition })"));
            assert!(guide.contains("page.partitions.includes(partition)"));
            assert!(guide.contains("Only the host-published `records`"));
            assert!(guide.contains("page.canInsert === true"));
            assert!(guide.contains("single Save"));
            assert!(guide.contains("TeamDataset"));
        }
        assert!(!skill_markdown(None).contains("reviewDraft("));
    }

    #[test]
    fn example_fragments_pass_the_offline_publisher_on_every_host() {
        for shell in [None, Some("Bash"), Some("Shell")] {
            let markdown = skill_markdown(shell) + dataset_guide("datasets").unwrap();
            let mut examples = markdown.split("\n```html\n").skip(1).peekable();
            assert!(examples.peek().is_some(), "missing runnable widget example");
            for example in examples {
                let (html, _) = example.split_once("\n```").expect("closed HTML fence");
                assert_eq!(
                    crate::checks::check_fragment(html),
                    crate::checks::FragmentReport::default(),
                    "invalid example for {shell:?}"
                );
                assert!(!html.contains("window.openai"));
                assert!(!html.contains("document.currentScript"));
            }
        }
    }

    #[test]
    fn workflow_stays_on_the_inline_widget() {
        let workflow = skill_markdown(None);
        assert!(workflow.contains("Visualization"));
        assert!(workflow.contains("action"));
        assert!(!workflow.contains("artifact-design"));
        assert!(!workflow.contains("plan-artifact"));
        assert!(!workflow.contains("Artifact"));
        assert!(!workflow.contains("LocalApp"));
        assert!(!workflow.contains("local-app"));
        assert!(!workflow.contains("`Page`"));
    }
}
