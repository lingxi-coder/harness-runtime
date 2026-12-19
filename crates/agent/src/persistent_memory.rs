//! Scoped memory for a named role. Main-thread and child roles share the
//! same host-selected roots, protocol and exact UTF-16 index rendering.

use lingxi_core::host::{
    instruction_memory_sanitize::sanitize_memory_body_utf16, instructions::AgentMemoryContext,
    rooted_fs,
};
use lingxi_core::types::{utf16_json::Utf16JsonProjection, WritableScope};
use std::io::Read;
use std::path::PathBuf;

const EMPTY: &str =
    "Your MEMORY.md is currently empty. When you save new memories, they will appear here.";

fn slug(name: &str) -> String {
    // The native non-Unicode JS regexp substitutes one dash per code unit.
    name.encode_utf16()
        .map(|unit| match u8::try_from(unit) {
            Ok(c) if c.is_ascii_alphanumeric() || matches!(c, b'_' | b'-') => char::from(c),
            _ => '-',
        })
        .collect()
}

fn render(context: &AgentMemoryContext, name: &str, scope: WritableScope) -> Option<Vec<u16>> {
    let (root, mut relative, note) = match scope {
        WritableScope::User => (
            context.config_home.as_ref()?,
            PathBuf::from("agent-memory"),
            "- Since this memory is user-scope, keep learnings general since they apply across all projects",
        ),
        WritableScope::Project => (
            &context.project_root,
            PathBuf::from(branding::DOT_DIR).join("agent-memory"),
            "- Since this memory is project-scope and shared with your team via version control, tailor your memories to this project",
        ),
        WritableScope::Local => (
            &context.project_root,
            PathBuf::from(branding::DOT_DIR).join("agent-memory-local"),
            "- Since this memory is local-scope (not checked into version control), tailor your memories to this project and machine",
        ),
    };
    if name.is_empty() || !root.is_absolute() {
        return None;
    }
    relative.push(slug(name));
    let identity = rooted_fs::root_identity(root).ok()?;
    let mut path = PathBuf::new();
    for component in relative.iter() {
        path.push(component);
        rooted_fs::ensure_directory_identity_pinned(root, &path, &identity).ok()?;
    }
    let directory = memory::memdir::paths::memory_directory_prompt_path(&root.join(&relative));
    let protocol = context
        .protocol
        .replacen("# auto memory", "# Persistent Agent Memory", 1)
        .replacen("{memory_path}", &directory, 1);
    let mut units: Vec<u16> = format!("\n\n{protocol}{note}\n\n## MEMORY.md\n\n")
        .encode_utf16()
        .collect();
    // Named-role MEMORY.md is a raw index. Its YAML and comments are content.
    let mut raw = Vec::new();
    if let Ok(file) =
        rooted_fs::open_read_file_pinned(root, &relative.join("MEMORY.md"), Some(&identity))
    {
        file.take(memory::MAX_MEMORY_FILE_SIZE as u64 + 1)
            .read_to_end(&mut raw)
            .ok()?;
        if raw.len() > memory::MAX_MEMORY_FILE_SIZE {
            return None;
        }
    }
    let view = memory::truncate_memory_index(&String::from_utf8_lossy(&raw));
    // The empty-state decision precedes invisible-character removal.
    if view.byte_count == 0 {
        units.extend(EMPTY.encode_utf16());
    } else {
        units.extend(sanitize_memory_body_utf16(&view.content.string_units("")?));
    }
    Some(units)
}

/// Bind the index once to the role source. Never modify the stored definition
/// or turn a display string back into a source string after truncation.
pub async fn append(
    role: Utf16JsonProjection,
    context: AgentMemoryContext,
    name: String,
    scope: WritableScope,
) -> Utf16JsonProjection {
    let Ok(Some(suffix)) =
        tokio::task::spawn_blocking(move || render(&context, &name, scope)).await
    else {
        return role;
    };
    let Some(mut units) = role.string_units("") else {
        return role;
    };
    units.extend(suffix);
    Utf16JsonProjection::root_string(String::from_utf16_lossy(&units), units)
        .expect("the role and memory index are an exact UTF-16 string")
}
