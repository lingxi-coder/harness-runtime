//! Live per-turn snapshots. Unlike /rewind, these include only the writes
//! actually committed during one turn, never unrelated tracked files.
use super::{rooted_fs as fs, FileHistorySource};
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use uuid::Uuid;

const MAX_BYTES: usize = 32 * 1024 * 1024;
const MAX_TURNS: usize = 50;
const COMPARE_CHUNK: usize = 64 * 1024;
const MAX_FILES: usize = 1024;
const MAX_METADATA: usize = 1024 * 1024;
// Also enforced at the Desktop IPC and bridge boundaries.
pub const MAX_TOOL_IDS: usize = 4096;
pub const MAX_ID_BYTES: usize = 512;
pub const MAX_IDS_BYTES: usize = 256 * 1024;

pub fn valid_tool_ids(ids: &[String]) -> bool {
    !ids.is_empty()
        && ids.len() <= MAX_TOOL_IDS
        && ids
            .iter()
            .all(|id| !id.is_empty() && id.len() <= MAX_ID_BYTES)
        && ids.iter().map(String::len).sum::<usize>() <= MAX_IDS_BYTES
}

fn compare_bytes(mut reader: impl Read, expected: &[u8], scratch: &mut [u8]) -> Result<(), ()> {
    for chunk in expected.chunks(scratch.len()) {
        let buf = &mut scratch[..chunk.len()];
        reader.read_exact(buf).map_err(|_| ())?;
        if buf != chunk {
            return Err(());
        }
    }
    // The file may have grown since metadata() on this same descriptor.
    if matches!(reader.read(&mut scratch[..1]), Ok(0)) {
        Ok(())
    } else {
        Err(())
    }
}

#[derive(Default)]
pub struct TurnSnapshots(Mutex<Journal>);

#[derive(Default)]
struct Journal {
    pending: Option<Turn>,
    history: VecDeque<Turn>,
}

struct Turn {
    token: Uuid,
    owner: Option<Uuid>,
    workspace: PathBuf,
    ids: BTreeSet<String>,
    files: BTreeMap<PathBuf, Edit>,
    bytes: usize,
    metadata: usize,
    id_bytes: usize,
    undone: bool,
    partial: Vec<PathBuf>,
}

struct Edit {
    source: FileHistorySource,
    path: PathBuf,
    before: Option<Vec<u8>>,
    after: Vec<u8>,
    mode: Option<u32>,
}

#[derive(Clone, Copy, Debug, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Action {
    State,
    Undo,
    Redo,
}

#[derive(Debug, PartialEq, serde::Serialize)]
#[serde(tag = "turnAction", rename_all = "lowercase")]
pub enum Outcome {
    Undo,
    Redo,
    Unavailable,
    Conflict,
    Partial { paths: Vec<PathBuf> },
}

pub struct CompletedTurn {
    pub token: Uuid,
    pub files: Vec<PathBuf>,
    pub action: Option<Action>,
}

// The mobile journal is RAM-only. A session switch must never create or
// publish a CLI /rewind checkpoint in the previous session's backup directory.
#[async_trait::async_trait]
impl lingxi_core::host::FileHistorySink for TurnSnapshots {
    async fn track_edit(&self, _: &str) {}

    fn committed_edit(
        &self,
        id: &str,
        path: &Path,
        before: Option<Vec<u8>>,
        after: Vec<u8>,
        receipt: &fs::RootedWriteResult,
    ) {
        self.record(id, path, before, after, receipt);
    }

    fn track_completed_write(&self, _: &str, _: fs::RootedWriteParent) {}
}

impl TurnSnapshots {
    /// Desktop binds a journal to one immutable session.
    pub fn begin(&self, workspace: &Path) {
        self.begin_owned(workspace, None);
    }

    /// Mobile handles can switch sessions without replacing the journal.
    pub fn begin_owned(&self, workspace: &Path, owner: Option<Uuid>) {
        self.0.lock().unwrap().pending = Some(Turn {
            token: Uuid::new_v4(),
            owner,
            workspace: workspace.to_path_buf(),
            ids: BTreeSet::new(),
            files: BTreeMap::new(),
            bytes: 0,
            metadata: workspace.as_os_str().len(),
            id_bytes: 0,
            undone: false,
            partial: Vec::new(),
        });
    }

