use super::chat_session::storage_error;
use super::TeamProcessError;
use crate::desktop::session_state::team_chat::BotChatCursor;
use lingxi_core::host::rooted_fs::FsError;
use lingxi_core::host::rooted_fs::{self, AtomicWriteOptions, RootIdentity};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::io::{BufReader, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

const PROGRESS: &str = "chat-projection.json";
const ANCHOR_BYTES: u64 = 4096;

pub(super) struct ProjectionProgress<'a> {
    root: &'a Path,
    relative: PathBuf,
    identity: RootIdentity,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Checkpoint {
    cursor: BotChatCursor,
    length: u64,
    digest: [u8; 32],
    #[cfg(unix)]
    device: u64,
    #[cfg(unix)]
    inode: u64,
}

impl<'a> ProjectionProgress<'a> {
    pub(super) fn new(root: &'a Path, transcript: &Path) -> Result<Self, TeamProcessError> {
        Ok(Self {
            root,
            relative: transcript
                .strip_prefix(root)
                .map_err(storage_error)?
                .to_owned(),
            identity: rooted_fs::root_identity(root).map_err(storage_error)?,
        })
    }

    fn anchor(
        &self,
        cursor: &BotChatCursor,
        length: Option<u64>,
    ) -> Result<Checkpoint, TeamProcessError> {
        let mut file =
            rooted_fs::open_read_file_pinned(self.root, &self.relative, Some(&self.identity))
                .map_err(storage_error)?;
        let metadata = file.metadata()?;
        let length = length.unwrap_or(metadata.len());
        if length > metadata.len() || length == 0 {
            return Err(TeamProcessError::Protocol);
        }
        let start = length.saturating_sub(ANCHOR_BYTES);
        file.seek(SeekFrom::Start(start))?;
        let mut bytes = vec![0; (length - start) as usize];
        file.read_exact(&mut bytes)?;
        #[cfg(unix)]
        use std::os::unix::fs::MetadataExt;
        Ok(Checkpoint {
            cursor: cursor.clone(),
            length,
            digest: Sha256::digest(bytes).into(),
            #[cfg(unix)]
            device: metadata.dev(),
            #[cfg(unix)]
            inode: metadata.ino(),
        })
    }

    pub(super) fn matches(&self, cursor: &BotChatCursor) -> bool {
        let Ok(file) =
            rooted_fs::open_read_file_pinned(self.root, Path::new(PROGRESS), Some(&self.identity))
        else {
            return false;
        };
        let Ok(saved) = serde_json::from_reader::<_, Checkpoint>(BufReader::new(file.take(4096)))
        else {
            return false;
        };
        if &saved.cursor != cursor {
            return false;
        }
        self.anchor(cursor, Some(saved.length))
            .is_ok_and(|current| {
                #[cfg(unix)]
                if (saved.device, saved.inode) != (current.device, current.inode) {
                    return false;
                }
                saved.digest == current.digest
            })
    }

    pub(super) fn save(&self, cursor: &BotChatCursor) -> Result<(), TeamProcessError> {
        let anchor = self.anchor(cursor, None)?;
        let bytes = serde_json::to_vec(&anchor).map_err(storage_error)?;
        self.write(Path::new(PROGRESS), &bytes)
    }

    fn write(&self, path: &Path, bytes: &[u8]) -> Result<(), TeamProcessError> {
        rooted_fs::atomic_write_pinned(
            self.root,
            path,
            bytes,
            AtomicWriteOptions {
                overwrite: true,
                create_parents: true,
                dir_mode: rooted_fs::PRIVATE_DIR_MODE,
                file_mode: rooted_fs::PRIVATE_FILE_MODE,
            },
            &self.identity,
        )
        .map_err(storage_error)
    }

    fn result_path(task: &str) -> PathBuf {
        Path::new("chat-projected-results").join(format!("{:x}", Sha256::digest(task)))
    }

    pub(super) fn note_result(&self, task: &str) -> Result<(), TeamProcessError> {
        self.write(&Self::result_path(task), task.as_bytes())
    }

    pub(super) fn has_result(&self, task: &str) -> Result<bool, TeamProcessError> {
        match rooted_fs::open_read_file_pinned(
            self.root,
            &Self::result_path(task),
            Some(&self.identity),
        ) {
            Ok(file) => {
                let mut name = String::new();
                file.take(65).read_to_string(&mut name)?;
                Ok(name == task)
            }
            Err(FsError::NotFound(_)) => Ok(false),
            Err(error) => Err(storage_error(error)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn projection_checkpoint_accepts_appends_and_rejects_changed_prefix_or_cursor() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("transcript.jsonl");
        std::fs::write(&path, b"durable projection\n").unwrap();
        let progress = ProjectionProgress::new(root.path(), &path).unwrap();
        let cursor = BotChatCursor {
            session_revision: 1,
            ..Default::default()
        };
        progress.save(&cursor).unwrap();
        std::fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap()
            .write_all(b"new turn\n")
            .unwrap();
        assert!(progress.matches(&cursor));
        assert!(!progress.matches(&BotChatCursor::default()));
        std::fs::write(&path, b"changed projection\nnew turn\n").unwrap();
        assert!(!progress.matches(&cursor));
    }
}
