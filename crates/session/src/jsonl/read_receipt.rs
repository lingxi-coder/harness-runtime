//! Reconcile a request already in flight when its leading Read block arrived.
//! The policy decision and tool exchange must have committed before the next
//! network call. Publish the receipt and its two missing inputs atomically,
//! keeping every committed message byte and its identity in place in the chain.
use super::{
    message_identity, DurableTranscriptTransaction, DurableTranscriptWriter, FsError, JsonlWriter,
    TranscriptFileAuthority, TranscriptWriterError, Utf16JsonProjection, WriterError,
};
use lingxi_core::host::rooted_fs::{
    atomic_write_stream_pinned_checked, opened_file_identity, AtomicWriteOptions,
};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{io::Write, path::Path};

fn digest(mut message: Value) -> Option<String> {
    message.sort_all_objects();
    Some(format!(
        "{:x}",
        Sha256::digest(serde_json::to_vec(&message).ok()?)
    ))
}

/// The initial Read can be discovered before the pending prompt batch
/// (prompt, attachments, request shape and first request) reaches disk.
/// Only move the inventory across that complete batch. Any other record
/// or a broken parent link keeps discovery adjacent to the call.
fn pending_prompt_start(
    batch: &[u8],
    owner: &str,
    first: &Value,
    call: &Value,
    response_complete: bool,
) -> Option<usize> {
    let [hash] = first["tail"].as_array()?.as_slice() else {
        return None;
    };
    let mut offset = batch.len();
    let mut lines = batch.strip_suffix(b"\n")?.rsplit(|b| *b == b'\n');
    offset -= lines.next()?.len() + 1; // already validated the physical request
    let shape_line = lines.next()?;
    let shape: Value = serde_json::from_slice(shape_line).ok()?;
    if shape["type"] != "api-request-shape"
        || shape["sessionId"] != owner
        || shape["shapeHash"] != first["shapeHash"]
    {
        return None;
    }
    offset -= shape_line.len() + 1;
    let mut parent = call["parentUuid"].as_str()?.to_owned();
    for line in lines {
        let row: Value = serde_json::from_slice(line).ok()?;
        if row["sessionId"] != owner
            || row["isSidechain"] != false
            || row["uuid"].as_str()? != parent
        {
            return None;
        }
        offset -= line.len() + 1;
        if row["type"] == "attachment" {
            parent = row["parentUuid"].as_str()?.to_owned();
            continue;
        }
        if row["type"] != "user"
            || row["promptSource"] != "typed"
            || row["permissionMode"] != "default"
            || !row.get("parentUuid")?.is_null()
            || row["message"]["role"] != "user"
        {
            return None;
        }
        let text = row["message"]["content"].as_str()?;
        let prompt = json!({"role":"user","content":[{"type":"text","text":text}]});
        if digest(prompt)? != hash.as_str()? {
            return None;
        }
        // An empty creation snapshot belongs to this prompt batch. Never
        // cross an update, a backup, or another message's checkpoint.
        if let Some(line) = batch[..offset]
            .strip_suffix(b"\n")
            .and_then(|v| v.rsplit(|b| *b == b'\n').next())
        {
            if let Ok(snapshot) = serde_json::from_slice::<Value>(line) {
                if response_complete && empty_checkpoint(&snapshot) == Some(parent.as_str()) {
                    offset -= line.len() + 1;
                }
            }
        }
        return Some(offset);
    }
    None
}

/// Only the exact trailing pair of the immediately preceding physical
/// request is eligible. A later writer, another call, a changed shape or
/// different wire content all use the ordinary committed-prefix encoding.
#[cfg(test)]
fn insert_receipt(source: &[u8], owner: &str, next: Value) -> Option<Vec<u8>> {
    insert_timed_receipt(source, owner, next, true)
}

