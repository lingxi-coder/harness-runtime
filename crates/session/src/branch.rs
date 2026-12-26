//! `/branch` — create a fork of the current conversation at this point.
//!
//! 1:1 port of `claude-code/src/commands/branch/branch.ts`. Copies the live
//! session's transcript into a NEW `<uuid>.jsonl` under the same project dir,
//! rewriting `sessionId`, rechaining `parentUuid`, clearing `isSidechain`, and
//! stamping each entry with a `forkedFrom { sessionId, messageUuid }`
//! back-reference. Saves the normalized supplied title, or a collision-numbered
//! `"<base> (Branch)"` automatic title, plus its matching agent name,
//! then hands the new session id back so the CLI can switch INTO the branch via
//! the proven in-process re-mount seam (`mount_resumed_tui`).
//!
//! DISTINCT from `/fork`, which spawns a detached background agent; `/branch`
//! creates a sibling session file and moves the user into it. Mirrors claude's
//! `createFork` + `getUniqueForkName` + `deriveFirstPrompt`, including the
//! session-level content-replacement carry-over the source cold-load state
//! exposes.

mod cli_import;
pub use cli_import::import_cli_session;

use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::Arc;

use lingxi_core::host::FileSystem;
use lingxi_core::types::utf16_json::Utf16JsonProjection;
use serde_json::json;
use uuid::Uuid;

use crate::jsonl::exact_json::{parse_exact_json, to_vec_with_overrides, Utf16Overrides};
use crate::jsonl::re_append::iso_now;
use crate::jsonl::title::{derive_fork_name_projection, normalize_fork_title};
use crate::jsonl::JsonlMessage;
use crate::jsonl::{
    list_recent_sessions_in_scope, route_lines, session_path, SessionDiscoveryScope,
};

/// Outcome of a successful [`create_branch`].
#[derive(Debug, Clone)]
pub struct BranchResult {
    /// The freshly-minted branch session id (the switch target).
    pub new_session_id: Uuid,
    /// The session that was branched (for the "resume the original" hint).
    pub source_session_id: Uuid,
    /// Display-safe rendering of the exact supplied or automatic fork title.
    pub title: String,
    /// Count of conversation messages copied into the branch.
    pub message_count: usize,
}

/// Why a branch could not be created.
#[derive(Debug)]
pub enum BranchError {
    /// The source transcript is missing or empty (`"No conversation to branch"`).
    NoConversation,
    /// The source has no main-conversation messages (`"No messages to branch"`).
    NoMessages,
    /// Raw-history forks cannot cross the fixed conversation-mode boundary.
    ModeMismatch,
    /// The captured source contains malformed mode metadata.
    InvalidModeMetadata(String),
    /// A fresh instruction provenance epoch cannot be represented.
    InstructionEpochExhausted,
    /// An independent branch must have a different identity from its source.
    TargetIsSource,
    /// A filesystem read/write failed.
    Io(std::io::Error),
}

impl std::fmt::Display for BranchError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NoConversation => write!(f, "No conversation to branch"),
            Self::NoMessages => write!(f, "No messages to branch"),
            Self::ModeMismatch => write!(f, "cannot fork a session into another mode"),
            Self::InvalidModeMetadata(error) => write!(f, "invalid session mode: {error}"),
            Self::InstructionEpochExhausted => write!(f, "instruction epoch exhausted"),
            Self::TargetIsSource => write!(f, "branch target must differ from the source session"),
            Self::Io(e) => write!(f, "{e}"),
        }
    }
}
impl std::error::Error for BranchError {}

/// Create a branch of `source_session_id` under the same project dir.
///
/// `custom_title` is the optional `/branch [name]` argument (`None` derives the
/// base name from the first user message). An explicitly empty title is retained.
/// Returns the new session
/// id + saved title so the caller can switch into the branch. A branch is a
/// new task: it retains the source's fixed mode and starts a fresh instruction epoch.
///
/// # Errors
/// [`BranchError::NoConversation`] when the source file is missing/empty,
/// [`BranchError::NoMessages`] when it holds no chain messages,
/// [`BranchError::Io`] on any read/write failure.
pub async fn create_branch(
    lingxi_home: &Path,
    cwd: &str,
    source_session_id: Uuid,
    custom_title: Option<&str>,
    fs: Arc<dyn FileSystem>,
) -> Result<BranchResult, BranchError> {
    create_branch_in(
        lingxi_home,
        cwd,
        cwd,
        source_session_id,
        custom_title,
        None,
        None,
        fs,
    )
    .await
}

/// Branch the exact transcript already selected by the caller, while placing
/// the new branch in the current workspace. The caller validates the path and
/// protects the source session against concurrent writers.
pub async fn create_branch_from_path(
    lingxi_home: &Path,
    cwd: &str,
    source_session_id: Uuid,
    source_path: &Path,
    custom_title: Option<&str>,
    fs: Arc<dyn FileSystem>,
) -> Result<BranchResult, BranchError> {
    create_branch_in(
        lingxi_home,
        cwd,
        cwd,
        source_session_id,
        custom_title,
        None,
        Some(source_path),
        fs,
    )
    .await
}

/// Create a branch only when the requested mode matches the source. The
/// captured profile and history are published atomically as one file.
///
/// # Errors
/// Returns the same errors as [`create_branch`], including mode mismatch.
pub async fn create_branch_with_mode(
    lingxi_home: &Path,
    cwd: &str,
    source_session_id: Uuid,
    custom_title: Option<&str>,
    mode: crate::jsonl::SessionMode,
    fs: Arc<dyn FileSystem>,
) -> Result<BranchResult, BranchError> {
    create_branch_in(
        lingxi_home,
        cwd,
        cwd,
        source_session_id,
        custom_title,
        Some(mode),
        None,
        fs,
    )
    .await
}

/// Fork `source_session_id` (living under `source_cwd`'s project dir) into a
/// NEW session rooted at `target_cwd` — the v3 "create an app from this
/// chat" seam: the conversation history follows the user into the app's
/// workspace-scoped catalog while the source session stays untouched.
///
/// Differences from the same-cwd [`create_branch`]:
/// - the TARGET project dir is created if missing (the same-cwd path can
///   assume it exists because it just read the source from it; a fresh app
///   workspace has no catalog yet),
/// - title-collision numbering runs against the TARGET catalog.
///
/// Everything else is identical: main-chain messages and Claude's active fork
/// sidecars are copied, ids/parent chains are rewritten, and each entry carries
/// a `forkedFrom` back-reference. A source `relocated` record is intentionally
/// not copied across cwd roots because it would override `target_cwd` on resume.
///
/// # Errors
/// Same surface as [`create_branch`].
pub async fn create_branch_to_cwd(
    lingxi_home: &Path,
    source_cwd: &str,
    target_cwd: &str,
    source_session_id: Uuid,
    custom_title: Option<&str>,
    fs: Arc<dyn FileSystem>,
) -> Result<BranchResult, BranchError> {
    create_branch_in(
        lingxi_home,
        source_cwd,
        target_cwd,
        source_session_id,
        custom_title,
        None,
        None,
        fs,
    )
    .await
}

/// Input for publishing an independent branch from an already captured source.
///
/// The caller supplies the source snapshot and the selected, possibly
/// truncated messages from that same snapshot. It must hold any necessary
/// source/target writer claims and reject unfinished source recovery before
/// calling [`create_branch_from_captured`].
#[derive(Debug, Clone, Copy)]
pub struct CapturedBranch<'a> {
    /// Home containing the project session catalog.
    pub lingxi_home: &'a Path,
    /// Workspace of the source transcript.
    pub source_cwd: &'a str,
    /// Workspace in which the independent branch is published.
    pub target_cwd: &'a str,
    /// Identity of the captured source session.
    pub source_session_id: Uuid,
    /// Preselected identity of the independent branch.
    pub target_session_id: Uuid,
    /// Exact source transcript captured while the source is protected.
    pub source_content: &'a str,
    /// Selected source messages, in branch order, retaining their exact JSON.
    pub messages: &'a [JsonlMessage],
    /// Optional branch-title base; otherwise derive it from the messages.
    pub custom_title: Option<&'a str>,
    /// Expected source mode; a different value is rejected.
    pub mode: Option<crate::jsonl::SessionMode>,
}

/// A branch rendered from a captured transcript, before durable publication.
#[derive(Debug, Clone)]
pub struct RenderedBranch {
    /// The target identity, title and source-revision information.
    pub result: BranchResult,
    /// Complete native JSONL, including the new independent profile.
    pub content: String,
}

/// Exact bytes and physical target published for an independent branch.
#[derive(Debug, Clone)]
pub struct PublishedBranch {
    pub result: BranchResult,
    pub content: String,
    pub authority: crate::jsonl::writer::TranscriptFileAuthority,
}

/// Publish selected history and its fresh independent profile in one atomic,
/// no-overwrite operation. The captured source is never reopened or modified.
///
/// # Errors
/// Returns [`BranchError`] if the capture is empty, its target is the source,
/// the requested mode differs from the source, or publication fails (including
/// an existing target). The caller must validate source recovery first.
pub async fn create_branch_from_captured(
    options: CapturedBranch<'_>,
    fs: Arc<dyn FileSystem>,
) -> Result<PublishedBranch, BranchError> {
    create_branch_from_captured_with_hook(options, fs, None, || {}).await
}

/// Publish a headless fork with the prompt that owns replay of inherited SDK
/// rows. This shares the atomic publication and authority checks of /branch.
pub async fn create_sdk_fork_from_captured(
    options: CapturedBranch<'_>,
    fs: Arc<dyn FileSystem>,
    prompt_id: Uuid,
) -> Result<PublishedBranch, BranchError> {
    create_branch_from_captured_with_hook(options, fs, Some(prompt_id), || {}).await
}

