//! Prefetch the selector result in parallel with the main API call.
//!
//! The runtime kicks off this prefetch as soon as it knows the turn
//! query; the result is awaited just before assembling the next prompt.
//!
//! P0.1: the pending handle resolves to a `Vec<`[`SurfacedMemory`]`>` — the
//! exact shape [`crate::surfacing::render_surfacing_messages`] renders — so the
//! orchestrator's `relevant_memory_reminder_messages` can await this handle and
//! render the surfaced block with no further disk work.
//!
//! Two construction modes:
//! - [`MemoryPrefetch::new`] binds a real [`MemorySelector`] + memdir
//!   [`MemdirRoots`]: [`MemoryPrefetch::start`] scans the memdir, asks the
//!   selector (a side query on the live session route) which entries are relevant to the turn
//!   query, and maps the chosen entries to [`SurfacedMemory`]. The host may
//!   keep this handle dormant while the live auto-memory gate is off; only an
//!   enabled prefetch scans files or calls the selector.
//! - [`MemoryPrefetch::with_fixed_result`] resolves to a PRE-SELECTED set,
//!   bypassing the selector — the deterministic seam the orchestrator's
//!   surfacing tests drive, and the injection seam a composition root uses when
//!   it has already selected the relevant memories out of band.
//!
//! A prefetch with neither a selector+roots nor a fixed result resolves to an
//! EMPTY set, so the surfacing reminder is a strict no-op and the locked
//! fixtures stay byte-identical.

use crate::inventory::{scan_topics, Topic};
use crate::memdir::MemdirRoots;
use crate::selector::{Candidate, MemorySelector, SelectorHistory};
use crate::surfacing::SurfacedMemory;
use lingxi_core::host::effort::{javascript_whitespace, trim_js_whitespace};
use lingxi_core::host::RuntimeSpawner;
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use tokio::sync::oneshot;

/// Side-channel that fires the memory selector concurrently with the
/// main turn.
pub struct MemoryPrefetch {
    /// Live auto-memory gate. Roots remain configured while dormant so a
    /// later settings change can activate the same per-project store.
    enabled: AtomicBool,
    /// Selector that ranks the available memory set via a side query. `Some` on
    /// the real path ([`Self::new`]); `None` for the fixed-result seam.
    selector: Option<Arc<MemorySelector>>,
    /// Runtime adapter used to spawn the background task.
    runtime: Arc<dyn RuntimeSpawner>,
    /// memdir roots to scan for candidate memories. `Some` on the real path
    /// (paired with `selector`); `None` for the fixed-result seam.
    roots: Option<RwLock<MemdirRoots>>,
    /// Pre-resolved surfaced set: when `Some`, [`Self::start`] short-circuits
    /// to this set instead of running the selector. `None` ⇒ the selector path
    /// (or, with no selector/roots, an empty inert result).
    fixed_result: Option<Vec<SurfacedMemory>>,
    /// Only consumed results contribute to this session's selector exchange.
    replay: Arc<Mutex<Replay>>,
}

#[derive(Default)]
struct Replay {
    generation: u64,
    scope: Option<(String, String, Option<String>)>,
    history: SelectorHistory,
}

struct Selection {
    files: Vec<SurfacedMemory>,
    replay: Option<(Arc<Mutex<Replay>>, u64, SelectorHistory)>,
}

impl Selection {
    fn fixed(files: Vec<SurfacedMemory>) -> Self {
        Self {
            files,
            replay: None,
        }
    }

    fn consume(self) -> Vec<SurfacedMemory> {
        if let Some((owner, generation, mut history)) = self.replay {
            let mut replay = owner
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if generation != replay.generation {
                return Vec::new();
            }
            history
                .surfaced
                .extend(self.files.iter().map(|file| file.path.clone()));
            replay.history = history;
        }
        self.files
    }
}

/// Handle awaiting an in-flight prefetch.
pub struct PendingMemoryPrefetch {
    /// Receiver that produces the surfaced-memory set (ready to render).
    rx: tokio::sync::Mutex<Option<oneshot::Receiver<Selection>>>,
}

impl PendingMemoryPrefetch {
    /// Await the in-flight prefetch, consuming the one-shot receiver.
    ///
    /// Returns the surfaced-memory set, or an empty vec if the receiver was
    /// already taken or the background task dropped its sender (e.g. a cancelled
    /// turn). Never errors — a failed prefetch must not break the turn.
    pub async fn take(&self) -> Vec<SurfacedMemory> {
        let rx = self.rx.lock().await.take();
        match rx {
            Some(rx) => rx.await.map(Selection::consume).unwrap_or_default(),
            None => Vec::new(),
        }
    }