fn insert_timed_receipt(
    source: &[u8],
    owner: &str,
    mut next: Value,
    response_complete: bool,
) -> Option<Vec<u8>> {
    let mut lines = source.strip_suffix(b"\n")?.rsplitn(5, |b| *b == b'\n');
    let result_line = lines.next()?;
    let call_line = lines.next()?;
    let preceding = lines.next()?;
    let mut first: Value = serde_json::from_slice(preceding).ok()?;
    let exchange = source.len() - call_line.len() - result_line.len() - 2;
    let mut split = exchange;
    let mut initial_read = false;
    // Tool discovery may have been journaled immediately before the call.
    // A metadata row from another writer cannot stand in for this receipt.
    if first["type"] == "tools-used"
        && first["sessionId"] == owner
        && first["tools"].as_array()?.last()?.as_str() == Some("Read")
    {
        initial_read = first["tools"].as_array()?.len() == 1;
        split -= preceding.len() + 1;
        first = serde_json::from_slice(lines.next()?).ok()?;
    }
    let call: Value = serde_json::from_slice(call_line).ok()?;
    let result: Value = serde_json::from_slice(result_line).ok()?;
    let base = next["base"].as_str()?;
    let row_id = call["uuid"].as_str()?;
    let calls = call["message"]["content"].as_array()?;
    let answers = result["message"]["content"].as_array()?;
    let [read] = calls.as_slice() else {
        return None;
    };
    let [error] = answers.as_slice() else {
        return None;
    };
    let tool_id = read["id"].as_str()?;
    let prefix = first["tail"].as_array()?;
    let delta = next["tail"].as_array()?;
    if [&first, &call, &result, &next]
        .iter()
        .any(|r| r["sessionId"] != owner)
        || first["type"] != "api-request"
        || next["type"] != "api-request"
        || first["id"] != base
        || first["keep"] != 0
        || first.get("base").is_some()
        || first["shapeHash"].as_str()? != next["shapeHash"].as_str()?
        || next["querySource"] != "repl_main_thread"
        || first["querySource"] != next["querySource"]
        || prefix.is_empty()
        || next["keep"] != prefix.len()
        || delta.len() != 2
        || call["type"] != "assistant"
        || call["isSidechain"] != false
        || call["requestRef"] != base
        || call.get("serverClassifierRequest").is_some()
        || call["message"]["role"] != "assistant"
        || read["type"] != "tool_use"
        || read["name"] != "Read"
        || result["type"] != "user"
        || result["isSidechain"] != false
        || result["parentUuid"] != row_id
        || result["sourceToolAssistantUUID"] != row_id
        || result["permissionDecision"]["decision"] != "reject"
        || result["permissionDecision"]["reasonType"] != "rule"
        || result["message"]["role"] != "user"
        || error["type"] != "tool_result"
        || error["tool_use_id"] != tool_id
        || error["is_error"] != true
        || !error["content"].is_string()
    {
        return None;
    }
    let tool = json!({"role":"assistant","content":calls});
    let denial = json!({"role":"user","content":answers});
    let mut output = Vec::with_capacity(source.len());
    let prompt = initial_read
        .then(|| pending_prompt_start(&source[..split], owner, &first, &call, response_complete))
        .flatten();
    if let Some(start) = prompt {
        output.extend_from_slice(&source[..start]);
        output.extend_from_slice(&source[split..exchange]);
        output.extend_from_slice(&source[start..split]);
    } else {
        output.extend_from_slice(&source[..split]);
    }
    for (message, hash) in [tool, denial].into_iter().zip(delta) {
        if digest(message.clone())? != hash.as_str()? {
            return None;
        }
        let blob =
            json!({"type":"api-request-blob","sessionId":owner,"hash":hash,"message":message});
        serde_json::to_writer(&mut output, &blob).ok()?;
        output.push(b'\n');
    }
    let tail = prefix.iter().chain(delta).cloned().collect();
    next.as_object_mut()?.shift_remove("base");
    next["keep"] = 0.into();
    next["tail"] = Value::Array(tail);
    serde_json::to_writer(&mut output, &next).ok()?;
    output.push(b'\n');
    let suffix = if prompt.is_some() { exchange } else { split };
    output.extend_from_slice(&source[suffix..]);
    Some(output)
}

fn empty_checkpoint(row: &Value) -> Option<&str> {
    let id = row["messageId"].as_str()?;
    (row["type"] == "file-history-snapshot"
        && row["isSnapshotUpdate"] == false
        && row["snapshot"]["messageId"] == id
        && row["snapshot"]["trackedFileBackups"]
            .as_object()?
            .is_empty())
    .then_some(id)
}

