//! A durable tail and a fixed-size ring. Both callers hold the library lock.
//! Only a full tail needs a ring write. Until the cursor advances, replaying
//! that tail at its original offset is idempotent, including across a crash.
use super::{atomic_bytes, AppError};
use std::{
    fs::{File, OpenOptions},
    io::{Read, Seek, SeekFrom, Write},
    path::Path,
};

const CAP: usize = 4 * 1024 * 1024;
const TAIL_BYTES: usize = 64 * 1024;
const DATA: &str = "output.ring";
const CURSOR: &str = "output.tail";

fn storage(error: rooted_fs::FsError) -> AppError {
    std::io::Error::other(error).into()
}

// A cursor below CAP is a committed length. Otherwise the ring is full
// and cursor % CAP points at its oldest byte. The suffix is already committed.
fn cursor(dir: &Path, length: u64) -> Result<(usize, Vec<u8>), AppError> {
    if length > CAP as u64 {
        return Err(AppError::Invalid("oversized run log".into()));
    }
    let mut file = match rooted_fs::open_read_file_pinned(dir, Path::new(CURSOR), None) {
        Ok(file) => file,
        Err(rooted_fs::FsError::NotFound(_)) if length == 0 => return Ok((0, vec![])),
        Err(error) => return Err(storage(error)),
    };
    rooted_fs::validate_open_file_single_link(&file).map_err(storage)?;
    let mut header = [0; 8];
    file.read_exact(&mut header)?;
    let end = u64::from_le_bytes(header);
    if end >= (2 * CAP) as u64 || end.min(CAP as u64) > length {
        return Err(AppError::Invalid("invalid run log cursor".into()));
    }
    let mut pending = Vec::new();
    file.take(CAP as u64 + 1).read_to_end(&mut pending)?;
    if pending.len() > CAP {
        return Err(AppError::Invalid(
            "oversized run log recovery record".into(),
        ));
    }
    Ok((end as usize, pending))
}

fn apply(dir: &Path, file: &mut File, end: usize, data: &[u8]) -> Result<(), AppError> {
    let offset = end % CAP;
    let split = data.len().min(CAP - offset);
    file.seek(SeekFrom::Start(offset as u64))?;
    file.write_all(&data[..split])?;
    if split < data.len() {
        file.rewind()?;
        file.write_all(&data[split..])?;
    }
    file.sync_all()?;
    let mut next = end + data.len();
    if next >= 2 * CAP {
        next -= CAP;
    }
    atomic_bytes(&dir.join(CURSOR), &(next as u64).to_le_bytes())
}

pub(super) fn append(dir: &Path, input: &[u8]) -> Result<(), AppError> {
    let data = &input[input.len().saturating_sub(CAP)..];
    let pin = rooted_fs::root_identity(dir).map_err(storage)?;
    let identity = rooted_fs::file_identity_pinned(dir, Path::new(DATA), &pin).map_err(storage)?;
    let path = dir.join(DATA);
    let length = match identity {
        rooted_fs::FileIdentity::Existing(_) => std::fs::symlink_metadata(&path)?.len(),
        rooted_fs::FileIdentity::Missing => 0,
    };
    let (end, pending) = cursor(dir, length)?;
    if data.is_empty() {
        return Ok(());
    }
    let mut tail = (end as u64).to_le_bytes().to_vec();
    tail.extend_from_slice(&pending[(pending.len() + data.len()).saturating_sub(CAP)..]);
    tail.extend_from_slice(data);
    atomic_bytes(&dir.join(CURSOR), &tail)?;
    if tail.len() - 8 < TAIL_BYTES {
        return Ok(());
    }
    let mut file = match identity {
        rooted_fs::FileIdentity::Missing => {
            let file = rooted_fs::open_create_new_file_pinned(dir, Path::new(DATA), Some(&pin))
                .map_err(storage)?;
            rooted_fs::sync_parent_pinned(dir, Path::new(DATA), Some(&pin)).map_err(storage)?;
            file
        }
        rooted_fs::FileIdentity::Existing(expected) => {
            // The rooted append handle forces O_APPEND on Unix. Verify this
            // positional handle against the no-follow identity before writing.
            let file = OpenOptions::new().write(true).open(&path)?;
            rooted_fs::validate_open_file_single_link(&file).map_err(storage)?;
            if rooted_fs::opened_file_identity(&file).map_err(storage)? != expected {
                return Err(AppError::Invalid("run log changed while opening".into()));
            }
            file
        }
    };
    apply(dir, &mut file, end, &tail[8..])
}

