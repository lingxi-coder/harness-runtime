//! Verify an archived admission one bounded page at a time before the journal
//! can advance. The host broker remains the authority for subsequent history reads.
use super::TeamProcessError;
use crate::desktop::session_state::team_chat::{ChatInputBatch, ChatSourceMessage};
use sha2::{Digest, Sha256};
use std::{
    io::Read,
    path::{Path, PathBuf},
};

const PAGE: u64 = 128;
const PAGE_BYTES: u64 = 8 * 1024 * 1024;

pub(super) fn verify(root: &Path, batch: &ChatInputBatch) -> Result<(), TeamProcessError> {
    let Some(history) = &batch.history else {
        return Ok(());
    };
    let expected = serde_json::to_vec(&(
        &batch.team_id,
        &batch.shared_bot_id,
        &batch.conversation_id,
        batch.session_epoch,
        &batch.session_partition,
        &batch.batch_id,
        batch.expected_session_revision,
        batch.from_seq_exclusive,
        batch.to_seq_inclusive,
        batch.last_change_seq,
        history.from_change_seq,
        history.through_seq,
        history.generation,
    ))
    .map_err(|_| TeamProcessError::Protocol)?;
    if format!("{:x}", Sha256::digest(expected)) != history.key {
        return Err(TeamProcessError::Protocol);
    }
    let root_id = lingxi_core::host::rooted_fs::root_identity(root)
        .map_err(|_| TeamProcessError::Protocol)?;
    let directory = PathBuf::from("source-history").join(&history.key);
    let mut digest = Sha256::new();
    let mut has_edits = false;
    let mut page = batch.clone();
    page.history = None;
    page.files.clear();
    let sid = batch
        .scope()
        .session_id()
        .map_err(|_| TeamProcessError::Protocol)?;
    for (prefix, start, end) in [
        ("m", batch.from_seq_exclusive, history.through_seq),
        ("c", history.from_change_seq, batch.last_change_seq),
    ] {
        let mut after = start;
        while after < end {
            let stop = (after + PAGE).min(end);
            let path = directory.join(format!("{prefix}-{after}"));
            let file =
                lingxi_core::host::rooted_fs::open_read_file_pinned(root, &path, Some(&root_id))
                    .map_err(|_| TeamProcessError::Protocol)?;
            let meta = file.metadata()?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::MetadataExt;
                if meta.uid() != nix::unistd::geteuid().as_raw()
                    || meta.mode() & 0o077 != 0
                    || meta.nlink() != 1
                {
                    return Err(TeamProcessError::Protocol);
                }
            }
            if !meta.is_file() || meta.len() > PAGE_BYTES {
                return Err(TeamProcessError::ResourceLimit);
            }
            let mut bytes = Vec::new();
            file.take(PAGE_BYTES + 1).read_to_end(&mut bytes)?;
            if bytes.len() as u64 != meta.len() {
                return Err(TeamProcessError::Protocol);
            }
            digest.update(Sha256::digest(&bytes));
            let rows: Vec<ChatSourceMessage> =
                serde_json::from_slice(&bytes).map_err(|_| TeamProcessError::Protocol)?;
            if prefix == "m" {
                if rows.len() as u64 != stop - after {
                    return Err(TeamProcessError::Protocol);
                }
                page.from_seq_exclusive = after;
                page.to_seq_inclusive = stop;
                page.current_message_id = rows
                    .last()
                    .ok_or(TeamProcessError::Protocol)?
                    .message_id
                    .clone();
                page.messages = rows;
                page.changes.clear();
            } else {
                if rows.len() as u64 > stop - after
                    || rows.iter().any(|row| {
                        row.seq > batch.from_seq_exclusive
                            || row.change_seq <= history.from_change_seq
                    })
                {
                    return Err(TeamProcessError::Protocol);
                }
                has_edits |= !rows.is_empty();
                if rows.is_empty() {
                    after = stop;
                    continue;
                }
                page.from_seq_exclusive = batch.to_seq_inclusive - 1;
                page.to_seq_inclusive = batch.to_seq_inclusive;
                page.current_message_id
                    .clone_from(&batch.current_message_id);
                page.messages = vec![batch
                    .messages
                    .last()
                    .ok_or(TeamProcessError::Protocol)?
                    .clone()];
                page.changes = rows;
            }
            page.validate(sid).map_err(|_| TeamProcessError::Protocol)?;
            after = stop;
        }
    }
    if has_edits != history.has_edits || format!("{:x}", digest.finalize()) != history.sha256 {
        return Err(TeamProcessError::Protocol);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::desktop::session_state::team_chat::{ChatAuthor, ChatHistoryArchive};
    use crate::desktop::session_state::SessionStateCoordinator;
    use lingxi_core::host::live_sessions::SessionWriterLease;
    use std::{fs, os::unix::fs::PermissionsExt, sync::Arc};

    struct Lease(String);
    impl SessionWriterLease for Lease {
        fn session_id(&self) -> &str {
            &self.0
        }
    }

    fn row(seq: u64, text: &str) -> ChatSourceMessage {
        serde_json::from_value(serde_json::json!({"messageId":format!("message_{seq}"), "seq":seq,
            "changeSeq":seq,"changeId":format!("changed_{seq}"), "author": ChatAuthor::User{uid:"owner".into(),display_name:"Owner".into()},
            "createdAt":seq,"text":text})).unwrap()
    }
    fn batch(
        from: u64,
        to: u64,
        revision: u64,
        messages: Vec<ChatSourceMessage>,
    ) -> ChatInputBatch {
        serde_json::from_value(serde_json::json!({"schemaVersion":1,"batchId":format!("bot_task_{to}"),"teamId":"team_0001",
            "sharedBotId":"shared_bot","conversationId":"channel_01","sessionEpoch":1,"expectedSessionRevision":revision,
            "fromSeqExclusive":from,"toSeqInclusive":to,"lastChangeSeq":to,"bootstrap":revision==0,
            "currentMessageId":format!("message_{to}"),"messages":messages,"changes":[]})).unwrap()
    }

    #[tokio::test]
    async fn archive_verification_and_journal_recovery_keep_large_admissions_atomic() {
        let dir = tempfile::tempdir().unwrap();
        let first = batch(0, 1, 0, vec![row(1, "first")]);
        let end = 8260;
        let mut incoming = batch(1, end, 1, vec![row(end, "mention")]);
        incoming.last_change_seq = end + 1;
        let key = format!(
            "{:x}",
            Sha256::digest(
                serde_json::to_vec(&(
                    &incoming.team_id,
                    &incoming.shared_bot_id,
                    &incoming.conversation_id,
                    1u64,
                    &incoming.session_partition,
                    &incoming.batch_id,
                    1u64,
                    1u64,
                    end,
                    end + 1,
                    1u64,
                    end - 1,
                    1u64
                ))
                .unwrap()
            )
        );
        let pages = dir.path().join("source-history").join(&key);
        fs::create_dir_all(&pages).unwrap();
        let body = "a".repeat(8192);
        let mut digest = Sha256::new();
        let mut bytes = 0;
        for (name, through) in [("m", end - 1), ("c", end + 1)] {
            let mut after = 1;
            while after < through {
                let stop = (after + PAGE).min(through);
                let rows: Vec<_> = if name == "m" {
                    (after + 1..=stop).map(|seq| row(seq, &body)).collect()
                } else if stop == end + 1 {
                    let mut change = row(1, "");
                    change.recalled = Some(true);
                    change.change_seq = end + 1;
                    vec![change]
                } else {
                    vec![]
                };
                let page = serde_json::to_vec(&rows).unwrap();
                digest.update(Sha256::digest(&page));
                bytes += page.len();
                let file = pages.join(format!("{name}-{after}"));
                fs::write(&file, page).unwrap();
                fs::set_permissions(file, fs::Permissions::from_mode(0o600)).unwrap();
                after = stop;
            }
        }
        assert!(bytes > 64 * 1024 * 1024);
        incoming.history = Some(ChatHistoryArchive {
            key,
            sha256: format!("{:x}", digest.finalize()),
            through_seq: end - 1,
            from_change_seq: 1,
            generation: 1,
            has_edits: true,
        });
        let sid = first.scope().session_id().unwrap();
        let open = || {
            SessionStateCoordinator::open(dir.path(), sid, Arc::new(Lease(sid.to_string())))
                .unwrap()
        };
        let state = open();
        let worker = state.start().await.unwrap();
        state.append_chat_input(first).await.unwrap();
        assert!(state.append_chat_input(incoming.clone()).await.is_err());
        let partial = pages.join("m-1");
        let pending = pages.join("partial");
        fs::rename(&partial, &pending).unwrap();
        assert!(verify(dir.path(), &incoming).is_err());
        assert_eq!(state.bot_chat_cursor().last_message_seq, 1);
        fs::rename(pending, partial).unwrap();
        let mut wrong_scope = incoming.clone();
        wrong_scope.session_epoch += 1;
        assert!(verify(dir.path(), &wrong_scope).is_err());
        verify(dir.path(), &incoming).unwrap();
        assert!(
            !state
                .append_verified_chat_input(incoming.clone())
                .await
                .unwrap()
                .duplicate
        );
        assert!(
            state
                .append_verified_chat_input(incoming.clone())
                .await
                .unwrap()
                .duplicate
        );
        state.close_and_drain().await.unwrap();
        worker.await.unwrap();
        drop(state);
        let resumed = open();
        let worker = resumed.start().await.unwrap();
        assert_eq!(resumed.bot_chat_cursor().last_message_seq, end);
        assert_eq!(resumed.chat_input_batches().unwrap()[1], incoming);
        let mut later = batch(end, end + 1, 2, vec![row(end + 1, "next mention")]);
        later.last_change_seq = end + 2;
        resumed.append_chat_input(later).await.unwrap();
        assert_eq!(resumed.bot_chat_cursor().last_message_seq, end + 1);
        resumed.close_and_drain().await.unwrap();
        worker.await.unwrap();
    }
}
