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

#[derive(Default)]
pub struct TurnSnapshots(Mutex<Journal>);

#[derive(Default)]
struct Journal {
    pending: Option<Turn>,
    history: VecDeque<Turn>,
}

struct Turn {
    token: Uuid,
    workspace: PathBuf,
    ids: BTreeSet<String>,
    files: BTreeMap<PathBuf, Edit>,
    bytes: usize,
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

impl TurnSnapshots {
    /// Called only by a desktop owner. No retention in other hosts.
    pub fn begin(&self, workspace: &Path) {
        self.0.lock().unwrap().pending = Some(Turn {
            token: Uuid::new_v4(),
            workspace: workspace.to_path_buf(),
            ids: BTreeSet::new(),
            files: BTreeMap::new(),
            bytes: 0,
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
            || journal.history.iter().map(|t| t.bytes).sum::<usize>() > MAX_BYTES
        {
            journal.history.pop_front();
        }
    }

    pub fn request(&self, token: Uuid, ids: &[String], action: Action) -> Outcome {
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
        self.bytes += after.len();
        if let Some(edit) = self.files.get_mut(path) {
            if edit.source.root_identity != parent || before.as_ref() != Some(&edit.after) {
                return None;
            }
            self.bytes -= edit.after.len();
            edit.after = after;
        } else {
            self.bytes += before.as_ref().map_or(0, Vec::len);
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
        (self.bytes <= MAX_BYTES).then_some(())
    }
}

impl Edit {
    fn matches(&self, path: &Path, expected: Option<&[u8]>) -> Result<Option<u32>, ()> {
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
        let mut content = Vec::with_capacity(bytes.len());
        file.take(bytes.len() as u64 + 1)
            .read_to_end(&mut content)
            .map_err(|_| ())?;
        if content != bytes {
            return Err(());
        }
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

    fn remove(&self, path: &Path) -> Result<(), ()> {
        let s = &self.source;
        fs::remove_file_pinned(&s.root, s.relative(path).map_err(|_| ())?, &s.root_identity)
            .map_err(|_| ())
    }

    fn stage(&self, bytes: &[u8]) -> Result<PathBuf, ()> {
        let s = &self.source;
        let leaf = PathBuf::from(format!("{}-stage-{}", branding::DOT_DIR, Uuid::new_v4()));
        let path = s.root.join(&leaf);
        let mut f = fs::open_create_new_file_pinned(&s.root, &leaf, Some(&s.root_identity))
            .map_err(|_| ())?;
        let result = (|| {
            f.write_all(bytes)?;
            #[cfg(unix)]
            if let Some(mode) = self.mode {
                use std::os::unix::fs::PermissionsExt;
                f.set_permissions(std::fs::Permissions::from_mode(mode))?;
            }
            f.sync_all()
        })();
        drop(f);
        if result.is_err() {
            let _ = self.remove(&path);
            return Err(());
        }
        Ok(path)
    }

    // Claim the actual leaf before checking its bytes. All publication and
    // put-back operations are exclusive, including rollback of a new file.
    fn replace(&self, undo: bool) -> Result<(), Vec<PathBuf>> {
        let staged = self
            .image(!undo)
            .map(|data| self.stage(data))
            .transpose()
            .map_err(|_| vec![])?;
        let held =
            self.source
                .root
                .join(format!("{}-recovery-{}", branding::DOT_DIR, Uuid::new_v4()));
        let from = self.image(undo);
        let result = (|| {
            if from.is_some() {
                self.move_leaf(&self.path, &held).map_err(|_| vec![])?;
            }
            let published = (from.is_none() || self.matches(&held, from).is_ok())
                && staged
                    .as_ref()
                    .is_none_or(|temp| self.move_leaf(temp, &self.path).is_ok());
            if !published {
                if from.is_some() && self.move_leaf(&held, &self.path).is_err() {
                    return Err(vec![self.path.clone(), held]);
                }
                return Err(vec![]);
            }
            if from.is_some() && (self.matches(&held, from).is_err() || self.remove(&held).is_err())
            {
                return Err(vec![self.path.clone(), held]);
            }
            Ok(())
        })();
        if let Some(temp) = staged.filter(|_| result.is_err()) {
            let _ = self.remove(&temp);
        }
        result
    }
}

fn restore(
    mut edits: Vec<&mut Edit>,
    undo: bool,
    mut before_publish: impl FnMut(usize),
) -> Result<(), Vec<PathBuf>> {
    for edit in &mut edits {
        if let Some(mode) = edit
            .matches(&edit.path, edit.image(undo))
            .map_err(|_| vec![])?
        {
            edit.mode = Some(mode);
        }
    }
    for i in 0..edits.len() {
        before_publish(i);
        if let Err(mut paths) = edits[i].replace(undo) {
            for edit in edits[..i].iter().rev() {
                if let Err(extra) = edit.replace(!undo) {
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