    pub(super) fn record(
        &self,
        id: &str,
        path: &Path,
        before: Option<Vec<u8>>,
        after: Vec<u8>,
        receipt: &fs::RootedWriteResult,
    ) {
        let mut journal = self.0.lock().unwrap();
        let Some(turn) = journal.pending.as_mut() else {
            return;
        };
        if turn.insert(id, path, before, after, receipt).is_none() {
            journal.pending = None;
        }
    }

    pub fn token_for(&self, id: &str) -> Option<Uuid> {
        let journal = self.0.lock().unwrap();
        let turn = journal.pending.as_ref()?;
        turn.ids.contains(id).then_some(turn.token)
    }

    pub fn discard_pending(&self) {
        self.0.lock().unwrap().pending = None;
    }

    pub fn finish(&self) {
        let mut journal = self.0.lock().unwrap();
        let Some(turn) = journal.pending.take() else {
            return;
        };
        if turn.files.is_empty() {
            return;
        }
        journal.history.push_back(turn);
        while journal.history.len() > MAX_TURNS
            || journal
                .history
                .iter()
                .map(|t| t.bytes + t.metadata)
                .sum::<usize>()
                > MAX_BYTES
        {
            journal.history.pop_front();
        }
    }

    /// Only completed changes from this exact workspace and session. Return
    /// relative display names; callers never supply filesystem paths.
    pub fn completed(&self, owner: Uuid, workspace: &Path) -> Vec<CompletedTurn> {
        self.0
            .lock()
            .unwrap()
            .history
            .iter()
            .rev()
            .filter(|turn| turn.owner == Some(owner) && turn.workspace == workspace)
            .map(|turn| CompletedTurn {
                token: turn.token,
                files: turn
                    .files
                    .keys()
                    .filter_map(|path| path.strip_prefix(workspace).ok().map(Path::to_owned))
                    .collect(),
                action: if !turn.partial.is_empty() {
                    None
                } else if turn.undone {
                    Some(Action::Redo)
                } else {
                    Some(Action::Undo)
                },
            })
            .collect()
    }

    /// A native client selects a complete turn by opaque token. Its original
    /// tool ID set is looked up here, never reconstructed from rendered diffs.
    pub fn request_owned(
        &self,
        owner: Uuid,
        workspace: &Path,
        token: Uuid,
        action: Action,
    ) -> Outcome {
        let ids = {
            let journal = self.0.lock().unwrap();
            let Some(turn) = journal.history.iter().find(|turn| {
                turn.token == token && turn.owner == Some(owner) && turn.workspace == workspace
            }) else {
                return Outcome::Unavailable;
            };
            turn.ids.iter().cloned().collect::<Vec<_>>()
        };
        self.request(token, &ids, action)
    }

    pub fn request(&self, token: Uuid, ids: &[String], action: Action) -> Outcome {
        if !valid_tool_ids(ids) {
            return Outcome::Unavailable;
        }
        let mut journal = self.0.lock().unwrap();
        if journal.pending.is_some() && !matches!(action, Action::State) {
            return Outcome::Conflict;
        }
        let Some(turn) = journal.history.iter_mut().find(|t| t.token == token) else {
            return Outcome::Unavailable;
        };
        if ids.len() != turn.ids.len()
            || ids
                .iter()
                .collect::<BTreeSet<_>>()
                .into_iter()
                .ne(turn.ids.iter())
        {
            return Outcome::Unavailable;
        }
        if !turn.partial.is_empty() {
            return Outcome::Partial {
                paths: turn.partial.clone(),
            };
        }
        if !matches!(action, Action::State) {
            let undo = matches!(action, Action::Undo);
            if undo == turn.undone {
                return Outcome::Conflict;
            }
            if let Err(paths) = restore(turn.files.values_mut().collect(), undo, |_| {}) {
                if paths.is_empty() {
                    return Outcome::Conflict;
                }
                turn.partial = paths.clone();
                return Outcome::Partial { paths };
            }
            turn.undone = undo;
        }
        if turn.undone {
            Outcome::Redo
        } else {
            Outcome::Undo
        }
    }
}

