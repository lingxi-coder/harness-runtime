//! Resume-time session enumeration + load + chain validation + interactive picker.
//!
//! 1:1 port of `claude-code/src/commands/resume/` + `sessionStorage.ts::loadSameRepoMessageLogs`,
//! with the Ink TUI replaced by a stdio line-based picker (OQ-6 fallback).
//!
//! See plan `docs/superpowers/plans/2026-05-25-m5-08-resume.md` Task 0 for byte-locks.
//!
//! TRANSCRIPT TOLERANCE: [`load_session`] no longer enforces a strict
//! file-order linear chain. It routes the file tolerantly
//! ([`crate::jsonl::reader::JsonlReader::read_routed`]) and reconstructs the
//! main thread with a branch-aware DAG walk ([`build_conversation_chain`]),
//! faithful to `claude-code`'s `loadMessagesFromJsonlPath`
//! (`conversationRecovery.ts:416`). This lets the loader ingest a REAL
//! `claude-code` transcript (leading `summary`, interleaved
//! `attachment`/`system`, forked roots, sidechain branches).
//!
//! PARALLEL-TOOL-CALL RECOVERY — `recoverOrphanedParallelToolResults`
//! (`sessionStorage.ts:2096`): the post-walk DAG recovery pass that re-attaches
//! sibling assistant blocks + orphaned `tool_result`s produced by PARALLEL tool
//! calls (N `tool_use`s → N one-block assistant messages sharing `message.id`)
//! now runs as an additive post-pass
//! ([`recover_parallel_results`]) at the tail of
//! [`build_conversation_chain`]. The single-parent walk still keeps one branch;
//! the post-pass merges recovered siblings, tool results, and unambiguous
//! metadata tails in transcript insertion order, preserving the main chain.
//! A stale checkpoint on another result in the same parallel batch follows
//! the durable continuation, including when the process exited before updating
//! `last-prompt` (Claude Code 2.1.286).

use crate::jsonl::aliases::{
    normalized_directory_path, read_session_aliases, read_session_cwd_aliases,
};
use crate::jsonl::path::{
    project_dir_name, real_path, sanitized_cwd, short_form, MAX_SANITIZED_LENGTH,
};
use crate::jsonl::re_append::find_last_typed_field;
use crate::jsonl::reader::{
    extract_json_string_field, lines_naming_types, route_line_seq, route_lines,
    strip_transcript_bom, LoadedTranscript,
};
use crate::jsonl::recovery::{
    append_metadata_descendants, follows_checkpoint, ordered_messages, recover_parallel_results,
};
use crate::jsonl::schema::{JsonlMessage, SESSION_KIND_KEY};
use crate::jsonl::title::{
    extract_title, has_autonomous_tick_prompt, truncate_title, EMPTY_TITLE_FALLBACK,
};
use crate::jsonl::SessionMode;
use lingxi_core::host::{FileContent, FileSystem, FileSystemCacheIdentity};
use lingxi_core::types::utf16_json::{JsonValueView, Utf16JsonProjection};
use serde_json::Value;
use std::cmp::Ordering;
use std::collections::HashMap;
use std::collections::HashSet;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::SystemTime;
use thiserror::Error;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncSeekExt, AsyncWriteExt, BufReader};
use unicode_normalization::UnicodeNormalization;
use uuid::Uuid;

mod catalog_index;
use catalog_index::CatalogIndex;

/// Resume catalog scope, matching the native picker's current/repository/all
/// choices. Direct `/add-dir` links are included in the first two scopes.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum SessionDiscoveryScope {
    /// The current directory's bucket and its direct session aliases.
    #[default]
    Current,
    /// The current directory, its repository worktrees and direct aliases.
    Repository,
    /// Every project bucket, without recursively following session aliases.
    All,
}

/// Native resolveJobTranscript (Iue) inputs. Ordinary CLI resume and picker
/// row loading deliberately use separate entry points.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JobTranscriptResolveOptions {
    pub link_scan_path: Option<PathBuf>,
    pub cross_worktree: bool,
}

impl Default for JobTranscriptResolveOptions {
    fn default() -> Self {
        Self {
            link_scan_path: None,
            cross_worktree: true,
        }
    }
}

/// Native Iue's observable result. A false probe retains its first scoped
/// candidate path; it does not select an arbitrary unrelated global copy.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedJobTranscriptPath {
    pub path: PathBuf,
    pub has_messages: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MessagePresence {
    Has,
    None,
    Unknown,
}

/// Metadata for one resumable session row (uuid + title + activity time + visible-message count).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionMetadata {
    /// The session UUID parsed from the filename stem.
    pub uuid: Uuid,
    /// The session title shown in the resume picker. Resolved with claude-code's
    /// precedence (custom-title > ai-title > summary > first-user-message; see
    /// [`collect_dir`]) and normalized to [`crate::jsonl::title::TITLE_MAX_CHARS`]
    /// chars + ellipsis; the display surfaces re-truncate by terminal width.
    pub title: String,
    /// Resume-catalog last-activity time (UTC `SystemTime`).
    ///
    /// Claude clamps the last user/assistant transcript timestamp to the file's
    /// mtime (`Math.min(lastMessageAtMs, modified.getTime())`), so touching a
    /// transcript forward does not reorder it while an older mtime still wins.
    pub modified: SystemTime,
    /// Transcript file creation/birth time.
    ///
    /// Used as the equal-`modified` tie-break, matching claude-code
    /// `sortLogs`/`loadSameRepoMessageLogs`.
    pub created: SystemTime,
    /// Number of user/assistant messages visible in the restored conversation.
    pub message_count: usize,
    /// Capability profile this session was created or forked under.
    pub mode: SessionMode,
    /// Absolute path to the `.jsonl` file (kept so callers can re-load without re-resolving).
    pub path: PathBuf,
    /// Original workspace directory recovered from the relocation marker or a
    /// first message whose cwd agrees with this transcript's storage bucket.
    /// Hosts can use this launch hint without guessing from a sanitized name.
    pub workspace_path: Option<String>,
    /// Pull-request number linked to this session, when a `pr-link` metadata
    /// entry exists. This powers Claude-compatible `--from-pr` filtering.
    pub pr_number: Option<u64>,
    /// The title `searchSessionsByCustomTitle` (`OEe`) matches against:
    /// `customTitle ?? aiTitle`, stored RAW.
    ///
    /// Deliberately NOT [`Self::title`]. That one folds in `agentName`,
    /// `summary`, and the first user message for display, and it is truncated
    /// to [`crate::jsonl::title::TITLE_MAX_CHARS`] — searching it would resume
    /// a session whose *summary* happened to contain the query, which the
    /// oracle never does, and would miss a match past the truncation point.
    /// `None` when the session has neither title kind, which the oracle skips
    /// outright (`if (!p) return !1`).
    pub custom_or_ai_title: Option<String>,
    /// Last real assistant model recovered from the transcript. This stays
    /// private to launch/catalog consumers and is not part of the public
    /// session listing protocol.
    pub resume_model: Option<String>,
    /// Provider profile persisted beside [`Self::resume_model`].
    pub resume_model_profile: Option<String>,
}

/// A resumable-session catalog plus the number of UUID-named transcript files
/// that could not be read or contained no recoverable messages.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionCatalog {
    /// Readable, resumable sessions sorted and limited like
    /// [`list_recent_sessions`].
    pub sessions: Vec<SessionMetadata>,
    /// Corrupt or unreadable candidate files skipped while preserving the
    /// readable portion of the catalog.
    pub skipped_files: usize,
}

impl Ord for SessionMetadata {
    fn cmp(&self, other: &Self) -> Ordering {
        // Newest-first by transcript activity, then creation time desc.
        other
            .modified
            .cmp(&self.modified)
            .then_with(|| other.created.cmp(&self.created))
    }
}

impl PartialOrd for SessionMetadata {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

/// All errors raised by the resume layer.
#[derive(Debug, Error)]
pub enum LoaderError {
    /// The given session id / arg did not resolve to a `.jsonl` file under the cwd's project dir.
    #[error("Session {arg} was not found.")]
    SessionNotFound {
        /// The arg (UUID string) that was looked up.
        arg: String,
    },
    /// A UUID exists in several unrelated project buckets and has no local or
    /// repository-scoped winner. Global UUID lookup must not choose arbitrarily.
    #[error("Session {arg} exists in multiple project directories.")]
    AmbiguousSession {
        /// The UUID requested by the caller.
        arg: String,
    },
    /// The `parentUuid` chain is broken at the named message.
    #[error("Session {arg} corrupted: parentUuid chain broken at message {at_uuid}.")]
    ChainBroken {
        /// The session arg.
        arg: String,
        /// UUID of the offending message.
        at_uuid: Uuid,
    },
    /// Two or more messages in the file claim different `sessionId` values.
    #[error("Session {arg} corrupted: sessionId mismatch (expected {expected}, got {got}).")]
    SessionIdMismatch {
        /// The session arg.
        arg: String,
        /// The session id expected (filename-derived).
        expected: Uuid,
        /// The session id observed in the offending row.
        got: Uuid,
    },
    /// The interactive picker received 3 invalid inputs in a row.
    #[error("Invalid selection (3 attempts). Aborting.")]
    InvalidSelection,
    /// I/O error during dir listing / file open / file read.
    #[error("Session {arg} I/O error: {source}")]
    Io {
        /// The path / arg the I/O was attempted against.
        arg: String,
        /// Wrapped I/O failure.
        #[source]
        source: std::io::Error,
    },
    /// The cwd's project dir has no `.jsonl` files at all.
    #[error("No conversations found to resume.")]
    EmptyDirectory,
    /// A `.jsonl` file failed to deserialize (delegates to the reader's error).
    #[error("Session {arg} parse error: {source}")]
    Parse {
        /// The arg / path.
        arg: String,
        /// Wrapped parse failure.
        #[source]
        source: serde_json::Error,
    },
}

/// Resolve `<lingxi_home>/projects/<sanitize(cwd)>[-djb2]` for a given cwd.
fn project_dir_for_cwd(lingxi_home: &Path, cwd: &str) -> PathBuf {
    lingxi_home.join("projects").join(project_dir_name(cwd))
}

fn canonicalized_path_string(path: &str) -> String {
    normalized_directory_path(Path::new(path))
        .to_string_lossy()
        .into_owned()
}

fn transcript_cwd_from_path(path: &Path, loaded: &LoadedTranscript) -> Option<String> {
    let session_id = path
        .file_stem()
        .and_then(|stem| stem.to_str())
        .map(|stem| Uuid::parse_str(stem).map_or_else(|_| stem.to_owned(), |id| id.to_string()));
    if let Some(relocated) = session_id
        .as_ref()
        .and_then(|id| loaded.relocated_cwds.get(id))
    {
        if !relocated.is_empty() {
            return Some(relocated.clone());
        }
    }
    if let Some(cwd) = session_id
        .as_ref()
        .and_then(|id| loaded.mobile_empty_session_cwds.get(id))
    {
        return Some(cwd.clone());
    }
    loaded
        .messages_in_order
        .first()
        .map(|message| message.cwd.clone())
        .filter(|cwd| !cwd.is_empty())
}

/// Recover a workspace launch hint from the selected transcript. A relocation
/// marker is authoritative; without one, the first message's cwd is accepted
/// only when its sanitized directory name agrees with the selected file.
#[must_use]
pub fn transcript_workspace_path(path: &Path, loaded: &LoadedTranscript) -> Option<String> {
    let session_id = path
        .file_stem()
        .and_then(|stem| stem.to_str())
        .map(|stem| Uuid::parse_str(stem).map_or_else(|_| stem.to_owned(), |id| id.to_string()));
    if let Some(relocated) = session_id
        .as_ref()
        .and_then(|id| loaded.relocated_cwds.get(id))
    {
        if !relocated.is_empty() && Path::new(&relocated).is_absolute() {
            return Some(relocated.clone());
        }
    }
    let cwd = session_id
        .as_ref()
        .and_then(|id| loaded.mobile_empty_session_cwds.get(id))
        .map(String::as_str)
        .or_else(|| {
            loaded
                .messages_in_order
                .first()
                .map(|message| message.cwd.as_str())
        })?;
    if cwd.is_empty() || !Path::new(cwd).is_absolute() {
        return None;
    }
    let bucket = path.parent()?.file_name()?.to_str()?;
    (project_dir_name(cwd) == bucket || project_dir_name(&canonicalized_path_string(cwd)) == bucket)
        .then(|| cwd.to_string())
}

fn transcript_matches_target_dirs(transcript_cwd: Option<&str>, target_cwds: &[String]) -> bool {
    let Some(transcript_cwd) = transcript_cwd else {
        return true;
    };
    // Native multi-worktree rows carry ownWorktrees. Any recorded directory
    // inside one of those roots is already owned by this repository (g3r).
    if target_cwds.len() > 1 && belongs_to_worktree(transcript_cwd, target_cwds) {
        return true;
    }
    !target_cwds
        .iter()
        .any(|target| foreign_colliding_directory(transcript_cwd, target))
}

fn belongs_to_worktree(path: &str, roots: &[String]) -> bool {
    let path = normalized_identity_path(path).to_lowercase();
    roots.iter().any(|root| {
        let root = normalized_identity_path(root).to_lowercase();
        path == root
            || path.starts_with(&if root.ends_with('/') {
                root
            } else {
                format!("{root}/")
            })
    })
}

fn colliding_directory_spellings(left: &str, right: &str) -> bool {
    let left = left.nfc().collect::<String>();
    let right = right.nfc().collect::<String>();
    sanitized_cwd(&left).eq_ignore_ascii_case(&sanitized_cwd(&right))
        && normalized_identity_path(&left).to_lowercase()
            != normalized_identity_path(&right).to_lowercase()
}

/// Native MG's namespace checks, before touching a possibly remote path.
fn guarded_directory_namespace(path: &str, devices: bool) -> bool {
    let separator = |character| matches!(character, '/' | '\\');
    let bytes = path.as_bytes();
    let unc =
        bytes.len() >= 2 && matches!(bytes[0], b'/' | b'\\') && matches!(bytes[1], b'/' | b'\\');
    let nt = bytes.len() >= 4
        && matches!(bytes[0], b'/' | b'\\')
        && &bytes[1..3] == b"??"
        && matches!(bytes[3], b'/' | b'\\');
    if unc {
        let mut parts = path[2..].split(separator);
        let host = parts.next().unwrap_or("");
        let distribution = parts.next().unwrap_or("");
        let local_wsl = (host.eq_ignore_ascii_case("wsl$")
            || host.eq_ignore_ascii_case("wsl.localhost"))
            && distribution
                .chars()
                .any(|character| !matches!(character, '.' | ' '));
        if !local_wsl {
            return true;
        }
    }
    if devices {
        let mut windows_parts = Vec::new();
        if path.contains("??") {
            for part in path.split(separator) {
                match part {
                    "" | "." => {}
                    ".." => {
                        windows_parts.pop();
                    }
                    part => windows_parts.push(part),
                }
            }
        }
        let normalized_nt = path.starts_with(separator)
            && windows_parts.first().is_some_and(|part| *part == "??")
            && windows_parts.len() > 1;
        let first = path
            .trim_start_matches(separator)
            .split(separator)
            .next()
            .unwrap_or("");
        if nt
            || normalized_nt
            || (path.starts_with(separator)
                && ["global??", "globalroot", "dosdevices", "device"]
                    .iter()
                    .any(|prefix| first.eq_ignore_ascii_case(prefix))
                && path.trim_start_matches(separator).contains(separator))
        {
            return true;
        }
    }
    if !path.starts_with('/') {
        return false;
    }
    let mut parts = Vec::new();
    for part in path.split('/') {
        match part {
            "" | "." => continue,
            ".." => {
                parts.pop();
            }
            _ => parts.push(part),
        }
        if parts.len() == 1
            && ["network", ".vol", ".file", ".nofollow", ".resolve"]
                .iter()
                .any(|root| parts[0].eq_ignore_ascii_case(root))
        {
            return true;
        }
        if parts.len() == 2 && parts[0].eq_ignore_ascii_case("net") {
            return true;
        }
    }
    parts.len() == 1 && parts[0].eq_ignore_ascii_case("net")
}

fn lexical_absolute_path(path: &Path) -> PathBuf {
    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .unwrap_or_else(|_| PathBuf::from("/"))
            .join(path)
    };
    let mut normalized = PathBuf::new();
    for component in absolute.components() {
        match component {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                normalized.pop();
            }
            component => normalized.push(component.as_os_str()),
        }
    }
    normalized
}

/// The local default branch of native mkt/Ce. Safe local links can resolve;
/// namespace landings and exhausted link chains are unverifiable. Ordinary
/// lstat/readlink errors return no route, matching Ce with default options.
fn guarded_directory_route(path: &str) -> bool {
    if path.split(['/', '\\']).any(|part| part == "..") || guarded_directory_namespace(path, false)
    {
        return true;
    }
    let absolute = lexical_absolute_path(Path::new(path));
    let mut current = PathBuf::from("/");
    let mut pending = absolute
        .to_string_lossy()
        .split('/')
        .filter(|part| !part.is_empty())
        .map(str::to_string)
        .collect::<std::collections::VecDeque<_>>();
    let mut hops = 0;
    let mut seen = HashSet::new();
    while !pending.is_empty() && hops < 64 {
        let component = pending.front().expect("non-empty route");
        let next = lexical_absolute_path(&current.join(component));
        if guarded_directory_namespace(&next.to_string_lossy(), false) {
            return true;
        }
        let metadata = match std::fs::symlink_metadata(&next) {
            Ok(metadata) => metadata,
            Err(error) => {
                #[cfg(unix)]
                if !matches!(
                    error.raw_os_error(),
                    Some(libc::ENOENT | libc::ENOTDIR | libc::ENAMETOOLONG)
                ) {
                    use std::os::unix::fs::OpenOptionsExt;
                    if std::fs::OpenOptions::new()
                        .read(true)
                        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
                        .open(&next)
                        .is_ok()
                    {
                        pending.pop_front();
                        current = next;
                        continue;
                    }
                }
                return false;
            }
        };
        if !metadata.file_type().is_symlink() {
            pending.pop_front();
            current = next;
            continue;
        }
        hops += 1;
        if !seen.insert((next.clone(), pending.iter().cloned().collect::<Vec<_>>())) {
            return false;
        }
        let Ok(target) = std::fs::read_link(&next) else {
            return false;
        };
        let target = target.to_string_lossy();
        pending.pop_front();
        if target.starts_with('/') {
            if guarded_directory_namespace(&target, false) {
                return true;
            }
            current = PathBuf::from("/");
        }
        for component in target.split('/').filter(|part| !part.is_empty()).rev() {
            pending.push_front(component.to_string());
        }
    }
    !pending.is_empty()
}

fn foreign_colliding_directory(recorded: &str, target: &str) -> bool {
    let (recorded, target) = (short_form(recorded), short_form(target));
    if !colliding_directory_spellings(recorded, target)
        || guarded_directory_namespace(recorded, true)
        || guarded_directory_namespace(target, true)
        || guarded_directory_route(recorded)
        || guarded_directory_route(target)
    {
        return false;
    }
    let Ok(recorded) = real_path(Path::new(recorded)) else {
        return false;
    };
    colliding_directory_spellings(
        &recorded.to_string_lossy(),
        &canonicalized_path_string(target),
    )
}

fn transcript_logical_modified(
    loaded: &LoadedTranscript,
    file_modified: SystemTime,
) -> Option<SystemTime> {
    let last = loaded
        .messages_in_order
        .iter()
        .rev()
        .find(|message| matches!(message.message_type.as_str(), "user" | "assistant"))?;
    let modified_ms = timestamp_millis(&last.timestamp);
    if modified_ms == i64::MIN {
        return None;
    }
    let transcript_modified = SystemTime::UNIX_EPOCH.checked_add(
        std::time::Duration::from_millis(u64::try_from(modified_ms).ok()?),
    )?;
    Some(std::cmp::min(transcript_modified, file_modified))
}

/// Parse the `worktree ` lines of `git worktree list --porcelain` into absolute
/// path strings — 1:1 with claude-code `getWorktreePaths`'s porcelain parse
/// (`claude-code/src/utils/getWorktreePaths.ts:50-53`: keep lines starting with
/// `"worktree "`, strip that prefix).
///
/// Split only on LF and normalize retained paths to NFC, as the native parser
/// does. A carriage return is not silently removed from a path.
fn parse_worktree_list(stdout: &str) -> Vec<String> {
    stdout
        .split('\n')
        .filter_map(|line| {
            line.strip_prefix("worktree ")
                .map(|path| path.nfc().collect())
        })
        .collect()
}

/// Run `git worktree list --porcelain` in `cwd` and return the absolute worktree
/// paths, or an empty vec on failure (git missing, `cwd` unreadable, not a repo,
/// non-zero exit). A single root still identifies which aliases and retained
/// worktree buckets belong to a session launched in a repository subdirectory.
///
/// Wait for the Git process on a blocking worker.
async fn git_worktree_paths(cwd: &str) -> Vec<String> {
    let cwd = cwd.to_owned();
    tokio::task::spawn_blocking(move || {
        let output = match Command::new("git")
            .args(["worktree", "list", "--porcelain"])
            .current_dir(cwd)
            .output()
        {
            Ok(out) if out.status.success() => out,
            _ => return Vec::new(),
        };
        parse_worktree_list(&String::from_utf8_lossy(&output.stdout))
    })
    .await
    .unwrap_or_default()
}

async fn transcript_windows(path: &Path) -> Option<(String, String, bool)> {
    let mut file = tokio::fs::File::open(path).await.ok()?;
    let metadata = file.metadata().await.ok()?;
    if !metadata.is_file() {
        return None;
    }
    let window = crate::jsonl::LITE_READ_BUF_SIZE;
    let mut buffer = vec![0; window];
    let read = file.read(&mut buffer).await.ok()?;
    if read == 0 {
        return None;
    }
    let head = String::from_utf8_lossy(&buffer[..read]).into_owned();
    let offset = metadata.len().saturating_sub(u64::try_from(window).ok()?);
    let tail = if offset > 0 {
        // Keep the raw overlap so a UTF-8 character split at the head boundary
        // can still be decoded correctly in the tail.
        let overlap = if offset <= read as u64 {
            buffer.copy_within(offset as usize..read, 0);
            read - offset as usize
        } else {
            file.seek(std::io::SeekFrom::Start(offset)).await.ok()?;
            0
        };
        let extra = file.read(&mut buffer[overlap..]).await.ok()?;
        String::from_utf8_lossy(&buffer[..overlap + extra]).into_owned()
    } else {
        head.clone()
    };
    Some((head, tail, read as u64 == metadata.len()))
}

fn strict_head_cwd(head: &str) -> Option<String> {
    head.split('\n').find_map(|line| {
        if !line.contains("\"cwd\":") {
            return None;
        }
        serde_json::from_str::<Value>(line)
            .ok()?
            .get("cwd")?
            .as_str()
            .map(str::to_string)
    })
}

fn scoped_cwd_from_source(source: &str) -> Option<String> {
    let bytes = source.as_bytes();
    let window = crate::jsonl::LITE_READ_BUF_SIZE;
    let head = String::from_utf8_lossy(&bytes[..bytes.len().min(window)]);
    let tail = String::from_utf8_lossy(&bytes[bytes.len().saturating_sub(window)..]);
    find_last_typed_field(&tail, "relocated", "relocatedCwd").or_else(|| strict_head_cwd(&head))
}

fn normalized_identity_path(path: &str) -> String {
    short_form(path)
        .nfc()
        .collect::<String>()
        .replace('\\', "/")
}

fn ambiguous_project_path(path: &str) -> bool {
    path.chars().any(|character| {
        !character.is_ascii_alphanumeric() && !matches!(character, '/' | '\\' | ':' | '-')
    })
}

async fn bucket_transcripts_by_mtime(project_dir: &Path) -> Vec<(PathBuf, SystemTime)> {
    let Ok(mut entries) = tokio::fs::read_dir(project_dir).await else {
        return Vec::new();
    };
    let mut files = Vec::new();
    while let Ok(Some(entry)) = entries.next_entry().await {
        let path = entry.path();
        if !entry.file_type().await.is_ok_and(|kind| kind.is_file())
            || path.extension().and_then(|extension| extension.to_str()) != Some("jsonl")
            || !path
                .file_stem()
                .and_then(|stem| stem.to_str())
                .is_some_and(crate::jsonl::validate_uuid)
        {
            continue;
        }
        if let Ok(metadata) = entry.metadata().await {
            files.push((path, metadata.modified().unwrap_or(SystemTime::UNIX_EPOCH)));
        }
    }
    files.sort_by_key(|item| std::cmp::Reverse(item.1));
    files
}

#[derive(PartialEq, Eq)]
enum BucketProbe {
    LocalOrUnknown,
    Foreign,
    // A foreign head can predate a relocation outside the tail window.
    ForeignHeadOnly,
}

/// Native Ice/NAt run collision recovery when every scoped lite row looks
/// foreign. The lite probe alone cannot exclude a long source with a missing
/// tail marker. Keep that bucket subject to ordinary per-file admission.
async fn probe_buckets(
    directories: &[PathBuf],
    target_cwds: &[String],
    limit: usize,
) -> BucketProbe {
    let mut result = BucketProbe::Foreign;
    for directory in directories {
        let mut files = bucket_transcripts_by_mtime(directory).await;
        if limit > 0 {
            files.truncate(limit);
        }
        for (path, _) in files {
            let Some((head, tail, complete)) = transcript_windows(&path).await else {
                return BucketProbe::LocalOrUnknown;
            };
            let relocation = find_last_typed_field(&tail, "relocated", "relocatedCwd");
            if relocation.is_none() && !complete {
                result = BucketProbe::ForeignHeadOnly;
            }
            let recorded = relocation.or_else(|| strict_head_cwd(&head));
            if recorded.is_none()
                || transcript_matches_target_dirs(recorded.as_deref(), target_cwds)
            {
                return BucketProbe::LocalOrUnknown;
            }
        }
    }
    result
}

/// Native FAt/O0e: classify a storage directory by its newest UUID file's
/// strict head cwd or final tail relocation. Do not infer ownership from an
/// arbitrary sanitized directory name or inspect older files after that row.
async fn collision_recovery_directories(
    lingxi_home: &Path,
    cwd: &str,
    excluded: &Path,
    include_descendants: bool,
) -> Vec<PathBuf> {
    let Ok(mut entries) = tokio::fs::read_dir(lingxi_home.join("projects")).await else {
        return Vec::new();
    };
    let expected = normalized_identity_path(cwd);
    let mut directories = Vec::new();
    while let Ok(Some(entry)) = entries.next_entry().await {
        let directory = entry.path();
        if directory == excluded || !entry.file_type().await.is_ok_and(|kind| kind.is_dir()) {
            continue;
        }
        let files = bucket_transcripts_by_mtime(&directory).await;
        let Some((newest, _)) = files.first() else {
            continue;
        };
        let Some((head, tail, _)) = transcript_windows(newest).await else {
            continue;
        };
        let recorded = find_last_typed_field(&tail, "relocated", "relocatedCwd")
            .or_else(|| strict_head_cwd(&head));
        let Some(recorded) = recorded else { continue };
        let recorded = normalized_identity_path(&recorded);
        if recorded == expected
            || (include_descendants && recorded.starts_with(&format!("{expected}/")))
        {
            directories.push(directory);
        }
    }
    directories
}

/// Native Kbn/ne: a truncated bucket is associated with a registered root only
/// when one regular JSONL file's last relocation or strict head cwd sanitizes
/// to the same complete root. The head and tail are bounded 64-KiB windows.
async fn bucket_matches_worktree_root(project_dir: &Path, root: &str) -> bool {
    let Ok(mut entries) = tokio::fs::read_dir(project_dir).await else {
        return false;
    };
    let expected = sanitized_cwd(root);
    while let Ok(Some(entry)) = entries.next_entry().await {
        if !entry.file_type().await.is_ok_and(|kind| kind.is_file())
            || entry
                .path()
                .extension()
                .and_then(|extension| extension.to_str())
                != Some("jsonl")
        {
            continue;
        }
        let Some((head, tail, _)) = transcript_windows(&entry.path()).await else {
            continue;
        };
        let recorded = find_last_typed_field(&tail, "relocated", "relocatedCwd")
            .or_else(|| strict_head_cwd(&head));
        if recorded.is_some_and(|cwd| sanitized_cwd(&cwd.nfc().collect::<String>()) == expected) {
            return true;
        }
    }
    false
}

/// Native rRe for local storage: retain the normal directory first, then
/// verified directories with the same truncated prefix. This also recovers a
/// long cwd stored under an older suffix without guessing from its directory.
async fn project_directories_for_cwd(lingxi_home: &Path, cwd: &str) -> Vec<PathBuf> {
    let current = project_dir_for_cwd(lingxi_home, cwd);
    let mut directories = Vec::new();
    if tokio::fs::read_dir(&current).await.is_ok() {
        directories.push(current.clone());
    }
    let name = project_dir_name(cwd);
    if name.len() <= MAX_SANITIZED_LENGTH {
        return directories;
    }
    let prefix = format!("{}-", &name[..MAX_SANITIZED_LENGTH]);
    let Ok(mut entries) = tokio::fs::read_dir(lingxi_home.join("projects")).await else {
        return directories;
    };
    while let Ok(Some(entry)) = entries.next_entry().await {
        if entry.path() == current
            || !entry.file_type().await.is_ok_and(|kind| kind.is_dir())
            || !entry
                .file_name()
                .to_str()
                .is_some_and(|name| name.starts_with(&prefix))
        {
            continue;
        }
        if bucket_matches_worktree_root(&entry.path(), cwd).await {
            directories.push(entry.path());
        }
    }
    directories
}

async fn append_repository_project_dirs(
    projects_root: &Path,
    directories: &mut Vec<PathBuf>,
    worktree_paths: &[String],
) -> Result<bool, LoaderError> {
    let mut roots: Vec<_> = worktree_paths
        .iter()
        .map(|root| (root, project_dir_name(root)))
        .collect();
    roots.sort_by_key(|item| std::cmp::Reverse(item.1.len()));
    let Ok(mut entries) = tokio::fs::read_dir(projects_root).await else {
        return Ok(false);
    };
    while let Some(entry) = entries
        .next_entry()
        .await
        .map_err(|source| LoaderError::Io {
            arg: projects_root.display().to_string(),
            source,
        })?
    {
        if !entry.file_type().await.is_ok_and(|kind| kind.is_dir()) {
            continue;
        }
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        for (root, exact_name) in &roots {
            let matches = if name == exact_name.as_str() {
                true
            } else if exact_name.len() > MAX_SANITIZED_LENGTH {
                name.starts_with(&format!("{}-", &exact_name[..MAX_SANITIZED_LENGTH]))
                    && bucket_matches_worktree_root(&entry.path(), root).await
            } else {
                exact_name.len() < MAX_SANITIZED_LENGTH && worktree_dir_matches(name, exact_name)
            };
            if matches {
                push_project_dir(directories, entry.path());
                break;
            }
        }
    }
    Ok(true)
}

struct DiscoveryDirectories {
    project_dirs: Vec<PathBuf>,
    cwd_aliases: Vec<(PathBuf, PathBuf)>,
    target_cwds: Vec<String>,
    unfiltered_dirs: Vec<PathBuf>,
    limited_dirs: Vec<PathBuf>,
    has_aliases: bool,
    verify_scope_before_dedup: bool,
}

fn push_project_dir(directories: &mut Vec<PathBuf>, path: PathBuf) {
    if !directories.contains(&path) {
        directories.push(path);
    }
}

async fn append_project_dirs_matching(
    projects_root: &Path,
    directories: &mut Vec<PathBuf>,
    matches: impl Fn(&str) -> bool,
) -> Result<(), LoaderError> {
    // Native directory enumeration falls back to the current bucket when the
    // projects root cannot be read. It has already been included by the caller.
    let Ok(mut entries) = tokio::fs::read_dir(projects_root).await else {
        return Ok(());
    };
    while let Some(entry) = entries
        .next_entry()
        .await
        .map_err(|source| LoaderError::Io {
            arg: projects_root.display().to_string(),
            source,
        })?
    {
        if !entry.file_type().await.is_ok_and(|kind| kind.is_dir()) {
            continue;
        }
        if entry.file_name().to_str().is_some_and(&matches) {
            push_project_dir(directories, entry.path());
        }
    }
    Ok(())
}

async fn discover_session_directories(
    lingxi_home: &Path,
    cwd: &str,
    scope: SessionDiscoveryScope,
    worktree_paths: &[String],
    limit: usize,
) -> Result<DiscoveryDirectories, LoaderError> {
    let projects_root = lingxi_home.join("projects");
    let current_project = project_dir_for_cwd(lingxi_home, cwd);
    let current_storage = if scope == SessionDiscoveryScope::Current {
        project_directories_for_cwd(lingxi_home, cwd)
            .await
            .into_iter()
            .next()
            .unwrap_or_else(|| current_project.clone())
    } else {
        current_project.clone()
    };
    let mut project_dirs = vec![current_storage];
    let mut target_cwds = vec![cwd.to_string()];
    let mut cwd_aliases = Vec::new();
    let mut unfiltered_dirs = Vec::new();
    let mut limited_dirs = Vec::new();
    let mut has_aliases = false;
    let mut verify_scope_before_dedup = false;
    if scope == SessionDiscoveryScope::All {
        append_project_dirs_matching(&projects_root, &mut project_dirs, |_| true).await?;
        return Ok(DiscoveryDirectories {
            project_dirs,
            cwd_aliases,
            target_cwds: Vec::new(),
            unfiltered_dirs,
            limited_dirs,
            has_aliases,
            verify_scope_before_dedup,
        });
    }

    let canonical_cwd = normalized_directory_path(Path::new(cwd));
    let repository_root = worktree_paths
        .iter()
        .filter(|root| canonical_cwd.starts_with(Path::new(root)))
        .max_by_key(|root| Path::new(root).components().count());
    if scope == SessionDiscoveryScope::Current && ambiguous_project_path(cwd) {
        let probe = probe_buckets(&project_dirs, &target_cwds, limit).await;
        if probe != BucketProbe::LocalOrUnknown {
            let recovered =
                collision_recovery_directories(lingxi_home, cwd, &project_dirs[0], false).await;
            if probe == BucketProbe::Foreign {
                project_dirs.clear();
            } else {
                verify_scope_before_dedup = true;
            }
            project_dirs.extend(recovered);
        }
    }
    if scope == SessionDiscoveryScope::Repository {
        target_cwds.extend(
            worktree_paths
                .iter()
                .filter(|root| root.as_str() != cwd)
                .cloned(),
        );
        if worktree_paths.len() > 1 {
            if repository_root.is_some() {
                project_dirs.clear();
            }
            if !append_repository_project_dirs(&projects_root, &mut project_dirs, worktree_paths)
                .await?
            {
                limited_dirs.push(current_project.clone());
            }
            // A long/truncated bucket name must not make the current session
            // disappear, even when it does not match a registered root prefix.
            push_project_dir(&mut project_dirs, current_project.clone());
            for root in &target_cwds {
                if !ambiguous_project_path(root) {
                    continue;
                }
                let scoped = project_dirs
                    .iter()
                    .filter(|directory| {
                        directory
                            .file_name()
                            .and_then(|name| name.to_str())
                            .is_some_and(|name| worktree_dir_matches(name, &project_dir_name(root)))
                    })
                    .cloned()
                    .collect::<Vec<_>>();
                if probe_buckets(&scoped, &target_cwds, 0).await != BucketProbe::LocalOrUnknown {
                    for recovered in collision_recovery_directories(
                        lingxi_home,
                        &canonicalized_path_string(root),
                        &project_dir_for_cwd(lingxi_home, root),
                        true,
                    )
                    .await
                    {
                        push_project_dir(&mut limited_dirs, recovered.clone());
                        push_project_dir(&mut project_dirs, recovered);
                    }
                }
            }
        } else {
            if ambiguous_project_path(cwd)
                && probe_buckets(&project_dirs, &[cwd.to_string()], 0).await
                    != BucketProbe::LocalOrUnknown
            {
                for recovered in
                    collision_recovery_directories(lingxi_home, cwd, &current_project, false).await
                {
                    push_project_dir(&mut limited_dirs, recovered.clone());
                    push_project_dir(&mut project_dirs, recovered);
                }
            }
            // Native LAt retains sessions from removed managed worktrees even
            // when git now reports only the primary checkout. The namespace
            // remains LingXi's deliberate branding adaptation.
            let prefix = format!(
                "{}-{}-worktrees-",
                project_dir_name(repository_root.map_or(cwd, String::as_str)),
                branding::DOT_DIR.replace('.', "-")
            );
            let before = project_dirs.len();
            append_project_dirs_matching(&projects_root, &mut project_dirs, |name| {
                name.starts_with(&prefix)
            })
            .await?;
            limited_dirs.extend(project_dirs[before..].iter().cloned());
            unfiltered_dirs.extend(project_dirs[before..].iter().cloned());
        }
    }

    // Read only the link files at the current directory and (for Repository)
    // its closest containing worktree root. A linked directory's own aliases
    // are never traversed, nor are aliases at unrelated sibling worktree roots.
    let mut alias_sources = vec![(current_project.clone(), PathBuf::from(cwd))];
    if scope == SessionDiscoveryScope::Repository {
        if let Some(root) = repository_root.filter(|root| root.as_str() != cwd) {
            alias_sources.push((project_dir_for_cwd(lingxi_home, root), PathBuf::from(root)));
        }
    }
    for (source, source_cwd) in alias_sources {
        for alias in read_session_aliases(&source).await {
            has_aliases = true;
            if !project_dirs.contains(&alias) {
                push_project_dir(&mut limited_dirs, alias.clone());
            }
            // A directory may already have been found by collision recovery.
            // The explicit link still grants its directory-wide semantics.
            push_project_dir(&mut unfiltered_dirs, alias.clone());
            push_project_dir(&mut project_dirs, alias);
        }
        let canonical = normalized_directory_path(&source_cwd);
        let canonical_bucket = project_dir_for_cwd(lingxi_home, &canonical.to_string_lossy());
        let mut exact_alias_sources = vec![source];
        if !exact_alias_sources.contains(&canonical_bucket) {
            exact_alias_sources.push(canonical_bucket);
        }
        for alias_source in exact_alias_sources {
            for path in read_session_cwd_aliases(lingxi_home, &alias_source).await {
                has_aliases = true;
                let alias = (path, source_cwd.clone());
                if !cwd_aliases.contains(&alias) {
                    cwd_aliases.push(alias);
                }
            }
        }
    }
    if scope == SessionDiscoveryScope::Current && !cwd_aliases.is_empty() {
        // The generic sanitized-name recovery may otherwise classify the
        // whole original bucket as current just because its newest session
        // relocated here. `/cd` links authorize only the named transcript.
        let canonical_home = std::fs::canonicalize(lingxi_home).ok();
        let relative = |path: &Path| {
            path.strip_prefix(lingxi_home)
                .ok()
                .or_else(|| {
                    canonical_home
                        .as_ref()
                        .and_then(|home| path.strip_prefix(home).ok())
                })
                .map(Path::to_path_buf)
        };
        project_dirs.retain(|directory| {
            directory == &current_project
                || unfiltered_dirs.contains(directory)
                || !cwd_aliases
                    .iter()
                    .any(|(path, _)| path.parent().and_then(&relative) == relative(directory))
        });
    }
    Ok(DiscoveryDirectories {
        project_dirs,
        cwd_aliases,
        target_cwds,
        unfiltered_dirs,
        limited_dirs,
        has_aliases,
        verify_scope_before_dedup,
    })
}