    /// Non-consuming readiness probe used by the turn loop to keep selector
    /// latency off the model-call critical path.
    ///
    /// `oneshot::Receiver::try_recv` consumes a ready value, so this method
    /// immediately re-buffers it in a fresh one-shot for [`Self::take`].
    #[must_use]
    pub fn is_ready(&self) -> bool {
        let Ok(mut guard) = self.rx.try_lock() else {
            return false;
        };
        match guard.as_mut() {
            Some(rx) => match rx.try_recv() {
                Ok(value) => {
                    let (tx, replacement) = oneshot::channel();
                    let _ = tx.send(value);
                    *guard = Some(replacement);
                    true
                }
                Err(tokio::sync::oneshot::error::TryRecvError::Closed) => true,
                Err(tokio::sync::oneshot::error::TryRecvError::Empty) => false,
            },
            None => true,
        }
    }
}

impl MemoryPrefetch {
    /// Construct a prefetcher bound to a selector, the platform runtime, and the
    /// memdir roots to scan. [`Self::start`] runs the real selection path.
    #[must_use]
    pub fn new(
        selector: Arc<MemorySelector>,
        runtime: Arc<dyn RuntimeSpawner>,
        roots: MemdirRoots,
    ) -> Self {
        Self {
            enabled: AtomicBool::new(true),
            selector: Some(selector),
            runtime,
            roots: Some(RwLock::new(roots)),
            fixed_result: None,
            replay: Arc::default(),
        }
    }

    /// The user memdir path this prefetcher scans (`<config-home>/memdir/`), when
    /// wired with real roots (`Self::new`). `None` for the fixed-result/inert
    /// construction. Used by the system-prompt builder so the `# Memory` section
    /// points the model at exactly the directory the prefetch reads back.
    #[must_use]
    pub fn user_memdir(&self) -> Option<PathBuf> {
        if !self.is_enabled() {
            return None;
        }
        self.configured_user_memdir()
    }

    /// The configured store, including while auto-memory is disabled. The
    /// host uses this path to create the directory before activating recall;
    /// obtaining the path performs no filesystem or provider operations.
    #[must_use]
    pub fn configured_user_memdir(&self) -> Option<PathBuf> {
        self.roots.as_ref().map(|roots| {
            roots
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .user_memdir
                .clone()
        })
    }

    /// Replace the admitted local store after the host has cancelled writers
    /// and discarded pending recall from the previous directory. Existing
    /// directories and their contents are retained.
    pub fn retarget_user_memdir(&self, directory: PathBuf) {
        if let Some(roots) = &self.roots {
            roots
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .user_memdir = directory;
            self.reset_replay();
        }
    }

    /// Update the live gate after resolving the current admitted settings.
    pub fn set_enabled(&self, enabled: bool) {
        self.enabled.store(enabled, Ordering::Release);
        if !enabled {
            self.reset_replay();
        }
    }

    /// Forget the private query exchange on clear or resume. An outstanding
    /// prefetch owned by the old context cannot restore that exchange.
    pub fn reset_replay(&self) {
        let mut replay = self
            .replay
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *replay = Replay {
            generation: replay.generation.wrapping_add(1),
            ..Replay::default()
        };
    }

    /// Whether this store currently participates in recall and prompt assembly.
    #[must_use]
    pub fn is_enabled(&self) -> bool {
        self.enabled.load(Ordering::Acquire)
    }

    /// Live selections are collected after a tool result. Preselected
    /// out-of-band memories are available at the beginning of the turn.
    #[must_use]
    pub fn uses_selector(&self) -> bool {
        self.selector.is_some()
    }

    /// Construct a prefetcher that resolves to a PRE-SELECTED surfaced set,
    /// bypassing the selector body. Used by a composition root that has already
    /// picked the relevant memories, and by the orchestrator's surfacing tests
    /// to drive `relevant_memory_reminder_messages` deterministically. The result
    /// is buffered before [`Self::start`] returns; no selector is needed.
    #[must_use]
    pub fn with_fixed_result(
        runtime: Arc<dyn RuntimeSpawner>,
        result: Vec<SurfacedMemory>,
    ) -> Self {
        Self {
            enabled: AtomicBool::new(true),
            selector: None,
            runtime,
            roots: None,
            fixed_result: Some(result),
            replay: Arc::default(),
        }
    }

    /// Kick off a background selector call and return a pending handle.
    ///
    /// - A [`Self::with_fixed_result`] set is shipped verbatim.
    /// - Otherwise, when a selector + memdir roots are wired ([`Self::new`]),
    ///   the background task scans the memdir, runs the selector over the turn
    ///   `query`, and ships the chosen entries as [`SurfacedMemory`].
    /// - With neither, it ships an EMPTY set (inert surfacing reminder).
    /// `model` and `profile` are captured from the live route for this turn.
    ///
    /// `_memory_dir` (the orchestrator's cwd) is currently unused: the memdir
    /// roots are host-configured. Trusted source changes retarget the store
    /// through [`Self::retarget_user_memdir`] instead of changing it here.
    pub async fn start(
        &self,
        query: String,
        model: String,
        profile: Option<String>,
        memory_dir: PathBuf,
    ) -> PendingMemoryPrefetch {
        self.start_for_session(query, model, profile, memory_dir, None)
            .await
    }