// Only newly created CLI histories are eligible. Project the original
// slices, including delimiters, so neither messages nor title escapes are
// reserialized. A rename, update or unrelated record cancels the move.
fn ordered_header(source: &[u8], owner: &str, fork: bool) -> Option<Vec<u8>> {
    source.strip_suffix(b"\n")?;
    let lines: Vec<_> = source.split_inclusive(|b| *b == b'\n').collect();
    let rows: Vec<Value> = lines
        .iter()
        .map(|line| serde_json::from_slice(line))
        .collect::<Result<_, _>>()
        .ok()?;
    let kind = |i: usize| rows.get(i).and_then(|r| r["type"].as_str());
    if kind(0) != Some("fixed-session-mode") || rows[0]["sessionId"] != owner {
        return None;
    }
    let mut out = Vec::with_capacity(source.len());
    out.extend_from_slice(lines[0]);
    if fork {
        let mut history = 1;
        while kind(history) == Some("file-history-snapshot") {
            empty_checkpoint(&rows[history])?;
            history += 1;
        }
        let mut labels = history;
        let mut users = std::collections::HashSet::new();
        while let Some(row) = rows.get(labels).filter(|r| r.get("forkedFrom").is_some()) {
            if row["sessionId"] != owner || !row["forkedFrom"].is_object() {
                return None;
            }
            if row["type"] == "user" {
                users.insert(row["uuid"].as_str()?);
            }
            labels += 1;
        }
        if history == labels
            || rows[1..history]
                .iter()
                .any(|r| !users.contains(r["messageId"].as_str().unwrap_or("")))
        {
            return None;
        }
        let mut end = labels;
        for name in ["custom-title", "ai-title", "agent-name"] {
            if kind(end) == Some(name) {
                end += 1;
            }
        }
        if kind(end) != Some("mode")
            || kind(end + 1) != Some("permission-mode")
            || rows[labels..end + 2]
                .iter()
                .any(|r| r["sessionId"] != owner)
        {
            return None;
        }
        end += 2;
        let id = empty_checkpoint(rows.get(end)?)?;
        let prompt = rows.get(end + 1)?;
        if prompt["type"] != "user"
            || prompt["promptSource"] != "typed"
            || prompt["sessionId"] != owner
            || prompt["uuid"] != id
            || prompt.get("forkedFrom").is_some()
            || users.contains(id)
        {
            return None;
        }
        for part in [
            &lines[labels..end],
            &lines[1..history],
            &lines[end..end + 1],
            &lines[history..labels],
            &lines[end + 1..],
        ] {
            for line in part {
                out.extend_from_slice(line);
            }
        }
    } else {
        if kind(1) != Some("mode") || kind(2) != Some("permission-mode") {
            return None;
        }
        let id = empty_checkpoint(rows.get(3)?)?;
        let prompt = rows.get(4)?;
        if prompt["type"] != "user"
            || prompt["uuid"] != id
            || prompt["promptSource"] != "typed"
            || !prompt.get("parentUuid")?.is_null()
        {
            return None;
        }
        let title = rows.iter().position(|r| r["type"] == "ai-title")?;
        if title <= 4
            || !rows[title]["aiTitle"].is_string()
            || rows[1..].iter().any(|r| {
                (r["type"] != "file-history-snapshot" && r["sessionId"] != owner)
                    || r["type"] == "custom-title"
                    || r["type"] == "last-prompt"
            })
            || rows[title + 1..].iter().any(|r| r["type"] == "ai-title")
        {
            return None;
        }
        // Move the one committed generation event into the header. The
        // header is not a second title generation. Never manufacture a
        // duplicate on close, reopen or fork.
        if rows[4..title].iter().any(|row| row["type"] == "tools-used") {
            out.extend_from_slice(lines[1]);
            out.extend_from_slice(lines[2]);
            out.extend_from_slice(lines[title]);
            for line in lines[3..title].iter().chain(&lines[title + 1..]) {
                out.extend_from_slice(line);
            }
        } else {
            out.extend_from_slice(lines[title]);
            for line in lines[1..title].iter().chain(&lines[title + 1..]) {
                out.extend_from_slice(line);
            }
        }
    }
    (out.len() == source.len()).then_some(out)
}