/// claude-code's worktree dir-name match
/// (`getStatOnlyLogsForWorktrees`, `sessionStorage.ts`):
/// `dirName === prefix || dirName.startsWith(prefix + '-')`.
///
/// The `startsWith(prefix + '-')` arm catches sessions launched in a
/// SUBDIRECTORY of the worktree, whose sanitized project-dir name is
/// `<prefix>-<sanitized-subpath>`. The trailing `-` is load-bearing: it stops a
/// prefix like `-x-repo` from matching an unrelated `-x-repository`.
fn worktree_dir_matches(dir_name: &str, prefix: &str) -> bool {
    dir_name == prefix
        || dir_name
            .strip_prefix(prefix)
            .is_some_and(|rest| rest.starts_with('-'))
}

/// Deduplicate session rows by session id (the filename UUID), keeping the row
/// with the newest `modified` time — 1:1 with claude-code
/// `deduplicateLogsBySessionId` (`sessionStorage.ts:4955`), whose
/// `log.modified.getTime() > existing.modified.getTime()` replaces and keeps the
/// first-seen entry on a tie. The same session can appear under multiple
/// worktree project dirs; this collapses it to one.
#[cfg(test)]
fn deduplicate_by_session_id(rows: Vec<SessionMetadata>) -> Vec<SessionMetadata> {
    let mut by_id: HashMap<Uuid, usize> = HashMap::with_capacity(rows.len());
    let mut deduplicated: Vec<SessionMetadata> = Vec::with_capacity(rows.len());
    for row in rows {
        match by_id.get(&row.uuid).copied() {
            // Keep the existing row unless the incoming one is STRICTLY newer.
            Some(index) if deduplicated[index].modified >= row.modified => {}
            Some(index) => deduplicated[index] = row,
            None => {
                by_id.insert(row.uuid, deduplicated.len());
                deduplicated.push(row);
            }
        }
    }
    deduplicated
}

/// `isLoopSession` — detect whether a transcript was started by `/loop`, by
/// finding its FIRST GENUINE user prompt and testing it for the `/loop`
/// command-name tag. 1:1 with the CC 2.1.212 detector (the 2.1.211 fix that
/// stopped `/loop` from hiding sessions from `/resume` after a single use):
/// the pre-fix code tested `messages[0]` blindly, so a compacted or
/// meta-first transcript checked the WRONG line and mis-hid (or mis-showed)
/// the session. The fixed detector iterates messages and:
///   - skips any line that is not `type === "user"`,
///   - skips `isMeta === true` and `isCompactSummary === true`,
///   - skips user lines whose `message.content` array carries a `tool_result`
///     (tool-result turns are user-typed only in shape, not intent),
/// then returns whether the FIRST surviving user message's text contains
/// `"<command-name>/loop</command-name>"` (@ binary offset ~339753,
/// tag confirmed @ 113388700). It returns on the first real prompt — a
/// non-`/loop` first prompt yields `false` without scanning further.
fn is_loop_session(messages: &[JsonlMessage]) -> bool {
    const LOOP_TAG: &str = "<command-name>/loop</command-name>";
    for m in messages {
        // `if(s.type!=="user") continue` (mirrors the raw `"type":"user"` prefilter).
        if m.message_type != "user" {
            continue;
        }
        // `if(s.isMeta===!0||s.isCompactSummary===!0) continue`.
        if m.extra
            .get_property("isMeta")
            .and_then(JsonValueView::as_bool)
            == Some(true)
            || m.extra
                .get_property("isCompactSummary")
                .and_then(JsonValueView::as_bool)
                == Some(true)
        {
            continue;
        }
        // `let a=s.message; if(!a) continue` — a null/absent message is skipped.
        if m.message.at_pointer("").is_some_and(JsonValueView::is_null) {
            continue;
        }
        // `let l=a.content` — string → single candidate; array → gather `text`
        // blocks but bail out of THIS message if it carries a `tool_result`.
        let content = m.message.at_pointer("/content");
        let mut texts: Vec<String> = Vec::new();
        if let Some(s) = content.and_then(JsonValueView::as_str) {
            texts.push(s.to_owned());
        } else if let Some(arr) = content.and_then(JsonValueView::array_len) {
            let mut has_tool_result = false;
            for index in 0..arr {
                let Some(block) = content.and_then(|value| value.get_index(index)) else {
                    continue;
                };
                match block.get_property("type").and_then(JsonValueView::as_str) {
                    Some("tool_result") => {
                        has_tool_result = true;
                        break;
                    }
                    Some("text") => {
                        if let Some(t) = block.get_property("text").and_then(JsonValueView::as_str)
                        {
                            texts.push(t.to_owned());
                        }
                    }
                    _ => {}
                }
            }
            if has_tool_result {
                continue;
            }
        }
        // `return c.some((u)=>u.includes("<command-name>/loop</command-name>"))`
        // — decide on the FIRST genuine prompt and stop.
        return texts.iter().any(|t| t.contains(LOOP_TAG));
    }
    false
}

/// Scan a single project dir, appending one [`SessionMetadata`] row per resumable
/// `.jsonl` file to `rows`. Applies the SESSION.1 sidechain/`teamName` hide
/// filter (first parsed line only). Each row's `title` follows claude-code's
/// display precedence — `custom-title` > `ai-title` > `summary` (keyed by the
/// chain tip's `leafUuid`) > first-user-message — composed from
/// `readLiteMetadata`'s custom-over-ai rule (`sessionStorage.ts:4771-4775`) and
/// `getLogDisplayTitle` (`utils/log.ts:30`). Returns `Ok(false)` when the dir
/// does not exist (`NotFound`) and `Ok(true)` when it was read. Directory-level
/// I/O errors are returned; unreadable or wholly corrupt candidate files are
/// counted in `skipped_files` so readable siblings can still be listed.
#[derive(Clone)]
struct CatalogCandidate {
    uuid: Uuid,
    path: PathBuf,
    stem: String,
    file_modified: SystemTime,
    file_created: SystemTime,
    /// Only an ordinary candidate with a current guarded probe can reuse the catalog cache.
    cache_revision: Option<CatalogCacheRevision>,
    /// Alias admission and row enrichment share one bounded source capture.
    /// Only the small derived row survives until candidate deduplication.
    alias_capture: Option<AliasCatalogCapture>,
}

#[derive(Clone)]
struct AliasCatalogCapture {
    revision: CatalogSourceRevision,
    backend: Option<FileSystemCacheIdentity>,
    row: Option<SessionMetadata>,
    scoped_cwd: Option<String>,
    skipped_files: usize,
}

#[derive(Clone, PartialEq, Eq)]
struct CatalogSourceRevision {
    len: u64,
    modified: SystemTime,
    created: Option<SystemTime>,
    #[cfg(unix)]
    inode: (u64, u64, i64, i64),
}

impl CatalogSourceRevision {
    fn from_metadata(metadata: &std::fs::Metadata) -> Option<Self> {
        if !metadata.is_file() {
            return None;
        }
        Some(Self {
            len: metadata.len(),
            modified: metadata.modified().ok()?,
            created: metadata.created().ok(),
            #[cfg(unix)]
            inode: {
                use std::os::unix::fs::MetadataExt;
                (
                    metadata.dev(),
                    metadata.ino(),
                    metadata.ctime(),
                    metadata.ctime_nsec(),
                )
            },
        })
    }

    async fn read(path: &Path) -> Option<Self> {
        Self::from_metadata(&tokio::fs::metadata(path).await.ok()?)
    }

    fn has_subsecond_change_time(&self) -> bool {
        #[cfg(unix)]
        {
            let (_, _, _, ctime_nsec) = self.inode;
            ctime_nsec != 0
        }
        #[cfg(not(unix))]
        {
            false
        }
    }
}

#[derive(Clone, PartialEq, Eq)]
struct CatalogCacheRevision {
    source: CatalogSourceRevision,
    complete_digest: Option<[u8; 32]>,
}

impl CatalogCacheRevision {
    fn from_probe(metadata: &std::fs::Metadata, prefix: &FileContent) -> Option<Self> {
        let source = CatalogSourceRevision::from_metadata(metadata)?;
        // A short, truncated or lossy prefix cannot distinguish same-second
        // rewrites. Such a source obtains its digest from the full read.
        let complete_digest = if !source.has_subsecond_change_time()
            && !prefix.truncated
            && prefix.content.len() <= crate::jsonl::LITE_READ_BUF_SIZE
            && prefix.content.len() as u64 == source.len
            && !prefix.content.contains('\u{fffd}')
        {
            Some(Self::digest(&prefix.content))
        } else {
            None
        };
        Some(Self {
            source,
            complete_digest,
        })
    }

    fn matches_full_read(&self, read: &FileContent) -> bool {
        !read.truncated
            && read.content.len() as u64 == self.source.len
            && self
                .complete_digest
                .is_none_or(|expected| Self::digest(&read.content) == expected)
    }

    fn needs_full_digest(&self) -> bool {
        !self.source.has_subsecond_change_time() && self.complete_digest.is_none()
    }

    fn digest(text: &str) -> [u8; 32] {
        use catalog_sha2::{Digest, Sha256};
        Sha256::digest(text.as_bytes()).into()
    }

    async fn still_current(&self, key: &CatalogCacheKey, fs: &Arc<dyn FileSystem>) -> bool {
        CatalogSourceRevision::read(&key.path).await.as_ref() == Some(&self.source)
            && fs.cache_identity().as_ref() == Some(&key.fs_identity)
    }

    async fn cached_row(
        &self,
        key: &CatalogCacheKey,
        fs: &Arc<dyn FileSystem>,
    ) -> Option<Option<SessionMetadata>> {
        let row = catalog_cache()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .lookup(key, self)?;
        // The source may have been replaced between the directory stat and read.
        self.still_current(key, fs).await.then_some(row)
    }
}

/// Native G9 runs on KBe's lite rows before jAt clamps logical timestamps.
/// Its identity is the original filename stem, including UUID case.
fn deduplicate_catalog_candidates(candidates: Vec<CatalogCandidate>) -> Vec<CatalogCandidate> {
    let mut by_id: HashMap<String, usize> = HashMap::with_capacity(candidates.len());
    let mut rows: Vec<CatalogCandidate> = Vec::with_capacity(candidates.len());
    for candidate in candidates {
        match by_id.get(&candidate.stem).copied() {
            Some(index) if rows[index].file_modified >= candidate.file_modified => {}
            Some(index) => rows[index] = candidate,
            None => {
                by_id.insert(candidate.stem.clone(), rows.len());
                rows.push(candidate);
            }
        }
    }
    rows.sort_by(|left, right| {
        right
            .file_modified
            .cmp(&left.file_modified)
            .then_with(|| right.file_created.cmp(&left.file_created))
    });
    rows
}

#[derive(Clone, PartialEq, Eq, Hash)]
struct CatalogCacheKey {
    fs_identity: FileSystemCacheIdentity,
    path: PathBuf,
    current_is_sdk_entrypoint: bool,
    target_cwds: Vec<String>,
}

struct CatalogCacheEntry {
    revision: CatalogCacheRevision,
    index: Option<Arc<CatalogIndex>>,
    scoped_cwd: Option<String>,
    row: Option<SessionMetadata>,
    last_access: u64,
    retained_bytes: usize,
}

const CATALOG_CACHE_BYTES: usize = 32 * 1024 * 1024;

#[derive(Default)]
struct CatalogCache {
    entries: HashMap<CatalogCacheKey, CatalogCacheEntry>,
    recency: std::collections::BTreeMap<u64, CatalogCacheKey>,
    retained_bytes: usize,
    index_bytes: usize,
    clock: u64,
}

impl CatalogCache {
    /// The outer option distinguishes a miss from a cached, filtered-out row.
    fn lookup(
        &mut self,
        key: &CatalogCacheKey,
        revision: &CatalogCacheRevision,
    ) -> Option<Option<SessionMetadata>> {
        let entry = self
            .entries
            .get(key)
            .filter(|entry| &entry.revision == revision)?;
        // Directory existence or a local link target can change independently
        // of the transcript. Reparse filtered rows if they may now belong.
        if !transcript_matches_target_dirs(entry.scoped_cwd.as_deref(), &key.target_cwds) {
            return Some(None);
        }
        if !key.target_cwds.is_empty() && entry.row.is_none() && entry.scoped_cwd.is_some() {
            return None;
        }
        let row = entry.row.clone();
        self.touch(key);
        Some(row)
    }

    fn next_access(&mut self) -> u64 {
        self.clock = self.clock.wrapping_add(1);
        if self.clock == 0 {
            // A cache lifetime of 2^64 accesses may safely evict its metadata.
            *self = Self::default();
            self.clock = 1;
        }
        self.clock
    }

    fn touch(&mut self, key: &CatalogCacheKey) {
        let access = self.next_access();
        if let Some(entry) = self.entries.get_mut(key) {
            if let Some(owned_key) = self.recency.remove(&entry.last_access) {
                self.recency.insert(access, owned_key);
            }
            entry.last_access = access;
        }
    }

    fn remove(&mut self, key: &CatalogCacheKey) {
        if let Some(entry) = self.entries.remove(key) {
            self.recency.remove(&entry.last_access);
            self.retained_bytes -= entry.retained_bytes;
            self.index_bytes -= entry.index.as_ref().map_or(0, |index| index.bytes());
        }
    }

    /// A directory with many large files must not evict all its warm rows
    /// just to keep append indexes. Reclaim the oldest indexes in batches.
    fn make_room(&mut self, incoming: usize) {
        if self.index_bytes == 0 || self.retained_bytes + incoming <= CATALOG_CACHE_BYTES {
            return;
        }
        let target = self.index_bytes / 2;
        for key in self.recency.values() {
            let Some(entry) = self.entries.get_mut(key) else {
                continue;
            };
            if let Some(index) = entry.index.take() {
                let bytes = index.bytes();
                entry.retained_bytes -= bytes;
                self.retained_bytes -= bytes;
                self.index_bytes -= bytes;
                if self.index_bytes <= target
                    && self.retained_bytes + incoming <= CATALOG_CACHE_BYTES
                {
                    break;
                }
            }
        }
    }

    fn insert(&mut self, key: CatalogCacheKey, mut entry: CatalogCacheEntry) {
        // A revision replaces its path/context slot instead of retaining stale
        // versions until an unrelated entry-count limit is reached.
        self.remove(&key);
        entry.retained_bytes = catalog_entry_bytes(&key, &entry);
        if entry.retained_bytes
            > CATALOG_CACHE_BYTES + entry.index.as_ref().map_or(0, |index| index.bytes())
        {
            return;
        }
        self.make_room(entry.retained_bytes);
        if self.retained_bytes + entry.retained_bytes > CATALOG_CACHE_BYTES {
            if let Some(index) = entry.index.take() {
                entry.retained_bytes -= index.bytes();
            }
        }
        while self.retained_bytes + entry.retained_bytes > CATALOG_CACHE_BYTES {
            let Some((_, oldest)) = self.recency.first_key_value() else {
                break;
            };
            let oldest = oldest.clone();
            self.remove(&oldest);
        }
        entry.last_access = self.next_access();
        self.index_bytes += entry.index.as_ref().map_or(0, |index| index.bytes());
        self.retained_bytes += entry.retained_bytes;
        self.recency.insert(entry.last_access, key.clone());
        self.entries.insert(key, entry);
    }
}

fn catalog_entry_bytes(key: &CatalogCacheKey, entry: &CatalogCacheEntry) -> usize {
    let optional_string = |value: &Option<String>| value.as_ref().map_or(0, String::capacity);
    // Include both key owners (lookup and LRU) and conservative node overhead.
    // Debug spelling bounds the cache namespace's private owned path bytes.
    let key_bytes = std::mem::size_of::<CatalogCacheKey>()
        + key.path.capacity()
        + key.target_cwds.capacity() * std::mem::size_of::<String>()
        + key.target_cwds.iter().map(String::capacity).sum::<usize>()
        + format!("{:?}", key.fs_identity).len();
    let mut bytes = 2 * key_bytes
        + std::mem::size_of::<CatalogCacheEntry>()
        + 128
        + optional_string(&entry.scoped_cwd)
        + entry.index.as_ref().map_or(0, |index| index.bytes());
    if let Some(row) = &entry.row {
        bytes += row.title.capacity()
            + row.path.capacity()
            + optional_string(&row.workspace_path)
            + optional_string(&row.custom_or_ai_title)
            + optional_string(&row.resume_model)
            + optional_string(&row.resume_model_profile);
    }
    bytes
}

fn catalog_cache() -> &'static Mutex<CatalogCache> {
    static CACHE: OnceLock<Mutex<CatalogCache>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(CatalogCache::default()))
}

tokio::task_local! {
    static SDK_DISCOVERY: ();
}

/// Resolve a print/SDK catalog without changing the process environment or
/// exposing SDK-only rows to concurrent interactive pickers. The resolved
/// value is part of the catalog cache key and is passed to worker tasks.
pub async fn with_sdk_discovery<F: std::future::Future>(catalog: F) -> F::Output {
    SDK_DISCOVERY.scope((), catalog).await
}

fn sdk_entrypoint() -> bool {
    SDK_DISCOVERY.try_with(|_| ()).is_ok()
        || matches!(
            std::env::var("CLAUDE_CODE_ENTRYPOINT").as_deref(),
            Ok("sdk-cli" | "sdk-ts" | "sdk-py")
        )
}

async fn collect_dir(
    dir: &Path,
    only_session: Option<Uuid>,
    fs: &Arc<dyn FileSystem>,
    cache_enabled: bool,
    candidates: &mut Vec<CatalogCandidate>,
    skipped_files: &mut usize,
) -> Result<bool, LoaderError> {
    let mut entries = match tokio::fs::read_dir(dir).await {
        Ok(rd) => rd,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(source) => {
            return Err(LoaderError::Io {
                arg: dir.display().to_string(),
                source,
            });
        }
    };

    let current_is_sdk_entrypoint = sdk_entrypoint();

    while let Some(entry) = entries
        .next_entry()
        .await
        .map_err(|source| LoaderError::Io {
            arg: dir.display().to_string(),
            source,
        })?
    {
        let path = entry.path();
        if path.extension().and_then(|s| s.to_str()) != Some("jsonl") {
            continue;
        }
        let metadata = match entry.metadata().await {
            Ok(metadata) => metadata,
            Err(_) => {
                *skipped_files += 1;
                continue;
            }
        };
        if !metadata.is_file() {
            continue;
        }
        let file_modified = match metadata.modified() {
            Ok(modified) => modified,
            Err(_) => {
                *skipped_files += 1;
                continue;
            }
        };
        // `created()` is the parity analog of TS `st.birthtime`. Unlike
        // `modified()` it is NOT available on every platform/filesystem — it
        // returns `Err` where birthtime is unsupported — so we fall back to
        // `modified` there (the equal-mtime tie-break then degrades to a stable
        // no-op rather than failing the whole scan). No new dependency: this is
        // std-only `std::fs::Metadata::created`.
        let file_created = metadata.created().unwrap_or(file_modified);

        // Parse uuid from filename stem; silently skip non-UUID files.
        let Some(stem) = path.file_stem().and_then(|s| s.to_str()) else {
            continue;
        };
        if !crate::jsonl::validate_uuid(stem) {
            continue;
        }
        let Ok(uuid) = Uuid::parse_str(stem) else {
            continue;
        };
        if only_session.is_some_and(|wanted| wanted != uuid) {
            continue;
        }
        let stem = stem.to_string();

        // Cheap first-line hide: sidechain / daemon / SDK sessions can be
        // skipped without parsing the rest of the JSONL. This guarded read
        // also gates both unchanged-row and verified-prefix reuse.
        let path_str = path.to_str().unwrap_or("");
        let mut cache_revision = None;
        if !path_str.is_empty() {
            if let Ok(prefix) = read_catalog_prefix(fs, path_str).await {
                let content = prefix
                    .content
                    .strip_prefix('\u{FEFF}')
                    .unwrap_or(&prefix.content);
                let line1 = content.split('\n').next().unwrap_or("");
                if first_line_hides_session(line1, current_is_sdk_entrypoint) {
                    continue;
                }
                if cache_enabled {
                    cache_revision = CatalogCacheRevision::from_probe(&metadata, &prefix);
                }
            }
        }
        candidates.push(CatalogCandidate {
            uuid,
            path,
            stem,
            file_modified,
            file_created,
            cache_revision,
            alias_capture: None,
        });
    }
    Ok(true)
}

async fn read_catalog_prefix(
    fs: &Arc<dyn FileSystem>,
    path: &str,
) -> Result<lingxi_core::host::FileContent, lingxi_core::host::FsError> {
    #[cfg(test)]
    if let Some(error) = optimization_tests::catalog_read_fault(Path::new(path), true) {
        return Err(error);
    }
    fs.read_file_prefix(path, crate::jsonl::LITE_READ_BUF_SIZE)
        .await
}

// An alias is written before the cwd marker, and can also remain after a later
// `/cd`. It may nominate a source for discovery only while that source's own
// validated relocation metadata names the alias's directory.
fn cwd_alias_matches_source(path: &Path, cwd: &Path, source: &str) -> bool {
    let Some(stem) = path.file_stem().and_then(|stem| stem.to_str()) else {
        return false;
    };
    if crate::jsonl::JsonlWriter::fixed_session_mode_from_source(source, stem).is_err() {
        return false;
    }
    let loaded = route_lines(source);
    transcript_workspace_path(path, &loaded).is_some_and(|recorded| {
        normalized_directory_path(Path::new(&recorded)) == normalized_directory_path(cwd)
    })
}

fn retain_current_cwd_alias_rows(
    rows: &mut Vec<SessionMetadata>,
    ordinary_paths: &HashSet<PathBuf>,
    aliases: &[(PathBuf, PathBuf)],
) {
    let alias_rows: HashSet<&Path> = rows
        .iter()
        .filter(|row| !ordinary_paths.contains(&row.path))
        .map(|row| row.path.as_path())
        .collect();
    if alias_rows.is_empty() {
        return;
    }
    let mut destinations: HashMap<&Path, HashSet<PathBuf>> = HashMap::new();
    for (path, cwd) in aliases {
        if !alias_rows.contains(path.as_path()) {
            continue;
        }
        destinations
            .entry(path.as_path())
            .or_default()
            .insert(normalized_directory_path(cwd));
    }
    drop(alias_rows);
    rows.retain(|row| {
        ordinary_paths.contains(&row.path)
            || destinations.get(row.path.as_path()).is_some_and(|cwds| {
                row.workspace_path.as_deref().is_some_and(|recorded| {
                    cwds.contains(&normalized_directory_path(Path::new(recorded)))
                })
            })
    });
}

async fn collect_cwd_aliases(
    aliases: &[(PathBuf, PathBuf)],
    fs: &Arc<dyn FileSystem>,
    candidates: &mut Vec<CatalogCandidate>,
    only_session: Option<Uuid>,
) {
    let current_is_sdk_entrypoint = sdk_entrypoint();
    let admitted_paths: HashSet<PathBuf> = candidates
        .iter()
        .map(|candidate| candidate.path.clone())
        .collect();
    // Group destination variants before opening a source. A stale first alias
    // must not prevent a later, current alias for the same file from matching.
    let mut by_path = HashMap::<PathBuf, usize>::new();
    let mut pending = Vec::<(PathBuf, Vec<(usize, PathBuf)>)>::new();
    for (alias_index, (path, cwd)) in aliases.iter().enumerate() {
        if admitted_paths.contains(path) {
            continue;
        }
        if let Some(&index) = by_path.get(path) {
            pending[index].1.push((alias_index, cwd.clone()));
        } else {
            by_path.insert(path.clone(), pending.len());
            pending.push((path.clone(), vec![(alias_index, cwd.clone())]));
        }
    }
    let mut pending = pending.into_iter();
    let parallelism = catalog_parallelism();
    let mut jobs = tokio::task::JoinSet::new();
    let mut prepared = Vec::new();
    loop {
        while jobs.len() < parallelism {
            let Some((path, cwds)) = pending.next() else {
                break;
            };
            let fs = Arc::clone(fs);
            jobs.spawn(async move {
                prepare_cwd_alias_candidate(
                    path,
                    cwds,
                    &fs,
                    only_session,
                    current_is_sdk_entrypoint,
                )
                .await
            });
        }
        let Some(joined) = jobs.join_next().await else {
            break;
        };
        match joined {
            Ok(Some(prepared_candidate)) => prepared.push(prepared_candidate),
            Ok(None) => {}
            Err(error) if error.is_panic() => std::panic::resume_unwind(error.into_panic()),
            Err(_) => {}
        }
    }
    prepared.sort_by_key(|(index, _)| *index);
    candidates.extend(prepared.into_iter().map(|(_, candidate)| candidate));
}

async fn prepare_cwd_alias_candidate(
    path: PathBuf,
    cwds: Vec<(usize, PathBuf)>,
    fs: &Arc<dyn FileSystem>,
    only_session: Option<Uuid>,
    current_is_sdk_entrypoint: bool,
) -> Option<(usize, CatalogCandidate)> {
    let stem = path.file_stem()?.to_str()?.to_owned();
    let uuid = Uuid::parse_str(&stem).ok()?;
    if only_session.is_some_and(|session| session != uuid) {
        return None;
    }
    let metadata = tokio::fs::metadata(&path).await.ok()?;
    let revision = CatalogSourceRevision::from_metadata(&metadata)?;
    let backend = fs.cache_identity();
    #[cfg(test)]
    optimization_tests::record_catalog_read(&path);
    #[cfg(test)]
    if optimization_tests::catalog_read_fault(&path, false).is_some() {
        return None;
    }
    let content = fs.read_file(path.to_str()?, None, None).await.ok()?.content;
    let first = strip_transcript_bom(&content)
        .split('\n')
        .next()
        .unwrap_or("");
    if first_line_hides_session(first, current_is_sdk_entrypoint) {
        return None;
    }
    let mode = crate::jsonl::JsonlWriter::fixed_session_mode_from_source(&content, &stem).ok()?;
    let mut scoped_cwd = scoped_cwd_from_source(&content);
    #[cfg(test)]
    optimization_tests::record_catalog_parse(&path);
    let loaded = match tokio::task::spawn_blocking(move || route_lines(&content)).await {
        Ok(loaded) => loaded,
        Err(error) if error.is_panic() => std::panic::resume_unwind(error.into_panic()),
        Err(_) => return None,
    };
    let workspace = transcript_workspace_path(&path, &loaded)?;
    let workspace = normalized_directory_path(Path::new(&workspace));
    let alias_index = cwds
        .iter()
        .find_map(|(index, cwd)| (workspace == normalized_directory_path(cwd)).then_some(*index))?;
    if CatalogSourceRevision::read(&path).await.as_ref() != Some(&revision)
        || fs.cache_identity() != backend
    {
        return None;
    }
    let file_modified = metadata.modified().ok()?;
    let mut candidate = CatalogCandidate {
        uuid,
        path,
        stem,
        file_modified,
        file_created: metadata.created().unwrap_or(file_modified),
        cache_revision: None,
        alias_capture: None,
    };
    let mut skipped_files = 0;
    let row = enrich_candidate_from_loaded(
        candidate.clone(),
        mode,
        loaded,
        current_is_sdk_entrypoint,
        &[],
        &mut scoped_cwd,
        &mut skipped_files,
    )
    .ok()?;
    candidate.alias_capture = Some(AliasCatalogCapture {
        revision,
        backend,
        row,
        scoped_cwd,
        skipped_files,
    });
    Some((alias_index, candidate))
}

fn catalog_parallelism() -> usize {
    std::thread::available_parallelism()
        .map_or(4, std::num::NonZeroUsize::get)
        .clamp(1, 8)
}

/// Enrich every candidate, several at a time.
///
/// Cache hits, indexed appends and full parses share one concurrency bound.
/// Rows and errors keep candidate order, as in a sequential scan.
async fn enrich_candidates(
    candidates: Vec<CatalogCandidate>,
    fs: &Arc<dyn FileSystem>,
    current_is_sdk_entrypoint: bool,
    target_cwds: &[String],
    unfiltered_dirs: &[PathBuf],
    cache_identity: Option<&FileSystemCacheIdentity>,
    skipped_files: &mut usize,
) -> Result<Vec<SessionMetadata>, LoaderError> {
    let parallelism = catalog_parallelism();
    let total = candidates.len();
    let mut pending = candidates.into_iter().enumerate();
    let mut jobs = tokio::task::JoinSet::new();
    let mut results = Vec::with_capacity(total);
    loop {
        while jobs.len() < parallelism {
            let Some((index, candidate)) = pending.next() else {
                break;
            };
            let fs = Arc::clone(fs);
            let cache_identity = candidate
                .cache_revision
                .as_ref()
                .and(cache_identity)
                .cloned();
            let target_cwds =
                if candidate.path.parent().is_some_and(|parent| {
                    unfiltered_dirs.iter().any(|directory| directory == parent)
                }) {
                    Vec::new()
                } else {
                    target_cwds.to_vec()
                };
            jobs.spawn(async move {
                let mut skipped = 0;
                let row = enrich_candidate(
                    candidate,
                    &fs,
                    cache_identity,
                    current_is_sdk_entrypoint,
                    &target_cwds,
                    &mut skipped,
                )
                .await;
                (index, row, skipped)
            });
        }
        let Some(joined) = jobs.join_next().await else {
            break;
        };
        match joined {
            Ok(result) => results.push(result),
            Err(error) if error.is_panic() => std::panic::resume_unwind(error.into_panic()),
            Err(error) => {
                return Err(LoaderError::Io {
                    arg: "session catalog".to_string(),
                    source: std::io::Error::other(error),
                });
            }
        }
    }
    results.sort_by_key(|(index, _, _)| *index);
    let mut rows = Vec::with_capacity(results.len());
    for (_, row, skipped) in results {
        *skipped_files += skipped;
        if let Some(row) = row? {
            rows.push(row);
        }
    }
    Ok(rows)
}

async fn enrich_candidate(
    mut candidate: CatalogCandidate,
    fs: &Arc<dyn FileSystem>,
    cache_identity: Option<FileSystemCacheIdentity>,
    current_is_sdk_entrypoint: bool,
    target_cwds: &[String],
    skipped_files: &mut usize,
) -> Result<Option<SessionMetadata>, LoaderError> {
    if let Some(capture) = &candidate.alias_capture {
        // Reuse only a backend that promises its generation covers changes
        // invisible to OS metadata. Probe access again, bracketed by the
        // captured inode/revision, so a replacement, late /cd or permission
        // change cannot inherit the earlier admission. On filesystems such as
        // HFS+, a same-length rewrite with restored mtime can share the same
        // whole-second ctime. Reread when the revision has no subsecond ctime.
        if capture.revision.has_subsecond_change_time()
            && capture.backend.is_some()
            && fs.cache_identity() == capture.backend
            && CatalogSourceRevision::read(&candidate.path).await.as_ref()
                == Some(&capture.revision)
            && read_catalog_prefix(fs, candidate.path.to_str().expect("UTF-8 path"))
                .await
                .is_ok()
            && CatalogSourceRevision::read(&candidate.path).await.as_ref()
                == Some(&capture.revision)
            && fs.cache_identity() == capture.backend
        {
            *skipped_files += capture.skipped_files;
            if !transcript_matches_target_dirs(
                capture
                    .row
                    .as_ref()
                    .and_then(|row| row.workspace_path.as_deref())
                    .or(capture.scoped_cwd.as_deref()),
                target_cwds,
            ) {
                return Ok(None);
            }
            return Ok(capture.row.clone());
        }
    }
    let cache_slot =
        candidate
            .cache_revision
            .take()
            .zip(cache_identity)
            .map(|(revision, backend)| {
                (
                    CatalogCacheKey {
                        fs_identity: backend,
                        path: candidate.path.clone(),
                        current_is_sdk_entrypoint,
                        target_cwds: target_cwds.to_vec(),
                    },
                    revision,
                )
            });
    if let Some((key, revision)) = &cache_slot {
        if !revision.needs_full_digest() {
            if let Some(row) = revision.cached_row(key, fs).await {
                return Ok(row);
            }
        }
    }

    // A changed revision still needs an authorized read of the whole source.
    // A matching prefix digest can save parsing, never grant read access.
    #[cfg(test)]
    optimization_tests::record_catalog_read(&candidate.path);
    #[cfg(test)]
    if optimization_tests::catalog_read_fault(&candidate.path, false).is_some() {
        *skipped_files += 1;
        return Ok(None);
    }
    let mut read = match fs
        .read_file(candidate.path.to_str().expect("UTF-8 path"), None, None)
        .await
    {
        Ok(read) => read,
        Err(_) => {
            *skipped_files += 1;
            return Ok(None);
        }
    };
    if candidate.alias_capture.is_some()
        && first_line_hides_session(
            strip_transcript_bom(&read.content)
                .split('\n')
                .next()
                .unwrap_or(""),
            current_is_sdk_entrypoint,
        )
    {
        return Ok(None);
    }
    let mut cache_slot = cache_slot.filter(|(_, revision)| revision.matches_full_read(&read));
    if let Some((key, revision)) = &mut cache_slot {
        if revision.needs_full_digest() {
            // Without a fine change time or a complete prefix, hash the full
            // current view on a blocking worker before paying to route it.
            let hashed = tokio::task::spawn_blocking(move || {
                let digest = CatalogCacheRevision::digest(&read.content);
                (read, digest)
            })
            .await;
            match hashed {
                Ok((source, digest)) => {
                    read = source;
                    revision.complete_digest = Some(digest);
                }
                Err(error) if error.is_panic() => std::panic::resume_unwind(error.into_panic()),
                Err(_) => {
                    *skipped_files += 1;
                    return Ok(None);
                }
            }
            if let Some(row) = revision.cached_row(key, fs).await {
                return Ok(row);
            }
        }
    }
    let prior = cache_slot.as_ref().and_then(|(key, revision)| {
        catalog_cache()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .entries
            .get(key)
            .filter(|previous| previous.revision.source.len < revision.source.len)
            .and_then(|previous| previous.index.clone())
    });
    let cacheable = cache_slot.is_some();
    let digest = cache_slot.as_ref().and_then(|(_, rev)| rev.complete_digest);
    // Validate mode across the complete source, including later duplicate
    // headers. Keep all scanning, hashing and projection on a blocking worker.
    let parsed = tokio::task::spawn_blocking(move || {
        let content = read.content;
        let mode =
            crate::jsonl::JsonlWriter::fixed_session_mode_from_source(&content, &candidate.stem)
                .ok()?;
        let scoped_cwd = scoped_cwd_from_source(&content);
        let parsed = catalog_index::parse(&content, cacheable, prior.as_deref(), digest);
        #[cfg(test)]
        optimization_tests::record_catalog_parse(&candidate.path);
        Some((candidate, mode, scoped_cwd, parsed))
    })
    .await;
    let (candidate, mode, mut scoped_cwd, parsed) = match parsed {
        Ok(Some(parsed)) => parsed,
        Err(error) if error.is_panic() => std::panic::resume_unwind(error.into_panic()),
        _ => {
            *skipped_files += 1;
            return Ok(None);
        }
    };
    let skipped_before = *skipped_files;
    let mut result = enrich_candidate_from_loaded(
        candidate,
        mode,
        parsed.loaded,
        current_is_sdk_entrypoint,
        target_cwds,
        &mut scoped_cwd,
        skipped_files,
    )?;
    if let Some(row) = &mut result {
        row.message_count += parsed.omitted_visible;
    }
    if let Some((key, revision)) = cache_slot {
        if *skipped_files == skipped_before && revision.still_current(&key, fs).await {
            catalog_cache()
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .insert(
                    key,
                    CatalogCacheEntry {
                        revision,
                        index: parsed.index.map(Arc::new),
                        scoped_cwd,
                        row: result.clone(),
                        last_access: 0,
                        retained_bytes: 0,
                    },
                );
        }
    }
    Ok(result)
}

