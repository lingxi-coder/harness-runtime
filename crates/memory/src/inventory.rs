//! Read-only topic inventory shared by automatic extraction and memory recall.
//! A selected topic is reopened under the same root and file identities. No
//! file descriptor needs to remain open while the selector answers.

use crate::auto_memory_extract::{
    parse_file_inventory_head, render_existing_memory_file, FileInventoryMetadata,
    FILE_INVENTORY_HEAD_BYTES, FILE_INVENTORY_HEAD_LINES,
};
use lingxi_core::host::rooted_fs::{self, RootIdentity};
use lingxi_core::types::iso8601::iso8601_utc;
use std::cmp::Reverse;
use std::collections::BTreeMap;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::SystemTime;

const MEMORY_INVENTORY_LIMIT: usize = 200;

#[derive(Debug)]
struct InventoryRoot {
    path: PathBuf,
    identity: RootIdentity,
}

impl InventoryRoot {
    fn capture(root: &Path) -> Option<Arc<Self>> {
        let path = root.canonicalize().ok()?;
        let identity = rooted_fs::root_identity(&path).ok()?;
        Some(Arc::new(Self { path, identity }))
    }

    fn open(&self, relative: &Path) -> Option<std::fs::File> {
        let file =
            rooted_fs::open_read_file_pinned(&self.path, relative, Some(&self.identity)).ok()?;
        rooted_fs::validate_open_file_single_link(&file).ok()?;
        Some(file)
    }
}

#[derive(Clone, Debug)]
pub(crate) struct Topic {
    pub(crate) relative: PathBuf,
    pub(crate) modified: SystemTime,
    pub(crate) metadata: FileInventoryMetadata,
    root: Arc<InventoryRoot>,
    leaf: RootIdentity,
    size: u64,
}

impl Topic {
    /// Read only a selected topic, preserving its frontmatter for surfacing.
    /// Drop a stale or oversized result instead of exposing a replacement file.
    pub(crate) fn read_redacted(&self) -> Option<String> {
        if self.size > crate::MAX_MEMORY_FILE_SIZE as u64 {
            return None;
        }
        let file = self.root.open(&self.relative)?;
        if rooted_fs::opened_file_identity(&file).ok()? != self.leaf
            || file.metadata().ok()?.modified().ok()? != self.modified
        {
            return None;
        }
        let mut content = String::new();
        (&file)
            .take(self.size + 1)
            .read_to_string(&mut content)
            .ok()?;
        rooted_fs::validate_open_file_single_link(&file).ok()?;
        if content.len() as u64 != self.size
            || file.metadata().ok()?.modified().ok()? != self.modified
            || rooted_fs::root_identity(&self.root.path).ok()? != self.root.identity
        {
            return None;
        }
        Some(crate::secret_scan::redact(&content))
    }
}

/// Render the native extraction directive's inventory in newest-first order.
pub async fn existing_memory_files(root: &Path) -> String {
    let Some(root) = InventoryRoot::capture(root) else {
        return String::new();
    };
    // Blocking filesystem work retains its own lease: aborting the async
    // wrapper neither interrupts this job nor establishes its completion.
    lingxi_core::host::memory_tool_scope::run_memory_blocking(move || {
        render_inventory(&scan_pinned(&root, true))
    })
    .await
    .unwrap_or_default()
}

