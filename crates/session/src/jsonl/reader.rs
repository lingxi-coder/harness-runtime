//! JSONL reader — full parse + lite head-only metadata.
//!
//! Lite read mirrors `claude-code/src/utils/sessionStoragePortable.ts:215-282`
//! (`readSessionLite` head path) — we only need the head because the fields
//! we extract (`sessionId`, `cwd`, `type`) live on line 1.

use crate::jsonl::exact_json::{Utf16Overrides, PRIVATE_UTF16_KEY};
use crate::jsonl::schema::{JsonlMessage, MessageRead};
use lingxi_core::host::{FileSystem, FsError};
use lingxi_core::types::utf16_json::Utf16JsonProjection;
use serde_json::Value;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use thiserror::Error;

/// A manual Plan selection belongs only to the named foreground session.
/// Ignore malformed records and never derive workflow state from permissionMode.
#[must_use]
pub fn plan_workflow_marker(row: &Utf16JsonProjection, session_id: uuid::Uuid) -> Option<bool> {
    if row.string_at("/type") != Some("plan-workflow")
        || uuid::Uuid::parse_str(row.string_at("/sessionId")?).ok()? != session_id
        || row
            .at_pointer("/isSidechain")
            .is_some_and(|flag| flag.as_bool() != Some(false))
    {
        return None;
    }
    row.at_pointer("/planActive")?.as_bool()
}

/// Quickly rule out a row without any of the requested ASCII record names.
/// A positive match still requires the exact JSON parser and field checks.
#[must_use]
pub fn may_contain_record_kind(line: &str, kinds: &[&str]) -> bool {
    let bytes = line.as_bytes();
    // A JSON Unicode escape can spell any letter in a record name.
    if memchr::memmem::find(bytes, br"\u").is_some() {
        return true;
    }
    let mut quotes = memchr::memchr_iter(b'"', bytes);
    let Some(mut start) = quotes.next() else {
        return false;
    };
    for end in quotes {
        // Check adjacent quotes even when one occurs inside an escaped string.
        // This can admit extra candidates but cannot hide a literal name.
        if kinds.contains(&&line[start + 1..end]) {
            return true;
        }
        start = end;
    }
    false
}

// Transcript filenames and session IDs are UUIDs whose letter case is not
// significant. Keep non-UUID keys unchanged for the reader's general callers.
fn session_metadata_key(value: &str) -> String {
    uuid::Uuid::parse_str(value).map_or_else(|_| value.to_owned(), |id| id.to_string())
}

/// Remove Native message, attachment, tool-result, and MCP metadata members before the
/// remaining row enters the typed-metadata parser. These arbitrary payloads go
/// directly into the flat UTF-16 carrier, so deep ToolUse input and exact
/// tool-result strings never enter recursive `Value` trees.
fn split_native_payloads(
    input: &str,
) -> Result<
    (
        String,
        Option<Utf16JsonProjection>,
        Option<Utf16JsonProjection>,
        Option<Utf16JsonProjection>,
        Option<Utf16JsonProjection>,
    ),
    &'static str,
> {
    let bytes = input.as_bytes();
    let mut cursor = skip_json_whitespace(bytes, 0);
    if bytes.get(cursor) != Some(&b'{') {
        return Ok((input.to_owned(), None, None, None, None));
    }
    cursor += 1;
    let mut members = Vec::<(Vec<u16>, std::ops::Range<usize>, std::ops::Range<usize>)>::new();

    loop {
        cursor = skip_json_whitespace(bytes, cursor);
        if bytes.get(cursor) == Some(&b'}') {
            cursor += 1;
            break;
        }

        let key_start = cursor;
        let key_end = scan_json_string(bytes, key_start)?;
        let key_units = Utf16JsonProjection::parse(&input[key_start..key_end])
            .map_err(|_| "invalid JSON object key")?
            .string_units("")
            .ok_or("invalid JSON object key")?;
        cursor = skip_json_whitespace(bytes, key_end);
        if bytes.get(cursor) != Some(&b':') {
            return Err("expected JSON object colon");
        }
        cursor = skip_json_whitespace(bytes, cursor + 1);
        let value_start = cursor;
        let value_end = scan_json_value(bytes, value_start)?;
        members.push((key_units, key_start..key_end, value_start..value_end));

        cursor = skip_json_whitespace(bytes, value_end);
        match bytes.get(cursor) {
            Some(b',') => cursor += 1,
            Some(b'}') => {
                cursor += 1;
                break;
            }
            _ => return Err("expected JSON object comma or close"),
        }
    }

    if skip_json_whitespace(bytes, cursor) != bytes.len() {
        return Err("trailing characters after JSON object");
    }

    let type_key = b"type".iter().copied().map(u16::from).collect::<Vec<_>>();
    let row_type = members
        .iter()
        .rev()
        .find(|(key, _, _)| key == &type_key)
        .and_then(|(_, _, value)| Utf16JsonProjection::parse(&input[value.clone()]).ok())
        .and_then(|value| value.string_at("").map(str::to_owned))
        .unwrap_or_default();
    if !is_transcript_message_type(&row_type) {
        return Ok((input.to_owned(), None, None, None, None));
    }

    let message_key = b"message"
        .iter()
        .copied()
        .map(u16::from)
        .collect::<Vec<_>>();
    let attachment_key = b"attachment"
        .iter()
        .copied()
        .map(u16::from)
        .collect::<Vec<_>>();
    let tool_use_result_key = b"toolUseResult"
        .iter()
        .copied()
        .map(u16::from)
        .collect::<Vec<_>>();
    let mcp_meta_key = b"mcpMeta"
        .iter()
        .copied()
        .map(u16::from)
        .collect::<Vec<_>>();
    let mut message = None;
    let mut attachment = None;
    let mut tool_use_result = None;
    let mut mcp_meta = None;
    let mut kept = Vec::new();
    for (key, key_range, value_range) in members {
        if key == message_key
            || key == attachment_key
            || key == tool_use_result_key
            || key == mcp_meta_key
        {
            let raw = &input[value_range];
            let projection = Utf16JsonProjection::parse(raw).map_err(|_| {
                if key == message_key {
                    "invalid JSON message value"
                } else if key == attachment_key {
                    "invalid JSON attachment value"
                } else if key == tool_use_result_key {
                    "invalid JSON tool result value"
                } else {
                    "invalid JSON MCP metadata value"
                }
            })?;
            if key == message_key {
                message = Some(projection);
            } else if key == attachment_key {
                attachment = Some(projection);
            } else if key == tool_use_result_key {
                tool_use_result = Some(projection);
            } else {
                mcp_meta = Some(projection);
            }
        } else {
            kept.push(format!("{}:{}", &input[key_range], &input[value_range]));
        }
    }
    Ok((
        format!("{{{}}}", kept.join(",")),
        message,
        attachment,
        tool_use_result,
        mcp_meta,
    ))
}

fn skip_json_whitespace(bytes: &[u8], mut cursor: usize) -> usize {
    while bytes
        .get(cursor)
        .is_some_and(|byte| matches!(byte, b' ' | b'\n' | b'\r' | b'\t'))
    {
        cursor += 1;
    }
    cursor
}

fn scan_json_string(bytes: &[u8], start: usize) -> Result<usize, &'static str> {
    if bytes.get(start) != Some(&b'"') {
        return Err("expected JSON string");
    }
    let mut cursor = start + 1;
    while let Some(byte) = bytes.get(cursor).copied() {
        match byte {
            b'"' => return Ok(cursor + 1),
            b'\\' => cursor = cursor.checked_add(2).ok_or("JSON string offset overflow")?,
            0..=0x1f => return Err("unescaped control byte in JSON string"),
            _ => cursor += 1,
        }
    }
    Err("unterminated JSON string")
}

fn scan_json_value(bytes: &[u8], start: usize) -> Result<usize, &'static str> {
    let Some(first) = bytes.get(start).copied() else {
        return Err("missing JSON value");
    };
    if first == b'"' {
        return scan_json_string(bytes, start);
    }
    if !matches!(first, b'{' | b'[') {
        let mut cursor = start;
        while bytes
            .get(cursor)
            .is_some_and(|byte| !matches!(byte, b',' | b']' | b'}' | b' ' | b'\n' | b'\r' | b'\t'))
        {
            cursor += 1;
        }
        return (cursor > start)
            .then_some(cursor)
            .ok_or("missing JSON scalar");
    }

    let mut closers = vec![if first == b'{' { b'}' } else { b']' }];
    let mut cursor = start + 1;
    while let Some(byte) = bytes.get(cursor).copied() {
        match byte {
            b'"' => cursor = scan_json_string(bytes, cursor)?,
            b'{' => {
                closers.push(b'}');
                cursor += 1;
            }
            b'[' => {
                closers.push(b']');
                cursor += 1;
            }
            b'}' | b']' => {
                if closers.pop() != Some(byte) {
                    return Err("mismatched JSON container close");
                }
                cursor += 1;
                if closers.is_empty() {
                    return Ok(cursor);
                }
            }
            _ => cursor += 1,
        }
    }
    Err("unterminated JSON container")
}

