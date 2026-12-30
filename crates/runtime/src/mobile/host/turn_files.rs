//! Per-turn file recovery for a live, interactive mobile session. Only the
//! journal receives host paths. Native views select an entire turn by token.
use super::{mobile_cron_session_gate, MobileEngineHandle};
use client::protocol::events::ClientEvent;
use lingxi_core::host::{FileSystem, OrchestratorHandle};
use session::file_history::turn::{Action, Outcome, TurnSnapshots};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use uuid::Uuid;

fn host_root(cwd: &tool_api::SessionCwd, fs: &dyn FileSystem) -> Option<PathBuf> {
    let root = cwd.project_root();
    let host = fs
        .translate_model_path(root.to_str()?, true)
        .ok()?
        .map(PathBuf::from)
        .unwrap_or_else(|| root.to_path_buf());
    if !host.is_absolute() {
        return None;
    }
    let resolved = host.canonicalize().ok()?;
    // Mobile workspace_trusted controls persistent hooks, not file tools.
    // Recheck the native write mount against the live file-tool grants.
    let granted = cwd.trusted_dirs().iter().any(|path| {
        path == &root
            || path == &host
            || path
                .canonicalize()
                .is_ok_and(|base| resolved.starts_with(base))
    });
    (granted && resolved.is_dir()).then_some(resolved)
}

pub(super) struct Observer {
    pub(super) history: Arc<TurnSnapshots>,
    pub(super) cwd: Arc<tool_api::SessionCwd>,
    pub(super) fs: Arc<dyn FileSystem>,
    pub(super) session: Arc<Mutex<String>>,
}

impl Observer {
    pub(super) fn observe(&self, event: &ClientEvent, turn_session: &str) {
        match event {
            ClientEvent::TurnStarted { .. } => {
                // A quiesced turn can lose its terminal event. Never attribute
                // subsequent writes to that turn, even if mounting now fails.
                self.history.discard_pending();
                if !self
                    .session
                    .lock()
                    .is_ok_and(|s| s.as_str() == turn_session)
                {
                    return;
                }
                if let (Ok(owner), Some(root)) = (
                    Uuid::parse_str(turn_session),
                    host_root(&self.cwd, self.fs.as_ref()),
                ) {
                    self.history.begin_owned(&root, Some(owner));
                }
            }
            ClientEvent::TurnEnded { .. } | ClientEvent::Error { .. } => self.history.finish(),
            _ => {}
        }
    }
}

#[derive(Clone, Debug)]
#[cfg_attr(feature = "uniffi", derive(uniffi::Record))]
pub struct MobileTurnFileSnapshot {
    pub token: String,
    pub files: Vec<String>,
    /// Next permitted action, or "partial" when manual recovery is required.
    pub action: String,
}

impl MobileEngineHandle {
    async fn turn_file_owner(&self, id: &str) -> Option<Uuid> {
        let owner = Uuid::parse_str(id).ok()?;
        if self.active_session_id() != id
            || self.inner.orchestrator.current_session_id().await.as_uuid() != owner
        {
            return None;
        }
        Some(owner)
    }
}

#[cfg_attr(feature = "uniffi", uniffi::export(async_runtime = "tokio"))]
impl MobileEngineHandle {
    /// Newest first. No replayed transcript, shell diff or uncommitted edit is
    /// sufficient to authorize restoration.
    pub async fn turn_file_snapshots(
        &self,
        expected_session_id: String,
    ) -> Vec<MobileTurnFileSnapshot> {
        let Some(history) = self.inner.turn_files.clone() else {
            return vec![];
        };
        let _transition = self.loop_transition.lock().await;
        let Some(owner) = self.turn_file_owner(&expected_session_id).await else {
            return vec![];
        };
        let cwd = self.inner.session_cwd.clone();
        let fs = self.fs.clone();
        self.runtime()
            .spawn_blocking(move || {
                let Some(root) = host_root(&cwd, fs.as_ref()) else {
                    return vec![];
                };
                history
                    .completed(owner, &root)
                    .into_iter()
                    .map(|turn| MobileTurnFileSnapshot {
                        token: turn.token.to_string(),
                        files: turn
                            .files
                            .into_iter()
                            .map(|p| p.to_string_lossy().into_owned())
                            .collect(),
                        action: match turn.action {
                            Some(Action::Undo) => "undo",
                            Some(Action::Redo) => "redo",
                            _ => "partial",
                        }
                        .into(),
                    })
                    .collect()
            })
            .await
            .unwrap_or_default()
    }

    /// Returns the next available action, or a rejection. A stale action must
    /// never toggle the turn back to the caller's previous state.
    pub async fn apply_turn_file_action(
        &self,
        expected_session_id: String,
        token: String,
        undo: bool,
    ) -> String {
        let (Some(history), Ok(token)) = (self.inner.turn_files.clone(), Uuid::parse_str(&token))
        else {
            return "unavailable".into();
        };
        let Ok(transition) = self.loop_transition.clone().try_lock_owned() else {
            return "conflict".into();
        };
        let Some(owner) = self.turn_file_owner(&expected_session_id).await else {
            return "unavailable".into();
        };
        let Ok(scheduled) =
            mobile_cron_session_gate(&self.session_cwd(), &expected_session_id).try_lock_owned()
        else {
            return "conflict".into();
        };
        let Ok(active) = self.active_cancel.clone().try_lock_owned() else {
            return "conflict".into();
        };
        if active.is_some() || !self.message_queue.is_empty().await {
            return "conflict".into();
        }
        let cwd = self.inner.session_cwd.clone();
        let fs = self.fs.clone();
        let outcome = self
            .runtime()
            .spawn_blocking(move || {
                // Cancelling a Swift/Kotlin task does not cancel a filesystem
                // write. Keep its admission guards until rollback/commit finishes.
                let _guards = (transition, scheduled, active);
                let Some(root) = host_root(&cwd, fs.as_ref()) else {
                    return Outcome::Unavailable;
                };
                history.request_owned(
                    owner,
                    &root,
                    token,
                    if undo { Action::Undo } else { Action::Redo },
                )
            })
            .await
            .unwrap_or(Outcome::Unavailable);
        match outcome {
            Outcome::Undo => "undo",
            Outcome::Redo => "redo",
            Outcome::Conflict => "conflict",
            Outcome::Partial { .. } => "partial",
            Outcome::Unavailable => "unavailable",
        }
        .into()
    }
}
