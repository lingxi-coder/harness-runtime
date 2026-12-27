//! `LspDiagnosticRegistry` — accumulates `textDocument/publishDiagnostics`
//! notifications keyed by document URI and tracks document freshness.

use crate::diagnostics_format::{
    dedup_key, format_diagnostics_block_with_context, severity_rank, DiagnosticFile,
    SourceDiagnostic,
};
use lingxi_core::types::utf16_json::Utf16JsonProjection;
use lsp_types::Url;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{Mutex, Notify, RwLock};

const MAX_PER_FILE: usize = 10;
const MAX_PER_BATCH: usize = 30;
const MAX_DELIVERED_FILES: usize = 500;

/// One snapshot for one document.
#[derive(Debug, Clone)]
pub struct DiagnosticEntry {
    /// Optional version (LSP `PublishDiagnosticsParams.version`). `None`
    /// when the server does not track versions.
    pub version: Option<i32>,
    /// Diagnostics list, in server-provided order.
    pub diagnostics: Vec<SourceDiagnostic>,
}

#[derive(Debug, Clone)]
struct DiagnosticSnapshot {
    entry: Arc<DiagnosticEntry>,
    sequence: u64,
    pending: Vec<(u64, Arc<DiagnosticEntry>)>,
    read: bool,
}

#[derive(Debug, Default, Clone)]
struct DeliveredDiagnostics {
    sync_generation: u64,
    last_used: u64,
    keys: HashSet<String>,
}