/// A line whose outer `type` admits it into the conversation chain — 1:1 with
/// `claude-code/src/utils/sessionStorage.ts:139` `isTranscriptMessage`. These
/// are the ONLY line types fully parsed into [`JsonlMessage`] and joined to the
/// parent-uuid graph; every other `type` is metadata (Tier-1 side-map) or
/// ignored (Tier-2 / unknown).
#[must_use]
pub fn is_transcript_message_type(ty: &str) -> bool {
    matches!(ty, "user" | "assistant" | "attachment" | "system")
}

/// Build the existing process-local pointer index from a flat row. The row's
/// projections already retain the exact units; this index serves callers that
/// still need a stable pointer lookup and is never the source of truth for
/// JSONL serialization.
fn collect_utf16_overrides(projection: &Utf16JsonProjection) -> (Utf16Overrides, bool) {
    let Some(root) = projection.at_pointer("") else {
        return (Utf16Overrides::new(), false);
    };
    let private_key = PRIVATE_UTF16_KEY.encode_utf16().collect::<Vec<_>>();
    let mut overrides = Utf16Overrides::new();
    let mut has_non_scalar_key = false;
    // Keep one segment per visited edge. Copying the complete pointer into
    // every pending child makes a narrow, deeply nested row quadratic even
    // when it contains no strings that need the legacy override index.
    let mut paths: Vec<(Option<usize>, String)> = Vec::new();
    let mut pending = vec![(root, None::<usize>)];
    while let Some((value, path)) = pending.pop() {
        if let Some(units) = value.code_units() {
            if String::from_utf16(units).is_err() {
                let mut segments = Vec::new();
                let mut cursor = path;
                let mut length = 0;
                while let Some(index) = cursor {
                    let (parent, segment) = &paths[index];
                    length += 1 + segment.len();
                    segments.push(segment.as_str());
                    cursor = *parent;
                }
                let mut pointer = String::with_capacity(length);
                for segment in segments.into_iter().rev() {
                    pointer.push('/');
                    pointer.push_str(segment);
                }
                overrides.insert(pointer, units.to_vec());
            }
            continue;
        }
        if let Some(length) = value.array_len() {
            for index in (0..length).rev() {
                if let Some(child) = value.get_index(index) {
                    let child_path = paths.len();
                    paths.push((path, index.to_string()));
                    pending.push((child, Some(child_path)));
                }
            }
            continue;
        }
        if let Some(entries) = value.object_entries() {
            for entry in entries.into_iter().rev() {
                if path.is_none() && entry.code_units == private_key {
                    continue;
                }
                let Ok(key) = String::from_utf16(entry.code_units) else {
                    // The flat projection remains authoritative for this path;
                    // the legacy pointer side index cannot represent a key
                    // containing an unpaired surrogate in Rust `String`.
                    has_non_scalar_key = true;
                    continue;
                };
                let escaped = key.replace('~', "~0").replace('/', "~1");
                let child_path = paths.len();
                paths.push((path, escaped));
                pending.push((entry.value, Some(child_path)));
            }
        }
    }
    (overrides, has_non_scalar_key)
}

/// Parse Claude Code's pull-request selector representation.
///
/// This mirrors JavaScript `parseInt(raw, 10)` for positive leading numeric
/// input, then accepts GitHub, Bitbucket and GitLab PR URL forms. Keeping the
/// parser in the session layer lets both CLI filtering and legacy transcript
/// recovery use exactly the same semantics.
#[must_use]
pub fn parse_pr_number(raw: &str) -> Option<u64> {
    let trimmed = raw.trim_start();
    let (negative, digits_part) = match trimmed.strip_prefix('-') {
        Some(rest) => (true, rest),
        None => (false, trimmed.strip_prefix('+').unwrap_or(trimmed)),
    };
    let digits: String = digits_part
        .chars()
        .take_while(char::is_ascii_digit)
        .collect();
    if !digits.is_empty() && !negative {
        if let Ok(number) = digits.parse::<u64>() {
            if number > 0 {
                return Some(number);
            }
        }
    }

    for marker in ["/pull/", "/pull-requests/", "/-/merge_requests/"] {
        let Some(index) = raw.find(marker) else {
            continue;
        };
        let prefix = &raw[..index];
        let prefix = prefix
            .strip_prefix("https://")
            .or_else(|| prefix.strip_prefix("http://"))
            .unwrap_or(prefix);
        if !prefix.contains('/') || prefix.contains(char::is_whitespace) {
            continue;
        }
        let digits: String = raw[index + marker.len()..]
            .chars()
            .take_while(char::is_ascii_digit)
            .collect();
        if let Ok(number) = digits.parse::<u64>() {
            if number > 0 {
                return Some(number);
            }
        }
    }
    None
}

/// Two-phase tolerant load of a session JSONL — the structural equivalent of
/// `claude-code`'s `loadTranscriptFile` (`sessionStorage.ts:3472`): chain
/// participants are parsed into [`JsonlMessage`] and indexed by uuid; Tier-1
/// metadata (summary / custom-title / ai-title / last-prompt + feature side-maps)
/// is stashed into side-maps keyed by the uuid the reader cares about; everything
/// else (Tier-2 + unknown + malformed) is skipped without error.
///
/// **Side-map inventory vs binary `Yle` function:**
///
/// | Map | Status | Binary type string |
/// |-----|--------|--------------------|
/// | `summaries` | ✅ implemented | `"summary"` |
/// | `custom_titles` | ✅ implemented | `"custom-title"` |
/// | `ai_titles` | ✅ implemented | `"ai-title"` |
/// | `last_prompt` | ✅ implemented (gap #1 fix) | `"last-prompt"` |
/// | `tags` | ✅ implemented (gap #5) | `"tag"` |
/// | `agent_names` | ✅ implemented (gap #5) | `"agent-name"` |
/// | `agent_settings` | ✅ implemented (gap #5) | `"agent-setting"` |
/// | `modes` | ✅ implemented (gap #5) | `"mode"` |
/// | `permission_modes` | ✅ implemented (gap #5) | `"permission-mode"` |
/// | `worktree_states` | ✅ implemented (gap #5) | `"worktree-state"` |
/// | `prNumbers/prUrls/prRepositories` | ✅ implemented | `"pr-link"` |
/// | `bridgeSessionIds/bridgeLastSeqs/bridgeDialogKindsBySession` | ⏭ deferred — bridge subsystem absent | `"bridge-session"` |
/// | `contextCollapseCommits/contextCollapseSnapshot` | ✅ cold-load/reset routing implemented; runtime producer/consumer is still feature-gated and tracked separately | `"marble-origami-*"` |
/// | `attributionSnapshots` | ⏭ deferred — attribution subsystem absent | `"attribution-snapshot"` |
/// | `forkContextRefs` | ⏭ deferred — fork-context subsystem absent | `"fork-context-ref"` |
/// | `contentReplacements/agentContentReplacements` | ✅ cold-load routing implemented; session replacements are carried into `/branch` | `"content-replacement"` |
/// | `isolationLatches` | ⏭ deferred — isolation/worktree out-of-process-scope | `"isolation-latch"` |
/// | `atisLatch` | ✅ cold-load / re-append / `/branch` carry implemented; live Anthropic response producer remains transport-owned | `"atis-latch"` |
/// | `fileHistorySnapshots` | ⏭ deferred — file-history-snapshot subsystem absent | `"file-history-snapshot"` |
/// | `agentColors` | ⏭ already handled by `agent_color.rs` (confirmed correct C6) | `"agent-color"` |
///
/// **`atis-latch` (SC-11, new in 2.1.238 — 15 hits there, 0 in 2.1.220).**
/// Upstream writes it mid-chain from `insertMessageChain` (@296794049) and
/// from `planReAppendSessionMetadata` (@296782335, between `isolation-latch`
/// and `worktree-state`), reading it back here and in the fork loader with a
/// `/^[\x21-\x7e]*$/` validator. Its VALUE has no derivation in the port: it
/// is `TCe()` (@281057624) = `conversationAtisLatch`, an opaque server-supplied
/// token captured off an Anthropic API response, latched per conversation and
/// echoed as a request header (@286976717). The session layer preserves a
/// valid foreign/current latch even though the live response producer belongs
/// to the Anthropic transport, preventing resume, re-append, and fork from
/// silently discarding it.
#[derive(Debug, Clone, Default)]
pub struct LoadedTranscript {
    /// Number of non-empty lines dropped because they were malformed JSON or
    /// claimed to be transcript messages but failed schema validation. The
    /// tolerant reader still returns every recoverable line; catalog callers
    /// use this only to distinguish an entirely corrupt file from a genuinely
    /// empty or metadata-only transcript.
    pub malformed_line_count: usize,
    /// Chain-participant lines (`user`/`assistant`/`attachment`/`system`) in
    /// FILE ORDER. This is what [`JsonlReader::read_all`] returns and what the
    /// golden round-trip / append-chain tests rely on.
    pub messages_in_order: Vec<JsonlMessage>,
    /// The same chain participants indexed by their `uuid` — the input to the
    /// branch-aware DAG walk ([`crate::jsonl::loader::build_conversation_chain`]).
    /// Last-write-wins on a duplicate uuid, mirroring TS `messages.set(uuid, …)`.
    message_indices: HashMap<String, usize>,
    /// UUID-map mutations are isolated from the original physical rows.
    message_overrides: HashMap<String, JsonlMessage>,
    /// Exact string leaves from native escaped UTF-16, indexed by transcript
    /// UUID. The corresponding message retains the same private data through
    /// loader clones; neither carrier is emitted as a native JSON field.
    pub utf16_by_uuid: HashMap<String, Utf16Overrides>,
    /// `summary` entries keyed by their `leafUuid` (`sessionStorage.ts` routing
    /// loop: `summaries.set(entry.leafUuid, entry.summary)`). Lets the picker
    /// link a session's stored summary to its chain tip.
    pub summaries: HashMap<String, String>,
    /// `custom-title` entries keyed by `sessionId`
    /// (`customTitles.set(entry.sessionId, entry.customTitle)`).
    pub custom_titles: HashMap<String, String>,
    /// Session ids whose latest `custom-title` record is the versioned mobile
    /// empty-session anchor. The value is tracked separately from
    /// `custom_titles` because an unmarked later rename must revoke the
    /// anchor, matching last-write-wins metadata semantics.
    pub mobile_empty_sessions: std::collections::HashSet<String>,
    /// `ai-title` entries keyed by `sessionId` (`saveAiGeneratedTitle` writes
    /// `{type:"ai-title", sessionId, aiTitle}`; readers prefer `custom-title`
    /// over `ai-title`, `sessionStorage.ts:2644-2646`).
    pub ai_titles: HashMap<String, String>,
    /// Pull-request number keyed by `sessionId` from the latest `pr-link`
    /// metadata entry. Used by `--from-pr` resume filtering.
    pub pr_numbers: HashMap<String, u64>,
    /// Pull-request URL keyed by `sessionId` (preserved for picker consumers).
    pub pr_urls: HashMap<String, String>,
    /// Pull-request repository identifier keyed by `sessionId`.
    pub pr_repositories: HashMap<String, String>,

