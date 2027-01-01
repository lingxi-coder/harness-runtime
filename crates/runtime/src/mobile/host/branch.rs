//! Branch publication uses the active writer and leaves the original engine selected.
use super::*;

fn owns_row(row: &session::jsonl::JsonlMessage, owner: uuid::Uuid) -> bool {
    uuid::Uuid::parse_str(
        row.session_id
            .strip_prefix("sess:")
            .unwrap_or(&row.session_id),
    )
    .ok()
        == Some(owner)
}

fn assistant_group(row: &session::jsonl::JsonlMessage) -> Option<(&str, &str, &str)> {
    if row.message_type != "assistant" {
        return None;
    }
    Some((
        row.session_id
            .strip_prefix("sess:")
            .unwrap_or(&row.session_id),
        row.message.string_at("/id")?,
        row.extra.string_at("/agentId").unwrap_or(""),
    ))
}

// Live replies identify their persisted block. Replay coalesces consecutive
// assistant blocks sharing message.id and uses the first row's UUID if that
// inner ID is not a UUID. Resolve either identity against the captured chain.
fn branch_reply_end(
    messages: &[session::jsonl::JsonlMessage],
    source: uuid::Uuid,
    reply: uuid::Uuid,
) -> Result<usize, String> {
    let id = reply.to_string();
    let mut matches = messages.iter().enumerate().filter(|(_, row)| {
        row.uuid == id
            || (row.message_type == "assistant" && row.message.string_at("/id") == Some(&id))
    });
    let (mut end, row) = matches
        .next()
        .ok_or("fork: selected reply is unavailable")?;
    if row.message_type != "assistant" || row.is_sidechain || !owns_row(row, source) {
        return Err("fork: expected an assistant reply in the active session".into());
    }
    // Mobile may attach the first block UUID to a bubble containing the entire
    // provider message. Include consecutive siblings in that same message.
    if let Some(group) = assistant_group(row) {
        while let Some(next) = messages.get(end + 1) {
            if next.is_sidechain || assistant_group(next).as_ref() != Some(&group) {
                break;
            }
            end += 1;
        }
    }
    if matches.any(|(index, _)| index > end) {
        return Err("fork: selected reply is ambiguous".into());
    }
    Ok(end)
}

// The branch renderer also inherits sidecars directly from its source bytes.
// Bound those at the selected reply, preserving only selected ancestors that
// were physically written after their child. Never re-encode transcript rows.
fn branch_reply_source<'a>(
    content: &'a str,
    selected: &[session::jsonl::JsonlMessage],
) -> Result<std::borrow::Cow<'a, str>, String> {
    let tip = selected.last().ok_or("fork: missing reply")?;
    let ids: std::collections::HashSet<_> = selected.iter().map(|row| row.uuid.as_str()).collect();
    let mut late_ancestors = Vec::new();
    let mut end = content.len();
    for line in content.split_inclusive('\n').rev() {
        let boundary = end;
        end -= line.len();
        if !session::jsonl::reader::may_contain_record_kind(line, &["uuid"]) {
            continue;
        }
        let row =
            Utf16JsonProjection::parse(line).map_err(|_| "fork: invalid transcript record")?;
        if !row
            .string_at("/type")
            .is_some_and(session::jsonl::is_transcript_message_type)
            || row
                .get_property("isSidechain")
                .and_then(|value| value.as_bool())
                == Some(true)
        {
            continue;
        }
        let Some(uuid) = row.string_at("/uuid").filter(|id| ids.contains(id)) else {
            continue;
        };
        if uuid == tip.uuid {
            if row.string_at("/type") != Some("assistant")
                || row.string_at("/sessionId") != Some(&tip.session_id)
            {
                return Err("fork: selected reply does not match the captured source".into());
            }
            let mut bounded = std::borrow::Cow::Borrowed(&content[..boundary]);
            for ancestor in late_ancestors.into_iter().rev() {
                bounded.to_mut().push_str(ancestor);
            }
            return Ok(bounded);
        }
        late_ancestors.push(line);
    }
    Err("fork: selected reply is missing from the captured source".into())
}