fn enrich_candidate_from_loaded(
    candidate: CatalogCandidate,
    mode: SessionMode,
    loaded: LoadedTranscript,
    current_is_sdk_entrypoint: bool,
    target_cwds: &[String],
    scoped_cwd: &mut Option<String>,
    skipped_files: &mut usize,
) -> Result<Option<SessionMetadata>, LoaderError> {
    let CatalogCandidate {
        uuid,
        path,
        stem,
        file_modified,
        file_created,
        ..
    } = candidate;

    // A metadata-only file is not a resumable session unless its latest
    // custom-title is the explicit versioned mobile empty-session anchor.
    // This semantic check belongs in the shared loader; Electron must not
    // blanket-filter zero-count rows because validated empty sessions are
    // real UUID-preserving conversation targets on mobile.
    if loaded.messages_in_order.is_empty()
        && !loaded.mobile_empty_sessions.contains(&uuid.to_string())
    {
        if loaded.malformed_line_count > 0 {
            *skipped_files += 1;
        }
        return Ok(None);
    }

    // The prefix check is only an early reject. A missing/partial first
    // line must not turn into an implicit allow: re-run the authoritative
    // cwd extraction after routing all relevant records.
    let authoritative_cwd = transcript_workspace_path(&path, &loaded);
    // Cache the same effective scope used for admission. A relocation can
    // sit outside both lite windows, even on an unchanged-source cache hit.
    if authoritative_cwd.is_some() {
        scoped_cwd.clone_from(&authoritative_cwd);
    }
    if !transcript_matches_target_dirs(scoped_cwd.as_deref(), target_cwds) {
        return Ok(None);
    }

    let created = file_created;
    let modified = transcript_logical_modified(&loaded, file_modified).unwrap_or(file_modified);

    // SESSION.1 — claude-code HIDES sub-agent / sidechain transcripts from
    // the /resume picker. The decision is made from the FIRST line only:
    //   - `parseSessionInfoFromLite` returns null when the file's first line
    //     contains `"isSidechain":true` (listSessionsImpl.ts:88-95);
    //   - `enrichLog` returns null when the first entry `isSidechain` OR
    //     carries a truthy `teamName` (sessionStorage.ts:5055-5067);
    //   - `filterResumableSessions` drops `l.isSidechain` (resume picker).
    // Mirror that: inspect only the first chain-participant line (the first
    // parsed transcript line — we do NOT scan the whole file for the decision)
    // and skip the session when it is a sidechain message or carries a truthy
    // `teamName`. `teamName` is an outer field captured in
    // `JsonlMessage::extra`; the truthiness test matches TS
    // `if (enriched.teamName)` (an empty-string teamName is falsy).
    if let Some(first) = loaded.messages_in_order.first() {
        let has_team_name = first.extra.get_property("teamName").is_some_and(|value| {
            value
                .as_str()
                .map_or(!value.is_null(), |team_name| !team_name.is_empty())
        });
        if first.is_sidechain || has_team_name {
            return Ok(None);
        }

        // Gap #2 fix — SESSION.2: filter `sessionKind` daemon sessions.
        // Binary `vkm` (@ 206492423):
        //   `if(i.sessionKind==="daemon"||i.sessionKind==="daemon-worker") return C(...),null`
        // Binary log: `"$ filtered from /resume: sessionKind="` @ 113414433.
        // `sessionKind` is carried in `extra` (outer field, not a named
        // struct field). SC-07: the writer half now stamps it
        // (`jsonl::writer::stamp_session_kind`), so this filter can
        // actually fire on a LingXi-written transcript; both halves share
        // `SESSION_KIND_KEY` so the spelling cannot drift apart again.
        let session_kind = first
            .extra
            .get_property(SESSION_KIND_KEY)
            .and_then(JsonValueView::as_str)
            .unwrap_or("");
        if session_kind == "daemon" || session_kind == "daemon-worker" {
            return Ok(None);
        }

        // Gap #3 fix — SESSION.3: filter SDK-entrypoint sessions.
        // Binary `vkm`: `qpn=new Set(["sdk-cli","sdk-ts","sdk-py"])`;
        //   `if(!a && qpn.has(n.entrypoint??"")) return C(...),null`
        // Binary log: `"# filtered from /resume: entrypoint="` @ 113414513.
        // `!a` = the CURRENT process is NOT an SDK runtime (see
        // `current_is_sdk_entrypoint` above): SDK sessions are hidden only from
        // a normal CLI picker. The entrypoint field IS a named struct field.
        let entrypoint = first.entrypoint.as_deref().unwrap_or("");
        if !current_is_sdk_entrypoint && matches!(entrypoint, "sdk-cli" | "sdk-ts" | "sdk-py") {
            return Ok(None);
        }
    }

    // Gap #4 fix — SESSION.4: filter `/loop` sessions.
    // Binary `vkm`: `m=r.includes("<command-name>/loop</command-name>")` (where
    // `r` is the first line raw string), then
    //   `if(!a&&n.isLoopSession) return C(...),null`
    // Binary log: `"% filtered from /resume: /loop session"` @ 113414577.
    // Confirmed string: `"<command-name>/loop</command-name>"` @ 113388700.
    // 2.1.212 fix (2.1.211 changelog): the detector no longer tests
    // `messages[0]` blindly — it walks to the FIRST GENUINE user prompt,
    // skipping non-user lines, `isMeta`/`isCompactSummary` lines, and
    // `tool_result` turns, so a compacted / meta-first transcript is no
    // longer mis-hidden (or mis-shown). See [`is_loop_session`]. We test
    // OUTSIDE the `if let Some(first)` block so we don't shadow the
    // first-check path; the session is only reachable here when it has at
    // least one message (the block above `continue`d otherwise).
    if !current_is_sdk_entrypoint && is_loop_session(&loaded.messages_in_order) {
        return Ok(None);
    }

    // Title precedence — 1:1 with claude-code's resolution, which composes
    // `readLiteMetadata` (custom-title field wins over ai-title field;
    // `sessionStorage.ts:4771-4775`) with `getLogDisplayTitle`
    // (`customTitle || summary || firstPrompt`; `utils/log.ts:30`). Folded:
    //   custom-title > ai-title > summary(@ tip leafUuid) > first-user-message.
    // Custom (user rename) ALWAYS wins over an AI title — `logs.ts:69`
    // "User renames (custom-title) always win over AI titles in read
    // preference". `custom_titles`/`ai_titles` are keyed by sessionId; for a
    // resume-picker row that key is the filename stem (`sid`) — equal to the
    // chain tip's sessionId for the normal, non-forked sessions the picker
    // lists. The `summary` is keyed by the chain TIP's uuid (its `leafUuid`),
    // matching TS `summaries.get(leafMessage.uuid)` (`sessionStorage.ts:3009`).
    // The first-three sources are stored verbatim (only normalized via
    // `truncate_title`); the first-message fallback runs the full
    // `extract_title` transforms. Its `'(session)'` sentinel identifies the
    // empty case; the picker replaces that sentinel with the UUID prefix below.
    let canonical_sid = uuid.to_string();
    let sid = stem.as_str();
    // claude `getLogDisplayTitle` (`gBe`) leads with the session's `agentName`
    // — for an agent-owned session the picker row shows the agent's name above
    // any custom/ai title (`agentName || customTitle || aiTitle || summary ||
    // …`). `agent_names` is keyed by `sessionId` (reader.rs), = the stem `sid`.
    // (The remaining `gBe` tail — `<tick>` → "Autonomous session", the
    // `sessionId.slice(0,8)` empty fallback, and the `dln` wrapped-tag-pair
    // strip — is deferred; it is niche to the picker and the firstPrompt
    // sub-logic is intricate. The port keeps `extract_title`'s first-message
    // path; an empty first-prompt fallback is replaced below with Claude's
    // `sessionId.slice(0, 8)` picker label.)
    let tip = find_tip(&loaded, &canonical_sid);
    let mut title = loaded
        .agent_names
        .get(sid)
        .or_else(|| loaded.agent_names.get(&canonical_sid))
        .or_else(|| loaded.custom_titles.get(sid))
        .or_else(|| loaded.custom_titles.get(&canonical_sid))
        .or_else(|| loaded.ai_titles.get(sid))
        .or_else(|| loaded.ai_titles.get(&canonical_sid))
        .or_else(|| tip.and_then(|tip| loaded.summaries.get(&tip.uuid)))
        .map_or_else(
            || extract_title(&loaded.messages_in_order),
            |t| truncate_title(t),
        );
    if title == EMPTY_TITLE_FALLBACK {
        title = if has_autonomous_tick_prompt(&loaded.messages_in_order) {
            "Autonomous session".to_string()
        } else {
            sid.chars().take(8).collect()
        };
    }
    let pr_number = loaded
        .pr_numbers
        .get(sid)
        .or_else(|| loaded.pr_numbers.get(&canonical_sid))
        .copied();
    // `OEe`'s match source: `d.customTitle ?? d.aiTitle`. Note this skips
    // `agent_names`, which the DISPLAY title above leads with — an
    // agent-owned session is searchable by the title the user (or the AI)
    // gave it, not by the agent's name.
    let custom_or_ai_title = loaded
        .custom_titles
        .get(sid)
        .or_else(|| loaded.custom_titles.get(&canonical_sid))
        .or_else(|| loaded.ai_titles.get(sid))
        .or_else(|| loaded.ai_titles.get(&canonical_sid))
        .cloned();
    let (resume_model, resume_model_profile) = persisted_model_ref(&loaded, tip);
    let workspace_path = authoritative_cwd.or_else(|| {
        scoped_cwd
            .as_deref()
            .filter(|cwd| Path::new(cwd).is_absolute())
            .filter(|cwd| {
                path.parent()
                    .and_then(Path::file_name)
                    .and_then(|name| name.to_str())
                    .is_some_and(|bucket| {
                        project_dir_name(cwd) == bucket
                            || project_dir_name(&canonicalized_path_string(cwd)) == bucket
                    })
                    || target_cwds.iter().any(|target| {
                        canonicalized_path_string(target) == canonicalized_path_string(cwd)
                    })
            })
            .map(str::to_string)
    });

    Ok(Some(SessionMetadata {
        uuid,
        title,
        custom_or_ai_title,
        modified,
        created,
        // claude-code `messageCount: countVisibleMessages(chain)`
        // (sessionStorage.ts:2509/4665): only user/assistant lines with
        // VISIBLE content count — NOT every chain-participant line. A raw
        // `.len()` over-counts tool_result-only user lines, tool_use-only
        // assistant lines, isMeta lines, and system/attachment lines.
        message_count: count_visible_messages(&loaded.messages_in_order),
        mode,
        path,
        workspace_path,
        pr_number,
        resume_model,
        resume_model_profile,
    }))
}

fn assistant_model(message: &JsonlMessage) -> Option<&str> {
    if message.message_type != "assistant" {
        return None;
    }
    message.message.string_at("/model").filter(|value| {
        !value.is_empty()
            && value.len() <= 256
            && !value.contains('\0')
            && !(value.starts_with('<') && value.ends_with('>'))
    })
}

fn assistant_profile(message: &JsonlMessage) -> Option<&str> {
    if message.message_type != "assistant" {
        return None;
    }
    message
        .extra
        .get_property("modelProfile")
        .and_then(JsonValueView::as_str)
}

/// Recover the same last real assistant model/profile pair used by resume.
/// Synthetic assistant rows never replace the model; an explicit profile
/// field remains last-write-wins, including `null` clearing an older profile.
fn persisted_model_ref(
    loaded: &LoadedTranscript,
    tip: Option<&JsonlMessage>,
) -> (Option<String>, Option<String>) {
    let mut model = None;
    let mut profile = None;
    let mut profile_seen = false;
    let mut seen: HashSet<String> = HashSet::new();
    let preserved = preserved_tail_state(loaded, tip.map(|row| row.session_id.as_str()));
    let reparent = &preserved.parents;
    let mut current = tip;
    let mut fallback = None;
    while let Some(message) = current {
        if !seen.insert(message.uuid.clone()) {
            break;
        }
        if model.is_none() {
            model = assistant_model(message).map(str::to_owned);
        }
        if !profile_seen {
            if let Some(value) = assistant_profile(message) {
                profile = valid_provider_profile(value).then(|| value.to_owned());
                profile_seen = true;
            }
        }
        if model.is_some() && profile_seen {
            break;
        }
        let parent = reparent
            .get(message.uuid.as_str())
            .map(String::as_str)
            .or(message.parent_uuid.as_deref());
        current = match parent {
            Some(parent_uuid) => loaded
                .message(parent_uuid)
                .filter(|parent| !seen.contains(&parent.uuid))
                .or_else(|| {
                    fallback
                        .get_or_insert_with(|| TimestampParentIndex::new(loaded))
                        .nearest(message, &seen)
                }),
            None => None,
        };
    }
    (model, profile)
}

fn valid_provider_profile(value: &str) -> bool {
    if value.is_empty() || value.len() > 64 {
        return false;
    }
    value.bytes().enumerate().all(|(index, byte)| {
        byte.is_ascii_lowercase()
            || byte.is_ascii_digit()
            || (index > 0 && matches!(byte, b'.' | b'_' | b'-'))
    })
}

/// Cheap first-line hide for the resume picker. Matches the first-message
/// filters (sidechain / teamName / daemon / SDK entrypoint) when those flags
/// are already present on line 1. Loop detection uses the first genuine
/// user prompt, which can occur much later in the transcript.
fn first_line_hides_session(line1: &str, current_is_sdk_entrypoint: bool) -> bool {
    if line1.contains("\"isSidechain\":true") || line1.contains("\"isSidechain\": true") {
        return true;
    }
    if extract_json_string_field(line1, "teamName").is_some_and(|s| !s.is_empty()) {
        return true;
    }
    if let Some("daemon" | "daemon-worker") =
        extract_json_string_field(line1, SESSION_KIND_KEY).as_deref()
    {
        return true;
    }
    if !current_is_sdk_entrypoint
        && matches!(
            extract_json_string_field(line1, "entrypoint").as_deref(),
            Some("sdk-cli" | "sdk-ts" | "sdk-py")
        )
    {
        return true;
    }
    false
}

/// Count the VISIBLE messages in a chain — port of `countVisibleMessages`
/// (`sessionStorage.ts:2453-2477`). Only `user`/`assistant` lines with visible
/// content count; `system`/`attachment`/`summary` lines, `isMeta` user lines,
/// `tool_result`-only user lines, and `tool_use`/`thinking`-only assistant lines
/// are excluded.
fn count_visible_messages(messages: &[JsonlMessage]) -> usize {
    messages.iter().filter(|m| is_visible_message(m)).count()
}

fn is_visible_message(m: &JsonlMessage) -> bool {
    let content = m.message.at_pointer("/content");
    match m.message_type.as_str() {
        "user" => {
            // Skip isMeta user lines.
            if m.extra
                .get_property("isMeta")
                .and_then(JsonValueView::as_bool)
                .unwrap_or(false)
            {
                return false;
            }
            has_visible_content(content, /* assistant = */ false)
        }
        "assistant" => has_visible_content(content, /* assistant = */ true),
        // system / attachment / summary / progress → never counted.
        _ => false,
    }
}

/// Whether a message's `content` carries user-visible output. Ports the two
/// claude-code predicates exactly:
///
/// - USER (`JZm`): a non-empty string, OR an array containing any block whose
///   `type` is `text`/`image`/`document` — **by type alone** (a `text` block
///   counts even when its text is empty/whitespace).
/// - ASSISTANT (`XZm`): the content MUST be an array (a bare string is never
///   visible), and that array must contain a `text` block with non-empty
///   trimmed text. `image`/`document` blocks do NOT make an assistant message
///   visible.
///
/// A `tool_result`-only user message and a `tool_use`/`thinking`-only assistant
/// message are NOT visible under either predicate.
fn has_visible_content(content: Option<JsonValueView<'_>>, assistant: bool) -> bool {
    let Some(content) = content else { return false };
    if let Some(s) = content.as_str() {
        // `XZm` requires an array, so a string content is never visible for an
        // assistant message; `JZm` treats a non-empty string as visible.
        return !assistant && !s.trim().is_empty();
    }
    let Some(arr) = content.array_len() else {
        return false;
    };
    (0..arr).any(|index| {
        let Some(block) = content.get_index(index) else {
            return false;
        };
        match block.get_property("type").and_then(JsonValueView::as_str) {
            Some("text") => {
                if assistant {
                    // `XZm`: assistant text block is visible only when non-empty.
                    block
                        .get_property("text")
                        .and_then(JsonValueView::as_str)
                        .is_some_and(|t| !t.trim().is_empty())
                } else {
                    // `JZm`: user text block is visible by TYPE ALONE.
                    true
                }
            }
            // `JZm`: images/documents make a USER message visible; `XZm`
            // (assistant) counts only text blocks.
            Some("image" | "document") => !assistant,
            _ => false,
        }
    })
}

/// Resolve the project dir for `cwd` and return up to `limit` most-recently-modified
/// `.jsonl` files as [`SessionMetadata`] rows, sorted by clamped logical
/// activity time desc (created/birthtime desc on tie).
///
/// Errors:
/// - [`LoaderError::EmptyDirectory`] if the project dir doesn't exist OR contains no `.jsonl`.
/// - [`LoaderError::Io`] on any other I/O failure.
///
/// Each row's `title` is resolved by [`collect_dir`] with claude-code's display
/// precedence — `custom-title` > `ai-title` > `summary` (at the chain tip's
/// `leafUuid`) > first-user-message ([`crate::jsonl::title::extract_title`]) —
/// from the **full** routed JSONL content. A cold scan opens and parses every
/// surviving candidate before sorting (logical chain timestamps are not
/// recoverable from file mtime alone); the bounded revision cache below makes
/// subsequent picker refreshes parse only files whose length or timestamps
/// changed.
///
/// Sub-agent / sidechain transcripts are HIDDEN (SESSION.1): a session is dropped
/// when its first parsed line is an `isSidechain` message or carries a truthy
/// `teamName` field, matching claude-code's `parseSessionInfoFromLite`
/// (listSessionsImpl.ts:88-95), `enrichLog` (sessionStorage.ts:5055-5067), and
/// `filterResumableSessions` (resume picker).
///
/// Locked against `claude-code/src/utils/sessionStorage.ts::loadSameRepoMessageLogs` — except:
/// - claude-code uses a 16-KiB head-only `enrichLogs` scan for the first user message; we
///   open + fully-parse because our `JsonlReader::read_all` is already in hand from M5-07.
///   (The sidechain/teamName decision still reads ONLY the first line, per TS.)
///
/// The default scope is the current directory and its direct session links.
/// Hosts explicitly choose [`SessionDiscoveryScope::Repository`] when the user
/// requests sibling worktrees, or [`SessionDiscoveryScope::All`] for all projects.
pub async fn list_recent_sessions(
    lingxi_home: &Path,
    cwd: &str,
    limit: usize,
    fs: Arc<dyn FileSystem>,
) -> Result<Vec<SessionMetadata>, LoaderError> {
    list_recent_sessions_in_scope(lingxi_home, cwd, SessionDiscoveryScope::Current, limit, fs).await
}

/// Enumerate resumable sessions in an explicit picker scope. Repository's
/// count applies per alias/orphan bucket, without capping the repository union.
/// Current count zero is unbounded unless direct aliases trigger a merged
/// final slice, matching the native selector's count truthiness rules.
pub async fn list_recent_sessions_in_scope(
    lingxi_home: &Path,
    cwd: &str,
    scope: SessionDiscoveryScope,
    limit: usize,
    fs: Arc<dyn FileSystem>,
) -> Result<Vec<SessionMetadata>, LoaderError> {
    Ok(
        list_recent_sessions_in_scope_with_diagnostics(lingxi_home, cwd, scope, limit, fs)
            .await?
            .sessions,
    )
}

/// Filter already-loaded rows by session title — port of
/// `searchSessionsByCustomTitle` (`OEe`, 2.1.220 @237903684):
///
/// ```js
/// let a = e.toLowerCase().trim(),
///     l = s.filter((d) => {
///       let p = (d.customTitle ?? d.aiTitle)?.toLowerCase().trim();
///       if (!p) return !1;
///       return n ? p === a : p.includes(a)
///     });
/// // …dedup by session id keeping the newest `modified`, sort modified DESC, slice(limit)
/// ```
///
/// Both sides are lowercased AND trimmed before comparing, so a query with
/// stray whitespace or different casing still matches. Rows with neither title
/// kind are skipped rather than treated as an empty string — otherwise an empty
/// query would "match" every untitled session.
///
/// `exact` selects equality over substring. `--resume` passes `true`; the
/// `/resume` argument-completer passes `false` with a limit of 10.
///
/// The oracle's dedup-by-session-id step is a no-op here and is intentionally
/// not reproduced: it exists because its `logs` can hold several entries per
/// session, whereas [`collect_dir`] emits exactly one row per transcript FILE,
/// keyed by the uuid filename stem. Sorting is still applied — callers depend
/// on newest-first for the disambiguation listing.
#[must_use]
pub fn search_sessions_by_custom_title(
    sessions: Vec<SessionMetadata>,
    query: &str,
    exact: bool,
    limit: Option<usize>,
) -> Vec<SessionMetadata> {
    let needle = query.to_lowercase();
    let needle = needle.trim();
    let mut matched: Vec<SessionMetadata> = sessions
        .into_iter()
        .filter(|row| {
            let Some(title) = row.custom_or_ai_title.as_deref() else {
                return false;
            };
            let title = title.to_lowercase();
            let title = title.trim();
            if title.is_empty() {
                return false;
            }
            if exact {
                title == needle
            } else {
                title.contains(needle)
            }
        })
        .collect();
    matched.sort_by_key(|item| std::cmp::Reverse(item.modified));
    if let Some(limit) = limit {
        matched.truncate(limit);
    }
    matched
}

/// Enumerate resumable sessions while retaining a count of corrupt or
/// unreadable candidate files that were skipped. Readable sessions are never
/// discarded because a sibling transcript is damaged. If every candidate is
/// damaged, the function returns [`LoaderError::Io`] so callers can surface a
/// recoverable catalog error instead of a misleading empty state.
pub async fn list_recent_sessions_with_diagnostics(
    lingxi_home: &Path,
    cwd: &str,
    limit: usize,
    fs: Arc<dyn FileSystem>,
) -> Result<SessionCatalog, LoaderError> {
    list_recent_sessions_in_scope_with_diagnostics(
        lingxi_home,
        cwd,
        SessionDiscoveryScope::Current,
        limit,
        fs,
    )
    .await
}

/// [`list_recent_sessions_in_scope`] with unreadable-file diagnostics.
pub async fn list_recent_sessions_in_scope_with_diagnostics(
    lingxi_home: &Path,
    cwd: &str,
    scope: SessionDiscoveryScope,
    limit: usize,
    fs: Arc<dyn FileSystem>,
) -> Result<SessionCatalog, LoaderError> {
    let worktree_paths = if scope == SessionDiscoveryScope::Repository {
        git_worktree_paths(cwd).await
    } else {
        Vec::new()
    };
    list_recent_sessions_in_scope_with_worktrees(
        lingxi_home,
        cwd,
        scope,
        limit,
        fs,
        &worktree_paths,
    )
    .await
}

/// Enumerate using worktree roots resolved in the host's execution environment.
/// Mobile supplies Linux guest roots instead of running a native Git process.
pub async fn list_recent_sessions_in_scope_with_worktrees(
    lingxi_home: &Path,
    cwd: &str,
    scope: SessionDiscoveryScope,
    limit: usize,
    fs: Arc<dyn FileSystem>,
    worktree_paths: &[String],
) -> Result<SessionCatalog, LoaderError> {
    list_recent_sessions_inner_with_diagnostics(
        lingxi_home,
        cwd,
        scope,
        limit,
        &fs,
        worktree_paths,
        None,
        None,
    )
    .await
}

/// List one fixed mode, applying the limit only after the entire scope has
/// been discovered and filtered. `None` keeps the ordinary catalog behavior.
pub async fn list_recent_sessions_in_scope_with_mode(
    lingxi_home: &Path,
    cwd: &str,
    scope: SessionDiscoveryScope,
    limit: usize,
    fs: Arc<dyn FileSystem>,
    mode: Option<SessionMode>,
) -> Result<SessionCatalog, LoaderError> {
    let worktrees = if scope == SessionDiscoveryScope::Repository {
        git_worktree_paths(cwd).await
    } else {
        Vec::new()
    };
    list_recent_sessions_in_scope_with_worktrees_and_mode(
        lingxi_home,
        cwd,
        scope,
        limit,
        fs,
        &worktrees,
        mode,
    )
    .await
}

/// Mode-aware catalog for hosts which resolve worktree roots themselves.
pub async fn list_recent_sessions_in_scope_with_worktrees_and_mode(
    lingxi_home: &Path,
    cwd: &str,
    scope: SessionDiscoveryScope,
    limit: usize,
    fs: Arc<dyn FileSystem>,
    worktree_paths: &[String],
    mode: Option<SessionMode>,
) -> Result<SessionCatalog, LoaderError> {
    let Some(mode) = mode else {
        return list_recent_sessions_in_scope_with_worktrees(
            lingxi_home,
            cwd,
            scope,
            limit,
            fs,
            worktree_paths,
        )
        .await;
    };
    let mut catalog = list_recent_sessions_inner_with_diagnostics(
        lingxi_home,
        cwd,
        scope,
        usize::MAX,
        &fs,
        worktree_paths,
        None,
        Some(mode),
    )
    .await?;
    if limit > 0 {
        catalog.sessions.truncate(limit);
    }
    Ok(catalog)
}

/// [`list_recent_sessions_with_diagnostics`] narrowed to one session: the
/// full catalog's answer with every other row removed.
///
/// Candidates are collected exactly as for the current-directory catalog (same
/// direct aliases and filters), but only this session's
/// transcript is parsed. A host that needs one row before opening a session
/// therefore no longer waits for every transcript in the project, which took
/// most of a second once one of them reached tens of megabytes. Only when the
/// session has no row does the full catalog run: whether that is an empty
/// answer or an error depends on the other transcripts. `skipped_files`
/// counts the files this lookup itself skipped.
pub async fn find_session_with_diagnostics(
    lingxi_home: &Path,
    cwd: &str,
    session_id: Uuid,
    fs: Arc<dyn FileSystem>,
) -> Result<SessionCatalog, LoaderError> {
    find_session_in_scope_with_diagnostics(
        lingxi_home,
        cwd,
        SessionDiscoveryScope::Current,
        session_id,
        fs,
    )
    .await
}

/// Find one catalog row using the same explicit directory scope as a picker.
pub async fn find_session_in_scope_with_diagnostics(
    lingxi_home: &Path,
    cwd: &str,
    scope: SessionDiscoveryScope,
    session_id: Uuid,
    fs: Arc<dyn FileSystem>,
) -> Result<SessionCatalog, LoaderError> {
    let worktree_paths = if scope == SessionDiscoveryScope::Repository {
        git_worktree_paths(cwd).await
    } else {
        Vec::new()
    };
    find_session_inner(lingxi_home, cwd, scope, session_id, &fs, &worktree_paths).await
}

/// Metadata and empty-anchor status from one pinned exact transcript source.
pub struct DescribedSessionSource {
    pub metadata: SessionMetadata,
    pub empty_session: bool,
}

/// Describe the selected source without resolving its UUID to another file.
/// The source must remain inside the trusted projects root and the requested
/// discovery scope, with its fixed identity and workspace checked against the
/// same captured bytes used to construct the row.
pub async fn describe_session_source(
    home: &Path,
    cwd: &str,
    scope: SessionDiscoveryScope,
    source: &Path,
    session_id: Uuid,
) -> Result<DescribedSessionSource, LoaderError> {
    describe_session_source_inner(home, cwd, scope, source, session_id, || {}).await
}

async fn describe_session_source_inner<F: FnOnce()>(
    home: &Path,
    cwd: &str,
    scope: SessionDiscoveryScope,
    source: &Path,
    session_id: Uuid,
    after_read: F,
) -> Result<DescribedSessionSource, LoaderError> {
    use crate::jsonl::writer::TranscriptFileAuthority;
    use lingxi_core::host::rooted_fs;
    use std::io::Read;

    let missing = || LoaderError::SessionNotFound {
        arg: session_id.to_string(),
    };
    let io_error = |error: String| LoaderError::Io {
        arg: source.display().to_string(),
        source: std::io::Error::other(error),
    };
    if !home.is_absolute() || !source.is_absolute() {
        return Err(missing());
    }
    let canonical_home =
        std::fs::canonicalize(home).map_err(|error| io_error(error.to_string()))?;
    let relative = source
        .strip_prefix(home)
        .or_else(|_| source.strip_prefix(&canonical_home))
        .map_err(|_| missing())?
        .to_path_buf();
    let mut components = relative.components();
    let (
        Some(std::path::Component::Normal(projects)),
        Some(std::path::Component::Normal(_bucket)),
        Some(std::path::Component::Normal(_file)),
        None,
    ) = (
        components.next(),
        components.next(),
        components.next(),
        components.next(),
    )
    else {
        return Err(missing());
    };
    if projects != "projects"
        || source.extension().and_then(|s| s.to_str()) != Some("jsonl")
        || source
            .file_stem()
            .and_then(|s| s.to_str())
            .and_then(|s| Uuid::parse_str(s).ok())
            != Some(session_id)
    {
        return Err(missing());
    }

    let worktrees = if scope == SessionDiscoveryScope::Repository {
        git_worktree_paths(cwd).await
    } else {
        Vec::new()
    };
    let dirs = discover_session_directories(home, cwd, scope, &worktrees, usize::MAX).await?;
    // Catalog candidates can spell the same trusted home through its alias or
    // canonical root. Compare relative components without resolving buckets.
    let relative_to_home = |path: &Path| {
        path.strip_prefix(home)
            .or_else(|_| path.strip_prefix(&canonical_home))
            .ok()
            .map(Path::to_path_buf)
    };
    let source_parent = relative.parent().ok_or_else(missing)?;
    let ordinary = dirs
        .project_dirs
        .iter()
        .any(|path| relative_to_home(path).as_deref() == Some(source_parent));
    let unfiltered = dirs
        .unfiltered_dirs
        .iter()
        .any(|path| relative_to_home(path).as_deref() == Some(source_parent));
    let aliases: Vec<&Path> = dirs
        .cwd_aliases
        .iter()
        .filter_map(|(path, alias_cwd)| {
            (relative_to_home(path).as_deref() == Some(relative.as_path()))
                .then_some(alias_cwd.as_path())
        })
        .collect();
    if !ordinary && aliases.is_empty() {
        return Err(missing());
    }

    let root =
        rooted_fs::root_identity(&canonical_home).map_err(|error| io_error(error.to_string()))?;
    let mut file = rooted_fs::open_read_file_pinned(&canonical_home, &relative, Some(&root))
        .map_err(|error| io_error(error.to_string()))?;
    rooted_fs::validate_open_file_single_link(&file)
        .map_err(|error| io_error(error.to_string()))?;
    let identity =
        rooted_fs::opened_file_identity(&file).map_err(|error| io_error(error.to_string()))?;
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)
        .map_err(|error| io_error(error.to_string()))?;
    let authority = TranscriptFileAuthority::from_capture(canonical_home, relative, root, identity)
        .map_err(|error| io_error(error.to_string()))?;
    after_read();
    // A tool can inspect its own source while the writer is appending another
    // row. Refresh only an append of this pinned inode, then derive identity,
    // mode and workspace from the refreshed bytes. Never resolve the UUID to
    // another file or carry authority across a rewrite or replacement.
    for _ in 0..3 {
        let current = authority
            .read_checked()
            .map_err(|error| io_error(error.to_string()))?;
        if !current.starts_with(&bytes) {
            return Err(io_error("session source changed during capture".into()));
        }
        bytes = current;
        let metadata = file
            .metadata()
            .map_err(|error| io_error(error.to_string()))?;
        let content = String::from_utf8(bytes).map_err(|error| io_error(error.to_string()))?;
        let loaded = route_lines(&content);
        let mode = validated_captured_session_mode(source, session_id, &content, &loaded)?;
        if loaded.malformed_line_count != 0 {
            return Err(io_error("session source contains malformed rows".into()));
        }
        let workspace = transcript_workspace_path(source, &loaded);
        let in_ordinary_scope = ordinary
            && (unfiltered
                || scope == SessionDiscoveryScope::All
                || transcript_matches_target_dirs(workspace.as_deref(), &dirs.target_cwds));
        if !in_ordinary_scope
            && !workspace.as_deref().is_some_and(|recorded| {
                let recorded = normalized_directory_path(Path::new(recorded));
                aliases
                    .iter()
                    .any(|alias_cwd| normalized_directory_path(alias_cwd) == recorded)
            })
        {
            return Err(missing());
        }
        let empty_session = loaded.messages_in_order.is_empty()
            && loaded
                .mobile_empty_sessions
                .contains(&session_id.to_string());
        if empty_session
            && crate::jsonl::validated_empty_draft_cwd(&content, &session_id.to_string()).is_none()
        {
            return Err(io_error("invalid empty session anchor".into()));
        }
        let modified = metadata.modified().unwrap_or(SystemTime::UNIX_EPOCH);
        let candidate = CatalogCandidate {
            uuid: session_id,
            path: source.to_path_buf(),
            stem: source
                .file_stem()
                .and_then(|s| s.to_str())
                .ok_or_else(missing)?
                .to_string(),
            file_modified: modified,
            file_created: metadata.created().unwrap_or(modified),
            cache_revision: None,
            alias_capture: None,
        };
        let current_is_sdk_entrypoint = sdk_entrypoint();
        let mut skipped = 0;
        let mut scoped_cwd = scoped_cwd_from_source(&content);
        let row = enrich_candidate_from_loaded(
            candidate,
            mode,
            loaded,
            current_is_sdk_entrypoint,
            &[],
            &mut scoped_cwd,
            &mut skipped,
        )?
        .ok_or(LoaderError::EmptyDirectory)?;
        let current = authority
            .read_checked()
            .map_err(|error| io_error(error.to_string()))?;
        if current != content.as_bytes() {
            if !current.starts_with(content.as_bytes()) {
                return Err(io_error("session source changed during description".into()));
            }
            bytes = current;
            continue;
        }
        return Ok(DescribedSessionSource {
            metadata: row,
            empty_session,
        });
    }
    Err(io_error("session source is still being saved".into()))
}

/// Resolve an exact UUID once, then enrich only that selected transcript. This
/// keeps a launch hint and its source path on the same discovery decision.
pub async fn find_session_exact_with_diagnostics(
    lingxi_home: &Path,
    cwd: &str,
    session_id: Uuid,
    fs: Arc<dyn FileSystem>,
) -> Result<SessionCatalog, LoaderError> {
    find_session_exact_raw_with_diagnostics(lingxi_home, cwd, &session_id.to_string(), fs).await
}

/// Exact catalog lookup that preserves the raw UUID filename's case.
pub async fn find_session_exact_raw_with_diagnostics(
    lingxi_home: &Path,
    cwd: &str,
    raw_session_id: &str,
    fs: Arc<dyn FileSystem>,
) -> Result<SessionCatalog, LoaderError> {
    let path = resolve_session_path_raw(lingxi_home, cwd, raw_session_id).await?;
    let session_id = Uuid::parse_str(raw_session_id).map_err(|_| LoaderError::SessionNotFound {
        arg: raw_session_id.to_string(),
    })?;
    let metadata = tokio::fs::metadata(&path)
        .await
        .map_err(|source| LoaderError::Io {
            arg: path.display().to_string(),
            source,
        })?;
    let modified = metadata.modified().unwrap_or(SystemTime::UNIX_EPOCH);
    let candidate = CatalogCandidate {
        uuid: session_id,
        stem: raw_session_id.to_string(),
        path: path.clone(),
        file_modified: modified,
        file_created: metadata.created().unwrap_or(modified),
        cache_revision: None,
        alias_capture: None,
    };
    let current_is_sdk_entrypoint = sdk_entrypoint();
    let mut skipped_files = 0;
    let sessions = enrich_candidates(
        vec![candidate],
        &fs,
        current_is_sdk_entrypoint,
        &[],
        &[],
        None,
        &mut skipped_files,
    )
    .await?;
    if sessions.is_empty() && skipped_files > 0 {
        return Err(LoaderError::Io {
            arg: path.display().to_string(),
            source: std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "session transcript is unreadable",
            ),
        });
    }
    Ok(SessionCatalog {
        sessions,
        skipped_files,
    })
}

async fn find_session_inner(
    lingxi_home: &Path,
    cwd: &str,
    scope: SessionDiscoveryScope,
    session_id: Uuid,
    fs: &Arc<dyn FileSystem>,
    worktree_paths: &[String],
) -> Result<SessionCatalog, LoaderError> {
    if let Ok(found) = list_recent_sessions_inner_with_diagnostics(
        lingxi_home,
        cwd,
        scope,
        1,
        fs,
        worktree_paths,
        Some(session_id),
        None,
    )
    .await
    {
        // Its row exists, so the full catalog succeeds and lists this row.
        return Ok(found);
    }
    let mut catalog = list_recent_sessions_inner_with_diagnostics(
        lingxi_home,
        cwd,
        scope,
        usize::MAX,
        fs,
        worktree_paths,
        None,
        None,
    )
    .await?;
    catalog.sessions.retain(|row| row.uuid == session_id);
    Ok(catalog)
}

/// Explicit-scope core with injectable worktree paths for deterministic tests.
#[cfg(test)]
async fn list_recent_sessions_inner(
    lingxi_home: &Path,
    cwd: &str,
    scope: SessionDiscoveryScope,
    limit: usize,
    fs: &Arc<dyn FileSystem>,
    worktree_paths: &[String],
) -> Result<Vec<SessionMetadata>, LoaderError> {
    Ok(list_recent_sessions_inner_with_diagnostics(
        lingxi_home,
        cwd,
        scope,
        limit,
        fs,
        worktree_paths,
        None,
        None,
    )
    .await?
    .sessions)
}

async fn list_recent_sessions_inner_with_diagnostics(
    lingxi_home: &Path,
    cwd: &str,
    scope: SessionDiscoveryScope,
    limit: usize,
    fs: &Arc<dyn FileSystem>,
    worktree_paths: &[String],
    only_session: Option<Uuid>,
    mode: Option<SessionMode>,
) -> Result<SessionCatalog, LoaderError> {
    let mut candidates: Vec<CatalogCandidate> = Vec::new();
    let mut skipped_files = 0;
    let DiscoveryDirectories {
        project_dirs,
        cwd_aliases,
        target_cwds,
        unfiltered_dirs,
        limited_dirs,
        has_aliases,
        verify_scope_before_dedup,
    } = discover_session_directories(lingxi_home, cwd, scope, worktree_paths, limit).await?;
    let cache_identity = fs.cache_identity();
    for project_dir in project_dirs {
        let collected = collect_dir(
            &project_dir,
            only_session,
            fs,
            cache_identity.is_some(),
            &mut candidates,
            &mut skipped_files,
        )
        .await;
        if let Err(error) = collected {
            if project_dir == project_dir_for_cwd(lingxi_home, cwd) {
                return Err(error);
            }
            // Direct aliases are best-effort storage references. A removed,
            // inaccessible, or malformed linked path must not poison the
            // current directory's readable catalog (native RDt returns []).
            tracing::debug!(path = %project_dir.display(), %error, "linked session directory unavailable");
        }
    }
    let ordinary_paths: HashSet<PathBuf> = candidates
        .iter()
        .map(|candidate| candidate.path.clone())
        .collect();
    collect_cwd_aliases(&cwd_aliases, fs, &mut candidates, only_session).await;
    let dedup_after_filter = mode.is_some() || verify_scope_before_dedup;
    let candidates = if dedup_after_filter {
        // A newer copy in a different mode or a possibly foreign bucket
        // must not shadow a same-UUID source that actually belongs here.
        candidates.sort_by(|left, right| {
            right
                .file_modified
                .cmp(&left.file_modified)
                .then_with(|| right.file_created.cmp(&left.file_created))
        });
        candidates
    } else {
        deduplicate_catalog_candidates(candidates)
    };
    let current_is_sdk_entrypoint = sdk_entrypoint();
    let mut rows = enrich_candidates(
        candidates,
        fs,
        current_is_sdk_entrypoint,
        &target_cwds,
        &unfiltered_dirs,
        cache_identity.as_ref(),
        &mut skipped_files,
    )
    .await?;
    // Source refresh can overlap a later `/cd`. The final catalog row must
    // still name the alias destination validated from its current capture.
    retain_current_cwd_alias_rows(&mut rows, &ordinary_paths, &cwd_aliases);
    let had_rows = !rows.is_empty();
    if let Some(mode) = mode {
        rows.retain(|row| row.mode == mode);
    }
    if dedup_after_filter {
        let mut stems = HashSet::new();
        rows.retain(|row| {
            row.path
                .file_stem()
                .is_some_and(|stem| stems.insert(stem.to_os_string()))
        });
    }
    if rows.is_empty() {
        if mode.is_some() && had_rows {
            return Ok(SessionCatalog {
                sessions: rows,
                skipped_files,
            });
        }
        if skipped_files > 0 {
            return Err(LoaderError::Io {
                arg: project_dir_for_cwd(lingxi_home, cwd).display().to_string(),
                source: std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "session catalog contains no recoverable transcripts",
                ),
            });
        }
        return Err(LoaderError::EmptyDirectory);
    }

    rows.sort();
    // The stable catalog order also ranks rows within each limited bucket.
    // Other repository buckets, including the current checkout, stay unbounded.
    if scope == SessionDiscoveryScope::Repository && limit > 0 && !limited_dirs.is_empty() {
        let mut remaining: HashMap<_, _> =
            limited_dirs.into_iter().map(|dir| (dir, limit)).collect();
        rows.retain(|row| {
            let Some(quota) = row.path.parent().and_then(|dir| remaining.get_mut(dir)) else {
                return true;
            };
            if *quota == 0 {
                return false;
            }
            *quota -= 1;
            true
        });
    }
    if scope == SessionDiscoveryScope::All
        || (scope == SessionDiscoveryScope::Current && (limit > 0 || has_aliases))
    {
        rows.truncate(limit);
    }
    Ok(SessionCatalog {
        sessions: rows,
        skipped_files,
    })
}