    /// Start a prefetch while excluding the live session's own memory artifact.
    ///
    /// A session-memory extraction can complete between model-loop iterations.
    /// Passing the current session id here prevents that newly-written file from
    /// becoming selector input for the same live session while leaving memories
    /// from prior sessions eligible for surfacing.
    pub async fn start_for_session(
        &self,
        query: String,
        model: String,
        profile: Option<String>,
        _memory_dir: PathBuf,
        current_session_id: Option<String>,
    ) -> PendingMemoryPrefetch {
        let (tx, rx) = oneshot::channel();

        if !self.is_enabled() {
            let _ = tx.send(Selection::fixed(Vec::new()));
            return PendingMemoryPrefetch {
                rx: tokio::sync::Mutex::new(Some(rx)),
            };
        }

        if let Some(fixed) = self.fixed_result.clone() {
            let _ = tx.send(Selection::fixed(fixed));
            return PendingMemoryPrefetch {
                rx: tokio::sync::Mutex::new(Some(rx)),
            };
        }

        // The native relevance query requires an interior ECMAScript
        // whitespace separator. This check does not apply to injected results.
        if !trim_js_whitespace(&query).contains(javascript_whitespace) {
            let _ = tx.send(Selection::fixed(Vec::new()));
            return PendingMemoryPrefetch {
                rx: tokio::sync::Mutex::new(Some(rx)),
            };
        }

        let (Some(selector), Some(roots)) = (self.selector.clone(), self.roots.as_ref()) else {
            let _ = tx.send(Selection::fixed(Vec::new()));
            return PendingMemoryPrefetch {
                rx: tokio::sync::Mutex::new(Some(rx)),
            };
        };

        let owner = self.replay.clone();
        let (roots, generation, mut history) = {
            let mut replay = owner
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let roots = roots
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone();
            let scope = current_session_id
                .as_ref()
                .map(|session| (session.clone(), model.clone(), profile.clone()));
            if scope.is_none() || scope != replay.scope {
                replay.scope = scope;
                replay.history = SelectorHistory::default();
            }
            replay.generation = replay.generation.wrapping_add(1);
            (roots, replay.generation, replay.history.clone())
        };
        let _ = self
            .runtime
            .spawn(
                "memory-prefetch",
                Box::pin(async move {
                    let mut tx = tx;
                    let selection = select_surfaced(
                        &selector,
                        &roots,
                        &query,
                        &model,
                        profile.as_deref(),
                        current_session_id.as_deref(),
                        &mut history,
                    );
                    // Disabling or retargeting drops the owning pending
                    // receiver. Stop its old selection, including model work.
                    let surfaced = tokio::select! {
                        biased;
                        _ = tx.closed() => return,
                        surfaced = selection => surfaced,
                    };
                    let _ = tx.send(Selection {
                        files: surfaced,
                        replay: current_session_id.map(|_| (owner, generation, history)),
                    });
                }),
            )
            .await;
        PendingMemoryPrefetch {
            rx: tokio::sync::Mutex::new(Some(rx)),
        }
    }
}

/// Per-surfaced-file caps for relevant-memory surfacing, 1:1 with claude-code
/// `readMemoriesForSurfacing` (`Bbl`): each file is read through
/// `k_t(path, 0, xHo, vbl, …, {truncateOnByteLimit:true})` — at most `xHo` lines
/// AND `vbl` bytes — and, when truncated, the model-facing content gets a
/// one-line notice pointing at the Read tool. These are DISTINCT from the
/// MEMORY.md entrypoint caps ([`crate::MAX_ENTRYPOINT_LINES`] /
/// [`crate::MAX_ENTRYPOINT_BYTES`] = binary `Mte`/`GCe`, enforced by
/// [`crate::memory_index_cap_notice`]); the binary uses separate constants here
/// (`xHo=200`, `vbl=4096`).
const SURFACED_MEMORY_MAX_LINES: usize = 200;
const SURFACED_MEMORY_MAX_BYTES: usize = 4096;