    /// Latest non-empty `last-prompt.leafUuid`, cleared by an explicit empty
    /// checkpoint or a compact boundary. Ordinary checkpoints are eligible for
    /// batch-aware continuation recovery (Claude Code 2.1.286 `jln` / `yan`).
    pub last_prompt_leaf_uuid: Option<String>,
    /// Active explicit checkpoint, accumulated for the same leaf UUID and
    /// cleared when a subsequent main-thread transcript row is admitted.
    pub last_prompt_explicit: bool,
    /// An explicit checkpoint keeps its branch boundary after later rows arrive.
    /// Unlike `last_prompt_explicit`, this flag is not cleared by a new message.
    pub last_prompt_was_explicit: bool,
    /// Whether any `last-prompt` record supplied a `leafUuid` field.
    pub last_prompt_seen: bool,
    /// Explicit `leafUuid:null` marks an intentionally cleared conversation.
    pub cleared_to_empty: bool,
    /// Last admitted main-thread row in write order, excluding fork briefings.
    pub last_transcript_uuid: Option<String>,

    // ── Gap #5 fix: feature side-maps present in LingXi ─────────────────────
    /// `tag` entries: keyed by `sessionId`, LAST-WRITE-WINS single value.
    /// Binary 2.1.215: `if(J.type==="tag"&&J.sessionId) a.set(J.sessionId, J.tag)`
    /// — the map stores the LATEST tag per session (an earlier build's `Yle`
    /// accumulated `[...(prev??[]), tag]`; CC has since switched to `.set` single
    /// value, so a re-tag overwrites rather than appends).
    pub tags: HashMap<String, String>,
    /// `agent-name` entries: keyed by `sessionId` → agent display name.
    /// Binary `Yle`: `agentNames.set(N.sessionId, N.agentName)`.
    pub agent_names: HashMap<String, String>,
    /// `agent-setting` entries: keyed by `sessionId` → the inner setting payload.
    /// Binary `Yle`: `agentSettings.set(N.sessionId, N.agentSetting)`.
    pub agent_settings: HashMap<String, Value>,
    /// LingXi compatibility extension: immutable, versioned resolved-agent
    /// snapshots keyed by session id. Older Claude-compatible records omit it.
    pub agent_snapshots: HashMap<String, Value>,
    /// `mode` entries: keyed by `sessionId` → mode string, last-write-wins.
    /// Binary `Yle`: `modes.set(N.sessionId, N.mode)`.
    pub modes: HashMap<String, String>,
    /// `permission-mode` entries: keyed by `sessionId` → permission-mode string,
    /// last-write-wins. Binary `Yle`: `permissionModes.set(N.sessionId, N.permissionMode)`.
    pub permission_modes: HashMap<String, String>,
    /// `worktree-state` entries: keyed by `sessionId` → the inner
    /// `worktreeSession` JSON value (an object for an active worktree, or `null`
    /// after `ExitWorktree` clears it). Binary (2.1.212 `Yle`):
    /// `worktreeStates.set(N.sessionId, N.worktreeSession)`. Read back on
    /// `--continue`/`--resume` by [`crate::jsonl::loader::read_worktree_state`] to
    /// rehydrate the session's active worktree so `ExitWorktree` operates instead
    /// of no-oping ("No-op: there is no active EnterWorktree session to exit").
    pub worktree_states: HashMap<String, Value>,
    /// Flattened session-level `content-replacement` entries keyed by `sessionId`.
    /// Each new line appends its `replacements` array onto the accumulated tail.
    pub content_replacements: HashMap<String, Vec<Utf16JsonProjection>>,
    /// Flattened agent-level `content-replacement` entries keyed by `agentId`.
    /// Each new line appends its `replacements` array onto the accumulated tail.
    pub agent_content_replacements: HashMap<String, Vec<Utf16JsonProjection>>,
    /// Latest non-empty `relocatedCwd` per session, used by `/branch` and
    /// resume-time cwd recovery. Empty writes do not clear the previous value.
    pub relocated_cwds: HashMap<String, String>,
    /// Original cwd recorded atomically by a mobile empty-session anchor.
    pub mobile_empty_session_cwds: HashMap<String, String>,
    /// Whether the transcript contains any `history-suppression` record.
    /// A transcript file belongs to one session, matching `createFork`'s
    /// source scan, which deliberately does not filter this record by id.
    pub session_history_suppressed: bool,
    /// Latest validated `atis-latch` per session. The oracle accepts only
    /// ASCII bytes in `[0x21, 0x7e]`; the `*` quantifier also accepts empty.
    pub atis_latches: HashMap<String, String>,
    /// `marble-origami-commit` entries in source order, cleared by a later
    /// `marble-origami-reset` or compact boundary.
    pub context_collapse_commits: Vec<Value>,
    /// Latest `marble-origami-snapshot`, cleared by a later
    /// `marble-origami-reset` or compact boundary.
    pub context_collapse_snapshot: Option<Value>,
}

impl LoadedTranscript {
    /// Append one physical row, retaining the last value for a duplicate UUID.
    pub fn push_message(&mut self, message: JsonlMessage) {
        self.message_overrides.remove(&message.uuid);
        self.message_indices
            .insert(message.uuid.clone(), self.messages_in_order.len());
        self.messages_in_order.push(message);
    }

    /// Resolve the last physical row carrying this UUID without copying it.
    #[must_use]
    pub fn message(&self, uuid: &str) -> Option<&JsonlMessage> {
        if let Some(message) = self.message_overrides.get(uuid) {
            return Some(message);
        }
        self.message_position(uuid)
            .and_then(|index| self.messages_in_order.get(index))
    }

    /// File-order position of the last row with this UUID, including duplicates.
    pub(super) fn message_position(&self, uuid: &str) -> Option<usize> {
        self.message_indices.get(uuid).copied()
    }

    /// Copy the UUID view on its first mutation, preserving physical source rows.
    pub fn message_mut(&mut self, uuid: &str) -> Option<&mut JsonlMessage> {
        if !self.message_overrides.contains_key(uuid) {
            let index = *self.message_indices.get(uuid)?;
            let message = self.messages_in_order.get(index)?.clone();
            self.message_overrides.insert(uuid.to_owned(), message);
        }
        self.message_overrides.get_mut(uuid)
    }