/// Load a session by UUID and return the MAIN-THREAD conversation chain
/// (root → tip, in walk order) reconstructed by a tolerant, branch-aware DAG
/// walk over the transcript's `parentUuid` graph.
///
/// REAL-TRANSCRIPT TOLERANCE (replaces the old strict linear-chain check): a
/// genuine `claude-code` `.jsonl` is a DAG, not a file-ordered linked list —
/// it interleaves metadata lines, may carry a LEADING `summary` line, splices
/// `attachment`/`system` entries between turns, and can contain forked /
/// sidechain branches with their own leaves and (for forks) a different root
/// `sessionId`. The old `validate_chain` (msg[0].parent==None; strict
/// file-order parent links; all `session_id` equal) rejected all of these. We
/// now mirror `claude-code`'s `loadMessagesFromJsonlPath`
/// (`conversationRecovery.ts:416`): route the file
/// ([`crate::jsonl::reader::JsonlReader::read_routed`]), pick the newest non-sidechain
/// user/assistant leaf as the tip, and walk `tip → root` via `parentUuid`
/// ([`build_conversation_chain`]). The leaf supplies the session id, so forked
/// sessions (whose root row keeps the SOURCE session's id) load cleanly.
///
/// Returns the main thread only; sidechain branches are ignored. The
/// `parentUuid` walk is cycle-guarded and uses Native's same-sidechain,
/// nearest-preceding-row fallback for a missing/repeated parent within 5 s;
/// it does not error or rewrite persisted links.
///
/// Errors:
/// - [`LoaderError::SessionNotFound`] if the file doesn't exist.
/// - [`LoaderError::EmptyDirectory`] if the file has NO chain-participant
///   lines at all (nothing resumable) — surfaced via the same "nothing to
///   resume" channel callers already handle.
/// - [`LoaderError::Io`] on disk read failure.
///
/// The strict `ChainBroken` / `SessionIdMismatch` variants are RETAINED on
/// [`LoaderError`] (other code matches their `Display`) but are no longer
/// produced from this load path; structural anomalies are downgraded to a
/// `tracing::warn` + a best-effort partial chain.
pub async fn load_session(
    lingxi_home: &Path,
    cwd: &str,
    session_id: Uuid,
    fs: Arc<dyn FileSystem>,
) -> Result<Vec<JsonlMessage>, LoaderError> {
    let (_, _, loaded) = load_routed_session_with_source(lingxi_home, cwd, session_id, fs).await?;
    let (chain, _) = build_conversation_chain(&loaded, &session_id.to_string());
    if chain.is_empty() {
        return Err(LoaderError::EmptyDirectory);
    }
    Ok(chain)
}

/// Load every transcript entry in file order, including attachment records
/// that are intentionally omitted from the resumable main-message chain.
/// Consumers that implement persistence protocols (for example deferred-hook
/// replay) need these records even when the current conversation tip is an
/// assistant line whose child attachment is not itself a leaf.
pub async fn load_session_entries(
    lingxi_home: &Path,
    cwd: &str,
    session_id: Uuid,
    fs: Arc<dyn FileSystem>,
) -> Result<Vec<JsonlMessage>, LoaderError> {
    let (_, _, loaded) = load_routed_session_with_source(lingxi_home, cwd, session_id, fs).await?;
    if loaded.messages_in_order.is_empty() {
        return Err(LoaderError::EmptyDirectory);
    }
    Ok(loaded.messages_in_order)
}

async fn load_session_entries_from_path(
    path: PathBuf,
    arg: String,
    fs: Arc<dyn FileSystem>,
) -> Result<Vec<JsonlMessage>, LoaderError> {
    let loaded = read_routed_session(path, arg, fs).await?;
    if loaded.messages_in_order.is_empty() {
        return Err(LoaderError::EmptyDirectory);
    }
    Ok(loaded.messages_in_order)
}

/// Route one session transcript: [`LoaderError::SessionNotFound`] when the
/// file is missing, [`LoaderError::Io`] when it cannot be read.
async fn read_routed_session(
    path: PathBuf,
    arg: String,
    fs: Arc<dyn FileSystem>,
) -> Result<LoadedTranscript, LoaderError> {
    match tokio::fs::metadata(&path).await {
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Err(LoaderError::SessionNotFound { arg });
        }
        Err(source) => {
            return Err(LoaderError::Io {
                arg: path.display().to_string(),
                source,
            });
        }
    }
    let content = fs
        .read_file(path.to_str().expect("UTF-8 transcript path"), None, None)
        .await
        .map_err(|error| LoaderError::Io {
            arg: path.display().to_string(),
            source: std::io::Error::other(error.to_string()),
        })?
        .content;
    validate_fixed_session_mode(&content, &arg, &path)?;
    let loaded = route_lines(&content);
    if !native_exact_preserved_valid_for(&loaded, &arg) {
        return Err(LoaderError::Io {
            arg,
            source: std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "invalid native preserved compaction members",
            ),
        });
    }
    Ok(loaded)
}

/// Load a UUID using the legacy repository union's logical-activity selection.
///
/// Duplicate transcripts are compared after clamping their message timestamps
/// to file mtime. Native picker rows instead select by physical mtime before
/// enrichment; open their exact source with
/// [`load_routed_session_from_path_with_source`] rather than resolving again.
/// When no scoped copy exists, only one usable global transcript can be selected.
pub async fn load_session_across_worktrees(
    lingxi_home: &Path,
    cwd: &str,
    session_id: Uuid,
    fs: Arc<dyn FileSystem>,
) -> Result<Vec<JsonlMessage>, LoaderError> {
    let path = resolve_session_path_across_worktrees(lingxi_home, cwd, session_id).await?;
    load_session_from_path(path, session_id.to_string(), fs).await
}

/// Load every routed transcript entry for a session selected from the same
/// worktree-aware corpus as [`load_session_across_worktrees`]. Unlike the
/// resumable chain, this includes attachment records used by resume protocols
/// such as deferred-hook replay.
pub async fn load_session_entries_across_worktrees(
    lingxi_home: &Path,
    cwd: &str,
    session_id: Uuid,
    fs: Arc<dyn FileSystem>,
) -> Result<Vec<JsonlMessage>, LoaderError> {
    let path = resolve_session_path_across_worktrees(lingxi_home, cwd, session_id).await?;
    load_session_entries_from_path(path, session_id.to_string(), fs).await
}

/// Route the transcript the legacy logical-activity union selects, once.
///
/// [`load_session_across_worktrees`], [`load_session_entries_across_worktrees`]
/// and [`read_agent_resume_state`] each select and read that file again; a
/// resume that needs all three derives them from this one read, which also
/// keeps them on one revision of the file. A missing file is
/// [`LoaderError::SessionNotFound`]; callers apply their own emptiness check.
pub async fn load_routed_session_across_worktrees(
    lingxi_home: &Path,
    cwd: &str,
    session_id: Uuid,
    fs: Arc<dyn FileSystem>,
) -> Result<LoadedTranscript, LoaderError> {
    Ok(
        load_routed_session_across_worktrees_with_path(lingxi_home, cwd, session_id, fs)
            .await?
            .1,
    )
}

/// Resolve once and return both the selected source path and its routed
/// transcript, so a resume cannot lose the authoritative storage directory.
pub async fn load_routed_session_across_worktrees_with_path(
    lingxi_home: &Path,
    cwd: &str,
    session_id: Uuid,
    fs: Arc<dyn FileSystem>,
) -> Result<(PathBuf, LoadedTranscript), LoaderError> {
    let path = resolve_session_path_across_worktrees(lingxi_home, cwd, session_id).await?;
    let loaded = read_routed_session(path.clone(), session_id.to_string(), fs).await?;
    Ok((path, loaded))
}

/// CLI flag UUID resume with its authoritative source path, preferring a usable
/// current-directory copy. Picker rows use their selected source path through
/// [`load_routed_session_from_path_with_source`].
pub async fn load_routed_session_with_path(
    lingxi_home: &Path,
    cwd: &str,
    session_id: Uuid,
    fs: Arc<dyn FileSystem>,
) -> Result<(PathBuf, LoadedTranscript), LoaderError> {
    let (path, _, loaded) =
        load_routed_session_with_source(lingxi_home, cwd, session_id, fs).await?;
    Ok((path, loaded))
}

/// Capture raw source and routed state from one filesystem read. Resume callers
/// use the same snapshot for history, metadata hydration and source identity.
pub async fn load_routed_session_with_source(
    lingxi_home: &Path,
    cwd: &str,
    session_id: Uuid,
    fs: Arc<dyn FileSystem>,
) -> Result<(PathBuf, String, LoadedTranscript), LoaderError> {
    let raw_id = session_id.to_string();
    resolve_cli_transcript_source(
        lingxi_home,
        cwd,
        &raw_id,
        Some(&fs),
        git_worktree_paths(cwd),
    )
    .await?
    .ok_or(LoaderError::SessionNotFound { arg: raw_id })
}

/// Open the source selected by a picker without resolving its UUID again.
/// Filename identity is checked before the single source read; history and
/// metadata are then routed from the same captured revision. Fork ancestors
/// may retain a different sessionId, as in native full transcript recovery.
pub async fn load_routed_session_from_path_with_source(
    path: &Path,
    expected_id: Uuid,
    fs: Arc<dyn FileSystem>,
) -> Result<(PathBuf, String, LoadedTranscript), LoaderError> {
    let content = fs
        .read_file(path.to_str().expect("UTF-8 transcript path"), None, None)
        .await
        .map_err(|error| LoaderError::Io {
            arg: path.display().to_string(),
            source: std::io::Error::other(error.to_string()),
        })?
        .content;
    let loaded = route_captured_session_source(path, expected_id, &content)?;
    Ok((path.to_path_buf(), content, loaded))
}

/// Route and validate an already captured source without reading a mutable
/// file again.
pub fn route_captured_session_source(
    path: &Path,
    expected_id: Uuid,
    content: &str,
) -> Result<LoadedTranscript, LoaderError> {
    let loaded = route_lines(content);
    validate_captured_session_source(path, expected_id, content, &loaded)?;
    Ok(loaded)
}

/// Validate a routed snapshot against the exact captured source it came from.
/// Callers reusing a previous parse must establish byte equality before using
/// this entry point; it deliberately does not parse or read the source again.
pub fn validate_captured_session_source(
    path: &Path,
    expected_id: Uuid,
    content: &str,
    loaded: &LoadedTranscript,
) -> Result<(), LoaderError> {
    validated_captured_session_mode(path, expected_id, content, loaded).map(|_| ())
}

fn validated_captured_session_mode(
    path: &Path,
    expected_id: Uuid,
    content: &str,
    loaded: &LoadedTranscript,
) -> Result<SessionMode, LoaderError> {
    let stem = path
        .file_stem()
        .and_then(|stem| stem.to_str())
        .filter(|stem| crate::jsonl::validate_uuid(stem));
    if path.extension().and_then(|extension| extension.to_str()) != Some("jsonl")
        || stem.and_then(|stem| Uuid::parse_str(stem).ok()) != Some(expected_id)
    {
        return Err(LoaderError::SessionNotFound {
            arg: expected_id.to_string(),
        });
    }
    let session_id = expected_id.to_string();
    let mode = validate_fixed_session_mode(content, &session_id, path)?;
    if !native_exact_preserved_valid_for(loaded, &session_id) {
        return Err(LoaderError::Io {
            arg: path.display().to_string(),
            source: std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "invalid native preserved compaction members",
            ),
        });
    }
    if loaded.messages_in_order.is_empty() && !loaded.mobile_empty_sessions.contains(&session_id) {
        return Err(LoaderError::EmptyDirectory);
    }
    Ok(mode)
}

fn validate_fixed_session_mode(
    content: &str,
    session_id: &str,
    path: &Path,
) -> Result<SessionMode, LoaderError> {
    crate::jsonl::JsonlWriter::fixed_session_mode_from_source(content, session_id).map_err(
        |error| LoaderError::Io {
            arg: path.display().to_string(),
            source: std::io::Error::new(std::io::ErrorKind::InvalidData, error),
        },
    )
}

/// Resolve CLI `--resume UUID` through native FIe: current full transcript,
/// repository full transcripts, then the unique global raw-message candidate.
/// Picker aliases are selected by scoped catalog rows and source-path loading.
pub async fn resolve_session_path(
    lingxi_home: &Path,
    cwd: &str,
    session_id: Uuid,
) -> Result<PathBuf, LoaderError> {
    resolve_session_path_raw(lingxi_home, cwd, &session_id.to_string()).await
}

/// Raw CLI UUID lookup preserves filename case. This is FIe's ordinary resume
/// selector, not resolveJobTranscript's raw-message probe or a picker lookup.
pub async fn resolve_session_path_raw(
    lingxi_home: &Path,
    cwd: &str,
    session_id: &str,
) -> Result<PathBuf, LoaderError> {
    resolve_cli_transcript_source(lingxi_home, cwd, session_id, None, git_worktree_paths(cwd))
        .await?
        .map(|(path, _, _)| path)
        .ok_or_else(|| LoaderError::SessionNotFound {
            arg: session_id.to_string(),
        })
}

fn cli_worktree_order(cwd: &str, roots: &[String]) -> Vec<String> {
    let containing = roots
        .iter()
        .find(|root| cwd == root.as_str() || cwd.starts_with(&format!("{root}/")));
    let mut others = roots
        .iter()
        .filter(|root| Some(*root) != containing)
        .cloned()
        .collect::<Vec<_>>();
    let collator = cli_worktree_collator();
    others.sort_by(|left, right| collator.compare(left, right));
    if let Some(root) = containing {
        others.insert(0, root.clone());
    }
    others
}

fn cli_worktree_collator() -> icu_collator::CollatorBorrowed<'static> {
    use icu_collator::options::{AlternateHandling, CollatorOptions, Strength};
    use icu_collator::preferences::{CollationCaseFirst, CollationNumericOrdering};
    let locale = cli_default_locale();
    let locale = icu_locale::Locale::try_from_str(&locale).unwrap_or_else(|_| {
        icu_locale::Locale::try_from_str("en-US").expect("compiled ICU data includes en-US")
    });
    let mut preferences = icu_collator::CollatorPreferences::from(&locale);
    preferences.case_first = Some(CollationCaseFirst::False);
    preferences.numeric_ordering = Some(CollationNumericOrdering::False);
    let mut options = CollatorOptions::default();
    options.strength = Some(Strength::Tertiary);
    options.alternate_handling = Some(AlternateHandling::NonIgnorable);
    icu_collator::Collator::try_new(preferences, options)
        .expect("compiled ICU data provides the native default collation profile")
}

fn cli_default_locale() -> String {
    #[cfg(any(target_vendor = "apple", target_os = "windows", target_os = "android"))]
    let locale = sys_locale::get_locale();
    #[cfg(all(unix, not(any(target_vendor = "apple", target_os = "android"))))]
    let locale = lingxi_core::native_locale::current_lc_ctype();
    #[cfg(not(any(unix, target_os = "windows", target_os = "android")))]
    let locale: Option<String> = None;
    let locale = locale.as_deref().unwrap_or("en-US");
    let locale = locale
        .split('.')
        .next()
        .unwrap_or(locale)
        .split('@')
        .next()
        .unwrap_or(locale);
    if locale.is_empty() || locale.eq_ignore_ascii_case("C") || locale.eq_ignore_ascii_case("POSIX")
    {
        "en-US".to_string()
    } else {
        locale.replace('_', "-")
    }
}

type CapturedCliTranscript = (PathBuf, String, LoadedTranscript);

async fn read_cli_transcript_source(
    path: PathBuf,
    session_id: &str,
    fs: Option<&Arc<dyn FileSystem>>,
) -> Result<Option<CapturedCliTranscript>, LoaderError> {
    // Host adapters may wrap ENOENT in their generic I/O variant. Native's
    // local reader still treats an absent computed _co path as a null result,
    // allowing repository/global fallback instead of throwing that wrapper.
    if let Err(error) = tokio::fs::metadata(&path).await {
        if error.kind() == std::io::ErrorKind::NotFound
            || error.raw_os_error() == Some(libc::ENOTDIR)
        {
            return Ok(None);
        }
    }
    let content = if let Some(fs) = fs {
        match fs
            .read_file(path.to_str().expect("UTF-8 transcript path"), None, None)
            .await
        {
            Ok(read) => read.content,
            Err(lingxi_core::host::FsError::NotFound(_)) => return Ok(None),
            Err(error) => {
                return Err(LoaderError::Io {
                    arg: path.display().to_string(),
                    source: std::io::Error::other(error.to_string()),
                });
            }
        }
    } else {
        match tokio::fs::read(&path).await {
            Ok(bytes) => String::from_utf8(bytes)
                .unwrap_or_else(|error| String::from_utf8_lossy(error.as_bytes()).into_owned()),
            Err(error)
                if error.kind() == std::io::ErrorKind::NotFound
                    || error.raw_os_error() == Some(libc::ENOTDIR) =>
            {
                return Ok(None);
            }
            Err(source) => {
                return Err(LoaderError::Io {
                    arg: path.display().to_string(),
                    source,
                });
            }
        }
    };
    validate_fixed_session_mode(&content, session_id, &path)?;
    let loaded = route_lines(&content);
    let preserved = preserved_tail_state(&loaded, Some(session_id));
    if !preserved.valid_for(session_id) {
        return Err(LoaderError::Io {
            arg: path.display().to_string(),
            source: std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "invalid native preserved compaction members",
            ),
        });
    }
    // Mui first requires at least one parsed message; a cleared transcript
    // can then represent an empty continuation. Local selection uses the full
    // parser, so spaces around a JSON type colon remain valid here.
    if loaded.messages_in_order.is_empty()
        || (!loaded.cleared_to_empty
            && find_tip_with_state(&loaded, session_id, &preserved).is_none())
    {
        return Ok(None);
    }
    Ok(Some((path, content, loaded)))
}

async fn resolve_cli_transcript_source(
    lingxi_home: &Path,
    cwd: &str,
    session_id: &str,
    fs: Option<&Arc<dyn FileSystem>>,
    worktree_paths: impl Future<Output = Vec<String>>,
) -> Result<Option<CapturedCliTranscript>, LoaderError> {
    if !crate::jsonl::validate_uuid(session_id) {
        return Ok(None);
    }
    let filename = format!("{session_id}.jsonl");
    // Native _co returns the first rRe path whose stat succeeds, before the
    // full reader determines whether that chosen transcript is resumable.
    let mut current = project_dir_for_cwd(lingxi_home, cwd).join(&filename);
    for directory in project_directories_for_cwd(lingxi_home, cwd).await {
        let candidate = directory.join(&filename);
        if tokio::fs::metadata(&candidate).await.is_ok() {
            current = candidate;
            break;
        }
    }
    if let Some(captured) = read_cli_transcript_source(current, session_id, fs).await? {
        return Ok(Some(captured));
    }
    // Gfe puts the first containing registered root first, with all remaining
    // roots sorted by the native localeCompare collation profile. iQo includes
    // the current root again and full-loads each rRe directory in that order.
    for root in cli_worktree_order(cwd, &worktree_paths.await) {
        for directory in project_directories_for_cwd(lingxi_home, &root).await {
            if let Some(captured) =
                read_cli_transcript_source(directory.join(&filename), session_id, fs).await?
            {
                return Ok(Some(captured));
            }
        }
    }
    // fQo calls f3r without an exclusion set: even an unparseable local file
    // with a raw message marker participates in global ambiguity detection.
    let mut directories = Vec::new();
    if append_project_dirs_matching(&lingxi_home.join("projects"), &mut directories, |_| true)
        .await
        .is_err()
    {
        return Ok(None);
    }
    let mut selected = None;
    for directory in directories {
        let candidate = directory.join(&filename);
        if message_presence(&candidate).await != MessagePresence::Has {
            continue;
        }
        if selected.is_some() {
            return Ok(None);
        }
        selected = Some(candidate);
    }
    if let Some(path) = selected {
        return read_cli_transcript_source(path, session_id, fs).await;
    }
    Ok(None)
}

const USER_MESSAGE_MARKER: &[u8] = br#""type":"user""#;
const ASSISTANT_MESSAGE_MARKER: &[u8] = br#""type":"assistant""#;

fn has_message_marker(bytes: &[u8]) -> bool {
    memchr::memmem::find(bytes, USER_MESSAGE_MARKER).is_some()
        || memchr::memmem::find(bytes, ASSISTANT_MESSAGE_MARKER).is_some()
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum MessageProbeEnd {
    MatchingLine,
    EndOfFile,
}

/// CLI and job probes accept a complete matching line. Global lookup also
/// requires the rest of the file to be readable. Neither needs to buffer a line.
fn scan_message_marker(
    mut reader: impl std::io::Read,
    until: MessageProbeEnd,
) -> std::io::Result<bool> {
    let mut buffer = [0; crate::jsonl::LITE_READ_BUF_SIZE];
    let mut overlap = 0;
    let mut found = false;
    loop {
        let read = match reader.read(&mut buffer[overlap..]) {
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            result => result?,
        };
        if read == 0 {
            return Ok(found);
        }
        let end = overlap + read;
        let mut pending = &buffer[..end];
        if until == MessageProbeEnd::MatchingLine {
            if let Some(newline) = memchr::memrchr(b'\n', pending) {
                let (complete, tail) = pending.split_at(newline + 1);
                if found || has_message_marker(complete) {
                    return Ok(true);
                }
                pending = tail;
            }
        }
        found = found || has_message_marker(pending);
        // Carry just enough of the unfinished bytes for a split marker.
        overlap = if found {
            0
        } else {
            pending.len().min(ASSISTANT_MESSAGE_MARKER.len() - 1)
        };
        buffer.copy_within(end - overlap..end, 0);
    }
}

async fn message_presence(path: &Path) -> MessagePresence {
    let path = path.to_owned();
    tokio::task::spawn_blocking(move || {
        match std::fs::symlink_metadata(&path) {
            Ok(metadata) if !metadata.is_file() => return MessagePresence::None,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return MessagePresence::None;
            }
            Err(_) => return MessagePresence::Unknown,
            Ok(_) => {}
        }
        match std::fs::File::open(path)
            .and_then(|file| scan_message_marker(file, MessageProbeEnd::MatchingLine))
        {
            Ok(true) => MessagePresence::Has,
            Ok(false) => MessagePresence::None,
            Err(_) => MessagePresence::Unknown,
        }
    })
    .await
    .unwrap_or(MessagePresence::Unknown)
}

/// Resolve a raw UUID without lowercasing its filename. The returned false
/// result preserves native Iue's first scoped candidate, including when global
/// copies are ambiguous or the only local transcript has metadata but no user
/// or assistant marker. `cross_worktree: false` also disables global fallback.
pub async fn resolve_job_transcript_raw(
    lingxi_home: &Path,
    cwd: &str,
    session_id: &str,
    options: &JobTranscriptResolveOptions,
) -> Result<ResolvedJobTranscriptPath, LoaderError> {
    let canonical_cwd = canonicalized_path_string(cwd);
    let worktrees = if options.cross_worktree {
        git_worktree_paths(&canonical_cwd).await
    } else {
        Vec::new()
    };
    resolve_job_transcript_raw_inner(lingxi_home, &canonical_cwd, session_id, options, &worktrees)
        .await
}

async fn resolve_job_transcript_raw_inner(
    lingxi_home: &Path,
    cwd: &str,
    session_id: &str,
    options: &JobTranscriptResolveOptions,
    worktree_paths: &[String],
) -> Result<ResolvedJobTranscriptPath, LoaderError> {
    let project = project_dir_for_cwd(lingxi_home, cwd);
    if !crate::jsonl::validate_uuid(session_id) {
        return Ok(ResolvedJobTranscriptPath {
            path: project.join("invalid-resume-id.jsonl"),
            has_messages: false,
        });
    }
    let filename = format!("{session_id}.jsonl");
    let computed = project.join(&filename);
    let mut candidates = Vec::new();
    if let Some(path) = &options.link_scan_path {
        candidates.push(if path.to_string_lossy().ends_with(&filename) {
            path.clone()
        } else {
            path.parent()
                .unwrap_or_else(|| Path::new("."))
                .join(&filename)
        });
    }
    for directory in project_directories_for_cwd(lingxi_home, cwd).await {
        candidates.push(directory.join(&filename));
    }
    candidates.push(computed);
    let fallback = candidates[0].clone();
    let mut seen = HashSet::new();
    for candidate in candidates {
        if seen.insert(candidate.clone())
            && message_presence(&candidate).await != MessagePresence::None
        {
            return Ok(ResolvedJobTranscriptPath {
                path: candidate,
                has_messages: true,
            });
        }
    }
    if options.cross_worktree {
        for root in worktree_paths.iter().filter(|root| root.as_str() != cwd) {
            for directory in project_directories_for_cwd(lingxi_home, root).await {
                let candidate = directory.join(&filename);
                if seen.insert(candidate.clone())
                    && message_presence(&candidate).await != MessagePresence::None
                {
                    return Ok(ResolvedJobTranscriptPath {
                        path: candidate,
                        has_messages: true,
                    });
                }
            }
        }
        let mut directories = Vec::new();
        if append_project_dirs_matching(&lingxi_home.join("projects"), &mut directories, |_| true)
            .await
            .is_err()
        {
            return Ok(ResolvedJobTranscriptPath {
                path: fallback,
                has_messages: false,
            });
        }
        let mut global = None;
        for directory in directories {
            let candidate = directory.join(&filename);
            if seen.contains(&candidate)
                || message_presence(&candidate).await != MessagePresence::Has
            {
                continue;
            }
            if global.is_some() {
                return Ok(ResolvedJobTranscriptPath {
                    path: fallback,
                    has_messages: false,
                });
            }
            global = Some(candidate);
        }
        if let Some(path) = global {
            return Ok(ResolvedJobTranscriptPath {
                path,
                has_messages: true,
            });
        }
    }
    Ok(ResolvedJobTranscriptPath {
        path: fallback,
        has_messages: false,
    })
}

/// Resolve the source selected by the legacy logical-activity repository union.
/// Native picker rows retain their own physical-mtime selection and should be
/// opened directly with [`load_routed_session_from_path_with_source`].
pub async fn resolve_session_path_across_worktrees(
    lingxi_home: &Path,
    cwd: &str,
    session_id: Uuid,
) -> Result<PathBuf, LoaderError> {
    match resolve_session_path_in_scope(
        lingxi_home,
        cwd,
        SessionDiscoveryScope::Repository,
        session_id,
    )
    .await
    {
        Err(LoaderError::SessionNotFound { .. }) => {}
        result => return result,
    }
    resolve_session_path_in_scope(lingxi_home, cwd, SessionDiscoveryScope::All, session_id).await
}

/// Resolve a UUID within an explicit directory scope using legacy selection.
/// Global scope requires a unique transcript with messages; repository scope
/// compares logical activity. This does not re-resolve a native picker row.
pub async fn resolve_session_path_in_scope(
    lingxi_home: &Path,
    cwd: &str,
    scope: SessionDiscoveryScope,
    session_id: Uuid,
) -> Result<PathBuf, LoaderError> {
    let worktree_paths = if scope == SessionDiscoveryScope::Repository {
        git_worktree_paths(cwd).await
    } else {
        Vec::new()
    };
    let directories =
        discover_session_directories(lingxi_home, cwd, scope, &worktree_paths, usize::MAX).await?;
    if scope == SessionDiscoveryScope::All {
        return select_unique_global_session(directories.project_dirs, session_id).await;
    }
    select_session_path_from_directories(directories, session_id).await
}

async fn select_unique_global_session(
    directories: Vec<PathBuf>,
    session_id: Uuid,
) -> Result<PathBuf, LoaderError> {
    let filename = format!("{session_id}.jsonl");
    let mut selected = None;
    for directory in directories {
        let path = directory.join(&filename);
        let candidate = tokio::task::spawn_blocking(move || {
            // Like the scoped lookup, follow a symlink to a regular transcript.
            if !path.is_file() {
                return None;
            }
            let file = std::fs::File::open(&path).ok()?;
            scan_message_marker(file, MessageProbeEnd::EndOfFile)
                .ok()?
                .then_some(path)
        })
        .await
        .map_err(|source| LoaderError::Io {
            arg: session_id.to_string(),
            source: source.into(),
        })?;
        if let Some(path) = candidate {
            if selected.replace(path).is_some() {
                return Err(LoaderError::AmbiguousSession {
                    arg: session_id.to_string(),
                });
            }
        }
    }
    selected.ok_or_else(|| LoaderError::SessionNotFound {
        arg: session_id.to_string(),
    })
}

#[cfg(test)]
async fn load_session_across_worktrees_inner(
    lingxi_home: &Path,
    cwd: &str,
    session_id: Uuid,
    fs: Arc<dyn FileSystem>,
    worktree_paths: &[String],
) -> Result<Vec<JsonlMessage>, LoaderError> {
    let path =
        select_session_path_across_worktrees(lingxi_home, cwd, session_id, worktree_paths).await?;
    load_session_from_path(path, session_id.to_string(), fs).await
}

#[cfg(test)]
async fn load_session_entries_across_worktrees_inner(
    lingxi_home: &Path,
    cwd: &str,
    session_id: Uuid,
    fs: Arc<dyn FileSystem>,
    worktree_paths: &[String],
) -> Result<Vec<JsonlMessage>, LoaderError> {
    let path =
        select_session_path_across_worktrees(lingxi_home, cwd, session_id, worktree_paths).await?;
    load_session_entries_from_path(path, session_id.to_string(), fs).await
}

#[cfg(test)]
async fn select_session_path_across_worktrees(
    lingxi_home: &Path,
    cwd: &str,
    session_id: Uuid,
    worktree_paths: &[String],
) -> Result<PathBuf, LoaderError> {
    let directories = discover_session_directories(
        lingxi_home,
        cwd,
        SessionDiscoveryScope::Repository,
        worktree_paths,
        usize::MAX,
    )
    .await?;
    select_session_path_from_directories(directories, session_id).await
}

async fn select_session_path_from_directories(
    directories: DiscoveryDirectories,
    session_id: Uuid,
) -> Result<PathBuf, LoaderError> {
    let arg = session_id.to_string();
    let mut selected: Option<(PathBuf, SystemTime)> = None;
    let mut candidates: Vec<(PathBuf, Option<PathBuf>)> = directories
        .project_dirs
        .iter()
        .map(|directory| (directory.join(format!("{arg}.jsonl")), None))
        .collect();
    for (path, cwd) in &directories.cwd_aliases {
        if path
            .file_stem()
            .and_then(|stem| stem.to_str())
            .and_then(|stem| Uuid::parse_str(stem).ok())
            != Some(session_id)
            || candidates.iter().any(|(candidate, _)| candidate == path)
        {
            continue;
        }
        candidates.push((path.clone(), Some(cwd.clone())));
    }
    for (candidate, alias_cwd) in candidates {
        let metadata = match tokio::fs::metadata(&candidate).await {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(_) if alias_cwd.is_some() => continue,
            // An inaccessible local candidate has Native's "unknown" presence
            // and must not silently select an unrelated global transcript.
            Err(_) => return Ok(candidate),
        };
        if !metadata.is_file() {
            continue;
        }
        // Native M performs a byte-substring probe, without JSON parsing. An
        // unreadable local candidate is "unknown" and remains selectable.
        let content = tokio::fs::read(&candidate).await.ok();
        if let Some(cwd) = &alias_cwd {
            let Some(source) = content
                .as_deref()
                .and_then(|bytes| std::str::from_utf8(bytes).ok())
            else {
                continue;
            };
            if !cwd_alias_matches_source(&candidate, cwd, source) {
                continue;
            }
        }
        if content
            .as_deref()
            .is_some_and(|bytes| !has_message_marker(bytes))
        {
            continue;
        }
        let loaded = content
            .as_ref()
            .map(|bytes| route_lines(&String::from_utf8_lossy(bytes)));
        let transcript_cwd = loaded
            .as_ref()
            .and_then(|loaded| transcript_cwd_from_path(&candidate, loaded));
        if alias_cwd.is_none()
            && !candidate
                .parent()
                .is_some_and(|parent| directories.unfiltered_dirs.iter().any(|dir| dir == parent))
            && !transcript_matches_target_dirs(transcript_cwd.as_deref(), &directories.target_cwds)
        {
            continue;
        }
        let file_modified = metadata.modified().unwrap_or(SystemTime::UNIX_EPOCH);
        let modified = loaded
            .as_ref()
            .and_then(|loaded| transcript_logical_modified(loaded, file_modified))
            .unwrap_or(file_modified);
        let replace = selected
            .as_ref()
            .is_none_or(|(_, selected_modified)| modified > *selected_modified);
        if replace {
            selected = Some((candidate, modified));
        }
    }

    selected
        .map(|(path, _)| path)
        .ok_or(LoaderError::SessionNotFound { arg })
}

async fn load_session_from_path(
    path: PathBuf,
    arg: String,
    fs: Arc<dyn FileSystem>,
) -> Result<Vec<JsonlMessage>, LoaderError> {
    let loaded = read_routed_session(path, arg.clone(), fs).await?;

    let (chain, _tip_session_id) = build_conversation_chain(&loaded, &arg);
    if chain.is_empty() {
        // No chain-participant lines at all → nothing to resume. (A file that is
        // pure metadata, or whose only messages are sidechains.) Surface the
        // same "nothing to resume" signal callers already expect.
        return Err(LoaderError::EmptyDirectory);
    }
    Ok(chain)
}

/// (P2-02 cc2.1.207) Read the persisted `agent-setting` for `session_id` from its
/// transcript, if present — the resume read side of claude's
/// `agentSettings.get(sessionId)` lookup that feeds `rVe`. Returns the stored
/// `agentSetting` string (the applied agent's `agentType`), or `None` when the
/// transcript is absent/unreadable, carries no `agent-setting` record for this
/// session, or the record's `agentSetting` is not a string.
///
/// `transcript_path` is the session's `<uuid>.jsonl` file; `session_id` MUST be
/// the bare uuid stem the writer keyed the record by (see
/// [`crate::jsonl::writer::JsonlWriter::append_agent_setting`]).
pub async fn read_agent_setting(
    transcript_path: &Path,
    fs: Arc<dyn FileSystem>,
    session_id: &str,
) -> Option<String> {
    read_agent_resume_state(transcript_path, fs, session_id)
        .await
        .0
}

/// Read the persisted main-thread agent type and immutable definition from one
/// routed transcript snapshot. Keeping the pair on one read prevents a
/// concurrent append from producing a type from one revision and a definition
/// from another.
///
/// 🔒 AG-5, verified at the 2.1.270 oracle 2026-09-14 — the reason that item is
/// NOT a gap here. 2.1.268 fixed a teammate respawn that could pick up an
/// UNTRUSTED agent file sharing the resumed agent's name, because upstream
/// re-resolves the definition by name at respawn time. This port never does:
/// the definition is written at spawn as an immutable `agentSnapshot`
/// (`JsonlWriter::append_agent_setting_snapshot`) carrying a SHA-256 over its
/// canonical JSON, and the read below returns it ONLY when the hash still
/// matches. A catalog entry edited, replaced or shadowed after the spawn
/// therefore cannot reach a resumed agent at all — a stronger guarantee than
/// the upstream fix, and the reason the missing `respawn_teammate` path is not
/// a hole. ⛔ Do not "simplify" this into a name lookup.
pub async fn read_agent_resume_state(
    transcript_path: &Path,
    fs: Arc<dyn FileSystem>,
    session_id: &str,
) -> (Option<String>, Option<Value>) {
    if !tokio::fs::try_exists(transcript_path)
        .await
        .unwrap_or(false)
    {
        return (None, None);
    }
    let Some(content) = read_transcript_content(transcript_path, fs).await else {
        return (None, None);
    };
    agent_resume_state_from_content(&content, session_id)
}

/// [`agent_resume_state_from_loaded`] over raw transcript text, routing only
/// the `agent-setting` rows that feed it (see [`route_rows_of_types`]).
#[must_use]
pub fn agent_resume_state_from_content(
    content: &str,
    session_id: &str,
) -> (Option<String>, Option<Value>) {
    agent_resume_state_from_loaded(
        &route_rows_of_types(content, &["agent-setting"]),
        session_id,
    )
}

/// Route only the rows that can be one of `types`.
///
/// Restore readers that consult one side map (agent settings, worktree
/// state) use this instead of a full [`route_lines`]: each of those rows is
/// routed independently of every other row, so the map comes out identical
/// while a long transcript's message rows are never parsed (see
/// [`lines_naming_types`] for why no row of these types is skipped).
#[must_use]
pub fn route_rows_of_types(content: &str, types: &[&str]) -> LoadedTranscript {
    route_line_seq(lines_naming_types(strip_transcript_bom(content), types))
}

/// The whole transcript text, as [`crate::jsonl::reader::JsonlReader::read_routed`] reads it.
async fn read_transcript_content(
    transcript_path: &Path,
    fs: Arc<dyn FileSystem>,
) -> Option<String> {
    let path = transcript_path.to_str().expect("UTF-8 path");
    fs.read_file(path, None, None)
        .await
        .ok()
        .map(|read| read.content)
}

/// Read the same verified agent metadata from an already captured transcript.
/// Cold-resume hosts use this to keep history and startup configuration on one
/// writer-leased snapshot rather than reopening the source during assembly.
#[must_use]
pub fn agent_resume_state_from_loaded(
    loaded: &LoadedTranscript,
    session_id: &str,
) -> (Option<String>, Option<Value>) {
    use sha2::{Digest, Sha256};

    let setting = loaded
        .agent_settings
        .get(session_id)
        .and_then(Value::as_str)
        .map(str::to_string);
    let definition = loaded.agent_snapshots.get(session_id).and_then(|snapshot| {
        if snapshot.get("schemaVersion").and_then(Value::as_u64) != Some(1) {
            return None;
        }
        let definition = snapshot.get("definition")?;
        let expected = snapshot.get("sha256").and_then(Value::as_str)?;
        let canonical = serde_json::to_vec(definition).ok()?;
        let actual = format!("{:x}", Sha256::digest(&canonical));
        (actual == expected).then(|| definition.clone())
    });
    (setting, definition)
}

/// Read the last immutable resolved-agent snapshot for a session. Returns
/// `None` for legacy transcripts and for malformed/unsupported snapshot
/// versions. Integrity is checked before the definition is returned.
pub async fn read_agent_snapshot(
    transcript_path: &Path,
    fs: Arc<dyn FileSystem>,
    session_id: &str,
) -> Option<Value> {
    read_agent_resume_state(transcript_path, fs, session_id)
        .await
        .1
}

