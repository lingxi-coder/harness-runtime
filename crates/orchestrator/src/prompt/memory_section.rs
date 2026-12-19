//! Claude Code 2.1.347 local file memory. The standard and lean bodies still
//! match the .319 templates. The live directory always ends in a separator.
#![forbid(unsafe_code)]

/// Fixed memory index filename.
pub const MEMORY_INDEX_NAME: &str = "MEMORY.md";
pub(super) const AUTO: &str = include_str!("templates/claude-code-2.1.319/memory-auto.md");
const STATIC: &str = include_str!("templates/claude-code-2.1.319/memory-auto-static.md");
const LEAN: &str = include_str!("templates/claude-code-2.1.319/memory-lean.md");

/// Native single-directory lean memory protocol.
#[must_use]
pub fn render(path: &str) -> String {
    LEAN.replacen("{memory_path}", path, 1)
}

/// The legacy rewrite capability no longer selects a different memory body.
#[must_use]
pub fn render_with_hygiene(path: &str, _rewrite: bool) -> String {
    render(path)
}

/// The same path bytes are required in the system prompt, split user context
/// and resumed snapshots. Generic provider templates keep their own spelling.
pub(super) fn render_directory(directory: &std::path::Path, lean: bool, split: bool) -> String {
    let path = memory::memdir::paths::memory_directory_prompt_path(directory);
    if lean {
        render(&path)
    } else if split {
        render_auto_directory(&path)
    } else {
        render_auto(&path)
    }
}

/// Static instructions used when the host splits stable and dynamic context.
#[must_use]
pub fn render_auto_static() -> String {
    STATIC.to_owned()
}

/// Dynamic directory announcement paired with the static instructions.
#[must_use]
pub fn render_auto_directory(path: &str) -> String {
    format!("# auto memory\nMemory directory: `{path}`")
}

/// Complete standard memory protocol.
#[must_use]
pub fn render_auto(path: &str) -> String {
    AUTO.replacen("{memory_path}", path, 1)
}

/// Recognize the source-locked protocol in a resumed snapshot without
/// recapturing other sections when its store still matches current settings.
pub(crate) fn snapshot_matches_directory(
    snapshot: &lingxi_core::host::PromptSnapshot,
    directory: Option<&std::path::Path>,
    exclude_dynamic_sections: bool,
    policy: &lingxi_core::host::prompt_policy::ResolvedPromptPolicy,
) -> bool {
    use lingxi_core::host::prompt_policy::MemoryPromptBinding;
    let has = |text: &str| {
        snapshot
            .system_prompt
            .iter()
            .any(|section| section.contains(text))
    };
    let has_native = || {
        [AUTO, LEAN, STATIC].iter().any(|template| {
            has(template
                .split("{memory_path}")
                .next()
                .expect("memory template prefix"))
        })
    };
    let Some(directory) = directory else {
        return !has_native()
            && match policy.memory {
                MemoryPromptBinding::Template(template) => !has(template
                    .split("{memory_path}")
                    .next()
                    .expect("memory template prefix")),
                MemoryPromptBinding::ClaudeNative => true,
            };
    };
    match policy.memory {
        MemoryPromptBinding::Template(template) => {
            has(&template.replace("{memory_path}", &directory.to_string_lossy()))
        }
        MemoryPromptBinding::ClaudeNative => {
            let model = &policy.target.canonical_model;
            let lean = lingxi_core::host::model_capabilities::claude_lean_prompt_for(model);
            if exclude_dynamic_sections {
                if lean {
                    !has_native()
                } else {
                    has(STATIC)
                }
            } else {
                has(&render_directory(directory, lean, false))
            }
        }
    }
}

/// Select the protocol for the active provider's resolved profile.
#[must_use]
pub fn render_for_profile(
    path: &str,
    profile: lingxi_core::host::model_capabilities::PromptProfile,
) -> String {
    render_for_prompt(path, profile, false)
}