    #[must_use]
    pub fn contains_message(&self, uuid: &str) -> bool {
        self.message(uuid).is_some()
    }

    #[must_use]
    pub fn message_count(&self) -> usize {
        self.message_indices.len()
    }

    /// Rebuild lookup positions after a caller structurally edits physical rows.
    pub fn reindex_messages(&mut self) {
        self.message_indices.clear();
        self.message_overrides.clear();
        for (index, message) in self.messages_in_order.iter().enumerate() {
            self.message_indices.insert(message.uuid.clone(), index);
        }
    }

    pub(crate) fn messages_by_uuid(&self) -> MessageIndex<'_> {
        MessageIndex {
            transcript: self,
            allowed: None,
        }
    }
}

/// Borrowed UUID view. Recovery filters retain keys, never owned payload copies.
pub(crate) struct MessageIndex<'a> {
    transcript: &'a LoadedTranscript,
    allowed: Option<std::collections::HashSet<&'a str>>,
}

impl<'a> MessageIndex<'a> {
    pub(crate) fn get(&self, uuid: &str) -> Option<&'a JsonlMessage> {
        if self.allowed.as_ref().is_some_and(|ids| !ids.contains(uuid)) {
            return None;
        }
        self.transcript.message(uuid)
    }

    pub(crate) fn contains_key(&self, uuid: &str) -> bool {
        self.get(uuid).is_some()
    }

    pub(crate) fn len(&self) -> usize {
        self.allowed.as_ref().map_or(
            self.transcript.message_count(),
            std::collections::HashSet::len,
        )
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub(crate) fn iter(&self) -> impl Iterator<Item = (&'a String, &'a JsonlMessage)> + '_ {
        self.transcript
            .message_indices
            .keys()
            .filter_map(|uuid| self.get(uuid).map(|row| (uuid, row)))
    }

    pub(crate) fn values(&self) -> impl Iterator<Item = &'a JsonlMessage> + '_ {
        self.iter().map(|(_, row)| row)
    }

    pub(crate) fn filtered(&self, mut keep: impl FnMut(&str, &JsonlMessage) -> bool) -> Self {
        Self {
            transcript: self.transcript,
            allowed: Some(
                self.iter()
                    .filter_map(|(uuid, row)| keep(uuid, row).then_some(uuid.as_str()))
                    .collect(),
            ),
        }
    }
}

/// Failure modes for [`JsonlReader`].
#[derive(Debug, Error)]
pub enum ReaderError {
    /// Underlying filesystem error.
    #[error(transparent)]
    Fs(#[from] FsError),
    /// First line didn't contain a required metadata field.
    #[error("lite read: missing field {0}")]
    LiteMissing(&'static str),
}

/// Lite metadata from the fixed header and first row carrying a workspace.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionMetadata {
    /// `sessionId` from the first line's outer object.
    pub session_id: String,
    /// `cwd` from the first transcript or empty-session anchor row.
    pub cwd: String,
    /// `type` from that workspace-bearing row (e.g. `"user"`).
    pub first_type: String,
}

/// Reader for one session's `<uuid>.jsonl`.
pub struct JsonlReader {
    path: PathBuf,
    fs: Arc<dyn FileSystem>,
}

impl JsonlReader {
    /// Construct a reader. No I/O until `read_all`/`read_lite` is called.
    #[must_use]
    pub fn new(path: PathBuf, fs: Arc<dyn FileSystem>) -> Self {
        Self { path, fs }
    }

    /// Path on disk.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Read every line and return the chain-participant lines
    /// (`user`/`assistant`/`attachment`/`system`) in FILE ORDER.
    ///
    /// TOLERANT (BLOCKING gap fix): a real `claude-code` transcript interleaves
    /// non-message line `type`s (`summary`, `file-history-snapshot`, `mode`,
    /// `permission-mode`, `last-prompt`, `queue-operation`, `ai-title`, …) and
    /// can contain truncated / malformed lines from a crash mid-write. The old
    /// `read_all` hard-errored on the FIRST such line. We now mirror
    /// `claude-code`'s two-phase load (`parseJSONL` skips malformed lines,
    /// `json.ts:155`; `isTranscriptMessage` selects chain participants,
    /// `sessionStorage.ts:139`): parse each line as a `Value`, skip on parse
    /// error, and keep only lines whose outer `type` is a transcript message.
    /// Metadata + unknown + malformed lines are dropped here — use
    /// [`Self::read_routed`] when the side-maps (summaries / titles) are needed.
    ///
    /// Content errors are skipped; this method fails only when reading the
    /// file produces an underlying [`FsError`].
    pub async fn read_all(&self) -> Result<Vec<JsonlMessage>, ReaderError> {
        Ok(self.read_routed().await?.messages_in_order)
    }

    /// Full two-phase tolerant load — see [`LoadedTranscript`]. Returns the
    /// chain participants (file-order + by-uuid index) AND the Tier-1 metadata
    /// side-maps (`summary` → `leafUuid`, `custom-title`/`ai-title` →
    /// `sessionId`). Tier-2 / unknown line types and malformed lines are
    /// silently skipped, NEVER errored — faithful to `loadTranscriptFile`.
    pub async fn read_routed(&self) -> Result<LoadedTranscript, ReaderError> {
        let path_str = self.path.to_str().expect("UTF-8 path");
        let content = self.fs.read_file(path_str, None, None).await?.content;
        Ok(route_lines(&content))
    }

    /// Read the fixed header and first workspace-bearing row within the bounded
    /// head window. Full resume must still validate the complete transcript.
    pub async fn read_lite(&self) -> Result<SessionMetadata, ReaderError> {
        let path_str = self.path.to_str().expect("UTF-8 path");
        // Native message rows put cwd/sessionId after the message body. Grow
        // the prefix for a large first body, with a hard cap on catalog I/O.
        const MAX_LITE_BYTES: usize = 16 * 1024 * 1024;
        let mut budget = super::LITE_READ_BUF_SIZE;
        loop {
            let read = self.fs.read_file_prefix(path_str, budget).await?;
            let mut lines = read.content.lines();
            let header = lines.next().unwrap_or("");
            let session_id = extract_json_string_field(header, "sessionId")
                .ok_or(ReaderError::LiteMissing("sessionId"))?;
            super::JsonlWriter::fixed_session_mode_from_source(header, &session_id)
                .map_err(|_| ReaderError::LiteMissing("fixed session mode"))?;
            let found = lines
                .filter_map(|line| {
                    let row = Utf16JsonProjection::parse(line).ok()?;
                    if row.string_at("/sessionId") != Some(session_id.as_str()) {
                        return None;
                    }
                    let ty = row.string_at("/type")?;
                    if !is_transcript_message_type(ty)
                        && !matches!(ty, "custom-title" | "draft-anchor")
                    {
                        return None;
                    }
                    Some((row.string_at("/cwd")?.to_owned(), ty.to_owned()))
                })
                .next();
            if let Some((cwd, first_type)) = found {
                return Ok(SessionMetadata {
                    session_id,
                    cwd,
                    first_type,
                });
            }
            if !read.truncated || budget >= MAX_LITE_BYTES {
                return Err(ReaderError::LiteMissing("cwd"));
            }
            budget = budget.saturating_mul(2).min(MAX_LITE_BYTES);
        }
    }
}

fn source_array_items(
    source: &Utf16JsonProjection,
    pointer: &str,
) -> Option<Vec<Utf16JsonProjection>> {
    let array = source.subprojection(pointer).ok()?;
    let length = array.at_pointer("")?.array_len()?;
    let mut items = Vec::with_capacity(length);
    for index in 0..length {
        items.push(array.subprojection(&format!("/{index}")).ok()?);
    }
    Some(items)
}

/// Route every non-empty line of a JSONL transcript into a [`LoadedTranscript`]
/// — the pure core of [`JsonlReader::read_routed`] (kept free-standing so it can
/// be unit-tested without a `FileSystem`). Two-phase, byte-for-byte faithful to
/// `claude-code`'s `loadTranscriptFile` routing loop (`sessionStorage.ts:3472`):
///
/// 1. Parse the line as `serde_json::Value`. On parse error → `continue` (skip
///    malformed; mirrors `parseJSONL`'s `try/catch`, `json.ts:155`). NEVER error.
/// 2. Branch on `value["type"]`:
///    - transcript message (`user`/`assistant`/`attachment`/`system`,
///      [`is_transcript_message_type`]) → `from_value::<JsonlMessage>` into
///      `messages_in_order` + `by_uuid`. A `JsonlMessage` that fails to
///      deserialize (e.g. a non-string `uuid`) is skipped, not errored — pure
///      metadata lines are routed out FIRST by `type`, so a transcript-typed
///      line that still won't parse is genuinely corrupt and dropped.
///    - Tier-1 metadata (`summary`/`custom-title`/`ai-title`/`last-prompt` +
///      feature side-maps) → side-maps on [`LoadedTranscript`].
///    - Tier-2 + unknown (`file-history-snapshot`, `queue-operation`, …) → ignored.
///
/// Queue records are validated as UTF-16 JSON but do not contribute to replay.
#[must_use]
pub fn route_lines(content: &str) -> LoadedTranscript {
    route_line_seq(strip_transcript_bom(content).lines())
}

/// Strip a single file-leading BOM, as Native X5e's Buffer parser does before
/// processing lines. The ordinary per-row parser below separately applies
/// JavaScript String.trim(), which also handles FEFF at later row boundaries.
pub(crate) fn strip_transcript_bom(content: &str) -> &str {
    content.strip_prefix('\u{FEFF}').unwrap_or(content)
}

/// Native 2.1.295 JSONL fallback calls JavaScript String.trim() per row.
/// Rust str::trim() differs at U+FEFF and U+0085: ECMAScript trims FEFF but
/// preserves NEL. Keep row boundaries source-equivalent before JSON parsing.
fn trim_native_json_whitespace(value: &str) -> &str {
    value.trim_matches(|ch: char| {
        matches!(
            ch,
            '\u{0009}'
                | '\u{000A}'
                | '\u{000B}'
                | '\u{000C}'
                | '\u{000D}'
                | '\u{0020}'
                | '\u{00A0}'
                | '\u{1680}'
                | '\u{2028}'
                | '\u{2029}'
                | '\u{202F}'
                | '\u{205F}'
                | '\u{3000}'
                | '\u{FEFF}'
        ) || ('\u{2000}'..='\u{200A}').contains(&ch)
    })
}

/// [`route_lines`] over some of a transcript's lines: each line exactly as
/// [`str::lines`] yields it from the BOM-stripped body, in file order.
pub(crate) fn route_line_seq<'a>(lines: impl IntoIterator<Item = &'a str>) -> LoadedTranscript {
    route_observed_lines(lines, MessageRead::Replay, |_, _| {})
}