/// (parity 2.1.212) Read the persisted `worktree-state` for `session_id` from
/// its transcript, if present — the resume read side of claude's
/// `worktreeStates.get(sessionId)` lookup that feeds `restoreWorktreeSession`
/// on `--continue`/`--resume`. Returns the stored `worktreeSession` object (an
/// active `EnterWorktree` session), or `None` when the transcript is
/// absent/unreadable, carries no `worktree-state` record for this session, or
/// the last such record cleared it (`worktreeSession: null`, the
/// `ExitWorktree` clear).
///
/// Because the loader keeps only the LAST `worktree-state` per `sessionId`
/// (last-write-wins), a session that entered then exited a worktree resolves to
/// `None` here — so `ExitWorktree` correctly stays a no-op on resume. This is
/// what makes `ExitWorktree` operate (instead of hitting "No-op: there is no
/// active EnterWorktree session to exit") only when a worktree is still active.
///
/// `transcript_path` is the session's `<uuid>.jsonl` file; `session_id` MUST be
/// the bare uuid stem the writer keyed the record by (see
/// [`crate::jsonl::writer::JsonlWriter::append_worktree_state`]).
pub async fn read_worktree_state(
    transcript_path: &Path,
    fs: Arc<dyn FileSystem>,
    session_id: &str,
) -> Option<Value> {
    if !tokio::fs::try_exists(transcript_path)
        .await
        .unwrap_or(false)
    {
        return None;
    }
    let content = read_transcript_content(transcript_path, fs).await?;
    worktree_state_from_content(&content, session_id)
}

/// [`read_worktree_state`] over raw transcript text, routing only the
/// `worktree-state` rows (see [`route_rows_of_types`]).
#[must_use]
pub fn worktree_state_from_content(content: &str, session_id: &str) -> Option<Value> {
    let loaded = route_rows_of_types(content, &["worktree-state"]);
    match loaded.worktree_states.get(session_id) {
        // An active worktree session (a JSON object); a cleared record is `null`.
        Some(v) if !v.is_null() => Some(v.clone()),
        _ => None,
    }
}

/// (P2-10 cc2.1.208) Scan a loaded transcript for every compact boundary's
/// `compactMetadata.preCompactDiscoveredTools`, returning the deduped, sorted
/// union of tool names.
///
/// This is the READ side of the Tool-Search deferred-tool carry: claude's resume
/// loader re-seeds the deferred-tool loaded-set from prior compact boundaries so a
/// tool the model loaded via `ToolSearch` before a compaction stays non-deferred
/// after a cold `--resume`. Mirrors the boundary arm of `Age()`
/// (`for (let s of i) t.add(s)` where `i =
/// n.compactMetadata?.preCompactDiscoveredTools`): every `type:"system"` /
/// `subtype:"compact_boundary"` line contributes its list to the set, across ALL
/// boundaries in the given slice (later boundaries already include earlier ones,
/// so the union is idempotent). Returns an empty `Vec` for any transcript without
/// a Tool-Search compaction — the default-off common path.
///
/// The caller marks the result loaded on the session's `DeferralState`; see the
/// orchestrator resume path (`ConversationOrchestrator::with_resume`).
#[must_use]
pub fn pre_compact_discovered_tools(messages: &[JsonlMessage]) -> Vec<String> {
    let mut set: HashSet<String> = HashSet::new();
    for m in messages {
        if m.message_type != "system" {
            continue;
        }
        if m.extra.string_at("/subtype") != Some("compact_boundary") {
            continue;
        }
        let Some(tools) = m
            .extra
            .get_property("compactMetadata")
            .and_then(|metadata| metadata.get_property("preCompactDiscoveredTools"))
            .and_then(JsonValueView::array_len)
        else {
            continue;
        };
        let values = m
            .extra
            .get_property("compactMetadata")
            .and_then(|metadata| metadata.get_property("preCompactDiscoveredTools"))
            .expect("array length came from the same projection member");
        for index in 0..tools {
            if let Some(name) = values.get_index(index).and_then(JsonValueView::as_str) {
                set.insert(name.to_owned());
            }
        }
    }
    let mut names: Vec<String> = set.into_iter().collect();
    names.sort();
    names
}

/// Reconstruct every deferred tool discovered by `ToolSearch` from a loaded
/// transcript. This combines compact-boundary carry metadata with live
/// `tool_reference` blocks that have not yet been summarized.
///
/// Both LingXi's persisted protocol shape (`content_blocks`) and Claude Code's
/// Anthropic-compatible shape (array-valued `content`) are accepted, so a cold
/// resume does not lose schemas merely because no compaction occurred.
#[must_use]
pub fn discovered_tool_names(messages: &[JsonlMessage]) -> Vec<String> {
    let mut set: HashSet<String> = pre_compact_discovered_tools(messages).into_iter().collect();
    for message in messages {
        if message.message_type != "user" {
            continue;
        }
        let Some(content_len) = message
            .message
            .at_pointer("/content")
            .and_then(JsonValueView::array_len)
        else {
            continue;
        };
        for index in 0..content_len {
            let Some(tool_result) = message
                .message
                .at_pointer("/content")
                .and_then(|content| content.get_index(index))
            else {
                continue;
            };
            if tool_result
                .get_property("type")
                .and_then(JsonValueView::as_str)
                != Some("tool_result")
            {
                continue;
            }
            let nested = tool_result
                .get_property("content_blocks")
                .or_else(|| tool_result.get_property("content"));
            let Some(nested_len) = nested.and_then(JsonValueView::array_len) else {
                continue;
            };
            let Some(nested) = nested else { continue };
            for nested_index in 0..nested_len {
                let Some(block) = nested.get_index(nested_index) else {
                    continue;
                };
                if block.get_property("type").and_then(JsonValueView::as_str)
                    == Some("tool_reference")
                {
                    if let Some(name) = block
                        .get_property("tool_name")
                        .and_then(JsonValueView::as_str)
                    {
                        set.insert(name.to_owned());
                    }
                }
            }
        }
    }
    let mut names: Vec<String> = set.into_iter().collect();
    names.sort();
    names
}

/// Interactive line-based session picker (OQ-6 stdio fallback for the Ink TUI).
///
/// Renders:
/// ```text
/// Resume which session?
///   1. {title} [{modified}]
///   2. {title} [{modified}]
///   ...
/// >
/// ```
///
/// Behavior:
/// - Empty input line → `Ok(None)` (cancel).
/// - `1..=sessions.len()` (1-indexed) → `Ok(Some(uuid))`.
/// - Non-numeric, out-of-range, or `> sessions.len()` → print retry feedback,
///   try again up to **3 total attempts** (initial + 2 retries).
/// - After 3 failed attempts → `Err(LoaderError::InvalidSelection)`.
/// - EOF (zero-byte read) → `Ok(None)` (cancel).
///
/// `stdin` is any `AsyncBufRead`, `stdout` is any `AsyncWrite` — both passed
/// in so tests can supply `tokio::io::duplex` pairs (mirrors M5-05 permission
/// UX pattern).
///
/// Errors:
/// - [`LoaderError::EmptyDirectory`] if `sessions` is empty.
/// - [`LoaderError::InvalidSelection`] after 3 invalid inputs.
/// - [`LoaderError::Io`] on stdio read/write/flush failure.
pub async fn select_session_interactive<R, W>(
    sessions: &[SessionMetadata],
    stdin: &mut BufReader<R>,
    stdout: &mut W,
) -> Result<Option<Uuid>, LoaderError>
where
    R: tokio::io::AsyncRead + Unpin,
    W: tokio::io::AsyncWrite + Unpin,
{
    if sessions.is_empty() {
        return Err(LoaderError::EmptyDirectory);
    }
    let limit = sessions.len();

    // Render header + rows once.
    let mut out_buf = String::from("Resume which session?\n");
    for (i, row) in sessions.iter().enumerate() {
        let modified_rfc3339 = format_rfc3339_seconds(row.modified);
        out_buf.push_str(&format!(
            "  {}. {} [{}]\n",
            i + 1,
            row.title,
            modified_rfc3339
        ));
    }
    stdout
        .write_all(out_buf.as_bytes())
        .await
        .map_err(|source| LoaderError::Io {
            arg: "stdout".into(),
            source,
        })?;

    for _attempt in 0..3 {
        stdout
            .write_all(b"> ")
            .await
            .map_err(|source| LoaderError::Io {
                arg: "stdout".into(),
                source,
            })?;
        stdout.flush().await.map_err(|source| LoaderError::Io {
            arg: "stdout".into(),
            source,
        })?;

        let mut line = String::new();
        let n = stdin
            .read_line(&mut line)
            .await
            .map_err(|source| LoaderError::Io {
                arg: "stdin".into(),
                source,
            })?;
        if n == 0 {
            // EOF — treat as cancel.
            return Ok(None);
        }
        let trimmed = line.trim();
        if trimmed.is_empty() {
            return Ok(None);
        }
        match trimmed.parse::<usize>() {
            Ok(n) if (1..=limit).contains(&n) => {
                return Ok(Some(sessions[n - 1].uuid));
            }
            _ => {
                let msg = format!("Please enter a number from 1 to {limit}, or empty to cancel.\n");
                stdout
                    .write_all(msg.as_bytes())
                    .await
                    .map_err(|source| LoaderError::Io {
                        arg: "stdout".into(),
                        source,
                    })?;
            }
        }
    }
    Err(LoaderError::InvalidSelection)
}

/// RFC 3339 with second precision and `Z` suffix — e.g. `2026-05-24T19:03:12Z`.
///
/// Shared formatter for the resume surfaces: the M5-08 stdio picker above and
/// the M7-12 iocraft Resume screen (`tui::screens::resume`) both call
/// this so the two surfaces render timestamps byte-for-byte identically. Pre-1970
/// inputs (never produced by file mtime on the platforms we target) fall back to
/// the Unix epoch literal.
#[must_use]
pub fn format_rfc3339_seconds(t: SystemTime) -> String {
    use std::time::UNIX_EPOCH;
    let secs = t
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    // Cast to i64; pre-1970 timestamps are not produced by the OS for files we
    // care about (mtime). The session picker only ever sees positive offsets.
    #[allow(clippy::cast_possible_wrap)]
    let secs_i64 = secs as i64;
    jiff::Timestamp::from_second(secs_i64).map_or_else(
        |_| "1970-01-01T00:00:00Z".to_string(),
        |dt| dt.strftime("%Y-%m-%dT%H:%M:%SZ").to_string(),
    )
}

/// Parse an RFC 3339 transcript timestamp to a comparable millisecond epoch.
/// Unparsable / empty timestamps sort OLDEST (`i64::MIN`) so a metadata-poor or
/// malformed leaf can never win the newest-leaf race — mirrors TS
/// `new Date(m.timestamp).getTime()` where an invalid date yields `NaN` and the
/// `ts > tipTs` comparison is always false.
fn timestamp_millis(ts: &str) -> i64 {
    ts.parse::<jiff::Timestamp>()
        .map(|dt| dt.as_millisecond())
        .unwrap_or(i64::MIN)
}

/// Find Native's nearest preceding resume candidate when a chain edge was
/// removed (for example, by a server-fallback tombstone) or points into an
/// already-visited cycle. This is a read-time recovery only: the JSONL row's
/// `parentUuid` is never repaired or rewritten.
struct TimestampParentIndex<'a> {
    // Timestamp descending selection, then first UUID insertion for ties.
    candidates:
        [std::collections::BTreeMap<i64, std::collections::BTreeMap<usize, &'a JsonlMessage>>; 2],
    #[cfg(test)]
    parsed_timestamps: usize,
    #[cfg(test)]
    candidate_probes: usize,
}

impl<'a> TimestampParentIndex<'a> {
    fn new(loaded: &'a LoadedTranscript) -> Self {
        let mut index = Self {
            candidates: Default::default(),
            #[cfg(test)]
            parsed_timestamps: 0,
            #[cfg(test)]
            candidate_probes: 0,
        };
        let mut seen_ids = HashSet::new();
        for (position, row) in loaded.messages_in_order.iter().enumerate() {
            if !seen_ids.insert(row.uuid.as_str()) {
                continue;
            }
            let Some(candidate) = loaded.message(&row.uuid) else {
                continue;
            };
            #[cfg(test)]
            {
                index.parsed_timestamps += 1;
            }
            let Ok(timestamp) = candidate.timestamp.parse::<jiff::Timestamp>() else {
                continue;
            };
            index.candidates[usize::from(candidate.is_sidechain)]
                .entry(timestamp.as_millisecond())
                .or_default()
                .insert(position, candidate);
        }
        index
    }

    fn nearest(
        &mut self,
        current: &JsonlMessage,
        visited: &HashSet<String>,
    ) -> Option<&'a JsonlMessage> {
        const MAX_PARENT_GAP_MS: i64 = 5_000;
        let current_ms = current
            .timestamp
            .parse::<jiff::Timestamp>()
            .ok()?
            .as_millisecond();
        let candidates = &mut self.candidates[usize::from(current.is_sidechain)];
        loop {
            let (&timestamp, group) = candidates.range(..=current_ms).next_back()?;
            if current_ms.checked_sub(timestamp)? > MAX_PARENT_GAP_MS {
                return None;
            }
            let (&position, &candidate) = group.first_key_value()?;
            #[cfg(test)]
            {
                self.candidate_probes += 1;
            }
            if candidate.uuid != current.uuid && !visited.contains(&candidate.uuid) {
                return Some(candidate);
            }
            // Walkers only add visited IDs. Retire an ineligible candidate once
            // rather than rescan the growing visited prefix on every edge.
            let group = candidates.get_mut(&timestamp).expect("selected timestamp");
            group.remove(&position);
            if group.is_empty() {
                candidates.remove(&timestamp);
            }
        }
    }
}

/// Select a resumable main-thread user/assistant tip. Claude Code 2.1.286
/// prefers the durable tail or a saved checkpoint, promoting a stale checkpoint
/// when that tail follows it directly or through a parallel tool batch. An
/// explicit branch checkpoint permits only direct continuation. Preserved-tail
/// compactions use the effective reparented graph, and transcripts constructed
/// without write-order metadata retain newest-leaf selection with stable ties.
#[must_use]
pub fn find_tip<'a>(loaded: &'a LoadedTranscript, arg: &str) -> Option<&'a JsonlMessage> {
    if loaded.message_count() == 0 {
        return None;
    }
    let preserved = preserved_tail_state(loaded, Some(arg));
    find_tip_with_state(loaded, arg, &preserved)
}

fn find_tip_with_state<'a>(
    loaded: &'a LoadedTranscript,
    arg: &str,
    preserved: &PreservedTailState,
) -> Option<&'a JsonlMessage> {
    if loaded.cleared_to_empty || !preserved.valid_for(arg) {
        return None;
    }
    let by_uuid = loaded.messages_by_uuid();
    let ordered = ordered_messages(loaded, &by_uuid);
    // 2.1.286 jln/yan: an ordinary checkpoint can be a completed sibling
    // tool result. Prefer the durable continuation of that same batch even
    // when the process died before writing its next last-prompt record.
    // Preserved-tail compactions retain their existing reparent-aware walk.
    if preserved.parents.is_empty() {
        if let Some(last) = loaded
            .last_transcript_uuid
            .as_deref()
            .filter(|id| by_uuid.contains_key(id))
        {
            let checkpoint = loaded
                .last_prompt_leaf_uuid
                .as_deref()
                .filter(|id| by_uuid.get(id).is_some_and(|row| !row.is_sidechain));
            let mut selected = checkpoint.unwrap_or(last);
            if !loaded.last_prompt_explicit
                && selected != last
                && follows_checkpoint(
                    &by_uuid,
                    last,
                    selected,
                    true,
                    !loaded.last_prompt_was_explicit,
                )
            {
                selected = last;
            }
            let newest_written = ordered.iter().filter(|row| !row.is_sidechain).fold(
                None::<&&JsonlMessage>,
                |newest, row| match newest {
                    Some(prior) if prior.timestamp >= row.timestamp => Some(prior),
                    _ => Some(row),
                },
            );
            if checkpoint.is_none()
                && !loaded.last_prompt_seen
                && newest_written.is_some_and(|row| row.uuid != last)
            {
                // Delayed writes can put an ancestor at the file's tail.
                // Index descendants once; repeated parent walks are quadratic
                // on long transcripts.
                let mut children: HashMap<&str, Vec<&str>> = HashMap::new();
                for row in &ordered {
                    if let Some(parent) = row.parent_uuid.as_deref() {
                        children.entry(parent).or_default().push(&row.uuid);
                    }
                }
                let mut descendants = HashSet::new();
                let mut pending = vec![last];
                while let Some(uuid) = pending.pop() {
                    if descendants.insert(uuid) {
                        pending.extend(children.get(uuid).into_iter().flatten().copied());
                    }
                }
                let mut newest = "";
                for row in &ordered {
                    if !row.is_sidechain
                        && row.uuid != last
                        && row.timestamp.as_str() >= newest
                        && descendants.contains(row.uuid.as_str())
                    {
                        selected = &row.uuid;
                        newest = &row.timestamp;
                    }
                }
            }
            let mut cursor = by_uuid.get(selected);
            let mut seen = HashSet::new();
            while let Some(row) = cursor {
                if !seen.insert(row.uuid.as_str()) {
                    break;
                }
                if !row.is_sidechain && matches!(row.message_type.as_str(), "user" | "assistant") {
                    return Some(row);
                }
                cursor = row.parent_uuid.as_deref().and_then(|id| by_uuid.get(id));
            }
        }
    }

    // (0) Gap #1 fix: explicit last-prompt override.
    // Binary: `V = L&&O&&n.has(O)&&!n.get(O)?.isSidechain`
    // where L = explicit and O = leafUuid. Mirror: if explicit is set AND the
    // leafUuid is present as a non-sidechain user/assistant participant → force.
    if loaded.last_prompt_explicit {
        if let Some(lp_uuid) = &loaded.last_prompt_leaf_uuid {
            if let Some(lp_msg) = by_uuid.get(lp_uuid.as_str()) {
                if !preserved.pruned.contains(lp_uuid)
                    && preserved.permits_owner(lp_msg)
                    && !lp_msg.is_sidechain
                    && (lp_msg.message_type == "user" || lp_msg.message_type == "assistant")
                {
                    tracing::debug!(
                        session = arg,
                        tip = %lp_uuid,
                        "last-prompt explicit override: forcing resume tip",
                    );
                    return Some(lp_msg);
                }
            }
        }
    }

    // (0b) Reparent-aware graph (claude 2.1.207 `E$_`): a `compact_boundary`'s
    // `compactMetadata.preservedMessages` re-parents the verbatim kept tail onto
    // the summary anchor. claude mutates the loaded messages IN PLACE before the
    // leaf computation runs, so the summary line stops being a graph terminal
    // (its first preserved child now points at it) and the SOLE tip is the
    // post-compact leaf. We mirror that here by resolving each message's
    // EFFECTIVE parent through the same overlay when computing terminals/leaves
    // below. Without it the summary competes as an independent leaf and, on a
    // same-millisecond timestamp tie with the real post-compact tip, can win the
    // (randomized-`HashSet`-order) selection — truncating the resumed chain to
    // just the summary and dropping the preserved tail. Empty (zero-cost) on any
    // transcript without a preserved-tail compaction.
    let reparent = &preserved.parents;

    // (1) Every EFFECTIVE parentUuid that is actually referenced (overlay first,
    // else the on-disk parent).
    let mut parent_uuids: HashSet<&str> = HashSet::new();
    for m in ordered
        .iter()
        .copied()
        .filter(|m| !preserved.pruned.contains(&m.uuid) && preserved.permits_owner(m))
    {
        if let Some(p) = reparent
            .get(m.uuid.as_str())
            .map(String::as_str)
            .or(m.parent_uuid.as_deref())
        {
            parent_uuids.insert(p);
        }
    }

    // (2) Terminals = messages no other message points at.
    // (3) From each terminal, walk up to the nearest user/assistant leaf.
    let mut leaf_uuids: HashSet<String> = HashSet::new();
    for m in ordered
        .iter()
        .copied()
        .filter(|m| !preserved.pruned.contains(&m.uuid) && preserved.permits_owner(m))
    {
        if parent_uuids.contains(m.uuid.as_str()) {
            continue; // not a terminal
        }
        let mut seen: HashSet<&str> = HashSet::new();
        let mut current: Option<&JsonlMessage> = Some(m);
        while let Some(node) = current {
            if !seen.insert(node.uuid.as_str()) {
                // Cycle in the parentUuid graph — abandon this terminal's walk.
                tracing::warn!(
                    session = arg,
                    at = %node.uuid,
                    "cycle detected walking transcript leaves; skipping terminal",
                );
                break;
            }
            if node.message_type == "user" || node.message_type == "assistant" {
                leaf_uuids.insert(node.uuid.clone());
                break;
            }
            current = reparent
                .get(node.uuid.as_str())
                .map(String::as_str)
                .or(node.parent_uuid.as_deref())
                .and_then(|p| by_uuid.get(p))
                .filter(|m| !preserved.pruned.contains(&m.uuid) && preserved.permits_owner(m));
        }
    }

    // (4) tip = newest non-sidechain user/assistant leaf.
    let mut tip: Option<&JsonlMessage> = None;
    let mut tip_ts: i64 = i64::MIN;
    for m in ordered
        .iter()
        .copied()
        .filter(|m| leaf_uuids.contains(&m.uuid))
    {
        if m.is_sidechain {
            continue;
        }
        if m.message_type != "user" && m.message_type != "assistant" {
            continue;
        }
        let ts = timestamp_millis(&m.timestamp);
        // `>` (not `>=`) so the FIRST-seen leaf wins an exact-timestamp tie,
        // matching TS `loadMessagesFromJsonlPath`'s `if (ts > tipTs)`.
        if tip.is_none() || ts > tip_ts {
            tip_ts = ts;
            tip = Some(m);
        }
    }
    tip
}

/// Tolerant, branch-aware reconstruction of a transcript's MAIN conversation
/// thread — the structural equivalent of `claude-code`'s leaf computation
/// (`sessionStorage.ts:3716`, original/non-pebble branch) + newest-non-sidechain
/// leaf selection + `buildConversationChain` (`sessionStorage.ts:2069`), as
/// composed by `loadMessagesFromJsonlPath` (`conversationRecovery.ts:416`).
///
/// Algorithm:
///  1.–4. Pick the chain TIP via [`find_tip`] (newest non-sidechain
///     `user`/`assistant` leaf). The tip — not the file's first row — supplies
///     the returned session id (forked sessions copy `chain[0]` from the source).
///  5. Walk `tip → root` via `parentUuid` + `by_uuid.get`; when an edge is
///     missing or cycles, use Native's nearest preceding same-sidechain row
///     within five seconds as a read-time fallback. Then reverse to root → tip
///     order. The persisted parent links are not mutated.
///
/// Returns `(main_thread, tip_session_id)`. When no non-sidechain
/// user/assistant leaf exists the chain is empty and the session id is the
/// requested `arg` (the caller maps the empty chain to "nothing to resume").
///
///  6. Run [`recover_parallel_results`]
///     (`recoverOrphanedParallelToolResults`, `sessionStorage.ts:2096`): the
///     single-parent walk keeps one branch, so PARALLEL tool calls (N
///     `tool_use`s → N one-block assistant siblings sharing `message.id`) leave
///     off-chain siblings + their `tool_result`s orphaned. The post-pass splices
///     each group's recovered records into its batch in transcript insertion
///     order, including unambiguous metadata tails and result identities whose
///     original parent was missing or pointed outside the batch.
#[must_use]
pub fn build_conversation_chain(
    loaded: &LoadedTranscript,
    arg: &str,
) -> (Vec<JsonlMessage>, String) {
    let by_uuid = loaded.messages_by_uuid();
    if by_uuid.is_empty() {
        return (Vec::new(), arg.to_string());
    }

    // Steps (1)–(4): newest non-sidechain user/assistant leaf (the chain tip).
    let preserved = preserved_tail_state(loaded, Some(arg));
    let Some(tip) = find_tip_with_state(loaded, arg, &preserved) else {
        // No resumable leaf — caller surfaces "nothing to resume".
        return (Vec::new(), arg.to_string());
    };
    let tip_session_id = tip.session_id.clone();

    // (4b) Compact-boundary re-splice (`E$_`, 2.1.207): each
    // `subtype:"compact_boundary"` line with `compactMetadata.preservedMessages`
    // re-parents its preserved tail onto the anchor (the last summary line), so
    // the tip→root walk below rejoins the post-compact chain — [boundary ←
    // summary ← preserved tail ← …] — instead of following the tail's on-disk
    // parents back into the FULL pre-compact history. Empty on transcripts
    // without preserved-tail compactions (zero-cost common path).
    let reparent = &preserved.parents;

    // (5) Walk tip → root, cycle-guarded. A null parent is a real root and
    // stops the walk; a non-null missing/repeated parent gets Native's nearest
    // preceding timestamp fallback. Boundary lines carry `parentUuid: null`
    // (the claude chain reset), so the summarized prefix never re-enters.
    let mut chain: Vec<JsonlMessage> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    let mut current: Option<&JsonlMessage> = Some(tip);
    let mut fallback = None;
    while let Some(node) = current {
        if !seen.insert(node.uuid.clone()) {
            tracing::warn!(
                session = arg,
                at = %node.uuid,
                "cycle detected in parentUuid chain; returning partial transcript",
            );
            break;
        }
        // Apply the (4b) re-parent overlay: patch the pushed clone so the
        // returned chain is self-consistent (each entry's parentUuid points at
        // its in-chain predecessor), mirroring `E$_`'s in-place mutation.
        let mut entry = node.clone();
        if let Some(p) = reparent.get(node.uuid.as_str()) {
            entry.parent_uuid = Some(p.clone());
        }
        if preserved.staged_anchors.contains(&entry.uuid) {
            entry.is_sidechain = false;
        }
        let parent = entry.parent_uuid.clone();
        chain.push(entry);
        current = match parent.as_deref() {
            Some(parent_uuid) => {
                let parent = by_uuid
                    .get(parent_uuid)
                    .filter(|message| !preserved.pruned.contains(&message.uuid))
                    .filter(|message| preserved.permits_owner(message))
                    .filter(|message| !seen.contains(&message.uuid));
                parent.or_else(|| {
                    fallback
                        .get_or_insert_with(|| TimestampParentIndex::new(loaded))
                        .nearest(node, &seen)
                        .filter(|message| {
                            preserved.exact_owner.is_none()
                                || (!preserved.pruned.contains(&message.uuid)
                                    && preserved.permits_owner(message))
                        })
                })
            }
            None => None, // reached a root or an intentional compact boundary
        };
    }
    chain.reverse();

    // (6) Recover sibling assistant blocks + tool_results the single-parent walk
    // orphaned (parallel-tool-call DAG). Additive post-pass; never reorders the
    // main chain. `seen` is exactly the set of on-chain uuids (the cycle guard
    // breaks BEFORE pushing, so no extra entries).
    let filtered;
    let recovery_messages = if preserved.pruned.is_empty() && preserved.exact_owner.is_none() {
        &by_uuid
    } else {
        filtered = by_uuid
            .filtered(|uuid, row| !preserved.pruned.contains(uuid) && preserved.permits_owner(row));
        &filtered
    };
    let ordered = ordered_messages(loaded, recovery_messages);
    let mut chain = recover_parallel_results(recovery_messages, &ordered, chain, &mut seen);
    append_metadata_descendants(&ordered, &tip.uuid, &mut chain, &mut seen);

    // Preserved assistant records still carry pre-compaction usage on disk.
    // Claude's applyPreservedSegmentRelinks clears these counters on resume,
    // otherwise restoring the context meter can immediately trigger another
    // compaction. Apply after sibling recovery so every preserved block is
    // treated alike; leave fresh post-boundary usage and billing metadata intact.
    for entry in &mut chain {
        if entry.message_type == "assistant" && preserved.usage_to_clear.contains(&entry.uuid) {
            let mut usage = entry
                .message
                .subprojection("/usage")
                .unwrap_or_else(|_| Utf16JsonProjection::parse("{}").expect("empty object"));
            if usage
                .at_pointer("")
                .and_then(JsonValueView::object_entries)
                .is_none()
            {
                usage = Utf16JsonProjection::parse("{}").expect("empty object");
            }
            for field in [
                "input_tokens",
                "output_tokens",
                "cache_creation_input_tokens",
                "cache_read_input_tokens",
            ] {
                usage
                    .set_field(
                        field,
                        Utf16JsonProjection::parse("0").expect("zero is JSON"),
                    )
                    .expect("usage is an object");
            }
            entry
                .message
                .set_field("usage", usage)
                .expect("assistant message is an object");
        }
    }

    // A recovery marker can be the final persisted row when the retry was
    // interrupted. find_tip deliberately chooses user/assistant messages, so
    // retain attached thinking markers even without a later assistant leaf.
    for (position, marker) in loaded.messages_in_order.iter().enumerate() {
        if preserved.pruned.contains(&marker.uuid)
            || !preserved.permits_owner(marker)
            || marker.message_type != "attachment"
            || marker
                .attachment_projection
                .as_ref()
                .and_then(|value| value.string_at("/type"))
                != Some("thinking_stripped")
            || marker.is_sidechain
            || seen.contains(&marker.uuid)
            || !marker
                .parent_uuid
                .as_ref()
                .is_some_and(|parent| seen.contains(parent))
        {
            continue;
        }
        let at = chain
            .iter()
            .position(|message| {
                loaded
                    .message_position(&message.uuid)
                    .is_some_and(|index| index > position)
            })
            .unwrap_or(chain.len());
        chain.insert(at, marker.clone());
        seen.insert(marker.uuid.clone());
    }

    (chain, tip_session_id)
}

/// Read a chain-participant line's `message.id` (the Anthropic message id shared
/// by all sibling blocks of one streamed assistant turn). `None` when absent or
/// non-string — mirrors TS's `m.message.id` truthiness gate.
fn message_id(m: &JsonlMessage) -> Option<&str> {
    m.message.string_at("/id")
}

/// Compact-boundary preserved-tail re-parent overlay — the `E$_` pass
/// (claude 2.1.207): for every `type:"system"`/`subtype:"compact_boundary"`
/// line carrying `compactMetadata.preservedMessages` (`{anchorUuid, uuids,
/// allUuids}`), re-parent each preserved uuid onto the rolling anchor in
/// sequence — `uuids[0].parentUuid = anchorUuid`, `uuids[1].parentUuid =
/// uuids[0]`, … — splicing the verbatim kept tail back in AFTER the summary.
/// Without this, the post-compact suffix (whose first new line parents off the
/// tail's last on-disk line) walks straight through the tail into the FULL
/// pre-compact history and never reaches the summary/boundary.
///
/// Returns a `line uuid → new parent uuid` overlay (empty when no boundary
/// carries preserved metadata). Port adaptation: claude's in-memory history is
/// already one-block-per-message, so its preserved uuids ARE on-disk line
/// uuids; this engine merges assistant blocks in memory and splits them
/// per-block on write, so a preserved id that matches no outer `uuid` is
/// resolved to every assistant line sharing that inner `message.id`, in file
/// order (the write-side split invariant). Streamed rows also retain their
/// host UUID in `logicalMessageId` when `message.id` belongs to the provider.
/// Unresolvable ids are skipped
/// (best-effort, like the tolerant walk).
#[derive(Default)]
struct PreservedTailState {
    parents: HashMap<String, String>,
    usage_to_clear: HashSet<String>,
    pruned: HashSet<String>,
    invalid_exact: bool,
    exact_owner: Option<String>,
    staged_anchors: HashSet<String>,
}

impl PreservedTailState {
    fn valid_for(&self, arg: &str) -> bool {
        !self.invalid_exact
            && self
                .exact_owner
                .as_deref()
                .is_none_or(|owner| Uuid::parse_str(arg).is_err() || owner == arg)
    }

    fn permits_owner(&self, row: &JsonlMessage) -> bool {
        self.exact_owner.as_ref().is_none_or(|owner| {
            session_uuid(&row.session_id).is_some_and(|id| id.to_string() == *owner)
                && (!row.is_sidechain || self.staged_anchors.contains(&row.uuid))
        })
    }
}

// Existing compact boundary rows use the host's `sess:` spelling while
// ordinary transcript rows carry the same session UUID without the prefix.
fn session_uuid(value: &str) -> Option<Uuid> {
    Uuid::parse_str(value.strip_prefix("sess:").unwrap_or(value)).ok()
}

fn native_exact_preserved_valid_for(loaded: &LoadedTranscript, arg: &str) -> bool {
    preserved_tail_state(loaded, Some(arg)).valid_for(arg)
}

/// An exact native list can be noncontiguous on disk. Validate its complete
/// authoritative membership before relinking; never recover an old chain if
/// any named row is missing, duplicated, foreign or a sidechain.
fn exact_native_tail_state(
    loaded: &LoadedTranscript,
    boundary_index: usize,
    boundary: &JsonlMessage,
) -> Option<PreservedTailState> {
    let metadata = boundary.extra.get_property("compactMetadata")?;
    let segment = metadata.get_property("preservedSegment")?;
    let messages = metadata.get_property("preservedMessages")?;
    let anchor = segment.get_property("anchorUuid")?.as_str()?;
    let head = segment.get_property("headUuid")?.as_str()?;
    let tail = segment.get_property("tailUuid")?.as_str()?;
    let owner = session_uuid(&boundary.session_id)?;
    if messages.get_property("anchorUuid")?.as_str()? != anchor {
        return None;
    }
    let ids = messages.get_property("uuids")?;
    let all_ids = messages.get_property("allUuids")?;
    let count = ids.array_len()?;
    if count == 0 || all_ids.array_len()? != count {
        return None;
    }
    let mut rows = HashMap::with_capacity(loaded.messages_in_order.len());
    let mut duplicate_rows = HashSet::new();
    for (position, row) in loaded.messages_in_order.iter().enumerate() {
        if rows.insert(row.uuid.as_str(), (position, row)).is_some() {
            duplicate_rows.insert(row.uuid.as_str());
        }
    }
    let mut seen = HashSet::new();
    let mut members = Vec::with_capacity(count);
    for index in 0..count {
        let id = ids.get_index(index)?.as_str()?;
        if all_ids.get_index(index)?.as_str()? != id
            || Uuid::parse_str(id).ok()?.to_string() != id
            || !seen.insert(id)
        {
            return None;
        }
        let &(position, row) = rows.get(id)?;
        if duplicate_rows.contains(id)
            || position >= boundary_index
            || row.is_sidechain
            || session_uuid(&row.session_id) != Some(owner)
            || !loaded.contains_message(id)
        {
            return None;
        }
        members.push(id.to_string());
    }
    if members.first()?.as_str() != head
        || members.last()?.as_str() != tail
        || seen.contains(anchor)
    {
        return None;
    }
    let mut current = anchor;
    let mut anchor_seen = HashSet::new();
    let mut staged_anchors = HashSet::new();
    loop {
        if !anchor_seen.insert(current) {
            return None;
        }
        let &(position, row) = rows.get(current)?;
        if duplicate_rows.contains(current) || session_uuid(&row.session_id) != Some(owner) {
            return None;
        }
        if current == boundary.uuid.as_str() {
            if position != boundary_index || row.is_sidechain {
                return None;
            }
            break;
        }
        if position < boundary_index {
            if !row.is_sidechain
                || row.extra.string_at("/nativeCompactStage") != Some(boundary.uuid.as_str())
                || seen.contains(row.uuid.as_str())
            {
                return None;
            }
            staged_anchors.insert(row.uuid.clone());
        } else if row.is_sidechain {
            return None;
        }
        current = row.parent_uuid.as_deref()?;
    }
    let mut state = PreservedTailState {
        exact_owner: Some(owner.to_string()),
        staged_anchors,
        ..Default::default()
    };
    let mut parent = anchor.to_string();
    for id in members {
        state.usage_to_clear.insert(id.clone());
        state.parents.insert(id.clone(), parent);
        parent = id;
    }
    state
        .usage_to_clear
        .extend(state.staged_anchors.iter().cloned());
    for row in &loaded.messages_in_order[boundary_index + 1..] {
        if row.parent_uuid.as_deref() == Some(anchor)
            && row.uuid != head
            && state.permits_owner(row)
        {
            state.parents.insert(row.uuid.clone(), tail.to_string());
        }
    }
    state.pruned = loaded.messages_in_order[..boundary_index]
        .iter()
        .filter(|row| !state.usage_to_clear.contains(&row.uuid))
        .map(|row| row.uuid.clone())
        .collect();
    Some(state)
}

/// The local transcript GC must retain the same validated stage chain that
/// cold loading promotes when an exact boundary is committed.
pub(super) fn exact_native_staged_anchors(
    loaded: &LoadedTranscript,
    boundary_uuid: &str,
) -> Option<HashSet<String>> {
    let mut boundaries = loaded
        .messages_in_order
        .iter()
        .enumerate()
        .filter(|(_, row)| row.uuid == boundary_uuid);
    let (index, boundary) = boundaries.next()?;
    if boundaries.next().is_some()
        || boundary.message_type != "system"
        || boundary.extra.string_at("/subtype") != Some("compact_boundary")
        || boundary
            .extra
            .at_pointer("/compactMetadata/nativeExactPreserved")
            .and_then(|value| value.as_bool())
            != Some(true)
    {
        return None;
    }
    exact_native_tail_state(loaded, index, boundary).map(|state| state.staged_anchors)
}

