//! Compare an Auto Dream's own index edits with actual files. Unlisting a
//! topic is never authority to delete it. Only the normal tool gate may do so.
use super::{protected_component, MemoryAgentToolInvoker, MemoryMutationRoot};
use lingxi_core::host::memory_tool_scope::run_memory_blocking;
use lingxi_core::types::{ConversationMessage, MessageId};
use std::collections::{BTreeMap, BTreeSet};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, OnceLock};
use tokio::sync::OnceCell;

const INDEX: &str = "MEMORY.md";
const UNLISTED: &str = "Still on disk after its link was removed: ";
const MAX_REVIEW_ITEMS: usize = 8;

fn topic_name(name: &str) -> bool {
    name.ends_with(".md")
        && !name.eq_ignore_ascii_case(INDEX)
        && name.starts_with(char::is_alphanumeric)
        && name
            .chars()
            .all(|ch| ch.is_alphanumeric() || "._- ".contains(ch))
        && !protected_component(name.as_ref())
}

/// Only consider literal, top-level topic links in the native index format.
/// No directory walks, shell parsing, external URLs, or symlink traversal.
fn ordered_links(index: &str) -> Vec<String> {
    let mut seen = BTreeSet::new();
    index
        .lines()
        .filter_map(|line| {
            let entry = line.trim_start().strip_prefix("- [")?;
            let (_, tail) = entry.split_once("](")?;
            let (target, _) = tail.split_once(')')?;
            let name = target.strip_prefix("./").unwrap_or(target);
            (topic_name(name) && seen.insert(name)).then(|| name.to_owned())
        })
        .collect()
}

fn links(index: &str) -> BTreeSet<String> {
    ordered_links(index).into_iter().collect()
}

fn read_index(root: &MemoryMutationRoot) -> Option<String> {
    let mut text = String::new();
    root.open_index()
        .ok()?
        .take(crate::MAX_MEMORY_FILE_SIZE as u64 + 1)
        .read_to_string(&mut text)
        .ok()?;
    (text.len() <= crate::MAX_MEMORY_FILE_SIZE).then_some(text)
}