/// The catalog records source positions in this same pass. Message callbacks
/// correspond one-to-one with accepted physical rows, never malformed ones.
pub(super) fn route_observed_lines<'a>(
    lines: impl IntoIterator<Item = &'a str>,
    purpose: MessageRead,
    mut observe: impl FnMut(&'a str, &str),
) -> LoadedTranscript {
    let mut out = LoadedTranscript::default();
    for line in lines {
        let line = trim_native_json_whitespace(line);
        if line.is_empty() {
            continue;
        }
        // Validate and capture the whole row in the flat arena first. Native
        // message/attachment/tool payloads and every flattened extra stay out of
        // recursive `Value` deserialization.
        let Ok(mut row) = Utf16JsonProjection::parse(line) else {
            out.malformed_line_count += 1;
            continue;
        };
        // Reject a caller-supplied private carrier in the authoritative tree,
        // before constructing the display-only cache. Rebasing the whole display
        // mirror would turn source overflow numbers into null.
        if row.get_property(PRIVATE_UTF16_KEY).is_some() {
            row.remove_field(PRIVATE_UTF16_KEY)
                .expect("removing one private object property preserves source values");
        }
        let ty = row.string_at("/type").unwrap_or("");
        if is_transcript_message_type(ty) {
            let Ok(mut msg) = JsonlMessage::from_projection_for(&row, purpose) else {
                out.malformed_line_count += 1;
                continue;
            };
            // The message retains exact UTF-16 strings. Only replay needs the
            // separate pointer index used to serialize the original row.
            if purpose == MessageRead::Replay {
                // A lone surrogate in UTF-8 JSON must come from a \u escape.
                // Ordinary messages can skip walking the tree for the pointer index.
                let overrides = if line.contains(r"\u") {
                    collect_utf16_overrides(&row).0
                } else {
                    Utf16Overrides::new()
                };
                if overrides.is_empty() {
                    out.utf16_by_uuid.remove(&msg.uuid);
                } else {
                    crate::jsonl::exact_json::set_message_utf16_overrides(
                        &mut msg,
                        overrides.clone(),
                    );
                    out.utf16_by_uuid.insert(msg.uuid.clone(), overrides);
                }
            }
            let clears_context_collapse = msg.message_type == "system"
                && msg.extra.string_at("/subtype") == Some("compact_boundary");
            if !msg.is_sidechain
                && !(msg.message_type == "attachment"
                    && msg
                        .attachment_projection
                        .as_ref()
                        .and_then(|attachment| attachment.string_at("/type"))
                        == Some("fork_briefing"))
            {
                out.last_transcript_uuid = Some(msg.uuid.clone());
                out.last_prompt_explicit = false;
                out.cleared_to_empty = false;
            }
            if clears_context_collapse {
                out.last_prompt_leaf_uuid = None;
                out.last_prompt_explicit = false;
                out.last_prompt_was_explicit = false;
            }
            observe(line, ty);
            out.push_message(msg);
            if clears_context_collapse {
                out.context_collapse_commits.clear();
                out.context_collapse_snapshot = None;
            }
            continue;
        }

        observe(line, ty);
        // Content replacements can contain source strings that Rust String
        // cannot represent. Keep each replacement in the flat source carrier.
        if ty == "content-replacement" {
            let replacements = source_array_items(&row, "/replacements");
            if let Some(units) = row.string_units("/agentId") {
                let Ok(agent_id) = String::from_utf16(&units) else {
                    out.malformed_line_count += 1;
                    continue;
                };
                if let Some(replacements) = replacements {
                    out.agent_content_replacements
                        .entry(agent_id)
                        .or_default()
                        .extend(replacements);
                }
            } else if let Some(units) = row.string_units("/sessionId") {
                let Ok(session_id) = String::from_utf16(&units) else {
                    out.malformed_line_count += 1;
                    continue;
                };
                if let Some(replacements) = replacements {
                    out.content_replacements
                        .entry(session_id)
                        .or_default()
                        .extend(replacements);
                }
            }
            continue;
        }

        // Native names can contain an unpaired surrogate after a UTF-16
        // slice. Keep these display maps on the flat decoder: recursive
        // serde_json::Value rejects an otherwise valid native title row.
        // Exact source units remain available to callers reading the row.
        if ty == "summary" {
            if let (Some(leaf), Some(summary)) =
                (row.string_at("/leafUuid"), row.string_at("/summary"))
            {
                out.summaries.insert(leaf.to_string(), summary.to_string());
            }
            continue;
        }
        if ty == "draft-anchor" && super::scheduled_anchor::is_draft_anchor(&row) {
            if let (Some(sid), Some(cwd)) = (row.string_at("/sessionId"), row.string_at("/cwd")) {
                let key = session_metadata_key(sid);
                out.mobile_empty_sessions.insert(key.clone());
                out.mobile_empty_session_cwds.insert(key, cwd.to_string());
            }
            continue;
        }
        if matches!(ty, "custom-title" | "ai-title" | "agent-name") {
            let field = match ty {
                "custom-title" => "/customTitle",
                "ai-title" => "/aiTitle",
                _ => "/agentName",
            };
            if let (Some(sid), Some(title)) = (row.string_at("/sessionId"), row.string_at(field)) {
                match ty {
                    "custom-title" => {
                        out.custom_titles.insert(sid.to_string(), title.to_string());
                        let key = session_metadata_key(sid);
                        if row.number_at("/mobileEmptySession") == Some(1.0) {
                            out.mobile_empty_sessions.insert(key.clone());
                            if let Some(cwd) = row.string_at("/cwd") {
                                out.mobile_empty_session_cwds.insert(key, cwd.to_string());
                            }
                        } else {
                            out.mobile_empty_sessions.remove(&key);
                        }
                    }
                    "ai-title" => {
                        out.ai_titles.insert(sid.to_string(), title.to_string());
                    }
                    _ => {
                        out.agent_names.insert(sid.to_string(), title.to_string());
                    }
                }
            }
            continue;
        }

        // Queue payloads can contain escaped lone surrogates. The projection above
        // already validated the complete row. Re-parsing into a Rust String would
        // reject those code units even though replay does not consume the payload.
        if ty == "queue-operation" {
            continue;
        }

        // Other side-record variants have named, bounded legacy consumers.
        let Ok(value) = serde_json::from_str::<Value>(line) else {
            out.malformed_line_count += 1;
            continue;
        };
        if ty == "pr-link" {
            // PR metadata is a last-write-wins side record keyed by sessionId.
            // Be tolerant of older writers that serialized the number as a
            // decimal string instead of a JSON number.
            if let Some(sid) = value.get("sessionId").and_then(Value::as_str) {
                let url = value.get("prUrl").and_then(Value::as_str);
                let number = value
                    .get("prNumber")
                    .and_then(|v| {
                        v.as_u64()
                            .filter(|number| *number > 0)
                            .or_else(|| v.as_str().and_then(parse_pr_number))
                    })
                    // Older transcripts sometimes persisted only `prUrl`.
                    // Recover the number so `--from-pr` sees those sessions.
                    .or_else(|| url.and_then(parse_pr_number));
                if let Some(number) = number {
                    out.pr_numbers.insert(sid.to_string(), number);
                }
                if let Some(url) = url {
                    out.pr_urls.insert(sid.to_string(), url.to_string());
                }
                if let Some(repository) = value.get("prRepository").and_then(Value::as_str) {
                    out.pr_repositories
                        .insert(sid.to_string(), repository.to_string());
                }
            }

        // ── Gap #1 fix: last-prompt → explicit resume tip ────────────────────
        } else if ty == "last-prompt" {
            // Claude 2.1.286 jln: a new main-thread row clears the active
            // explicit checkpoint, but an explicit branch boundary persists.
            out.last_prompt_seen |= value.get("leafUuid").is_some();
            let explicit = value.get("explicit").and_then(Value::as_bool) == Some(true);
            if let Some(leaf_uuid) = value
                .get("leafUuid")
                .and_then(Value::as_str)
                .filter(|uuid| !uuid.is_empty())
            {
                let same = out.last_prompt_leaf_uuid.as_deref() == Some(leaf_uuid);
                out.last_prompt_explicit = explicit || (out.last_prompt_explicit && same);
                out.last_prompt_was_explicit = explicit || (out.last_prompt_was_explicit && same);
                out.last_prompt_leaf_uuid = Some(leaf_uuid.to_owned());
                out.cleared_to_empty = false;
            } else if value.get("leafUuid").is_some_and(Value::is_null) && explicit {
                out.cleared_to_empty = true;
                out.last_prompt_leaf_uuid = None;
                out.last_prompt_explicit = false;
                out.last_prompt_was_explicit = false;
            }

        // ── Gap #5 fix: feature side-maps present in LingXi ─────────────────
        } else if ty == "tag" {
            // Binary 2.1.215: `a.set(J.sessionId, J.tag)` — last-write-wins single
            // value (a re-tag OVERWRITES the session's tag, not appends).
            if let (Some(sid), Some(tag)) = (
                value.get("sessionId").and_then(Value::as_str),
                value.get("tag").and_then(Value::as_str),
            ) {
                out.tags.insert(sid.to_string(), tag.to_string());
            }
        } else if ty == "agent-setting" {
            // Binary v2.1.193 @211659124: `else if(j.type==="agent-setting"&&j.sessionId)
            // c.set(j.sessionId,j.agentSetting)` — keyed by `sessionId` and stores the
            // inner `agentSetting` payload (write side
            // `{type:"agent-setting",agentSetting,sessionId}`), not `agentId`/whole-entry.
            if let (Some(sid), Some(agent_setting)) = (
                value.get("sessionId").and_then(Value::as_str),
                value.get("agentSetting"),
            ) {
                out.agent_settings
                    .insert(sid.to_string(), agent_setting.clone());
            }
            if let (Some(sid), Some(snapshot)) = (
                value.get("sessionId").and_then(Value::as_str),
                value.get("agentSnapshot"),
            ) {
                out.agent_snapshots
                    .insert(sid.to_string(), snapshot.clone());
            }
        } else if ty == "mode" {
            // Binary `Yle`: `modes.set(N.sessionId, N.mode)`.
            if let (Some(sid), Some(mode)) = (
                value.get("sessionId").and_then(Value::as_str),
                value.get("mode").and_then(Value::as_str),
            ) {
                out.modes.insert(sid.to_string(), mode.to_string());
            }
        } else if ty == "permission-mode" {
            // Binary `Yle`: `permissionModes.set(N.sessionId, N.permissionMode)`.
            if let (Some(sid), Some(pm)) = (
                value.get("sessionId").and_then(Value::as_str),
                value.get("permissionMode").and_then(Value::as_str),
            ) {
                out.permission_modes.insert(sid.to_string(), pm.to_string());
            }
        } else if ty == "worktree-state" {
            // Binary (2.1.212 `Yle`): `x.set(J.sessionId, J.worktreeSession)` —
            // keyed by `sessionId` and stores the inner `worktreeSession` payload
            // (write side `{type:"worktree-state",worktreeSession,sessionId}`),
            // NOT `agentId`/whole-entry. The stored value may be JSON `null` (the
            // ExitWorktree clear record) — last-write-wins, so a later `null`
            // supersedes an earlier active session for the same `sessionId`.
            if let (Some(sid), Some(ws)) = (
                value.get("sessionId").and_then(Value::as_str),
                value.get("worktreeSession"),
            ) {
                out.worktree_states.insert(sid.to_string(), ws.clone());
            }
        } else if ty == "relocated" {
            if let (Some(session_id), Some(relocated_cwd)) = (
                value.get("sessionId").and_then(Value::as_str),
                value.get("relocatedCwd").and_then(Value::as_str),
            ) {
                if !relocated_cwd.is_empty() {
                    out.relocated_cwds
                        .insert(session_metadata_key(session_id), relocated_cwd.to_string());
                }
            }
        } else if ty == "history-suppression" {
            out.session_history_suppressed = true;
        } else if ty == "atis-latch" {
            if let (Some(session_id), Some(atis)) = (
                value.get("sessionId").and_then(Value::as_str),
                value.get("atis").and_then(Value::as_str),
            ) {
                if is_valid_atis_latch(atis) {
                    out.atis_latches
                        .insert(session_id.to_string(), atis.to_string());
                }
            }
        } else if ty == "marble-origami-commit" {
            out.context_collapse_commits.push(value.clone());
        } else if ty == "marble-origami-snapshot" {
            out.context_collapse_snapshot = Some(value.clone());
        } else if ty == "marble-origami-reset" {
            out.context_collapse_commits.clear();
            out.context_collapse_snapshot = None;
        }
        // else: Tier-2 / unknown / deferred subsystem → ignored (no error).
    }
    out
}