/// Claude's applyPreservedSegmentRelinks: only the latest boundary can keep
/// a segment live. Validate its tail-to-head chain against earlier committed
/// compact links before applying the latest relinks or pruning.
fn preserved_tail_state(
    loaded: &LoadedTranscript,
    requested_owner: Option<&str>,
) -> PreservedTailState {
    let mut boundaries: Vec<_> = loaded
        .messages_in_order
        .iter()
        .enumerate()
        .filter(|(_, line)| {
            line.message_type == "system"
                && line.extra.string_at("/subtype") == Some("compact_boundary")
        })
        .collect();
    // A routed transcript can contain sidechain or foreign-session rows. In
    // the presence of exact native authority, only this owner's main-thread
    // boundaries may supersede it. Preserve the legacy selection for files
    // with no exact metadata and for unresolvable/ancestor-only owners.
    if boundaries.iter().any(|(_, row)| {
        row.extra
            .get_property("compactMetadata")
            .and_then(|metadata| metadata.get_property("nativeExactPreserved"))
            .is_some()
    }) {
        if let Some(owner) = requested_owner.and_then(session_uuid) {
            if boundaries
                .iter()
                .any(|(_, row)| !row.is_sidechain && session_uuid(&row.session_id) == Some(owner))
            {
                boundaries.retain(|(_, row)| {
                    !row.is_sidechain && session_uuid(&row.session_id) == Some(owner)
                });
            }
        }
    }
    if let Some((index, boundary)) = boundaries.last() {
        if let Some(flag) = boundary
            .extra
            .get_property("compactMetadata")
            .and_then(|metadata| metadata.get_property("nativeExactPreserved"))
        {
            return if flag.as_bool() == Some(true) {
                exact_native_tail_state(loaded, *index, boundary).unwrap_or_else(|| {
                    PreservedTailState {
                        invalid_exact: true,
                        ..Default::default()
                    }
                })
            } else {
                PreservedTailState {
                    invalid_exact: true,
                    ..Default::default()
                }
            };
        }
    }
    let latest_segment = boundaries.iter().rev().find(|(_, line)| {
        line.extra
            .get_property("compactMetadata")
            .and_then(|metadata| metadata.get_property("preservedSegment"))
            .is_some()
    });
    let Some((segment_index, boundary)) = latest_segment else {
        let parents = legacy_preserved_tail_reparents(loaded);
        return PreservedTailState {
            usage_to_clear: parents.keys().cloned().collect(),
            parents,
            pruned: HashSet::new(),
            ..Default::default()
        };
    };
    let mut state = PreservedTailState::default();
    let latest_index = boundaries.last().expect("segment is a boundary").0;
    if *segment_index == latest_index {
        let prior_parents = prior_compact_parents(loaded, &boundaries[..boundaries.len() - 1]);
        let Some(segment) = boundary
            .extra
            .get_property("compactMetadata")
            .and_then(|metadata| metadata.get_property("preservedSegment"))
        else {
            return state;
        };
        let (Some(head), Some(tail), Some(anchor)) = (
            segment
                .get_property("headUuid")
                .and_then(JsonValueView::as_str),
            segment
                .get_property("tailUuid")
                .and_then(JsonValueView::as_str),
            segment
                .get_property("anchorUuid")
                .and_then(JsonValueView::as_str),
        ) else {
            return state;
        };
        // Compaction stores in-memory response IDs; persistence splits each
        // assistant into block rows. Head is the first block, tail/anchor last.
        let head = preserved_endpoint_uuid(loaded, head, false);
        let tail = preserved_endpoint_uuid(loaded, tail, true);
        let anchor = preserved_endpoint_uuid(loaded, anchor, true);
        let mut current = loaded.message(tail);
        let mut reached_head = false;
        while let Some(message) = current {
            if !state.usage_to_clear.insert(message.uuid.clone()) {
                break;
            }
            if message.uuid == head {
                reached_head = true;
                break;
            }
            current = prior_parents
                .get(&message.uuid)
                .or(message.parent_uuid.as_ref())
                .and_then(|parent| loaded.message(parent));
        }
        if !reached_head {
            return PreservedTailState::default();
        }
        // LingXi persists parallel results against their source assistant,
        // creating branches outside the validated tail-to-head parent path.
        // Keep the latest boundary's complete membership before pruning so
        // sibling recovery can still see those branches. Resolve in-memory
        // assistant IDs to every split row, as with preserved endpoints.
        if let Some(messages) = boundary
            .extra
            .get_property("compactMetadata")
            .and_then(|metadata| metadata.get_property("preservedMessages"))
        {
            let mut ids = HashSet::<&str>::new();
            for key in ["uuids", "allUuids"] {
                if let Some(values) = messages.get_property(key) {
                    if let Some(length) = values.array_len() {
                        for index in 0..length {
                            if let Some(id) =
                                values.get_index(index).and_then(JsonValueView::as_str)
                            {
                                ids.insert(id);
                            }
                        }
                    }
                }
            }
            let logical_ids = ids
                .iter()
                .filter_map(|id| loaded.message(id))
                .filter_map(|message| message.extra.string_at("/logicalMessageId"))
                .collect::<Vec<_>>();
            ids.extend(logical_ids);
            for message in &loaded.messages_in_order[..latest_index] {
                if ids.contains(message.uuid.as_str())
                    || message
                        .extra
                        .string_at("/logicalMessageId")
                        .is_some_and(|id| ids.contains(id))
                    || (message.message_type == "assistant"
                        && message_id(message)
                            .is_some_and(|id| ids.contains(id) && !loaded.contains_message(id)))
                {
                    state.usage_to_clear.insert(message.uuid.clone());
                }
            }
        }
        state.parents.extend(
            prior_parents
                .into_iter()
                .filter(|(id, _)| state.usage_to_clear.contains(id)),
        );
        state.parents.insert(head.to_string(), anchor.to_string());
        // Children appended against the summary before the tail was re-linked
        // must follow the tail, while the original segment internals stay intact.
        for message in loaded.messages_by_uuid().values() {
            if message.parent_uuid.as_deref() == Some(anchor) && message.uuid != head {
                state.parents.insert(message.uuid.clone(), tail.to_string());
            }
        }
    }
    state.pruned = loaded.messages_in_order[..latest_index]
        .iter()
        .filter(|message| !state.usage_to_clear.contains(&message.uuid))
        .map(|message| message.uuid.clone())
        .collect();
    state
}

/// Compose preceding compact links without cloning/re-routing the transcript
/// for every boundary. Only validated segments may contribute parent edges.
fn prior_compact_parents(
    loaded: &LoadedTranscript,
    boundaries: &[(usize, &JsonlMessage)],
) -> HashMap<String, String> {
    let mut parents = HashMap::new();
    let mut children: HashMap<&str, Vec<&JsonlMessage>> = HashMap::new();
    for row in &loaded.messages_in_order {
        if let Some(parent) = row.parent_uuid.as_deref() {
            children.entry(parent).or_default().push(row);
        }
    }
    for (index, boundary) in boundaries {
        if boundary
            .extra
            .at_pointer("/compactMetadata/nativeExactPreserved")
            .is_some()
        {
            parents = exact_native_tail_state(loaded, *index, boundary)
                .map(|state| state.parents)
                .unwrap_or_default();
            continue;
        }
        let Some(segment) = boundary
            .extra
            .at_pointer("/compactMetadata/preservedSegment")
        else {
            parents = legacy_preserved_tail_reparents_from(loaded, std::iter::once(*boundary));
            continue;
        };
        let endpoints = (
            segment
                .get_property("headUuid")
                .and_then(JsonValueView::as_str),
            segment
                .get_property("tailUuid")
                .and_then(JsonValueView::as_str),
            segment
                .get_property("anchorUuid")
                .and_then(JsonValueView::as_str),
        );
        let (Some(head), Some(tail), Some(anchor)) = endpoints else {
            parents.clear();
            continue;
        };
        let head = preserved_endpoint_uuid(loaded, head, false);
        let tail = preserved_endpoint_uuid(loaded, tail, true);
        let anchor = preserved_endpoint_uuid(loaded, anchor, true);
        let mut visited = HashSet::new();
        let mut current = loaded.message(tail);
        let mut valid = false;
        while let Some(row) = current {
            if !visited.insert(row.uuid.as_str()) {
                break;
            }
            if row.uuid == head {
                valid = true;
                break;
            }
            current = parents
                .get(&row.uuid)
                .or(row.parent_uuid.as_ref())
                .and_then(|parent| loaded.message(parent));
        }
        if !valid {
            parents.clear();
            continue;
        }
        parents.insert(head.to_string(), anchor.to_string());
        for row in children.get(anchor).into_iter().flatten() {
            if row.uuid != head {
                parents.insert(row.uuid.clone(), tail.to_string());
            }
        }
    }
    parents
}

fn preserved_endpoint_uuid<'a>(loaded: &'a LoadedTranscript, id: &'a str, last: bool) -> &'a str {
    let logical_id = loaded
        .message(id)
        .and_then(|message| message.extra.string_at("/logicalMessageId"));
    if loaded.contains_message(id) && logical_id.is_none() {
        return id;
    }
    let id = logical_id.unwrap_or(id);
    let mut rows = loaded
        .messages_in_order
        .iter()
        .filter(|message| preserved_assistant_matches_id(message, id));
    if last { rows.next_back() } else { rows.next() }.map_or(id, |message| message.uuid.as_str())
}

fn preserved_assistant_matches_id(message: &JsonlMessage, id: &str) -> bool {
    message.message_type == "assistant"
        && (message_id(message) == Some(id)
            || message.extra.string_at("/logicalMessageId") == Some(id))
}

fn legacy_preserved_tail_reparents(loaded: &LoadedTranscript) -> HashMap<String, String> {
    legacy_preserved_tail_reparents_from(loaded, loaded.messages_in_order.iter())
}

fn legacy_preserved_tail_reparents_from<'a>(
    loaded: &LoadedTranscript,
    rows: impl Iterator<Item = &'a JsonlMessage>,
) -> HashMap<String, String> {
    let mut reparent: HashMap<String, String> = HashMap::new();
    for line in rows {
        if line.message_type != "system"
            || line.extra.string_at("/subtype") != Some("compact_boundary")
        {
            continue;
        }
        let Some(pm) = line
            .extra
            .get_property("compactMetadata")
            .and_then(|metadata| metadata.get_property("preservedMessages"))
        else {
            continue;
        };
        let Some(mut anchor) = pm
            .get_property("anchorUuid")
            .and_then(JsonValueView::as_str)
            .map(str::to_owned)
        else {
            continue;
        };
        let Some(uuids) = pm.get_property("uuids").and_then(JsonValueView::array_len) else {
            continue;
        };
        for index in 0..uuids {
            let Some(preserved) = pm
                .get_property("uuids")
                .and_then(|values| values.get_index(index))
                .and_then(JsonValueView::as_str)
            else {
                continue;
            };
            // Resolve the preserved id to its on-disk line(s): outer `uuid`
            // first; else the per-block assistant siblings sharing this inner
            // `message.id`, in file order.
            let mut resolved: Vec<&str> = Vec::new();
            let logical_id = loaded
                .message(preserved)
                .and_then(|message| message.extra.string_at("/logicalMessageId"));
            if loaded.contains_message(preserved) && logical_id.is_none() {
                resolved.push(preserved);
            } else {
                let preserved = logical_id.unwrap_or(preserved);
                for m in &loaded.messages_in_order {
                    if preserved_assistant_matches_id(m, preserved) {
                        resolved.push(m.uuid.as_str());
                    }
                }
            }
            for line_uuid in resolved {
                reparent.insert(line_uuid.to_string(), anchor);
                anchor = line_uuid.to_string();
            }
        }
    }
    reparent
}

#[cfg(test)]
#[path = "loader_optimization_tests.rs"]
mod optimization_tests;

#[cfg(test)]
mod tests {
    //! SESSION.1 coverage — `list_recent_sessions` HIDES sub-agent / sidechain
    //! transcripts (first line `isSidechain` or carrying a truthy `teamName`),
    //! matching claude-code's `parseSessionInfoFromLite` / `enrichLog` /
    //! `filterResumableSessions`. Driven over a real `tempfile` fixture via the
    //! posix `FileSystem`, mirroring `session/tests/list_recent_test.rs`.

    use super::*;
    use crate::test_fs::NativeFileSystem;
    use serde_json::json;
    use std::time::Duration;
    use tempfile::TempDir;

    fn projection(value: Value) -> Utf16JsonProjection {
        Utf16JsonProjection::from_serde_value(&value).unwrap()
    }

    // `has_visible_content` ports the two claude-code predicates `JZm` (user) and
    // `XZm` (assistant) exactly. `JZm`: non-empty string, OR an array with any
    // text/image/document block by TYPE ALONE. `XZm`: content MUST be an array
    // (a string is never visible) containing a NON-EMPTY text block; image/
    // document blocks do not count for an assistant.
    #[test]
    fn has_visible_content_matches_jzm_user_predicate() {
        let v = |c| {
            let projection = projection(c);
            has_visible_content(projection.at_pointer(""), /* assistant = */ false)
        };
        // String: non-empty visible, empty/whitespace not.
        assert!(v(json!("hi")));
        assert!(!v(json!("   ")));
        assert!(!v(json!("")));
        // Array text block is visible BY TYPE ALONE — even when text is empty.
        assert!(v(json!([{ "type": "text", "text": "" }])));
        assert!(v(json!([{ "type": "text", "text": "  " }])));
        assert!(v(json!([{ "type": "text", "text": "hello" }])));
        // image / document make a USER message visible.
        assert!(v(json!([{ "type": "image" }])));
        assert!(v(json!([{ "type": "document" }])));
        // tool_result-only is NOT visible.
        assert!(!v(json!([{ "type": "tool_result", "content": "x" }])));
        // Non-string / non-array content is not visible.
        assert!(!v(json!(123)));
    }

    #[test]
    fn has_visible_content_matches_xzm_assistant_predicate() {
        let v = |c| {
            let projection = projection(c);
            has_visible_content(projection.at_pointer(""), /* assistant = */ true)
        };
        // `XZm` requires an array — a bare string is NEVER visible for assistant.
        assert!(!v(json!("hi")));
        assert!(!v(json!("")));
        // Array text block is visible only when its text is non-empty.
        assert!(v(json!([{ "type": "text", "text": "hello" }])));
        assert!(!v(json!([{ "type": "text", "text": "" }])));
        assert!(!v(json!([{ "type": "text", "text": "   " }])));
        // image / document do NOT make an assistant message visible.
        assert!(!v(json!([{ "type": "image" }])));
        assert!(!v(json!([{ "type": "document" }])));
        // tool_use-only / thinking-only assistant is NOT visible.
        assert!(!v(json!([{ "type": "tool_use", "name": "Read" }])));
        assert!(!v(json!([{ "type": "thinking", "thinking": "…" }])));
    }

    // --- P2-10 preCompactDiscoveredTools cold-resume scan ----------------- //

    /// A minimal `compact_boundary` system line carrying `compactMetadata` with
    /// the given `preCompactDiscoveredTools` list (`None` ⇒ field absent). The
    /// on-disk shape matches `persist_compact_boundary_to_jsonl`.
    fn boundary_line(uuid: &str, discovered: Option<&[&str]>) -> JsonlMessage {
        let mut compact_metadata = serde_json::Map::new();
        compact_metadata.insert("trigger".to_string(), json!("auto"));
        compact_metadata.insert("preTokens".to_string(), json!(1234));
        if let Some(tools) = discovered {
            compact_metadata.insert("preCompactDiscoveredTools".to_string(), json!(tools));
        }
        let mut extra = serde_json::Map::new();
        extra.insert("subtype".to_string(), json!("compact_boundary"));
        extra.insert("content".to_string(), json!("Conversation compacted"));
        extra.insert("level".to_string(), json!("info"));
        extra.insert(
            "compactMetadata".to_string(),
            Value::Object(compact_metadata),
        );
        JsonlMessage {
            message_type: "system".to_string(),
            uuid: uuid.to_string(),
            parent_uuid: None,
            session_id: "11111111-2222-3333-4444-555555555555".to_string(),
            timestamp: "2026-07-13T10:00:00.000Z".to_string(),
            cwd: "/tmp".to_string(),
            version: "0.6.0".to_string(),
            message: Utf16JsonProjection::parse("null").unwrap(),
            is_sidechain: false,
            user_type: Some("external".to_string()),
            git_branch: None,
            entrypoint: None,
            slug: None,
            prompt_id: None,
            logical_parent_uuid: None,
            extra: Utf16JsonProjection::from_serde_value(&Value::Object(extra)).unwrap(),

            attachment_projection: None,
            tool_use_result_projection: None,
            mcp_meta_projection: None,
            turn_companion: None,
            usage_limit_note: None,
            origin_projection: None,
            turn_origin_projection: None,
        }
    }

    fn user_line(uuid: &str) -> JsonlMessage {
        JsonlMessage {
            message_type: "user".to_string(),
            uuid: uuid.to_string(),
            parent_uuid: None,
            session_id: "11111111-2222-3333-4444-555555555555".to_string(),
            timestamp: "2026-07-13T10:00:00.000Z".to_string(),
            cwd: "/tmp".to_string(),
            version: "0.6.0".to_string(),
            message: projection(json!({"role": "user", "content": "hi"})),
            is_sidechain: false,
            user_type: Some("external".to_string()),
            git_branch: None,
            entrypoint: None,
            slug: None,
            prompt_id: None,
            logical_parent_uuid: None,
            extra: lingxi_core::types::utf16_json::Utf16JsonProjection::parse("{}")
                .expect("empty JSON object"),

            attachment_projection: None,
            tool_use_result_projection: None,
            mcp_meta_projection: None,
            turn_companion: None,
            usage_limit_note: None,
            origin_projection: None,
            turn_origin_projection: None,
        }
    }

    fn assistant_line(
        uuid: &str,
        parent_uuid: Option<&str>,
        timestamp: &str,
        is_sidechain: bool,
    ) -> JsonlMessage {
        let mut message = user_line(uuid);
        message.message_type = "assistant".to_string();
        message.parent_uuid = parent_uuid.map(str::to_owned);
        message.timestamp = timestamp.to_string();
        message.is_sidechain = is_sidechain;
        message.message = projection(json!({
            "id": format!("provider-{uuid}"),
            "role": "assistant",
            "content": [{"type":"text", "text":uuid}],
            "model": "test-model",
            "stop_reason": "end_turn"
        }));
        message
    }

    fn loaded_transcript(rows: Vec<JsonlMessage>) -> LoadedTranscript {
        let mut loaded = LoadedTranscript::default();
        for row in rows {
            loaded.push_message(row);
        }
        loaded
    }

    #[test]
    fn repeated_compact_preserves_an_earlier_compacted_prefix() {
        let root = user_line("root");
        let tail = assistant_line("tail", Some("root"), "2026-07-13T10:00:01Z", false);
        let mut first = boundary_line("first", None);
        first.extra.set_field("compactMetadata", projection(json!({
            "preservedSegment":{"headUuid":"tail","tailUuid":"tail","anchorUuid":"summary-1"},
            "preservedMessages":{"anchorUuid":"summary-1","uuids":["tail"]}
        }))).unwrap();
        let mut summary = user_line("summary-1");
        summary.parent_uuid = Some("first".into());
        let mut added = user_line("added");
        added.parent_uuid = Some("tail".into());
        let mut second = boundary_line("second", None);
        second
            .extra
            .set_field(
                "compactMetadata",
                projection(json!({
                    "preservedSegment":{"headUuid":"first","tailUuid":"tail","anchorUuid":"second"},
                    "preservedMessages":{"anchorUuid":"second","uuids":["first","summary-1","tail"]}
                })),
            )
            .unwrap();
        let mut latest = user_line("summary-2");
        latest.parent_uuid = Some("second".into());
        latest.timestamp = "2026-07-13T10:00:10Z".into();
        let owner = latest.session_id.clone();
        let loaded = loaded_transcript(vec![root, tail, first, summary, added, second, latest]);
        let (chain, _) = build_conversation_chain(&loaded, &owner);
        assert_eq!(
            chain
                .iter()
                .map(|row| row.uuid.as_str())
                .collect::<Vec<_>>(),
            ["second", "first", "summary-1", "tail", "summary-2"]
        );
        assert_eq!(
            loaded.message("tail").unwrap().parent_uuid.as_deref(),
            Some("root")
        );
    }

    fn native_exact_fixture() -> (Vec<JsonlMessage>, Vec<String>) {
        let ids = (0..6)
            .map(|_| Uuid::new_v4().to_string())
            .collect::<Vec<_>>();
        let (a, omitted, b, boundary_id, summary_id, after) =
            (&ids[0], &ids[1], &ids[2], &ids[3], &ids[4], &ids[5]);
        let mut marker = user_line(a);
        marker.parent_uuid = Some(b.clone());
        let mut old = user_line(omitted);
        old.parent_uuid = Some(a.clone());
        let mut kept = user_line(b);
        kept.parent_uuid = Some(omitted.clone());
        let mut boundary = boundary_line(boundary_id, None);
        boundary
            .extra
            .set_field(
                "compactMetadata",
                projection(json!({
                    "nativeExactPreserved":true,
                    "preservedSegment":{"headUuid":a,"tailUuid":b,"anchorUuid":summary_id},
                    "preservedMessages":{"anchorUuid":summary_id,"uuids":[a,b],"allUuids":[a,b]}
                })),
            )
            .unwrap();
        let mut summary = user_line(summary_id);
        summary.parent_uuid = Some(boundary_id.clone());
        let mut appended = user_line(after);
        appended.parent_uuid = Some(b.clone());
        (vec![marker, old, kept, boundary, summary, appended], ids)
    }

    #[test]
    fn exact_native_members_relink_only_listed_rows_and_reject_invalid_authority() {
        let (rows, ids) = native_exact_fixture();
        let session_id = rows[0].session_id.clone();
        let valid = loaded_transcript(rows.clone());
        let chain = build_conversation_chain(&valid, &session_id).0;
        assert_eq!(
            chain
                .iter()
                .map(|row| row.uuid.as_str())
                .collect::<Vec<_>>(),
            vec![
                ids[3].as_str(),
                ids[4].as_str(),
                ids[0].as_str(),
                ids[2].as_str(),
                ids[5].as_str()
            ]
        );

        let mut missing = rows.clone();
        missing.remove(0);
        let mut duplicate = rows.clone();
        duplicate.push(rows[0].clone());
        let mut foreign = rows.clone();
        foreign[0].session_id = Uuid::new_v4().to_string();
        let mut sidechain = rows.clone();
        sidechain[0].is_sidechain = true;
        let mut broken_anchor = rows.clone();
        broken_anchor[4].parent_uuid = Some(ids[1].clone());
        let mut reordered = rows.clone();
        reordered[3].extra.set_field("compactMetadata", projection(json!({
            "nativeExactPreserved":true,
            "preservedSegment":{"headUuid":ids[0],"tailUuid":ids[2],"anchorUuid":ids[4]},
            "preservedMessages":{"anchorUuid":ids[4],"uuids":[ids[2],ids[0]],"allUuids":[ids[2],ids[0]]}
        }))).unwrap();
        for invalid in [
            missing,
            duplicate,
            foreign,
            sidechain,
            broken_anchor,
            reordered,
        ] {
            let loaded = loaded_transcript(invalid);
            assert!(find_tip(&loaded, &session_id).is_none());
            assert!(build_conversation_chain(&loaded, &session_id).0.is_empty());
            assert!(!native_exact_preserved_valid_for(&loaded, &session_id));
        }
        assert!(!native_exact_preserved_valid_for(
            &valid,
            &Uuid::new_v4().to_string()
        ));
    }

    #[test]
    fn exact_native_members_do_not_expand_shared_stream_message_ids() {
        let (mut rows, ids) = native_exact_fixture();
        for index in [0, 1] {
            let parent = rows[index].parent_uuid.clone();
            rows[index] = assistant_line(
                &ids[index],
                parent.as_deref(),
                "2026-07-13T10:00:00.000Z",
                false,
            );
            rows[index]
                .extra
                .set_field("logicalMessageId", projection(json!("host-message")))
                .unwrap();
            rows[index]
                .message
                .set_field("id", projection(json!("provider-message")))
                .unwrap();
        }
        let owner = rows[0].session_id.clone();
        let loaded = loaded_transcript(rows);
        let chain = build_conversation_chain(&loaded, &owner).0;
        assert_eq!(
            chain
                .iter()
                .map(|row| row.uuid.as_str())
                .collect::<Vec<_>>(),
            vec![
                ids[3].as_str(),
                ids[4].as_str(),
                ids[0].as_str(),
                ids[2].as_str(),
                ids[5].as_str()
            ]
        );
    }

    #[tokio::test]
    async fn exact_native_missing_member_rejects_the_transcript_load() {
        let (mut rows, _) = native_exact_fixture();
        let session_id = rows[0].session_id.clone();
        rows.remove(0);
        let dir = TempDir::new().unwrap();
        let path = dir.path().join(format!("{session_id}.jsonl"));
        let header = json!({"type":"fixed-session-mode", "sessionId":session_id, "sessionMode":"code", "instructionEpoch":0});
        let content = format!("{header}\n")
            + &rows
                .iter()
                .map(|row| serde_json::to_string(row).unwrap() + "\n")
                .collect::<String>();
        std::fs::write(&path, content).unwrap();
        let fs = Arc::new(NativeFileSystem::new(dir.path().to_path_buf()));
        let error = read_routed_session(path, session_id, fs).await.unwrap_err();
        assert!(
            matches!(error, LoaderError::Io { source, .. } if source.kind() == std::io::ErrorKind::InvalidData)
        );
    }

    #[tokio::test]
    async fn exact_native_boundary_ignores_later_foreign_and_sidechain_boundaries() {
        for (foreign, invalid_exact) in [(true, false), (true, true), (false, true)] {
            let (mut rows, ids) = native_exact_fixture();
            let owner = rows[0].session_id.clone();
            let mut unrelated = boundary_line(&Uuid::new_v4().to_string(), None);
            if foreign {
                unrelated.session_id = Uuid::new_v4().to_string();
            } else {
                unrelated.is_sidechain = true;
            }
            if invalid_exact {
                unrelated
                    .extra
                    .set_field(
                        "compactMetadata",
                        projection(json!({"nativeExactPreserved": true})),
                    )
                    .unwrap();
            }
            rows.push(unrelated);
            let dir = TempDir::new().unwrap();
            let path = dir.path().join(format!("{owner}.jsonl"));
            let header = json!({"type":"fixed-session-mode", "sessionId":owner, "sessionMode":"code", "instructionEpoch":0});
            let content = format!("{header}\n")
                + &rows
                    .iter()
                    .map(|row| serde_json::to_string(row).unwrap() + "\n")
                    .collect::<String>();
            std::fs::write(&path, content).unwrap();
            let fs = Arc::new(NativeFileSystem::new(dir.path().to_path_buf()));
            let loaded = read_routed_session(path, owner.clone(), fs).await.unwrap();
            let chain = build_conversation_chain(&loaded, &owner).0;
            assert_eq!(
                chain
                    .iter()
                    .map(|row| row.uuid.as_str())
                    .collect::<Vec<_>>(),
                vec![
                    ids[3].as_str(),
                    ids[4].as_str(),
                    ids[0].as_str(),
                    ids[2].as_str(),
                    ids[5].as_str()
                ]
            );
        }
    }

    #[tokio::test]
    async fn duplicate_fixed_header_fields_are_rejected_by_loader_and_reopened_writer() {
        use lingxi_core::host::session_context::ConversationMode;

        let (temp, _home, cwd, dir) = setup();
        let id = write_session(
            &dir,
            &cwd,
            "retained conversation",
            SystemTime::now(),
            false,
            None,
        );
        let path = dir.join(format!("{id}.jsonl"));
        let original = std::fs::read_to_string(&path).unwrap();
        let (_, messages) = original.split_once('\n').unwrap();
        let fs = make_fs(temp.path());
        assert!(
            load_routed_session_from_path_with_source(&path, id, fs.clone())
                .await
                .is_ok()
        );

        for header in [
            format!(
                r#"{{"type":"fixed-session-mode","type":"fixed-session-mode","sessionId":"{id}","sessionMode":"code","instructionEpoch":0}}"#
            ),
            format!(
                r#"{{"type":"fixed-session-mode","sessionId":"{id}","sessionId":"{id}","sessionMode":"code","instructionEpoch":0}}"#
            ),
            format!(
                r#"{{"type":"fixed-session-mode","sessionId":"{id}","sessionMode":"chat","sessionMode":"code","instructionEpoch":0}}"#
            ),
            format!(
                r#"{{"type":"fixed-session-mode","sessionId":"{id}","sessionMode":"code","instructionEpoch":9,"instructionEpoch":0}}"#
            ),
            format!(
                r#"{{"type":"fixed-session-mode","sessionId":"{id}","sessionMode":"chat","session\u004dode":"code","instructionEpoch":0}}"#
            ),
            format!(
                r#"{{"type":"fixed-session-mode","sessionId":"{id}","sessionMode":"code","instructionEpoch":0,"extra":true}}"#
            ),
        ] {
            let source = format!("{header}\n{messages}");
            std::fs::write(&path, &source).unwrap();
            let loaded = load_routed_session_from_path_with_source(&path, id, fs.clone()).await;
            assert!(
                matches!(loaded, Err(LoaderError::Io { source, .. }) if source.kind() == std::io::ErrorKind::InvalidData)
            );
            let reopened = crate::jsonl::JsonlWriter::new(path.clone(), fs.clone());
            assert!(reopened.persisted_fixed_session_profile().await.is_err());
            assert!(reopened
                .initialize_fixed_session_mode(&id.to_string(), ConversationMode::Code, 0)
                .await
                .is_err());
            assert_eq!(std::fs::read_to_string(&path).unwrap(), source);
        }

        // Only the fixed header uses serde's strict schema. User content keeps
        // the exact UTF-16 codec, including lone surrogate code units.
        let header = format!(
            r#"{{"type":"fixed-session-mode","sessionId":"{id}","session\u004dode":"code","instructionEpoch":0}}"#
        );
        let cwd = json!(cwd);
        let user = format!(
            r#"{{"type":"user","uuid":"{id}","parentUuid":null,"sessionId":"{id}","cwd":{cwd},"message":{{"role":"user","content":"\ud800"}}}}"#
        );
        std::fs::write(&path, format!("{header}\n{user}\n")).unwrap();
        let (_, _, loaded) = load_routed_session_from_path_with_source(&path, id, fs)
            .await
            .unwrap();
        assert_eq!(
            loaded.messages_in_order[0].message.string_units("/content"),
            Some(vec![0xd800])
        );
    }

    #[test]
    fn compact_tail_resolves_logical_stream_message_ids() {
        for (legacy, preserved_id) in [
            (false, "host-message"),
            (true, "host-message"),
            (false, "text-row"),
            (true, "text-row"),
        ] {
            let root = user_line("old-root");
            let mut text = assistant_line(
                "text-row",
                Some("old-root"),
                "2026-10-03T12:00:01.000Z",
                false,
            );
            let mut phase = assistant_line(
                "phase-row",
                Some("text-row"),
                "2026-10-03T12:00:02.000Z",
                false,
            );
            for row in [&mut text, &mut phase] {
                row.message
                    .set_field("id", projection(json!("resp-provider")))
                    .unwrap();
                row.extra
                    .set_field("logicalMessageId", projection(json!("host-message")))
                    .unwrap();
            }
            let mut boundary = boundary_line("boundary", None);
            boundary.extra.set_field("compactMetadata", projection(json!({
                "trigger":"manual", "preTokens":1234,
                "preservedMessages":{"anchorUuid":"summary", "uuids":[preserved_id], "allUuids":[preserved_id]}
            }))).unwrap();
            if !legacy {
                let mut metadata = boundary.extra.subprojection("/compactMetadata").unwrap();
                metadata.set_field("preservedSegment", projection(json!({"headUuid":preserved_id, "tailUuid":preserved_id, "anchorUuid":"summary"}))).unwrap();
                boundary
                    .extra
                    .set_field("compactMetadata", metadata)
                    .unwrap();
            }
            let mut summary = user_line("summary");
            summary.parent_uuid = Some("boundary".into());
            let mut after = user_line("after");
            after.parent_uuid = Some("phase-row".into());
            after.timestamp = "2026-10-03T12:00:05.000Z".into();
            let session_id = after.session_id.clone();
            let loaded = loaded_transcript(vec![root, text, phase, boundary, summary, after]);
            let (chain, _) = build_conversation_chain(&loaded, &session_id);
            assert_eq!(
                chain
                    .iter()
                    .map(|row| row.uuid.as_str())
                    .collect::<Vec<_>>(),
                ["boundary", "summary", "text-row", "phase-row", "after"],
                "streaming provider IDs must not reconnect the summarized prefix (legacy={legacy})"
            );
            assert_eq!(
                loaded.message("text-row").unwrap().message.string_at("/id"),
                Some("resp-provider")
            );
        }
    }

    fn user_with_content(uuid: &str, content: Value) -> JsonlMessage {
        let mut m = user_line(uuid);
        m.message = projection(json!({ "role": "user", "content": content }));
        m
    }

    const LOOP_TAG: &str = "<command-name>/loop</command-name>";

    #[test]
    fn is_loop_session_detects_plain_first_prompt() {
        let msgs = vec![user_with_content("u1", json!(LOOP_TAG))];
        assert!(is_loop_session(&msgs));
    }

    #[test]
    fn is_loop_session_false_when_first_prompt_not_loop() {
        let msgs = vec![
            user_with_content("u1", json!("just a normal question")),
            user_with_content("u2", json!(LOOP_TAG)),
        ];
        // Detector returns on the FIRST genuine prompt — a non-`/loop` first
        // prompt yields false even if a later message carries the tag.
        assert!(!is_loop_session(&msgs));
    }

    #[test]
    fn is_loop_session_skips_meta_and_compact_before_real_prompt() {
        // A compacted / meta-first transcript: the 2.1.211 fix. The old
        // `messages[0]` check would test the isMeta line (no tag) → false and
        // fail to hide the session. The fixed detector skips it.
        let mut meta = user_with_content("m1", json!("<system reminder>"));
        meta.extra
            .set_field(
                "isMeta",
                Utf16JsonProjection::parse("true").expect("true is JSON"),
            )
            .unwrap();
        let mut compact = user_with_content("c1", json!("compacted summary"));
        compact
            .extra
            .set_field("isCompactSummary", projection(json!(true)))
            .unwrap();
        let msgs = vec![
            meta,
            compact,
            user_with_content("u1", json!([{ "type": "text", "text": LOOP_TAG }])),
        ];
        assert!(is_loop_session(&msgs));
    }

    #[test]
    fn is_loop_session_skips_tool_result_turns() {
        // A tool_result comes back as a `type:"user"` line; it must be skipped
        // so the genuine `/loop` prompt behind it is the one that's tested.
        let msgs = vec![
            user_with_content(
                "t1",
                json!([{ "type": "tool_result", "tool_use_id": "x", "content": "ok" }]),
            ),
            user_with_content("u1", json!([{ "type": "text", "text": LOOP_TAG }])),
        ];
        assert!(is_loop_session(&msgs));
    }

    #[test]
    fn is_loop_session_ignores_non_user_lines() {
        let msgs = vec![
            boundary_line("b1", None),
            user_with_content("u1", json!(LOOP_TAG)),
        ];
        assert!(is_loop_session(&msgs));
    }

    #[test]
    fn is_loop_session_empty_transcript_is_false() {
        assert!(!is_loop_session(&[]));
    }

    #[test]
    fn resume_parent_fallback_rejoins_tombstoned_stream_ancestry_without_mutating_links() {
        let root = user_line("root");
        let mut root = root;
        root.timestamp = "2026-10-03T12:00:00.000Z".into();
        let survivor = assistant_line(
            "survivor",
            Some("physically-removed-row"),
            "2026-10-03T12:00:04.000Z",
            false,
        );
        let loaded = loaded_transcript(vec![root, survivor]);

        let (chain, _) = build_conversation_chain(&loaded, "session");
        assert_eq!(
            chain
                .iter()
                .map(|row| row.uuid.as_str())
                .collect::<Vec<_>>(),
            ["root", "survivor"]
        );
        assert_eq!(
            chain.last().and_then(|row| row.parent_uuid.as_deref()),
            Some("physically-removed-row"),
            "resume may recover the chain in memory but must preserve the source parent field"
        );
    }

    #[tokio::test]
    async fn physical_tombstone_keeps_dangling_parent_and_resume_recovers_preceding_row() {
        let temp = TempDir::new().unwrap();
        let path = temp.path().join("session.jsonl");
        let session_id = Uuid::new_v4().to_string();
        let root_id = Uuid::new_v4().to_string();
        let discarded_id = Uuid::new_v4().to_string();
        let survivor_id = Uuid::new_v4().to_string();
        let source_rows = [
            serde_json::json!({
                "type":"user", "uuid":root_id, "parentUuid":null,
                "sessionId":session_id, "timestamp":"2026-10-03T12:00:00.000Z",
                "cwd":"/tmp", "version":"0.12.0", "isSidechain":false,
                "message":{"role":"user","content":"prompt"}
            }),
            serde_json::json!({
                "type":"assistant", "uuid":discarded_id, "parentUuid":root_id,
                "sessionId":session_id, "timestamp":"2026-10-03T12:00:02.000Z",
                "cwd":"/tmp", "version":"0.12.0", "isSidechain":false,
                "message":{"id":"provider-1","role":"assistant","model":"model-a","stop_reason":"end_turn","content":[{"type":"text","text":"discard me"}]}
            }),
            serde_json::json!({
                "type":"assistant", "uuid":survivor_id, "parentUuid":discarded_id,
                "sessionId":session_id, "timestamp":"2026-10-03T12:00:04.000Z",
                "cwd":"/tmp", "version":"0.12.0", "isSidechain":false,
                "message":{"id":"provider-2","role":"assistant","model":"model-b","stop_reason":"end_turn","content":[{"type":"text","text":"survived"}]}
            }),
        ];
        let mut source = source_rows
            .iter()
            .map(|row| row.to_string())
            .collect::<Vec<_>>()
            .join("\n");
        source.push('\n');
        std::fs::write(&path, source).unwrap();

        let fs = make_fs(temp.path());
        let writer = crate::jsonl::writer::JsonlWriter::new(path.clone(), fs.clone());
        writer
            .bootstrap_session_message_identity_snapshot(&path)
            .await
            .expect("import the existing Native rows before Host tombstone mutation");
        assert!(writer.remove_message_by_uuid(&discarded_id).await.unwrap());

        let loaded = crate::jsonl::reader::JsonlReader::new(path, fs)
            .read_routed()
            .await
            .unwrap();
        assert!(!loaded.contains_message(&discarded_id));
        assert_eq!(
            loaded.message(&survivor_id).unwrap().parent_uuid.as_deref(),
            Some(discarded_id.as_str()),
            "physical deletion leaves the child's native parentUuid untouched"
        );
        let (chain, _) = build_conversation_chain(&loaded, &session_id);
        assert_eq!(
            chain
                .iter()
                .map(|row| row.uuid.as_str())
                .collect::<Vec<_>>(),
            [root_id.as_str(), survivor_id.as_str()]
        );
    }

    #[test]
    fn resume_parent_fallback_rejects_other_sidechains_and_rows_over_five_seconds_old() {
        let mut wrong_sidechain = user_line("sidechain");
        wrong_sidechain.timestamp = "2026-10-03T12:00:04.000Z".into();
        wrong_sidechain.is_sidechain = true;
        let too_old = assistant_line("too-old", None, "2026-10-03T11:59:54.999Z", false);
        let survivor = assistant_line(
            "survivor",
            Some("missing"),
            "2026-10-03T12:00:00.000Z",
            false,
        );
        let loaded = loaded_transcript(vec![wrong_sidechain, too_old, survivor]);

        let (chain, _) = build_conversation_chain(&loaded, "session");
        assert_eq!(
            chain
                .iter()
                .map(|row| row.uuid.as_str())
                .collect::<Vec<_>>(),
            ["survivor"],
            "candidate scope is exact sidechain identity and an inclusive 5000ms window"
        );
    }

    #[test]
    fn resume_parent_fallback_requires_valid_current_and_candidate_timestamps() {
        let mut invalid_candidate = user_line("invalid-candidate");
        invalid_candidate.timestamp = "not-a-date".into();
        let invalid_current =
            assistant_line("invalid-current", Some("missing"), "not-a-date", false);
        let tip = assistant_line(
            "tip",
            Some("invalid-current"),
            "2026-10-03T12:00:00.000Z",
            false,
        );
        let loaded = loaded_transcript(vec![user_line("valid-root"), invalid_current, tip]);

        let (chain, _) = build_conversation_chain(&loaded, "session");
        assert_eq!(
            chain
                .iter()
                .map(|row| row.uuid.as_str())
                .collect::<Vec<_>>(),
            ["invalid-current", "tip"],
            "an invalid current timestamp does not invoke the timestamp fallback"
        );

        let current = assistant_line(
            "current",
            Some("missing"),
            "2026-10-03T12:00:00.000Z",
            false,
        );
        let loaded = loaded_transcript(vec![invalid_candidate, current]);
        let (chain, _) = build_conversation_chain(&loaded, "session");
        assert_eq!(
            chain
                .iter()
                .map(|row| row.uuid.as_str())
                .collect::<Vec<_>>(),
            ["current"],
            "invalid candidate timestamps are ignored"
        );
    }