fn exists(path: &Path) -> Option<bool> {
    match std::fs::symlink_metadata(path) {
        Ok(meta) if meta.is_file() && !meta.is_symlink() => {
            #[cfg(unix)]
            if std::os::unix::fs::MetadataExt::nlink(&meta) != 1 {
                return None;
            }
            Some(true)
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Some(false),
        _ => None,
    }
}

#[derive(Default)]
pub(super) struct Review {
    before: OnceCell<Inventory>,
    // Only use index entries the worker actually saw, before its first mutation.
    original_order: OnceLock<Vec<String>>,
    merge_paths: Mutex<Vec<(String, String)>>,
    new_reads: AtomicBool,
    topics: Mutex<BTreeMap<String, BTreeSet<String>>>,
    pending: Mutex<BTreeMap<String, String>>,
}

fn body_words(text: &str) -> BTreeSet<String> {
    let text = text
        .strip_prefix("---\n")
        .and_then(|s| s.split_once("\n---\n"))
        .map_or(text, |(_, body)| body);
    text.split(|c: char| !c.is_alphanumeric())
        .filter(|word| word.len() <= 96 && word.chars().count() >= 3)
        .take(512)
        .map(str::to_lowercase)
        .collect()
}

fn overlaps(a: &BTreeSet<String>, b: &BTreeSet<String>) -> bool {
    let shared = a.intersection(b).count();
    shared >= 5 && shared * 5 >= a.len().min(b.len()) * 3
}

impl Review {
    /// Use only successful tool results already visible to this worker.
    /// Never open unlisted topics to discover possible overlaps.
    pub(super) fn observe(&self, dir: &Path, tool: &str, data: &super::Utf16JsonProjection) {
        let (path, body) = match tool {
            "Read" => ("/file/filePath", "/file/content"),
            "Write" => ("/filePath", "/content"),
            "Edit" => ("/filePath", "/newString"),
            _ => return,
        };
        let (Some(path), Some(text)) = (data.string_at(path), data.string_at(body)) else {
            return;
        };
        let Ok(relative) = Path::new(path).strip_prefix(dir) else {
            return;
        };
        if relative == Path::new(INDEX) && tool == "Read" && self.before.get().is_none() {
            self.original_order.get_or_init(|| {
                self.new_reads.store(true, Ordering::Relaxed);
                ordered_links(text)
            });
            return;
        }
        let Some(name) = relative.to_str().filter(|name| topic_name(name)) else {
            return;
        };
        let words = body_words(text);
        let mut topics = self.topics.lock().unwrap_or_else(super::poisoned);
        if topics.len() < crate::MAX_ENTRYPOINT_LINES || topics.contains_key(name) {
            if tool == "Read" && topics.get(name) != Some(&words) {
                self.new_reads.store(true, Ordering::Relaxed);
            }
            topics.insert(name.to_owned(), words);
        }
    }

    // This is a suggestion for the model, never authority to unlink anything.
    // Require several shared words and most of the shorter note. Common
    // frontmatter alone must not trigger a review.
    fn possible_overlaps(&self) -> Vec<(String, String)> {
        let topics = self.topics.lock().unwrap_or_else(super::poisoned);
        let mut pairs = Vec::new();
        for (i, (left, a)) in topics.iter().enumerate() {
            for (right, b) in topics.iter().skip(i + 1) {
                if overlaps(a, b) {
                    pairs.push((left.clone(), right.clone()));
                }
            }
        }
        pairs
    }

    /// Resolve the preferred destination before the model chooses paths.
    /// Read completion order, spelling and the date of the newest fact do
    /// not decide which link other sessions may already be following.
    fn preferred_pairs(&self) -> Vec<(String, String)> {
        let Some(order) = self.original_order.get() else {
            return Vec::new();
        };
        let rank = |name: &str| order.iter().position(|n| n == name).unwrap_or(usize::MAX);
        let mut pairs = self.possible_overlaps();
        for (a, b) in &mut pairs {
            if rank(b) < rank(a) {
                std::mem::swap(a, b);
            }
        }
        pairs.retain(|(a, _)| rank(a) != usize::MAX);
        pairs.sort_by_key(|(a, _)| rank(a));
        let mut copies = BTreeSet::new();
        pairs.retain(|(a, b)| !copies.contains(a) && copies.insert(b.clone()));
        pairs.truncate(MAX_REVIEW_ITEMS);
        pairs
    }

    fn take_merge_paths(&self) -> Option<Vec<(String, String)>> {
        if self.before.get().is_some() || !self.new_reads.swap(false, Ordering::Relaxed) {
            return None;
        }
        let pairs = self.preferred_pairs();
        let mut known = self.merge_paths.lock().unwrap_or_else(super::poisoned);
        if *known == pairs {
            return None;
        }
        known.clone_from(&pairs);
        (!pairs.is_empty()).then_some(pairs)
    }

    /// Don't let a batch create a third copy and then remove both sources.
    /// A new destination must match *both* observed notes before we ask for
    /// an in-place update. No tool is silently redirected to another path.
    pub(super) fn check_merge_target(
        &self,
        dir: &Path,
        path: Option<&Path>,
        content: Option<&str>,
        removals: &[PathBuf],
    ) -> Option<String> {
        let groups = self.merge_paths.lock().unwrap_or_else(super::poisoned);
        if groups.is_empty() {
            return None;
        }
        let before = self.before.get()?;
        let name = path
            .and_then(|p| p.strip_prefix(dir).ok())
            .and_then(Path::to_str);
        if name == Some(INDEX) || !removals.is_empty() {
            return self.pending_issue();
        }
        let name = name.filter(|n| topic_name(n) && !before.linked.contains(*n))?;
        let text = content?;
        let topics = self.topics.lock().unwrap_or_else(super::poisoned);
        if topics.contains_key(name) {
            return None;
        }
        let words = body_words(text);
        let (keep, _) = groups.iter().find(|(keep, copy)| {
            before.linked.contains(keep)
                && topics.get(keep).is_some_and(|a| overlaps(a, &words))
                && topics.get(copy).is_some_and(|a| overlaps(a, &words))
        })?;
        self.pending
            .lock()
            .unwrap_or_else(super::poisoned)
            .insert(keep.clone(), name.to_owned());
        self.pending_issue()
    }

    pub(super) fn note_write(&self, dir: &Path, path: &Path) {
        if let Some(name) = path.strip_prefix(dir).ok().and_then(Path::to_str) {
            self.pending
                .lock()
                .unwrap_or_else(super::poisoned)
                .remove(name);
        }
    }

    fn pending_issue(&self) -> Option<String> {
        let pending = self.pending.lock().unwrap_or_else(super::poisoned);
        let (keep, alias) = pending.first_key_value()?;
        Some(format!("The proposed replacement {alias} overlaps both existing notes and was not written. Update {keep} in place with the merged contents before pruning or updating MEMORY.md. Keep the exact filename {keep}."))
    }

    // Only check transitions made by this worker. A new related note by
    // itself is valid. Never move a file or redirect a tool behind its back.
    fn replacements(
        &self,
        dir: &Path,
        touched: &[PathBuf],
        writes: &[PathBuf],
    ) -> Vec<(String, String)> {
        let groups = self.merge_paths.lock().unwrap_or_else(super::poisoned);
        let mut candidates = BTreeSet::new();
        let mut overlaps = None;
        for (keep, other) in groups.iter() {
            if !touched.contains(&dir.join(keep)) {
                continue;
            }
            for path in writes {
                let Some(name) = path
                    .strip_prefix(dir)
                    .ok()
                    .and_then(Path::to_str)
                    .filter(|name| topic_name(name) && *name != keep)
                else {
                    continue;
                };
                if name == other
                    || overlaps
                        .get_or_insert_with(|| self.possible_overlaps())
                        .iter()
                        .any(|(a, b)| {
                            (a == name && (b == keep || b == other))
                                || (b == name && (a == keep || a == other))
                        })
                {
                    candidates.insert((keep.clone(), name.to_owned()));
                }
            }
        }
        candidates.into_iter().collect()
    }
}

#[derive(Clone, Default)]
struct Inventory {
    // Never infer a cleanup candidate by listing every .md file on disk.
    linked: BTreeSet<String>,
}

impl Inventory {
    fn capture(root: &MemoryMutationRoot, dir: &Path) -> Option<Self> {
        let mut linked = links(&read_index(root)?);
        linked.retain(|name| exists(&dir.join(name)) == Some(true));
        root.verify().ok()?;
        Some(Self { linked })
    }

    fn check(
        &self,
        root: &MemoryMutationRoot,
        dir: &Path,
        touched: &[PathBuf],
        replacements: &[(String, String)],
    ) -> Option<String> {
        let edited = touched.contains(&dir.join(INDEX));
        let Some(text) = read_index(root) else {
            return edited.then(|| "The updated MEMORY.md could not be verified.".into());
        };
        let current = links(&text);
        let mut issues = Vec::new();
        for (keep, replacement) in replacements {
            if edited
                && self.linked.contains(keep)
                && !current.contains(keep)
                && current.contains(replacement)
                && exists(&dir.join(keep)) == Some(false)
                && exists(&dir.join(replacement)) == Some(true)
            {
                issues.push(format!("A merge changed the original filename from {keep} to {replacement}. Restore the merged content at {keep} and link it in MEMORY.md before pruning the redundant copy."));
            }
            if issues.len() == MAX_REVIEW_ITEMS {
                break;
            }
        }
        for name in self.linked.difference(&current) {
            if issues.len() == MAX_REVIEW_ITEMS {
                break;
            }
            if edited
                && !text.contains(&format!("]({name})"))
                && !text.contains(&format!("](./{name})"))
                && exists(&dir.join(name)) == Some(true)
            {
                issues.push(format!("{UNLISTED}{name}"));
            }
        }
        for name in current {
            if issues.len() == MAX_REVIEW_ITEMS {
                break;
            }
            let path = dir.join(&name);
            if (edited || touched.contains(&path)) && exists(&path) == Some(false) {
                issues.push(format!("Index links to a missing file: {name}"));
            }
        }
        if root.verify().is_err() {
            return Some("The memory directory changed during verification.".into());
        }
        (!issues.is_empty()).then(|| issues.join("\n"))
    }
}

impl MemoryAgentToolInvoker {
    /// A private tail message only when observed overlaps change. Do not rewrite
    /// model arguments, switch tools or authorize a different destination.
    pub fn dream_merge_hint(&self) -> Option<ConversationMessage> {
        let pairs = self.dream.as_ref()?.take_merge_paths()?;
        let paths = pairs
            .iter()
            .map(|(keep, other)| format!("- Keep {keep} if merging it with {other}"))
            .collect::<Vec<_>>()
            .join("\n");
        Some(ConversationMessage::user_meta(MessageId::new(), format!(
            "<system-reminder>\nPreserve existing memory filenames. These notes you read may overlap.\n{paths}\nIf they describe the same topic, update the first indexed file in place with the latest supported facts. Keep its exact filename and link target. Do not create a renamed replacement or remove the file you keep. Remove only confirmed redundant copies after preserving useful details. Keep distinct topics separate.\n</system-reminder>"
        )))
    }

    /// Opt in only for Auto Dream. Ordinary extraction keeps its existing behavior.
    #[must_use]
    pub fn with_dream_review(mut self, enabled: bool) -> Self {
        self.dream = enabled.then(Review::default);
        self
    }

    pub(super) async fn capture_dream_inventory(&self) {
        let (Some(cell), Some(root)) = (&self.dream, &self.mutation_root) else {
            return;
        };
        cell.before
            .get_or_init(|| async {
                let root = root.clone();
                let dir = self.memory_dir.clone();
                run_memory_blocking(move || Inventory::capture(&root, &dir))
                    .await
                    .ok()
                    .flatten()
                    .unwrap_or_default()
            })
            .await;
    }

    /// Check again after tool calls settle. A summary, requested path or
    /// successful command alone is not proof that the directory is consistent.
    pub async fn dream_index_issues(&self) -> Option<String> {
        let review = self.dream.as_ref()?;
        if let Some(issue) = review.pending_issue() {
            return Some(issue);
        }
        let before = review.before.get()?.clone();
        let root = self.mutation_root.clone()?;
        let dir = self.memory_dir.clone();
        let touched = self.completed_touched_paths();
        if touched.is_empty() {
            return None;
        }
        let replacements = review.replacements(&dir, &touched, &self.completed_write_paths());
        run_memory_blocking(move || before.check(&root, &dir, &touched, &replacements))
            .await
            .unwrap_or_else(|_| Some("Unable to verify the memory index.".into()))
    }

    /// Report actionable discrepancies at a stall or before completion.
    pub async fn dream_file_review(&self) -> Option<ConversationMessage> {
        let review = self.dream.as_ref()?;
        if let Some(issues) = self.dream_index_issues().await {
            return Some(self.dream_review_message(&issues));
        }
        let mut pairs = review.possible_overlaps();
        let preferred = review
            .merge_paths
            .lock()
            .unwrap_or_else(super::poisoned)
            .clone();
        for (a, b) in &mut pairs {
            if preferred
                .iter()
                .any(|(keep, other)| keep == b && other == a)
            {
                std::mem::swap(a, b);
            }
        }
        if pairs.is_empty() {
            return None;
        }
        let root = self.mutation_root.clone()?;
        let dir = self.memory_dir.clone();
        let candidates = run_memory_blocking(move || {
            let current = links(&read_index(&root)?);
            let pairs = pairs
                .into_iter()
                .filter(|(a, b)| {
                    (current.contains(a) || current.contains(b))
                        && exists(&dir.join(a)) == Some(true)
                        && exists(&dir.join(b)) == Some(true)
                })
                .take(MAX_REVIEW_ITEMS)
                .map(|(a, b)| format!("- {a} and {b}"))
                .collect::<Vec<_>>();
            root.verify().ok()?;
            (!pairs.is_empty()).then(|| pairs.join("\n"))
        })
        .await
        .ok()??;
        Some(ConversationMessage::user_meta(MessageId::new(), format!(
            "<system-reminder>\nDream file check: these notes you already read still coexist and may cover the same fact.\n{candidates}\nUse the text already in context without rereading. For each confirmed duplicate or correction, preserve all useful details and the latest supported facts in the first existing file in the original MEMORY.md order. Use Write or Edit in place. Keep its exact filename. Do not create a renamed replacement. Then use the permitted shell to remove only the redundant file. Update MEMORY.md to reference each retained note once and drop dead links. Keep separate facts and unrelated files intact. If no changes are warranted, finish now.\n</system-reminder>"
        )))
    }

    /// Append to the worker history only. Do not rebuild the system or tools.
    pub(super) fn dream_review_message(&self, issues: &str) -> ConversationMessage {
        let action = if issues.lines().any(|line| line.starts_with(UNLISTED)) {
            let remove = if self.shell.is_posix() {
                "rm -f"
            } else {
                "Remove-Item -LiteralPath"
            };
            format!("The index was updated, but removing a link does not delete its file. Use the contents already returned. Do not read or search these same files again. For confirmed redundant copies whose useful facts are already preserved, call {} now with `{remove}` and the exact absolute paths of those copies only. For any other unlisted note, keep the file and restore its link with Edit or Write. Do not remove the retained files or unrelated notes. Only report a deletion after a successful tool result.",self.shell.name())
        } else {
            "Resolve the listed issue before finishing. Preserve the original filenames and keep unrelated files intact.".into()
        };
        ConversationMessage::user_meta(MessageId::new(),format!(
            "<system-reminder>\nDream file check after your changes:\n{issues}\n{action}\n</system-reminder>"
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn dream_merge_preserves_original_order_and_checks_a_replacement_on_disk() {
        use super::super::Utf16JsonProjection;
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path();
        let root = MemoryMutationRoot::capture(dir).unwrap();
        let original = "- [primary](./z_topic.md)\n- [copy](a.md)\n- [again](z_topic.md)";
        let body = "Weekly planning review on Thursday at noon in Cedar";
        for name in ["z_topic.md", "a.md"] {
            fs::write(dir.join(name), body).unwrap();
        }
        let index = dir.join(INDEX);
        fs::write(&index, original).unwrap();
        let before = Inventory::capture(&root, dir).unwrap();
        for names in [["a.md", "z_topic.md"], ["z_topic.md", "a.md"]] {
            let review = Review::default();
            for name in names {
                review.observe(
                    dir,
                    "Read",
                    &Utf16JsonProjection::plain(serde_json::json!({
                        "file":{"filePath":dir.join(name),"content":body}
                    })),
                );
            }
            assert!(review.take_merge_paths().is_none());
            review.observe(
                dir,
                "Read",
                &Utf16JsonProjection::plain(serde_json::json!({
                    "file":{"filePath":index,"content":original}
                })),
            );
            assert_eq!(
                review.take_merge_paths().unwrap(),
                [("z_topic.md".into(), "a.md".into())]
            );
            assert!(review.take_merge_paths().is_none());
            let alias = dir.join("renamed.md");
            assert!(review.before.set(before.clone()).is_ok());
            let keep = dir.join("z_topic.md");
            assert!(review
                .check_merge_target(dir, Some(&alias), Some("A new separate subject"), &[])
                .is_none());
            assert!(review
                .check_merge_target(dir, Some(&alias), Some(body), &[])
                .unwrap()
                .contains("Update z_topic.md in place"));
            assert!(review
                .check_merge_target(dir, None, None, std::slice::from_ref(&keep))
                .is_some());
            assert!(review
                .check_merge_target(dir, Some(&index), Some("rewrite"), &[])
                .is_some());
            assert!(review
                .check_merge_target(dir, Some(&keep), Some(body), &[])
                .is_none());
            review.note_write(dir, &dir.join("a.md"));
            assert!(review.pending_issue().is_some());
            review.note_write(dir, &keep);
            assert!(review.pending_issue().is_none());
            // Also catch a replacement only recognized after later edits.
            review.observe(
                dir,
                "Write",
                &Utf16JsonProjection::plain(serde_json::json!({
                    "filePath":alias,"content":body
                })),
            );
            let writes = [alias.clone(), index.clone()];
            let touched = [dir.join("z_topic.md"), alias.clone(), index.clone()];
            assert!(review.replacements(dir, &writes, &writes).is_empty());
            let candidates = review.replacements(dir, &touched, &writes);
            assert_eq!(candidates, [("z_topic.md".into(), "renamed.md".into())]);
            fs::write(&alias, body).unwrap();
            fs::remove_file(dir.join("z_topic.md")).unwrap();
            fs::write(&index, "- [copy](a.md)\n- [topic](renamed.md)").unwrap();
            assert!(before
                .check(&root, dir, &touched, &candidates)
                .unwrap()
                .contains("from z_topic.md to renamed.md"));
            fs::rename(&alias, dir.join("z_topic.md")).unwrap();
            fs::write(&index, original).unwrap();
            assert!(before.check(&root, dir, &touched, &candidates).is_none());
        }
    }

    #[test]
    fn dream_review_uses_visible_topic_bodies_and_the_latest_contents() {
        use super::super::Utf16JsonProjection;
        let dir = Path::new("notes");
        let review = Review::default();
        let observe = |name: &str, body: &str| {
            let header =
                "---\nname: shared subject and very common description\ntype: project\n---\n";
            review.observe(
                dir,
                "Read",
                &Utf16JsonProjection::plain(serde_json::json!({
                    "file": {"filePath": dir.join(name), "content": format!("{header}{body}")}
                })),
            );
        };
        let text = "Weekly planning review on Thursday at noon in Cedar";
        observe("a.md", text);
        observe("b.md", "Old subject");
        observe("MEMORY.md", text);
        observe("../other.md", text);
        observe("nested/extra.md", text);
        assert!(review.possible_overlaps().is_empty());
        review.observe(dir, "Write", &Utf16JsonProjection::plain(serde_json::json!({
            "filePath": dir.join("b.md"), "content": "Weekly planning review now Thursday noon in Cedar room."
        })));
        assert_eq!(review.possible_overlaps(), [("a.md".into(), "b.md".into())]);
        observe("b.md", "Keep the other independent information");
        assert!(review.possible_overlaps().is_empty());
    }

    #[test]
    fn dream_review_only_tracks_existing_links_dropped_by_this_worker() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path();
        let root = MemoryMutationRoot::capture(dir).unwrap();
        let index = dir.join(INDEX);
        for name in ["kept.md", "duplicate.md", "never-indexed.md"] {
            fs::write(dir.join(name), "original").unwrap();
        }
        let original = "- [keep](kept.md)\n- [old](./duplicate.md)\n- [dead](missing.md)";
        fs::write(&index, original).unwrap();
        let before = Inventory::capture(&root, dir).unwrap();
        fs::write(&index, "- [keep](kept.md)").unwrap();
        let touched = std::slice::from_ref(&index);
        assert!(before.check(&root, dir, &[], &[]).is_none());
        let issues = before.check(&root, dir, touched, &[]).unwrap();
        assert_eq!(
            issues,
            "Still on disk after its link was removed: duplicate.md"
        );
        assert_eq!(
            fs::read_to_string(dir.join("duplicate.md")).unwrap(),
            "original"
        );
        fs::write(&index, "- [keep](kept.md)\n- [restored](duplicate.md)").unwrap();
        assert!(before.check(&root, dir, touched, &[]).is_none());
        fs::remove_file(dir.join("duplicate.md")).unwrap();
        assert_eq!(
            before
                .check(&root, dir, &[dir.join("duplicate.md")], &[])
                .unwrap(),
            "Index links to a missing file: duplicate.md"
        );
        fs::write(&index, "- [keep](kept.md)").unwrap();
        assert!(before.check(&root, dir, touched, &[]).is_none());
        assert!(dir.join("never-indexed.md").is_file());
    }

    #[test]
    fn dream_review_ignores_unsafe_names_and_scope_changes() {
        assert_eq!(links("- [outside](../x.md)\n- [root](/x.md)\n- [link](https://example.org/x.md)\n- [meta](MEMORY.md)\n- [hidden](.hidden.md)\n- [bad](a;rm.md)\n- [note](Old note.md)"),
            BTreeSet::from(["Old note.md".into()]));
        let parent = tempfile::tempdir().unwrap();
        let dir = parent.path().join("notes");
        fs::create_dir(&dir).unwrap();
        let root = MemoryMutationRoot::capture(&dir).unwrap();
        let index = dir.join(INDEX);
        fs::write(&index, "- [old](old.md)").unwrap();
        fs::write(dir.join("old.md"), "original").unwrap();
        let before = Inventory::capture(&root, &dir).unwrap();
        fs::rename(&dir, parent.path().join("moved")).unwrap();
        fs::create_dir(&dir).unwrap();
        fs::write(&index, "- [foreign](foreign.md)").unwrap();
        let error = before.check(&root, &dir, &[index], &[]).unwrap();
        assert!(!error.contains("foreign.md"));
        assert!(!error.contains("old.md"));
    }

    #[cfg(unix)]
    #[test]
    fn dream_review_skips_links_to_other_files() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path();
        let root = MemoryMutationRoot::capture(dir).unwrap();
        fs::write(dir.join(INDEX), "- [symbolic](s.md)\n- [hard](h.md)").unwrap();
        fs::write(dir.join("unrelated.md"), "keep").unwrap();
        std::os::unix::fs::symlink("unrelated.md", dir.join("s.md")).unwrap();
        fs::hard_link(dir.join("unrelated.md"), dir.join("h.md")).unwrap();
        assert!(Inventory::capture(&root, dir).unwrap().linked.is_empty());
    }
}