impl Turn {
    fn insert(
        &mut self,
        id: &str,
        path: &Path,
        before: Option<Vec<u8>>,
        after: Vec<u8>,
        receipt: &fs::RootedWriteResult,
    ) -> Option<()> {
        if id.is_empty()
            || id.len() > MAX_ID_BYTES
            || self.ids.len() >= MAX_TOOL_IDS
            || self.id_bytes + id.len() > MAX_IDS_BYTES
        {
            return None;
        }
        let relative = path.strip_prefix(&self.workspace).ok()?;
        fs::validate_relative_path(relative).ok()?;
        if relative
            .components()
            .any(|c| c.as_os_str().eq_ignore_ascii_case(".git"))
            || !self.ids.insert(id.to_owned())
        {
            return None;
        }
        let parent = receipt.parent.as_ref()?.identity().ok()?;
        // Charge owned strings and a conservative allowance for collection
        // nodes. Independent count caps bound overhead even for empty leaves.
        self.id_bytes += id.len();
        self.metadata += id.len() + 64;
        self.bytes += after.capacity();
        if let Some(edit) = self.files.get_mut(path) {
            if edit.source.root_identity != parent || before.as_ref() != Some(&edit.after) {
                return None;
            }
            self.bytes -= edit.after.capacity();
            edit.after = after;
        } else {
            if self.files.len() >= MAX_FILES {
                return None;
            }
            // Map key, edit path, parent and room for recovery paths.
            self.metadata += 5 * path.as_os_str().len() + std::mem::size_of::<Edit>() + 128;
            self.bytes += before.as_ref().map_or(0, Vec::capacity);
            let source = FileHistorySource {
                root: path.parent()?.to_owned(),
                root_identity: parent,
            };
            self.files.insert(
                path.to_owned(),
                Edit {
                    source,
                    path: path.to_owned(),
                    before,
                    after,
                    mode: None,
                },
            );
        }
        (self.metadata <= MAX_METADATA && self.bytes + self.metadata <= MAX_BYTES).then_some(())
    }
}

// Retain the descriptor until publication or cleanup so an unrelated
// replacement at the random name cannot be mistaken for this allocation.
struct OwnedLeaf {
    path: PathBuf,
    file: std::fs::File,
}