async fn create_branch_from_captured_with_hook(
    options: CapturedBranch<'_>,
    fs: Arc<dyn FileSystem>,
    prompt_id: Option<Uuid>,
    after_publication: impl FnOnce(),
) -> Result<PublishedBranch, BranchError> {
    let rendered = render_branch_with_prompt(options, fs.clone(), prompt_id).await?;
    let authority = publish_transcript(options.lingxi_home, options.target_cwd, &rendered).await?;
    after_publication();

    // A failed visualization copy degrades widgets to unavailable cards, but
    // must not lose an already-published branch.
    let visualizations =
        visualization::VisualizationStore::new(fs, options.lingxi_home.to_path_buf());
    if let Err(error) = visualizations
        .copy_session(options.source_session_id, options.target_session_id)
        .await
    {
        tracing::warn!(%error, "branch: inline visualizations were not copied");
    }
    if authority
        .read_checked()
        .map_err(|error| BranchError::Io(std::io::Error::other(error.to_string())))?
        != rendered.content.as_bytes()
    {
        return Err(BranchError::Io(std::io::Error::other(
            "published branch changed before return",
        )));
    }
    Ok(PublishedBranch {
        result: rendered.result,
        content: rendered.content,
        authority,
    })
}

// Share the atomic, no-overwrite publisher. External transcripts do not
// own any local visualization, recovery or file-history directories.
async fn publish_transcript(
    home: &Path,
    cwd: &str,
    rendered: &RenderedBranch,
) -> Result<crate::jsonl::writer::TranscriptFileAuthority, BranchError> {
    let dst_path = session_path(home, cwd, &rendered.result.new_session_id.to_string());
    let logical_home = if home.is_absolute() {
        home.to_path_buf()
    } else {
        std::env::current_dir().map_err(BranchError::Io)?.join(home)
    };
    let absolute_path = if dst_path.is_absolute() {
        dst_path
    } else {
        std::env::current_dir()
            .map_err(BranchError::Io)?
            .join(dst_path)
    };
    let relative = absolute_path
        .strip_prefix(&logical_home)
        .map_err(|_| BranchError::Io(std::io::Error::other("branch target escaped its home")))?
        .to_path_buf();
    if relative.components().count() != 3
        || relative.components().next().map(|part| part.as_os_str())
            != Some(std::ffi::OsStr::new("projects"))
    {
        return Err(BranchError::Io(std::io::Error::other(
            "branch target is outside its project catalog",
        )));
    }
    let root = std::fs::canonicalize(&logical_home).map_err(BranchError::Io)?;
    let body = rendered.content.clone();
    let authority = tokio::task::spawn_blocking(move || {
        use lingxi_core::host::rooted_fs::{
            atomic_write_stream_pinned, ensure_directory_identity_pinned, opened_file_identity,
            root_identity, AtomicWriteOptions,
        };
        use std::io::Write;
        let identity =
            root_identity(&root).map_err(|error| std::io::Error::other(error.to_string()))?;
        ensure_directory_identity_pinned(&root, Path::new("projects"), &identity)
            .map_err(|error| std::io::Error::other(error.to_string()))?;
        ensure_directory_identity_pinned(
            &root,
            relative.parent().expect("validated branch parent"),
            &identity,
        )
        .map_err(|error| std::io::Error::other(error.to_string()))?;
        let mut published_identity = None;
        atomic_write_stream_pinned(
            &root,
            &relative,
            AtomicWriteOptions {
                overwrite: false,
                create_parents: false,
                dir_mode: 0o700,
                file_mode: 0o600,
            },
            &identity,
            |temporary| {
                published_identity = Some(opened_file_identity(temporary)?);
                temporary
                    .write_all(body.as_bytes())
                    .map_err(|error| lingxi_core::host::FsError::Io(error.to_string()))
            },
        )
        .map_err(|error| std::io::Error::other(error.to_string()))?;
        let authority = crate::jsonl::writer::TranscriptFileAuthority::from_capture(
            root,
            relative,
            identity,
            published_identity
                .ok_or_else(|| std::io::Error::other("branch publication has no file identity"))?,
        )
        .map_err(|error| std::io::Error::other(error.to_string()))?;
        if authority
            .read_checked()
            .map_err(|error| std::io::Error::other(error.to_string()))?
            != body.as_bytes()
        {
            return Err(std::io::Error::other(
                "published branch changed before admission",
            ));
        }
        Ok::<_, std::io::Error>(authority)
    })
    .await
    .map_err(|error| BranchError::Io(std::io::Error::other(error.to_string())))?
    .map_err(BranchError::Io)?;
    Ok(authority)
}

async fn create_branch_in(
    lingxi_home: &Path,
    source_cwd: &str,
    target_cwd: &str,
    source_session_id: Uuid,
    custom_title: Option<&str>,
    mode: Option<crate::jsonl::SessionMode>,
    source_path: Option<&Path>,
    fs: Arc<dyn FileSystem>,
) -> Result<BranchResult, BranchError> {
    let cwd = source_cwd;
    // 1. Read the current transcript. Missing / empty ⇒ nothing to branch.
    let src_path = source_path
        .map(Path::to_path_buf)
        .unwrap_or_else(|| session_path(lingxi_home, cwd, &source_session_id.to_string()));
    let content = match tokio::fs::read_to_string(&src_path).await {
        Ok(c) if !c.trim().is_empty() => c,
        Ok(_) => return Err(BranchError::NoConversation),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Err(BranchError::NoConversation);
        }
        Err(e) => return Err(BranchError::Io(e)),
    };

    // The file-only convenience entrypoint selects source transcript UUIDs.
    // Nullable legacy envelope scalars do not invalidate Native fork rows.
    let messages: Vec<_> = crate::jsonl::reader::strip_transcript_bom(&content)
        .lines()
        .filter_map(fork_prompt_message)
        .collect();
    if messages.is_empty() {
        return Err(BranchError::NoMessages);
    }
    create_branch_from_captured(
        CapturedBranch {
            lingxi_home,
            source_cwd,
            target_cwd,
            source_session_id,
            target_session_id: Uuid::new_v4(),
            source_content: &content,
            messages: &messages,
            custom_title,
            mode,
        },
        fs,
    )
    .await
    .map(|published| published.result)
}

/// Render exactly the branch that would be published by
/// [`create_branch_from_captured`], without creating a target transcript.
///
/// The same source-recovery validation requirements apply to both operations.
/// This may read the target catalog to derive a collision-numbered title.
///
/// # Errors
/// Returns an error for an empty capture, an invalid or existing target,
/// an exhausted profile epoch, or a filesystem inspection failure.
pub async fn render_branch_from_captured(
    options: CapturedBranch<'_>,
    fs: Arc<dyn FileSystem>,
) -> Result<RenderedBranch, BranchError> {
    render_branch_with_prompt(options, fs, None).await
}