    #[test]
    fn resume_parent_fallback_uses_first_transcript_candidate_for_equal_timestamps() {
        let first = user_line("first");
        let mut first = first;
        first.timestamp = "2026-10-03T12:00:00.000Z".into();
        let second = assistant_line("second", None, "2026-10-03T12:00:00.000Z", false);
        let survivor = assistant_line(
            "survivor",
            Some("missing"),
            "2026-10-03T12:00:01.000Z",
            false,
        );
        let loaded = loaded_transcript(vec![first, second, survivor]);

        let (chain, _) = build_conversation_chain(&loaded, "session");
        assert_eq!(
            chain
                .iter()
                .map(|row| row.uuid.as_str())
                .collect::<Vec<_>>(),
            ["first", "survivor"],
            "the nearest timestamp tie keeps Map insertion order"
        );
    }

    #[test]
    fn resume_parent_fallback_breaks_a_cycle_with_the_nearest_preceding_row() {
        let mut root = user_line("root");
        root.timestamp = "2026-10-03T12:00:00.000Z".into();
        let left = assistant_line("left", Some("right"), "2026-10-03T12:00:01.000Z", false);
        let right = assistant_line("right", Some("left"), "2026-10-03T12:00:02.000Z", false);
        let tip = assistant_line("tip", Some("right"), "2026-10-03T12:00:03.000Z", false);
        let loaded = loaded_transcript(vec![root, left, right, tip]);

        let (chain, _) = build_conversation_chain(&loaded, "session");
        assert_eq!(
            chain
                .iter()
                .map(|row| row.uuid.as_str())
                .collect::<Vec<_>>(),
            ["root", "left", "right", "tip"]
        );
        assert_eq!(chain[1].parent_uuid.as_deref(), Some("right"));
        assert_eq!(chain[2].parent_uuid.as_deref(), Some("left"));
    }

    #[test]
    fn pre_compact_discovered_tools_scans_single_boundary_sorted() {
        let msgs = vec![
            user_line("u1"),
            boundary_line("b1", Some(&["WebFetch", "Task", "Agent"])),
            user_line("u2"),
        ];
        assert_eq!(
            pre_compact_discovered_tools(&msgs),
            vec![
                "Agent".to_string(),
                "Task".to_string(),
                "WebFetch".to_string()
            ],
        );
    }

    #[test]
    fn pre_compact_discovered_tools_unions_and_dedups_across_boundaries() {
        // Later boundaries include earlier ones (claude's `Age` accumulates); the
        // union is idempotent + deduped.
        let msgs = vec![
            boundary_line("b1", Some(&["Task"])),
            user_line("u1"),
            boundary_line("b2", Some(&["Task", "WebFetch"])),
        ];
        assert_eq!(
            pre_compact_discovered_tools(&msgs),
            vec!["Task".to_string(), "WebFetch".to_string()],
        );
    }

    #[test]
    fn pre_compact_discovered_tools_empty_without_toolsearch_compaction() {
        // No boundary, a boundary WITHOUT the field, and a non-system line all
        // contribute nothing — the default-off common path returns empty.
        assert!(pre_compact_discovered_tools(&[user_line("u1")]).is_empty());
        assert!(pre_compact_discovered_tools(&[boundary_line("b1", None)]).is_empty());
        assert!(pre_compact_discovered_tools(&[boundary_line("b1", Some(&[]))]).is_empty());
    }

    #[test]
    fn discovered_tool_names_reads_uncompacted_lingxi_and_claude_shapes() {
        let lingxi = user_with_content(
            "u1",
            json!([{
                "type": "tool_result",
                "tool_use_id": "toolu_1",
                "content": "",
                "is_error": false,
                "content_blocks": [
                    {"type": "tool_reference", "tool_name": "mcp__x__read"}
                ]
            }]),
        );
        let claude = user_with_content(
            "u2",
            json!([{
                "type": "tool_result",
                "tool_use_id": "toolu_2",
                "content": [
                    {"type": "tool_reference", "tool_name": "mcp__y__write"}
                ]
            }]),
        );
        assert_eq!(
            discovered_tool_names(&[lingxi, claude]),
            vec!["mcp__x__read".to_string(), "mcp__y__write".to_string()]
        );
    }

    #[test]
    fn discovered_tool_names_unions_history_with_compact_carry() {
        let history = user_with_content(
            "u1",
            json!([{
                "type": "tool_result",
                "content_blocks": [
                    {"type": "tool_reference", "tool_name": "Task"}
                ]
            }]),
        );
        assert_eq!(
            discovered_tool_names(&[boundary_line("b1", Some(&["WebFetch", "Task"])), history,]),
            vec!["Task".to_string(), "WebFetch".to_string()]
        );
    }

    fn make_fs(root: &Path) -> Arc<dyn FileSystem> {
        Arc::new(NativeFileSystem::new(root.to_path_buf()))
    }

    /// Build `<lingxi_home>/projects/<sanitize(cwd)>/` and return
    /// `(tempdir, lingxi_home, cwd, project_subdir)`.
    fn setup() -> (TempDir, PathBuf, String, PathBuf) {
        let temp = TempDir::new().expect("tempdir");
        let cwd = temp.path().join("workproj").to_string_lossy().into_owned();
        let lingxi_home = temp.path().join("home");
        let project_subdir = lingxi_home.join("projects").join(project_dir_name(&cwd));
        std::fs::create_dir_all(&project_subdir).expect("mkdir");
        (temp, lingxi_home, cwd, project_subdir)
    }

    #[test]
    fn message_probes_preserve_read_errors_until_the_matching_line_or_eof() {
        struct UnreadableTail;
        impl std::io::Read for UnreadableTail {
            fn read(&mut self, _: &mut [u8]) -> std::io::Result<usize> {
                Err(std::io::Error::other("unreadable tail"))
            }
        }
        let probe = |first: &[u8], second: &[u8], until| {
            let tail = std::io::Read::chain(second, UnreadableTail);
            scan_message_marker(std::io::Read::chain(first, tail), until)
        };
        let marker_on_last_line = b"earlier line\n{\"type\":\"user\"}";
        let line = MessageProbeEnd::MatchingLine;
        let eof = MessageProbeEnd::EndOfFile;
        assert!(probe(marker_on_last_line, b"", line).is_err());
        assert!(probe(marker_on_last_line, b"\n", line).unwrap());
        assert!(probe(marker_on_last_line, b"\n", eof).is_err());
        assert!(probe(b"\"type\":\"assistant\"\n\"type\":\"user\"", b"", line).unwrap());
        assert!(scan_message_marker(marker_on_last_line.as_slice(), line).unwrap());
    }