pub(super) fn read(dir: &Path) -> Result<Vec<u8>, AppError> {
    let file = match rooted_fs::open_read_file_pinned(dir, Path::new(DATA), None) {
        Ok(file) => {
            rooted_fs::validate_open_file_single_link(&file).map_err(storage)?;
            Some(file)
        }
        Err(rooted_fs::FsError::NotFound(_)) => None,
        Err(error) => return Err(storage(error)),
    };
    let length = file
        .as_ref()
        .map(File::metadata)
        .transpose()?
        .map_or(0, |meta| meta.len());
    let (end, pending) = cursor(dir, length)?;
    let mut bytes = vec![0; end.min(CAP)];
    if let Some(file) = file {
        file.take(CAP as u64).read_exact(&mut bytes)?;
    }
    if end >= CAP {
        bytes.rotate_left(end % CAP);
    }
    // Any already-overwritten bytes are confined to the prefix discarded here.
    bytes.drain(..(bytes.len() + pending.len()).saturating_sub(CAP));
    bytes.extend_from_slice(&pending);
    Ok(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn interrupted_wrap_recovers_the_same_snapshot_before_and_after_replay() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().canonicalize().unwrap();
        let mut raw = vec![b'a'; CAP];
        raw[CAP - 2..].copy_from_slice(b"bc");
        let mut marker = ((2 * CAP - 2) as u64).to_le_bytes().to_vec();
        marker.extend_from_slice(b"12345");
        fs::write(dir.join(CURSOR), marker).unwrap();
        for prefix in 0..=5 {
            if prefix > 0 {
                raw[(CAP - 3 + prefix) % CAP] = b"12345"[prefix - 1];
            }
            fs::write(dir.join(DATA), &raw).unwrap();
            let bytes = read(&dir).unwrap();
            assert_eq!(bytes.len(), CAP);
            assert!(bytes[..CAP - 5].iter().all(|byte| *byte == b'a'));
            assert!(bytes.ends_with(b"12345"));
        }
        append(&dir, &vec![b'6'; TAIL_BYTES]).unwrap();
        let result = read(&dir).unwrap();
        assert!(result[..CAP - TAIL_BYTES].ends_with(b"a12345"));
        assert!(result[CAP - TAIL_BYTES..].iter().all(|byte| *byte == b'6'));
        assert_eq!(fs::metadata(dir.join(CURSOR)).unwrap().len(), 8);
    }

    #[test]
    fn failed_linear_append_is_invisible_and_invalid_cursors_are_rejected() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().canonicalize().unwrap();
        fs::write(dir.join(DATA), b"oldpartial").unwrap();
        fs::write(dir.join(CURSOR), 3_u64.to_le_bytes()).unwrap();
        assert_eq!(read(&dir).unwrap(), b"old");
        append(&dir, b"new").unwrap();
        assert_eq!(read(&dir).unwrap(), b"oldnew");
        fs::write(dir.join(CURSOR), u64::MAX.to_le_bytes()).unwrap();
        assert!(read(&dir).is_err());
        assert!(append(&dir, b"bad").is_err());
    }

    #[cfg(unix)]
    #[test]
    fn rejects_linked_output_before_mutation() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().canonicalize().unwrap();
        let target = dir.join("target");
        fs::write(&target, b"preserve").unwrap();
        fs::hard_link(&target, dir.join(DATA)).unwrap();
        assert!(append(&dir, b"bad").is_err());
        fs::remove_file(dir.join(DATA)).unwrap();
        std::os::unix::fs::symlink(&target, dir.join(DATA)).unwrap();
        assert!(append(&dir, b"bad").is_err());
        assert!(read(&dir).is_err());
        assert_eq!(fs::read(&target).unwrap(), b"preserve");
    }
}