#[derive(Debug, Clone)]
struct DocumentState {
    host_path: PathBuf,
    server_path: PathBuf,
    last_synced_version: Option<i32>,
    sync_generation: u64,
    publish_generation: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DiagnosticFreshness {
    Fresh,
    AdvisoryNoVersion,
    AdvisoryVersionMismatch { expected: i32, actual: i32 },
}

#[derive(Debug, Clone)]
pub struct HostDiagnosticSnapshot {
    pub host_path: PathBuf,
    pub server_path: PathBuf,
    pub uri: Url,
    pub synced_version: Option<i32>,
    pub diagnostics_version: Option<i32>,
    pub freshness: DiagnosticFreshness,
    pub diagnostics: Vec<SourceDiagnostic>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DiagnosticSettleState {
    NoTrackedDocuments,
    Settled,
    TimedOut,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DiagnosticSettleStatus {
    pub state: DiagnosticSettleState,
    pub tracked_documents: usize,
}

/// Independent consumer cursor for passive `<new-diagnostics>` reads.
#[derive(Debug, Default, Clone)]
pub struct DiagnosticConsumerCursor {
    seen: HashMap<Url, DeliveredDiagnostics>,
    positions: HashMap<Url, u64>,
}

/// Independent diagnostics source with its own dedup cursor and optional host-root filter.
pub struct LspDiagnosticsSource {
    registry: LspDiagnosticRegistry,
    cursor: Mutex<DiagnosticConsumerCursor>,
    host_root: Option<PathBuf>,
    settle_timeout: Option<Duration>,
}

/// Thread-safe map from file URI to latest diagnostic snapshot plus document
/// sync metadata.
#[derive(Debug, Default, Clone)]
pub struct LspDiagnosticRegistry {
    inner: Arc<RwLock<HashMap<Url, DiagnosticSnapshot>>>,
    /// Global compatibility cursor used by `take_new_diagnostics_block`.
    sent: Arc<Mutex<DiagnosticConsumerCursor>>,
    documents: Arc<RwLock<HashMap<Url, DocumentState>>>,
    next_publish_sequence: Arc<AtomicU64>,
    next_sync_generation: Arc<AtomicU64>,
    notify: Arc<Notify>,
}

impl LspDiagnosticRegistry {
    /// Empty registry.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Replace the diagnostics for `uri` with `entry`.
    ///
    /// A server may report a version ahead of the client's. Check against
    /// the synced document version when available, or the latest snapshot
    /// for a document with no sync metadata.
    pub async fn publish(&self, uri: Url, entry: DiagnosticEntry) {
        let mut documents = self.documents.write().await;
        let mut guard = self.inner.write().await;
        let current = documents
            .get(&uri)
            .and_then(|document| document.last_synced_version)
            .or_else(|| guard.get(&uri).and_then(|snapshot| snapshot.entry.version));
        if matches!((entry.version, current), (Some(version), Some(current)) if version < current) {
            return;
        }
        let sequence = self.next_publish_sequence.fetch_add(1, Ordering::AcqRel) + 1;
        let entry = Arc::new(entry);
        let snapshot = guard
            .entry(uri.clone())
            .or_insert_with(|| DiagnosticSnapshot {
                entry: entry.clone(),
                sequence,
                pending: Vec::new(),
                read: false,
            });
        // Keep the most recent batch available for independent consumers
        // until the next publish. Do not replay earlier batches to a new
        // consumer or retain a full server history for each document.
        if snapshot.read {
            snapshot.pending.clear();
            snapshot.read = false;
        }
        snapshot.entry = entry.clone();
        snapshot.sequence = sequence;
        // Empty publishes update the host view but do not revoke an unsent
        // reminder. Multiple non-empty publishes are merged in receive order.
        if !entry.diagnostics.is_empty() {
            // A background server can publish indefinitely with no active
            // consumer. At the queue limit, make room for the latest
            // update by dropping the last of the lowest-priority batches.
            // Always popping the tail would lose errors in a warning burst.
            if snapshot.pending.len() == jsonrpc::DEFAULT_NOTIFICATION_CAPACITY {
                let (index, _) = snapshot
                    .pending
                    .iter()
                    .enumerate()
                    .max_by_key(|(_, (_, batch))| {
                        batch
                            .diagnostics
                            .iter()
                            .map(|d| severity_rank(d.severity))
                            .min()
                    })
                    .expect("a full queue contains at least one batch");
                snapshot.pending.remove(index);
            }
            snapshot.pending.push((sequence, entry));
        }
        if let Some(document) = documents.get_mut(&uri) {
            document.publish_generation = document.sync_generation;
        }
        self.notify.notify_waiters();
    }

    pub(crate) fn publish_position(&self) -> u64 {
        self.next_publish_sequence.load(Ordering::Acquire)
    }

    /// Record the host/server identity and last synced version for one document.
    pub async fn record_document_sync(
        &self,
        host_path: &Path,
        server_path: &Path,
        uri: Url,
        synced_version: Option<i32>,
        expect_publish: bool,
    ) {
        self.record_document_sync_since(
            host_path,
            server_path,
            uri,
            synced_version,
            expect_publish,
            None,
        )
        .await;
    }

    pub(crate) async fn record_document_sync_since(
        &self,
        host_path: &Path,
        server_path: &Path,
        uri: Url,
        synced_version: Option<i32>,
        expect_publish: bool,
        before_sync: Option<u64>,
    ) {
        let mut documents = self.documents.write().await;
        let sync_generation = if expect_publish {
            self.next_sync_generation.fetch_add(1, Ordering::AcqRel) + 1
        } else {
            0
        };
        let entry = documents
            .entry(uri.clone())
            .or_insert_with(|| DocumentState {
                host_path: host_path.to_path_buf(),
                server_path: server_path.to_path_buf(),
                last_synced_version: synced_version,
                sync_generation,
                publish_generation: 0,
            });
        entry.host_path = host_path.to_path_buf();
        entry.server_path = server_path.to_path_buf();
        entry.last_synced_version = synced_version;
        if expect_publish {
            entry.sync_generation = sync_generation;
            entry.publish_generation = 0;
            if let Some(snapshot) = self.inner.write().await.get_mut(&uri) {
                // The server can answer while didChange/didOpen is being sent.
                // Keep those new notifications, including versionless ones.
                snapshot.pending.retain(|(sequence, publication)| {
                    before_sync.is_none_or(|start| *sequence > start)
                        && !matches!((publication.version, synced_version), (Some(v), Some(expected)) if v < expected)
                });
                if snapshot.entry.version == synced_version
                    || before_sync.is_some_and(|start| {
                        snapshot.sequence > start && snapshot.entry.version.is_none()
                    })
                {
                    entry.publish_generation = sync_generation;
                }
            }
        }
    }

    /// Snapshot the diagnostics for `uri` (empty if none).
    pub async fn get(&self, uri: &Url) -> Vec<SourceDiagnostic> {
        self.inner
            .read()
            .await
            .get(uri)
            .map(|e| e.entry.diagnostics.clone())
            .unwrap_or_default()
    }

    /// Clear any diagnostics for `uri`. Idempotent.
    pub async fn clear(&self, uri: &Url) {
        self.inner.write().await.remove(uri);
    }

    /// Remove every document and diagnostic snapshot owned by `host_root`.
    ///
    /// Workspace LSP processes are isolated, so retaining their last
    /// diagnostics after the final workspace session closes would allow a
    /// later app session to observe stale findings through a fresh consumer
    /// cursor.
    pub async fn clear_under_host_root(&self, host_root: &Path) -> usize {
        let uris = self
            .documents
            .read()
            .await
            .iter()
            .filter(|(_, document)| document.host_path.starts_with(host_root))
            .map(|(uri, _)| uri.clone())
            .collect::<HashSet<_>>();
        if uris.is_empty() {
            return 0;
        }
        self.documents
            .write()
            .await
            .retain(|uri, _| !uris.contains(uri));
        self.inner
            .write()
            .await
            .retain(|uri, _| !uris.contains(uri));
        let mut sent = self.sent.lock().await;
        sent.seen.retain(|uri, _| !uris.contains(uri));
        sent.positions.retain(|uri, _| !uris.contains(uri));
        self.notify.notify_waiters();
        uris.len()
    }

    /// Snapshot every URI's diagnostics. Order is unspecified.
    pub async fn all_diagnostics(&self) -> Vec<(Url, Vec<SourceDiagnostic>)> {
        self.inner
            .read()
            .await
            .iter()
            .map(|(uri, entry)| (uri.clone(), entry.entry.diagnostics.clone()))
            .collect()
    }

    /// Total number of URIs tracked.
    pub async fn len(&self) -> usize {
        self.inner.read().await.len()
    }

    /// Whether the registry is empty.
    pub async fn is_empty(&self) -> bool {
        self.inner.read().await.is_empty()
    }

    /// New independent consumer cursor.
    #[must_use]
    pub fn consumer_cursor(&self) -> DiagnosticConsumerCursor {
        DiagnosticConsumerCursor::default()
    }

    #[must_use]
    pub fn diagnostics_source(
        &self,
        host_root: Option<PathBuf>,
        settle_timeout: Option<Duration>,
    ) -> Arc<dyn lingxi_core::host::NewDiagnosticsSource> {
        Arc::new(LspDiagnosticsSource {
            registry: self.clone(),
            cursor: Mutex::new(self.consumer_cursor()),
            host_root,
            settle_timeout,
        })
    }

    /// Compute a passive `<new-diagnostics>` block using an independent cursor.
    pub async fn take_new_diagnostics_block_for_cursor(
        &self,
        cursor: &mut DiagnosticConsumerCursor,
    ) -> Option<Utf16JsonProjection> {
        self.take_new_diagnostics_block_for_cursor_under_host_root(cursor, None)
            .await
    }

    /// Compute a passive `<new-diagnostics>` block using an independent cursor,
    /// optionally restricted to one host root.
    pub async fn take_new_diagnostics_block_for_cursor_under_host_root(
        &self,
        cursor: &mut DiagnosticConsumerCursor,
        host_root: Option<&Path>,
    ) -> Option<Utf16JsonProjection> {
        let documents = self.documents.read().await;
        let mut snapshots = self.inner.write().await;
        cursor
            .positions
            .retain(|uri, _| snapshots.contains_key(uri));
        cursor.seen.retain(|uri, _| snapshots.contains_key(uri));
        let mut pending = Vec::new();
        for (uri, snapshot) in snapshots.iter_mut() {
            let document = documents.get(uri);
            if host_root.is_some_and(|root| document.is_none_or(|d| !d.host_path.starts_with(root)))
            {
                continue;
            }
            let last = cursor.positions.get(uri).copied().unwrap_or_default();
            if last >= snapshot.sequence {
                continue;
            }
            // Consume all pending publications even if their diagnostics are
            // over the limit. Only emitted diagnostics enter the dedup set.
            cursor.positions.insert(uri.clone(), snapshot.sequence);
            snapshot.read = true;
            let batch = snapshot.pending.iter().filter(|(seq, _)| *seq > last);
            if let Some((sequence, _)) = batch.clone().next() {
                let generation = document.map_or(0, |d| d.sync_generation);
                let entries = batch.map(|(_, entry)| entry.clone()).collect::<Vec<_>>();
                pending.push((*sequence, uri.clone(), generation, entries));
            }
        }
        drop(snapshots);
        drop(documents);

        pending.sort_unstable_by_key(|(sequence, ..)| *sequence);
        let mut files = Vec::new();
        let mut elsewhere = HashSet::new();
        let mut remaining = MAX_PER_BATCH;
        for (sequence, uri, generation, entries) in pending {
            if remaining == 0 {
                break;
            }
            let seen = cursor.seen.entry(uri.clone()).or_default();
            if seen.sync_generation != generation {
                seen.keys.clear();
                seen.sync_generation = generation;
            }
            seen.last_used = sequence;
            let mut fresh = Vec::new();
            // Stable severity ordering without sorting or copying an entire
            // large server response to emit at most ten diagnostics.
            let limit = remaining.min(MAX_PER_FILE);
            'severity: for rank in 1..=4 {
                for diagnostic in entries.iter().flat_map(|entry| &entry.diagnostics) {
                    if severity_rank(diagnostic.severity) == rank
                        && seen.keys.insert(dedup_key(diagnostic))
                    {
                        fresh.push(diagnostic.clone());
                        if fresh.len() == limit {
                            break 'severity;
                        }
                    }
                }
            }
            if fresh.is_empty() {
                continue;
            }
            remaining -= fresh.len();
            if generation == 0 {
                elsewhere.insert(uri.to_string());
            }
            files.push(DiagnosticFile {
                uri: uri.to_string(),
                diagnostics: fresh,
            });
        }
        while cursor.seen.len() > MAX_DELIVERED_FILES {
            if let Some(oldest) = cursor
                .seen
                .iter()
                .min_by_key(|(_, delivered)| delivered.last_used)
                .map(|(uri, _)| uri.clone())
            {
                cursor.seen.remove(&oldest);
            }
        }

        if files.is_empty() {
            None
        } else {
            Some(format_diagnostics_block_with_context(&files, &elsewhere))
        }
    }

    /// Latest diagnostics for documents under `host_root`.
    pub async fn diagnostics_under_host_root(
        &self,
        host_root: &Path,
    ) -> Vec<HostDiagnosticSnapshot> {
        let root = host_root.to_path_buf();
        let documents = self.documents.read().await;
        let snapshots = self.inner.read().await;
        let mut out = Vec::new();
        for (uri, document) in documents.iter() {
            if !document.host_path.starts_with(&root) {
                continue;
            }
            let Some(snapshot) = snapshots.get(uri) else {
                continue;
            };
            let freshness = match (document.last_synced_version, snapshot.entry.version) {
                (Some(expected), Some(actual)) if expected == actual => DiagnosticFreshness::Fresh,
                (Some(expected), Some(actual)) => {
                    DiagnosticFreshness::AdvisoryVersionMismatch { expected, actual }
                }
                (_, None) => DiagnosticFreshness::AdvisoryNoVersion,
                (None, Some(actual)) => DiagnosticFreshness::AdvisoryVersionMismatch {
                    expected: 0,
                    actual,
                },
            };
            out.push(HostDiagnosticSnapshot {
                host_path: document.host_path.clone(),
                server_path: document.server_path.clone(),
                uri: uri.clone(),
                synced_version: document.last_synced_version,
                diagnostics_version: snapshot.entry.version,
                freshness,
                diagnostics: snapshot.entry.diagnostics.clone(),
            });
        }
        out.sort_by(|left, right| left.host_path.cmp(&right.host_path));
        out
    }

    /// Wait until every tracked document under `host_root` has observed a
    /// `publishDiagnostics` after its latest sync, or the timeout expires.
    pub async fn settle_under_host_root(
        &self,
        host_root: &Path,
        timeout: Duration,
    ) -> DiagnosticSettleStatus {
        let root = host_root.to_path_buf();
        if self.pending_documents_under_root(&root).await == 0 {
            let tracked = self.tracked_documents_under_root(&root).await;
            return DiagnosticSettleStatus {
                state: if tracked == 0 {
                    DiagnosticSettleState::NoTrackedDocuments
                } else {
                    DiagnosticSettleState::Settled
                },
                tracked_documents: tracked,
            };
        }

        let wait = async {
            loop {
                let notified = self.notify.notified();
                if self.pending_documents_under_root(&root).await == 0 {
                    break;
                }
                notified.await;
            }
        };
        let tracked_documents = self.tracked_documents_under_root(&root).await;
        let state = match tokio::time::timeout(timeout, wait).await {
            Ok(()) => DiagnosticSettleState::Settled,
            Err(_) => DiagnosticSettleState::TimedOut,
        };
        DiagnosticSettleStatus {
            state,
            tracked_documents,
        }
    }

    async fn pending_documents_under_root(&self, host_root: &Path) -> usize {
        let documents = self.documents.read().await;
        let snapshots = self.inner.read().await;
        documents
            .iter()
            .filter(|(uri, document)| {
                document.host_path.starts_with(host_root)
                    && document.sync_generation > 0
                    && snapshots.get(*uri).is_none_or(|snapshot| {
                        snapshot.entry.version != document.last_synced_version
                    })
                    && document.publish_generation < document.sync_generation
            })
            .count()
    }

    async fn tracked_documents_under_root(&self, host_root: &Path) -> usize {
        self.documents
            .read()
            .await
            .values()
            .filter(|document| document.host_path.starts_with(host_root))
            .count()
    }

    /// Compute the passive `<new-diagnostics>` reminder for any diagnostics not
    /// yet surfaced to the model, marking them surfaced.
    pub async fn take_new_diagnostics_block(&self) -> Option<Utf16JsonProjection> {
        let mut cursor = self.sent.lock().await;
        self.take_new_diagnostics_block_for_cursor(&mut cursor)
            .await
    }
}

#[async_trait::async_trait]
impl lingxi_core::host::NewDiagnosticsSource for LspDiagnosticRegistry {
    async fn take_new_diagnostics_block(&self) -> Option<Utf16JsonProjection> {
        LspDiagnosticRegistry::take_new_diagnostics_block(self).await
    }
}

#[async_trait::async_trait]
impl lingxi_core::host::NewDiagnosticsSource for LspDiagnosticsSource {
    async fn take_new_diagnostics_block(&self) -> Option<Utf16JsonProjection> {
        if let (Some(root), Some(timeout)) = (&self.host_root, self.settle_timeout) {
            let _ = self.registry.settle_under_host_root(root, timeout).await;
        }
        let mut cursor = self.cursor.lock().await;
        self.registry
            .take_new_diagnostics_block_for_cursor_under_host_root(
                &mut cursor,
                self.host_root.as_deref(),
            )
            .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use lsp_types::{DiagnosticSeverity, Position, Range};
    use std::path::PathBuf;

    fn err(line: u32, msg: &str) -> SourceDiagnostic {
        SourceDiagnostic::new(
            Range::new(Position::new(line, 0), Position::new(line, 1)),
            Some(DiagnosticSeverity::ERROR),
            msg.into(),
        )
    }

    fn block_text(block: &Utf16JsonProjection) -> String {
        String::from_utf16_lossy(&block.string_units("").expect("root string"))
    }

    #[tokio::test]
    async fn merge_publications_before_delivery_but_keep_latest_host_snapshot() {
        let reg = LspDiagnosticRegistry::new();
        let uri = Url::parse("file:///repo/a.ts").unwrap();
        for diagnostics in [
            vec![err(0, "one")],
            vec![err(0, "one"), err(0, "two")],
            vec![],
        ] {
            reg.publish(
                uri.clone(),
                DiagnosticEntry {
                    version: None,
                    diagnostics,
                },
            )
            .await;
        }
        assert!(reg.get(&uri).await.is_empty());
        let block = block_text(&reg.take_new_diagnostics_block().await.unwrap());
        assert!(block.ends_with(
            "a.ts (elsewhere):\n  ✘ [Line 1:1] one\n  ✘ [Line 1:1] two</new-diagnostics>"
        ));
        assert!(reg.take_new_diagnostics_block().await.is_none());
    }

    #[tokio::test]
    async fn late_errors_in_a_burst_precede_the_first_warnings() {
        let registry = LspDiagnosticRegistry::new();
        let uri = Url::parse("file:///repo/file.js").unwrap();
        for index in 0..305 {
            let mut diagnostic = err(1, &format!("repeated{index}"));
            if !(262..=266).contains(&index) {
                diagnostic.severity = Some(DiagnosticSeverity::WARNING);
            }
            registry
                .publish(
                    uri.clone(),
                    DiagnosticEntry {
                        version: Some(1),
                        diagnostics: vec![diagnostic],
                    },
                )
                .await;
        }
        let block = block_text(&registry.take_new_diagnostics_block().await.unwrap());
        let actual: Vec<_> = block
            .lines()
            .filter_map(|line| {
                line.split_once("repeated")
                    .map(|(_, index)| index.trim_end_matches("</new-diagnostics>"))
            })
            .collect();
        assert_eq!(
            actual,
            ["262", "263", "264", "265", "266", "0", "1", "2", "3", "4"]
        );
    }

    #[tokio::test]
    async fn volume_limits_use_publication_order_and_only_dedup_emitted_diagnostics() {
        let reg = LspDiagnosticRegistry::new();
        for pass in 0..2 {
            for name in ["z", "y", "a", "b"] {
                let uri = Url::parse(&format!("file:///repo/{name}.ts")).unwrap();
                let mut diagnostics = (0..10)
                    .map(|i| SourceDiagnostic {
                        severity: Some(DiagnosticSeverity::WARNING),
                        ..err(i, &format!("{name}{i}"))
                    })
                    .collect::<Vec<_>>();
                diagnostics.push(err(10, &format!("{name}10")));
                reg.publish(
                    uri,
                    DiagnosticEntry {
                        version: None,
                        diagnostics,
                    },
                )
                .await;
            }
            let block = block_text(&reg.take_new_diagnostics_block().await.unwrap());
            if pass == 0 {
                assert_eq!(block.matches("[Line ").count(), 30);
                assert!(block.contains("z.ts (elsewhere):\n  ✘ [Line 11:1] z10\n  ⚠ [Line 1:1] z0"));
                assert!(block.find("z.ts").unwrap() < block.find("y.ts").unwrap());
                assert!(block.find("y.ts").unwrap() < block.find("a.ts").unwrap());
                assert!(!block.contains("b.ts"));
                assert!(!block.contains("z9"));
            } else {
                assert_eq!(block.matches("[Line ").count(), 13);
                assert!(block.contains("z9"));
                assert!(block.contains("b.ts"));
                assert!(!block.contains("z10"));
            }
            assert!(reg.take_new_diagnostics_block().await.is_none());
        }
    }

    #[tokio::test]
    async fn edit_invalidates_pending_and_delivered_keys_but_keeps_inflight_publications() {
        let reg = LspDiagnosticRegistry::new();
        let path = Path::new("/repo/a.ts");
        let uri = Url::parse("file:///repo/a.ts").unwrap();
        let publish = |msg: &'static str, version| {
            reg.publish(
                uri.clone(),
                DiagnosticEntry {
                    version,
                    diagnostics: vec![err(0, msg)],
                },
            )
        };
        publish("same", Some(1)).await;
        assert!(reg.take_new_diagnostics_block().await.is_some());
        publish("discard before edit", None).await;
        let start = reg.publish_position();
        publish("same", None).await;
        reg.record_document_sync_since(path, path, uri.clone(), Some(2), true, Some(start))
            .await;
        publish("stale", Some(1)).await;
        publish("future", Some(3)).await;
        publish("current", Some(2)).await;
        let block = reg.take_new_diagnostics_block().await.unwrap();
        assert_eq!(
            block.string_at(""),
            Some(concat!(
            "<new-diagnostics>The following new diagnostic issues were detected:\n\na.ts:\n",
            "  ✘ [Line 1:1] same\n  ✘ [Line 1:1] future\n  ✘ [Line 1:1] current</new-diagnostics>"
        ))
        );
        publish("same", Some(2)).await;
        publish("fresh", Some(2)).await;
        reg.record_document_sync_since(
            path,
            path,
            uri.clone(),
            Some(2),
            false,
            Some(reg.publish_position()),
        )
        .await;
        let block = block_text(&reg.take_new_diagnostics_block().await.unwrap());
        assert!(!block.contains("same"));
        assert!(block.contains("fresh"));
    }