#[cfg_attr(feature = "uniffi", uniffi::export(async_runtime = "tokio"))]
impl MobileEngineHandle {
    /// Publish a sibling through the selected reply and return its exact transcript path.
    pub async fn branch_at_reply(
        &self,
        session_id: String,
        message_uuid: String,
        mode: SessionModeDto,
    ) -> Result<String, ClientError> {
        let reply = uuid::Uuid::parse_str(&message_uuid).map_err(|_| ClientError::Rejected {
            message: "Invalid reply identity".into(),
        })?;
        let handle = self
            .self_weak
            .upgrade()
            .ok_or_else(|| ClientError::Internal {
                message: "mobile engine is shutting down".into(),
            })?;
        let transition = self.loop_transition.clone().lock_owned().await;
        self.runtime()
            .spawn(async move {
                let _transition = transition;
                let current = handle
                    .inner
                    .orchestrator
                    .current_session_id()
                    .await
                    .as_uuid()
                    .to_string();
                if current != session_id || handle.active_cancel.lock().await.is_some() {
                    return Err(ClientError::Rejected {
                        message: "Select the idle source conversation first".into(),
                    });
                }
                let gate = mobile_cron_session_gate(&handle.session_cwd(), &current);
                let _scheduled_guard = gate.lock_owned().await;
                handle.reload_scheduled_if_needed().await?;
                let result = handle.publish_branch(session_id, mode, Some(reply)).await?;
                // Resume and the session catalog use the guest namespace. The
                // publication authority itself always points at the host file.
                let path = result.authority.path();
                handle
                    .logical_path_for_host(&path)
                    .or_else(|| path.to_str().map(str::to_owned))
                    .ok_or_else(|| ClientError::Rejected {
                        message: "Invalid transcript path".into(),
                    })
            })
            .await
            .map_err(|error| ClientError::Internal {
                message: format!("branch failed: {error}"),
            })?
    }
}