/// The lines of `content` that can be a JSON row whose `type` is one of
/// `types`, each exactly as [`str::lines`] yields it, in file order.
///
/// A row spells its type value literally (`"agent-setting"`) unless it writes
/// some character of it as a `\uXXXX` escape: type names hold no character
/// with a short escape (`\"`, `\n`, …). So such a row contains the quoted
/// name or a `\u` escape of one of the name's characters, and one pass over
/// the whole body finds every candidate without parsing anything. A line that
/// matches by accident (a message quoting the name, an escaped backslash
/// before `u0061`) is kept, harmlessly: the caller still checks the parsed
/// type.
pub(crate) fn lines_naming_types<'a>(content: &'a str, types: &[&str]) -> Vec<&'a str> {
    let bytes = content.as_bytes();
    let mut starts = Vec::new();
    for ty in types {
        let quoted = format!("\"{ty}\"");
        mark_line_starts(
            bytes,
            memchr::memmem::find_iter(bytes, quoted.as_bytes()),
            &mut starts,
        );
    }
    let units = types
        .iter()
        .flat_map(|ty| ty.encode_utf16())
        .collect::<Vec<_>>();
    let escapes = memchr::memmem::find_iter(bytes, b"\\u").filter(|at| {
        bytes
            .get(at + 2..at + 6)
            .and_then(|hex| std::str::from_utf8(hex).ok())
            .and_then(|hex| u16::from_str_radix(hex, 16).ok())
            .is_some_and(|unit| units.contains(&unit))
    });
    mark_line_starts(bytes, escapes, &mut starts);
    starts.sort_unstable();
    starts.dedup();
    starts
        .into_iter()
        .map(|start| {
            let rest = &content[start..];
            match memchr::memchr(b'\n', rest.as_bytes()) {
                // `str::lines` drops the `\n`, then one `\r` before it; a last
                // line without `\n` keeps its `\r`.
                Some(end) => rest[..end].strip_suffix('\r').unwrap_or(&rest[..end]),
                None => rest,
            }
        })
        .collect()
}

/// Push the start of each line holding one of `matches` (ascending byte
/// offsets), once per line, scanning each byte at most once.
fn mark_line_starts(bytes: &[u8], matches: impl Iterator<Item = usize>, starts: &mut Vec<usize>) {
    let mut next_line = 0;
    for at in matches {
        if at < next_line {
            continue;
        }
        let start =
            memchr::memrchr(b'\n', &bytes[next_line..at]).map_or(next_line, |i| next_line + i + 1);
        starts.push(start);
        next_line = memchr::memchr(b'\n', &bytes[at..]).map_or(bytes.len(), |i| at + i + 1);
    }
}

/// Claude 2.1.245's `/^[\x21-\x7e]*$/` ATIS validator.
#[must_use]
pub(crate) fn is_valid_atis_latch(value: &str) -> bool {
    value.bytes().all(|byte| (0x21..=0x7e).contains(&byte))
}