    #[tokio::test]
    async fn surfaces_new_once_then_skips_until_new_arrive() {
        let reg = LspDiagnosticRegistry::new();
        let uri = Url::parse("file:///repo/a.ts").unwrap();

        assert!(reg.take_new_diagnostics_block().await.is_none());

        reg.publish(
            uri.clone(),
            DiagnosticEntry {
                version: None,
                diagnostics: vec![err(0, "e1")],
            },
        )
        .await;
        let block = reg.take_new_diagnostics_block().await.expect("a block");
        let rendered = block_text(&block);
        assert!(rendered.contains("<new-diagnostics>"));
        assert!(rendered.contains("a.ts (elsewhere):"));
        assert!(rendered.contains("[Line 1:1] e1"));

        assert!(reg.take_new_diagnostics_block().await.is_none());

        reg.publish(
            uri.clone(),
            DiagnosticEntry {
                version: None,
                diagnostics: vec![err(0, "e1"), err(1, "e2")],
            },
        )
        .await;
        let block = reg.take_new_diagnostics_block().await.expect("e2 block");
        let rendered = block_text(&block);
        assert!(rendered.contains("e2"), "got: {rendered}");
        assert!(!rendered.contains("e1"), "e1 already surfaced: {rendered}");
        assert!(reg.take_new_diagnostics_block().await.is_none());
    }