impl Edit {
    fn matches(
        &self,
        path: &Path,
        expected: Option<&[u8]>,
        scratch: &mut [u8],
    ) -> Result<Option<u32>, ()> {
        let file = self.source.open(path).map_err(|_| ())?;
        let (file, bytes) = match (file, expected) {
            (Some(file), Some(bytes)) => (file, bytes),
            (None, None) => return Ok(None),
            _ => return Err(()),
        };
        let metadata = file.metadata().map_err(|_| ())?;
        if metadata.len() != bytes.len() as u64 {
            return Err(());
        }
        compare_bytes(file, bytes, scratch)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            Ok(Some(metadata.permissions().mode() & 0o777))
        }
        #[cfg(not(unix))]
        {
            Ok(None)
        }
    }

    fn image(&self, after: bool) -> Option<&[u8]> {
        if after {
            Some(&self.after)
        } else {
            self.before.as_deref()
        }
    }

    fn move_leaf(&self, from: &Path, to: &Path) -> Result<(), ()> {
        let s = &self.source;
        fs::move_snapshot_leaf(
            &s.root,
            s.relative(from).map_err(|_| ())?,
            s.relative(to).map_err(|_| ())?,
            &s.root_identity,
        )
        .map_err(|_| ())
    }

    fn owns(&self, leaf: &OwnedLeaf) -> Result<bool, fs::FsError> {
        let s = &self.source;
        let named = fs::file_identity_pinned(&s.root, s.relative(&leaf.path)?, &s.root_identity)?;
        Ok(named == fs::FileIdentity::Existing(fs::opened_file_identity(&leaf.file)?))
    }

    fn move_owned(&self, leaf: &OwnedLeaf) -> Result<(), ()> {
        if !matches!(self.owns(leaf), Ok(true)) {
            return Err(());
        }
        self.move_leaf(&leaf.path, &self.path)
    }

    fn hold_original(&self) -> Result<OwnedLeaf, ()> {
        let file = self.source.open(&self.path).map_err(|_| ())?.ok_or(())?;
        let path =
            self.source
                .root
                .join(format!("{}-recovery-{}", branding::DOT_DIR, Uuid::new_v4()));
        self.move_leaf(&self.path, &path)?;
        Ok(OwnedLeaf { path, file })
    }

    fn cleanup(&self, leaf: &OwnedLeaf, phase: &'static str, paths: &mut Vec<PathBuf>) {
        let s = &self.source;
        let result = (|| {
            if !self.owns(leaf)? {
                return Err(fs::FsError::OutsideWorkspace(
                    "temporary file identity changed".into(),
                ));
            }
            fs::remove_file_pinned(&s.root, s.relative(&leaf.path)?, &s.root_identity)
        })();
        if let Err(error) = result {
            let category = match error {
                fs::FsError::PermissionDenied(_) => "permission",
                fs::FsError::NotFound(_) => "missing",
                fs::FsError::OutsideWorkspace(_) => "identity",
                _ => "io",
            };
            tracing::warn!(phase, category, "turn snapshot cleanup failed");
            paths.push(leaf.path.clone());
        }
    }

    fn stage(&self, bytes: &[u8]) -> Result<OwnedLeaf, Vec<PathBuf>> {
        let s = &self.source;
        let leaf = PathBuf::from(format!("{}-stage-{}", branding::DOT_DIR, Uuid::new_v4()));
        let file = fs::open_create_new_file_pinned(&s.root, &leaf, Some(&s.root_identity))
            .map_err(|_| vec![])?;
        let mut staged = OwnedLeaf {
            path: s.root.join(&leaf),
            file,
        };
        let result = (|| {
            staged.file.write_all(bytes)?;
            #[cfg(unix)]
            if let Some(mode) = self.mode {
                use std::os::unix::fs::PermissionsExt;
                staged
                    .file
                    .set_permissions(std::fs::Permissions::from_mode(mode))?;
            }
            staged.file.sync_all()
        })();
        if result.is_err() {
            let mut paths = Vec::new();
            self.cleanup(&staged, "stage", &mut paths);
            return Err(paths);
        }
        Ok(staged)
    }

    // Claim the actual leaf before checking its bytes. All publication and
    // put-back operations are exclusive, including rollback of a new file.
    fn replace(&self, undo: bool, scratch: &mut [u8]) -> Result<(), Vec<PathBuf>> {
        let mut staged = self.image(!undo).map(|data| self.stage(data)).transpose()?;
        let from = self.image(undo);
        let mut result = (|| {
            let held = from
                .map(|_| self.hold_original())
                .transpose()
                .map_err(|_| vec![])?;
            let intact = |leaf: &OwnedLeaf, scratch: &mut [u8]| {
                self.matches(&leaf.path, from, scratch).is_ok()
                    && matches!(self.owns(leaf), Ok(true))
            };
            let published = held.as_ref().is_none_or(|leaf| intact(leaf, scratch))
                && staged
                    .as_ref()
                    .is_none_or(|leaf| self.move_owned(leaf).is_ok());
            if !published {
                if let Some(original) = held {
                    self.move_owned(&original)
                        .map_err(|_| vec![self.path.clone(), original.path])?;
                }
                return Err(vec![]);
            }
            // The stage name is no longer ours, even if recovery cleanup fails.
            drop(staged.take());
            if let Some(original) = held {
                if !intact(&original, scratch) {
                    return Err(vec![self.path.clone(), original.path]);
                }
                let mut paths = Vec::new();
                self.cleanup(&original, "recovery", &mut paths);
                if !paths.is_empty() {
                    paths.push(self.path.clone());
                    return Err(paths);
                }
            }
            Ok(())
        })();
        if let (Some(temp), Err(paths)) = (&staged, &mut result) {
            self.cleanup(temp, "stage", paths);
        }
        result
    }
}