// Only the SDK's own contiguous context attachments may follow the first
// request receipt. The user and all attachment bytes remain unchanged.
fn sdk_attachment_offset(source: &[u8], owner: &str) -> Option<usize> {
    let mut offset = source.len();
    let mut parent = None;
    for line in source.strip_suffix(b"\n")?.rsplit(|c| *c == b'\n').take(3) {
        let row: Value = serde_json::from_slice(line).ok()?;
        if row["sessionId"] != owner
            || row["isSidechain"] != false
            || row["entrypoint"] != "sdk-cli"
            || row.get("forkedFrom").is_some()
            || parent.as_deref().is_some_and(|id| row["uuid"] != id)
        {
            return None;
        }
        if row["type"] == "user" {
            return (parent.is_some() && row["promptSource"] == "sdk").then_some(offset);
        }
        if row["type"] != "attachment"
            || !matches!(
                row["attachment"]["type"].as_str(),
                Some("date" | "session_context")
            )
        {
            return None;
        }
        parent = Some(row["parentUuid"].as_str()?.to_owned());
        offset -= line.len() + 1;
    }
    None
}

pub(super) fn publish_sdk_request(
    transaction: &DurableTranscriptTransaction<'_>,
    durable: &DurableTranscriptWriter,
    path: &Path,
    rows: &[Utf16JsonProjection],
) -> Result<bool, TranscriptWriterError> {
    // Compaction checkpoint blobs depend on the preceding context. Leave
    // the entire shape/blob/request group after the committed attachments.
    let [shape, request] = rows else {
        return Ok(false);
    };
    if shape.string_at("/type") != Some("api-request-shape")
        || request.string_at("/querySource") != Some("sdk")
    {
        return Ok(false);
    }
    let Some(owner) = request.string_at("/sessionId") else {
        return Ok(false);
    };
    publish(transaction, durable, path, |source| {
        let at = sdk_attachment_offset(source, owner)?;
        let mut output = source[..at].to_vec();
        for row in rows {
            output.extend_from_slice(row.to_json_string().ok()?.as_bytes());
            output.push(b'\n');
        }
        output.extend_from_slice(&source[at..]);
        Some(output)
    })
}

fn publish(
    transaction: &DurableTranscriptTransaction<'_>,
    durable: &DurableTranscriptWriter,
    path: &Path,
    rewrite: impl FnOnce(&[u8]) -> Option<Vec<u8>>,
) -> Result<bool, TranscriptWriterError> {
    let (root, identity, relative, admitted) = super::durable_target_parts(durable, path)?;
    let bound = durable.transcript_authority();
    let file = match admitted {
        Some(file) => file,
        None => {
            lingxi_core::host::rooted_fs::open_read_file_pinned(&root, &relative, Some(&identity))?
        }
    };
    let length = file
        .metadata()
        .map_err(|e| FsError::Io(e.to_string()))?
        .len();
    if length > crate::jsonl::durable_writer::DEFAULT_MAX_TRANSCRIPT_SCAN_BYTES as u64 {
        return Ok(false);
    }
    let pinned = TranscriptFileAuthority::from_capture(
        root.clone(),
        relative.clone(),
        identity.clone(),
        opened_file_identity(&file)?,
    )?;
    let source = pinned.read_checked()?;
    let Some(output) = rewrite(&source) else {
        return Ok(false);
    };
    message_identity::require_initialized_at(path, &root, &identity)?;
    let revision = Sha256::digest(&source).into();
    let expected = bound.map(|_| Sha256::digest(&output).into());
    let mut published = None;
    atomic_write_stream_pinned_checked(
        &root,
        &relative,
        AtomicWriteOptions {
            overwrite: true,
            create_parents: false,
            dir_mode: 0o700,
            file_mode: 0o600,
        },
        &identity,
        |temp| {
            published = Some(opened_file_identity(temp)?);
            temp.write_all(&output)
                .map_err(|e| FsError::Io(e.to_string()))
        },
        || pinned.verify_revision(&revision),
    )?;
    if let Err(error) = transaction.transfer_rewritten_target(&root, &relative, expected, published)
    {
        durable.mark_rewrite_uncertain();
        return Err(TranscriptWriterError::WrittenButNotDurable(FsError::Io(
            error.to_string(),
        )));
    }
    Ok(true)
}