    #[tokio::test]
    async fn clear_under_host_root_preserves_other_workspace_diagnostics() {
        let reg = LspDiagnosticRegistry::new();
        let root_a = PathBuf::from("/apps/a");
        let root_b = PathBuf::from("/apps/b");
        let uri_a = Url::parse("file:///workspace/a/app.js").unwrap();
        let uri_b = Url::parse("file:///workspace/b/app.js").unwrap();
        reg.record_document_sync(
            &root_a.join("app.js"),
            Path::new("/workspace/a/app.js"),
            uri_a.clone(),
            Some(1),
            true,
        )
        .await;
        reg.record_document_sync(
            &root_b.join("app.js"),
            Path::new("/workspace/b/app.js"),
            uri_b.clone(),
            Some(1),
            true,
        )
        .await;
        reg.publish(
            uri_a,
            DiagnosticEntry {
                version: Some(1),
                diagnostics: vec![err(0, "a")],
            },
        )
        .await;
        reg.publish(
            uri_b,
            DiagnosticEntry {
                version: Some(1),
                diagnostics: vec![err(0, "b")],
            },
        )
        .await;

        assert_eq!(reg.clear_under_host_root(&root_a).await, 1);
        assert!(reg.diagnostics_under_host_root(&root_a).await.is_empty());
        let remaining = reg.diagnostics_under_host_root(&root_b).await;
        assert_eq!(remaining.len(), 1);
        assert_eq!(remaining[0].diagnostics[0].message.string_at(""), Some("b"));
    }

