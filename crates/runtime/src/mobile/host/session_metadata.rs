//! Session metadata is committed by the same writer as the conversation. A
//! catalog selection is never an instruction to switch the active session.
use std::collections::VecDeque;
use std::sync::Arc;
use std::time::{Duration, Instant};

use client::protocol::listings::SessionModeDto;
use lingxi_core::host::rooted_fs::RootIdentity;
use lingxi_core::types::SessionId;
use session::jsonl::writer::{JsonlWriter, SessionMetadataOperation, TranscriptFileAuthority};

use super::{ClientError, MobileEngineHandle};
use crate::mobile::transcript::MobileTranscriptSessionSwitcher;

#[derive(Clone)]
struct MetadataSelection {
    session_id: String,
    transcript_path: String,
    mode: SessionModeDto,
    owner: MetadataOwner,
}

#[derive(Clone)]
enum MetadataOwner {
    Live(uuid::Uuid),
    Catalog {
        root: RootIdentity,
        file: RootIdentity,
    },
}

/// The UI only holds an opaque token. Keep the desktop picker lifetime
/// and capacity, bound to this native handle, including for cold selections.
#[derive(Default)]
pub(super) struct MetadataReceipts(VecDeque<(Instant, uuid::Uuid, MetadataSelection)>);

impl MetadataReceipts {
    const LIMIT: usize = 16;
    const MAX_AGE: Duration = Duration::from_secs(300);

    fn issue(&mut self, selected: MetadataSelection, now: Instant) -> String {
        self.0
            .retain(|(issued, _, _)| now.saturating_duration_since(*issued) < Self::MAX_AGE);
        if self.0.len() >= Self::LIMIT {
            self.0.pop_front();
        }
        let token = uuid::Uuid::new_v4();
        self.0.push_back((now, token, selected));
        token.to_string()
    }

    fn get(&self, token: &str, now: Instant) -> Option<MetadataSelection> {
        let requested = uuid::Uuid::parse_str(token).ok()?;
        self.0
            .iter()
            .find(|(issued, id, _)| {
                *id == requested && now.saturating_duration_since(*issued) < Self::MAX_AGE
            })
            .map(|(_, _, selected)| selected.clone())
    }
}

fn rejected(message: impl ToString) -> ClientError {
    ClientError::Rejected {
        message: message.to_string(),
    }
}

fn fixed_mode(mode: SessionModeDto) -> session::jsonl::SessionMode {
    match mode {
        SessionModeDto::Chat => session::jsonl::SessionMode::Chat,
        SessionModeDto::Code => session::jsonl::SessionMode::Code,
    }
}

impl MobileEngineHandle {
    fn require_metadata_host(&self) -> Result<(), ClientError> {
        if self.firer_cfg.scheduler_controller || self.firer_cfg.app_agent_host {
            return Err(rejected("this host does not own a conversation catalog"));
        }
        Ok(())
    }

    async fn metadata_source(
        &self,
        id: SessionId,
        path: &str,
        mode: SessionModeDto,
    ) -> Result<super::restoration::InitialMobileSession, ClientError> {
        // Resolve the selected guest path through the same pinned, no-follow
        // capture used at cold start. In particular, never accept a host path
        // from a serialized receipt without checking the catalog again.
        let mut config = self.current_mobile_config()?;
        config.initial_session_id = Some(id.as_uuid().to_string());
        config.initial_session_transcript_path = Some(path.into());
        config.session_mode = fixed_mode(mode);
        super::restoration::capture_initial_mobile_session(&config, &self.firer_platform)
            .await
            .map_err(rejected)?
            .ok_or_else(|| rejected("session source unavailable"))
    }