fn restore(
    mut edits: Vec<&mut Edit>,
    undo: bool,
    mut before_publish: impl FnMut(usize),
) -> Result<(), Vec<PathBuf>> {
    let mut scratch = vec![0; COMPARE_CHUNK];
    for edit in &mut edits {
        if let Some(mode) = edit
            .matches(&edit.path, edit.image(undo), &mut scratch)
            .map_err(|_| vec![])?
        {
            edit.mode = Some(mode);
        }
    }
    for i in 0..edits.len() {
        before_publish(i);
        if let Err(mut paths) = edits[i].replace(undo, &mut scratch) {
            for edit in edits[..i].iter().rev() {
                if let Err(extra) = edit.replace(!undo, &mut scratch) {
                    paths.push(edit.path.clone());
                    paths.extend(extra);
                }
            }
            paths.sort();
            paths.dedup();
            return Err(paths);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs as disk;

    fn commit(store: &TurnSnapshots, root: &Path, name: &str, id: &str, after: &[u8]) -> Uuid {
        let path = root.join(name);
        let before = disk::read(&path).ok();
        let expected = before.as_deref().map_or(
            fs::RootedWriteExpectation::Missing,
            fs::RootedWriteExpectation::from_bytes,
        );
        let result = fs::write_file_after_permission_checked(
            root,
            Path::new(name),
            &path,
            &path,
            after,
            &expected,
        )
        .unwrap();
        store.record(id, &path, before, after.to_vec(), &result);
        store.token_for(id).unwrap()
    }

    #[test]
    fn mobile_turns_bind_the_entire_change_to_the_session_and_workspace() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let store = TurnSnapshots::default();
        let owner = Uuid::new_v4();
        let other = Uuid::new_v4();
        disk::write(root.join("a"), b"initial").unwrap();
        store.begin_owned(&root, Some(owner));
        let token = commit(&store, &root, "a", "first", b"one");
        assert_eq!(token, commit(&store, &root, "a", "second", b"two"));
        assert_eq!(token, commit(&store, &root, "b", "third", b"new"));
        assert!(store.completed(owner, &root).is_empty());
        store.finish();
        assert!(store.completed(other, &root).is_empty());
        assert_eq!(
            store.request_owned(other, &root, token, Action::Undo),
            Outcome::Unavailable
        );
        assert_eq!(
            store.request_owned(owner, &root.join("else"), token, Action::Undo),
            Outcome::Unavailable
        );
        let latest = store.completed(owner, &root).pop().unwrap();
        assert_eq!(latest.token, token);
        assert_eq!(latest.files, vec![PathBuf::from("a"), PathBuf::from("b")]);
        assert!(matches!(latest.action, Some(Action::Undo)));
        assert_eq!(
            store.request_owned(owner, &root, token, Action::Undo),
            Outcome::Redo
        );
        assert_eq!(disk::read(root.join("a")).unwrap(), b"initial");
        assert!(!root.join("b").exists());
        assert!(matches!(
            store.completed(owner, &root)[0].action,
            Some(Action::Redo)
        ));
        assert_eq!(
            store.request_owned(owner, &root, token, Action::Redo),
            Outcome::Undo
        );
        disk::write(root.join("b"), b"later").unwrap();
        assert_eq!(
            store.request_owned(owner, &root, token, Action::Undo),
            Outcome::Conflict
        );
        assert_eq!(disk::read(root.join("a")).unwrap(), b"two");
        assert_eq!(disk::read(root.join("b")).unwrap(), b"later");
    }

    #[test]
    fn compare_chunks_stops_on_mismatch_and_requires_exact_eof() {
        let bytes = vec![b'x'; 3 * COMPARE_CHUNK + 1];
        let mut scratch = vec![0; COMPARE_CHUNK];
        assert!(compare_bytes(bytes.as_slice(), &bytes, &mut scratch).is_ok());
        assert!(compare_bytes(&bytes[1..], &bytes, &mut scratch).is_err());
        assert!(compare_bytes(bytes.as_slice(), &bytes[1..], &mut scratch).is_err());
        let mut reader = bytes.as_slice();
        let mut other = bytes.clone();
        other[0] = b'y';
        assert!(compare_bytes(&mut reader, &other, &mut scratch).is_err());
        assert_eq!(reader.len(), bytes.len() - COMPARE_CHUNK);
    }

    #[test]
    fn metadata_and_id_limits_invalidate_the_entire_turn() {
        assert!(!valid_tool_ids(&[]));
        assert!(!valid_tool_ids(&vec!["a".into(); MAX_TOOL_IDS + 1]));
        assert!(!valid_tool_ids(&["a".repeat(MAX_ID_BYTES + 1)]));
        let upper = vec!["x".repeat(MAX_ID_BYTES); MAX_IDS_BYTES / MAX_ID_BYTES];
        assert!(valid_tool_ids(&upper));
        assert!(!valid_tool_ids(&[upper, vec!["x".into()]].concat()));
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let store = TurnSnapshots::default();
        let path = root.join("next");
        let receipt = fs::write_file_after_permission_checked(
            &root,
            Path::new("next"),
            &path,
            &path,
            b"",
            &fs::RootedWriteExpectation::Missing,
        )
        .unwrap();
        for bad_id in [false, true] {
            store.begin(&root);
            let key = commit(&store, &root, "one", "valid", b"");
            if !bad_id {
                store.0.lock().unwrap().pending.as_mut().unwrap().metadata = MAX_METADATA;
            }
            let id = if bad_id {
                "x".repeat(MAX_ID_BYTES + 1)
            } else {
                "next".into()
            };
            store.record(&id, &path, None, Vec::new(), &receipt);
            assert!(store.token_for("valid").is_none());
            store.finish();
            assert_eq!(
                store.request(key, &["valid".into()], Action::Undo),
                Outcome::Unavailable
            );
        }
    }

    #[test]
    fn cleanup_reports_a_replaced_stage_without_deleting_the_new_leaf() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let store = TurnSnapshots::default();
        store.begin(&root);
        commit(&store, &root, "file", "id", b"");
        store.finish();
        let journal = store.0.lock().unwrap();
        let edit = journal.history[0].files.values().next().unwrap();
        let stage = edit.stage(b"ours").unwrap();
        let mut paths = Vec::new();
        disk::rename(&stage.path, root.join("moved")).unwrap();
        disk::write(&stage.path, b"other").unwrap();
        edit.cleanup(&stage, "stage", &mut paths);
        assert_eq!(paths.as_slice(), std::slice::from_ref(&stage.path));
        assert_eq!(disk::read(&stage.path).unwrap(), b"other");
        let good = edit.stage(b"ours").unwrap();
        edit.cleanup(&good, "stage", &mut paths);
        drop(good.file);
        assert!(!good.path.exists());
        assert_eq!(paths.len(), 1);
    }

    #[test]
    fn identical_replacement_of_recovery_file_is_never_restored_or_removed() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let store = TurnSnapshots::default();
        store.begin(&root);
        commit(&store, &root, "file", "id", b"same");
        store.finish();
        let journal = store.0.lock().unwrap();
        let edit = journal.history[0].files.values().next().unwrap();
        let held = edit.hold_original().unwrap();
        disk::rename(&held.path, root.join("moved")).unwrap();
        disk::write(&held.path, b"same").unwrap();
        assert!(edit.move_owned(&held).is_err());
        let mut paths = Vec::new();
        edit.cleanup(&held, "recovery", &mut paths);
        assert_eq!(paths.as_slice(), std::slice::from_ref(&held.path));
        assert_eq!(disk::read(&held.path).unwrap(), b"same");
        assert_eq!(disk::read(root.join("moved")).unwrap(), b"same");
        assert!(!edit.path.exists());
    }

    #[test]
    fn eviction_invalidates_an_old_token_and_keeps_the_newest() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let store = TurnSnapshots::default();
        let keys: Vec<_> = (0..=MAX_TURNS)
            .map(|_| {
                store.begin(&root);
                let token = commit(&store, &root, "file", "same", b"");
                store.finish();
                token
            })
            .collect();
        assert_eq!(
            store.request(keys[0], &["same".into()], Action::State),
            Outcome::Unavailable
        );
        assert_eq!(
            store.request(keys[MAX_TURNS], &["same".into()], Action::State),
            Outcome::Undo
        );
    }

    #[test]
    fn restores_actual_bytes_existence_and_multiple_edits() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let store = TurnSnapshots::default();
        let original: &[u8] = b"\xff\xfea\0\r\0\n\0b\0\r\0\n\0";
        disk::write(root.join("utf16"), original).unwrap();
        disk::write(root.join("empty"), b"").unwrap();
        disk::write(root.join("crlf"), b"a\r\nb\r\n").unwrap();
        store.begin(&root);
        let key = commit(&store, &root, "utf16", "a", b"\xff\xfeb\0\r\0\n\0");
        commit(&store, &root, "empty", "b", b"filled");
        commit(&store, &root, "created", "c", b"new");
        commit(&store, &root, "crlf", "d", b"b\n");
        commit(&store, &root, "crlf", "e", b"final\n");
        store.finish();
        let ids = ["e", "c", "a", "b", "d"].map(String::from);
        assert_eq!(
            store.request(key, &ids[1..], Action::Undo),
            Outcome::Unavailable
        );
        disk::write(root.join("crlf"), b"\nfinal\n").unwrap();
        assert_eq!(store.request(key, &ids, Action::Undo), Outcome::Conflict);
        assert!(root.join("created").exists());
        disk::write(root.join("crlf"), b"final\n").unwrap();
        assert_eq!(store.request(key, &ids, Action::Undo), Outcome::Redo);
        assert_eq!(disk::read(root.join("utf16")).unwrap(), original);
        assert_eq!(disk::read(root.join("crlf")).unwrap(), b"a\r\nb\r\n");
        assert_eq!(disk::read(root.join("empty")).unwrap(), b"");
        assert!(!root.join("created").exists());
        disk::write(root.join("created"), b"mine").unwrap();
        assert_eq!(store.request(key, &ids, Action::Redo), Outcome::Conflict);
        assert_eq!(disk::read(root.join("created")).unwrap(), b"mine");
        disk::remove_file(root.join("created")).unwrap();
        assert_eq!(store.request(key, &ids, Action::Redo), Outcome::Undo);
        assert_eq!(disk::read(root.join("created")).unwrap(), b"new");
        assert_eq!(disk::read(root.join("crlf")).unwrap(), b"final\n");
    }

    #[test]
    fn repeated_tool_id_is_scoped_to_turn() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let store = TurnSnapshots::default();
        store.begin(&root);
        let first = commit(&store, &root, "a", "same", b"a");
        store.finish();
        store.begin(&root);
        let second = commit(&store, &root, "b", "same", b"b");
        store.finish();
        assert_ne!(first, second);
        assert_eq!(
            store.request(first, &["same".into()], Action::Undo),
            Outcome::Redo
        );
        assert!(!root.join("a").exists());
        assert_eq!(disk::read(root.join("b")).unwrap(), b"b");
    }

    #[test]
    fn racing_edits_survive_and_partial_rollback_names_exact_files() {
        for partial in [false, true] {
            let temp = tempfile::tempdir().unwrap();
            let root = temp.path().canonicalize().unwrap();
            let store = TurnSnapshots::default();
            store.begin(&root);
            disk::write(root.join("a"), b"before").unwrap();
            commit(&store, &root, "a", "one", b"after");
            commit(&store, &root, "b", "two", b"created");
            store.finish();
            let mut journal = store.0.lock().unwrap();
            let edits = journal.history[0].files.values_mut().collect();
            let failed = restore(edits, true, |i| {
                if i == 1 {
                    if partial {
                        disk::write(root.join("a"), b"user").unwrap();
                    }
                    disk::write(root.join("b"), b"mine").unwrap();
                }
            })
            .unwrap_err();
            assert_eq!(disk::read(root.join("b")).unwrap(), b"mine");
            if partial {
                assert_eq!(failed, vec![root.join("a")]);
                assert_eq!(disk::read(root.join("a")).unwrap(), b"user");
            } else {
                assert!(failed.is_empty());
                assert_eq!(disk::read(root.join("a")).unwrap(), b"after");
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn rejects_links_and_parent_replacement() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let store = TurnSnapshots::default();
        store.begin(&root);
        let token = commit(&store, &root, "dir/a", "one", b"after");
        store.finish();
        let file = root.join("dir/a");
        disk::hard_link(&file, root.join("other")).unwrap();
        assert_eq!(
            store.request(token, &["one".into()], Action::Undo),
            Outcome::Conflict
        );
        disk::remove_file(&file).unwrap();
        std::os::unix::fs::symlink(root.join("other"), &file).unwrap();
        assert_eq!(
            store.request(token, &["one".into()], Action::Undo),
            Outcome::Conflict
        );
        disk::rename(root.join("dir"), root.join("old")).unwrap();
        disk::create_dir(root.join("dir")).unwrap();
        disk::write(&file, b"after").unwrap();
        assert_eq!(
            store.request(token, &["one".into()], Action::Undo),
            Outcome::Conflict
        );
    }
}