/// Truncate one surfaced memory file's content to the surfacing caps and append
/// the truncation notice when it overflows, 1:1 with `Bbl`/`k_t`/`pam`:
///
/// - accumulate lines `[0, xHo)` while the running UTF-8 byte total (including
///   the `\n` separators, counted only between kept lines — binary `h(_)`'s
///   `T=c.length>0?1:0`) stays ≤ `vbl`; a byte-budget stop sets
///   `truncated_by_bytes` (binary `f`);
/// - the `\n` line model matches `pam` exactly: split on `\n` (a trailing `\n`
///   yields a final empty segment, mirroring the post-loop `u++`) and strip a
///   trailing `\r` per line (CRLF→LF normalization), so under-cap LF content is
///   returned byte-identical;
/// - the notice is APPENDED to the already-truncated body (NOT a replacement)
///   and fires when `total_lines > xHo || truncated_by_bytes` (binary `i`), with
///   the `truncated_by_bytes`-conditional wording.
fn truncate_surfaced_content(content: &str, path: &Path) -> String {
    // Native tLe/Uys removes an initial BOM before counting selected lines.
    let content = content.strip_prefix('\u{feff}').unwrap_or(content);
    let lines: Vec<&str> = content.split('\n').collect();
    let total_lines = lines.len();
    let mut kept: Vec<&str> = Vec::new();
    let mut running_bytes = 0usize;
    let mut truncated_by_bytes = false;
    for line in lines.iter().take(SURFACED_MEMORY_MAX_LINES) {
        let line = line.strip_suffix('\r').unwrap_or(line);
        let sep = usize::from(!kept.is_empty());
        let next = running_bytes + sep + line.len();
        if next > SURFACED_MEMORY_MAX_BYTES {
            truncated_by_bytes = true;
            break;
        }
        running_bytes = next;
        kept.push(line);
    }
    // Bzr sanitizes only after the read's byte/line splice, so removed control
    // characters do not make additional bytes eligible for recall.
    let body =
        lingxi_core::host::instruction_memory_sanitize::sanitize_memory_body(&kept.join("\n"));
    if total_lines > SURFACED_MEMORY_MAX_LINES || truncated_by_bytes {
        let reason = if truncated_by_bytes {
            format!("{SURFACED_MEMORY_MAX_BYTES} byte limit")
        } else {
            format!("first {SURFACED_MEMORY_MAX_LINES} lines")
        };
        let path = path.to_string_lossy();
        let path = path.replace(['\t', '\n', '\r', '\u{2028}', '\u{2029}'], "");
        let path = lingxi_core::host::instruction_memory_sanitize::sanitize_memory_body(&path);
        format!(
            "{body}\n\n> This memory file was truncated ({reason}). Use the Read tool to view the complete file at: {path}"
        )
    } else {
        body
    }
}

/// Native .319 AutoMem file-read pipeline: strip frontmatter and block HTML
/// comments, splice the original index using xvr, then apply Rfe sanitation.
/// Sanitation must follow the splice: hidden/control bytes count toward its
/// original limits and a high surrogate produced by the slice is then removed.
#[must_use]
pub fn load_memory_index(content: &str) -> crate::MemoryIndexView {
    let without_frontmatter = crate::lingxi_md::loader::strip_frontmatter(content);
    let body = crate::lingxi_md::loader::strip_html_comments(without_frontmatter);
    let mut view = crate::truncate_memory_index(&body);
    let units = lingxi_core::host::instruction_memory_sanitize::sanitize_memory_body_utf16(
        &view
            .content
            .string_units("")
            .expect("memory index is a string"),
    );
    view.content = lingxi_core::types::utf16_json::Utf16JsonProjection::root_string(
        String::from_utf16_lossy(&units),
        units,
    )
    .expect("sanitized memory index preserves its source units");
    view
}

/// The local topic inventory has the extraction worker's ordering and
/// exclusions. Keep the host's separate session and team tiers shallow and
/// age-limited. Never traverse a path returned by the model.
async fn scan_snapshot(roots: MemdirRoots, session: Option<String>) -> Vec<(Candidate, Topic)> {
    tokio::task::spawn_blocking(move || {
        let mut candidates = Vec::new();
        let mut seen = HashSet::new();
        let live = session.map(|id| {
            roots.session_memdir.join(format!(
                "{}.md",
                crate::session_memory::sanitize_session_id(&id)
            ))
        });
        for root in [
            Some(&roots.user_memdir),
            Some(&roots.session_memdir),
            roots.team_memdir.as_ref(),
        ]
        .into_iter()
        .flatten()
        {
            for topic in scan_topics(root, root == &roots.user_memdir) {
                let path = root.join(&topic.relative);
                if live.as_ref() == Some(&path) || !seen.insert(path.clone()) {
                    continue;
                }
                if root != &roots.user_memdir
                    && age_in_days(topic.modified) > crate::MEMORY_AGE_HARD_DROP_DAYS
                {
                    continue;
                }
                let name = topic.relative.to_string_lossy().replace('\\', "/");
                let candidate = Candidate::new(
                    path,
                    name,
                    topic.modified,
                    topic.metadata.memory_type.as_deref(),
                    topic.metadata.description.as_deref(),
                );
                candidates.push((candidate, topic));
            }
        }
        candidates.sort_by_key(|(_, topic)| std::cmp::Reverse(topic.modified));
        candidates
    })
    .await
    .unwrap_or_default()
}