    #[tokio::test]
    async fn independent_cursors_do_not_consume_each_other() {
        let reg = LspDiagnosticRegistry::new();
        let uri = Url::parse("file:///repo/b.ts").unwrap();
        reg.publish(
            uri,
            DiagnosticEntry {
                version: Some(1),
                diagnostics: vec![err(0, "e1")],
            },
        )
        .await;

        let mut first = reg.consumer_cursor();
        let mut second = reg.consumer_cursor();
        let first_block = reg
            .take_new_diagnostics_block_for_cursor(&mut first)
            .await
            .expect("first cursor");
        assert!(block_text(&first_block).contains("e1"));
        let second_block = reg
            .take_new_diagnostics_block_for_cursor(&mut second)
            .await
            .expect("second cursor");
        assert!(block_text(&second_block).contains("e1"));
        assert!(reg
            .take_new_diagnostics_block_for_cursor(&mut first)
            .await
            .is_none());
    }

    #[tokio::test]
    async fn settle_under_host_root_observes_publish_without_missing_notify() {
        let reg = LspDiagnosticRegistry::new();
        let root = PathBuf::from("/repo");
        let host_path = root.join("app/main.jsx");
        let server_path = PathBuf::from("/workspace/app/main.jsx");
        let uri = Url::parse("file:///workspace/app/main.jsx").unwrap();

        reg.record_document_sync(&host_path, &server_path, uri.clone(), Some(7), true)
            .await;

        let waiting = tokio::spawn({
            let reg = reg.clone();
            let root = root.clone();
            async move {
                reg.settle_under_host_root(&root, Duration::from_millis(200))
                    .await
            }
        });
        tokio::task::yield_now().await;
        reg.publish(
            uri,
            DiagnosticEntry {
                version: Some(7),
                diagnostics: vec![],
            },
        )
        .await;

        let status = waiting.await.expect("settle task");
        assert_eq!(status.state, DiagnosticSettleState::Settled);
        assert_eq!(status.tracked_documents, 1);
    }
}