    #[tokio::test]
    async fn global_uuid_lookup_selects_one_raw_marker_across_chunk_boundaries() {
        let (_temp, home, cwd, first_dir) = setup();
        let second_dir = home.join("projects/second");
        std::fs::create_dir(&second_dir).unwrap();
        let id = Uuid::new_v4();
        let filename = format!("{id}.jsonl");
        let first = first_dir.join(&filename);
        let second = second_dir.join(filename);
        let lookup = || resolve_session_path_in_scope(&home, &cwd, SessionDiscoveryScope::All, id);
        assert_eq!(message_presence(&first).await, MessagePresence::None);
        std::fs::write(&first, b"{\"type\":\"summary\"}\n{\"type\": \"user\"}").unwrap();
        assert_eq!(message_presence(&first).await, MessagePresence::None);
        assert!(matches!(
            lookup().await,
            Err(LoaderError::SessionNotFound { .. })
        ));

        for marker in [USER_MESSAGE_MARKER, ASSISTANT_MESSAGE_MARKER] {
            let mut bytes = vec![0xff; crate::jsonl::LITE_READ_BUF_SIZE - 1];
            bytes.extend_from_slice(marker);
            std::fs::write(&second, bytes).unwrap();
            assert_eq!(message_presence(&second).await, MessagePresence::Has);
            assert_eq!(lookup().await.unwrap(), second);
        }
        std::fs::write(&first, USER_MESSAGE_MARKER).unwrap();
        assert!(matches!(
            lookup().await,
            Err(LoaderError::AmbiguousSession { .. })
        ));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn global_uuid_lookup_follows_a_regular_transcript_symlink() {
        let (temp, home, cwd, dir) = setup();
        let id = Uuid::new_v4();
        let target = temp.path().join("saved-transcript");
        std::fs::write(&target, ASSISTANT_MESSAGE_MARKER).unwrap();
        let link = dir.join(format!("{id}.jsonl"));
        std::os::unix::fs::symlink(target, &link).unwrap();
        assert_eq!(
            resolve_session_path_in_scope(&home, &cwd, SessionDiscoveryScope::All, id)
                .await
                .unwrap(),
            link
        );
        assert_eq!(message_presence(&link).await, MessagePresence::None);
    }

    /// Write one `<uuid>.jsonl` first-user-message session (the M5-07/M5-08
    /// on-disk shape), optionally tagging it `isSidechain` and/or `teamName`,
    /// then stamp its mtime. `prompt` becomes the row's extracted title.
    fn write_session(
        dir: &Path,
        cwd: &str,
        prompt: &str,
        mtime: SystemTime,
        is_sidechain: bool,
        team_name: Option<&str>,
    ) -> Uuid {
        let uuid = Uuid::new_v4();
        let mut line = serde_json::json!({
            "type": "user",
            "uuid": uuid.to_string(),
            "parentUuid": null,
            "sessionId": uuid.to_string(),
            "timestamp": format!("{:.3}", jiff::Timestamp::try_from(mtime).unwrap()),
            "cwd": cwd,
            "version": "0.12.0",
            "isSidechain": is_sidechain,
            "userType": "external",
            "message": {"role": "user", "content": prompt},
        });
        if let Some(team) = team_name {
            line["teamName"] = serde_json::Value::String(team.to_string());
        }
        let header = json!({"type":"fixed-session-mode", "sessionId":uuid.to_string(), "sessionMode":"code", "instructionEpoch":0});
        let bytes = format!("{header}\n{}\n", serde_json::to_string(&line).unwrap());
        let path = dir.join(format!("{uuid}.jsonl"));
        std::fs::write(&path, bytes).unwrap();
        filetime::set_file_mtime(&path, filetime::FileTime::from_system_time(mtime)).unwrap();
        uuid
    }

    #[tokio::test]
    async fn excludes_sidechain_and_teamname_sessions() {
        let (temp, lingxi_home, cwd, dir) = setup();
        let base = SystemTime::now();
        // Newer mtimes for the hidden rows ensures they would have sorted FIRST
        // if not filtered — so a passing assertion proves the filter, not luck.
        let main = write_session(&dir, &cwd, "main prompt", base, false, None);
        let _sidechain = write_session(
            &dir,
            &cwd,
            "sub-agent transcript",
            base + Duration::from_secs(1),
            true,
            None,
        );
        let _team = write_session(
            &dir,
            &cwd,
            "team chat",
            base + Duration::from_secs(2),
            false,
            Some("squad"),
        );

        let fs = make_fs(temp.path());
        let rows = list_recent_sessions(&lingxi_home, &cwd, 5, fs)
            .await
            .expect("list");

        assert_eq!(rows.len(), 1, "sidechain + teamName sessions are hidden");
        assert_eq!(rows[0].uuid, main);
        assert_eq!(rows[0].title, "main prompt");
    }

    #[tokio::test]
    async fn empty_teamname_string_is_not_filtered() {
        // TS `if (enriched.teamName)` is a truthiness check — an empty-string
        // `teamName` is falsy and must NOT hide an otherwise-normal session.
        let (temp, lingxi_home, cwd, dir) = setup();
        let keep = write_session(&dir, &cwd, "kept", SystemTime::now(), false, Some(""));

        let fs = make_fs(temp.path());
        let rows = list_recent_sessions(&lingxi_home, &cwd, 5, fs)
            .await
            .expect("list");

        assert_eq!(rows.len(), 1, "empty teamName is falsy → not hidden");
        assert_eq!(rows[0].uuid, keep);
    }

    #[tokio::test]
    async fn all_sidechain_dir_is_empty_directory() {
        // If every candidate is a hidden sidechain, the picker has nothing to
        // show — same surface as a project dir with no `.jsonl` files.
        let (temp, lingxi_home, cwd, dir) = setup();
        let _ = write_session(&dir, &cwd, "sub a", SystemTime::now(), true, None);
        let _ = write_session(&dir, &cwd, "sub b", SystemTime::now(), true, None);

        let fs = make_fs(temp.path());
        match list_recent_sessions(&lingxi_home, &cwd, 5, fs).await {
            Err(LoaderError::EmptyDirectory) => {}
            other => panic!("expected EmptyDirectory, got {other:?}"),
        }
    }

    // ---- SESSION.5: cross-worktree resume --------------------------------

    /// Write one normal first-user-message session at `<dir>/<uuid>.jsonl` (the
    /// dir is created if missing), stamp its mtime, and return nothing — the
    /// caller supplies the `uuid` so the same session id can be planted in two
    /// worktree dirs to exercise dedupe.
    fn write_session_id(dir: &Path, uuid: Uuid, cwd: &str, prompt: &str, mtime: SystemTime) {
        std::fs::create_dir_all(dir).unwrap();
        let line = serde_json::json!({
            "type": "user",
            "uuid": uuid.to_string(),
            "parentUuid": null,
            "sessionId": uuid.to_string(),
            "timestamp": format!("{:.3}", jiff::Timestamp::try_from(mtime).unwrap()),
            "cwd": cwd,
            "version": "0.12.0",
            "isSidechain": false,
            "userType": "external",
            "message": {"role": "user", "content": prompt},
        });
        let header = json!({"type":"fixed-session-mode", "sessionId":uuid.to_string(), "sessionMode":"code", "instructionEpoch":0});
        let bytes = format!("{header}\n{}\n", serde_json::to_string(&line).unwrap());
        let path = dir.join(format!("{uuid}.jsonl"));
        std::fs::write(&path, bytes).unwrap();
        filetime::set_file_mtime(&path, filetime::FileTime::from_system_time(mtime)).unwrap();
    }

    #[test]
    fn parses_worktree_list_porcelain() {
        // The porcelain example from getWorktreePaths.ts: keep `worktree ` lines,
        // strip the prefix; ignore HEAD/branch/blank lines.
        let stdout = "worktree /Users/foo/repo\n\
                      HEAD abc123\n\
                      branch refs/heads/main\n\
                      \n\
                      worktree /Users/foo/repo-wt1\n\
                      HEAD def456\n\
                      branch refs/heads/feature\n";
        assert_eq!(
            parse_worktree_list(stdout),
            vec![
                "/Users/foo/repo".to_string(),
                "/Users/foo/repo-wt1".to_string()
            ]
        );
        // No worktree lines → empty.
        assert!(parse_worktree_list("not a porcelain output\n").is_empty());
    }

    #[tokio::test]
    async fn current_scope_does_not_implicitly_include_sibling_worktrees() {
        let temp = TempDir::new().unwrap();
        let home = temp.path().join("home");
        let current = "/native/repo/sub";
        let sibling = "/native/sibling";
        let current_id = Uuid::new_v4();
        let sibling_id = Uuid::new_v4();
        let now = SystemTime::now();
        write_session_id(
            &project_dir_for_cwd(&home, current),
            current_id,
            current,
            "current",
            now,
        );
        write_session_id(
            &project_dir_for_cwd(&home, sibling),
            sibling_id,
            sibling,
            "sibling",
            now,
        );
        let worktrees = vec!["/native/repo".to_string(), sibling.to_string()];
        let fs = make_fs(temp.path());
        let current_rows = list_recent_sessions_inner(
            &home,
            current,
            SessionDiscoveryScope::Current,
            20,
            &fs,
            &worktrees,
        )
        .await
        .unwrap();
        assert_eq!(
            current_rows.iter().map(|row| row.uuid).collect::<Vec<_>>(),
            [current_id]
        );
        let repository_rows = list_recent_sessions_inner(
            &home,
            current,
            SessionDiscoveryScope::Repository,
            20,
            &fs,
            &worktrees,
        )
        .await
        .unwrap();
        assert_eq!(repository_rows.len(), 2);
    }

    #[tokio::test]
    async fn repository_scope_keeps_current_root_aliases_and_removed_managed_worktrees() {
        let temp = TempDir::new().unwrap();
        let home = temp.path().join("home");
        let root = "/native/repo";
        let current = "/native/repo/sub";
        let orphan = "/native/repo/.lingxi/worktrees/removed";
        let linked = "/native/linked";
        let now = SystemTime::now();
        let current_id = Uuid::new_v4();
        let root_id = Uuid::new_v4();
        let orphan_id = Uuid::new_v4();
        let linked_id = Uuid::new_v4();
        for (cwd, id) in [
            (current, current_id),
            (root, root_id),
            (orphan, orphan_id),
            (linked, linked_id),
        ] {
            write_session_id(&project_dir_for_cwd(&home, cwd), id, cwd, cwd, now);
        }
        std::fs::write(
            project_dir_for_cwd(&home, root).join(".session-aliases"),
            format!("{}\n", project_dir_for_cwd(&home, linked).display()),
        )
        .unwrap();
        let rows = list_recent_sessions_inner(
            &home,
            current,
            SessionDiscoveryScope::Repository,
            20,
            &make_fs(temp.path()),
            &[root.to_string()],
        )
        .await
        .unwrap();
        let ids: HashSet<_> = rows.iter().map(|row| row.uuid).collect();
        assert_eq!(ids, HashSet::from([current_id, orphan_id, linked_id]));
        assert!(
            !ids.contains(&root_id),
            "a single repository root bucket is not implicitly a subdirectory's current bucket"
        );
    }

    #[test]
    fn deduplication_preserves_native_input_order_for_equal_sort_keys() {
        let mut first = search_row(1, 10, "first", None);
        let mut second = search_row(2, 10, "second", None);
        first.created = SystemTime::UNIX_EPOCH;
        second.created = SystemTime::UNIX_EPOCH;
        let mut rows = deduplicate_by_session_id(vec![first.clone(), second, first]);
        rows.sort();
        assert_eq!(
            rows.iter()
                .map(|row| row.title.as_str())
                .collect::<Vec<_>>(),
            ["first", "second"]
        );
    }

    fn native_fixture_path(home: &Path, path: &str) -> PathBuf {
        if let Some(suffix) = path.strip_prefix("/oracle/.claude/") {
            home.join(suffix)
        } else if let Some(suffix) = path.strip_prefix("/linked/") {
            home.join("linked").join(suffix)
        } else {
            PathBuf::from(path)
        }
    }

    #[test]
    fn native_collision_probe_requires_a_real_recorded_directory() {
        let temp = TempDir::new().unwrap();
        let base = real_path(temp.path()).unwrap();
        let a = base.join("same_path");
        let b = base.join("same-path");
        let a = a.to_string_lossy();
        let b = b.to_string_lossy();
        assert!(
            !foreign_colliding_directory(&a, &b),
            "missing recorded cwd is unverifiable"
        );
        std::fs::create_dir(a.as_ref()).unwrap();
        assert!(
            foreign_colliding_directory(&a, &b),
            "a missing target retains its raw spelling"
        );
        std::fs::create_dir(b.as_ref()).unwrap();
        assert!(foreign_colliding_directory(&a, &b));
        #[cfg(windows)]
        {
            let long = format!(r"\\?\{a}");
            assert!(foreign_colliding_directory(&long, &b));
            assert!(!foreign_colliding_directory(&long, &a));
        }
        assert!(belongs_to_worktree("/repo/child", &["/REPO".into()]));
        assert!(!belongs_to_worktree("/repository", &["/repo".into()]));
        for guarded in [
            "/net/host/a_b",
            "/Network/Servers/host/a_b",
            "/.vol/a_b",
            "\\\\host\\a_b",
        ] {
            assert!(guarded_directory_namespace(guarded, true), "{guarded}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn native_collision_route_allows_safe_local_symlinks() {
        use std::os::unix::fs::symlink;
        let temp = TempDir::new().unwrap();
        let base = std::fs::canonicalize(temp.path()).unwrap();
        let target = base.join("same-path");
        let link = base.join("same_path");
        std::fs::create_dir(&target).unwrap();
        symlink(&target, &link).unwrap();
        assert!(!guarded_directory_route(&link.to_string_lossy()));
        assert!(!foreign_colliding_directory(
            &link.to_string_lossy(),
            &target.to_string_lossy()
        ));
        let network_link = base.join("network-link");
        symlink("/net/host/workspace", &network_link).unwrap();
        assert!(guarded_directory_route(&network_link.to_string_lossy()));
    }

    #[tokio::test]
    async fn current_recovers_colliding_storage_by_each_buckets_newest_strict_cwd() {
        let temp = TempDir::new().unwrap();
        let home = temp.path().join("home");
        let base = real_path(temp.path()).unwrap();
        let cwd = base.join("project+name").to_string_lossy().into_owned();
        let other = base.join("project-name").to_string_lossy().into_owned();
        std::fs::create_dir(&cwd).unwrap();
        std::fs::create_dir(&other).unwrap();
        let current_bucket = project_dir_for_cwd(&home, &cwd);
        let recovered = home.join("projects/legacy-good");
        let rejected = home.join("projects/legacy-newest-is-other");
        let good_id = Uuid::new_v4();
        let now = SystemTime::now();
        write_session_id(&current_bucket, Uuid::new_v4(), &other, "foreign", now);
        write_session_id(&recovered, good_id, &cwd, "recovered", now);
        write_session_id(&rejected, Uuid::new_v4(), &cwd, "older own", now);
        write_session_id(
            &rejected,
            Uuid::new_v4(),
            &other,
            "newer foreign",
            now + Duration::from_secs(1),
        );
        let rows = list_recent_sessions_inner(
            &home,
            &cwd,
            SessionDiscoveryScope::Current,
            20,
            &make_fs(temp.path()),
            &[],
        )
        .await
        .unwrap();
        assert_eq!(
            rows.iter().map(|row| row.uuid).collect::<Vec<_>>(),
            [good_id]
        );
        assert_eq!(rows[0].workspace_path.as_deref(), Some(cwd.as_str()));
    }

    #[tokio::test]
    async fn native_current_zero_and_repository_bucket_limits_are_preserved() {
        let temp = TempDir::new().unwrap();
        let home = temp.path().join("home");
        let current = "/native/current";
        let current_bucket = project_dir_for_cwd(&home, current);
        let linked = project_dir_for_cwd(&home, "/native/linked");
        let orphan = project_dir_for_cwd(&home, "/native/current/.lingxi/worktrees/removed");
        let now = SystemTime::now();
        for directory in [&current_bucket, &linked, &orphan] {
            for index in 0..2 {
                write_session_id(
                    directory,
                    Uuid::new_v4(),
                    if directory == &current_bucket {
                        current
                    } else {
                        "/native/linked"
                    },
                    "session",
                    if directory == &linked {
                        now
                    } else {
                        now + Duration::from_secs(index)
                    },
                );
            }
        }
        let fs = make_fs(temp.path());
        let without_alias =
            list_recent_sessions_inner(&home, current, SessionDiscoveryScope::Current, 0, &fs, &[])
                .await
                .unwrap();
        assert_eq!(without_alias.len(), 2);
        std::fs::write(
            current_bucket.join(".session-aliases"),
            format!("{}\n", linked.display()),
        )
        .unwrap();
        let with_alias =
            list_recent_sessions_inner(&home, current, SessionDiscoveryScope::Current, 0, &fs, &[])
                .await
                .unwrap();
        assert!(with_alias.is_empty());
        let repository = list_recent_sessions_inner(
            &home,
            current,
            SessionDiscoveryScope::Repository,
            1,
            &fs,
            &[current.to_string()],
        )
        .await
        .unwrap();
        let uncapped = list_recent_sessions_inner(
            &home,
            current,
            SessionDiscoveryScope::Repository,
            0,
            &fs,
            &[current.to_string()],
        )
        .await
        .unwrap();
        assert_eq!(uncapped.len(), 6);
        let mut seen_buckets = HashSet::new();
        let expected: Vec<_> = uncapped
            .into_iter()
            .filter(|row| {
                let bucket = row.path.parent().unwrap();
                bucket == current_bucket.as_path() || seen_buckets.insert(bucket.to_owned())
            })
            .collect();
        assert_eq!(expected.len(), 4);
        assert_eq!(repository, expected);
    }

    #[tokio::test]
    async fn explicit_alias_is_not_filtered_as_a_current_directory_collision() {
        let temp = TempDir::new().unwrap();
        let home = temp.path().join("home");
        let current = temp.path().join("same-path").to_string_lossy().into_owned();
        let other = temp.path().join("same_path");
        std::fs::create_dir(&current).unwrap();
        std::fs::create_dir(&other).unwrap();
        let alias = temp
            .path()
            .join("imported")
            .join(project_dir_name(&current));
        let current_bucket = project_dir_for_cwd(&home, &current);
        let own_id = Uuid::new_v4();
        let alias_id = Uuid::new_v4();
        write_session_id(&current_bucket, own_id, &current, "own", SystemTime::now());
        write_session_id(
            &alias,
            alias_id,
            &other.to_string_lossy(),
            "linked",
            SystemTime::now(),
        );
        std::fs::write(
            current_bucket.join(".session-aliases"),
            format!("{}\n", alias.display()),
        )
        .unwrap();
        let rows = list_recent_sessions_inner(
            &home,
            &current,
            SessionDiscoveryScope::Current,
            20,
            &make_fs(temp.path()),
            &[],
        )
        .await
        .unwrap();
        assert_eq!(
            rows.iter().map(|row| row.uuid).collect::<HashSet<_>>(),
            HashSet::from([own_id, alias_id])
        );
    }

    #[tokio::test]
    async fn picker_deduplicates_physical_mtime_before_logical_timestamp_enrichment() {
        let temp = TempDir::new().unwrap();
        let home = temp.path().join("home");
        let current = "/workspace/A";
        let sibling = "/workspace/B";
        let id = Uuid::new_v4();
        let current_bucket = project_dir_for_cwd(&home, current);
        let sibling_bucket = project_dir_for_cwd(&home, sibling);
        for (bucket, cwd, physical, logical) in [
            (&current_bucket, current, 100, 10),
            (&sibling_bucket, sibling, 90, 80),
        ] {
            let physical = SystemTime::UNIX_EPOCH + Duration::from_secs(physical);
            write_session_id(bucket, id, cwd, "copy", physical);
            let path = bucket.join(format!("{id}.jsonl"));
            let contents = std::fs::read_to_string(&path).unwrap();
            let (header, row) = contents.split_once('\n').unwrap();
            let mut row: Value = serde_json::from_str(row).unwrap();
            row["timestamp"] = json!(format!(
                "{:.3}",
                jiff::Timestamp::try_from(SystemTime::UNIX_EPOCH + Duration::from_secs(logical))
                    .unwrap()
            ));
            std::fs::write(&path, format!("{header}\n{row}\n")).unwrap();
            filetime::set_file_mtime(&path, filetime::FileTime::from_system_time(physical))
                .unwrap();
        }
        std::fs::write(
            current_bucket.join(".session-aliases"),
            format!("{}\n", sibling_bucket.display()),
        )
        .unwrap();
        let roots = [current.to_string(), sibling.to_string()];
        for scope in [
            SessionDiscoveryScope::Current,
            SessionDiscoveryScope::Repository,
        ] {
            let rows = list_recent_sessions_inner(
                &home,
                current,
                scope,
                20,
                &make_fs(temp.path()),
                &roots,
            )
            .await
            .unwrap();
            assert_eq!(rows.len(), 1);
            assert_eq!(rows[0].path, current_bucket.join(format!("{id}.jsonl")));
            assert_eq!(
                rows[0].modified,
                SystemTime::UNIX_EPOCH + Duration::from_secs(10)
            );
            let found =
                find_session_inner(&home, current, scope, id, &make_fs(temp.path()), &roots)
                    .await
                    .unwrap();
            assert_eq!(found.sessions[0].path, rows[0].path);
        }
        assert_eq!(
            select_session_path_across_worktrees(&home, current, id, &roots)
                .await
                .unwrap(),
            sibling_bucket.join(format!("{id}.jsonl")),
            "the explicit legacy union loader retains logical-activity selection",
        );
    }

    #[test]
    fn native_307_g9_fixture_uses_physical_mtime_and_original_identity() {
        let fixture: Value = serde_json::from_str(include_str!(
            "../../tests/fixtures/workspace_session_2_1_307.json"
        ))
        .unwrap();
        for case in fixture["dedup_cases"].as_array().unwrap() {
            let candidates = case["input"]
                .as_array()
                .unwrap()
                .iter()
                .filter_map(|row| {
                    let stem = row["session_id"]
                        .as_str()
                        .filter(|stem| crate::jsonl::validate_uuid(stem))?;
                    Some(CatalogCandidate {
                        uuid: Uuid::parse_str(stem).unwrap(),
                        path: PathBuf::from(row["tag"].as_str().unwrap_or(stem)),
                        stem: stem.to_string(),
                        file_modified: SystemTime::UNIX_EPOCH
                            + Duration::from_millis(row["modified_ms"].as_u64().unwrap()),
                        file_created: SystemTime::UNIX_EPOCH
                            + Duration::from_millis(row["created_ms"].as_u64().unwrap()),
                        cache_revision: None,
                        alias_capture: None,
                    })
                })
                .collect();
            let actual = deduplicate_catalog_candidates(candidates);
            let expected = case["expected"].as_array().unwrap();
            assert_eq!(actual.len(), expected.len(), "{}", case["name"]);
            for (actual, expected) in actual.iter().zip(expected) {
                assert_eq!(
                    actual.stem,
                    expected["session_id"].as_str().unwrap(),
                    "{}",
                    case["name"]
                );
                assert_eq!(
                    actual
                        .file_modified
                        .duration_since(SystemTime::UNIX_EPOCH)
                        .unwrap()
                        .as_millis(),
                    u128::from(expected["modified_ms"].as_u64().unwrap())
                );
                assert_eq!(
                    actual
                        .file_created
                        .duration_since(SystemTime::UNIX_EPOCH)
                        .unwrap()
                        .as_millis(),
                    u128::from(expected["created_ms"].as_u64().unwrap())
                );
                if let Some(tag) = expected["tag"].as_str() {
                    assert_eq!(actual.path, PathBuf::from(tag), "{}", case["name"]);
                }
            }
        }
    }

    #[tokio::test]
    async fn cli_flag_uses_current_full_parser_while_repository_picker_uses_newest_copy() {
        let temp = TempDir::new().unwrap();
        let home = temp.path().join("home");
        let current = "/workspace/A";
        let sibling = "/workspace/W";
        let id = Uuid::new_v4();
        let now = SystemTime::now();
        let current_bucket = project_dir_for_cwd(&home, current);
        write_session_id(&current_bucket, id, current, "current", now);
        write_session_id(
            &project_dir_for_cwd(&home, sibling),
            id,
            sibling,
            "newer sibling",
            now + Duration::from_secs(5),
        );
        let path = current_bucket.join(format!("{id}.jsonl"));
        let source = std::fs::read_to_string(&path)
            .unwrap()
            .replace("\"type\":\"user\"", "\"type\": \"user\"");
        std::fs::write(&path, &source).unwrap();
        let roots = [current.to_string(), sibling.to_string()];
        let selected =
            resolve_cli_transcript_source(&home, current, &id.to_string(), None, async {
                panic!("a local session should resolve without discovering Git worktrees")
            })
            .await
            .unwrap()
            .unwrap();
        assert_eq!(selected.0, path);
        assert_eq!(selected.1, source);
        let rows = list_recent_sessions_inner(
            &home,
            current,
            SessionDiscoveryScope::Repository,
            20,
            &make_fs(temp.path()),
            &roots,
        )
        .await
        .unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(
            rows[0].path,
            project_dir_for_cwd(&home, sibling).join(format!("{id}.jsonl"))
        );
    }

    #[tokio::test]
    async fn cli_flag_does_not_prioritize_picker_aliases_over_global_ambiguity() {
        let temp = TempDir::new().unwrap();
        let home = temp.path().join("home");
        let current = "/workspace/A";
        let linked = project_dir_for_cwd(&home, "/workspace/B");
        let unrelated = project_dir_for_cwd(&home, "/workspace/C");
        let id = Uuid::new_v4();
        write_session_id(&linked, id, "/workspace/B", "linked", SystemTime::now());
        write_session_id(&unrelated, id, "/workspace/C", "other", SystemTime::now());
        let current_bucket = project_dir_for_cwd(&home, current);
        std::fs::create_dir_all(&current_bucket).unwrap();
        std::fs::write(
            current_bucket.join(".session-aliases"),
            format!("{}\n", linked.display()),
        )
        .unwrap();
        assert!(
            resolve_cli_transcript_source(&home, current, &id.to_string(), None, async {
                Vec::new()
            })
            .await
            .unwrap()
            .is_none()
        );
        let rows = list_recent_sessions_inner(
            &home,
            current,
            SessionDiscoveryScope::Current,
            20,
            &make_fs(temp.path()),
            &[],
        )
        .await
        .unwrap();
        assert_eq!(rows[0].path, linked.join(format!("{id}.jsonl")));
    }

    #[tokio::test]
    async fn cli_repository_fallback_tries_the_containing_worktree_before_primary() {
        let temp = TempDir::new().unwrap();
        let home = temp.path().join("home");
        let primary = "/workspace/P";
        let linked = "/linked/W";
        let current = "/linked/W/subdirectory";
        let id = Uuid::new_v4();
        write_session_id(
            &project_dir_for_cwd(&home, primary),
            id,
            primary,
            "primary",
            SystemTime::now(),
        );
        let linked_bucket = project_dir_for_cwd(&home, linked);
        write_session_id(&linked_bucket, id, linked, "linked", SystemTime::now());
        let roots = vec![primary.to_string(), linked.to_string()];
        assert_eq!(cli_worktree_order(current, &roots), [linked, primary]);
        let mut discovered = false;
        let selected =
            resolve_cli_transcript_source(&home, current, &id.to_string(), None, async {
                discovered = true;
                roots
            })
            .await
            .unwrap()
            .unwrap();
        assert!(discovered);
        assert_eq!(selected.0, linked_bucket.join(format!("{id}.jsonl")));
    }

    #[tokio::test]
    async fn cli_reader_errors_propagate_without_repository_fallback() {
        let temp = TempDir::new().unwrap();
        let home = temp.path().join("home");
        let current = "/workspace/A";
        let sibling = "/workspace/W";
        let id = Uuid::new_v4();
        std::fs::create_dir_all(project_dir_for_cwd(&home, current).join(format!("{id}.jsonl")))
            .unwrap();
        write_session_id(
            &project_dir_for_cwd(&home, sibling),
            id,
            sibling,
            "usable",
            SystemTime::now(),
        );
        let result = resolve_cli_transcript_source(&home, current, &id.to_string(), None, async {
            panic!("a local read error should stop worktree discovery")
        })
        .await;
        assert!(matches!(result, Err(LoaderError::Io { .. })));
    }

    #[test]
    fn cli_worktree_sort_matches_native_locale_punctuation_and_case() {
        let roots = ["/p/foo-2", "/p/foo_2", "/p/A", "/p/a"].map(str::to_string);
        assert_eq!(
            cli_worktree_order("/unrelated", &roots),
            ["/p/a", "/p/A", "/p/foo_2", "/p/foo-2"]
        );
    }

    #[tokio::test]
    async fn native_307_job_uuid_fixture_preserves_priority_and_false_candidates() {
        let fixture: Value = serde_json::from_str(include_str!(
            "../../tests/fixtures/workspace_session_2_1_307.json"
        ))
        .unwrap();
        let mut exercised = 0;
        for case in fixture["uuid_resolution_cases"].as_array().unwrap() {
            let input = &case["input"];
            let transcripts = input["transcripts"].as_array().cloned().unwrap_or_default();
            // Native's injected I/O and realpath results are covered by its VM
            // oracle. This replay exercises actual local files; uppercase
            // lookup is separate because macOS can use case-insensitive APFS.
            if input.get("realpath_result").is_some()
                || input.get("project_directory_error").is_some()
                || case["name"] == "uppercase_UUID_is_valid_but_filename_lookup_preserves_case"
                || transcripts.iter().any(|row| {
                    ["lstat_error", "open_error", "stream_error"]
                        .iter()
                        .any(|key| row.get(key).is_some())
                })
            {
                continue;
            }
            let temp = TempDir::new().unwrap();
            let home = temp.path().join("home");
            for directory in input["project_directories"].as_array().unwrap() {
                let path = home
                    .join("projects")
                    .join(directory["name"].as_str().unwrap());
                if directory["is_directory"].as_bool().unwrap() {
                    std::fs::create_dir_all(path).unwrap();
                } else {
                    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
                    std::fs::write(path, "").unwrap();
                }
            }
            for row in transcripts {
                let path = native_fixture_path(&home, row["path"].as_str().unwrap());
                if row["kind"] == "directory" {
                    std::fs::create_dir_all(path).unwrap();
                } else {
                    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
                    std::fs::write(path, row["utf8"].as_str().unwrap()).unwrap();
                }
            }
            let roots = input["repository_paths"]
                .as_array()
                .into_iter()
                .flatten()
                .map(|root| root.as_str().unwrap().to_string())
                .collect::<Vec<_>>();
            let options = JobTranscriptResolveOptions {
                link_scan_path: input["link_scan_path"]
                    .as_str()
                    .map(|path| native_fixture_path(&home, path)),
                cross_worktree: input["cross_worktree"].as_bool().unwrap_or(true),
            };
            let actual = resolve_job_transcript_raw_inner(
                &home,
                input["current_dir"].as_str().unwrap(),
                input["session_id"].as_str().unwrap(),
                &options,
                &roots,
            )
            .await
            .unwrap();
            let expected = &case["expected"]["resolution"];
            assert_eq!(
                actual.path,
                native_fixture_path(&home, expected["path"].as_str().unwrap()),
                "{}",
                case["name"]
            );
            assert_eq!(
                actual.has_messages,
                expected["hasMessages"].as_bool().unwrap(),
                "{}",
                case["name"]
            );
            exercised += 1;
        }
        assert!(exercised >= 18, "the native local-file UUID cases must run");
    }

    #[tokio::test]
    async fn transcript_windows_match_independent_byte_slices() {
        let temp = TempDir::new().unwrap();
        let path = temp.path().join("session.jsonl");
        let window = crate::jsonl::LITE_READ_BUF_SIZE;
        for len in [
            window - 1,
            window,
            window + 1,
            window + 17,
            2 * window,
            2 * window + 1,
        ] {
            let mut bytes = (0..len).map(|i| b'a' + (i % 26) as u8).collect::<Vec<_>>();
            if len > window {
                bytes[window - 1..=window].copy_from_slice("é".as_bytes());
            }
            std::fs::write(&path, &bytes).unwrap();
            let (head, tail, complete) = transcript_windows(&path).await.unwrap();
            assert_eq!(head, String::from_utf8_lossy(&bytes[..len.min(window)]));
            assert_eq!(
                tail,
                String::from_utf8_lossy(&bytes[len.saturating_sub(window)..])
            );
            assert_eq!(complete, len <= window);
        }
    }

    #[tokio::test]
    async fn native_307_kbn_fixture_verifies_regular_jsonl_head_and_tail() {
        let fixture: Value = serde_json::from_str(include_str!(
            "../../tests/fixtures/workspace_session_2_1_307.json"
        ))
        .unwrap();
        let mut exercised = 0;
        for case in fixture["kbn_cases"].as_array().unwrap() {
            let input = &case["input"];
            let files = input["probe_files"].as_array().unwrap();
            if files
                .iter()
                .any(|file| file.get("open_error").is_some() || file.get("read_error").is_some())
            {
                continue;
            }
            assert_eq!(input["case_insensitive"], false);
            let temp = TempDir::new().unwrap();
            let home = temp.path().join("home");
            let directory = native_fixture_path(&home, input["project_dir"].as_str().unwrap());
            std::fs::create_dir_all(&directory).unwrap();
            for file in files {
                let path = native_fixture_path(&home, file["path"].as_str().unwrap());
                std::fs::create_dir_all(path.parent().unwrap()).unwrap();
                if file["kind"] == "directory" {
                    std::fs::create_dir_all(path).unwrap();
                } else if file["kind"] == "symlink" {
                    let target = temp.path().join("symlink-target");
                    std::fs::write(&target, file["utf8"].as_str().unwrap()).unwrap();
                    #[cfg(unix)]
                    std::os::unix::fs::symlink(target, path).unwrap();
                    #[cfg(not(unix))]
                    continue;
                } else {
                    std::fs::write(path, file["utf8"].as_str().unwrap()).unwrap();
                }
            }
            assert_eq!(
                bucket_matches_worktree_root(&directory, input["target_root"].as_str().unwrap())
                    .await,
                case["expected"]["matches"].as_bool().unwrap(),
                "{}",
                case["name"]
            );
            exercised += 1;
        }
        assert_eq!(exercised, 15);
    }

    #[tokio::test]
    async fn truncated_repository_prefix_requires_native_cwd_verification() {
        let temp = TempDir::new().unwrap();
        let home = temp.path().join("home");
        let current = "/native/current";
        let root = format!("/native/{}", "a".repeat(220));
        let name = project_dir_name(&root);
        let prefix = &name[..MAX_SANITIZED_LENGTH];
        let good_bucket = home.join("projects").join(format!("{prefix}-old-good"));
        let bad_bucket = home.join("projects").join(format!("{prefix}-old-bad"));
        let current_id = Uuid::new_v4();
        let good_id = Uuid::new_v4();
        let bad_id = Uuid::new_v4();
        let now = SystemTime::now();
        write_session_id(
            &project_dir_for_cwd(&home, current),
            current_id,
            current,
            "current",
            now,
        );
        write_session_id(&good_bucket, good_id, &root, "verified", now);
        write_session_id(&bad_bucket, bad_id, &format!("{root}x"), "wrong root", now);
        let roots = [current.to_string(), root.clone()];
        let rows = list_recent_sessions_inner(
            &home,
            current,
            SessionDiscoveryScope::Repository,
            20,
            &make_fs(temp.path()),
            &roots,
        )
        .await
        .unwrap();
        assert_eq!(
            rows.iter().map(|row| row.uuid).collect::<HashSet<_>>(),
            HashSet::from([current_id, good_id]),
        );
        // Kbn probes every regular .jsonl filename, not only UUID transcripts.
        std::fs::write(
            bad_bucket.join("not-a-uuid.jsonl"),
            format!("{}\n", json!({"type":"relocated", "relocatedCwd":root})),
        )
        .unwrap();
        assert!(bucket_matches_worktree_root(&bad_bucket, &root).await);
        let recovered = project_directories_for_cwd(&home, &root).await;
        assert!(recovered.contains(&good_bucket));
        assert!(recovered.contains(&bad_bucket));
        let current_rows = list_recent_sessions_inner(
            &home,
            &root,
            SessionDiscoveryScope::Current,
            20,
            &make_fs(temp.path()),
            &[],
        )
        .await
        .unwrap();
        assert!(
            !current_rows.is_empty(),
            "rRe recovers a verified legacy suffix for Current"
        );
    }

    #[tokio::test]
    async fn repository_root_at_200_units_has_no_generic_subdirectory_prefix() {
        let temp = TempDir::new().unwrap();
        let home = temp.path().join("home");
        let root = format!("/{}", "a".repeat(199));
        assert_eq!(project_dir_name(&root).len(), MAX_SANITIZED_LENGTH);
        let child = home
            .join("projects")
            .join(format!("{}-child", project_dir_name(&root)));
        std::fs::create_dir_all(&child).unwrap();
        let mut selected = Vec::new();
        append_repository_project_dirs(&home.join("projects"), &mut selected, &[root])
            .await
            .unwrap();
        assert!(selected.is_empty());
    }

    #[test]
    fn worktree_dir_match_rule() {
        // `dirName === prefix` and `dirName.startsWith(prefix + '-')` match…
        assert!(worktree_dir_matches("-x-repo", "-x-repo")); // exact
        assert!(worktree_dir_matches("-x-repo-sub", "-x-repo")); // subdir (prefix + '-')
                                                                 // …but a bare prefix-extension (no `-` boundary) must NOT match.
        assert!(!worktree_dir_matches("-x-repository", "-x-repo"));
        assert!(!worktree_dir_matches("-y-other", "-x-repo"));
    }

    #[tokio::test]
    async fn git_unavailable_returns_no_worktrees() {
        // A throwaway dir that is not a git repo → empty (git non-zero / errors
        // out / single worktree all collapse to the same "behave as before").
        let temp = TempDir::new().unwrap();
        assert!(git_worktree_paths(&temp.path().to_string_lossy())
            .await
            .is_empty());
    }

    #[tokio::test]
    async fn single_worktree_scans_only_cwd_dir() {
        // `list_recent_sessions_inner` with an EMPTY worktree slice must behave
        // exactly like the pre-SESSION.5 single-dir scan: only the cwd's project
        // dir is consulted, sibling dirs are ignored.
        let (temp, lingxi_home, cwd, dir) = setup();
        let base = SystemTime::now();
        let main = write_session(&dir, &cwd, "main", base, false, None);

        // A sibling worktree dir exists on disk but must be invisible here.
        let sibling = lingxi_home
            .join("projects")
            .join(project_dir_name("/other/wt"));
        let _hidden = {
            let u = Uuid::new_v4();
            write_session_id(&sibling, u, "/other/wt", "sibling", base);
            u
        };

        let fs = make_fs(temp.path());
        let rows = list_recent_sessions_inner(
            &lingxi_home,
            &cwd,
            SessionDiscoveryScope::Current,
            5,
            &fs,
            &[],
        )
        .await
        .expect("list");
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].uuid, main);
    }

    #[tokio::test]
    async fn print_discovery_is_scoped_and_does_not_poison_the_picker_cache() {
        let (temp, home, cwd, dir) = setup();
        let id = write_session(&dir, &cwd, "print", SystemTime::now(), false, None);
        let path = dir.join(format!("{id}.jsonl"));
        let mut rows = String::new();
        for line in std::fs::read_to_string(&path).unwrap().lines() {
            let mut row: serde_json::Value = serde_json::from_str(line).unwrap();
            if row["type"] == "user" {
                row["entrypoint"] = json!("sdk-cli");
            }
            rows.push_str(&row.to_string());
            rows.push('\n');
        }
        assert!(rows.contains("sdk-cli"));
        std::fs::write(&path, rows).unwrap();
        let fs = make_fs(temp.path());
        let list = || {
            list_recent_sessions_in_scope_with_mode(
                &home,
                &cwd,
                SessionDiscoveryScope::Current,
                1,
                fs.clone(),
                Some(SessionMode::Code),
            )
        };
        let default_is_sdk = sdk_entrypoint();
        let (headless, picker) = tokio::join!(with_sdk_discovery(list()), list());
        assert_eq!(headless.unwrap().sessions[0].uuid, id);
        assert_eq!(sdk_entrypoint(), default_is_sdk);
        if !default_is_sdk {
            for result in [picker, list().await] {
                match result {
                    Ok(catalog) => assert!(catalog.sessions.is_empty()),
                    Err(LoaderError::EmptyDirectory) => {}
                    Err(error) => panic!("unexpected catalog error: {error}"),
                }
            }
        }
    }

    #[tokio::test]
    async fn mode_filter_precedes_catalog_limit_even_after_two_hundred_other_sessions() {
        let (temp, home, cwd, dir) = setup();
        let base = SystemTime::now() - Duration::from_secs(3_600);
        let chat = write_session(&dir, &cwd, "older chat", base, false, None);
        let path = dir.join(format!("{chat}.jsonl"));
        let source = std::fs::read_to_string(&path).unwrap();
        let (_, rows) = source.split_once('\n').unwrap();
        let header = json!({"type":"fixed-session-mode", "sessionId":chat.to_string(), "sessionMode":"chat", "instructionEpoch":0});
        std::fs::write(&path, format!("{header}\n{rows}")).unwrap();
        filetime::set_file_mtime(&path, filetime::FileTime::from_system_time(base)).unwrap();
        for index in 0..205 {
            write_session(
                &dir,
                &cwd,
                &format!("code {index}"),
                base + Duration::from_secs(index + 1),
                false,
                None,
            );
        }
        let catalog = list_recent_sessions_in_scope_with_worktrees_and_mode(
            &home,
            &cwd,
            SessionDiscoveryScope::Current,
            20,
            make_fs(temp.path()),
            &[],
            Some(SessionMode::Chat),
        )
        .await
        .unwrap();
        assert_eq!(catalog.sessions.len(), 1);
        assert_eq!(catalog.sessions[0].uuid, chat);
    }

    #[tokio::test]
    async fn mode_filter_precedes_same_uuid_source_deduplication() {
        let (temp, home, cwd, dir) = setup();
        let id = Uuid::new_v4();
        let older = SystemTime::now() - Duration::from_secs(20);
        let newer = older + Duration::from_secs(10);
        write_session_id(&dir, id, &cwd, "code source", older);
        let code_path = dir.join(format!("{id}.jsonl"));
        let other = home.join("projects").join("other-project");
        write_session_id(&other, id, &cwd, "chat source", newer);
        let chat_path = other.join(format!("{id}.jsonl"));
        let source = std::fs::read_to_string(&chat_path).unwrap();
        let (_, rows) = source.split_once('\n').unwrap();
        let header = json!({"type":"fixed-session-mode", "sessionId":id.to_string(), "sessionMode":"chat", "instructionEpoch":0});
        std::fs::write(&chat_path, format!("{header}\n{rows}")).unwrap();
        filetime::set_file_mtime(&chat_path, filetime::FileTime::from_system_time(newer)).unwrap();
        let catalog = list_recent_sessions_in_scope_with_worktrees_and_mode(
            &home,
            &cwd,
            SessionDiscoveryScope::All,
            1,
            make_fs(temp.path()),
            &[],
            Some(SessionMode::Code),
        )
        .await
        .unwrap();
        assert_eq!(catalog.sessions.len(), 1);
        assert_eq!(catalog.sessions[0].path, code_path);
        assert_eq!(catalog.sessions[0].mode, SessionMode::Code);
    }

    #[tokio::test]
    async fn find_session_returns_the_catalog_row_without_its_siblings() {
        let (temp, lingxi_home, cwd, dir) = setup();
        let base = SystemTime::now();
        let older = write_session(&dir, &cwd, "older", base, false, None);
        let newer = write_session(
            &dir,
            &cwd,
            "newer",
            base + std::time::Duration::from_secs(5),
            false,
            None,
        );
        let fs = make_fs(temp.path());
        let full = list_recent_sessions_inner(
            &lingxi_home,
            &cwd,
            SessionDiscoveryScope::Current,
            5,
            &fs,
            &[],
        )
        .await
        .expect("list");
        assert_eq!(full.len(), 2);

        for id in [older, newer] {
            let found = find_session_inner(
                &lingxi_home,
                &cwd,
                SessionDiscoveryScope::Current,
                id,
                &fs,
                &[],
            )
            .await
            .expect("find");
            let expected = full.iter().find(|row| row.uuid == id).expect("listed");
            assert_eq!(found.sessions.len(), 1);
            assert_eq!(found.sessions[0].uuid, expected.uuid);
            assert_eq!(found.sessions[0].title, expected.title);
            assert_eq!(found.sessions[0].message_count, expected.message_count);
            assert_eq!(found.sessions[0].path, expected.path);
        }

        // A session without a row answers as the full catalog does: an empty
        // listing while other sessions are readable, even when the session
        // itself is a skipped, unreadable transcript...
        let corrupt = Uuid::new_v4();
        std::fs::write(
            dir.join(format!("{corrupt}.jsonl")),
            format!(
                "{{\"type\":\"user\",\"sessionId\":\"{corrupt}\",\"cwd\":\"{cwd}\",\"uuid\":\n"
            ),
        )
        .unwrap();
        for id in [corrupt, Uuid::new_v4()] {
            let found = find_session_inner(
                &lingxi_home,
                &cwd,
                SessionDiscoveryScope::Current,
                id,
                &fs,
                &[],
            )
            .await
            .expect("other sessions are readable");
            assert!(found.sessions.is_empty());
        }
        // ...and the catalog's own error once nothing is readable.
        std::fs::remove_file(dir.join(format!("{older}.jsonl"))).unwrap();
        std::fs::remove_file(dir.join(format!("{newer}.jsonl"))).unwrap();
        let full = list_recent_sessions_inner_with_diagnostics(
            &lingxi_home,
            &cwd,
            SessionDiscoveryScope::Current,
            5,
            &fs,
            &[],
            None,
            None,
        )
        .await;
        let found = find_session_inner(
            &lingxi_home,
            &cwd,
            SessionDiscoveryScope::Current,
            Uuid::new_v4(),
            &fs,
            &[],
        )
        .await;
        assert!(matches!(full, Err(LoaderError::Io { .. })));
        assert!(matches!(found, Err(LoaderError::Io { .. })));
    }

    #[tokio::test]
    async fn exact_source_description_refreshes_a_concurrently_appended_transcript() {
        use std::io::Write;

        let (_temp, home, cwd, dir) = setup();
        let id = write_session(&dir, &cwd, "selected", SystemTime::now(), false, None);
        let source = dir.join(format!("{id}.jsonl"));
        let result = describe_session_source_inner(
            &home,
            &cwd,
            SessionDiscoveryScope::Current,
            &source,
            id,
            || {
                let row = json!({
                    "type": "assistant", "uuid": Uuid::new_v4(), "parentUuid": id,
                    "sessionId": id, "cwd": cwd,
                    "timestamp": jiff::Timestamp::now().display_with_offset(jiff::tz::Offset::UTC).to_string(),
                    "message": {"role":"assistant", "content":[{"type":"text", "text":"saved while describing"}]}
                });
                writeln!(std::fs::OpenOptions::new().append(true).open(&source).unwrap(), "{row}").unwrap();
            },
        )
        .await
        .expect("normal transcript append must not make an exact Local App source unavailable");
        assert_eq!(result.metadata.path, source);
        assert_eq!(result.metadata.uuid, id);
        assert_eq!(result.metadata.message_count, 2);
    }

    #[tokio::test]
    async fn exact_source_description_rechecks_colliding_scope_after_concurrent_relocation() {
        use std::io::Write;

        let (temp, home, _, _) = setup();
        let cwd = temp.path().join("work-proj").to_string_lossy().into_owned();
        std::fs::create_dir_all(&cwd).unwrap();
        let dir = home.join("projects").join(project_dir_name(&cwd));
        std::fs::create_dir_all(&dir).unwrap();
        let id = write_session(&dir, &cwd, "selected", SystemTime::now(), false, None);
        let source = dir.join(format!("{id}.jsonl"));
        let other = temp.path().join("work/proj");
        std::fs::create_dir_all(&other).unwrap();
        let result = describe_session_source_inner(
            &home,
            &cwd,
            SessionDiscoveryScope::Current,
            &source,
            id,
            || {
                let row = json!({"type":"relocated", "sessionId":id, "relocatedCwd":other});
                writeln!(
                    std::fs::OpenOptions::new()
                        .append(true)
                        .open(&source)
                        .unwrap(),
                    "{row}"
                )
                .unwrap();
            },
        )
        .await;
        assert!(
            matches!(result, Err(LoaderError::SessionNotFound { .. })),
            "a refreshed append must not keep authority for the previous workspace: {}",
            result
                .err()
                .map(|error| error.to_string())
                .unwrap_or_else(|| "accepted".into())
        );
    }

    #[tokio::test]
    async fn exact_source_description_rejects_a_same_inode_rewrite_during_capture() {
        let (_temp, home, cwd, dir) = setup();
        let id = write_session(&dir, &cwd, "selected", SystemTime::now(), false, None);
        let source = dir.join(format!("{id}.jsonl"));
        let result = describe_session_source_inner(
            &home,
            &cwd,
            SessionDiscoveryScope::Current,
            &source,
            id,
            || {
                let content = std::fs::read_to_string(&source).unwrap();
                std::fs::write(&source, content.replace("selected", "rewritten")).unwrap();
            },
        )
        .await;
        assert!(matches!(result, Err(LoaderError::Io { .. })));
    }

    #[tokio::test]
    async fn exact_source_description_rejects_same_bytes_replaced_during_capture() {
        let (_temp, home, cwd, dir) = setup();
        let id = write_session(&dir, &cwd, "selected", SystemTime::now(), false, None);
        let source = dir.join(format!("{id}.jsonl"));
        let replacement = dir.join("replacement");
        let old = dir.join("old");
        let bytes = std::fs::read(&source).unwrap();
        std::fs::write(&replacement, &bytes).unwrap();
        let target = source.clone();
        let result = describe_session_source_inner(
            &home,
            &cwd,
            SessionDiscoveryScope::Current,
            &source,
            id,
            || {
                std::fs::rename(&target, &old).unwrap();
                std::fs::rename(&replacement, &target).unwrap();
            },
        )
        .await;
        assert!(
            result.is_err(),
            "a new inode must not inherit the captured authority"
        );
        assert_eq!(std::fs::read(source).unwrap(), bytes);
    }

    #[tokio::test]
    async fn cwd_alias_rechecks_the_parsed_source_after_concurrent_relocation() {
        let (temp, _, original_cwd, dir) = setup();
        let target_b = temp.path().join("B");
        let target_c = temp.path().join("C");
        std::fs::create_dir_all(&target_b).unwrap();
        std::fs::create_dir_all(&target_c).unwrap();
        let id = write_session(&dir, &original_cwd, "test", SystemTime::now(), false, None);
        let path = dir.join(format!("{id}.jsonl"));
        let initial = std::fs::read_to_string(&path).unwrap();
        let marker_b = json!({"type":"relocated", "sessionId":id, "relocatedCwd":target_b});
        std::fs::write(&path, format!("{initial}{marker_b}\n")).unwrap();
        let aliases = vec![(path.clone(), target_b.clone())];
        let fs = make_fs(temp.path());
        let mut candidates = Vec::new();
        collect_cwd_aliases(&aliases, &fs, &mut candidates, None).await;
        assert_eq!(candidates.len(), 1);

        // Simulate /cd completing between candidate admission and parsing.
        let captured = std::fs::read_to_string(&path).unwrap();
        let marker_c = json!({"type":"relocated", "sessionId":id, "relocatedCwd":target_c});
        std::fs::write(&path, format!("{captured}{marker_c}\n")).unwrap();
        let mut skipped = 0;
        let mut rows = enrich_candidates(
            candidates,
            &fs,
            false,
            &[target_b.to_string_lossy().into_owned()],
            &[],
            None,
            &mut skipped,
        )
        .await
        .unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].workspace_path.as_deref(), target_c.to_str());
        retain_current_cwd_alias_rows(&mut rows, &HashSet::new(), &aliases);
        assert!(
            rows.is_empty(),
            "an old B alias must not expose a session now in C"
        );
    }

    #[tokio::test]
    async fn relocated_tail_overrides_colliding_first_line_cwd() {
        let (temp, lingxi_home, cwd, dir) = setup();
        let id = Uuid::new_v4();
        // Replacing one path separator with another non-alphanumeric byte
        // preserves Claude's sanitized project-dir key while changing cwd.
        let old_cwd = cwd.replacen(std::path::MAIN_SEPARATOR, "-", 1);
        assert_ne!(old_cwd, cwd);
        assert_eq!(project_dir_name(&old_cwd), project_dir_name(&cwd));
        let timestamp = format!("{:.3}", jiff::Timestamp::now());
        let user = serde_json::json!({
            "type": "user",
            "uuid": id.to_string(),
            "parentUuid": null,
            "sessionId": id.to_string(),
            "timestamp": timestamp,
            "cwd": old_cwd,
            "message": {"role": "user", "content": "relocated session"}
        });
        let relocated = serde_json::json!({
            "type": "relocated",
            "sessionId": id.to_string(),
            "relocatedCwd": cwd
        });
        let header = json!({"type":"fixed-session-mode", "sessionId":id.to_string(), "sessionMode":"code", "instructionEpoch":0});
        std::fs::write(
            dir.join(format!("{id}.jsonl")),
            format!("{header}\n{user}\n{relocated}\n"),
        )
        .unwrap();

        let rows = list_recent_sessions_inner(
            &lingxi_home,
            &cwd,
            SessionDiscoveryScope::Current,
            5,
            &make_fs(temp.path()),
            &[],
        )
        .await
        .unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].uuid, id);
    }

    #[tokio::test]
    async fn resume_modified_time_clamps_last_message_to_file_mtime() {
        let (temp, lingxi_home, cwd, dir) = setup();
        let base = SystemTime::now();
        let clamped = write_session(
            &dir,
            &cwd,
            "future transcript",
            base + Duration::from_secs(100),
            false,
            None,
        );
        filetime::set_file_mtime(
            dir.join(format!("{clamped}.jsonl")),
            filetime::FileTime::from_system_time(base + Duration::from_secs(10)),
        )
        .unwrap();
        let newer = write_session(
            &dir,
            &cwd,
            "newer activity",
            base + Duration::from_secs(20),
            false,
            None,
        );

        let rows = list_recent_sessions(&lingxi_home, &cwd, 5, make_fs(temp.path()))
            .await
            .unwrap();
        assert_eq!(rows[0].uuid, newer);
        assert_eq!(rows[1].uuid, clamped);
    }

    #[tokio::test]
    async fn includes_sibling_worktree_sessions_deduped() {
        let temp = TempDir::new().unwrap();
        let lingxi_home = temp.path().join("home");
        let projects = lingxi_home.join("projects");
        std::fs::create_dir_all(&projects).unwrap();

        let wt_a = "/wt/alpha";
        let wt_b = "/wt/beta";
        let prefix_a = project_dir_name(wt_a); // "-wt-alpha"
        let prefix_b = project_dir_name(wt_b); // "-wt-beta"

        let base = SystemTime::now();

        // Exact-prefix match for worktree A.
        let dir_a = projects.join(&prefix_a);
        let a_root = Uuid::new_v4();
        write_session_id(&dir_a, a_root, wt_a, "alpha-root", base);

        // Subdir of A → matched via startsWith(prefix + '-').
        let dir_a_sub = projects.join(project_dir_name("/wt/alpha/sub"));
        let a_sub = Uuid::new_v4();
        write_session_id(
            &dir_a_sub,
            a_sub,
            "/wt/alpha/sub",
            "alpha-sub",
            base + Duration::from_secs(1),
        );

        // Exact-prefix match for worktree B.
        let dir_b = projects.join(&prefix_b);
        let b_root = Uuid::new_v4();
        write_session_id(
            &dir_b,
            b_root,
            wt_b,
            "beta-root",
            base + Duration::from_secs(2),
        );

        // Boundary guard: "-wt-alphax" starts with prefix_a but the next char is
        // not '-', so it must be EXCLUDED.
        let dir_boundary = projects.join(format!("{prefix_a}x"));
        let ghost_boundary = Uuid::new_v4();
        write_session_id(
            &dir_boundary,
            ghost_boundary,
            "/wt/alphax",
            "ghost-boundary",
            base + Duration::from_secs(3),
        );

        // Unrelated dir → EXCLUDED.
        let dir_other = projects.join(project_dir_name("/some/other"));
        let ghost_other = Uuid::new_v4();
        write_session_id(
            &dir_other,
            ghost_other,
            "/some/other",
            "ghost-other",
            base + Duration::from_secs(4),
        );

        // Same session id under BOTH worktree dirs, different mtimes → dedupe
        // keeps the newest ("dup-new").
        let dup = Uuid::new_v4();
        write_session_id(&dir_a, dup, wt_a, "dup-old", base);
        write_session_id(&dir_b, dup, wt_b, "dup-new", base + Duration::from_secs(10));

        let fs = make_fs(temp.path());
        let worktrees = vec![wt_a.to_string(), wt_b.to_string()];
        let rows = list_recent_sessions_inner(
            &lingxi_home,
            wt_a,
            SessionDiscoveryScope::Repository,
            50,
            &fs,
            &worktrees,
        )
        .await
        .expect("list");

        let ids: std::collections::HashSet<Uuid> = rows.iter().map(|r| r.uuid).collect();
        assert!(ids.contains(&a_root), "alpha-root included (exact prefix)");
        assert!(ids.contains(&a_sub), "alpha-sub included (prefix + '-')");
        assert!(
            ids.contains(&b_root),
            "beta-root included (sibling worktree)"
        );
        assert!(ids.contains(&dup), "dup session present");
        assert!(
            !ids.contains(&ghost_boundary),
            "boundary dir excluded (no '-' after prefix)"
        );
        assert!(!ids.contains(&ghost_other), "unrelated dir excluded");

        // Dedupe by id: exactly one dup row, and it is the newer one.
        let dup_rows: Vec<_> = rows.iter().filter(|r| r.uuid == dup).collect();
        assert_eq!(
            dup_rows.len(),
            1,
            "dedupe collapses the duplicate session id"
        );
        assert_eq!(
            dup_rows[0].title, "dup-new",
            "dedupe keeps the newest mtime"
        );

        let loaded =
            load_session_across_worktrees_inner(&lingxi_home, wt_a, dup, fs.clone(), &worktrees)
                .await
                .expect("the catalog-selected duplicate must also load");
        assert_eq!(
            loaded[0].message.string_at("/content"),
            Some("dup-new"),
            "discovery and loading must use the same duplicate rule"
        );

        // Distinct surviving sessions: a_root, a_sub, b_root, dup.
        assert_eq!(rows.len(), 4);
    }

    #[tokio::test]
    async fn loads_a_session_selected_from_a_sibling_worktree() {
        let temp = TempDir::new().unwrap();
        let lingxi_home = temp.path().join("home");
        let wt_a = "/wt/alpha";
        let wt_b = "/wt/beta";
        let sibling_dir = lingxi_home.join("projects").join(project_dir_name(wt_b));
        let id = Uuid::new_v4();
        write_session_id(
            &sibling_dir,
            id,
            wt_b,
            "sibling transcript",
            SystemTime::now(),
        );

        let fs = make_fs(temp.path());
        let worktrees = vec![wt_a.to_string(), wt_b.to_string()];
        let messages = load_session_across_worktrees_inner(&lingxi_home, wt_a, id, fs, &worktrees)
            .await
            .expect("a row discovered in a sibling worktree must also load");

        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].session_id, id.to_string());
        assert_eq!(
            messages[0].message.string_at("/content"),
            Some("sibling transcript")
        );

        let entries = load_session_entries_across_worktrees_inner(
            &lingxi_home,
            wt_a,
            id,
            make_fs(temp.path()),
            &worktrees,
        )
        .await
        .expect("raw sibling transcript must use the same selected path");
        assert_eq!(entries.len(), 1);
        assert_eq!(
            entries[0].message.string_at("/content"),
            messages[0].message.string_at("/content")
        );
    }

    #[tokio::test]
    async fn repository_picker_and_legacy_loader_choose_their_own_activity_winners() {
        let temp = TempDir::new().unwrap();
        let lingxi_home = temp.path().join("home");
        let wt_a = "/wt/alpha";
        let wt_b = "/wt/beta";
        let dir_a = lingxi_home.join("projects").join(project_dir_name(wt_a));
        let dir_b = lingxi_home.join("projects").join(project_dir_name(wt_b));
        let id = Uuid::new_v4();
        let base = SystemTime::UNIX_EPOCH + Duration::from_secs(100);

        write_session_id(
            &dir_a,
            id,
            wt_a,
            "older logical",
            base + Duration::from_secs(10),
        );
        filetime::set_file_mtime(
            dir_a.join(format!("{id}.jsonl")),
            filetime::FileTime::from_system_time(base + Duration::from_secs(30)),
        )
        .unwrap();
        write_session_id(
            &dir_b,
            id,
            wt_b,
            "newer logical",
            base + Duration::from_secs(20),
        );

        let worktrees = vec![wt_a.to_string(), wt_b.to_string()];
        let rows = list_recent_sessions_inner(
            &lingxi_home,
            wt_a,
            SessionDiscoveryScope::Repository,
            10,
            &make_fs(temp.path()),
            &worktrees,
        )
        .await
        .unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].path, dir_a.join(format!("{id}.jsonl")));
        assert_eq!(rows[0].title, "older logical");
        assert_eq!(rows[0].modified, base + Duration::from_secs(10));
        assert_eq!(
            select_session_path_across_worktrees(&lingxi_home, wt_a, id, &worktrees)
                .await
                .unwrap(),
            dir_b.join(format!("{id}.jsonl")),
            "the explicit legacy resolver compares logical activity after the picker has selected by physical mtime",
        );

        let loaded = load_session_across_worktrees_inner(
            &lingxi_home,
            wt_a,
            id,
            make_fs(temp.path()),
            &worktrees,
        )
        .await
        .unwrap();
        assert_eq!(
            loaded[0].message.string_at("/content"),
            Some("newer logical")
        );
        let entries = load_session_entries_across_worktrees_inner(
            &lingxi_home,
            wt_a,
            id,
            make_fs(temp.path()),
            &worktrees,
        )
        .await
        .unwrap();
        assert_eq!(
            entries[0].message.string_at("/content"),
            Some("newer logical")
        );
    }

    #[tokio::test]
    async fn multi_worktree_empty_match_is_empty_directory() {
        // > 1 worktrees but no projects-root subdir matches any prefix → the
        // picker has nothing to resume, surfaced as EmptyDirectory (same as the
        // single-dir empty case).
        let temp = TempDir::new().unwrap();
        let lingxi_home = temp.path().join("home");
        std::fs::create_dir_all(lingxi_home.join("projects")).unwrap();

        let fs = make_fs(temp.path());
        let worktrees = vec!["/wt/alpha".to_string(), "/wt/beta".to_string()];
        match list_recent_sessions_inner(
            &lingxi_home,
            "/wt/alpha",
            SessionDiscoveryScope::Repository,
            5,
            &fs,
            &worktrees,
        )
        .await
        {
            Err(LoaderError::EmptyDirectory) => {}
            other => panic!("expected EmptyDirectory, got {other:?}"),
        }
    }

    // ---- SESSION.6: equal-mtime tie-break by `created` (birthtime) DESC -----

    #[test]
    fn ord_tiebreak_prefers_newer_created() {
        // Equal `modified` → the row with the NEWER `created` (birthtime) sorts
        // first, mirroring claude-code `sortLogs`'s created-DESC tie-break
        // (`types/logs.ts:327-328`).
        let same_mtime = SystemTime::UNIX_EPOCH + Duration::from_secs(1_000);
        let older = SessionMetadata {
            uuid: Uuid::from_u128(1),
            title: "older-created".into(),
            modified: same_mtime,
            created: SystemTime::UNIX_EPOCH + Duration::from_secs(100),
            message_count: 1,
            mode: SessionMode::Code,
            path: PathBuf::from("z.jsonl"),
            workspace_path: None,
            pr_number: None,
            custom_or_ai_title: None,
            resume_model: None,
            resume_model_profile: None,
        };
        let newer = SessionMetadata {
            uuid: Uuid::from_u128(2),
            title: "newer-created".into(),
            modified: same_mtime,
            created: SystemTime::UNIX_EPOCH + Duration::from_secs(200),
            message_count: 1,
            mode: SessionMode::Code,
            path: PathBuf::from("a.jsonl"),
            workspace_path: None,
            pr_number: None,
            custom_or_ai_title: None,
            resume_model: None,
            resume_model_profile: None,
        };
        // Insert oldest-created first to prove the sort (not insertion order)
        // drives the result.
        let mut v = [older, newer];
        v.sort();
        assert_eq!(v[0].title, "newer-created", "newer birthtime sorts first");
        assert_eq!(v[1].title, "older-created");
    }

    /// (parity 2.1.212) `read_worktree_state` returns the persisted active
    /// worktree session on resume, and `None` once an `ExitWorktree` clear
    /// record (`worktreeSession: null`) supersedes it — the read side that lets
    /// `ExitWorktree` operate after `--continue`/`--resume` instead of no-oping.
    #[tokio::test]
    async fn read_worktree_state_returns_active_then_none_after_clear() {
        let temp = TempDir::new().expect("tempdir");
        let session_id = "44444444-5555-6666-7777-888888888888";
        let path = temp.path().join(format!("{session_id}.jsonl"));
        let fs = make_fs(temp.path());
        let writer = crate::jsonl::writer::JsonlWriter::new(path.clone(), fs.clone());

        // Absent transcript → None.
        assert!(read_worktree_state(&path, fs.clone(), session_id)
            .await
            .is_none());

        // After EnterWorktree persists an active session → Some(payload).
        let payload = serde_json::json!({
            "worktreePath": "/repo/.lingxi/worktrees/feat",
            "originalCwd": "/repo",
            "worktreeBranch": "worktree-feat",
            "enteredExisting": false,
        });
        writer
            .append_worktree_state(session_id, Some(&payload))
            .await
            .expect("persist active");
        let got = read_worktree_state(&path, fs.clone(), session_id)
            .await
            .expect("active worktree restored");
        assert_eq!(got["worktreePath"], "/repo/.lingxi/worktrees/feat");

        // After ExitWorktree clears it (null) → None (last-write-wins).
        writer
            .append_worktree_state(session_id, None)
            .await
            .expect("persist clear");
        assert!(
            read_worktree_state(&path, fs, session_id).await.is_none(),
            "cleared worktree state resolves to None"
        );
    }

    fn search_row(id: u128, secs: u64, display: &str, searchable: Option<&str>) -> SessionMetadata {
        SessionMetadata {
            uuid: Uuid::from_u128(id),
            title: display.to_string(),
            modified: SystemTime::UNIX_EPOCH + Duration::from_secs(secs),
            created: SystemTime::UNIX_EPOCH + Duration::from_secs(secs),
            message_count: 1,
            mode: SessionMode::Code,
            path: PathBuf::from(format!("{id}.jsonl")),
            workspace_path: None,
            pr_number: None,
            custom_or_ai_title: searchable.map(str::to_string),
            resume_model: None,
            resume_model_profile: None,
        }
    }

    /// `OEe` lowercases AND trims both sides before comparing.
    #[test]
    fn title_search_is_case_and_whitespace_insensitive() {
        let rows = vec![search_row(1, 100, "d", Some("  Ship The Parser  "))];
        let hit = search_sessions_by_custom_title(rows, "\tship the parser ", true, None);
        assert_eq!(
            hit.len(),
            1,
            "case + surrounding whitespace must not matter"
        );
    }

    /// The search source is `customTitle ?? aiTitle` — NOT the merged display
    /// title, which also folds in agentName/summary/first-user-message. Matching
    /// the display title would resume a session because its SUMMARY contained
    /// the query, which the oracle never does.
    #[test]
    fn title_search_ignores_the_merged_display_title() {
        let rows = vec![search_row(1, 100, "refactor the loader", None)];
        assert!(
            search_sessions_by_custom_title(rows, "refactor the loader", true, None).is_empty(),
            "a row with no custom/ai title must not match on its display title"
        );
    }

    /// `if (!p) return !1` — an untitled row is skipped outright, so an empty
    /// query cannot sweep up every session.
    #[test]
    fn title_search_skips_untitled_rows_even_for_an_empty_query() {
        let rows = vec![
            search_row(1, 100, "d", None),
            search_row(2, 100, "d", Some("")),
        ];
        assert!(search_sessions_by_custom_title(rows, "", false, None).is_empty());
    }

    /// `exact` is what `--resume` passes; substring is the completer's mode.
    #[test]
    fn title_search_exact_rejects_a_substring_that_inexact_accepts() {
        let rows = vec![search_row(1, 100, "d", Some("ship the parser"))];
        assert!(search_sessions_by_custom_title(rows.clone(), "parser", true, None).is_empty());
        assert_eq!(
            search_sessions_by_custom_title(rows, "parser", false, None).len(),
            1
        );
    }

    /// Sorted `modified` DESC, then `slice(limit)` — the disambiguation listing
    /// and the completer both depend on newest-first.
    #[test]
    fn title_search_sorts_newest_first_then_limits() {
        let rows = vec![
            search_row(1, 100, "d", Some("dup")),
            search_row(3, 300, "d", Some("dup")),
            search_row(2, 200, "d", Some("dup")),
        ];
        let hits = search_sessions_by_custom_title(rows, "dup", true, Some(2));
        assert_eq!(
            hits.iter().map(|r| r.uuid.as_u128()).collect::<Vec<_>>(),
            vec![3, 2],
            "newest first, then truncated to the limit"
        );
    }

    /// The restore readers route only the rows that can carry their type, so
    /// they must agree with a full route, even when a writer escapes a type.
    #[test]
    fn typed_row_routing_matches_a_full_route_with_escaped_types() {
        let content = [
            "\u{FEFF}{\"type\":\"agent-setting\",\"agentSetting\":\"bom\",\"sessionId\":\"b\"}",
            r#"{"type":"user","uuid":"u1","sessionId":"s","message":{"content":"agent-setting"}}"#,
            r#"{"type":"agent-setting","agentSetting":"first","sessionId":"s"}"#,
            r#"{"type":"worktree-state","worktreeSession":{"worktreePath":"/a"},"sessionId":"s"}"#,
            r#"{"type":"user","uuid":"u2","sessionId":"s","message":{"content":"\u001b[31mred"}}"#,
            r#"{"type":"agent\u002Dsetting","agentSetting":"escaped","sessionId":"s"}"#,
            r#"{"t\u0079pe":"agent-setting","agentSetting":"key","sessionId":"k"}"#,
            "\u{FEFF}{\"type\":\"agent-setting\",\"agentSetting\":\"inner-bom\",\"sessionId\":\"i\"}",
            "{\"type\":\"agent-setting\",\"agentSetting\":\"crlf\",\"sessionId\":\"c\"}\r",
            "not json",
            "{\"type\":\"worktree\\u002dstate\",\"worktreeSession\":null,\"sessionId\":\"s\"}\r",
        ]
        .join("\n");
        let full = route_lines(&content);
        let agents = route_rows_of_types(&content, &["agent-setting"]);
        assert_eq!(agents.agent_settings, full.agent_settings);
        assert_eq!(agents.agent_snapshots, full.agent_snapshots);
        assert_eq!(agents.agent_settings["s"], json!("escaped"));
        assert_eq!(agents.agent_settings["b"], json!("bom"));
        assert_eq!(agents.agent_settings["c"], json!("crlf"));
        assert_eq!(
            agents.agent_settings.get("i"),
            Some(&json!("inner-bom")),
            "Native X5e trims a BOM at each JSONL row boundary"
        );
        let worktrees = route_rows_of_types(&content, &["worktree-state"]);
        assert_eq!(worktrees.worktree_states, full.worktree_states);
        assert_eq!(worktrees.worktree_states["s"], Value::Null);
    }
}