fn age_in_days(modified: std::time::SystemTime) -> u64 {
    modified.elapsed().unwrap_or_default().as_secs() / 86_400
}

async fn select_surfaced(
    selector: &MemorySelector,
    roots: &MemdirRoots,
    query: &str,
    model: &str,
    profile: Option<&str>,
    current_session_id: Option<&str>,
    history: &mut SelectorHistory,
) -> Vec<SurfacedMemory> {
    let (candidates, topics): (Vec<_>, Vec<_>) =
        scan_snapshot(roots.clone(), current_session_id.map(str::to_owned))
            .await
            .into_iter()
            .unzip();
    let Ok(selected) = selector
        .choose(query, model, profile, &candidates, history)
        .await
    else {
        return Vec::new();
    };
    if selected.is_empty() {
        return Vec::new();
    }
    tokio::task::spawn_blocking(move || {
        selected
            .into_iter()
            .filter_map(|path| {
                let index = candidates.iter().position(|entry| entry.path == path)?;
                let topic = &topics[index];
                let content = truncate_surfaced_content(&topic.read_redacted()?, &path);
                Some(SurfacedMemory {
                    path,
                    content,
                    age_days: age_in_days(topic.modified),
                    mtime: topic.modified,
                })
            })
            .collect()
    })
    .await
    .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::memdir::memdir_path;
    use async_trait::async_trait;
    use lingxi_core::types::utf16_json::Utf16JsonProjection;
    use sidequery::{SideQueryClient, SideQueryError, SideQueryRequest, SideQueryResponse};

    /// A runtime that actually RUNS the spawned future, so the prefetch's
    /// one-shot resolves (the production posix runtime does this; the test needs
    /// the task to execute inline on the current tokio runtime).
    pub(super) struct InlineRuntime;

    struct BlockedSelection {
        started: tokio::sync::Notify,
        dropped: Arc<tokio::sync::Notify>,
    }
    struct SelectionDrop(Arc<tokio::sync::Notify>);
    impl Drop for SelectionDrop {
        fn drop(&mut self) {
            self.0.notify_one();
        }
    }
    #[async_trait]
    impl SideQueryClient for BlockedSelection {
        async fn query(&self, _: SideQueryRequest) -> Result<SideQueryResponse, SideQueryError> {
            let _guard = SelectionDrop(self.dropped.clone());
            self.started.notify_one();
            std::future::pending().await
        }
    }

    #[tokio::test]
    async fn dropping_old_prefetch_cancels_its_in_flight_selector() {
        let home = tempfile::tempdir().unwrap();
        let roots = crate::memdir::paths::memdir_roots_at(home.path(), home.path(), false);
        std::fs::create_dir_all(&roots.user_memdir).unwrap();
        std::fs::write(roots.user_memdir.join("topic.md"), "---\ndescription: A memory worth checking\nmetadata:\n  type: project\n---\nA durable fact\n").unwrap();
        let client = Arc::new(BlockedSelection {
            started: tokio::sync::Notify::new(),
            dropped: Arc::new(tokio::sync::Notify::new()),
        });
        let prefetch = MemoryPrefetch::new(
            Arc::new(MemorySelector::new(client.clone())),
            Arc::new(InlineRuntime),
            roots,
        );
        let pending = prefetch
            .start(
                "relevant fact".into(),
                "test-model".into(),
                None,
                home.path().into(),
            )
            .await;
        tokio::time::timeout(std::time::Duration::from_secs(2), client.started.notified())
            .await
            .unwrap();
        drop(pending);
        tokio::time::timeout(std::time::Duration::from_secs(2), client.dropped.notified())
            .await
            .unwrap();
    }
    #[async_trait]
    impl RuntimeSpawner for InlineRuntime {
        async fn spawn(
            &self,
            name: &str,
            task: std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + 'static>>,
        ) -> Result<lingxi_core::host::BackgroundTaskHandle, lingxi_core::host::RuntimeError>
        {
            tokio::spawn(task);
            Ok(lingxi_core::host::BackgroundTaskHandle {
                task_name: name.to_string(),
                task_id: 0,
            })
        }
        async fn sleep(&self, _d: std::time::Duration) {}
        async fn cancel(
            &self,
            _h: &lingxi_core::host::BackgroundTaskHandle,
        ) -> Result<(), lingxi_core::host::RuntimeError> {
            Ok(())
        }
    }

    /// A `SideQueryClient` that returns a canned `{"selected_memories": [...]}` selection
    /// (the shape `MemorySelector` parses), ignoring the request — so the test
    /// drives the scan → select → surface pipeline deterministically with no LLM.
    struct PickClient {
        names: Vec<String>,
        prompts: Option<std::sync::Arc<std::sync::Mutex<Vec<String>>>>,
    }
    #[async_trait]
    impl SideQueryClient for PickClient {
        async fn query(
            &self,
            request: SideQueryRequest,
        ) -> Result<SideQueryResponse, SideQueryError> {
            if let Some(prompts) = &self.prompts {
                if let Some(message) = request.messages.first() {
                    prompts.lock().unwrap().push(message.text_content());
                }
            }
            Ok(SideQueryResponse {
                text: None,
                structured: Some(
                    Utf16JsonProjection::from_serde_value(
                        &serde_json::json!({ "selected_memories": self.names }),
                    )
                    .expect("test response is valid JSON"),
                ),
                tool_calls: Vec::new(),
                // Field type (`cost::Usage`) inferred — avoids a dev-dep on `cost`.
                usage: Default::default(),
                stop_reason: Some("end_turn".into()),
                retry_count: 0,
            })
        }
    }

    #[tokio::test]
    async fn dormant_memory_can_activate_and_disable_again_without_rebuilding_the_store() {
        let config = tempfile::tempdir().unwrap();
        let roots =
            crate::memdir::paths::memdir_roots_at(config.path(), Path::new("/project"), false);
        let directory = roots.user_memdir.clone();
        let prompts = Arc::new(std::sync::Mutex::new(Vec::new()));
        let selector = Arc::new(MemorySelector::new(Arc::new(PickClient {
            names: vec!["guidance.md".into()],
            prompts: Some(prompts.clone()),
        })));
        let prefetch = MemoryPrefetch::new(selector, Arc::new(InlineRuntime), roots);
        prefetch.set_enabled(false);
        assert_eq!(prefetch.configured_user_memdir(), Some(directory.clone()));
        assert!(prefetch.user_memdir().is_none());
        let dormant = prefetch
            .start(
                "current question".into(),
                "model".into(),
                None,
                "/project".into(),
            )
            .await;
        assert!(dormant.is_ready());
        assert!(dormant.take().await.is_empty());
        assert!(prompts.lock().unwrap().is_empty());
        assert!(
            !directory.exists(),
            "dormant memory must not create its directory"
        );

        // The host creates the exact configured directory before enabling it.
        std::fs::create_dir_all(&directory).unwrap();
        std::fs::write(
            directory.join("guidance.md"),
            "Use the focused verification target.\n",
        )
        .unwrap();
        prefetch.set_enabled(true);
        assert_eq!(prefetch.user_memdir(), Some(directory.clone()));
        let recalled = prefetch
            .start(
                "current question".into(),
                "model".into(),
                None,
                "/project".into(),
            )
            .await
            .take()
            .await;
        assert_eq!(recalled.len(), 1);
        assert_eq!(recalled[0].path, directory.join("guidance.md"));
        let replacement = config.path().join("custom-memory");
        std::fs::create_dir_all(&replacement).unwrap();
        std::fs::write(
            replacement.join("guidance.md"),
            "The custom store owns this guidance.\n",
        )
        .unwrap();
        prefetch.set_enabled(false);
        prefetch.retarget_user_memdir(replacement.clone());
        assert!(prefetch.user_memdir().is_none());
        assert_eq!(prefetch.configured_user_memdir(), Some(replacement.clone()));
        prefetch.set_enabled(true);
        let retargeted = prefetch
            .start(
                "current question".into(),
                "model".into(),
                None,
                "/project".into(),
            )
            .await
            .take()
            .await;
        assert_eq!(retargeted.len(), 1);
        assert_eq!(retargeted[0].path, replacement.join("guidance.md"));
        assert!(retargeted[0].content.contains("custom store"));
        assert!(
            directory.join("guidance.md").exists(),
            "retargeting retains the previous store"
        );
        let previous_calls = prompts.lock().unwrap().len();
        assert!(previous_calls > 0);

        prefetch.set_enabled(false);
        assert!(prefetch
            .start(
                "current question".into(),
                "model".into(),
                None,
                "/project".into()
            )
            .await
            .take()
            .await
            .is_empty());
        assert_eq!(prompts.lock().unwrap().len(), previous_calls);
        assert_eq!(prefetch.configured_user_memdir(), Some(replacement));
    }

    #[tokio::test]
    async fn real_path_scans_selects_and_surfaces() {
        let home = tempfile::tempdir().expect("tmp home");
        let memdir = home
            .path()
            .join(".lingxi")
            .join("projects")
            .join("-proj")
            .join("memdir");
        std::fs::create_dir_all(&memdir).expect("mk memdir");
        std::fs::write(
            memdir.join("fd.md"),
            concat!(
                "---\n",
                "description: shell helper\n",
                "---\n",
                "creds: AKIAIOSFODNN7EXAMPLE\n",
                "USE FD NOT FIND"
            ),
        )
        .expect("write fd");
        std::fs::write(memdir.join("rg.md"), "USE RG NOT GREP").expect("write rg");

        let roots = memdir_path(home.path(), std::path::Path::new("/proj"), false);
        // The selector "picks" fd.md only.
        let selector = Arc::new(MemorySelector::new(Arc::new(PickClient {
            names: vec!["fd.md".into()],
            prompts: None,
        })));
        let prefetch = MemoryPrefetch::new(selector, Arc::new(InlineRuntime), roots);

        let surfaced = prefetch
            .start(
                "how do I search files".into(),
                "test-model".into(),
                None,
                PathBuf::from("/work"),
            )
            .await
            .take()
            .await;

        assert_eq!(
            surfaced.len(),
            1,
            "only the selected file surfaces: {surfaced:?}"
        );
        assert!(
            surfaced[0].path.ends_with("fd.md"),
            "surfaced path: {:?}",
            surfaced[0].path
        );
        assert!(
            surfaced[0].content.contains("USE FD NOT FIND"),
            "content: {:?}",
            surfaced[0].content
        );
        assert!(
            surfaced[0].content.contains("[REDACTED:"),
            "secret content must be redacted before surfacing: {:?}",
            surfaced[0].content
        );
        assert!(
            surfaced[0].content.contains("description: shell helper"),
            "native recall retains the memory file's redacted frontmatter: {:?}",
            surfaced[0].content
        );
    }

    #[tokio::test]
    async fn selector_receives_redacted_memdir_frontmatter_description() {
        let home = tempfile::tempdir().expect("tmp home");
        let memdir = home
            .path()
            .join(".lingxi")
            .join("projects")
            .join("-proj")
            .join("memdir");
        std::fs::create_dir_all(&memdir).expect("mk memdir");
        std::fs::write(
            memdir.join("fd.md"),
            "---\ndescription: shell helper\n---\nUSE FD NOT FIND",
        )
        .expect("write fd");

        let prompts = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let selector = Arc::new(MemorySelector::new(Arc::new(PickClient {
            names: vec!["fd.md".into()],
            prompts: Some(prompts.clone()),
        })));
        let prefetch = MemoryPrefetch::new(
            selector,
            Arc::new(InlineRuntime),
            memdir_path(home.path(), std::path::Path::new("/proj"), false),
        );

        let surfaced = prefetch
            .start(
                "how do I search files".into(),
                "test-model".into(),
                None,
                PathBuf::from("/work"),
            )
            .await
            .take()
            .await;

        assert_eq!(surfaced.len(), 1);
        let prompts = prompts.lock().unwrap();
        assert_eq!(prompts.len(), 1);
        assert!(
            prompts[0].contains("fd.md (") && prompts[0].ends_with("): shell helper"),
            "selector prompt must retain frontmatter metadata: {}",
            prompts[0]
        );
    }

    #[tokio::test]
    async fn live_session_memory_is_excluded_before_selection() {
        let home = tempfile::tempdir().expect("tmp home");
        let roots = memdir_path(home.path(), std::path::Path::new("/proj"), false);
        std::fs::create_dir_all(&roots.session_memdir).expect("mk session memdir");
        let live_id = "sess:11111111-1111-1111-1111-111111111111";
        let live_name = "11111111-1111-1111-1111-111111111111.md";
        let prior_name = "22222222-2222-2222-2222-222222222222.md";
        std::fs::write(
            roots.session_memdir.join(live_name),
            "---\ndescription: live session\n---\nCURRENT SESSION",
        )
        .expect("write live session memory");
        std::fs::write(
            roots.session_memdir.join(prior_name),
            "---\ndescription: prior session\n---\nPRIOR SESSION",
        )
        .expect("write prior session memory");

        let prompts = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let selector = Arc::new(MemorySelector::new(Arc::new(PickClient {
            names: vec![live_name.into(), prior_name.into()],
            prompts: Some(prompts.clone()),
        })));
        let prefetch = MemoryPrefetch::new(selector, Arc::new(InlineRuntime), roots);

        let surfaced = prefetch
            .start_for_session(
                "continue the work".into(),
                "test-model".into(),
                None,
                PathBuf::from("/work"),
                Some(live_id.into()),
            )
            .await
            .take()
            .await;

        assert_eq!(surfaced.len(), 1);
        assert!(surfaced[0].path.ends_with(prior_name));
        assert!(surfaced[0].content.contains("PRIOR SESSION"));
        let prompts = prompts.lock().unwrap();
        assert_eq!(prompts.len(), 1);
        assert!(prompts[0].contains(prior_name));
        assert!(!prompts[0].contains(live_name));
        assert!(!prompts[0].contains("live session"));
    }

    #[tokio::test]
    async fn real_path_absent_memdir_is_inert() {
        // No memdir directory on disk ⇒ scan finds nothing ⇒ empty (no surfacing),
        // and the selector is never consulted.
        let home = tempfile::tempdir().expect("tmp home");
        let roots = memdir_path(home.path(), std::path::Path::new("/proj"), false);
        let selector = Arc::new(MemorySelector::new(Arc::new(PickClient {
            names: vec!["x.md".into()],
            prompts: None,
        })));
        let prefetch = MemoryPrefetch::new(selector, Arc::new(InlineRuntime), roots);

        let surfaced = prefetch
            .start("q".into(), "test-model".into(), None, PathBuf::from("/w"))
            .await
            .take()
            .await;
        assert!(
            surfaced.is_empty(),
            "absent memdir surfaces nothing: {surfaced:?}"
        );
    }

    #[test]
    fn surfaced_content_under_caps_is_byte_identical() {
        // LF content under both caps is returned verbatim (binary `a=s.content`
        // with `s.content` === input on the no-truncation path), including a
        // trailing newline (split→join round-trips the final empty segment).
        let p = Path::new("/m/a.md");
        assert_eq!(
            truncate_surfaced_content("one\ntwo\nthree", p),
            "one\ntwo\nthree"
        );
        assert_eq!(truncate_surfaced_content("one\ntwo\n", p), "one\ntwo\n");
        assert_eq!(truncate_surfaced_content("", p), "");
    }

    #[test]
    fn recall_projection_matches_native_319_corpus() {
        let fixture = Utf16JsonProjection::parse(include_str!(
            "../tests/fixtures/memory_storage_2_1_319.json"
        ))
        .expect("native UTF-16 fixture");
        let cases = fixture.get_property("recall_cases").unwrap();
        for index in 0..cases.array_len().unwrap() {
            let case = cases.get_index(index).unwrap();
            let input = case.get_property("input").unwrap().as_str().unwrap();
            let path = case.get_property("path").unwrap().as_str().unwrap();
            let expected = case.get_property("expected").unwrap().as_str().unwrap();
            assert_eq!(
                truncate_surfaced_content(input, Path::new(path)),
                expected,
                "{}",
                case.get_property("name").unwrap().as_str().unwrap()
            );
        }
    }

    #[test]
    fn surfaced_content_over_line_cap_appends_first_n_lines_notice() {
        // > 200 lines ⇒ keep the first 200 and APPEND the notice with the
        // "first 200 lines" wording (binary `i = totalLines > xHo`, byte budget
        // not hit).
        let content = (1..=250)
            .map(|i| format!("L{i}"))
            .collect::<Vec<_>>()
            .join("\n");
        let out = truncate_surfaced_content(&content, Path::new("/m/big.md"));
        assert!(out.starts_with("L1\nL2\n"), "kept body starts at line 1");
        assert!(
            out.contains("\nL200\n\n> This memory file was truncated"),
            "notice after the 200th kept line: {out}"
        );
        assert!(
            out.ends_with(
                "This memory file was truncated (first 200 lines). Use the Read tool to view the complete file at: /m/big.md"
            ),
            "byte-exact first-N-lines notice: {out}"
        );
        assert!(!out.contains("L201"), "lines past the cap are dropped");
    }

    #[test]
    fn surfaced_content_over_byte_cap_appends_byte_limit_notice() {
        // A single line longer than 4096 bytes trips the byte budget on the
        // FIRST line (binary `h(_)`: `0 + 0 + len > vbl` ⇒ f=true, nothing
        // kept) ⇒ "4096 byte limit" wording, empty body before the notice.
        let huge = "x".repeat(5000);
        let out = truncate_surfaced_content(&huge, Path::new("/m/wide.md"));
        assert_eq!(
            out,
            "\n\n> This memory file was truncated (4096 byte limit). Use the Read tool to view the complete file at: /m/wide.md",
            "byte-limit notice appended to an empty body when line 1 alone exceeds the cap"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn scan_snapshot_runs_on_blocking_pool() {
        let caller_thread = std::thread::current().id();
        let worker_thread = tokio::task::spawn_blocking(|| std::thread::current().id())
            .await
            .expect("blocking task joined");
        assert_ne!(
            worker_thread, caller_thread,
            "spawn_blocking must not reuse the async runtime thread"
        );

        let home = tempfile::tempdir().expect("tmp home");
        let memdir = home
            .path()
            .join(".lingxi")
            .join("projects")
            .join("-proj")
            .join("memdir");
        std::fs::create_dir_all(&memdir).expect("mk memdir");
        std::fs::write(memdir.join("fd.md"), "USE FD NOT FIND").expect("write fd");
        let roots = memdir_path(home.path(), std::path::Path::new("/proj"), false);

        let snapshot = scan_snapshot(roots, None).await;
        assert_eq!(snapshot.len(), 1);
    }
}

#[cfg(test)]
mod selector_358_tests;