impl MobileEngineHandle {
    pub(super) async fn publish_branch(
        &self,
        session_id: String,
        target_mode: SessionModeDto,
        through_reply: Option<uuid::Uuid>,
    ) -> Result<session::branch::PublishedBranch, ClientError> {
        if self.active_cancel.lock().await.is_some() {
            return Err(ClientError::Rejected {
                message: "cannot fork a session while a turn is in flight".into(),
            });
        }
        let source_uuid =
            uuid::Uuid::parse_str(&session_id).map_err(|error| ClientError::Rejected {
                message: format!("fork: malformed session id {session_id:?}: {error}"),
            })?;
        let target_mode = match target_mode {
            SessionModeDto::Chat => session::jsonl::SessionMode::Chat,
            SessionModeDto::Code => session::jsonl::SessionMode::Code,
        };
        let cwd = self.session_cwd();
        let source_id = lingxi_core::types::SessionId::from_uuid(source_uuid);
        let source_uuid_text = source_uuid.to_string();
        if source_uuid != self.inner.orchestrator.current_session_id().await.as_uuid() {
            return Err(ClientError::Rejected {
                message: "fork: select the source conversation first".into(),
            });
        }
        let source_path = self.inner.session_writer.active_path();
        let source_authority = self
            .inner
            .session_writer
            .active_transcript_authority()
            .ok_or_else(|| ClientError::Rejected {
                message: "fork: active session has no captured source".into(),
            })?;
        let live = lingxi_core::host::live_sessions::LiveSessionDir::at_live(
            self.lingxi_home.join("sessions"),
        );
        let source_lease = live
            .claim_session_id(&source_uuid_text, std::process::id())
            .map_err(|error| ClientError::Rejected {
                message: format!("fork: source session is in use: {error}"),
            })?
            .into_shared();
        let authority = crate::mobile::transcript::MobileTranscriptSessionSwitcher::new(
            self.lingxi_home.clone(),
        )
        .writer(source_id)
        .await
        .map_err(|error| ClientError::Rejected {
            message: format!("fork: source transcript authority failed: {error}"),
        })?;
        let source = tokio::task::spawn_blocking(move || {
            authority.with_transaction(|_| {
                let bytes = source_authority.read_checked()?;
                String::from_utf8(bytes)
                    .map_err(|error| lingxi_core::host::FsError::Io(error.to_string()).into())
            })
        })
        .await
        .map_err(|error| ClientError::Internal {
            message: format!("fork: source capture task failed: {error}"),
        })?
        .map_err(|error| ClientError::Rejected {
            message: format!("fork: source transcript unavailable: {error}"),
        })?;
        let loaded = session::jsonl::loader::route_captured_session_source(
            &source_path,
            source_uuid,
            &source,
        )
        .map_err(|error| ClientError::Rejected {
            message: format!("fork: invalid source: {error}"),
        })?;
        if loaded.malformed_line_count != 0 {
            return Err(ClientError::Rejected {
                message: "fork: source transcript is malformed".into(),
            });
        }
        let source_mode =
            session::jsonl::JsonlWriter::fixed_session_mode_from_source(&source, &source_uuid_text)
                .map_err(|error| ClientError::Rejected {
                    message: format!("fork: invalid source mode: {error}"),
                })?;
        if source_mode != target_mode {
            return Err(ClientError::Rejected {
                message: "fork: the target mode must match the source session".into(),
            });
        }
        let target_uuid = uuid::Uuid::new_v4();
        let _target_lease = live
            .claim_session_id(&target_uuid.to_string(), std::process::id())
            .map_err(|error| ClientError::Rejected {
                message: format!("fork: could not claim branch session: {error}"),
            })?
            .into_shared();
        let recovery = crate::branch_recovery::capture_branch_recovery(
            &self.lingxi_home,
            source_uuid,
            source_lease.clone(),
        )
        .await
        .map_err(|error| ClientError::Rejected {
            message: format!("fork: resume the original session first: {error}"),
        })?;
        orchestrator::native_computer::validate_independent_branch(
            source_uuid,
            &source,
            &loaded.messages_in_order,
            recovery.as_ref(),
        )
        .map_err(|message| ClientError::Rejected { message })?;
        let (messages, mut content) = if let Some(reply) = through_reply {
            let (mut chain, _) =
                session::jsonl::build_conversation_chain(&loaded, &source_uuid_text);
            let end = branch_reply_end(&chain, source_uuid, reply)
                .map_err(|message| ClientError::Rejected { message })?;
            chain.truncate(end + 1);
            let content = branch_reply_source(&source, &chain)
                .map_err(|message| ClientError::Rejected { message })?;
            (chain, content)
        } else {
            (
                loaded.messages_in_order,
                std::borrow::Cow::Borrowed(source.as_str()),
            )
        };
        // The branch writer stamps every copied message with target_cwd. A
        // Bot must keep its admitted project root there and carry /cd in a
        // relocation record, even if that move followed the selected reply.
        let branch_root = if let Some(root) = self.firer_cfg.session_mcp_workspace.as_deref() {
            if self.inner.session_cwd.project_root() != root
                || !super::private_mcp::contains_workspace_path(root, std::path::Path::new(&cwd))
            {
                return Err(ClientError::Rejected {
                    message: "fork: session does not belong to this Bot workspace".into(),
                });
            }
            let root = root.to_str().ok_or_else(|| ClientError::Rejected {
                message: "fork: invalid Bot workspace path".into(),
            })?;
            // Full forks normally already contain the correct relocation.
            // Avoid copying an entire transcript just to repeat that record.
            let last_move = loaded.relocated_cwds.get(&source_uuid_text);
            if (root != cwd || last_move.is_some())
                && (through_reply.is_some() || last_move != Some(&cwd))
            {
                let relocation = serde_json::json!({
                    "type": "relocated", "sessionId": source_uuid_text, "relocatedCwd": cwd,
                });
                let captured = content.to_mut();
                if !captured.ends_with('\n') {
                    captured.push('\n');
                }
                captured.push_str(&relocation.to_string());
                captured.push('\n');
            }
            root
        } else {
            cwd.as_str()
        };
        let result = session::branch::create_branch_from_captured(
            session::branch::CapturedBranch {
                lingxi_home: &self.lingxi_home,
                source_cwd: branch_root,
                target_cwd: branch_root,
                source_session_id: source_uuid,
                target_session_id: target_uuid,
                source_content: &content,
                messages: &messages,
                custom_title: None,
                mode: Some(target_mode),
            },
            self.host_fs.clone(),
        )
        .await
        .map_err(|error| ClientError::Rejected {
            message: format!("fork: could not duplicate session {session_id}: {error}"),
        })?;
        let published = result
            .authority
            .read_checked()
            .map_err(|error| ClientError::Rejected {
                message: format!("fork: published session changed: {error}"),
            })?;
        if published != result.content.as_bytes() {
            return Err(ClientError::Rejected {
                message: "fork: published session changed".into(),
            });
        }
        drop(source_lease);

        Ok(result)
    }
}