async fn render_branch_with_prompt(
    options: CapturedBranch<'_>,
    fs: Arc<dyn FileSystem>,
    prompt_id: Option<Uuid>,
) -> Result<RenderedBranch, BranchError> {
    let CapturedBranch {
        lingxi_home,
        source_cwd,
        target_cwd,
        source_session_id,
        target_session_id: new_session_id,
        source_content: content,
        messages,
        custom_title,
        mode,
    } = options;
    if content.trim().is_empty() {
        return Err(BranchError::NoConversation);
    }
    if messages.is_empty() {
        return Err(BranchError::NoMessages);
    }
    if new_session_id == source_session_id {
        return Err(BranchError::TargetIsSource);
    }
    let target_path = session_path(lingxi_home, target_cwd, &new_session_id.to_string());
    match tokio::fs::symlink_metadata(&target_path).await {
        Ok(_) => {
            return Err(BranchError::Io(std::io::Error::new(
                std::io::ErrorKind::AlreadyExists,
                format!("branch target already exists: {}", target_path.display()),
            )));
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(BranchError::Io(error)),
    }
    let routed = route_lines(content);
    // Native scans the captured source into a last-row-wins UUID map, then
    // follows the caller's selected order while excluding sidechain rows.
    let selected_ids: HashSet<_> = messages
        .iter()
        .map(|message| message.uuid.as_str())
        .collect();
    let mut source_rows = HashMap::new();
    // A manual toggle belongs before the next selected message. Moving it
    // to the end could override a later user row or successful workflow tool.
    let mut pending_plan = None;
    let mut includes_last_turn = false;
    for line in crate::jsonl::reader::strip_transcript_bom(content).lines() {
        let Ok(row) = Utf16JsonProjection::parse(line) else {
            continue;
        };
        if let Some(active) = crate::jsonl::reader::plan_workflow_marker(&row, source_session_id) {
            pending_plan = Some(active);
            continue;
        }
        if !row
            .string_at("/type")
            .is_some_and(crate::jsonl::is_transcript_message_type)
            || row.get_property("isSidechain").is_some_and(native_truthy)
        {
            continue;
        }
        let selected = row
            .string_at("/uuid")
            .filter(|uuid| selected_ids.contains(uuid));
        if matches!(row.string_at("/type"), Some("user" | "assistant")) {
            includes_last_turn = selected.is_some();
        }
        if let Some(uuid) = selected {
            source_rows.insert(uuid.to_owned(), (line, pending_plan.take()));
        }
    }
    let selected_rows: Vec<_> = messages
        .iter()
        .filter_map(|message| source_rows.get(&message.uuid).copied())
        .collect();
    if selected_rows.is_empty() {
        return Err(BranchError::NoMessages);
    }
    // Only prompt-bearing fields enter typed title selection. Disk output
    // below mutates the exact captured source row instead of these views.
    let messages: Vec<_> = selected_rows
        .iter()
        .filter_map(|(line, _)| fork_prompt_message(line))
        .collect();
    let src_sid = source_session_id.to_string();
    let profile = crate::jsonl::JsonlWriter::fixed_session_profile_from_source(content, &src_sid)
        .map_err(BranchError::InvalidModeMetadata)?;
    if mode.is_some_and(|mode| mode != profile.mode) {
        return Err(BranchError::ModeMismatch);
    }
    let mode = profile.mode;
    // A new UUID is a new authorization scope. Copied skill activations must
    // remain historical evidence, never become instructions in the fork.
    let copied_epoch = selected_rows
        .iter()
        .filter_map(|(line, _)| Utf16JsonProjection::parse(line).ok())
        .filter(|row| row.string_at("/origin/type") == Some("skill_activation"))
        .filter_map(|row| row.number_at("/origin/context_epoch"))
        .filter(|epoch| epoch.is_finite() && *epoch >= 0.0 && epoch.fract() == 0.0)
        .map(|epoch| epoch as u64)
        .max()
        .unwrap_or(0);
    let instruction_epoch = profile
        .instruction_epoch
        .max(copied_epoch)
        .checked_add(1)
        .filter(|epoch| *epoch < (1_u64 << 53))
        .ok_or(BranchError::InstructionEpochExhausted)?;

    // A supplied title is normalized and used directly. Only an automatically
    // derived title receives the collision-numbered native Branch suffix.
    // --fork-session keeps the source labels. Only the /branch command
    // derives a new name from the prompt and adds a collision suffix.
    let inherit_labels = prompt_id.is_some() && custom_title.is_none();
    let title_units = if let Some(title) = custom_title.map(normalize_fork_title) {
        title.encode_utf16().collect()
    } else if inherit_labels {
        routed
            .custom_titles
            .get(&src_sid)
            .or_else(|| routed.ai_titles.get(&src_sid))
            .map(|name| name.encode_utf16().collect())
            .unwrap_or_default()
    } else {
        let base = derive_fork_name_projection(&messages)
            .string_units("")
            .expect("fork name is a string");
        unique_fork_name(lingxi_home, target_cwd, &base, &fs).await
    };
    let title = String::from_utf16_lossy(&title_units);

    // 4. Rewrite each entry: new sessionId, rechained parentUuid, cleared
    //    sidechain flag, plus a `forkedFrom` back-reference to the origin.
    let new_sid = new_session_id.to_string();
    let carried_replacements = carried_content_replacements(content, src_sid.as_str());
    let mut parent: Option<String> = None;
    let message_count = selected_rows.len();
    let carries_content_replacements = !carried_replacements.values.is_empty();
    let carries_relocated =
        target_cwd == source_cwd && routed.relocated_cwds.contains_key(src_sid.as_str());
    let carries_atis = routed.atis_latches.contains_key(src_sid.as_str());
    let mut lines: Vec<String> = Vec::with_capacity(
        message_count
            + usize::from(routed.session_history_suppressed)
            + usize::from(carries_content_replacements)
            + usize::from(carries_relocated)
            + usize::from(carries_atis)
            + 1,
    );

    // Publish the fixed owner in the same atomic file as the copied history.
    lines.push(
        serde_json::to_string(&json!({
            "type": "fixed-session-mode",
            "sessionId": new_sid,
            "sessionMode": mode.as_str(),
            "instructionEpoch": instruction_epoch,
        }))
        .expect("fork mode serializes"),
    );

    // `createFork` stamps inherited history suppression BEFORE transcript
    // messages. The source scan writes this once on the first suppression
    // record, using the new session id and the exact `fork_inherit` cause.
    if routed.session_history_suppressed {
        lines.push(
            serde_json::to_string(&json!({
                "type": "history-suppression",
                "sessionId": new_sid,
                "cause": "fork_inherit",
                "ts": iso_now(),
            }))
            .expect("history-suppression serializes"),
        );
    }
    // An interactive fork inherits the selected conversation checkpoints.
    // File backup references, on the other hand, belong to the source UUID.
    if prompt_id.is_some() && target_cwd == source_cwd {
        let prompts = options
            .messages
            .iter()
            .filter(|m| m.message_type == "user" && m.entrypoint.as_deref() == Some("cli"))
            .map(|m| m.uuid.as_str())
            .collect::<HashSet<_>>();
        lines.extend(
            conversation_checkpoints(content, &prompts)
                .into_iter()
                .map(str::to_owned),
        );
    }
    let plan_record = |active: bool| {
        json!({"type":"plan-workflow","sessionId":new_sid,"planActive":active}).to_string()
    };
    for (line, plan_before) in selected_rows {
        if let Some(active) = plan_before {
            lines.push(plan_record(active));
        }
        let mut entry = Utf16JsonProjection::parse(line).map_err(projection_branch_error)?;
        let original_uuid = entry
            .string_at("/uuid")
            .expect("selected source UUID")
            .to_owned();
        if entry.string_at("/type") == Some("system")
            && entry.string_at("/subtype") == Some("model_refusal_fallback")
        {
            entry
                .set_field(
                    "neutralizedByFork",
                    Utf16JsonProjection::parse("true").expect("valid bool"),
                )
                .map_err(projection_branch_error)?;
        }
        // SDK replay belongs to the next prompt. Preserve turnPromptId
        // and turnPosition, which attribute the original turn.
        if let Some(id) = prompt_id {
            if entry.string_at("/type") == Some("user")
                && matches!(entry.string_at("/entrypoint"), Some("sdk-cli" | "cli"))
            {
                entry
                    .set_field("promptId", id.to_string().into())
                    .map_err(projection_branch_error)?;
            }
        }
        // A copied assistant still refers to a request in the source
        // session. A second fork must keep the original request owner.
        let request_owner = entry.string_at("/type") == Some("assistant")
            && entry
                .string_at("/requestRef")
                .is_some_and(|id| !id.is_empty())
            && !entry.contains_property("requestSessionId");
        entry
            .set_field("sessionId", Utf16JsonProjection::from(new_sid.as_str()))
            .map_err(projection_branch_error)?;
        let parent_value = parent.as_ref().map_or_else(
            || Utf16JsonProjection::parse("null").expect("valid null"),
            |parent| Utf16JsonProjection::from(parent.as_str()),
        );
        entry
            .set_field("parentUuid", parent_value)
            .map_err(projection_branch_error)?;
        entry
            .set_field(
                "isSidechain",
                Utf16JsonProjection::parse("false").expect("valid bool"),
            )
            .map_err(projection_branch_error)?;
        for field in [
            "sessionKind",
            crate::jsonl::exact_json::PRIVATE_UTF16_KEY,
            crate::jsonl::exact_json::PRIVATE_SOURCE_KEY_ORDER_KEY,
        ] {
            entry.remove_field(field).map_err(projection_branch_error)?;
        }
        // Historical entries can name older workspaces even when the source
        // and target roots match. The independent branch belongs to the
        // target root from its first entry onward.
        if target_cwd != source_cwd
            || entry
                .get_property("cwd")
                .and_then(|value| value.code_units())
                .is_some()
        {
            entry
                .set_field("cwd", Utf16JsonProjection::from(target_cwd))
                .map_err(projection_branch_error)?;
        }
        if request_owner {
            entry
                .set_field(
                    "requestSessionId",
                    Utf16JsonProjection::from(src_sid.as_str()),
                )
                .map_err(projection_branch_error)?;
        }
        let forked_from = Utf16JsonProjection::from_serde_value(
            &json!({ "sessionId": src_sid, "messageUuid": original_uuid }),
        )
        .expect("fork metadata is a valid generated JSON value");
        entry
            .set_field("forkedFrom", forked_from)
            .map_err(projection_branch_error)?;
        lines.push(entry.to_json_string().map_err(projection_branch_error)?);
        parent = Some(original_uuid);
    }
    // A truncated fork cannot inherit a toggle made after its selected tip.
    if let Some(active) = pending_plan.filter(|_| includes_last_turn) {
        lines.push(plan_record(active));
    }

    if !carried_replacements.values.is_empty() {
        let value = json!({
                "type": "content-replacement",
                "sessionId": new_sid,
                "replacements": carried_replacements.values,
        });
        lines.push(
            String::from_utf8(
                to_vec_with_overrides(&value, &carried_replacements.utf16_overrides)
                    .map_err(|error| BranchError::Io(std::io::Error::other(error.to_string())))?,
            )
            .expect("native JSON encoder emits UTF-8"),
        );
    }

    for mut row in source_metadata_rows(content, &src_sid, "memory-mode") {
        row.set_field("sessionId", Utf16JsonProjection::from(new_sid.as_str()))
            .map_err(|error| BranchError::Io(std::io::Error::other(error.to_string())))?;
        lines.push(
            row.to_json_string()
                .map_err(|error| BranchError::Io(std::io::Error::other(error.to_string())))?,
        );
    }

    if target_cwd == source_cwd {
        if let Some(relocated_cwd) = routed.relocated_cwds.get(src_sid.as_str()) {
            lines.push(
                serde_json::to_string(&json!({
                    "type": "relocated",
                    "sessionId": new_sid,
                    "relocatedCwd": relocated_cwd,
                }))
                .expect("relocated serializes"),
            );
        }
    }

    if let Some(atis) = routed.atis_latches.get(src_sid.as_str()) {
        lines.push(
            serde_json::to_string(&json!({
                "type": "atis-latch",
                "sessionId": new_sid,
                "atis": atis,
            }))
            .expect("atis-latch serializes"),
        );
    }

    // Restore the last valid values before saving the fork. Native Ezt ignores
    // invalid later snapshots and filters tools to nonempty strings; the fork
    // saver emits the boolean REPL mode without its restore-only typedEvents.
    for kind in ["tools-used", "repl-mode"] {
        let field = if kind == "tools-used" {
            "tools"
        } else {
            "replMode"
        };
        if let Some(row) = source_metadata_rows(content, &src_sid, kind)
            .into_iter()
            .rev()
            .find(|row| {
                let Some(value) = row.get_property(field) else {
                    return false;
                };
                if kind == "tools-used" {
                    value.array_len().is_some()
                } else {
                    value.as_bool().is_some()
                }
            })
        {
            let value = if kind == "tools-used" {
                let length = row
                    .get_property(field)
                    .and_then(|value| value.array_len())
                    .expect("validated array");
                let tools = (0..length)
                    .filter_map(|index| {
                        let value = row.subprojection(&format!("/tools/{index}")).ok()?;
                        value
                            .string_units("")
                            .is_some_and(|units| !units.is_empty())
                            .then_some(value)
                    })
                    .collect::<Vec<_>>();
                if tools.is_empty() {
                    continue;
                }
                Utf16JsonProjection::array(tools).expect("filtered tools form an array")
            } else {
                row.subprojection("/replMode").expect("validated boolean")
            };
            let row = Utf16JsonProjection::object_units(vec![
                (
                    "type".encode_utf16().collect(),
                    Utf16JsonProjection::from(kind),
                ),
                (
                    "sessionId".encode_utf16().collect(),
                    Utf16JsonProjection::from(new_sid.as_str()),
                ),
                (field.encode_utf16().collect(), value),
            ])
            .expect("branch runtime snapshot is an object");
            lines.push(
                row.to_json_string()
                    .map_err(|error| BranchError::Io(std::io::Error::other(error.to_string())))?,
            );
        }
    }

    if inherit_labels {
        for (kind, field) in [
            ("custom-title", "customTitle"),
            ("ai-title", "aiTitle"),
            ("agent-name", "agentName"),
        ] {
            if let Some(label) = source_metadata_rows(content, &src_sid, kind)
                .iter()
                .rev()
                .filter_map(|row| row.subprojection(&format!("/{field}")).ok())
                .find(|value| value.string_units("").is_some())
            {
                let row = Utf16JsonProjection::object(vec![
                    ("type".into(), kind.into()),
                    (field.into(), label),
                    ("sessionId".into(), new_sid.as_str().into()),
                ])
                .expect("fork label");
                lines.push(row.to_json_string().map_err(projection_branch_error)?);
            }
        }
    } else {
        // Native saves both names after createFork, retaining an exact UTF-16
        // slice even when the display-safe result contains a replacement glyph.
        for (kind, field) in [("custom-title", "customTitle"), ("agent-name", "agentName")] {
            let row = Utf16JsonProjection::object_units(vec![
                (
                    "type".encode_utf16().collect(),
                    Utf16JsonProjection::from(kind),
                ),
                (
                    field.encode_utf16().collect(),
                    Utf16JsonProjection::root_string(title.clone(), title_units.clone())
                        .expect("exact title is valid JSON"),
                ),
                (
                    "sessionId".encode_utf16().collect(),
                    Utf16JsonProjection::from(new_sid.as_str()),
                ),
            ])
            .expect("branch names form a JSON object");
            lines.push(row.to_json_string().expect("branch name serializes"));
        }
    }
    Ok(RenderedBranch {
        result: BranchResult {
            new_session_id,
            source_session_id,
            title,
            message_count,
        },
        content: format!("{}\n", lines.join("\n")),
    })
}

/// Preserve native empty checkpoints verbatim. An update replaces the entire
/// checkpoint, so a later nonempty backup must also cancel a prior empty one.
fn conversation_checkpoints<'a>(content: &'a str, prompts: &HashSet<&str>) -> Vec<&'a str> {
    if prompts.is_empty() {
        return Vec::new();
    }
    let mut latest = HashMap::new();
    for (index, line) in
        crate::jsonl::reader::lines_naming_types(content, &["file-history-snapshot"])
            .into_iter()
            .enumerate()
    {
        let Ok(row) = serde_json::from_str::<serde_json::Value>(line) else {
            continue;
        };
        let Some(id) = row["messageId"].as_str().filter(|id| prompts.contains(*id)) else {
            continue;
        };
        if row["type"] != "file-history-snapshot" {
            continue;
        }
        latest.remove(id);
        let Some(timestamp) = row["snapshot"]["timestamp"].as_str() else {
            continue;
        };
        let Ok(message_id) = Uuid::parse_str(id) else {
            continue;
        };
        // Require exactly the inert shape, including matching inner and outer IDs.
        let empty = crate::file_history::cli_snapshot_line_json(
            &crate::file_history::SnapshotRecord {
                message_id,
                tracked_file_backups: Default::default(),
            },
            timestamp,
        );
        if row == empty {
            latest.insert(id.to_owned(), (index, line));
        }
    }
    let mut selected = latest.into_values().collect::<Vec<_>>();
    selected.sort_unstable_by_key(|(index, _)| *index);
    selected.into_iter().map(|(_, line)| line).collect()
}