impl JsonlWriter {
    pub async fn order_initial_cli_header(
        &self,
        session_id: &str,
        fork: bool,
    ) -> Result<(), WriterError> {
        self.reject_persistent_chat_mutation("CLI header")?;
        let target = self.capture_metadata_target(session_id)?;
        let slot = self.session_metadata_state(session_id, &target.0).await;
        let state = slot.lock().await;
        if !fork
            && (state.ai_title.is_none() || state.title.is_some() || state.last_prompt.is_some())
        {
            return Ok(());
        }
        let owner = session_id.to_owned();
        let _guard = self.lock.lock().await;
        let (path, Some(durable)) = self.admitted_metadata_target(session_id, target) else {
            return Ok(());
        };
        tokio::task::spawn_blocking(move || {
            durable.with_transaction(|tx| {
                publish(tx, &durable, &path, |bytes| {
                    ordered_header(bytes, &owner, fork)
                })
            })
        })
        .await
        .map_err(|e| FsError::Io(e.to_string()))??;
        Ok(())
    }

    /// Publish an overlapping Read journal only if its durable owner and
    /// complete trailing exchange still agree with the captured wire hashes.
    pub async fn try_publish_buffered_read(
        &self,
        session_id: &str,
        next: &Utf16JsonProjection,
        response_complete: bool,
    ) -> Result<bool, WriterError> {
        self.reject_persistent_chat_mutation("CLI Read receipt")?;
        let Some(shape) = next.string_at("/shapeHash") else {
            return Ok(false);
        };
        let target = self.capture_metadata_target(session_id)?;
        let slot = self.session_metadata_state(session_id, &target.0).await;
        let state = slot.lock().await;
        if state.last_request_shape.as_deref() != Some(shape) {
            return Ok(false);
        }
        let raw = next
            .to_json_string()
            .map_err(crate::jsonl::exact_json::projection_error)?;
        let Ok(next) = serde_json::from_str(&raw) else {
            return Ok(false);
        };
        let owner = session_id.to_owned();
        let applied = {
            let _guard = self.lock.lock().await;
            let (path, Some(durable)) = self.admitted_metadata_target(session_id, target) else {
                return Ok(false);
            };
            tokio::task::spawn_blocking(move || {
                durable.with_transaction(|tx| {
                    publish(tx, &durable, &path, |bytes| {
                        insert_timed_receipt(bytes, &owner, next, response_complete)
                    })
                })
            })
            .await
            .map_err(|e| FsError::Io(e.to_string()))??
        };
        drop(state);
        if applied {
            self.maybe_re_append_metadata().await;
        }
        Ok(applied)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use lingxi_core::types::SessionId;
    use std::sync::Arc;

    const SID: &str = "11111111-2222-4333-8444-555555555555";

    fn exchange() -> (Vec<Value>, Value) {
        let invocation =
            json!({"type":"tool_use","id":"call-1","name":"Read","input":{"file_path":"one"}});
        let tool = json!({"role":"assistant","content":[invocation]});
        let denied = json!({"role":"user","content":[{"type":"tool_result","tool_use_id":"call-1","content":"access denied","is_error":true}]});
        let base = json!({"type":"api-request","sessionId":SID,"querySource":"repl_main_thread","shapeHash":"shape","id":"q1","keep":0,"tail":["seed"]});
        let call = json!({"type":"assistant","uuid":"call","sessionId":SID,"isSidechain":false,"requestRef":"q1","message":{"role":"assistant","content":[invocation],"stop_reason":"tool_use"}});
        let result = json!({"type":"user","sessionId":SID,"isSidechain":false,"parentUuid":"call","sourceToolAssistantUUID":"call","permissionDecision":{"decision":"reject","reasonType":"rule"},"message":denied});
        let next = json!({"type":"api-request","sessionId":SID,"id":"q2","shapeHash":"shape","querySource":"repl_main_thread","base":"q1","keep":1,"tail":[digest(tool).unwrap(),digest(denied).unwrap()]});
        (vec![base, call, result], next)
    }
    fn lines(rows: &[Value]) -> Vec<u8> {
        rows.iter()
            .flat_map(|row| format!("{row}\n").into_bytes())
            .collect()
    }
    #[test]
    fn sdk_request_keeps_foreign_or_interleaved_attachments_untouched() {
        let mut rows = vec![
            json!({"type":"user","uuid":"u","entrypoint":"sdk-cli","isSidechain":false,"sessionId":SID,"promptSource":"sdk"}),
            json!({"type":"attachment","uuid":"c","parentUuid":"u","entrypoint":"sdk-cli","isSidechain":false,"sessionId":SID,"attachment":{"type":"session_context"}}),
            json!({"type":"attachment","uuid":"d","parentUuid":"c","entrypoint":"sdk-cli","isSidechain":false,"sessionId":SID,"attachment":{"type":"date"}}),
        ];
        assert_eq!(
            sdk_attachment_offset(&lines(&rows), SID),
            Some(lines(&rows[..1]).len())
        );
        for (index, field) in [
            (0, "promptSource"),
            (1, "sessionId"),
            (2, "parentUuid"),
            (1, "entrypoint"),
        ] {
            let mut other = rows.clone();
            other[index][field] = "other".into();
            assert_eq!(sdk_attachment_offset(&lines(&other), SID), None);
        }
        rows.insert(1, json!({"type":"last-prompt","sessionId":SID}));
        assert_eq!(sdk_attachment_offset(&lines(&rows), SID), None);
    }

    #[test]
    fn creation_checkpoints_are_bound_to_their_prompt_and_exclude_updates() {
        let mut row = json!({"type":"file-history-snapshot","messageId":"a","snapshot":{"messageId":"a","trackedFileBackups":{}},"isSnapshotUpdate":false});
        assert_eq!(empty_checkpoint(&row), Some("a"));
        row["isSnapshotUpdate"] = true.into();
        assert_eq!(empty_checkpoint(&row), None);
        row["isSnapshotUpdate"] = false.into();
        row["snapshot"]["trackedFileBackups"]["x"] = true.into();
        assert_eq!(empty_checkpoint(&row), None);
    }

    #[test]
    fn initial_cli_headers_preserve_source_slices_and_reject_foreign_rows() {
        let fixed = json!({"type":"fixed-session-mode","sessionId":SID});
        let label = json!({"type":"ai-title","sessionId":SID,"aiTitle":"你好"});
        let mode = json!({"type":"mode","sessionId":SID});
        let permission = json!({"type":"permission-mode","sessionId":SID});
        let snapshot = |id: &str| json!({"type":"file-history-snapshot","messageId":id,"snapshot":{"messageId":id,"trackedFileBackups":{}},"isSnapshotUpdate":false});
        let prompt = json!({"type":"user","sessionId":SID,"promptSource":"typed","uuid":"new","parentUuid":null});
        let inherited =
            json!({"type":"user","uuid":"old","sessionId":SID,"forkedFrom":{"sessionId":"source"}});
        let mut fresh = vec![
            fixed.clone(),
            mode.clone(),
            permission.clone(),
            snapshot("new"),
            prompt.clone(),
            label.clone(),
        ];
        let ordered = ordered_header(&lines(&fresh), SID, false).unwrap();
        assert_eq!(
            ordered,
            lines(&[
                fixed.clone(),
                label.clone(),
                mode.clone(),
                permission.clone(),
                snapshot("new"),
                prompt.clone()
            ])
        );
        assert!(ordered_header(&ordered, SID, false).is_none());
        let mut late = fresh.clone();
        late.insert(
            5,
            json!({"type":"tools-used","tools":["Read"],"sessionId":SID}),
        );
        let late_output = ordered_header(&lines(&late), SID, false).unwrap();
        assert_eq!(late_output.len(), lines(&late).len());
        assert!(late_output.starts_with(&lines(&[
            fixed.clone(),
            mode.clone(),
            permission.clone(),
            label.clone()
        ])));
        assert!(ordered_header(&late_output, SID, false).is_none());
        fresh.push(json!({"type":"custom-title","sessionId":SID}));
        assert!(ordered_header(&lines(&fresh), SID, false).is_none());
        let mut fork = vec![
            fixed.clone(),
            snapshot("old"),
            inherited.clone(),
            label.clone(),
            mode.clone(),
            permission.clone(),
            snapshot("new"),
            prompt.clone(),
        ];
        assert_eq!(
            ordered_header(&lines(&fork), SID, true).unwrap(),
            lines(&[
                fixed,
                label,
                mode,
                permission,
                snapshot("old"),
                snapshot("new"),
                inherited,
                prompt
            ])
        );
        fork[2]["sessionId"] = "different".into();
        assert!(ordered_header(&lines(&fork), SID, true).is_none());
    }

    #[test]
    fn buffered_read_keeps_exact_message_bytes_and_full_hash_chain() {
        let (rows, next) = exchange();
        let output = insert_receipt(&lines(&rows), SID, next.clone()).unwrap();
        assert!(output.ends_with(&lines(&rows[1..])));
        let receipts: Vec<Value> = std::str::from_utf8(&output)
            .unwrap()
            .lines()
            .map(|s| serde_json::from_str(s).unwrap())
            .collect();
        assert_eq!(receipts.len(), 6);
        assert_eq!(receipts[0], rows[0]);
        assert_eq!(
            receipts[1]["message"]["content"],
            rows[1]["message"]["content"]
        );
        assert_eq!(receipts[2]["message"], rows[2]["message"]);
        assert_eq!(receipts[3]["keep"], 0);
        assert!(receipts[3].get("base").is_none());
        assert_eq!(
            receipts[3]["tail"],
            json!(["seed", next["tail"][0], next["tail"][1]])
        );
    }
    #[test]
    fn buffered_read_preserves_tool_inventory_with_the_owning_exchange() {
        let (mut rows, next) = exchange();
        rows.insert(
            1,
            json!({"type":"tools-used","sessionId":SID,"tools":["Bash","Read"]}),
        );
        let output = insert_receipt(&lines(&rows), SID, next.clone()).unwrap();
        assert!(output.ends_with(&lines(&rows[1..])));
        assert_eq!(output.iter().filter(|&&b| b == b'\n').count(), 7);
        rows[1]["sessionId"] = "other".into();
        assert!(insert_receipt(&lines(&rows), SID, next).is_none());
    }

    #[test]
    fn initial_discovery_only_precedes_a_verified_pending_prompt_batch() {
        let (mut rows, next) = exchange();
        let hash =
            digest(json!({"role":"user","content":[{"type":"text","text":"hello"}]})).unwrap();
        rows[0]["tail"] = json!([hash]);
        rows[1]["parentUuid"] = "context".into();
        let inventory = json!({"type":"tools-used","sessionId":SID,"tools":["Read"]});
        let mut batch = vec![
            json!({"type":"mode","sessionId":SID,"mode":"normal"}),
            json!({"type":"user","uuid":"prompt","parentUuid":null,"sessionId":SID,"isSidechain":false,"promptSource":"typed","permissionMode":"default","message":{"role":"user","content":"hello"}}),
            json!({"type":"attachment","uuid":"context","parentUuid":"prompt","sessionId":SID,"isSidechain":false}),
            json!({"type":"api-request-shape","sessionId":SID,"shapeHash":"shape"}),
            rows[0].clone(),
            inventory.clone(),
            rows[1].clone(),
            rows[2].clone(),
        ];
        let snapshot = json!({"type":"file-history-snapshot","messageId":"prompt","isSnapshotUpdate":false,"snapshot":{"messageId":"prompt","trackedFileBackups":{}}});
        let mut staged = batch.clone();
        staged.insert(1, snapshot.clone());
        for complete in [false, true] {
            let bytes = insert_timed_receipt(&lines(&staged), SID, next.clone(), complete).unwrap();
            let mut prefix = staged[..6].to_vec();
            prefix.insert(if complete { 1 } else { 2 }, inventory.clone());
            assert!(bytes.starts_with(&lines(&prefix)));
        }
        staged[1]["isSnapshotUpdate"] = true.into();
        let bytes = insert_timed_receipt(&lines(&staged), SID, next.clone(), true).unwrap();
        assert!(bytes.starts_with(&lines(&staged[..2])));
        let output = insert_receipt(&lines(&batch), SID, next.clone()).unwrap();
        let mut prefix = batch[..5].to_vec();
        prefix.insert(1, inventory);
        assert!(output.starts_with(&lines(&prefix)));
        assert!(output.ends_with(&lines(&rows[1..])));
        assert_eq!(
            output.iter().filter(|&&b| b == b'\n').count(),
            batch.len() + 3
        );
        for (index, field) in [
            (1, "/message/content"),
            (2, "/parentUuid"),
            (3, "/shapeHash"),
            (1, "/permissionMode"),
        ] {
            let mut changed = batch.clone();
            *changed[index].pointer_mut(field).unwrap() = "other".into();
            let written = insert_receipt(&lines(&changed), SID, next.clone()).unwrap();
            assert!(written.starts_with(&lines(&changed[..5])));
            assert!(written.ends_with(&lines(&changed[5..])));
        }
        batch[6]["serverClassifierRequest"] = "classified".into();
        assert!(insert_receipt(&lines(&batch), SID, next).is_none());
    }

    #[test]
    fn interleaved_changed_allowed_or_unrelated_read_never_reorders() {
        let (rows, next) = exchange();
        for (index, pointer, value) in [
            (0, "/id", json!("other")),
            (0, "/shapeHash", json!("other")),
            (1, "/message/content/0/name", json!("Write")),
            (1, "/requestRef", json!("q4")),
            (2, "/message/content/0/content", json!("changed")),
            (2, "/permissionDecision/decision", json!("allow")),
            (2, "/parentUuid", json!("another")),
            (2, "/sessionId", json!("another")),
        ] {
            let mut changed = rows.clone();
            *changed[index].pointer_mut(pointer).unwrap() = value;
            assert!(
                insert_receipt(&lines(&changed), SID, next.clone()).is_none(),
                "{pointer}"
            );
        }
        let mut changed = rows;
        changed.push(json!({"type":"mode","sessionId":SID,"mode":"normal"}));
        assert!(insert_receipt(&lines(&changed), SID, next).is_none());
    }

    #[tokio::test]
    async fn buffered_read_transfers_the_bound_file_and_allows_the_next_append() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let path = root.join(format!("{SID}.jsonl"));
        let state = root.join("state");
        std::fs::create_dir(&state).unwrap();
        let fs = Arc::new(platform_posix::fs::PosixFileSystem::new(root.clone()));
        let writer = JsonlWriter::new(path.clone(), fs);
        let durable = Arc::new(DurableTranscriptWriter::open(state).unwrap());
        let session = SessionId::parse_prefixed(SID).unwrap();
        writer
            .activate_session_target_with_durable_lock_and_authority(
                session,
                path.clone(),
                root.clone(),
                durable.clone(),
                None,
            )
            .unwrap();
        let (rows, next) = exchange();
        let shape = Utf16JsonProjection::plain(
            json!({"type":"api-request-shape","sessionId":SID,"shapeHash":"shape"}),
        );
        writer
            .append_cli_request(
                SID,
                &shape,
                &[],
                &Utf16JsonProjection::plain(rows[0].clone()),
            )
            .await
            .unwrap();
        for row in &rows[1..] {
            writer.append_side_record_for_test(row).await;
        }
        let (authority, before) =
            TranscriptFileAuthority::capture(root, path.file_name().unwrap().into()).unwrap();
        durable
            .bind_transcript_authority(&path, Some(authority))
            .unwrap();
        let expected = insert_receipt(&before, SID, next.clone()).unwrap();
        let record = Utf16JsonProjection::plain(next);
        assert!(writer
            .try_publish_buffered_read(SID, &record, true)
            .await
            .unwrap());
        assert!(!writer
            .try_publish_buffered_read(SID, &record, true)
            .await
            .unwrap());
        assert_eq!(
            durable
                .transcript_authority()
                .unwrap()
                .read_checked()
                .unwrap(),
            expected
        );
        writer
            .append_side_record_for_test(&json!({"type":"mode","sessionId":SID,"mode":"normal"}))
            .await;
        assert!(std::fs::read(path).unwrap().starts_with(&expected));
    }
}