fn render_inventory(topics: &[Topic]) -> String {
    topics
        .iter()
        .map(|topic| {
            render_existing_memory_file(
                &topic.relative.to_string_lossy().replace('\\', "/"),
                &iso8601_utc(topic.modified),
                topic.metadata.memory_type.as_deref(),
                topic.metadata.description.as_deref(),
            )
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// Scan headers on a blocking worker. Only selected topics need a full read.
pub(crate) fn scan_topics(root: &Path, recursive: bool) -> Vec<Topic> {
    InventoryRoot::capture(root).map_or_else(Vec::new, |root| scan_pinned(&root, recursive))
}

fn read_inventory_file(
    root: &Arc<InventoryRoot>,
    relative: &Path,
    oldest_retained: Option<SystemTime>,
) -> Option<Topic> {
    let file = root.open(relative)?;
    let stat = file.metadata().ok()?;
    let modified = stat.modified().ok()?;
    let bytes = read_inventory_head_if_newer(&file, modified, oldest_retained)?;
    if rooted_fs::root_identity(&root.path).ok()? != root.identity {
        return None;
    }
    let content = String::from_utf8_lossy(&bytes);
    let head = content
        .lines()
        .take(FILE_INVENTORY_HEAD_LINES)
        .collect::<Vec<_>>()
        .join("\n");
    Some(Topic {
        relative: relative.to_owned(),
        modified,
        metadata: parse_file_inventory_head(&head),
        root: Arc::clone(root),
        leaf: rooted_fs::opened_file_identity(&file).ok()?,
        size: stat.len(),
    })
}

fn read_inventory_head_if_newer(
    reader: impl Read,
    modified: SystemTime,
    oldest_retained: Option<SystemTime>,
) -> Option<Vec<u8>> {
    if oldest_retained.is_some_and(|oldest| modified <= oldest) {
        return None;
    }
    let mut bytes = Vec::new();
    reader
        .take(FILE_INVENTORY_HEAD_BYTES)
        .read_to_end(&mut bytes)
        .ok()?;
    Some(bytes)
}

fn scan_pinned(root: &Arc<InventoryRoot>, recursive: bool) -> Vec<Topic> {
    let Ok(entries) = std::fs::read_dir(&root.path) else {
        return Vec::new();
    };
    let mut directories = vec![entries.flatten()];
    let mut files = BTreeMap::new();
    let mut next_ordinal = 0usize;
    // Preserve directory enumeration order across tied mtimes. Native
    // descends at the directory entry, before visiting the next sibling.
    while let Some(entries) = directories.last_mut() {
        let Some(entry) = entries.next() else {
            directories.pop();
            continue;
        };
        let name = entry.file_name();
        let Some(name) = name.to_str().filter(|name| !name.starts_with('.')) else {
            continue;
        };
        let Ok(kind) = entry.file_type() else {
            continue;
        };
        let path = entry.path();
        if kind.is_dir() {
            // The .347 inventory enumerates readable topic metadata,
            // including agents/ and skills/. Mutation admission is separate.
            // sessions/ is reserved only at the top of the store.
            if recursive && (name != "sessions" || directories.len() != 1) {
                if let Ok(children) = std::fs::read_dir(&path) {
                    directories.push(children.flatten());
                }
            }
            continue;
        }
        if !kind.is_file() || name == "MEMORY.md" || !name.ends_with(".md") {
            continue;
        }
        let Ok(relative) = path.strip_prefix(&root.path) else {
            continue;
        };
        // A later tie cannot displace an earlier entry. Only successful
        // reads establish the cutoff, so a newer unreadable file costs no slot.
        let oldest_retained = if files.len() == MEMORY_INVENTORY_LIMIT {
            files.keys().next_back().map(|(Reverse(mtime), _)| *mtime)
        } else {
            None
        };
        let Some(topic) = read_inventory_file(root, relative, oldest_retained) else {
            continue;
        };
        if oldest_retained.is_some() {
            files.pop_last();
        }
        files.insert((Reverse(topic.modified), next_ordinal), topic);
        next_ordinal += 1;
    }
    files.into_values().collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent_tools::resolve_memory_markdown_path;
    use std::time::Duration;

    #[cfg(unix)]
    #[test]
    fn memory_inventory_rejects_leaf_parent_and_root_replacement_after_validation() {
        for change in ["leaf", "parent", "root"] {
            let directory = tempfile::tempdir().unwrap();
            let root = directory.path().join("memory");
            let parent = root.join("topics");
            let outside = directory.path().join("other-project");
            std::fs::create_dir_all(&parent).unwrap();
            std::fs::create_dir_all(outside.join("topics")).unwrap();
            let target = parent.join("candidate.md");
            std::fs::write(&target, "---\ndescription: admitted description\n---\n").unwrap();
            let external = outside.join("topics/candidate.md");
            std::fs::write(
                &external,
                "---\ndescription: EXTERNAL_DESCRIPTION\ntype: project\n---\n",
            )
            .unwrap();
            let root = root.canonicalize().unwrap();
            let pinned = InventoryRoot::capture(&root).unwrap();
            let candidate = scan_pinned(&pinned, true).pop().unwrap();
            let target = root.join("topics/candidate.md");
            assert!(resolve_memory_markdown_path(&root, target.to_str().unwrap(), None).is_some());
            assert!(candidate.read_redacted().is_some());
            match change {
                "leaf" => {
                    std::fs::remove_file(&target).unwrap();
                    std::os::unix::fs::symlink(&external, &target).unwrap();
                }
                "parent" => {
                    std::fs::rename(root.join("topics"), root.join("old-topics")).unwrap();
                    std::os::unix::fs::symlink(outside.join("topics"), root.join("topics"))
                        .unwrap();
                }
                "root" => {
                    std::fs::rename(&root, directory.path().join("old-memory")).unwrap();
                    std::os::unix::fs::symlink(&outside, &root).unwrap();
                }
                _ => unreachable!(),
            }
            assert!(candidate.read_redacted().is_none(), "{change}");
            assert!(
                read_inventory_file(&pinned, Path::new("topics/candidate.md"), None).is_none(),
                "{change}"
            );
            assert!(
                !render_inventory(&scan_pinned(&pinned, true)).contains("EXTERNAL_DESCRIPTION"),
                "{change}"
            );
        }
    }

    #[tokio::test]
    async fn inventory_lists_metadata_without_granting_writes_to_protected_subtrees() {
        let directory = tempfile::tempdir().unwrap();
        std::fs::write(directory.path().join("MEMORY.md"), "index").unwrap();
        std::fs::write(directory.path().join("feedback.md"), "---\nname: checks\ndescription: Prefer focused checks\nmetadata:\n  type: feedback\n---\nAvoid broad reruns.\n").unwrap();
        std::fs::create_dir(directory.path().join("agents")).unwrap();
        let topic = directory.path().join("agents/topic.md");
        std::fs::write(&topic, "private body").unwrap();
        let inventory = existing_memory_files(directory.path()).await;
        assert!(inventory
            .lines()
            .any(|row| row.starts_with("- [feedback] feedback.md (")
                && row.ends_with(": Prefer focused checks")));
        assert!(!inventory.contains("MEMORY.md"));
        assert!(inventory.contains("agents/topic.md"));
        assert!(!inventory.contains("private body"));
        assert!(
            resolve_memory_markdown_path(directory.path(), topic.to_str().unwrap(), None).is_none()
        );
    }

    #[test]
    fn inventory_keeps_early_ties_when_newer_files_arrive_later() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().join("memory");
        let later = root.join("later");
        let last = later.join("last");
        std::fs::create_dir_all(&last).unwrap();
        let create = |path: &Path, seconds| {
            std::fs::File::create(path)
                .unwrap()
                .set_modified(SystemTime::UNIX_EPOCH + Duration::from_secs(seconds))
                .unwrap();
        };
        // Derive the first equal-time entry from this filesystem's enumeration.
        let expected_first = |dir: &Path, leaf: &str, next: &str| {
            std::fs::read_dir(dir)
                .unwrap()
                .flatten()
                .find_map(|entry| {
                    let name = entry.file_name();
                    (name == leaf || name == next).then_some(name == leaf)
                })
                .unwrap()
        };
        for index in 0..MEMORY_INVENTORY_LIMIT - 2 {
            create(&root.join(format!("retained-{index}.md")), 200);
        }
        create(&root.join("early.md"), 100);
        create(&later.join("middle.md"), 100);
        create(&last.join("late.md"), 100);
        create(&last.join("older.md"), 50);
        create(&last.join("newest.md"), 300);
        let outside = directory.path().join("outside.md");
        create(&outside, 500);
        std::fs::hard_link(&outside, last.join("ineligible.md")).unwrap();

        let root = root.canonicalize().unwrap();
        let inventory = render_inventory(&scan_topics(&root, true));
        let rows: Vec<_> = inventory.lines().collect();
        assert_eq!(rows.len(), MEMORY_INVENTORY_LIMIT);
        assert!(rows[0].starts_with("- later/last/newest.md ("));
        assert!(rows[1..rows.len() - 1]
            .iter()
            .all(|row| row.starts_with("- retained-")));
        let first = if expected_first(&root, "early.md", "later") {
            "early.md"
        } else if expected_first(&later, "middle.md", "last") {
            "later/middle.md"
        } else {
            "later/last/late.md"
        };
        assert!(rows.last().unwrap().starts_with(&format!("- {first} (")));
    }

    #[test]
    fn inventory_only_skips_body_reads_that_cannot_change_the_result() {
        use std::io::{self, Cursor};

        let cutoff = SystemTime::UNIX_EPOCH + Duration::from_secs(1);
        let newest = cutoff + Duration::from_secs(1);
        let cap = usize::try_from(FILE_INVENTORY_HEAD_BYTES).unwrap();
        let mut reader = Cursor::new(vec![b'x'; cap + 1]);
        for older_or_tied in [SystemTime::UNIX_EPOCH, cutoff] {
            assert!(
                read_inventory_head_if_newer(&mut reader, older_or_tied, Some(cutoff)).is_none()
            );
            assert_eq!(reader.position(), 0);
        }
        let bytes = read_inventory_head_if_newer(&mut reader, newest, Some(cutoff)).unwrap();
        assert_eq!(bytes.len(), cap);
        assert_eq!(reader.position(), FILE_INVENTORY_HEAD_BYTES);

        struct TailError;
        impl Read for TailError {
            fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
                Err(io::Error::other("unreadable tail"))
            }
        }
        let complete_lines = "heading\r\n".repeat(FILE_INVENTORY_HEAD_LINES);
        let failing = complete_lines.as_bytes().chain(TailError);
        assert!(read_inventory_head_if_newer(failing, newest, Some(cutoff)).is_none());
    }

    #[test]
    fn selected_topic_rechecks_identity_size_time_and_link_count() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("guide.md");
        let raw = "---\ndescription: shell helper\n---\ncreds: AKIAIOSFODNN7EXAMPLE\n";
        let write = |path: &Path, seconds| {
            std::fs::write(path, raw).unwrap();
            std::fs::File::options()
                .write(true)
                .open(path)
                .unwrap()
                .set_modified(SystemTime::UNIX_EPOCH + Duration::from_secs(seconds))
                .unwrap();
        };
        write(&path, 100);
        let topic = scan_topics(directory.path(), true).pop().unwrap();
        let body = topic.read_redacted().unwrap();
        assert!(body.starts_with("---\ndescription: shell helper\n---\ncreds: [REDACTED:"));
        assert!(!body.contains("AKIAIOSFODNN7EXAMPLE"));
        write(&path, 101);
        assert!(topic.read_redacted().is_none());
        write(&path, 100);
        std::fs::hard_link(&path, directory.path().join("alias")).unwrap();
        assert!(topic.read_redacted().is_none());
        std::fs::remove_file(directory.path().join("alias")).unwrap();
        std::fs::rename(&path, directory.path().join("old")).unwrap();
        write(&path, 100);
        assert!(topic.read_redacted().is_none());
        let file = std::fs::File::create(&path).unwrap();
        file.set_len(crate::MAX_MEMORY_FILE_SIZE as u64 + 1)
            .unwrap();
        let oversized = scan_topics(directory.path(), true).pop().unwrap();
        assert!(oversized.read_redacted().is_none());
    }
}