#[derive(Default)]
struct CarriedReplacements {
    values: Vec<serde_json::Value>,
    utf16_overrides: Utf16Overrides,
}

fn projection_branch_error(error: impl std::fmt::Display) -> BranchError {
    BranchError::Io(std::io::Error::other(error.to_string()))
}

fn native_truthy(value: lingxi_core::types::utf16_json::JsonValueView<'_>) -> bool {
    if value.is_null() || value.is_undefined() {
        return false;
    }
    if let Some(value) = value.as_bool() {
        return value;
    }
    if let Some(value) = value.as_number() {
        return value != 0.0 && !value.is_nan();
    }
    if let Some(value) = value.code_units() {
        return !value.is_empty();
    }
    true
}

fn fork_prompt_message(line: &str) -> Option<JsonlMessage> {
    let source = Utf16JsonProjection::parse(line).ok()?;
    let kind = source
        .string_at("/type")
        .filter(|kind| crate::jsonl::is_transcript_message_type(kind))?;
    let uuid = source.string_at("/uuid")?;
    let mut prompt = Utf16JsonProjection::parse(
        "{\"parentUuid\":null,\"timestamp\":\"\",\"cwd\":\"\",\"sessionId\":\"\",\"version\":\"\"}",
    )
    .ok()?;
    prompt
        .set_field("type", Utf16JsonProjection::from(kind))
        .ok()?;
    prompt
        .set_field("uuid", Utf16JsonProjection::from(uuid))
        .ok()?;
    prompt
        .set_field(
            "isSidechain",
            Utf16JsonProjection::parse(
                if source
                    .get_property("isSidechain")
                    .is_some_and(native_truthy)
                {
                    "true"
                } else {
                    "false"
                },
            )
            .ok()?,
        )
        .ok()?;
    for field in ["message", "isMeta", "isCompactSummary", "pluginPrompt"] {
        if let Ok(value) = source.subprojection(&format!("/{field}")) {
            prompt.set_field(field, value).ok()?;
        }
    }
    JsonlMessage::from_projection(&prompt).ok()
}

fn source_metadata_rows(content: &str, source: &str, kind: &str) -> Vec<Utf16JsonProjection> {
    crate::jsonl::reader::strip_transcript_bom(content)
        .lines()
        .filter_map(|line| {
            let row = Utf16JsonProjection::parse(line).ok()?;
            (row.string_at("/type") == Some(kind) && row.string_at("/sessionId") == Some(source))
                .then_some(row)
        })
        .collect()
}

fn carried_content_replacements(content: &str, src_sid: &str) -> CarriedReplacements {
    let mut carried = CarriedReplacements::default();
    for line in crate::jsonl::reader::strip_transcript_bom(content).lines() {
        let Ok(exact) = parse_exact_json(line) else {
            continue;
        };
        let value = exact.value;
        if value.get("type").and_then(serde_json::Value::as_str) != Some("content-replacement") {
            continue;
        }
        let session_id = value.get("sessionId").and_then(serde_json::Value::as_str);
        if session_id != Some(src_sid) {
            continue;
        }
        if let Some(replacements) = value
            .get("replacements")
            .and_then(serde_json::Value::as_array)
        {
            let mut mapped_indices = Vec::with_capacity(replacements.len());
            for replacement in replacements {
                if replacement.is_object() {
                    mapped_indices.push(Some(carried.values.len()));
                    carried.values.push(replacement.clone());
                } else {
                    mapped_indices.push(None);
                }
            }
            for (pointer, units) in exact.utf16_overrides {
                let Some(relative) = pointer.strip_prefix("/replacements/") else {
                    continue;
                };
                let (index, tail) = relative
                    .split_once('/')
                    .map_or((relative, ""), |(index, tail)| (index, tail));
                let Ok(index) = index.parse::<usize>() else {
                    continue;
                };
                if let Some(Some(mapped_index)) = mapped_indices.get(index) {
                    let suffix = if tail.is_empty() {
                        String::new()
                    } else {
                        format!("/{tail}")
                    };
                    carried
                        .utf16_overrides
                        .insert(format!("/replacements/{mapped_index}{suffix}"), units);
                }
            }
        }
    }
    carried
}