    async fn apply_metadata(
        &self,
        receipt: String,
        operation: SessionMetadataOperation,
    ) -> Result<(), ClientError> {
        self.require_metadata_host()?;
        let _transition = self.loop_transition.lock().await;
        let selected = self
            .metadata_receipts
            .lock()
            .await
            .get(&receipt, Instant::now())
            .ok_or_else(|| rejected("invalid or expired metadata receipt"))?;
        let id = uuid::Uuid::parse_str(&selected.session_id)
            .ok()
            .map(SessionId::from_uuid)
            .ok_or_else(|| rejected("invalid session identifier"))?;
        let mode = fixed_mode(selected.mode);
        match selected.owner {
            MetadataOwner::Live(incarnation) => {
                let active = self.workspace_state_snapshot();
                if active.session_id != selected.session_id
                    || active.transcript_path != selected.transcript_path
                {
                    return Err(rejected("active session source changed"));
                }
                let writer = &self.inner.session_writer;
                writer
                    .update_active_session_metadata(
                        id,
                        &writer.active_path(),
                        mode,
                        Some(incarnation),
                        operation,
                    )
                    .await
                    .map_err(rejected)?;
            }
            MetadataOwner::Catalog { root, file } => {
                let owner = MobileTranscriptSessionSwitcher::new(self.lingxi_home.clone());
                owner.claim_initial(id).map_err(rejected)?;
                let source = self
                    .metadata_source(id, &selected.transcript_path, selected.mode)
                    .await?;
                if source.transcript_identity != root || source.transcript_file_identity != file {
                    return Err(rejected("selected transcript was replaced"));
                }
                let authority = TranscriptFileAuthority::from_capture(
                    source.transcript_root,
                    source.transcript_relative,
                    root,
                    file,
                )
                .map_err(rejected)?;
                let path = authority.path();
                let lock = owner.writer(id).await.map_err(rejected)?;
                let writer = Arc::new(
                    JsonlWriter::new(path.clone(), self.host_fs.clone()).with_durable_lock(lock),
                );
                writer
                    .activate_session_target_with_authority(
                        id,
                        path.clone(),
                        source.logical_cwd,
                        Some(authority),
                    )
                    .map_err(rejected)?;
                // Keep admission until the durable transaction completes even
                // if a native observer is dismissed during the write.
                tokio::spawn(async move {
                    let _owner = owner;
                    let captured = writer
                        .update_active_session_metadata(
                            id,
                            &path,
                            mode,
                            None,
                            SessionMetadataOperation::Capture,
                        )
                        .await
                        .map_err(rejected)?;
                    writer
                        .update_active_session_metadata(id, &path, mode, Some(captured), operation)
                        .await
                        .map_err(rejected)
                })
                .await
                .map_err(rejected)??;
            }
        }
        Ok(())
    }
}

#[cfg_attr(feature = "uniffi", uniffi::export(async_runtime = "tokio"))]
impl MobileEngineHandle {
    /// Bind the edit dialog to a live writer incarnation or an unmounted
    /// catalog file. A second mounted owner must handle its own metadata.
    pub async fn capture_workspace_metadata(
        &self,
        session_id: String,
        transcript_path: String,
        mode: SessionModeDto,
    ) -> Result<String, ClientError> {
        self.require_metadata_host()?;
        let _transition = self.loop_transition.lock().await;
        let id = uuid::Uuid::parse_str(&session_id)
            .ok()
            .map(SessionId::from_uuid)
            .ok_or_else(|| rejected("invalid session identifier"))?;
        let session_id = id.as_uuid().to_string();
        let active = self.workspace_state_snapshot();
        let owner = if session_id == active.session_id {
            if active.transcript_path != transcript_path {
                return Err(rejected("active transcript changed"));
            }
            let writer = &self.inner.session_writer;
            let incarnation = writer
                .update_active_session_metadata(
                    id,
                    &writer.active_path(),
                    fixed_mode(mode),
                    None,
                    SessionMetadataOperation::Capture,
                )
                .await
                .map_err(rejected)?;
            MetadataOwner::Live(incarnation)
        } else {
            let owner = MobileTranscriptSessionSwitcher::new(self.lingxi_home.clone());
            let _claim = owner.reserve(id).map_err(rejected)?;
            let source = self.metadata_source(id, &transcript_path, mode).await?;
            MetadataOwner::Catalog {
                root: source.transcript_identity,
                file: source.transcript_file_identity,
            }
        };
        Ok(self.metadata_receipts.lock().await.issue(
            MetadataSelection {
                session_id,
                transcript_path,
                mode,
                owner,
            },
            Instant::now(),
        ))
    }

    /// Persist a validated custom title and update the shared activity index.
    pub async fn rename_workspace_session(
        &self,
        receipt: String,
        title: String,
    ) -> Result<(), ClientError> {
        self.apply_metadata(receipt, SessionMetadataOperation::Rename(title))
            .await
    }

    /// Update the selected transcript's modification time without a new turn.
    pub async fn touch_workspace_session(&self, receipt: String) -> Result<(), ClientError> {
        self.apply_metadata(receipt, SessionMetadataOperation::Touch)
            .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn metadata_receipts_are_handle_local_bounded_and_expire() {
        let mut receipts = MetadataReceipts::default();
        let now = Instant::now();
        let row = MetadataSelection {
            session_id: uuid::Uuid::new_v4().to_string(),
            transcript_path: "/catalog/selected.jsonl".into(),
            mode: SessionModeDto::Chat,
            owner: MetadataOwner::Live(uuid::Uuid::new_v4()),
        };
        let token = receipts.issue(row.clone(), now);
        assert!(receipts.get(&token, now).is_some());
        assert!(MetadataReceipts::default().get(&token, now).is_none());
        assert!(receipts
            .get(&token, now + MetadataReceipts::MAX_AGE)
            .is_none());
        for _ in 0..MetadataReceipts::LIMIT {
            receipts.issue(row.clone(), now);
        }
        assert!(receipts.get(&token, now).is_none());
        assert_eq!(receipts.0.len(), MetadataReceipts::LIMIT);
    }
}