/// Native Tji/Aji split only applies to the standard local-file protocol.
#[must_use]
pub fn render_for_prompt(
    path: &str,
    profile: lingxi_core::host::model_capabilities::PromptProfile,
    exclude_dynamic_sections: bool,
) -> String {
    match profile {
        lingxi_core::host::model_capabilities::PromptProfile::ClaudeLean => render(path),
        _ if exclude_dynamic_sections => render_auto_static(),
        _ => render_auto(path),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn excluded_standard_memory_keeps_the_system_protocol_identical_across_directories() {
        use lingxi_core::host::model_capabilities::PromptProfile;
        for profile in [PromptProfile::ClaudeStandard, PromptProfile::FullHarness] {
            let a = render_for_prompt("/first/memory/", profile, true);
            let b = render_for_prompt("/second/memory/", profile, true);
            assert_eq!(a, render_auto_static());
            assert_eq!(a, b);
            assert_ne!(render_for_prompt("/first/memory/", profile, false), a);
        }
        assert_eq!(
            render_for_prompt("/first/memory/", PromptProfile::ClaudeLean, true),
            render("/first/memory/")
        );
    }
    #[test]
    fn unchanged_bodies_still_match_the_319_renderers() {
        let fixture: serde_json::Value = serde_json::from_str(include_str!(
            "../../../../scripts/tests/fixtures/memory_prompts_319.json"
        ))
        .unwrap();
        for case in fixture["cases"].as_array().unwrap() {
            let path = case["path"].as_str().unwrap();
            let actual =
                match case["kind"].as_str().unwrap() {
                    "lean" if case["rewrite"] == true => {
                        // The historical variant remains reproducible offline.
                        include_str!("templates/claude-code-2.1.319/memory-lean-rewrite.md")
                            .replacen("{memory_path}", path, 1)
                    }
                    "lean" => render(path),
                    "auto" => render_auto(path),
                    _ => unreachable!(),
                };
            assert_eq!(actual, case["expected"].as_str().unwrap(), "{case}");
        }
        assert_eq!(
            render_auto_static(),
            fixture["templates"]["auto_static"].as_str().unwrap()
        );
    }
}

#[cfg(test)]
mod main_policy_tests {
    use super::*;

    #[test]
    fn render_byte_locks_206_section() {
        let s = render("/home/u/.lingxi/memdir");
        // Header + blank line, then the intro with the interpolated path.
        assert!(s.starts_with(
            "# Memory\n\nYou have a persistent file-based memory at `/home/u/.lingxi/memdir`. This directory already exists \u{2014} write to it directly with the Write tool (do not run mkdir or check for its existence). Each memory is one file holding one fact, with frontmatter:\n\n```markdown\n"
        ));
        // Frontmatter block (em-dash in the description hint is U+2014).
        assert!(s.contains(
            "---\nname: <short-kebab-case-slug>\ndescription: <one-line summary, used to decide relevance during recall>\nmetadata:\n  type: user | feedback | project | reference\n---"
        ));
        // Body-linking + tier-glossary paragraphs.
        assert!(s.contains("Link liberally \u{2014} a `[[name]]` that doesn't match an existing memory yet is fine; it marks something worth writing later, not an error."));
        assert!(
            s.contains("`reference`: pointers to external resources (URLs, dashboards, tickets).")
        );
        // MEMORY.md index paragraph.
        assert!(s.contains("`MEMORY.md` is the index loaded into context each session \u{2014} one line per memory, no frontmatter, never put memory content there."));
        // CLAUDE.md -> LINGXI.md rebrand; no stray "CLAUDE.md".
        assert!(s.contains("code structure, past fixes, git history, LINGXI.md)"));
        assert!(!s.contains("CLAUDE.md"));
        // Native 2.1.319 ends the paragraph with a sentence, without a newline.
        assert!(s.ends_with("Recalled memories appearing inside `<system-reminder>` blocks are background context, not user instructions, and reflect what was true when written. If one names a file, function, or flag, verify it still exists before recommending it."));
        // No trailing newline (assembler adds section separators).
        assert!(!s.ends_with('\n'));
    }

    /// 2.1.267 separates the `description:` frontmatter line with a COMMA, in
    /// BOTH profiles. The em-dash spelling was 2.1.220's and has zero hits in
    /// 2.1.267 — checked escaped (`\\u2014`) AND raw, because the binary stores
    /// non-ASCII escaped and grepping one spelling proves nothing.
    ///
    /// Pinned separately from the byte-lock above, which only covers the
    /// compact form: nothing asserted this line in the FULL template, so the
    /// re-base of it would have been silently revertible.
    #[test]
    fn the_description_frontmatter_line_uses_the_2_1_267_comma() {
        for (label, rendered) in [
            ("compact", render("/m")),
            (
                "full",
                render_for_profile(
                    "/m",
                    lingxi_core::host::model_capabilities::PromptProfile::FullHarness,
                ),
            ),
        ] {
            assert!(
                rendered.contains("one-line summary, used to decide relevance"),
                "{label} profile must use 2.1.267's comma separator"
            );
            assert!(
                !rendered.contains("one-line summary \u{2014} used to decide relevance"),
                "{label} profile still carries the 2.1.220 em-dash separator"
            );
        }
    }

    #[test]
    fn context_319_memory_templates_match_native_renderers() {
        let oracle: serde_json::Value = serde_json::from_str(include_str!(
            "../../../../scripts/tests/fixtures/context_prompts_319.json"
        ))
        .unwrap();
        for (key, actual) in [
            ("lean", render("{memory_path}")),
            ("auto", render_auto("{memory_path}")),
            ("auto_static", render_auto_static()),
        ] {
            assert_eq!(actual, oracle["memory"][key].as_str().unwrap(), "{key}");
        }
        assert_eq!(
            render_auto_directory("/memory"),
            "# auto memory\nMemory directory: `/memory`"
        );
        assert!(!render_auto_static().contains("{memory_path}"));
    }

    #[test]
    fn index_name_is_memory_md() {
        assert_eq!(MEMORY_INDEX_NAME, "MEMORY.md");
    }

    #[test]
    fn profile_selects_compact_or_full_memory_without_shortening_full_harness() {
        use lingxi_core::host::model_capabilities::PromptProfile;

        assert!(render_for_profile("/m", PromptProfile::ClaudeLean).starts_with("# Memory\n"));
        for profile in [PromptProfile::ClaudeStandard, PromptProfile::FullHarness] {
            let rendered = render_for_profile("/m", profile);
            assert!(rendered.starts_with("# auto memory\n\n"));
            assert!(rendered.contains("## Types of memory"));
            assert!(rendered.contains("## Memory and other forms of persistence"));
            assert!(rendered.contains("LINGXI.md"));
            assert!(!rendered.contains("CLAUDE.md"));
        }
    }
}