/// `getUniqueForkName` (`branch.ts:179`): `"<base> (Branch)"`, or
/// `"<base> (Branch N)"` when the plain form (or a lower N) already exists.
/// Best-effort — a session-scan failure degrades to the un-numbered name rather
/// than blocking the branch.
async fn unique_fork_name(
    lingxi_home: &Path,
    cwd: &str,
    base: &[u16],
    fs: &Arc<dyn FileSystem>,
) -> Vec<u16> {
    let mut plain = base.to_vec();
    plain.extend(" (Branch)".encode_utf16());
    let rows = list_recent_sessions_in_scope(
        lingxi_home,
        cwd,
        SessionDiscoveryScope::Repository,
        usize::MAX,
        fs.clone(),
    )
    .await
    .unwrap_or_default();
    let display_plain: Vec<_> = String::from_utf16_lossy(&plain).encode_utf16().collect();
    let display_fold = folded_title_units(&display_plain);
    let plain_fold = folded_title_units(&plain);
    let ambiguous_query = display_plain.contains(&0xfffd);
    let mut cache = HashMap::new();
    let mut occupied = false;
    // The catalog already holds the complete untruncated custom-or-AI title.
    // Ordinary exact matches need no second transcript read. Recover exact
    // units only when the display projection could conflate a lone surrogate.
    for row in &rows {
        let Some(title) = row.custom_or_ai_title.as_deref() else {
            continue;
        };
        if folded_title_units(&title.encode_utf16().collect::<Vec<_>>()) != display_fold {
            continue;
        }
        if !ambiguous_query && !title.contains('\u{fffd}') {
            occupied = true;
            break;
        }
        let titles = candidate_native_titles(&row.path, &row.uuid.to_string()).await;
        occupied |= titles
            .0
            .as_ref()
            .or(titles.1.as_ref())
            .is_some_and(|title| folded_title_units(title) == plain_fold);
        cache.insert(row.path.clone(), titles);
    }
    if !occupied {
        return plain;
    }

    let mut used = HashSet::from([1_u64]);
    let mut query = base.to_vec();
    query.extend(" (Branch".encode_utf16());
    let display_query: Vec<_> = String::from_utf16_lossy(&query).encode_utf16().collect();
    let query_fold = folded_title_units(&display_query);
    let mut prefix = base.to_vec();
    prefix.extend(" (Branch ".encode_utf16());
    // Numeric slots are custom-title-only. Read metadata solely for catalog
    // rows that match the native prefix query; unrelated transcripts are never
    // reopened. The normal metadata backstop keeps these reads within 64 KiB.
    for row in rows {
        let Some(title) = row.custom_or_ai_title.as_deref() else {
            continue;
        };
        let folded = folded_title_units(&title.encode_utf16().collect::<Vec<_>>());
        if !folded
            .windows(query_fold.len())
            .any(|window| window == query_fold)
        {
            continue;
        }
        let (custom, _) = match cache.remove(&row.path) {
            Some(titles) => titles,
            None => candidate_native_titles(&row.path, &row.uuid.to_string()).await,
        };
        let Some(custom) = custom else {
            continue;
        };
        if custom.starts_with(&prefix) && custom.last() == Some(&u16::from(b')')) {
            let digits = &custom[prefix.len()..custom.len() - 1];
            if !digits.is_empty() && digits.iter().all(|unit| (48..=57).contains(unit)) {
                if let Ok(number) = String::from_utf16_lossy(digits).parse::<u64>() {
                    used.insert(number);
                }
            }
        }
    }
    let mut n = 2;
    while used.contains(&n) {
        n += 1;
    }
    let mut title = base.to_vec();
    title.extend(format!(" (Branch {n})").encode_utf16());
    title
}

fn folded_title_units(units: &[u16]) -> Vec<u16> {
    let whitespace = |unit: u16| {
        char::from_u32(u32::from(unit))
            .is_some_and(lingxi_core::host::effort::javascript_whitespace)
    };
    let start = units
        .iter()
        .position(|unit| !whitespace(*unit))
        .unwrap_or(units.len());
    let end = units
        .iter()
        .rposition(|unit| !whitespace(*unit))
        .map_or(start, |index| index + 1);
    let mut folded = Vec::new();
    let mut text = String::new();
    for scalar in char::decode_utf16(units[start..end].iter().copied()) {
        match scalar {
            Ok(scalar) => text.push(scalar),
            Err(surrogate) => {
                folded.extend(text.to_lowercase().encode_utf16());
                text.clear();
                folded.push(surrogate.unpaired_surrogate());
            }
        }
    }
    folded.extend(text.to_lowercase().encode_utf16());
    folded
}

fn capture_catalog_title(line: &str, id: &str, titles: &mut (Option<Vec<u16>>, Option<Vec<u16>>)) {
    let Ok(row) = Utf16JsonProjection::parse(line) else {
        return;
    };
    if row.string_at("/sessionId") != Some(id) {
        return;
    }
    match row.string_at("/type") {
        Some("custom-title") => {
            if let Some(title) = row.string_units("/customTitle") {
                titles.0 = Some(title);
            }
        }
        Some("ai-title") => {
            if let Some(title) = row.string_units("/aiTitle") {
                titles.1 = Some(title);
            }
        }
        _ => {}
    }
}