/// 1:1 port of `claude-code/src/utils/sessionStoragePortable.ts:53-76`.
///
/// Looks for `"key":"value"` or `"key": "value"` (one optional space after
/// the colon). Returns the first match. `\` escapes the next char inside
/// the value. The closing `"` ends the value.
#[must_use]
pub fn extract_json_string_field(text: &str, key: &str) -> Option<String> {
    let patterns = [format!("\"{key}\":\""), format!("\"{key}\": \"")];
    let bytes = text.as_bytes();
    for pat in &patterns {
        let pat_bytes = pat.as_bytes();
        if let Some(idx) = find_subslice(bytes, pat_bytes) {
            let value_start = idx + pat_bytes.len();
            let mut i = value_start;
            while i < bytes.len() {
                if bytes[i] == b'\\' {
                    i = i.saturating_add(2);
                    continue;
                }
                if bytes[i] == b'"' {
                    let raw = &text[value_start..i];
                    return Some(unescape_json_string(raw));
                }
                i += 1;
            }
        }
    }
    None
}

/// 1:1 port of `claude-code/src/utils/sessionStoragePortable.ts:39-46`.
#[must_use]
pub fn unescape_json_string(raw: &str) -> String {
    if !raw.contains('\\') {
        return raw.to_string();
    }
    let wrapped = format!("\"{raw}\"");
    serde_json::from_str::<String>(&wrapped).unwrap_or_else(|_| raw.to_string())
}

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || haystack.len() < needle.len() {
        return None;
    }
    (0..=haystack.len() - needle.len()).find(|&i| &haystack[i..i + needle.len()] == needle)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn record_kind_prefilter_keeps_exact_and_escaped_sources() {
        let kinds = ["custom-title", "date_change", "prompt_snapshot"];
        let image_record = format!(
            r#"{{"type":"user","message":{{"data":"{}"}}}}"#,
            "A".repeat(1024 * 1024)
        );
        assert!(!may_contain_record_kind(&image_record, &kinds));
        assert!(!may_contain_record_kind(
            r#"{"type":"user","text":"some custom-title text"}"#,
            &kinds
        ));
        assert!(may_contain_record_kind(
            r#"{"value":"\"escaped\"","type":"custom-title"}"#,
            &kinds
        ));
        assert!(may_contain_record_kind(
            r#"{"attachment":{"type":"date_change"}}"#,
            &kinds
        ));
        assert!(may_contain_record_kind(
            r#"{"type":"cust\u006fm-title"}"#,
            &kinds
        ));
        assert!(may_contain_record_kind(
            r#"{"type":"prompt\u005fsnapshot"}"#,
            &kinds
        ));
    }

    fn attachment_row(payload_member: &str) -> String {
        let payload_member = if payload_member.is_empty() {
            String::new()
        } else {
            format!(",{payload_member}")
        };
        format!(
            r#"{{"parentUuid":null,"isSidechain":false{payload_member},"type":"attachment","uuid":"u-attachment","timestamp":"2026-10-06T00:00:00.000Z","sessionId":"s"}}"#
        )
    }

    #[test]
    fn queue_operation_accepts_utf16_without_masking_invalid_json() {
        let queued = r#"{"type":"queue-operation","operation":"enqueue","content":"/\ud800"}"#;
        let row = attachment_row("");
        let loaded = route_lines(&format!("{queued}\n{row}"));
        assert_eq!(loaded.malformed_line_count, 0);
        assert_eq!(loaded.messages_in_order.len(), 1);
        assert_eq!(loaded.messages_in_order[0].uuid.as_str(), "u-attachment");
        let invalid = r#"{"type":"queue-operation","content":}"#;
        assert_eq!(route_lines(invalid).malformed_line_count, 1);
    }

    #[test]
    fn route_lines_uses_native_javascript_trim_for_each_jsonl_row() {
        let base = attachment_row("");
        let inner_bom = base.replace("u-attachment", "u-inner-bom");
        let nel = base.replace("u-attachment", "u-nel");
        let content = format!("{base}\n\u{FEFF}{inner_bom}\n\u{0085}{nel}");

        let loaded = route_lines(&content);

        assert_eq!(loaded.messages_in_order.len(), 2);
        assert_eq!(loaded.malformed_line_count, 1);
        assert_eq!(loaded.messages_in_order[0].uuid.as_str(), "u-attachment");
        assert_eq!(loaded.messages_in_order[1].uuid.as_str(), "u-inner-bom");
    }

    #[test]
    fn utf16_override_paths_handle_deep_arrays_escaped_and_non_scalar_keys() {
        let depth = 16_384;
        let deep = format!("{}\"\\ud800\"{}", "[".repeat(depth), "]".repeat(depth));
        let source = format!(
            r#"{{"deep":{deep},"a/b~":["\udfff","\ud83e\uddea"],"\udfff":{{"nested":"\ud800"}}}}"#
        );
        let projection = Utf16JsonProjection::parse(&source).unwrap();
        let original = projection.to_json_string().unwrap();
        let (overrides, non_scalar_key) = collect_utf16_overrides(&projection);
        assert!(non_scalar_key);
        assert_eq!(overrides.len(), 2);
        assert_eq!(
            overrides.get(&format!("/deep{}", "/0".repeat(depth))),
            Some(&vec![0xd800])
        );
        assert_eq!(overrides.get("/a~1b~0/0"), Some(&vec![0xdfff]));
        assert_eq!(projection.to_json_string().unwrap(), original);
        assert_eq!(
            projection.string_units("/a~1b~0/1"),
            Some(vec![0xd83e, 0xddea])
        );

        let private = serde_json::to_string(PRIVATE_UTF16_KEY).unwrap();
        let source = format!(r#"{{{private}:"\ud800","kept":"\udfff"}}"#);
        let projection = Utf16JsonProjection::parse(&source).unwrap();
        let (overrides, non_scalar_key) = collect_utf16_overrides(&projection);
        assert!(!non_scalar_key);
        assert_eq!(overrides.len(), 1);
        assert_eq!(overrides.get("/kept"), Some(&vec![0xdfff]));
    }

    #[test]
    fn ordinary_unicode_message_clears_an_overwritten_uuid_override() {
        let original = attachment_row(r#""attachment":{"text":"\uD800"}"#);
        let updated = attachment_row(
            r#""attachment":{"text":"🧪"},"lingxi_exact_json_utf16":{"/attachment/text":[55296]}"#,
        );
        let title = r#"{"type":"custom-title","sessionId":"s","customTitle":"\u51b0"}"#;
        let invalid = r#"{"type":"attachment","uuid":"u-attachment","text":"\uZZZZ"}"#;
        let loaded = route_line_seq([original.as_str(), title, invalid, updated.as_str()]);

        assert_eq!(loaded.malformed_line_count, 1);
        assert_eq!(loaded.custom_titles["s"], "冰");
        assert_eq!(loaded.messages_in_order.len(), 2);
        let original =
            crate::jsonl::exact_json::message_utf16_overrides(&loaded.messages_in_order[0]);
        assert_eq!(original["/attachment/text"], [0xd800]);
        let updated = loaded.message("u-attachment").unwrap();
        assert_eq!(
            updated
                .attachment_projection
                .as_ref()
                .unwrap()
                .string_at("/text"),
            Some("🧪")
        );
        assert!(!updated.extra.contains_property(PRIVATE_UTF16_KEY));
        assert!(loaded.utf16_by_uuid.is_empty());
    }

    #[test]
    fn raw_deep_attachment_survives_reader_clone_drop_and_native_replay() {
        let depth = 384usize;
        let deep = format!("{}\"\\ud800\"{}", "[".repeat(depth), "]".repeat(depth));
        let payload = format!(
            r#"{{"type":"hook_success","content":"before\ud800after","deep":{deep},"wide":1e400,"underflow":-1e-4000,"zero":-0,"unicode":"🧪"}}"#
        );
        let line = attachment_row(&format!("\"attachment\":{payload}"));

        let loaded = route_lines(&line);
        assert_eq!(loaded.malformed_line_count, 0);
        let row = &loaded.messages_in_order[0];
        let attachment = row.attachment_projection.as_ref().unwrap();
        let mut expected_content = "before".encode_utf16().collect::<Vec<_>>();
        expected_content.push(0xd800);
        expected_content.extend("after".encode_utf16());
        assert_eq!(attachment.string_units("/content"), Some(expected_content));
        assert_eq!(
            attachment.string_units(&format!("/deep{}", "/0".repeat(depth))),
            Some(vec![0xd800])
        );
        assert_eq!(
            attachment.at_pointer("/wide").unwrap().as_number(),
            Some(f64::INFINITY)
        );
        assert_eq!(
            attachment.at_pointer("/underflow").unwrap().as_number(),
            Some(0.0)
        );
        assert_eq!(
            attachment.at_pointer("/zero").unwrap().as_number(),
            Some(0.0)
        );
        assert!(!row.extra.contains_property("attachment"));

        let cloned = row.clone();
        let encoded = crate::jsonl::exact_json::native_message_bytes(&cloned).unwrap();
        let encoded = String::from_utf8(encoded).unwrap();
        let attachment_position = encoded.find("\"attachment\":").unwrap();
        let type_position = encoded.find("\"type\":\"attachment\"").unwrap();
        assert!(attachment_position < type_position, "{encoded}");
        assert!(encoded.contains(r#""content":"before\ud800after""#));
        assert!(encoded.contains(r#""wide":null"#));
        assert!(encoded.contains(r#""underflow":0"#));
        assert!(encoded.contains(r#""zero":0"#));

        let direct = route_lines(&line)
            .messages_in_order
            .into_iter()
            .next()
            .unwrap();
        assert!(!direct.extra.contains_property("attachment"));
        assert_eq!(
            direct
                .attachment_projection
                .as_ref()
                .unwrap()
                .string_units("/content"),
            attachment.string_units("/content")
        );
        drop(direct);
        drop(cloned);
        drop(loaded);
    }

    #[test]
    fn raw_attachment_duplicate_null_absence_and_malformed_members_keep_roles() {
        let repeated =
            attachment_row(r#""attachment":{"type":"discarded"},"attachment":{"type":"last"}"#);
        let loaded = route_lines(&repeated);
        assert_eq!(loaded.malformed_line_count, 0);
        assert_eq!(
            loaded.messages_in_order[0]
                .attachment_projection
                .as_ref()
                .unwrap()
                .string_at("/type"),
            Some("last")
        );

        let explicit_null = route_lines(&attachment_row(r#""attachment":null"#));
        assert_eq!(explicit_null.malformed_line_count, 0);
        assert!(explicit_null.messages_in_order[0]
            .attachment_projection
            .as_ref()
            .unwrap()
            .at_pointer("")
            .unwrap()
            .is_null());

        let absent = route_lines(&attachment_row(""));
        assert_eq!(absent.malformed_line_count, 0);
        assert!(absent.messages_in_order[0].attachment_projection.is_none());

        let malformed = route_lines(&attachment_row(r#""attachment":{"bad":[01]}"#));
        assert_eq!(malformed.malformed_line_count, 1);
        assert!(malformed.messages_in_order.is_empty());
    }

    #[test]
    fn raw_tool_input_survives_jsonl_read_write_resume_without_recursive_value() {
        let depth = 384usize;
        let deep = format!("{}\"deep\"{}", "[".repeat(depth), "]".repeat(depth));
        let message = format!(
            r#"{{"role":"assistant","id":"22222222-2222-4222-8222-222222222222","content":[{{"type":"tool_use","id":"11111111-1111-4111-8111-111111111111","name":"Bash","input":{{"units":"\ud800","nested":{deep}}}}}]}}"#
        );
        let line = format!(
            r#"{{"parentUuid":null,"isSidechain":false,"message":{message},"type":"assistant","uuid":"u-tool","timestamp":"2026-10-06T00:00:00.000Z","sessionId":"s"}}"#
        );

        let loaded = route_lines(&line);
        assert_eq!(loaded.malformed_line_count, 0);
        let row = &loaded.messages_in_order[0];
        assert_eq!(
            row.message.string_units("/content/0/input/units"),
            Some(vec![0xd800])
        );
        let resumed = serde_json::from_str::<lingxi_core::types::ConversationMessage>(
            &row.message.to_json_string().unwrap(),
        )
        .unwrap();
        let lingxi_core::types::ConversationMessage::Assistant { content, .. } = resumed else {
            panic!("expected assistant history message");
        };
        let lingxi_core::types::ContentBlock::ToolUse { input, .. } = &content[0] else {
            panic!("expected tool-use block");
        };
        assert_eq!(input.string_units("/units"), Some(vec![0xd800]));
        assert_eq!(
            input
                .at_pointer("/nested")
                .unwrap()
                .get_index(0)
                .unwrap()
                .array_len(),
            Some(1)
        );

        let written = crate::jsonl::exact_json::native_message_bytes(row).unwrap();
        let written = String::from_utf8(written).unwrap();
        assert!(
            written.contains(r#""input":{"units":"\ud800""#),
            "{written}"
        );
        let reread = route_lines(&written);
        assert_eq!(reread.malformed_line_count, 0);
        assert_eq!(
            reread.messages_in_order[0]
                .message
                .string_units("/content/0/input/units"),
            Some(vec![0xd800])
        );
    }

    #[test]
    fn tool_use_result_sidecar_is_flat_raw_json_with_exact_surrogates() {
        let depth = 384usize;
        let deep = format!("{}\"leaf\"{}", "[".repeat(depth), "]".repeat(depth));
        let line = format!(
            r#"{{"parentUuid":null,"isSidechain":false,"type":"user","message":{{"role":"user","content":[{{"type":"tool_result","tool_use_id":"toolu_1","content":"ok"}}]}},"uuid":"u-result","timestamp":"2026-10-06T00:00:00.000Z","sessionId":"s","toolUseResult":{{"body":"\ud800","nested":{deep}}},"mcpMeta":{{"body":"\udfff","nested":{deep}}}}}"#
        );
        let loaded = route_lines(&line);
        assert_eq!(loaded.malformed_line_count, 0);
        let result = loaded.messages_in_order[0]
            .tool_use_result_projection
            .as_ref()
            .expect("raw toolUseResult captured before Value parse");
        assert_eq!(result.string_units("/body"), Some(vec![0xd800]));
        assert_eq!(
            result
                .at_pointer("/nested")
                .unwrap()
                .get_index(0)
                .unwrap()
                .array_len(),
            Some(1)
        );
        let written =
            crate::jsonl::exact_json::native_message_bytes(&loaded.messages_in_order[0]).unwrap();
        let written = String::from_utf8(written).unwrap();
        assert!(
            written.contains(r#""toolUseResult":{"body":"\ud800""#),
            "{written}"
        );
        assert!(
            written.contains(r#""mcpMeta":{"body":"\udfff""#),
            "{written}"
        );
        let reread = route_lines(&written);
        assert_eq!(reread.malformed_line_count, 0);
        assert_eq!(
            reread.messages_in_order[0]
                .tool_use_result_projection
                .as_ref()
                .unwrap()
                .string_units("/body"),
            Some(vec![0xd800])
        );
        assert_eq!(
            reread.messages_in_order[0]
                .mcp_meta_projection
                .as_ref()
                .unwrap()
                .string_units("/body"),
            Some(vec![0xdfff])
        );
    }

    /// Every line whose parsed `type` is a wanted one comes back, as the same
    /// `str::lines` slice and in file order, however its type is spelled.
    #[test]
    fn typed_line_scan_keeps_every_row_of_the_types_in_order() {
        let types = ["agent-setting", "worktree-state"];
        let content = [
            r#"{"type":"agent-setting","sessionId":"a"}"#,
            "",
            r#"{"type":"user","message":{"content":"\u001b[1m bold \u001b[0m"}}"#,
            r#"{"type":"worktree\u002Dstate","sessionId":"b"}"#,
            r#"{"type":"\u0061gent-setting","sessionId":"c"}"#,
            "{\"type\":\"agent-setting\",\"sessionId\":\"d\"}\r",
            r#"{"type":"user","message":{"content":"mentions \"agent-setting\""}}"#,
            r#"{"t\u0079pe":"worktree-state","sessionId":"e"}"#,
            r#"{"type":"assistant","message":{"content":"C:\\users"}}"#,
            "{\"type\":\"worktree-state\",\"sessionId\":\"f\"}\r",
        ]
        .join("\n");
        let scanned = lines_naming_types(&content, &types);
        let lines = content.lines().collect::<Vec<_>>();
        let positions = scanned
            .iter()
            .map(|line| {
                lines
                    .iter()
                    .position(|candidate| std::ptr::eq(*candidate, *line))
                    .expect("a scanned line is one of `str::lines`")
            })
            .collect::<Vec<_>>();
        assert!(positions.windows(2).all(|pair| pair[0] < pair[1]));
        for (index, line) in lines.iter().enumerate() {
            let ty = serde_json::from_str::<serde_json::Value>(line.trim())
                .ok()
                .and_then(|row| {
                    row.get("type")
                        .and_then(serde_json::Value::as_str)
                        .map(str::to_owned)
                });
            if ty.is_some_and(|ty| types.contains(&ty.as_str())) {
                assert!(
                    positions.contains(&index),
                    "row {index} was skipped: {line}"
                );
            }
        }
        assert!(
            !positions.contains(&2),
            "an escape of no type character is not a candidate"
        );
        assert!(!positions.contains(&8));
        assert_eq!(
            scanned.last(),
            Some(&"{\"type\":\"worktree-state\",\"sessionId\":\"f\"}\r")
        );
        assert!(lines_naming_types("", &types).is_empty());
    }
}