async fn candidate_native_titles(path: &Path, id: &str) -> (Option<Vec<u16>>, Option<Vec<u16>>) {
    let mut titles = (None, None);
    let tail = crate::jsonl::read_tail(path);
    for line in tail.lines() {
        capture_catalog_title(line, id, &mut titles);
    }
    let small = tokio::fs::metadata(path)
        .await
        .is_ok_and(|metadata| metadata.len() <= crate::jsonl::LITE_READ_BUF_SIZE as u64);
    if small || titles.0.is_some() {
        return titles;
    }
    // A legacy file may lack the metadata backstop. Stream only this matching
    // candidate to distinguish an old custom title from its later AI title.
    use tokio::io::AsyncBufReadExt;
    let Ok(file) = tokio::fs::File::open(path).await else {
        return titles;
    };
    let mut lines = tokio::io::BufReader::new(file).lines();
    titles = (None, None);
    while let Ok(Some(line)) = lines.next_line().await {
        capture_catalog_title(&line, id, &mut titles);
    }
    titles
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read_row(line: &str) -> JsonlMessage {
        route_lines(line)
            .messages_in_order
            .into_iter()
            .next()
            .unwrap()
    }
    use crate::test_fs::NativeFileSystem;

    /// A unique scratch dir under the OS temp root (session has no `tempfile`
    /// dev-dep; the writer tests use the same pattern).
    fn scratch(tag: &str) -> std::path::PathBuf {
        let dir =
            std::env::temp_dir().join(format!("lingxi-branch-{}-{}", std::process::id(), tag));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create scratch dir");
        dir
    }

    fn user_line(uuid: &str, sid: &str, parent: Option<&str>, text: &str) -> String {
        json!({
            "type": "user",
            "uuid": uuid,
            "parentUuid": parent,
            "sessionId": sid,
            "timestamp": "2026-05-25T12:00:00.000Z",
            "cwd": "/tmp/proj",
            "version": "0.0.0",
            "message": { "role": "user", "content": text },
        })
        .to_string()
    }

    fn fixed_header(sid: &str, mode: &str, epoch: u64) -> String {
        json!({"type":"fixed-session-mode", "sessionId":sid, "sessionMode":mode, "instructionEpoch":epoch}).to_string()
    }

    #[tokio::test]
    async fn branch_keeps_manual_plan_changes_in_order_and_excludes_truncated_suffix() {
        let home = tempfile::tempdir().unwrap();
        let fs: Arc<dyn FileSystem> = Arc::new(NativeFileSystem::new(home.path().to_owned()));
        let src = Uuid::new_v4();
        let dst = Uuid::new_v4();
        let first = Uuid::new_v4().to_string();
        let second = Uuid::new_v4().to_string();
        for active in [true, false] {
            let marker = |id: Uuid, value: bool| {
                json!({"type":"plan-workflow","sessionId":id,"planActive":value}).to_string()
            };
            let mut next: serde_json::Value = serde_json::from_str(&user_line(
                &second,
                &src.to_string(),
                Some(&first),
                "second",
            ))
            .unwrap();
            next["planActive"] = json!(!active);
            let content = [
                fixed_header(&src.to_string(), "code", 0),
                user_line(&first, &src.to_string(), None, "first"),
                marker(src, active),
                next.to_string(),
                marker(src, active),
                marker(Uuid::new_v4(), !active),
                json!({"type":"plan-workflow","sessionId":src,"planActive":!active,"isSidechain":true}).to_string(),
            ].join("\n") + "\n";
            let loaded = route_lines(&content);
            let options = CapturedBranch {
                lingxi_home: home.path(),
                source_cwd: "/tmp/proj",
                target_cwd: "/tmp/proj",
                source_session_id: src,
                target_session_id: dst,
                source_content: &content,
                messages: &loaded.messages_in_order,
                custom_title: Some("branch"),
                mode: None,
            };
            for prompt in [None, Some(Uuid::new_v4())] {
                let branch = render_branch_with_prompt(options, fs.clone(), prompt)
                    .await
                    .unwrap();
                let timeline: Vec<_> = branch
                    .content
                    .lines()
                    .map(|line| serde_json::from_str::<serde_json::Value>(line).unwrap())
                    .filter(|row| row["type"] == "user" || row["type"] == "plan-workflow")
                    .collect();
                assert_eq!(timeline.len(), 4);
                assert_eq!(timeline[0]["uuid"], first);
                assert_eq!(
                    timeline[1],
                    json!({"type":"plan-workflow","sessionId":dst,"planActive":active})
                );
                assert_eq!(timeline[2]["uuid"], second);
                assert_eq!(timeline[2]["planActive"], !active);
                assert_eq!(timeline[3], timeline[1]);
                assert_eq!(branch.result.message_count, 2);
            }
            let truncated = render_branch_from_captured(
                CapturedBranch {
                    messages: &loaded.messages_in_order[..1],
                    ..options
                },
                fs.clone(),
            )
            .await
            .unwrap();
            assert!(!truncated.content.contains("plan-workflow"));
        }
    }

    #[tokio::test]
    async fn published_branch_rejects_same_bytes_replacement_before_receipt() {
        let home = tempfile::tempdir().unwrap();
        let src = Uuid::new_v4();
        let dst = Uuid::new_v4();
        let content = format!(
            "{}\n{}\n",
            fixed_header(&src.to_string(), "code", 0),
            user_line(
                "11111111-1111-4111-8111-111111111111",
                &src.to_string(),
                None,
                "selected"
            )
        );
        let loaded = route_lines(&content);
        let target = session_path(home.path(), "/target", &dst.to_string());
        let saved = target.with_extension("published");
        let fs: Arc<dyn FileSystem> = Arc::new(NativeFileSystem::new(home.path().to_path_buf()));
        let result = create_branch_from_captured_with_hook(
            CapturedBranch {
                lingxi_home: home.path(),
                source_cwd: "/tmp/proj",
                target_cwd: "/target",
                source_session_id: src,
                target_session_id: dst,
                source_content: &content,
                messages: &loaded.messages_in_order,
                custom_title: None,
                mode: None,
            },
            fs,
            None,
            || {
                let bytes = std::fs::read(&target).unwrap();
                std::fs::rename(&target, &saved).unwrap();
                std::fs::write(&target, bytes).unwrap();
            },
        )
        .await;
        assert!(result.is_err());
        assert_eq!(
            std::fs::read(target).unwrap(),
            std::fs::read(saved).unwrap()
        );
    }

    #[test]
    fn fork_checkpoints_preserve_order_and_drop_updated_or_unselected_backups() {
        let [a, b, c] = std::array::from_fn::<_, 3, _>(|_| Uuid::new_v4().to_string());
        let record = |id: &str| {
            crate::file_history::cli_snapshot_line_json(
                &crate::file_history::SnapshotRecord {
                    message_id: Uuid::parse_str(id).unwrap(),
                    tracked_file_backups: Default::default(),
                },
                "2026-12-16T04:00:00.000Z",
            )
        };
        let first = record(&a).to_string();
        let second = record(&b).to_string();
        let discarded = record(&c).to_string();
        let source = format!("{first}\n{second}\n{discarded}\n");
        let prompts = HashSet::from([a.as_str(), b.as_str()]);
        assert_eq!(
            conversation_checkpoints(&source, &prompts),
            [first.as_str(), second.as_str()]
        );
        let mut changed = record(&a);
        changed["snapshot"]["trackedFileBackups"] = json!({"edited.txt":{"version":1}});
        let updated = format!("{source}{changed}\n");
        assert_eq!(
            conversation_checkpoints(&updated, &prompts),
            [second.as_str()]
        );
        let mut mismatch = record(&b);
        mismatch["snapshot"]["messageId"] = json!(c);
        assert!(conversation_checkpoints(&format!("{updated}{mismatch}\n"), &prompts).is_empty());
    }

    fn content_replacement_line(sid: &str, path: &str, agent_id: Option<&str>) -> String {
        let mut value = json!({
            "type": "content-replacement",
            "sessionId": sid,
            "replacements": [{ "path": path, "text": format!("replacement-{path}") }],
        });
        if let Some(agent_id) = agent_id {
            value["agentId"] = json!(agent_id);
        }
        value.to_string()
    }

    fn marble_line(kind: &str, sid: &str, field: &str, payload: &str) -> String {
        let mut value = json!({
            "type": kind,
            "sessionId": sid,
        });
        value[field] = json!(payload);
        value.to_string()
    }

    #[tokio::test]
    async fn captured_branch_publishes_selected_exact_history_with_a_fresh_profile() {
        use crate::jsonl::exact_json::parse_exact_json;

        let home = tempfile::tempdir().unwrap();
        let source_cwd = "/captured-source";
        let target_cwd = "/captured-target";
        let src = Uuid::new_v4();
        let dst = Uuid::new_v4();
        let first_uuid = "11111111-1111-1111-1111-111111111111";
        let second_uuid = "22222222-2222-2222-2222-222222222222";
        let first = format!(
            r#"{{"type":"user","uuid":"{first_uuid}","parentUuid":null,"sessionId":"{src}","timestamp":"2026-05-25T12:00:00.000Z","cwd":"{source_cwd}","version":"0.0.0","origin":{{"type":"skill_activation","context_epoch":12,"skill_name":"copied"}},"message":{{"role":"user","content":"exact \ud83d"}}}}"#
        );
        let second = user_line(second_uuid, &src.to_string(), Some(first_uuid), "selected");
        let mut excluded: serde_json::Value = serde_json::from_str(&user_line(
            "33333333-3333-3333-3333-333333333333",
            &src.to_string(),
            Some(second_uuid),
            "excluded",
        ))
        .unwrap();
        excluded["origin"] = json!({"type":"skill_activation", "context_epoch":99});
        let captured = format!(
            "{}\n{first}\n{second}\n{excluded}\n{}\n{}\n{}\n",
            fixed_header(&src.to_string(), "code", 8),
            format!(
                r#"{{"type":"content-replacement","sessionId":"{src}","replacements":[{{"text":"\ude00"}}]}}"#
            ),
            json!({"type":"history-suppression", "sessionId":src.to_string(), "cause":"manual"}),
            json!({"type":"atis-latch", "sessionId":src.to_string(), "atis":"token"}),
        );
        let routed = route_lines(&captured);
        assert_eq!(routed.messages_in_order.len(), 3);

        // The file may change after capture; the helper must neither reread nor
        // overwrite it and must construct the branch from the captured bytes.
        let source = session_path(home.path(), source_cwd, &src.to_string());
        tokio::fs::create_dir_all(source.parent().unwrap())
            .await
            .unwrap();
        tokio::fs::write(&source, "later source contents\n")
            .await
            .unwrap();
        let fs: Arc<dyn FileSystem> = Arc::new(NativeFileSystem::new(home.path().to_path_buf()));
        let options = CapturedBranch {
            lingxi_home: home.path(),
            source_cwd,
            target_cwd,
            source_session_id: src,
            target_session_id: dst,
            source_content: &captured,
            messages: &routed.messages_in_order[..2],
            custom_title: None,
            mode: None,
        };
        let rendered = render_branch_from_captured(options, fs.clone())
            .await
            .unwrap();
        assert!(!session_path(home.path(), target_cwd, &dst.to_string()).exists());
        assert_eq!(rendered.result.new_session_id, dst);
        let rendered_route = route_lines(&rendered.content);
        assert_eq!(rendered_route.messages_in_order.len(), 2);
        let result = create_branch_from_captured(options, fs).await.unwrap();
        assert_eq!(result.result.new_session_id, dst);
        assert_eq!(result.result.message_count, 2);
        assert_eq!(
            tokio::fs::read_to_string(source).await.unwrap(),
            "later source contents\n"
        );

        let output =
            tokio::fs::read_to_string(session_path(home.path(), target_cwd, &dst.to_string()))
                .await
                .unwrap();
        let target = route_lines(&output);
        assert_eq!(target.messages_in_order.len(), 2);
        assert!(target.session_history_suppressed);
        assert_eq!(
            target
                .atis_latches
                .get(&dst.to_string())
                .map(String::as_str),
            Some("token")
        );
        for (index, message) in target.messages_in_order.iter().enumerate() {
            assert_eq!(message.session_id, dst.to_string());
            assert_eq!(message.cwd, target_cwd);
            assert_eq!(
                message.extra.string_at("/forkedFrom/sessionId"),
                Some(src.to_string().as_str())
            );
            assert_eq!(
                message.extra.string_at("/forkedFrom/messageUuid"),
                Some(message.uuid.as_str())
            );
            assert_eq!(
                message.parent_uuid.as_deref(),
                (index == 1).then_some(first_uuid)
            );
        }
        let copied_first = output
            .lines()
            .find(|line| line.contains(first_uuid))
            .unwrap();
        let original = parse_exact_json(&first).unwrap();
        let copied = parse_exact_json(copied_first).unwrap();
        assert_eq!(copied.value["message"], original.value["message"]);
        assert_eq!(copied.value["origin"], original.value["origin"]);
        assert_eq!(copied.utf16_overrides, original.utf16_overrides);
        let replacement = output
            .lines()
            .find_map(|line| {
                let exact = parse_exact_json(line).ok()?;
                (exact.value["type"] == "content-replacement").then_some(exact)
            })
            .unwrap();
        assert_eq!(replacement.value["sessionId"], dst.to_string());
        assert_eq!(
            replacement.utf16_overrides.get("/replacements/0/text"),
            Some(&vec![0xde00])
        );
        let profile = output
            .lines()
            .find_map(|line| {
                let value: serde_json::Value = serde_json::from_str(line).ok()?;
                (value["type"] == "fixed-session-mode").then_some(value)
            })
            .unwrap();
        assert_eq!(profile["sessionMode"], "code");
        assert_eq!(profile["instructionEpoch"], 13);
    }

    #[tokio::test]
    async fn captured_branch_rejects_collision_source_identity_and_exhausted_epoch() {
        let home = tempfile::tempdir().unwrap();
        let cwd = "/captured-failures";
        let src = Uuid::new_v4();
        let dst = Uuid::new_v4();
        let source = user_line(
            "11111111-1111-1111-1111-111111111111",
            &src.to_string(),
            None,
            "test",
        );
        let captured = format!("{}\n{source}\n", fixed_header(&src.to_string(), "code", 0));
        let routed = route_lines(&captured);
        let fs: Arc<dyn FileSystem> = Arc::new(NativeFileSystem::new(home.path().to_path_buf()));
        let target = session_path(home.path(), cwd, &dst.to_string());
        tokio::fs::create_dir_all(target.parent().unwrap())
            .await
            .unwrap();
        tokio::fs::write(&target, "existing target\n")
            .await
            .unwrap();
        let options = CapturedBranch {
            lingxi_home: home.path(),
            source_cwd: cwd,
            target_cwd: cwd,
            source_session_id: src,
            target_session_id: dst,
            source_content: &captured,
            messages: &routed.messages_in_order,
            custom_title: None,
            mode: None,
        };
        assert!(create_branch_from_captured(options, fs.clone())
            .await
            .is_err());
        assert_eq!(
            tokio::fs::read_to_string(&target).await.unwrap(),
            "existing target\n"
        );
        assert!(matches!(
            create_branch_from_captured(
                CapturedBranch {
                    target_session_id: src,
                    ..options
                },
                fs.clone()
            )
            .await,
            Err(BranchError::TargetIsSource)
        ));

        let override_target = Uuid::new_v4();
        assert!(matches!(
            render_branch_from_captured(
                CapturedBranch {
                    target_session_id: override_target,
                    mode: Some(crate::jsonl::SessionMode::Chat),
                    ..options
                },
                fs.clone(),
            )
            .await,
            Err(BranchError::ModeMismatch)
        ));
        assert!(!session_path(home.path(), cwd, &override_target.to_string()).exists());

        let invalid = format!("{source}\n{{\"type\":\"session-mode\",\"sessionId\":\"{src}\",\"sessionMode\":\"unknown\"}}\n");
        assert!(matches!(
            create_branch_from_captured(
                CapturedBranch {
                    target_session_id: Uuid::new_v4(),
                    source_content: &invalid,
                    ..options
                },
                fs,
            )
            .await,
            Err(BranchError::InvalidModeMetadata(_))
        ));
    }

    #[tokio::test]
    async fn branch_keeps_fixed_mode_and_uses_fresh_instruction_epoch() {
        let home = tempfile::tempdir().unwrap();
        let cwd = "/profiled-branch";
        let src = Uuid::new_v4();
        let sid = src.to_string();
        let path = session_path(home.path(), cwd, &sid);
        tokio::fs::create_dir_all(path.parent().unwrap())
            .await
            .unwrap();
        let message = user_line(
            "11111111-1111-1111-1111-111111111111",
            &sid,
            None,
            "copied instruction",
        );
        tokio::fs::write(
            &path,
            format!("{}\n{message}\n", fixed_header(&sid, "code", 7)),
        )
        .await
        .unwrap();
        let fs: Arc<dyn FileSystem> = Arc::new(NativeFileSystem::new(home.path().to_path_buf()));
        assert!(matches!(
            create_branch_with_mode(
                home.path(),
                cwd,
                src,
                None,
                crate::jsonl::SessionMode::Chat,
                fs.clone()
            )
            .await,
            Err(BranchError::ModeMismatch)
        ));
        let branch = create_branch_with_mode(
            home.path(),
            cwd,
            src,
            None,
            crate::jsonl::SessionMode::Code,
            fs,
        )
        .await
        .unwrap();
        let raw = tokio::fs::read_to_string(session_path(
            home.path(),
            cwd,
            &branch.new_session_id.to_string(),
        ))
        .await
        .unwrap();
        let profile = crate::jsonl::JsonlWriter::fixed_session_profile_from_source(
            &raw,
            &branch.new_session_id.to_string(),
        )
        .unwrap();
        assert_eq!(profile.mode, crate::jsonl::SessionMode::Code);
        assert_eq!(profile.instruction_epoch, 8);
        assert!(raw.contains("copied instruction"));
    }

    #[tokio::test]
    async fn branch_copies_inline_visualizations_under_the_new_root_session() {
        let home = tempfile::tempdir().unwrap();
        let cwd = "/viz-fixture";
        let src = Uuid::new_v4();
        let source = session_path(home.path(), cwd, &src.to_string());
        tokio::fs::create_dir_all(source.parent().unwrap())
            .await
            .unwrap();
        let src_sid = src.to_string();
        let line = user_line(
            "11111111-1111-1111-1111-111111111111",
            &src_sid,
            None,
            "plot it",
        );
        tokio::fs::write(
            &source,
            format!("{}\n{line}\n", fixed_header(&src_sid, "code", 0)),
        )
        .await
        .unwrap();
        let fs: Arc<dyn FileSystem> = Arc::new(NativeFileSystem::new(home.path().to_path_buf()));
        let store = visualization::VisualizationStore::new(fs.clone(), home.path().to_path_buf());
        let reference = store
            .publish(
                &visualization::Publisher {
                    root_session: src,
                    agent_id: None,
                },
                None,
                "Chart",
                "<p>x</p>",
                0,
            )
            .await
            .unwrap()
            .reference;
        store
            .write_state(src, &reference, 0, "1", "null")
            .await
            .unwrap();

        let fork = create_branch(home.path(), cwd, src, None, fs)
            .await
            .unwrap();

        let copied = store
            .read_revision(fork.new_session_id, &reference)
            .await
            .unwrap();
        assert_eq!(copied.fragment, "<p>x</p>");
        store
            .write_state(fork.new_session_id, &reference, 1, "2", "null")
            .await
            .unwrap();
        assert_eq!(store.read_state(src, &reference).await.unwrap().version, 1);
    }

    #[tokio::test]
    async fn branch_preserves_exact_native_peer_body_and_model_text() {
        use crate::jsonl::exact_json::{
            message_utf16_overrides, parse_exact_json, PRIVATE_UTF16_KEY,
        };
        let home = tempfile::tempdir().unwrap();
        let cwd = "/native-fixture";
        let src = Uuid::parse_str("11111111-2222-4333-8444-555555555555").unwrap();
        let fixture = include_str!("../tests/fixtures/handback_exact_utf16_2_1_286.jsonl");
        let source = session_path(home.path(), cwd, &src.to_string());
        tokio::fs::create_dir_all(source.parent().unwrap())
            .await
            .unwrap();
        let body = format!("{}\n{fixture}{{\"type\":\"content-replacement\",\"sessionId\":\"{src}\",\"replacements\":[{{\"text\":\"\\ud83d\"}}]}}\n{{\"type\":\"content-replacement\",\"sessionId\":\"{src}\",\"replacements\":[{{\"text\":\"\\ude00\"}}]}}\n", fixed_header(&src.to_string(), "code", 0));
        tokio::fs::write(&source, &body).await.unwrap();
        let fs: Arc<dyn FileSystem> = Arc::new(NativeFileSystem::new(home.path().to_path_buf()));
        let fork = create_branch(home.path(), cwd, src, Some("Exact peer history"), fs)
            .await
            .unwrap();
        assert_eq!(fork.message_count, 4);
        let written = tokio::fs::read_to_string(session_path(
            home.path(),
            cwd,
            &fork.new_session_id.to_string(),
        ))
        .await
        .unwrap();
        let restored = route_lines(&written);
        assert_eq!(restored.malformed_line_count, 0);
        assert_eq!(restored.messages_in_order.len(), 4);
        for ((native, original), message) in written
            .lines()
            .skip(1)
            .take(4)
            .zip(fixture.lines())
            .zip(&restored.messages_in_order)
        {
            let native = parse_exact_json(native).unwrap();
            let original = parse_exact_json(original).unwrap();
            assert_eq!(native.utf16_overrides, original.utf16_overrides);
            assert_eq!(message_utf16_overrides(message), original.utf16_overrides);
            assert_eq!(native.value["message"], original.value["message"]);
            assert_eq!(native.value["origin"], original.value["origin"]);
            assert_eq!(native.value["origin"]["kind"], "peer");
            assert_eq!(native.value["sessionId"], fork.new_session_id.to_string());
            assert!(native.value.get(PRIVATE_UTF16_KEY).is_none());
            assert!(native.value.get("deliveryId").is_none());
        }
        let replacement = written
            .lines()
            .find_map(|line| {
                let exact = parse_exact_json(line).ok()?;
                (exact.value["type"] == "content-replacement").then_some(exact)
            })
            .unwrap();
        assert_eq!(
            replacement.utf16_overrides,
            Utf16Overrides::from([
                ("/replacements/0/text".into(), vec![0xd83d]),
                ("/replacements/1/text".into(), vec![0xde00]),
            ])
        );
        assert!(replacement.value.get(PRIVATE_UTF16_KEY).is_none());
        assert_eq!(tokio::fs::read_to_string(source).await.unwrap(), body);
    }

    #[tokio::test]
    async fn branch_rewrites_session_rechains_and_stamps_forked_from() {
        let home = scratch("rewrite");
        let cwd = "/tmp/proj";
        let src = Uuid::new_v4();
        let src_sid = src.to_string();
        let path = session_path(&home, cwd, &src_sid);
        tokio::fs::create_dir_all(path.parent().unwrap())
            .await
            .unwrap();
        let body = format!(
            "{}\n{}\n",
            user_line(
                "11111111-1111-1111-1111-111111111111",
                &src_sid,
                None,
                "first prompt"
            ),
            user_line(
                "22222222-2222-2222-2222-222222222222",
                &src_sid,
                Some("11111111-1111-1111-1111-111111111111"),
                "second",
            ),
        );
        let body = format!("{}\n{body}", fixed_header(&src_sid, "code", 0));
        tokio::fs::write(&path, body.clone()).await.unwrap();

        let fs: Arc<dyn FileSystem> =
            Arc::new(NativeFileSystem::new(std::path::PathBuf::from(cwd)));
        let result = create_branch(&home, cwd, src, None, fs)
            .await
            .expect("branch");
        assert_eq!(result.message_count, 2);
        assert_ne!(result.new_session_id, src);
        assert!(result.title.contains("(Branch)"), "got {}", result.title);

        let new_sid = result.new_session_id.to_string();
        let written = tokio::fs::read_to_string(session_path(&home, cwd, &new_sid))
            .await
            .unwrap();
        let lines: Vec<&str> = written.lines().collect();
        // 2 conversation lines + custom-title + agent-name + fresh profile.
        assert_eq!(lines.len(), 5);
        let first = read_row(lines[1]);
        assert_eq!(first.session_id, new_sid);
        assert_eq!(first.parent_uuid, None, "first entry re-roots the chain");
        assert_eq!(
            first.extra.string_at("/forkedFrom/sessionId").unwrap(),
            src_sid
        );
        let second = read_row(lines[2]);
        assert_eq!(
            second.parent_uuid.as_deref(),
            Some("11111111-1111-1111-1111-111111111111"),
            "parentUuid rechained to the prior ORIGINAL uuid"
        );
        let title_line: serde_json::Value = serde_json::from_str(lines[3]).unwrap();
        assert_eq!(title_line["type"], "custom-title");
        assert_eq!(title_line["sessionId"], new_sid);
        let _ = std::fs::remove_dir_all(&home);
    }

    #[tokio::test]
    async fn branch_copies_active_sidecars_in_create_fork_order() {
        let home = scratch("sidecars");
        let cwd = "/tmp/proj";
        let src = Uuid::new_v4();
        let src_sid = src.to_string();
        let path = session_path(&home, cwd, &src_sid);
        tokio::fs::create_dir_all(path.parent().unwrap())
            .await
            .unwrap();
        let body = format!(
            "{}\n{}\n{}\n{}\n{}\n{}\n{}\n{}\n{}\n{}\n{}\n{}\n{}\n",
            user_line(
                "11111111-1111-1111-1111-111111111111",
                &src_sid,
                None,
                "first prompt"
            ),
            user_line(
                "22222222-2222-2222-2222-222222222222",
                &src_sid,
                Some("11111111-1111-1111-1111-111111111111"),
                "second",
            ),
            content_replacement_line(&src_sid, "a.txt", None),
            content_replacement_line(&src_sid, "c.txt", None),
            marble_line("marble-origami-commit", &src_sid, "commit", "pre-reset",),
            marble_line("marble-origami-reset", &src_sid, "reason", "manual",),
            content_replacement_line(&src_sid, "b.txt", Some("agent-1")),
            marble_line(
                "marble-origami-snapshot",
                &src_sid,
                "snapshot",
                "post-reset",
            ),
            json!({
                "type": "history-suppression",
                "sessionId": src_sid,
                "cause": "manual",
                "ts": "2026-08-25T00:00:00.000Z",
            }),
            json!({
                "type": "relocated",
                "sessionId": src_sid,
                "relocatedCwd": "/tmp/old",
            }),
            json!({
                "type": "relocated",
                "sessionId": src_sid,
                "relocatedCwd": "/tmp/new",
            }),
            json!({
                "type": "atis-latch",
                "sessionId": src_sid,
                "atis": "atis-token",
            }),
            json!({
                "type": "atis-latch",
                "sessionId": src_sid,
                "atis": "invalid token",
            }),
        );
        let body = format!("{}\n{body}", fixed_header(&src_sid, "code", 0));
        tokio::fs::write(&path, body.clone()).await.unwrap();

        let fs: Arc<dyn FileSystem> =
            Arc::new(NativeFileSystem::new(std::path::PathBuf::from(cwd)));
        let result = create_branch(&home, cwd, src, None, fs)
            .await
            .expect("branch");

        let new_sid = result.new_session_id.to_string();
        let written = tokio::fs::read_to_string(session_path(&home, cwd, &new_sid))
            .await
            .unwrap();
        let lines: Vec<&str> = written.lines().collect();
        assert_eq!(lines.len(), 9);

        let suppression: serde_json::Value = serde_json::from_str(lines[1]).unwrap();
        assert_eq!(suppression["type"], "history-suppression");
        assert_eq!(suppression["sessionId"], json!(new_sid));
        assert_eq!(suppression["cause"], "fork_inherit");
        assert!(suppression["ts"]
            .as_str()
            .is_some_and(|ts| ts.ends_with('Z') && ts.contains('T')));

        let first = read_row(lines[2]);
        let second = read_row(lines[3]);
        assert_eq!(first.uuid, "11111111-1111-1111-1111-111111111111");
        assert_eq!(second.uuid, "22222222-2222-2222-2222-222222222222");

        let sidecar: serde_json::Value = serde_json::from_str(lines[4]).unwrap();
        assert_eq!(sidecar["type"], "content-replacement");
        assert_eq!(sidecar["sessionId"], json!(new_sid));
        assert_eq!(
            sidecar["replacements"]
                .as_array()
                .unwrap()
                .iter()
                .filter_map(|value| value.get("path").and_then(|value| value.as_str()))
                .collect::<Vec<_>>(),
            vec!["a.txt", "c.txt", "b.txt"],
            "branch must flatten source session and agent replacements in source encounter order",
        );
        assert!(
            sidecar.get("agentId").is_none(),
            "agent-level replacements must not be carried onto the branch transcript",
        );

        let relocated: serde_json::Value = serde_json::from_str(lines[5]).unwrap();
        assert_eq!(relocated["type"], "relocated");
        assert_eq!(relocated["sessionId"], json!(new_sid));
        assert_eq!(relocated["relocatedCwd"], "/tmp/new");

        let atis: serde_json::Value = serde_json::from_str(lines[6]).unwrap();
        assert_eq!(atis["type"], "atis-latch");
        assert_eq!(atis["sessionId"], json!(new_sid));
        assert_eq!(atis["atis"], "atis-token");

        let title: serde_json::Value = serde_json::from_str(lines[7]).unwrap();
        assert_eq!(title["type"], "custom-title");

        let source_after = tokio::fs::read_to_string(&path).await.unwrap();
        assert_eq!(source_after, body, "the source session must stay untouched");
        let _ = std::fs::remove_dir_all(&home);
    }

    #[tokio::test]
    async fn missing_source_is_no_conversation() {
        let home = scratch("missing");
        let fs: Arc<dyn FileSystem> =
            Arc::new(NativeFileSystem::new(std::path::PathBuf::from("/tmp/proj")));
        let err = create_branch(&home, "/tmp/proj", Uuid::new_v4(), None, fs)
            .await
            .unwrap_err();
        assert!(matches!(err, BranchError::NoConversation));
        let _ = std::fs::remove_dir_all(&home);
    }

    /// v3: forking a chat INTO an app workspace — the target project dir does
    /// not exist yet (created), every copied entry re-roots on the target
    /// cwd, `forkedFrom` still points home, and the SOURCE file is untouched.
    #[tokio::test]
    async fn cross_cwd_branch_creates_the_target_catalog_and_rewrites_cwd() {
        let home = scratch("cross-cwd");
        let source_cwd = "/tmp/proj";
        let target_cwd = "/data/apps/zz9/workspace";
        let src = Uuid::new_v4();
        let src_sid = src.to_string();
        let path = session_path(&home, source_cwd, &src_sid);
        tokio::fs::create_dir_all(path.parent().unwrap())
            .await
            .unwrap();
        let body = format!(
            "{}\n{}\n",
            user_line(
                "11111111-1111-1111-1111-111111111111",
                &src_sid,
                None,
                "make me an app"
            ),
            user_line(
                "22222222-2222-2222-2222-222222222222",
                &src_sid,
                Some("11111111-1111-1111-1111-111111111111"),
                "it tracks habits",
            ),
        );
        let body = format!("{}\n{body}", fixed_header(&src_sid, "code", 0));
        tokio::fs::write(&path, body.clone()).await.unwrap();

        let fs: Arc<dyn FileSystem> =
            Arc::new(NativeFileSystem::new(std::path::PathBuf::from(source_cwd)));
        let result = create_branch_to_cwd(&home, source_cwd, target_cwd, src, Some("习惯"), fs)
            .await
            .expect("cross-cwd branch");
        assert_eq!(result.message_count, 2);

        let new_sid = result.new_session_id.to_string();
        // The fork lives under the TARGET cwd's (freshly created) project dir.
        let dst = session_path(&home, target_cwd, &new_sid);
        let written = tokio::fs::read_to_string(&dst).await.expect("fork exists");
        let lines: Vec<&str> = written.lines().collect();
        assert_eq!(lines.len(), 5);
        for line in &lines[1..3] {
            let entry = read_row(line);
            assert_eq!(entry.session_id, new_sid);
            assert_eq!(
                entry.cwd, target_cwd,
                "copied entries must re-root on the target cwd"
            );
            assert_eq!(
                entry.extra.string_at("/forkedFrom/sessionId"),
                Some(src_sid.as_str()),
                "the back-reference still names the source session"
            );
        }
        // Nothing was written into the SOURCE catalog, and the source file
        // is byte-identical.
        assert!(!session_path(&home, source_cwd, &new_sid).exists());
        let source_after = tokio::fs::read_to_string(&path).await.unwrap();
        assert_eq!(source_after, body, "the source session must not move");
        let _ = std::fs::remove_dir_all(&home);
    }
}
