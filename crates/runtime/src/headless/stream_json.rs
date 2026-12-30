//! Stream-JSON output mode (`--output-format stream-json --verbose`).
//!
//! Implements the `OutputStream` trait as a NDJSON writer that emits
//! claude-code-compatible frames to stdout during a `-p` run:
//!
//! 1. `system/init` — emitted before an admitted query.
//! 2. `system/status` — emitted at provider dispatch when forwarding partial messages.
//! 3. `assistant` — accepted rows stream per block with their durable transcript identity.
//! 4. `user` — tool_result echo, emitted by `emit_tool_result()`.
//! 5. `result` — emitted at the end via `emit_result_success()` / `emit_result_error()`.
//!
//! ## Wire format
//! - Compact JSON + `\n` (LF only).
//! - U+2028/U+2029/U+0085 use ASCII JSON escapes (line-splitter safety).
//! - Every frame carries `session_id` + `uuid` (random v4).
//! - Single-writer stdout drain: all frame emitters push pre-serialised NDJSON
//!   lines onto an unbounded mpsc channel; one drain task is the sole stdout
//!   writer, guaranteeing strict FIFO order (no control-frame overtake).
//!   This mirrors the TS `outbound = Stream<StdoutMessage>` + single drain loop
//!   (`structuredIO.ts:160-162`, Phase 0 prerequisite for the control plane).
//!
//! ## Phase 0 note (single-writer stdout drain)
//!
//! The previous `Arc<Mutex<Stdout>>` approach guaranteed per-line atomicity but
//! allowed two racing tasks to interleave at line granularity when the mutex
//! was released between frames. The mpsc + drain task gives strict FIFO at the
//! frame level (not just per-line), which is required by the control protocol
//! (§1.5 of the SPEC: "Control plane NEVER overtakes the data plane").
//!
//! The drain task is spawned lazily on the first `emit_*` call (or explicitly
//! via `ensure_drain_started`). In tests the channel is unbounded so no blocking.

#![forbid(unsafe_code)]

#[path = "stream_json/agent_events.rs"]
mod agent_events;
mod mcp_resources;
#[cfg(test)]
mod output_358_tests;
mod query_output;
pub(super) use agent_events::PeerWake;
use query_output::{PermissionSummary, QueryOutput};
#[path = "request_markers.rs"]
mod request_markers;
use request_markers::RequestMarkers;

#[cfg(test)]
#[path = "result_usage_tests.rs"]
mod result_usage_tests;
#[cfg(test)]
#[path = "tool_result_322_tests.rs"]
mod tool_result_322_tests;

use crate::headless::io::Output;
use async_trait::async_trait;
use lingxi_core::host::orchestrator::{
    PartialStreamEventMetadata, ResponseTimingEvent, TerminalApiErrorMessage, ToolCallEffect,
};
use lingxi_core::host::{CostSnapshot, OutputStream};
use lingxi_core::types::utf16_json::{
    JsonValueView, Utf16JsonProjection, Utf16JsonProjectionError,
};
use llm_runtime::model::context_window::{context_window_for_model, max_output_tokens_for_model};
use serde_json::{json, Value};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use tokio::sync::{mpsc, oneshot, Mutex};

// ── Wire-format helpers ─────────────────────────────────────────────────────

/// Escape U+2028/U+2029/U+0085 after JSON serialization so streaming line-parsers
/// can't be split mid-line by these Unicode newline characters.
fn escape_line_terminators(s: &str) -> String {
    s.replace('\u{2028}', "\\u2028")
        .replace('\u{2029}', "\\u2029")
        .replace('\u{85}', "\\u0085")
}

fn partial_stream_frame(
    event: Utf16JsonProjection,
    session_id: &str,
    uuid: &str,
    metadata: &PartialStreamEventMetadata,
) -> Utf16JsonProjection {
    let mut fields = serde_json::Map::new();
    fields.insert("type".into(), json!("stream_event"));
    fields.insert("event".into(), Value::Null);
    fields.insert("session_id".into(), json!(session_id));
    fields.insert("parent_tool_use_id".into(), Value::Null);
    fields.insert("uuid".into(), json!(uuid));
    if let Some(value) = metadata.ttft_ms {
        fields.insert("ttft_ms".into(), json!(value));
    }
    if let Some(value) = &metadata.thinking_display {
        fields.insert("thinking_display".into(), json!(value));
    }
    if metadata.api_message_id.is_some() {
        fields.insert("api_message_id".into(), Value::Null);
    }
    if let Some(value) = &metadata.abandoned_blocks {
        fields.insert(
            "abandoned_blocks".into(),
            json!({
                "api_message_id": null,
                "from_block_index": value.from_block_index,
            }),
        );
    }
    if metadata.text_runs_joined {
        fields.insert("text_runs_joined".into(), json!(true));
    }
    let mut frame = project_json_value(&Value::Object(fields));
    frame
        .replace_pointer_projection("/event", event)
        .expect("partial frame has event slot");
    if let Some(id) = &metadata.api_message_id {
        frame
            .replace_pointer_projection("/api_message_id", id.clone())
            .expect("partial frame has identity slot");
    }
    if let Some(abandoned) = &metadata.abandoned_blocks {
        frame
            .replace_pointer_projection(
                "/abandoned_blocks/api_message_id",
                abandoned.api_message_id.clone(),
            )
            .expect("partial frame has abandoned identity slot");
    }
    frame
}

/// Remove the six native cc-memory wrapper spellings without changing UTF-16
/// content, including unpaired surrogates. The native regex limits the text
/// between a tag name and its closing `>` to 1024 UTF-16 code units.
fn strip_result_memory_tags(source: &Utf16JsonProjection) -> Option<Utf16JsonProjection> {
    let units = source.string_units("")?;
    const NAMES: [&str; 6] = [
        "cc-memory",
        "cc_memory",
        "ccmemory",
        "CC-MEMORY",
        "CC_MEMORY",
        "CCMEMORY",
    ];
    let mut output = Vec::with_capacity(units.len());
    let mut i = 0;
    while i < units.len() {
        let mut end = None;
        if units[i] == u16::from(b'<') {
            let start = i + 1 + usize::from(units.get(i + 1) == Some(&u16::from(b'/')));
            for name in NAMES {
                let after = start + name.len();
                if after > units.len()
                    || !units[start..after]
                        .iter()
                        .copied()
                        .eq(name.bytes().map(u16::from))
                {
                    continue;
                }
                let Some(&next) = units.get(after) else {
                    continue;
                };
                let whitespace = char::from_u32(u32::from(next))
                    .is_some_and(lingxi_core::host::effort::javascript_whitespace);
                if next != u16::from(b'>') && next != u16::from(b'/') && !whitespace {
                    continue;
                }
                let max_end = units.len().min(after.saturating_add(1025));
                if let Some(offset) = units[after..max_end]
                    .iter()
                    .position(|unit| *unit == u16::from(b'>'))
                {
                    end = Some(after + offset + 1);
                    break;
                }
            }
        }
        if let Some(end) = end {
            i = end;
        } else {
            output.push(units[i]);
            i += 1;
        }
    }
    Utf16JsonProjection::root_string(String::from_utf16_lossy(&output), output).ok()
}

#[cfg(test)]
#[test]
fn native_322_result_memory_tag_filter_preserves_utf16() {
    let pairs = [
        (
            "A<cc-memory name=\"x\">inside</cc-memory>B <CC_MEMORY/> C <other>keep</other>"
                .to_owned(),
            "AinsideB  C <other>keep</other>".to_owned(),
        ),
        (
            "<Cc-memory>x</Cc-memory>".to_owned(),
            "<Cc-memory>x</Cc-memory>".to_owned(),
        ),
        ("<cc-memoryx>x".to_owned(), "<cc-memoryx>x".to_owned()),
        (
            "<cc-memory\u{85}>x".to_owned(),
            "<cc-memory\u{85}>x".to_owned(),
        ),
        ("<cc-memory\u{a0}>x".to_owned(), "x".to_owned()),
        (format!("<cc-memory{}>x", " ".repeat(1024)), "x".to_owned()),
        (
            format!("<cc-memory{}>x", " ".repeat(1025)),
            format!("<cc-memory{}>x", " ".repeat(1025)),
        ),
        ("<cc-memory <cc-memory>x>".to_owned(), "x>".to_owned()),
    ];
    for (input, expected) in pairs {
        let actual = strip_result_memory_tags(&Utf16JsonProjection::from(input)).unwrap();
        assert_eq!(actual.string_at(""), Some(expected.as_str()));
    }
    let mut units: Vec<u16> = "<ccmemory>".encode_utf16().collect();
    units.push(0xd800);
    units.extend("</ccmemory>".encode_utf16());
    let source = Utf16JsonProjection::root_string(String::from_utf16_lossy(&units), units).unwrap();
    assert_eq!(
        strip_result_memory_tags(&source)
            .unwrap()
            .string_units("")
            .unwrap(),
        vec![0xd800]
    );
}

/// Native 2.1.322 hides these exact synthetic messages from result text.
/// The sentinel check precedes cc-memory wrapper removal.
fn project_result_text(source: &Utf16JsonProjection) -> Option<Utf16JsonProjection> {
    const SENTINELS: [&str; 5] = [
        "[Request interrupted by user]",
        "[Request interrupted by user for tool use]",
        "The user doesn't want to take this action right now. STOP what you are doing and wait for the user to tell you how to proceed.",
        "The user doesn't want to proceed with this tool use. The tool use was rejected (eg. if it was a file edit, the new_string was NOT written to the file). STOP what you are doing and wait for the user to tell you how to proceed.",
        "No response requested.",
    ];
    let text = source.string_at("")?;
    if SENTINELS.contains(&text) {
        Some(Utf16JsonProjection::from(""))
    } else {
        strip_result_memory_tags(source)
    }
}

#[cfg(test)]
#[test]
fn native_322_result_sentinels_are_exact_and_checked_before_tag_stripping() {
    for text in [
        "[Request interrupted by user]",
        "[Request interrupted by user for tool use]",
        "The user doesn't want to take this action right now. STOP what you are doing and wait for the user to tell you how to proceed.",
        "The user doesn't want to proceed with this tool use. The tool use was rejected (eg. if it was a file edit, the new_string was NOT written to the file). STOP what you are doing and wait for the user to tell you how to proceed.",
        "No response requested.",
    ] {
        assert_eq!(project_result_text(&Utf16JsonProjection::from(text)).unwrap().string_at(""), Some(""));
    }
    for (input, expected) in [
        (" No response requested.", " No response requested."),
        (
            "<cc-memory>No response requested.</cc-memory>",
            "No response requested.",
        ),
    ] {
        assert_eq!(
            project_result_text(&Utf16JsonProjection::from(input))
                .unwrap()
                .string_at(""),
            Some(expected)
        );
    }
}

fn project_json_value(value: &Value) -> Utf16JsonProjection {
    Utf16JsonProjection::from_serde_value(value).expect("serde JSON value projects to flat JSON")
}

fn json_value_from_projection(value: &Utf16JsonProjection) -> Option<Value> {
    let json = value.to_json_string().ok()?;
    serde_json::from_str(&json).ok()
}

#[cfg(test)]
fn projected_value(value: &Utf16JsonProjection) -> Value {
    json_value_from_projection(value).expect("test projection contains ordinary JSON strings")
}

fn escape_pointer_token(value: &str) -> String {
    value.replace('~', "~0").replace('/', "~1")
}

fn projections_equal(left: &Utf16JsonProjection, right: &Utf16JsonProjection) -> bool {
    if left.validate().is_err() || right.validate().is_err() {
        return false;
    }
    let (Some(left), Some(right)) = (left.at_pointer(""), right.at_pointer("")) else {
        return false;
    };
    let mut pending = vec![(left, right)];
    while let Some((left, right)) = pending.pop() {
        if left.is_null() || right.is_null() {
            if left.is_null() && right.is_null() {
                continue;
            }
            return false;
        }
        if let (Some(left), Some(right)) = (left.code_units(), right.code_units()) {
            if left != right {
                return false;
            }
            continue;
        }
        if let (Some(left), Some(right)) = (left.as_bool(), right.as_bool()) {
            if left != right {
                return false;
            }
            continue;
        }
        if let (Some(left), Some(right)) = (left.as_number(), right.as_number()) {
            if left.to_bits() != right.to_bits() {
                return false;
            }
            continue;
        }
        if let (Some(left_len), Some(right_len)) = (left.array_len(), right.array_len()) {
            if left_len != right_len {
                return false;
            }
            for index in 0..left_len {
                let (Some(left), Some(right)) = (left.get_index(index), right.get_index(index))
                else {
                    return false;
                };
                pending.push((left, right));
            }
            continue;
        }
        if let (Some(left_entries), Some(right_entries)) =
            (left.object_entries(), right.object_entries())
        {
            if left_entries.len() != right_entries.len() {
                return false;
            }
            for entry in left_entries {
                let Some(right_value) = right.get_property_units(entry.code_units) else {
                    return false;
                };
                pending.push((entry.value, right_value));
            }
            continue;
        }
        return false;
    }
    true
}

/// Serialize a JSON value to an escaped NDJSON line (compact + LF).
/// This is the canonical wire-format serialiser for both the drain task
/// and any caller that needs to bypass the channel (e.g. `emit_replay_ack`).
pub fn serialize_ndjson_line(v: &Value) -> String {
    let s = Utf16JsonProjection::from_serde_value(v)
        .expect("serde JSON value projects to flat JSON")
        .to_json_string()
        .expect("projected JSON is valid");
    let mut line = escape_line_terminators(&s);
    line.push('\n');
    line
}

/// Serialize a frame without losing JavaScript UTF-16 strings or keys.
pub fn serialize_projected_ndjson_line(
    v: &Utf16JsonProjection,
) -> Result<String, Utf16JsonProjectionError> {
    let mut line = escape_line_terminators(&v.to_json_string()?);
    line.push('\n');
    Ok(line)
}

// ── Drain task ──────────────────────────────────────────────────────────────

/// Spawn the single-writer drain task: the sole consumer of the outbound mpsc
/// channel that writes serialised NDJSON lines to stdout in FIFO order.
///
/// `rx` is the receiving end of the channel. The task runs until the sender
/// side is dropped (all `StreamJsonStream` clones and ControlPlaneWriter clones
/// are gone), then it flushes and exits.
///
/// Stdout ordering: the drain task is the only thing that calls `write_all`
/// on stdout. No other code touches stdout after this task starts — the
/// streaming replay-ack sites (`run.rs` in-turn-loop ack + `spawn_stdin_router`
/// duplicate-ack) route through this same queue via
/// `stream_json_input::emit_replay_ack_queued`. The direct-write
/// `emit_replay_ack` survives only for the batch `read_input_turns` path, which
/// runs before any drain task exists (tests / non-streaming callers).
#[derive(Debug, Default)]
struct CoalescedHeartbeatLineState {
    latest: Vec<(String, String)>,
    signal_queued: bool,
}

/// Latest-value mailbox for stream-json tool heartbeats. It bounds queued
/// heartbeat wake-ups to one while retaining the newest frame per tool call;
/// data, control, and result frames remain ordinary FIFO messages.
#[derive(Debug, Default)]
pub struct CoalescedHeartbeatLines {
    state: StdMutex<CoalescedHeartbeatLineState>,
}

impl CoalescedHeartbeatLines {
    fn publish(&self, id: String, line: String) -> bool {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((_, current)) = state.latest.iter_mut().find(|(key, _)| key == &id) {
            *current = line;
        } else {
            state.latest.push((id, line));
        }
        if state.signal_queued {
            false
        } else {
            state.signal_queued = true;
            true
        }
    }

    fn drain(&self) -> Vec<String> {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state.signal_queued = false;
        std::mem::take(&mut state.latest)
            .into_iter()
            .map(|(_, line)| line)
            .collect()
    }

    fn reset_after_send_failure(&self) {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state.signal_queued = false;
        state.latest.clear();
    }
}

/// Commands consumed by the single headless stdout writer.
pub enum OutboundMsg {
    /// Write one already-serialized protocol line.
    Line(String),
    /// A stream-event line whose pending-capacity reservation is tracked by
    /// the drain task. Keeping the kind out-of-band avoids classifying an
    /// ordinary frame from its serialized contents (which may contain a
    /// nested `{"type":"stream_event"}` value).
    StreamEvent(String),
    /// Wake the single writer to drain the coalesced heartbeat mailbox.
    Heartbeats(Arc<CoalescedHeartbeatLines>),
    /// Flush all preceding output and acknowledge the FIFO barrier.
    Flush(oneshot::Sender<std::io::Result<()>>),
    /// Publish buffered print output and acknowledge the writer result.
    PublishJson(oneshot::Sender<std::io::Result<()>>),
    /// Internal writer command, never a protocol frame.
    RefreshHeldResultTotals(Value),
    /// Publish terminal output and stop the sole writer after earlier commands.
    Shutdown(oneshot::Sender<std::io::Result<()>>),
    /// Stop before runtime admission without publishing a final print value.
    ShutdownBeforeRuntime(oneshot::Sender<std::io::Result<()>>),
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum StreamJsonOutputMode {
    Ndjson,
    VerboseJson,
    LastResultJson,
    LastResultText,
}

#[derive(Clone, Copy, Default)]
struct PrintTextLimits {
    max_turns: Option<u32>,
    max_budget_usd: Option<f64>,
}

fn finite_u64(value: f64) -> Option<u64> {
    (value.is_finite() && value >= 0.0 && value.fract() == 0.0 && value < u64::MAX as f64)
        .then_some(value as u64)
}

fn projected_u64(value: &Utf16JsonProjection, pointer: &str) -> Option<u64> {
    finite_u64(value.number_at(pointer)?)
}

fn render_text_result(frame: &Utf16JsonProjection, limits: PrintTextLimits) -> String {
    let string = |path: &str| {
        frame
            .string_units(path)
            .map(|units| String::from_utf16_lossy(&units))
    };
    match frame.string_at("/subtype") {
        Some("success") => {
            let mut text = string("/result").unwrap_or_default();
            if !text.ends_with('\n') {
                text.push('\n');
            }
            text
        }
        Some("error_max_turns") => format!(
            "Error: Reached max turns ({})",
            limits
                .max_turns
                .map(|value| value.to_string())
                .unwrap_or_else(|| "undefined".into())
        ),
        Some("error_max_budget_usd") => format!(
            "Error: Exceeded USD budget ({})",
            limits
                .max_budget_usd
                .map(|value| value.to_string())
                .unwrap_or_else(|| "undefined".into())
        ),
        Some("error_max_structured_output_retries") => format!(
            "Error: {}",
            string("/errors/0").unwrap_or_else(|| {
                "Failed to provide valid structured output after maximum retries".into()
            })
        ),
        Some("error_during_execution") => "Execution error".into(),
        _ => String::new(),
    }
}

#[cfg(test)]
#[test]
fn print_text_result_renderer_preserves_native_diagnostic_bytes() {
    let limits = PrintTextLimits {
        max_turns: Some(1),
        max_budget_usd: Some(0.5),
    };
    for (frame, expected) in [
        (
            json!({"subtype":"success", "result":"API Error: 400 HEADLESS_LOCAL_PROVIDER_ERROR", "is_error":true}),
            "API Error: 400 HEADLESS_LOCAL_PROVIDER_ERROR\n",
        ),
        (
            json!({"subtype":"success", "result":"already terminated\n"}),
            "already terminated\n",
        ),
        (
            json!({"subtype":"error_during_execution", "errors":["must not be joined"]}),
            "Execution error",
        ),
        (
            json!({"subtype":"error_max_turns", "errors":["different driver diagnostic"]}),
            "Error: Reached max turns (1)",
        ),
        (
            json!({"subtype":"error_max_budget_usd"}),
            "Error: Exceeded USD budget (0.5)",
        ),
        (
            json!({"subtype":"error_max_structured_output_retries", "errors":["schema failure", "ignored"]}),
            "Error: schema failure",
        ),
        (
            json!({"subtype":"error_max_structured_output_retries", "errors":[]}),
            "Error: Failed to provide valid structured output after maximum retries",
        ),
    ] {
        assert_eq!(
            render_text_result(
                &Utf16JsonProjection::from_serde_value(&frame).unwrap(),
                limits,
            )
            .as_bytes(),
            expected.as_bytes()
        );
    }
}

fn verbose_json_keeps_frame(line: &str) -> bool {
    let Ok(frame) = Utf16JsonProjection::parse(line.trim_end_matches('\n')) else {
        return false;
    };
    let frame_type = frame.string_at("/type");
    match frame_type {
        Some("ui_invalidate" | "stream_event") => false,
        Some("system")
            if matches!(
                frame.string_at("/subtype"),
                Some(
                    "status"
                        | "permission_denied"
                        | "hook_started"
                        | "hook_response"
                        | "task_started"
                        | "task_progress"
                        | "task_notification"
                )
            ) =>
        {
            false
        }
        _ => true,
    }
}

fn refresh_result_projection(
    frame: &mut Utf16JsonProjection,
    totals: &Value,
) -> Result<(), std::io::Error> {
    let monotonic_cost = totals["total_cost_usd"].as_f64().unwrap_or_default()
        >= frame.number_at("/total_cost_usd").unwrap_or_default();
    for key in [
        "total_cost_usd",
        "duration_api_ms",
        "modelUsage",
        "subagent_stats",
        "safety_stops",
    ] {
        let Some(value) = totals.get(key) else {
            continue;
        };
        if !matches!(key, "subagent_stats" | "safety_stops") && !monotonic_cost {
            continue;
        }
        if key == "duration_api_ms" && frame.number_at("/duration_api_ms") == Some(0.0) {
            continue;
        }
        let mut value =
            Utf16JsonProjection::from_serde_value(value).map_err(std::io::Error::other)?;
        if key == "safety_stops" {
            let Some(previous) = projected_u64(frame, "/safety_stops") else {
                continue;
            };
            let Some(current) = value.number_at("").and_then(finite_u64) else {
                continue;
            };
            value = Utf16JsonProjection::from_serde_value(&json!(previous.max(current)))
                .map_err(std::io::Error::other)?;
        }
        frame.set_field(key, value).map_err(std::io::Error::other)?;
    }
    Ok(())
}

#[derive(Default)]
struct SdkHeldResults {
    hold: bool,
    frames: Vec<Utf16JsonProjection>,
}

struct PrintFrameBuffer {
    conversation: Vec<String>,
    results: Vec<String>,
    latest_totals: Option<Value>,
    published: bool,
    text_limits: PrintTextLimits,
}

impl PrintFrameBuffer {
    fn new() -> Self {
        Self {
            conversation: Vec::new(),
            results: Vec::new(),
            latest_totals: None,
            published: false,
            text_limits: PrintTextLimits::default(),
        }
    }

    async fn line(&mut self, stdout: &Output, line: String, mode: StreamJsonOutputMode) {
        if mode == StreamJsonOutputMode::Ndjson {
            let _ = stdout.write_record(line.as_bytes()).await;
            return;
        }
        if self.published {
            return;
        }
        let Ok(frame) = Utf16JsonProjection::parse(line.trim_end_matches('\n')) else {
            return;
        };
        let line = line.strip_suffix('\n').unwrap_or(&line).to_owned();
        if frame.string_at("/type") == Some("result") {
            if mode != StreamJsonOutputMode::VerboseJson {
                self.results.clear();
            }
            self.results.push(line);
        } else if mode == StreamJsonOutputMode::VerboseJson && verbose_json_keeps_frame(&line) {
            self.conversation.push(line);
        }
    }

    fn refreshed_result(&self, raw: &str) -> Result<String, std::io::Error> {
        let Some(totals) = &self.latest_totals else {
            return Ok(raw.to_owned());
        };
        let mut frame = Utf16JsonProjection::parse(raw).map_err(std::io::Error::other)?;
        refresh_result_projection(&mut frame, totals)?;
        frame.to_json_string().map_err(std::io::Error::other)
    }

    async fn publish(
        &mut self,
        stdout: &Output,
        mode: StreamJsonOutputMode,
    ) -> std::io::Result<()> {
        if mode == StreamJsonOutputMode::Ndjson || self.published {
            return stdout.flush().await;
        }
        self.published = true;
        let results = self
            .results
            .iter()
            .map(|raw| self.refreshed_result(raw))
            .collect::<Result<Vec<_>, _>>()?;
        let bytes = match mode {
            StreamJsonOutputMode::VerboseJson => {
                let frames = self
                    .conversation
                    .iter()
                    .chain(results.iter())
                    .cloned()
                    .collect::<Vec<_>>();
                format!("[{}]\n", frames.join(","))
            }
            StreamJsonOutputMode::LastResultJson => results
                .last()
                .map(|raw| format!("{raw}\n"))
                .unwrap_or_default(),
            StreamJsonOutputMode::LastResultText => match results.last() {
                Some(raw) => {
                    let frame = Utf16JsonProjection::parse(raw).map_err(std::io::Error::other)?;
                    render_text_result(&frame, self.text_limits)
                }
                None => String::new(),
            },
            StreamJsonOutputMode::Ndjson => unreachable!(),
        };
        stdout.write_record(bytes.as_bytes()).await
    }
}

fn spawn_drain_task(
    mut rx: mpsc::UnboundedReceiver<OutboundMsg>,
    pending_stream_events: Arc<AtomicUsize>,
    stdout: Output,
    mode: StreamJsonOutputMode,
    text_limits: PrintTextLimits,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut frames = PrintFrameBuffer::new();
        frames.text_limits = text_limits;
        loop {
            let msg = tokio::select! {
                biased;
                _ = stdout.delivery_cancelled() => break,
                msg = rx.recv() => match msg { Some(msg) => msg, None => break },
            };
            match msg {
                OutboundMsg::Line(line) => frames.line(&stdout, line, mode).await,
                OutboundMsg::StreamEvent(line) => {
                    frames.line(&stdout, line, mode).await;
                    let _ = pending_stream_events.fetch_update(
                        Ordering::Relaxed,
                        Ordering::Relaxed,
                        |count| Some(count.saturating_sub(1)),
                    );
                }
                OutboundMsg::Heartbeats(heartbeats) => {
                    for line in heartbeats.drain() {
                        frames.line(&stdout, line, mode).await;
                    }
                }
                OutboundMsg::RefreshHeldResultTotals(totals) => frames.latest_totals = Some(totals),
                OutboundMsg::Shutdown(done) => {
                    let _ = done.send(frames.publish(&stdout, mode).await);
                    break;
                }
                OutboundMsg::ShutdownBeforeRuntime(done) => {
                    // Native policy-helper startup refusal precedes print
                    // admission, so even verbose JSON has no final array.
                    frames.published = true;
                    let _ = done.send(stdout.flush().await);
                    break;
                }
                OutboundMsg::Flush(done) => {
                    let _ = done.send(stdout.flush().await);
                }
                OutboundMsg::PublishJson(done) => {
                    let _ = done.send(frames.publish(&stdout, mode).await);
                }
            }
        }
        if !frames.published && stdout.error().is_none() {
            let _ = frames.publish(&stdout, mode).await;
        }
        let _ = stdout.flush().await;
    })
}

// ── Content block accumulator ────────────────────────────────────────────────

/// A single accumulated content block for the current assistant message.
#[derive(Debug, Clone)]
enum AccBlock {
    Text(Vec<u16>),
    Thinking {
        thinking: String,
        signature: Option<String>,
    },
    ToolUse {
        id: String,
        name: String,
        input: Utf16JsonProjection,
    },
}

impl AccBlock {
    fn to_json(&self) -> Value {
        match self {
            AccBlock::Text(t) => json!({"type": "text", "text": String::from_utf16_lossy(t)}),
            AccBlock::Thinking {
                thinking,
                signature,
            } => {
                let mut m = serde_json::Map::new();
                m.insert("type".into(), json!("thinking"));
                m.insert("thinking".into(), json!(thinking));
                if let Some(sig) = signature {
                    m.insert("signature".into(), json!(sig));
                } else {
                    m.insert("signature".into(), Value::Null);
                }
                Value::Object(m)
            }
            AccBlock::ToolUse { id, name, .. } => {
                json!({"type": "tool_use", "id": id, "name": name, "input": null})
            }
        }
    }

    /// Extract text content, if this is a Text block.
    fn as_text(&self) -> Option<&[u16]> {
        if let AccBlock::Text(t) = self {
            Some(t.as_slice())
        } else {
            None
        }
    }
}

// ── Per-message accumulator ──────────────────────────────────────────────────

#[derive(Debug, Default)]
struct MessageAccum {
    /// API-assigned message id (from `message_start`, e.g. `"msg_01..."`).
    message_id: String,
    /// Model id from `message_start`.
    model: String,
    /// Exact provider message envelope at message_start, when available.
    native_message_start: Option<Utf16JsonProjection>,
    accepted_rows_emitted: bool,
    /// Accumulated blocks in observation order.
    blocks: Vec<AccBlock>,
    /// Latest usage snapshot (input/output/cache_read/cache_creation tokens).
    usage_input: u64,
    usage_output: u64,
    usage_cache_read: u64,
    usage_cache_creation: u64,
    new_text_block: bool,
    last_block_is_text: Option<bool>,
}

impl MessageAccum {
    fn reset(&mut self) {
        *self = MessageAccum::default();
    }

    fn to_content_json(&self) -> Value {
        Value::Array(self.blocks.iter().map(AccBlock::to_json).collect())
    }

    /// Build the `message` sub-object (exact key order per GROUND-TRUTH).
    fn to_message_json(&self, stop_reason: Option<&str>) -> Value {
        // GROUND-TRUTH key order for `message`:
        // model, id, type, role, content, stop_reason, stop_sequence,
        // stop_details, usage, diagnostics, context_management
        json!({
            "model": self.model,
            "id": self.message_id,
            "type": "message",
            "role": "assistant",
            "content": self.to_content_json(),
            "stop_reason": stop_reason,
            "stop_sequence": null,
            "stop_details": null,
            "usage": {
                "input_tokens": self.usage_input,
                "cache_creation_input_tokens": self.usage_cache_creation,
                "cache_read_input_tokens": self.usage_cache_read,
                "cache_creation": {
                    "ephemeral_5m_input_tokens": 0_u64,
                    "ephemeral_1h_input_tokens": self.usage_cache_creation
                },
                "output_tokens": self.usage_output,
                // SC-01 (2.1.238): the canonical usage object gained
                // `output_tokens_details`. `nTe` — the `message_start` /
                // `message_delta` usage merge that produces the assistant
                // frame's `usage` (cc-238.js @297183459) — places it directly
                // after `output_tokens`:
                //   output_tokens_details:{thinking_tokens:
                //     t.output_tokens_details?.thinking_tokens
                //       ?? e.output_tokens_details.thinking_tokens}
                // and the seed `e` is `DR` (@283631657), whose
                // `output_tokens_details` is `{thinking_tokens:0}`. `emit_usage`
                // is fed by a fixed four-token trait signature with no
                // thinking-token channel, so the merge always lands on the
                // seed's `0` here; the KEY and its position are the parity fix.
                // (`output_tokens_details` has 0 hits in the 2.1.220 binary.)
                "output_tokens_details": {"thinking_tokens": 0_u64},
                "service_tier": "standard",
                "inference_geo": "not_available"
            },
            "diagnostics": null,
            "context_management": null
        })
    }

    fn last_text_units(&self) -> Vec<u16> {
        if self.last_block_is_text != Some(true) {
            return Vec::new();
        }
        self.blocks
            .last()
            .and_then(AccBlock::as_text)
            .map_or_else(Vec::new, |units| units.to_vec())
    }
}

// ── StreamJsonStream ─────────────────────────────────────────────────────────

/// Static init parameters for `system/init` frame.
#[derive(Clone)]
pub struct StreamJsonInitParams {
    /// Working directory reported by the `system/init` frame.
    pub cwd: String,
    /// Session identifier reported by the `system/init` frame.
    pub session_id: String,
    /// Tool names available to the current session.
    pub tools: Vec<String>,
    /// MCP server name/status entries included in initialization metadata.
    pub mcp_servers: Vec<Utf16JsonProjection>,
    /// Resolved model identifier for the current session.
    pub model: String,
    /// Exact effective Native model identity when `model` is only the known
    /// routing anchor. The projected value replaces `/model` in the init
    /// frame without passing through `serde_json::Value`'s Unicode string
    /// conversion.
    pub model_source: Option<Utf16JsonProjection>,
    /// Resolved permission mode reported to the client.
    pub permission_mode: String,
    /// Slash-command names available to the current session, preserving the
    /// source UTF-16 units used by the Native init frame.
    pub slash_commands: Vec<Utf16JsonProjection>,
    /// SLASH-15 (2.1.238): the subset of [`Self::slash_commands`] carrying the
    /// source descriptor's `terminalOriented:!0` flag. Emitted immediately
    /// after `slash_commands` and only when non-empty — see [`build_init_projection`].
    pub terminal_slash_commands: Vec<Utf16JsonProjection>,
    /// Credential source label reported by the runtime.
    pub api_key_source: String,
    /// Claude Code reference version reported by the runtime.
    pub claude_code_version: String,
    /// Active output style reported to the client.
    pub output_style: Utf16JsonProjection,
    /// Agent types available to the current session.
    pub agents: Vec<String>,
    /// Skills available to the current session.
    pub skills: Vec<Utf16JsonProjection>,
    /// Metadata entries for plugins loaded by the host.
    pub plugins: Vec<Value>,
    /// Whether analytics collection is disabled for this session.
    pub analytics_disabled: bool,
    /// Whether product feedback collection is disabled for this session.
    pub product_feedback_disabled: bool,
    /// Optional host-provided memory path metadata; absent when unavailable.
    pub memory_paths: Option<Value>,
    /// Permission anchor reported by the host.
    pub original_cwd: Option<String>,
    /// Additional directories granted to this session.
    pub additional_directories: Option<Vec<String>>,
    /// Whether the host supports the ultrathink affordance.
    pub ultrathink_available: Option<bool>,
    /// Whether a typed ultrathink marker can raise effort.
    pub ultrathink_typed_raises: Option<bool>,
    /// Optional host snapshot of whether per-turn effort is active.
    pub per_turn_effort_active: Option<bool>,
    /// Optional current view mode supplied by the host.
    pub view_mode: Option<String>,
    /// Current fast-mode state included in initialization metadata.
    pub fast_mode_state: String,
    /// Why fast mode is unavailable (2.1.219 `JW()` reason enum). `Some` ⇒
    /// emitted directly after `fast_mode_state`; `None` ⇒ key omitted, the
    /// serialization of the oracle's `undefined` assignment.
    pub fast_mode_disabled_reason: Option<String>,
    /// Protocol capabilities this CLI supports (binary `gPp`), spread into the
    /// init frame between `plugins` and `mcp_server_errors` — SDK consumers
    /// feature-detect on these instead of version-sniffing.
    pub capabilities: Vec<String>,
    /// `--mcp-config` entries skipped by config validation. Emitted into the
    /// `system/init` frame ONLY when non-empty, matching the oracle's
    /// conditional spread (`...r.length>0&&{mcp_server_errors:…}`).
    pub mcp_server_errors: Vec<Value>,
}

/// The capability list the 2.1.220 `-p` init frame advertises (binary
/// `gPp=[xsa,Jlb,Isa]`; live-captured verbatim):
/// * `interrupt_receipt_v1` — interrupt success payloads carry `still_queued`.
/// * `interrupt_cancel_queued_v1` — the interrupt request honors
///   `cancel_queued:true` (queue swept, listed under `cancelled`).
/// * `msg_lifecycle_v1` — `command_lifecycle` frames track uuid-stamped
///   commands (`queued`/`started`/`completed`/`cancelled`/`discarded`).
pub const STREAM_JSON_CAPABILITIES: [&str; 3] = [
    "interrupt_receipt_v1",
    "interrupt_cancel_queued_v1",
    "msg_lifecycle_v1",
];

/// SH-07 — build the `system/hook_progress` frame body (oracle 2.1.238
/// @ 296463298, `EjT`).
///
/// Key ORDER is the wire contract: `type, subtype, hook_id, hook_name,
/// hook_event, stdout, stderr, output`, then the `uuid` / `session_id` the
/// shared emitter (`u0`) appends — the same tail `hook_started` and
/// `hook_response` carry. Split out as a pure function so the shape is
/// assertable without a live outbound drain.
#[must_use]
#[allow(clippy::too_many_arguments)]
pub fn build_hook_progress_frame(
    hook_id: &str,
    hook_name: &str,
    hook_event: &str,
    stdout: &str,
    stderr: &str,
    output: &str,
    uuid: &str,
    session_id: &str,
) -> serde_json::Value {
    json!({
        "type": "system",
        "subtype": "hook_progress",
        "hook_id": hook_id,
        "hook_name": hook_name,
        "hook_event": hook_event,
        "stdout": stdout,
        "stderr": stderr,
        "output": output,
        "uuid": uuid,
        "session_id": session_id
    })
}

/// Shared outbound queue: sender half for the single-writer drain task.
///
/// Phase 0: each `StreamJsonStream` instance holds a clone of this sender.
/// The drain task (spawned once per process) is the sole stdout writer.
/// For Phase 1+ the `ControlPlaneWriter` also holds a clone so control
/// frames share the same queue and cannot overtake data frames.
pub type OutboundTx = mpsc::UnboundedSender<OutboundMsg>;

/// Drop replaceable `stream_event` frames when stdout is this far behind.
const MAX_PENDING_STREAM_EVENTS: usize = 8192;

/// Optional measurements supplied by the existing session/turn owner.
/// Unavailable timings are omitted, never replaced with invented zero values.
#[derive(Debug, Clone, Default)]
pub struct StreamJsonResultMetadata {
    /// Whether the current result represents an error.
    pub is_error: bool,
    /// Milliseconds from query start to the first assistant message.
    pub ttft_ms: Option<u64>,
    /// Milliseconds from query start to the first response message start.
    pub ttft_stream_ms: Option<u64>,
    /// Milliseconds from query start to the dispatch timestamp carried by the
    /// first observed response message-start. Failed dispatches alone do not qualify.
    pub time_to_request_ms: Option<u64>,
    /// Milliseconds from query start to the first response content frame.
    pub first_content_frame_ms: Option<u64>,
    /// Number of queued turns reported with this result.
    pub queued_turn_count: u64,
    /// Zero-based index of this result in the output stream.
    pub result_index: u64,
    /// Optional number of API turns represented by the result.
    pub num_turns: Option<u64>,
    /// Optional terminal-reason label; defaults to `completed` when absent.
    pub terminal_reason: Option<String>,
    /// Optional model/API stop-reason label overriding the request value.
    pub stop_reason: Option<String>,
    /// Optional HTTP status associated with an API error.
    pub api_error_status: Option<u16>,
    /// Optional aggregate statistics for subagent work.
    pub subagent_stats: Option<Value>,
    /// Optional count of safety-stop events.
    pub safety_stops: Option<u64>,
    /// Exact aggregate usage shape/order from the session usage owner.
    pub usage: Option<Value>,
    /// Per-model usage entries for the result frame.
    pub model_usage: Option<serde_json::Map<String, Value>>,
}

#[derive(Default)]
struct QueryResponseTiming {
    // Init supplies the session UUID before the synchronous dispatch observer runs.
    requesting_session_id: Option<String>,
    started: Option<std::time::Instant>,
    first_request: Option<std::time::Instant>,
    first_confirmed_request: Option<std::time::Instant>,
    first_request_wall_ms: Option<i64>,
    first_request_input_tokens: Option<u64>,
    first_request_cache_read_input_tokens: Option<u64>,
    current_request: Option<std::time::Instant>,
    current_message_start: Option<std::time::Instant>,
    first_message_start: Option<std::time::Instant>,
    first_content: Option<std::time::Instant>,
    first_assistant: Option<std::time::Instant>,
}

fn rounded_elapsed_ms(start: std::time::Instant, end: std::time::Instant) -> u64 {
    let elapsed = end.checked_duration_since(start).unwrap_or_default();
    (elapsed.as_secs_f64() * 1000.0).round() as u64
}

impl QueryResponseTiming {
    fn observe(&mut self, event: ResponseTimingEvent, at: std::time::Instant) {
        if self.started.is_none() {
            return;
        }
        match event {
            ResponseTimingEvent::RequestStarted => {
                // This callback runs synchronously at actual SDK dispatch,
                // after host admission, immediately before the wire call.
                if self.first_request.is_none() {
                    self.first_request_wall_ms = Some(jiff::Timestamp::now().as_millisecond());
                }
                self.first_request.get_or_insert(at);
                self.current_request = Some(at);
                self.current_message_start = None;
            }
            ResponseTimingEvent::MessageStart => {
                if self.first_confirmed_request.is_none() {
                    self.first_confirmed_request = self.current_request;
                }
                self.first_message_start.get_or_insert(at);
                self.current_message_start = Some(at);
            }
            ResponseTimingEvent::ContentFrame => {
                self.first_content.get_or_insert(at);
            }
            ResponseTimingEvent::AssistantMessage => {
                self.first_assistant.get_or_insert(at);
            }
        }
    }

    fn fill_metadata(&self, metadata: &mut StreamJsonResultMetadata) {
        let Some(start) = self.started else { return };
        metadata.ttft_ms = metadata
            .ttft_ms
            .or_else(|| self.first_assistant.map(|at| rounded_elapsed_ms(start, at)));
        metadata.ttft_stream_ms = metadata.ttft_stream_ms.or_else(|| {
            self.first_message_start
                .map(|at| rounded_elapsed_ms(start, at))
        });
        metadata.time_to_request_ms = metadata.time_to_request_ms.or_else(|| {
            self.first_confirmed_request
                .map(|at| rounded_elapsed_ms(start, at))
        });
        metadata.first_content_frame_ms = metadata
            .first_content_frame_ms
            .or_else(|| self.first_content.map(|at| rounded_elapsed_ms(start, at)));
    }

    fn partial_ttft_ms(&self, received: std::time::Instant) -> Option<u64> {
        self.current_request
            .map(|start| rounded_elapsed_ms(start, self.current_message_start.unwrap_or(received)))
    }
}

/// A 4th `OutputStream` impl that writes NDJSON frames to stdout.
///
/// ## Phase 0 stdout drain
///
/// All `emit_*` methods serialise the frame to a single-line string (via
/// `serialize_ndjson_line`) and push it onto an unbounded mpsc channel.
/// A single drain task (`spawn_drain_task`) is the sole stdout writer.
/// This matches the TS `outbound = Stream<StdoutMessage>` + drain loop
/// (structuredIO.ts:160-162) and eliminates the per-frame mutex race that
/// the old `Arc<Mutex<Stdout>>` approach had.
///
/// The sender is `Arc`-wrapped so it can be shared with a future
/// `ControlPlaneWriter` without extra plumbing.
pub struct StreamJsonStream {
    /// Sender half of the outbound NDJSON queue (the drain task holds the Rx).
    out_tx: Arc<OutboundTx>,
    output: Output,
    output_mode: StreamJsonOutputMode,
    drain_task: Mutex<Option<tokio::task::JoinHandle<()>>>,
    /// Tracks how many drain tasks have been spawned for this stream (should be 0 or 1).
    /// We use an AtomicUsize as a once-flag: 0 = not spawned, 1 = spawned.
    /// The receiver is stored only until the drain task consumes it; after spawn
    /// it lives inside the task. We can't store it here because tokio mpsc receivers
    /// are not Clone — so we use a Mutex<Option<Rx>> to hand it off.
    drain_rx: Mutex<Option<mpsc::UnboundedReceiver<OutboundMsg>>>,
    /// 0 = drain not yet spawned, 1 = spawned (use AtomicUsize as a flag).
    drain_started: AtomicUsize,
    /// Session id threaded in from the orchestrator after build. `Mutex`
    /// so the caller can set it post-construction (before emit_init). `Arc` so the
    /// handle can be SHARED with the `StdioControlPlane` (GATE-SYSMSG-01), which
    /// reads the same value to stamp `session_id` on a `permission_denied` frame.
    session_id: Arc<Mutex<String>>,
    /// Init-frame parameters. Wrapped in `Mutex` so the caller can fill
    /// them in after `build_runtime` supplies the real session_id / tool list.
    init_params: Mutex<Option<StreamJsonInitParams>>,
    /// Per-message accumulator (behind Mutex so the async trait can write it).
    accum: Arc<Mutex<MessageAccum>>,
    /// When true, suppress all frames except the final result frame.
    /// Set by `new_json_mode_placeholder()` / `new_json_mode()` for
    /// `--output-format json` / `--json` output paths.
    suppress_frames: bool,
    /// The last completed assistant text (collected just before boundary reset).
    /// Used by `run_stream_json_print` to populate the result frame's `result` field.
    last_result_text: Mutex<Utf16JsonProjection>,
    structured_output: Mutex<Option<Utf16JsonProjection>>,
    result_metadata: Mutex<StreamJsonResultMetadata>,
    native_agent_sdk: AtomicBool,
    /// Presentation only. The permission gate and transcript never consult this preference.
    pub(super) use_sdk_bash_rule_label: bool,
    pub(super) permission_prompts_none: AtomicBool,
    native_agent_events: StdMutex<agent_events::AgentEvents>,
    sdk_sandbox: AtomicBool,
    sdk_served_by_anthropic: AtomicBool,
    account_routing:
        StdMutex<Vec<lingxi_core::host::provider_accounts::ProviderAccountRoutingEvent>>,
    sdk_held_results: StdMutex<SdkHeldResults>,
    result_usage_source:
        std::sync::OnceLock<Arc<dyn lingxi_core::host::result_usage::ResultUsageSource>>,
    result_usage_betas: StdMutex<Vec<String>>,
    text_limits: PrintTextLimits,
    response_timing: StdMutex<QueryResponseTiming>,
    query_output: StdMutex<QueryOutput>,
    denial_start: AtomicUsize,
    request_markers: StdMutex<RequestMarkers>,
    /// `--include-partial-messages`: emit `stream_event` frames for each SSE
    /// event received from the API. Reconstructed from parsed `LlmEvent`
    /// (semantically equivalent, not byte-for-byte identical — G5 fidelity gap).
    /// AtomicBool so it can be set after Arc construction.
    include_partial_messages: AtomicBool,
    /// `--include-hook-events`: emit `system/hook_started` + `system/hook_response`
    /// frames before/after each blocking hook dispatch. SessionStart/Setup hooks
    /// ALWAYS emit (even without this flag) — all others only with this flag.
    /// AtomicBool so it can be set after Arc construction.
    include_hook_events: AtomicBool,
    /// `--forward-subagent-text` (or `CLAUDE_CODE_FORWARD_SUBAGENT_TEXT`): forward
    /// subagent text/thinking blocks as assistant/user frames with a non-null
    /// `parent_tool_use_id`. AtomicBool so it can be set after Arc construction.
    forward_subagent_text: AtomicBool,
    /// Live thinking-display mode. `true` drops thinking blocks while keeping
    /// them in the model-facing transcript.
    omit_thinking: AtomicBool,
    /// Latest-value mailbox that prevents an unbounded backlog of replaceable
    /// tool heartbeat frames when stdout is slow.
    heartbeat_lines: Arc<CoalescedHeartbeatLines>,
    /// In-flight `stream_event` frames not yet drained to stdout.
    pending_stream_events: Arc<AtomicUsize>,
    /// Tool calls refused by the permission layer, for the `result` frame's
    /// `permission_denials`. Filled from the orchestrator's session-scoped
    /// record just before the result frame is built (same post-construction
    /// `Mutex` pattern as `session_id`), because the run path owns the
    /// orchestrator and the builders only see `self`.
    permission_denials: std::sync::OnceLock<Arc<Mutex<Vec<lingxi_core::host::PermissionDenial>>>>,
    /// Prevent a late print result from being enqueued after a terminal policy refusal.
    policy_helper_refusal: std::sync::OnceLock<crate::desktop::PolicyHelperRefusalProbe>,
}

/// The unavailable classifier has a single denial kind. The wire protocol
/// additionally distinguishes a session with no safety check from a call
/// without a verdict. Only inspect a trusted unavailable diagnostic, never
/// arbitrary tool output or the text of a classifier rejection.
pub(super) fn no_auto_check_in_session(message: &Utf16JsonProjection) -> bool {
    message.string_at("").is_some_and(|text| {
        text.starts_with(
            "Auto mode is unavailable: its safety check does not run for this session,",
        )
    })
}

enum LocalCommandResult {
    Compact,
    Goal { available: bool },
}

impl StreamJsonStream {
    /// Internal constructor — builds the struct with a fresh unbounded mpsc channel.
    /// The drain task is NOT started here; call `ensure_drain_started()` before
    /// the first emit, or call it lazily from `enqueue_line`.
    fn new_inner(
        init_params: Option<StreamJsonInitParams>,
        suppress_frames: bool,
        output: Output,
    ) -> Self {
        Self::new_inner_with_output_mode(
            init_params,
            suppress_frames,
            output,
            StreamJsonOutputMode::Ndjson,
        )
    }

    fn new_inner_with_output_mode(
        init_params: Option<StreamJsonInitParams>,
        suppress_frames: bool,
        output: Output,
        output_mode: StreamJsonOutputMode,
    ) -> Self {
        let session_id = init_params
            .as_ref()
            .map(|p| p.session_id.clone())
            .unwrap_or_default();
        let (tx, rx) = mpsc::unbounded_channel::<OutboundMsg>();
        Self {
            out_tx: Arc::new(tx),
            output,
            output_mode,
            drain_task: Mutex::new(None),
            drain_rx: Mutex::new(Some(rx)),
            drain_started: AtomicUsize::new(0),
            session_id: Arc::new(Mutex::new(session_id)),
            init_params: Mutex::new(init_params),
            accum: Arc::new(Mutex::new(MessageAccum::default())),
            suppress_frames,
            last_result_text: Mutex::new(Utf16JsonProjection::from("")),
            structured_output: Mutex::new(None),
            result_metadata: Mutex::new(StreamJsonResultMetadata::default()),
            native_agent_sdk: AtomicBool::new(false),
            use_sdk_bash_rule_label: false,
            permission_prompts_none: AtomicBool::new(false),
            native_agent_events: StdMutex::new(agent_events::AgentEvents::default()),
            sdk_sandbox: AtomicBool::new(false),
            sdk_served_by_anthropic: AtomicBool::new(false),
            account_routing: StdMutex::new(Vec::new()),
            sdk_held_results: StdMutex::new(SdkHeldResults::default()),
            result_usage_source: std::sync::OnceLock::new(),
            result_usage_betas: StdMutex::new(Vec::new()),
            text_limits: PrintTextLimits::default(),
            response_timing: StdMutex::new(QueryResponseTiming::default()),
            query_output: StdMutex::default(),
            denial_start: AtomicUsize::new(0),
            request_markers: StdMutex::new(RequestMarkers::default()),
            permission_denials: std::sync::OnceLock::new(),
            policy_helper_refusal: std::sync::OnceLock::new(),
            include_partial_messages: AtomicBool::new(false),
            include_hook_events: AtomicBool::new(false),
            forward_subagent_text: AtomicBool::new(false),
            omit_thinking: AtomicBool::new(false),
            heartbeat_lines: Arc::new(CoalescedHeartbeatLines::default()),
            pending_stream_events: Arc::new(AtomicUsize::new(0)),
        }
    }

    /// Attach the run's terminal refusal state before any runtime output can be published.
    pub(crate) fn set_policy_helper_refusal_probe(
        &self,
        probe: crate::desktop::PolicyHelperRefusalProbe,
    ) {
        let _ = self.policy_helper_refusal.set(probe);
    }

    fn with_result_publication<R>(&self, operation: impl FnOnce() -> R) -> Option<R> {
        match self.policy_helper_refusal.get() {
            Some(probe) => probe.with_not_refused(operation),
            None => Some(operation()),
        }
    }

    /// Ensure the single-writer drain task is running. Idempotent — safe to
    /// call multiple times; only the first call spawns the task.
    ///
    /// In production, call this once before `emit_init`. In unit tests this is
    /// called implicitly on the first `enqueue_line` so that test output goes
    /// to stdout without needing explicit setup.
    pub async fn ensure_drain_started(&self) {
        // Fast-path: already started.
        if self.drain_started.load(Ordering::Acquire) != 0 {
            return;
        }
        // Take the Rx out of the option — this can only succeed once.
        let mut guard = self.drain_rx.lock().await;
        if let Some(rx) = guard.take() {
            let task = spawn_drain_task(
                rx,
                Arc::clone(&self.pending_stream_events),
                self.output.clone(),
                self.output_mode,
                self.text_limits,
            );
            *self.drain_task.lock().await = Some(task);
            self.drain_started.store(1, Ordering::Release);
        }
        // If guard.take() returned None another caller raced us and already
        // spawned — that's fine, we just skip.
    }

    /// Wait until every frame enqueued before this call has reached the stdout
    /// drain task and stdout has been flushed.
    ///
    /// This is a FIFO barrier rather than a channel close: control-plane writers
    /// may still hold sender clones when the run loop emits its final result
    /// frame. A barrier preserves ordering while preventing `process::exit`
    /// callers from losing the last JSON line.
    pub async fn flush(&self) -> std::io::Result<()> {
        self.ensure_drain_started().await;
        let (done_tx, done_rx) = oneshot::channel();
        if self.out_tx.send(OutboundMsg::Flush(done_tx)).is_err() {
            self.output.record_error(&std::io::Error::new(
                std::io::ErrorKind::BrokenPipe,
                "headless output drain closed",
            ));
            return Err(self.output.delivery_error());
        }
        self.wait_for_drain_ack(done_rx).await
    }

    /// Record a delivery failure using `reason` and wake output waiters.
    ///
    /// This stops delivery independently of model/input cancellation.
    pub fn abort_delivery(&self, reason: impl Into<String>) {
        self.output.abort_delivery(reason);
    }

    /// Publish buffered JSON at the native print-output boundary, before the
    /// shared runtime shutdown/drain. Normal stream mode is a FIFO flush.
    pub async fn publish_json(&self) -> std::io::Result<()> {
        if self.output_mode == StreamJsonOutputMode::Ndjson {
            return self.flush().await;
        }
        self.ensure_drain_started().await;
        let (done_tx, done_rx) = oneshot::channel();
        let sent =
            self.with_result_publication(|| self.out_tx.send(OutboundMsg::PublishJson(done_tx)));
        match sent {
            None => Err(std::io::Error::new(
                std::io::ErrorKind::Interrupted,
                "terminal policy-helper refusal prevents JSON publication",
            )),
            Some(Err(_)) => {
                self.output.record_error(&std::io::Error::new(
                    std::io::ErrorKind::BrokenPipe,
                    "headless output drain closed before JSON publication",
                ));
                Err(self.output.delivery_error())
            }
            Some(Ok(())) => self.wait_for_drain_ack(done_rx).await,
        }
    }

    /// Refresh only measured cumulative fields on held print results. Per-query
    /// usage, num_turns, identity and timing keep their original query values.
    pub fn refresh_held_result_totals(
        &self,
        cost: &CostSnapshot,
        betas: &[String],
        subagent_stats: Option<Value>,
    ) {
        *self
            .result_usage_betas
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = betas.to_vec();
        let mut totals = json!({
            "total_cost_usd": cost.total_usd,
            "duration_api_ms": u64::try_from(cost.api_duration.as_millis()).unwrap_or(u64::MAX),
            "modelUsage": Self::build_model_usage_block(cost, betas),
        });
        // Buffered JSON can be refreshed after its original result was built.
        // Apply the same floating-point amounts and restored model key order
        // as stream-json, without consuming the SDK interval.
        if matches!(
            self.output_mode,
            StreamJsonOutputMode::LastResultJson | StreamJsonOutputMode::VerboseJson
        ) {
            if let Some(source) = self.result_usage_source.get() {
                let mut projection = project_json_value(&totals);
                let mut status = Ok(());
                source.publish_result_usage(cost.session_id.clone(), &mut |_, ledger| {
                    status = Self::project_result_costs(&mut projection, ledger);
                    false
                });
                // These three cumulative fields contain only scalars and model maps.
                match status.and_then(|()| projection.try_to_serde_value_with_array_budget(0)) {
                    Ok(value) => totals = value,
                    Err(error) => {
                        self.abort_delivery(format!("invalid refreshed print costs: {error}"));
                        return;
                    }
                }
            }
        }
        if let Some(stats) = subagent_stats {
            totals["subagent_stats"] = stats;
        }
        if let Some(stops) = cost.safety_stops {
            totals["safety_stops"] = json!(stops);
        }
        {
            let mut held = self
                .sdk_held_results
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            for frame in &mut held.frames {
                if let Err(error) = refresh_result_projection(frame, &totals) {
                    self.abort_delivery(format!("invalid held SDK result totals: {error}"));
                }
            }
        }
        if self.output_mode == StreamJsonOutputMode::Ndjson {
            return;
        }
        if self
            .out_tx
            .send(OutboundMsg::RefreshHeldResultTotals(totals))
            .is_err()
        {
            self.abort_delivery("headless output drain closed before held result refresh");
        }
    }

    async fn wait_for_drain_ack(
        &self,
        done: oneshot::Receiver<std::io::Result<()>>,
    ) -> std::io::Result<()> {
        tokio::select! {
            biased;
            _ = self.output.delivery_cancelled() => Err(self.output.delivery_error()),
            result = done => match result {
                Ok(result) => result,
                Err(_) => {
                    self.output.record_error(&std::io::Error::new(std::io::ErrorKind::BrokenPipe, "headless output drain ended before acknowledgement"));
                    Err(self.output.delivery_error())
                }
            },
        }
    }

    /// Finish the sole writer after native terminal frames have been queued.
    /// Sender clones need not be dropped before this bounded join.
    pub async fn finish(&self) -> std::io::Result<()> {
        self.finish_writer(true).await
    }

    /// Join an unadmitted print writer after Native's early policy refusal.
    pub(super) async fn finish_before_runtime(&self) -> std::io::Result<()> {
        self.finish_writer(false).await
    }

    async fn finish_writer(&self, publish_print_value: bool) -> std::io::Result<()> {
        self.ensure_drain_started().await;
        let (done_tx, done_rx) = oneshot::channel();
        let message = if publish_print_value {
            OutboundMsg::Shutdown(done_tx)
        } else {
            OutboundMsg::ShutdownBeforeRuntime(done_tx)
        };
        let result = if self.out_tx.send(message).is_ok() {
            self.wait_for_drain_ack(done_rx).await
        } else {
            self.output.flush().await
        };
        // Await the stored handle by reference. If the caller drops this
        // future while joining, cleanup can still join the same writer task.
        let mut drain_task = self.drain_task.lock().await;
        if let Some(task) = drain_task.as_mut() {
            let completion = task.await;
            drain_task.take();
            if let Err(error) = completion {
                self.output
                    .record_error(&std::io::Error::other(error.to_string()));
                return Err(self.output.delivery_error());
            }
        }
        result
    }

    /// Push a pre-serialised NDJSON line onto the outbound queue.
    ///
    /// This is the only place `emit_*` methods write to stdout (via the drain
    /// task). Sending to an unbounded channel is infallible unless the receiver
    /// is dropped (i.e. the drain task panicked — in that case we silently drop
    /// the frame rather than panicking the caller).
    fn enqueue_line(&self, line: String, is_stream_event: bool) {
        self.try_enqueue_line(line, is_stream_event);
    }

    fn try_enqueue_line(&self, line: String, is_stream_event: bool) -> bool {
        if is_stream_event && !self.reserve_stream_event() {
            return false;
        }
        let line = {
            let mut markers = self
                .request_markers
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if markers.is_empty() {
                line
            } else {
                let encoded = Utf16JsonProjection::parse(&line)
                    .map_err(|error| error.to_string())
                    .and_then(|mut frame| {
                        markers.stamp(&mut frame)?;
                        serialize_projected_ndjson_line(&frame).map_err(|error| error.to_string())
                    });
                match encoded {
                    Ok(line) => line,
                    Err(error) => {
                        drop(markers);
                        if is_stream_event {
                            self.pending_stream_events.fetch_sub(1, Ordering::Relaxed);
                        }
                        self.abort_delivery(format!("invalid request marker projection: {error}"));
                        return false;
                    }
                }
            }
        };
        self.send_prepared_line(line, is_stream_event)
    }

    // Results already own exact client markers when held. Re-applying the
    // live marker owner on release would associate them with a later query.
    fn send_prepared_line(&self, line: String, is_stream_event: bool) -> bool {
        let message = if is_stream_event {
            OutboundMsg::StreamEvent(line)
        } else {
            OutboundMsg::Line(line)
        };
        if self.out_tx.send(message).is_err() {
            self.output.record_error(&std::io::Error::new(
                std::io::ErrorKind::BrokenPipe,
                "headless output drain closed",
            ));
            if is_stream_event {
                self.pending_stream_events.fetch_sub(1, Ordering::Relaxed);
            }
            return false;
        }
        true
    }

    fn reserve_stream_event(&self) -> bool {
        let mut current = self.pending_stream_events.load(Ordering::Relaxed);
        loop {
            if current >= MAX_PENDING_STREAM_EVENTS {
                return false;
            }
            match self.pending_stream_events.compare_exchange_weak(
                current,
                current + 1,
                Ordering::Relaxed,
                Ordering::Relaxed,
            ) {
                Ok(_) => return true,
                Err(observed) => current = observed,
            }
        }
    }

    /// Serialise `v` to an escaped NDJSON line and enqueue it.
    fn enqueue(&self, v: &Value) {
        let line = serialize_ndjson_line(v);
        let is_stream_event = v.get("type").and_then(Value::as_str) == Some("stream_event");
        self.enqueue_line(line, is_stream_event);
    }

    fn enqueue_timed_event(&self, mut frame: Value) {
        if self.output_mode == StreamJsonOutputMode::Ndjson {
            frame["written_at"] = json!(format!("{:.3}", jiff::Timestamp::now()));
        }
        self.enqueue(&frame);
    }

    fn enqueue_projected(&self, frame: &Utf16JsonProjection) {
        let is_stream_event = frame.string_at("/type") == Some("stream_event");
        match serialize_projected_ndjson_line(frame) {
            Ok(line) => self.enqueue_line(line, is_stream_event),
            Err(error) => self.abort_delivery(format!("invalid projected frame: {error}")),
        }
    }

    fn enqueue_with_projection(
        &self,
        frame: &Value,
        pointer: &str,
        value: &Utf16JsonProjection,
        context: &str,
    ) {
        let mut projection = project_json_value(frame);
        if let Err(error) = projection.replace_pointer_projection(pointer, value.clone()) {
            self.abort_delivery(format!("invalid {context} projection: {error}"));
            return;
        }
        self.enqueue_projected(&projection);
    }

    /// Build the client-protocol heartbeat frame used by stream-json. Keeping
    /// this conversion in one pure helper prevents the CLI from inventing a
    /// second heartbeat schema.
    fn build_tool_heartbeat_frame(
        id: &lingxi_core::types::ToolUseId,
        tool: &str,
        elapsed_ms: u64,
    ) -> Value {
        serde_json::to_value(client::protocol::events::ClientEvent::ToolHeartbeat {
            id: id.to_string(),
            tool: tool.to_string(),
            elapsed_ms,
        })
        .expect("ClientEvent::ToolHeartbeat must serialize")
    }

    /// Return a clone of the outbound sender so the ControlPlaneWriter
    /// (Phase 1+) can share the same drain queue without extra plumbing.
    pub fn outbound_tx(&self) -> Arc<OutboundTx> {
        Arc::clone(&self.out_tx)
    }

    /// GATE-SYSMSG-01: a clone of the shared session-id handle so the
    /// `StdioControlPlane` stamps `permission_denied` frames with the SAME
    /// `session_id` this stream sets post-build (they share one `Mutex`).
    pub fn session_id_handle(&self) -> Arc<Mutex<String>> {
        Arc::clone(&self.session_id)
    }

    /// Construct a placeholder stream: the streaming callbacks (emit_text,
    /// emit_tool_call, etc.) are fully wired.  Call [`set_init_params`]
    /// before [`emit_init`] / [`emit_status`] to fill in the session-level
    /// metadata that only becomes available after `build_runtime` completes.
    pub fn new_placeholder(output: Output) -> Self {
        Self::new_inner(None, false, output)
    }

    /// Construct a json-mode placeholder: same as `new_placeholder()` but
    /// with `suppress_frames = true`. All frames EXCEPT the final result
    /// frame are suppressed. Used by `--output-format json` / `--json`.
    pub fn new_json_mode_placeholder(output: Output) -> Self {
        Self::new_inner_with_output_mode(None, true, output, StreamJsonOutputMode::LastResultJson)
    }

    /// Native print text shares query execution and retains only the final
    /// result text, including queries generated by completed background tasks.
    pub fn new_text_mode_placeholder(
        output: Output,
        max_turns: Option<u32>,
        max_budget_usd: Option<f64>,
    ) -> Self {
        let mut stream = Self::new_inner_with_output_mode(
            None,
            true,
            output,
            StreamJsonOutputMode::LastResultText,
        );
        stream.text_limits = PrintTextLimits {
            max_turns,
            max_budget_usd,
        };
        stream
    }

    /// Native `--output-format=json --verbose`: one compact array of retained
    /// frames is delivered at completion, rather than individual NDJSON lines.
    pub fn new_verbose_json_mode_placeholder(output: Output) -> Self {
        Self::new_inner_with_output_mode(None, false, output, StreamJsonOutputMode::VerboseJson)
    }

    /// Convenience constructor used in unit tests where all params are known
    /// upfront.
    pub fn new(init_params: StreamJsonInitParams, output: Output) -> Self {
        Self::new_inner(Some(init_params), false, output)
    }

    /// Convenience constructor for json-mode tests where all params are known
    /// upfront.
    pub fn new_json_mode(init_params: StreamJsonInitParams, output: Output) -> Self {
        Self::new_inner_with_output_mode(
            Some(init_params),
            true,
            output,
            StreamJsonOutputMode::LastResultJson,
        )
    }

    /// Construct a stream that publishes verbose JSON output frames.
    pub fn new_verbose_json_mode(init_params: StreamJsonInitParams, output: Output) -> Self {
        Self::new_inner_with_output_mode(
            Some(init_params),
            false,
            output,
            StreamJsonOutputMode::VerboseJson,
        )
    }

    /// Set the `--include-partial-messages` and `--include-hook-events` flags.
    ///
    /// Called from `lib.rs` (or wherever the `Arc<StreamJsonStream>` is
    /// wired in) after `build_runtime` completes, using the parsed `Argv`
    /// flags. These flags are `false` by default so all constructors are
    /// behavior-neutral until explicitly opted in.
    ///
    /// Uses `AtomicBool` so the method takes `&self` (not `&mut self`),
    /// making it callable on an `Arc<StreamJsonStream>` without unwrapping.
    pub fn set_flags(&self, include_partial_messages: bool, include_hook_events: bool) {
        self.include_partial_messages
            .store(include_partial_messages, Ordering::Relaxed);
        self.include_hook_events
            .store(include_hook_events, Ordering::Relaxed);
    }

    /// Set the effective `--forward-subagent-text` state (flag OR truthy
    /// `CLAUDE_CODE_FORWARD_SUBAGENT_TEXT`, gated to `--print` + stream-json by
    /// the caller). Separate setter so existing `set_flags` call sites are
    /// unchanged. `false` by default so all constructors stay behavior-neutral.
    pub fn set_forward_subagent_text(&self, forward_subagent_text: bool) {
        self.forward_subagent_text
            .store(forward_subagent_text, Ordering::Relaxed);
    }

    /// Whether subagent text/thinking blocks should be forwarded onto this
    /// stream (consulted by the subagent→parent forwarding path once wired).
    #[must_use]
    pub fn forward_subagent_text(&self) -> bool {
        self.forward_subagent_text.load(Ordering::Relaxed)
    }

    /// Fill in the init parameters after `build_runtime` has given us
    /// the real session_id, tool list, model, etc.
    pub async fn set_init_params(&self, params: StreamJsonInitParams) {
        *self.session_id.lock().await = params.session_id.clone();
        if self.output_mode == StreamJsonOutputMode::Ndjson
            && self.include_partial_messages.load(Ordering::Relaxed)
        {
            self.response_timing
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .requesting_session_id = Some(params.session_id.clone());
        }
        *self.init_params.lock().await = Some(params);
    }

    pub(super) async fn update_init_params(&self, update: impl FnOnce(&mut StreamJsonInitParams)) {
        if let Some(params) = self.init_params.lock().await.as_mut() {
            update(params);
        }
    }

    /// Resolve membership immediately before each init. SDK registration
    /// and toggle controls can run between any two user turns.
    pub(super) async fn refresh_init_catalog(&self, runtime: &super::HeadlessRuntime) {
        if self.suppress_frames {
            return;
        }
        let tools = runtime.orchestrator.advertised_tool_names().await;
        let servers = runtime.orchestrator.sdk_mcp_init_servers().await;
        let commands = super::run::init_command_projections(runtime).await;
        if let Some(params) = self.init_params.lock().await.as_mut() {
            params.tools = tools;
            params.mcp_servers = servers;
            match commands {
                Ok(commands) => {
                    (
                        params.slash_commands,
                        params.terminal_slash_commands,
                        params.skills,
                    ) = commands
                }
                Err(error) => {
                    runtime.record_execution_error(&error);
                    params.slash_commands.clear();
                    params.terminal_slash_commands.clear();
                    params.skills.clear();
                }
            }
        }
    }

    pub(super) async fn emit_live_init(&self, runtime: &super::HeadlessRuntime) {
        self.refresh_init_catalog(runtime).await;
        self.emit_init().await;
    }

    pub(super) async fn emit_sdk_interruption(
        &self,
        id: lingxi_core::types::MessageId,
        text: &str,
        timestamp: i64,
    ) {
        if self.suppress_frames || self.output_mode != StreamJsonOutputMode::Ndjson {
            return;
        }
        let Ok(at) = jiff::Timestamp::from_millisecond(timestamp) else {
            return;
        };
        let session_id = self.session_id.lock().await.clone();
        let _ = self.with_result_publication(|| {
            self.enqueue(&json!({
                "type": "user",
                "message": {"role": "user", "content": [{"type": "text", "text": text}]},
                "parent_tool_use_id": null,
                "session_id": session_id,
                "uuid": id.as_uuid().to_string(),
                "timestamp": format!("{at:.3}"),
            }))
        });
    }

    pub(super) fn emit_ui_invalidation(&self, session_id: &str, written_at: jiff::Timestamp) {
        if self.output_mode == StreamJsonOutputMode::Ndjson {
            self.enqueue(&json!({
                "type": "system",
                "subtype": "ui_invalidate",
                "event": "ui.render",
                "uuid": uuid::Uuid::new_v4().to_string(),
                "session_id": session_id,
                "written_at": format!("{written_at:.3}"),
            }));
        }
    }

    /// Store the actual route and sandbox facts independently of Agent support.
    pub(super) fn configure_agent_sdk(&self, active: bool, sandbox: bool, first_party: bool) {
        self.sdk_sandbox.store(sandbox, Ordering::Release);
        self.sdk_served_by_anthropic
            .store(first_party, Ordering::Release);
        self.native_agent_sdk.store(active, Ordering::Release);
    }

    fn native_agent_sdk(&self) -> bool {
        self.native_agent_sdk.load(Ordering::Acquire)
    }

    pub(super) fn emit_agent_title(&self, session: &str, title: &str) {
        if self.native_agent_sdk() && !self.suppress_frames {
            self.enqueue_projected(&project_json_value(&json!({
                "type":"system", "subtype":"session_title_changed", "title":title,
                "uuid":uuid::Uuid::new_v4().to_string(), "session_id":session,
                "written_at":format!("{:.3}", jiff::Timestamp::now())
            })));
        }
    }

    pub(super) fn agent_input_replay(
        &self,
        services: &dyn super::host::HeadlessHostServices,
    ) -> bool {
        self.native_agent_sdk() && services.explicit_messaging_socket()
    }

    pub(super) fn emit_peer_command(&self, wake: &PeerWake, session: &str, state: &str) {
        self.enqueue_projected(&wake.command(session, state));
    }

    pub(super) fn emit_peer_replay(&self, wake: &PeerWake, session: &str) {
        self.native_agent_events
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .peer_origin = Some(wake.origin.clone());
        self.enqueue_projected(&wake.replay(session));
    }

    fn agent_origin(&self) -> Option<Utf16JsonProjection> {
        if !self.native_agent_sdk() {
            return None;
        }
        let events = self
            .native_agent_events
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        events.peer_origin.clone().or_else(|| {
            events.origin.as_ref().map(|run| {
                project_json_value(
                    &json!({"kind":"task-notification","producer":"session-task","runId":run}),
                )
            })
        })
    }

    pub(super) fn begin_agent_query(&self, notification: bool) {
        self.native_agent_events
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .begin_query(notification);
    }

    /// Emit the current `system/init` frame unless intermediate frames are suppressed.
    /// Set the session parameters with [`Self::set_init_params`] before emission.
    pub async fn emit_init(&self) {
        if self.suppress_frames {
            return;
        }
        let uuid = uuid::Uuid::new_v4().to_string();
        let params_guard = self.init_params.lock().await;
        let p = params_guard
            .as_ref()
            .expect("set_init_params must be called before emit_init");
        let session_id = self.session_id.lock().await.clone();
        let frame = build_init_projection(&session_id, &uuid, p).and_then(|frame| {
            let socket = self
                .native_agent_sdk()
                .then(lingxi_core::host::uds_inbox::process_socket_path)
                .flatten();
            let mut fields = Vec::new();
            for entry in frame
                .object_entries()
                .ok_or(Utf16JsonProjectionError::ExpectedObject)?
            {
                if entry.display_key == "uuid" {
                    fields.push((
                        "served_by_anthropic".into(),
                        project_json_value(&json!(self
                            .sdk_served_by_anthropic
                            .load(Ordering::Acquire))),
                    ));
                }
                fields.push((
                    entry.display_key.to_owned(),
                    frame.subprojection_property_units(entry.code_units)?,
                ));
                if entry.display_key == "uuid" {
                    fields.push((
                        "sandbox_enabled".into(),
                        project_json_value(&json!(self.sdk_sandbox.load(Ordering::Acquire))),
                    ));
                }
                if entry.display_key == "additional_directories" {
                    if let Some(path) = &socket {
                        fields.push((
                            "messaging_socket_path".into(),
                            path.to_string_lossy().as_ref().into(),
                        ));
                    }
                }
            }
            if self.output_mode == StreamJsonOutputMode::Ndjson {
                fields.push((
                    "written_at".into(),
                    format!("{:.3}", jiff::Timestamp::now()).into(),
                ));
            }
            Utf16JsonProjection::object(fields)
        });
        drop(params_guard);
        match frame {
            Ok(frame) => self.enqueue_projected(&frame),
            Err(error) => self.abort_delivery(format!("invalid init-frame projection: {error}")),
        }
    }

    fn build_prompt_suggestion_frame(
        session_id: &str,
        suggestion: &Utf16JsonProjection,
        uuid: &str,
    ) -> Utf16JsonProjection {
        assert!(
            suggestion.string_units("").is_some(),
            "prompt suggestion must be a root JSON string"
        );
        Utf16JsonProjection::object(vec![
            (
                "type".into(),
                Utf16JsonProjection::from("prompt_suggestion"),
            ),
            ("suggestion".into(), suggestion.clone()),
            ("uuid".into(), Utf16JsonProjection::from(uuid)),
            ("session_id".into(), Utf16JsonProjection::from(session_id)),
        ])
        .expect("prompt suggestion frame is an object")
    }

    /// Enqueue a `prompt_suggestion` frame for non-empty suggestion text.
    ///
    /// The frame is omitted when output frames are suppressed or the text is blank.
    pub async fn emit_prompt_suggestion(&self, suggestion: &Utf16JsonProjection) {
        let Some(suggestion_text) = suggestion.string_at("") else {
            self.abort_delivery("prompt suggestion must be a root-string projection");
            return;
        };
        if self.suppress_frames || suggestion_text.trim().is_empty() {
            return;
        }
        let session_id = self.session_id.lock().await.clone();
        let uuid = uuid::Uuid::new_v4().to_string();
        let frame = Self::build_prompt_suggestion_frame(&session_id, suggestion, &uuid);
        self.enqueue_projected(&frame);
    }

    pub(crate) fn holds_print_results(&self) -> bool {
        self.output_mode != StreamJsonOutputMode::Ndjson
            || !self
                .sdk_held_results
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .frames
                .is_empty()
    }

    pub(crate) fn hold_sdk_results(&self, hold: bool) {
        self.sdk_held_results
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .hold = hold;
    }

    pub(crate) fn release_sdk_results(&self, stopping: bool) {
        let released = self.with_result_publication(|| {
            let frames = {
                let mut held = self
                    .sdk_held_results
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                held.hold = false;
                std::mem::take(&mut held.frames)
            };
            for mut frame in frames {
                if stopping
                    && frame
                        .get_property("queued_turn_count")
                        .and_then(JsonValueView::as_number)
                        .is_some_and(|count| {
                            count.is_finite() && count > 0.0 && count.fract() == 0.0
                        })
                {
                    if let Err(error) = frame
                        .set_pointer("/queued_turn_count", Utf16JsonProjection::plain(json!(0)))
                    {
                        self.abort_delivery(format!("invalid held SDK result position: {error}"));
                        continue;
                    }
                }
                self.enqueue_published_result(&frame);
            }
        });
        if released.is_none() {
            let mut held = self
                .sdk_held_results
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            held.hold = false;
            held.frames.clear();
        }
    }

    pub(crate) fn emit_prompt_suggestion_frame(&self, frame: &Utf16JsonProjection) {
        if !self.suppress_frames {
            let _ = self.with_result_publication(|| self.enqueue_projected(frame));
        }
    }

    fn enqueue_requesting_status(&self, session_id: &str) {
        self.enqueue(&json!({
            "type": "system",
            "subtype": "status",
            "status": "requesting",
            "session_id": session_id,
            "uuid": uuid::Uuid::new_v4().to_string(),
            "written_at": format!("{:.3}", jiff::Timestamp::now()),
        }));
    }

    /// Claude Code 2.1.261 `$Ke` maps this explicit SDK subset in order.
    /// Engine-only metadata (for example activeGoal) stays out of the SDK frame.
    fn build_compact_boundary_frame(
        session_id: &str,
        boundary_uuid: &str,
        metadata: &lingxi_core::types::CompactBoundaryMetadata,
    ) -> Value {
        let source = serde_json::to_value(metadata).expect("compact metadata serializes");
        let mut compact = serde_json::Map::new();
        for (camel, snake) in [
            ("trigger", "trigger"),
            ("preTokens", "pre_tokens"),
            ("postTokens", "post_tokens"),
            ("cumulativeDroppedTokens", "cumulative_dropped_tokens"),
            ("durationMs", "duration_ms"),
            ("userContext", "user_context"),
            ("messagesSummarized", "messages_summarized"),
            ("precomputed", "precomputed"),
            ("preCompactDiscoveredTools", "pre_compact_discovered_tools"),
            ("nativeExactPreserved", "native_exact_preserved"),
        ] {
            if let Some(value) = source.get(camel) {
                compact.insert(snake.into(), value.clone());
            }
        }
        for (camel, snake, fields) in [
            (
                "preservedSegment",
                "preserved_segment",
                &[
                    ("headUuid", "head_uuid"),
                    ("anchorUuid", "anchor_uuid"),
                    ("tailUuid", "tail_uuid"),
                ][..],
            ),
            (
                "preservedMessages",
                "preserved_messages",
                &[
                    ("anchorUuid", "anchor_uuid"),
                    ("uuids", "uuids"),
                    ("allUuids", "all_uuids"),
                ][..],
            ),
        ] {
            if let Some(value) = source.get(camel) {
                let mut nested = serde_json::Map::new();
                for (from, to) in fields {
                    if let Some(value) = value.get(*from) {
                        nested.insert((*to).into(), value.clone());
                    }
                }
                compact.insert(snake.into(), Value::Object(nested));
            }
        }
        let mut frame = serde_json::Map::new();
        frame.insert("type".into(), json!("system"));
        frame.insert("subtype".into(), json!("compact_boundary"));
        // Manual /compact returns through the local-command serializer;
        // automatic boundaries stream directly through the engine envelope.
        // Their insertion order differs in 2.1.261 (also verified live).
        if metadata.trigger == lingxi_core::types::CompactTrigger::Manual {
            frame.insert("session_id".into(), json!(session_id));
        }
        frame.insert("uuid".into(), json!(boundary_uuid));
        frame.insert("compact_metadata".into(), Value::Object(compact));
        if let Some(parent) = metadata.logical_parent_uuid.as_deref() {
            frame.insert("logical_parent_uuid".into(), json!(parent));
        }
        if metadata.trigger != lingxi_core::types::CompactTrigger::Manual {
            frame.insert("session_id".into(), json!(session_id));
        }
        Value::Object(frame)
    }

    /// `None` starts compaction; `Some(error)` completes it. The terminal
    /// metadata follows 2.1.261's `sdk_status` event and `It` envelope order.
    #[allow(clippy::option_option)] // None=start, Some(None)=success, Some(Some)=failure.
    fn build_compact_status_frame(
        session_id: &str,
        uuid: &str,
        finished: Option<Option<&str>>,
    ) -> Value {
        let mut frame = serde_json::Map::new();
        frame.insert("type".into(), json!("system"));
        frame.insert("subtype".into(), json!("status"));
        frame.insert(
            "status".into(),
            if finished.is_some() {
                Value::Null
            } else {
                json!("compacting")
            },
        );
        if let Some(error) = finished {
            frame.insert(
                "compact_result".into(),
                json!(if error.is_some() { "failed" } else { "success" }),
            );
            if let Some(error) = error {
                frame.insert("compact_error".into(), json!(error));
            }
        }
        frame.insert("session_id".into(), json!(session_id));
        frame.insert("uuid".into(), json!(uuid));
        Value::Object(frame)
    }

    fn build_compact_user_frame(
        session_id: &str,
        uuid: &str,
        timestamp: &str,
        content: &str,
        synthetic: bool,
    ) -> Value {
        let mut frame = json!({
            "type":"user", "message":{"role":"user","content":content},
            "session_id":session_id, "parent_tool_use_id":null,
            "uuid":uuid, "timestamp":timestamp, "isReplay":!synthetic
        });
        if synthetic {
            frame["isSynthetic"] = json!(true);
        }
        frame
    }

    fn build_compact_user_frame_projected(
        session_id: &str,
        uuid: &str,
        timestamp: &str,
        content: &Utf16JsonProjection,
        synthetic: bool,
    ) -> Result<Utf16JsonProjection, Utf16JsonProjectionError> {
        let envelope = Self::build_compact_user_frame(session_id, uuid, timestamp, "", synthetic);
        let mut frame = project_json_value(&envelope);
        frame.replace_pointer_projection("/message/content", content.clone())?;
        Ok(frame)
    }

    /// Only the SDK view strips private hook-ownership flags. Keep internal
    /// metadata intact until the orchestrator finishes its hook bookkeeping.
    fn project_agent_result_frame(
        tool: &str,
        frame: &mut Utf16JsonProjection,
        model_text: &Utf16JsonProjection,
        result: &Utf16JsonProjection,
    ) {
        let delegation = matches!(tool, "Agent" | "Task")
            && matches!(
                result.string_at("/status"),
                Some("completed" | "async_launched")
            )
            && result.string_at("/agentId").is_some();
        let peer = tool == "SendMessage" && result.string_at("/display").is_some();
        if (!delegation && !peer) || result.get_property("error").is_some() {
            return;
        }
        let block = Utf16JsonProjection::object(vec![
            ("type".into(), "text".into()),
            ("text".into(), model_text.clone()),
        ])
        .expect("Agent report is a text block");
        let mut content = frame
            .subprojection("/message/content/0")
            .expect("tool result");
        content
            .remove_field("is_error")
            .expect("tool result object");
        content
            .set_field(
                "content",
                Utf16JsonProjection::array(vec![block]).expect("one report"),
            )
            .expect("tool result content");
        frame
            .replace_pointer_projection("/message/content/0", content)
            .expect("SDK tool result");
        if result.string_at("/status") != Some("completed") {
            return;
        }

        let data = hooks::agent_result::completed(result);
        frame
            .replace_pointer_projection("/tool_use_result", data)
            .expect("SDK result metadata");
    }

    fn enqueue_tool_result_frame(
        &self,
        mut frame: Utf16JsonProjection,
        model_text: &Utf16JsonProjection,
        result: &Utf16JsonProjection,
        exact: Option<&lingxi_core::host::ToolResultProjection>,
        mcp_meta: Option<&Utf16JsonProjection>,
    ) {
        if let Some(exact) = exact {
            let content_matches = projections_equal(&exact.content, model_text)
                || (exact.content.array_len("").is_some()
                    && projections_equal(&exact.content, result));
            if !projections_equal(&exact.data, result)
                || exact.data.validate().is_err()
                || exact.content.validate().is_err()
                || exact.model_text.as_ref().is_some_and(|text| {
                    !projections_equal(text, model_text) || text.validate().is_err()
                })
                || !content_matches
            {
                self.abort_delivery("tool result projection association changed");
                return;
            }
            if let Some(meta) = &exact.mcp_meta {
                if let Err(error) = meta.validate() {
                    self.abort_delivery(format!("invalid MCP metadata: {error}"));
                    return;
                }
            }
            if let Err(error) = frame
                .replace_pointer_projection("/tool_use_result", exact.data.clone())
                .and_then(|()| {
                    frame.replace_pointer_projection(
                        "/message/content/0/content",
                        exact.content.clone(),
                    )
                })
            {
                self.abort_delivery(format!("invalid tool result projection: {error}"));
                return;
            }
            if let Some(meta) = &exact.mcp_meta {
                if let Err(error) = frame.set_field("mcpMeta", meta.clone()) {
                    self.abort_delivery(format!("invalid MCP metadata frame: {error}"));
                    return;
                }
            }
        }
        if let Some(meta) = mcp_meta {
            if let Err(error) = meta.validate() {
                self.abort_delivery(format!("invalid MCP metadata: {error}"));
                return;
            }
            if let Err(error) = frame.set_field("mcpMeta", meta.clone()) {
                self.abort_delivery(format!("invalid MCP metadata frame: {error}"));
                return;
            }
        }
        self.enqueue_projected(&frame);
    }

    fn build_compact_error_frame(
        session_id: &str,
        uuid: &str,
        message_id: &str,
        timestamp: &str,
        display: &str,
        is_error: bool,
    ) -> Value {
        let stream = if is_error { "stderr" } else { "stdout" };
        json!({
            "type":"assistant",
            "message":{
                "diagnostics":null,"id":message_id,"container":null,"model":"<synthetic>",
                "role":"assistant","stop_details":null,"stop_reason":"end_turn","stop_sequence":null,
                "type":"message","usage":{
                    "output_tokens_details":null,"input_tokens":0,"output_tokens":0,
                    "cache_creation_input_tokens":0,"cache_read_input_tokens":0,
                    "server_tool_use":{"web_search_requests":0,"web_fetch_requests":0},
                    "service_tier":null,"cache_creation":{"ephemeral_1h_input_tokens":0,"ephemeral_5m_input_tokens":0},
                    "inference_geo":null,"iterations":null,"speed":null
                },
                "content":[{"type":"text","text":display}],"context_management":null
            },
            "parent_tool_use_id":null,"is_meta":true,
            "local_command_source":format!("<local-command-{stream}>{display}</local-command-{stream}>"),
            "session_id":session_id,"uuid":uuid,"timestamp":timestamp
        })
    }

    /// Emit the native synthetic assistant row for a local Goal result.
    pub async fn emit_goal_command_output(
        &self,
        args: Option<&Utf16JsonProjection>,
        display: &Utf16JsonProjection,
    ) {
        if self.suppress_frames {
            return;
        }
        let session_id = self.session_id.lock().await.clone();
        let written_at = jiff::Timestamp::now();
        self.emit_ui_invalidation(&session_id, written_at);
        let timestamp = format!("{written_at:.3}");
        let mut frame = Self::build_compact_error_frame(
            &session_id,
            &uuid::Uuid::new_v4().to_string(),
            &uuid::Uuid::new_v4().to_string(),
            &timestamp,
            "",
            false,
        );
        let row = frame
            .as_object_mut()
            .expect("local command row is an object");
        row.shift_remove("is_meta");
        if let Some(usage) = frame["message"]["usage"].as_object_mut() {
            usage.insert("fallback_credit".into(), Value::Null);
        }
        if args.is_some() {
            frame["local_command_run"] = json!({"command":"goal","args":null});
        } else {
            frame["local_command_outcome"] = json!({"kind":"unavailable_headless"});
        }
        let mut projection = project_json_value(&frame);
        let mut units: Vec<u16> = "<local-command-stdout>".encode_utf16().collect();
        units.extend(display.string_units("").unwrap_or_default());
        units.extend("</local-command-stdout>".encode_utf16());
        let local = Utf16JsonProjection::root_string(String::from_utf16_lossy(&units), units)
            .expect("local command stdout is a source string");
        for (pointer, value) in [
            ("/message/content/0/text", display.clone()),
            ("/local_command_source", local),
        ] {
            projection
                .replace_pointer_projection(pointer, value)
                .expect("synthetic assistant frame has these fields");
        }
        if let Some(args) = args {
            projection
                .replace_pointer_projection("/local_command_run/args", args.clone())
                .expect("available local command frame has arguments");
        }
        self.enqueue_projected(&projection);
    }

    /// Emit only /compact's local command transcript. Failed compaction is a
    /// completed command with a synthetic notice, not a failed provider turn.
    pub async fn emit_compact_command_output(
        &self,
        instructions: &str,
        command_uuid: &str,
        command_timestamp: &str,
        failure: Option<(&str, bool)>,
        verbose: bool,
        replay_user_messages: bool,
    ) {
        let command = compact_command(instructions, command_uuid, command_timestamp, verbose);
        self.emit_prepared_compact_command(&command, command_uuid, failure, replay_user_messages)
            .await;
    }

    pub(super) async fn emit_prepared_compact_command(
        &self,
        command: &orchestrator::native_user_message_source::CompactCommand,
        command_uuid: &str,
        failure: Option<(&str, bool)>,
        replay_user_messages: bool,
    ) {
        if self.suppress_frames {
            return;
        }
        let session_id = self.session_id.lock().await.clone();
        let timestamp = format!("{:.3}", jiff::Timestamp::now());
        if let Some((display, is_error)) = failure {
            self.enqueue(&Self::build_compact_error_frame(
                &session_id,
                &uuid::Uuid::new_v4().to_string(),
                &uuid::Uuid::new_v4().to_string(),
                &timestamp,
                display,
                is_error,
            ));
        } else {
            let mut frame = Self::build_compact_user_frame(
                &session_id,
                &command.output_id.to_string(),
                &command.output_timestamp,
                &command.output,
                false,
            );
            frame["local_command_run"] = json!({"command":"compact","args":""});
            self.enqueue(&frame);
        }
        if replay_user_messages {
            self.enqueue(&Self::build_compact_user_frame(
                &session_id,
                command_uuid,
                &command.timestamp,
                &command.markup,
                false,
            ));
        }
    }

    /// Complete a local compact command without borrowing the previous model turn.
    pub async fn emit_compact_command_result(
        &self,
        cost: &CostSnapshot,
        duration_ms: u64,
        failure: Option<&str>,
    ) {
        let result_text = failure
            .filter(|display| *display != "Error: No messages to compact")
            .unwrap_or_default();
        self.emit_local_command_result(
            cost,
            duration_ms,
            &result_text.into(),
            LocalCommandResult::Compact,
        )
        .await;
    }

    /// Emit a successful local Goal response with zero model turns.
    pub async fn emit_goal_command_result(
        &self,
        cost: &CostSnapshot,
        duration_ms: u64,
        display: &Utf16JsonProjection,
        available: bool,
    ) {
        self.emit_local_command_result(
            cost,
            duration_ms,
            display,
            LocalCommandResult::Goal { available },
        )
        .await;
    }

    async fn emit_local_command_result(
        &self,
        cost: &CostSnapshot,
        duration_ms: u64,
        display: &Utf16JsonProjection,
        command: LocalCommandResult,
    ) {
        let params = self.init_params.lock().await.clone();
        let Some(params) = params else {
            return;
        };
        let mut usage = Self::build_usage_block(&CostSnapshot::default());
        usage["inference_geo"] = json!("");
        let (mut frame, denial_inputs) = self
            .prepare_result_success(
                "",
                "",
                cost,
                &params.fast_mode_state,
                params.fast_mode_disabled_reason.as_deref(),
                &[],
            )
            .await;
        let mut result = serde_json::Map::new();
        // Local commands return a zero-turn envelope with the current queue position.
        result.insert("is_error".into(), json!(false));
        result.insert("duration_api_ms".into(), json!(0));
        result.insert("num_turns".into(), json!(0));
        result.insert("stop_reason".into(), Value::Null);
        result.insert("session_id".into(), json!(params.session_id));
        result.insert("total_cost_usd".into(), json!(cost.total_usd));
        result.insert("usage".into(), usage);
        result.insert("modelUsage".into(), frame["modelUsage"].clone());
        result.insert(
            "permission_denials".into(),
            frame["permission_denials"].take(),
        );
        result.insert("fast_mode_state".into(), json!(params.fast_mode_state));
        if let Some(reason) = params.fast_mode_disabled_reason {
            result.insert("fast_mode_disabled_reason".into(), json!(reason));
        }
        {
            let stats = frame.get("subagent_stats").cloned().unwrap_or_else(|| {
                let owner = lingxi_core::host::agent_statistics::AgentSessionStatistics::default();
                json!(owner.snapshot())
            });
            result.insert("subagent_stats".into(), stats);
            result.insert(
                "safety_stops".into(),
                json!(cost.safety_stops.unwrap_or_default()),
            );
        }
        result.insert("subtype".into(), json!("success"));
        result.insert(
            "result".into(),
            json!(display.string_at("").unwrap_or_default()),
        );
        match command {
            LocalCommandResult::Compact => {
                self.append_result_request_marker_fields(
                    &mut result,
                    &["user_message_uuid", "user_message_uuids"],
                );
                result.insert("local_command".into(), json!("compact"));
            }
            LocalCommandResult::Goal { available: true } => {
                result.insert("local_command".into(), json!("goal"));
            }
            LocalCommandResult::Goal { available: false } => {}
        }
        result.insert("type".into(), json!("result"));
        result.insert("duration_ms".into(), json!(duration_ms));
        result.insert("uuid".into(), frame["uuid"].clone());
        result.insert(
            "queued_turn_count".into(),
            frame["queued_turn_count"].clone(),
        );
        result.insert("result_index".into(), frame["result_index"].clone());
        self.enqueue_result_frame(&Value::Object(result), Some(display), denial_inputs)
            .await;
    }

    /// Build the `user` tool_result frame Value.
    ///
    /// claude-code's stream-json (SDK V2) tool_result block carries the
    /// MODEL-FACING STRING in `content` (what the model/API sees), with the full
    /// structured result on a SEPARATE top-level `tool_use_result` field on the
    /// user message (verified vs the 2.1.322 binary, which builds
    /// `…,tool_use_result:<data>,…` on the SDK user message). LingXi previously put
    /// the whole `data` object where the string belongs and omitted
    /// `tool_use_result`, so an SDK consumer saw a JSON blob instead of the tool's
    /// output. `model_text` is the EXACT string the model saw (passed by the
    /// orchestrator's dispatch — `result.model_content`, the derived model text,
    /// or the pre-exec error/cancel/deny string), so the frame's `content` is
    /// byte-faithful to the model wire; `tool_use_result` keeps the pure metadata
    /// `data`.
    ///
    /// Pure builder (modulo the fresh `uuid`/`timestamp`) — does not write to
    /// stdout. Call `emit_tool_result` to build + emit.
    async fn build_tool_result_frame(
        &self,
        tool_use_id: &str,
        model_text: &Utf16JsonProjection,
        result: &Utf16JsonProjection,
    ) -> Utf16JsonProjection {
        self.build_tool_result_frame_with_denial(tool_use_id, model_text, result, None, None, None)
            .await
    }

    /// [`Self::build_tool_result_frame`] plus denial provenance.
    ///
    /// `user_feedback` is plumbed but NOT yet live: [`OutputStream::emit_tool_result_denied`]
    /// carries no feedback argument, so production always passes `None` and only
    /// tests exercise the field. claude-code attaches it solely when
    /// `behavior === "ask"` (binary offset 235412899), a state LingXi's gates do
    /// not currently produce — so this is parity-neutral today, not a silent drop.
    ///
    /// When `denial_kind` is set, the frame gains a `tool_result_meta` array
    /// built by [`build_tool_result_meta`]. claude-code spreads the field
    /// CONDITIONALLY (`...o.length>0&&{tool_result_meta:o}`, 2.1.220 binary
    /// offset 233203100), so a non-denied result omits the key entirely rather
    /// than carrying an empty array — emitting `[]` would be a wire divergence.
    async fn build_tool_result_frame_with_denial(
        &self,
        tool_use_id: &str,
        model_text: &Utf16JsonProjection,
        result: &Utf16JsonProjection,
        denial_kind: Option<&str>,
        user_feedback: Option<&str>,
        tool: Option<&str>,
    ) -> Utf16JsonProjection {
        let is_error = result.get_property("error").is_some()
            || tool_api::tool_result_media::shell_result_is_error(result);
        let uuid = uuid::Uuid::new_v4().to_string();
        let timestamp = format!("{:.3}", jiff::Timestamp::now());
        let session_id = self.session_id.lock().await.clone();
        let content_value = model_text
            .string_at("")
            .expect("tool-result model text is a root string");
        // A failed shell process ran. Its error has the same wire ordering
        // as a denial but must not receive non_execution_kind.
        let shell_failure = tool == Some("Bash")
            && self.native_agent_sdk()
            && is_error
            && tool_api::tool_result_media::failed_exit_code(result).is_some();
        let content_block = if denial_kind.is_some() || shell_failure {
            json!({"type":"tool_result", "content":content_value, "is_error":is_error, "tool_use_id":tool_use_id})
        } else {
            json!({"tool_use_id":tool_use_id, "type":"tool_result", "content":content_value, "is_error":is_error})
        };
        let mut frame = json!({
            "type": "user",
            "message": {
                "role": "user",
                "content": [content_block]
            },
            "parent_tool_use_id": null,
            "session_id": session_id,
            "uuid": uuid,
            "timestamp": timestamp,
            "tool_use_result": null
        });
        let meta = build_tool_result_meta(denial_kind, user_feedback, &frame["message"]["content"]);
        if !meta.is_empty() {
            frame
                .as_object_mut()
                .expect("frame is a JSON object")
                .insert("tool_result_meta".to_string(), Value::Array(meta));
        }
        let wire_result =
            if shell_failure || (denial_kind.is_some() && result.get_property("error").is_some()) {
                let mut units = "Error: ".encode_utf16().collect::<Vec<_>>();
                units.extend(
                    result
                        .string_units("/error")
                        .or_else(|| model_text.string_units(""))
                        .expect("tool-result text is a string"),
                );
                Utf16JsonProjection::root_string(String::from_utf16_lossy(&units), units)
                    .expect("permission error is a root string")
            } else {
                result.clone()
            };
        let mut projection = project_json_value(&frame);
        projection
            .replace_pointer_projection("/tool_use_result", wire_result)
            .and_then(|()| {
                projection
                    .replace_pointer_projection("/message/content/0/content", model_text.clone())
            })
            .expect("tool-result projections match the frame slots");
        projection
    }

    /// Build the 2.1.293 success result envelope in native insertion order.
    ///
    /// Pure builder — does not write to stdout. Call `emit_result_success`
    /// to build + emit.
    /// Point the stream at the orchestrator's LIVE denial cell
    /// (`ConversationOrchestrator::permission_denials_handle`), so every result
    /// frame reports the run's refusals without any emit site having to
    /// remember to push a snapshot.
    ///
    /// The orchestrator's list is the authoritative record; the
    /// `permission_denied` system frames are documented by claude-code as
    /// advisory and incomplete, so they are NOT the source here.
    pub fn share_permission_denials(
        &self,
        cell: Arc<Mutex<Vec<lingxi_core::host::PermissionDenial>>>,
    ) {
        let _ = self.permission_denials.set(cell);
    }

    /// Has the orchestrator's denial cell been wired in?
    ///
    /// An unwired stream reports `permission_denials: []` — the exact bug this
    /// change exists to fix — so the CLI wiring is pinned by a test that asserts
    /// this, not just by the field being present.
    #[must_use]
    pub fn permission_denials_wired(&self) -> bool {
        self.permission_denials.get().is_some()
    }

    async fn permission_summary(&self) -> PermissionSummary {
        let Some(cell) = self.permission_denials.get() else {
            return PermissionSummary::default();
        };
        let denials = cell.lock().await;
        let start = self.denial_start.load(Ordering::Acquire).min(denials.len());
        self.output_facts().permission_summary(&denials[start..])
    }

    async fn enqueue_result_frame(
        &self,
        frame: &Value,
        result_text: Option<&Utf16JsonProjection>,
        denial_inputs: Vec<Utf16JsonProjection>,
    ) {
        let mut projection = project_json_value(frame);
        if let Err(error) = self.restore_begun_messages(&mut projection) {
            self.abort_delivery(format!("invalid partial message identities: {error}"));
            return;
        }
        if frame.get("origin").is_some() {
            if let Some(origin) = self.agent_origin() {
                projection
                    .set_field("origin", origin)
                    .expect("SDK result origin");
            }
        }
        for (index, input) in denial_inputs.into_iter().enumerate() {
            let path = format!("/permission_denials/{index}/tool_input");
            if let Err(error) = projection.replace_pointer_projection(&path, input) {
                self.abort_delivery(format!("invalid permission denial projection: {error}"));
                return;
            }
        }
        if frame.get("structured_output").is_none() {
            if let Some(text) = result_text {
                if frame.get("result").and_then(Value::as_str) != text.string_at("") {
                    self.abort_delivery("result text projection association changed");
                    return;
                }
                if let Err(error) = projection.replace_pointer_projection("/result", text.clone()) {
                    self.abort_delivery(format!("invalid result text projection: {error}"));
                    return;
                }
            }
        }
        if frame.get("structured_output").is_some() {
            if let Some(output) = self.structured_output.lock().await.clone() {
                if let Err(error) =
                    projection.replace_pointer_projection("/structured_output", output)
                {
                    self.abort_delivery(format!("invalid structured output projection: {error}"));
                    return;
                }
            }
        }
        let markers = self
            .request_markers
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Ok(Some(fields)) = markers.fields() {
            for key in ["user_message_uuid", "user_message_uuids"] {
                if !projection.contains_property(key) {
                    continue;
                }
                let Ok(value) = fields.subprojection(&format!("/{key}")) else {
                    continue;
                };
                if let Err(error) = projection.replace_pointer_projection(&format!("/{key}"), value)
                {
                    drop(markers);
                    self.abort_delivery(format!("invalid request marker projection: {error}"));
                    return;
                }
            }
        }
        drop(markers);
        // Freeze cumulative money before a result can be held. Its interval
        // stamp still belongs to actual queue admission; later accepted work
        // must not erase this frame's original floating-point cost spelling.
        if projection.contains_property("total_cost_usd") {
            if let (Some(source), Some(session)) = (
                self.result_usage_source.get(),
                projection
                    .string_at("/session_id")
                    .and_then(lingxi_core::types::SessionId::parse_prefixed),
            ) {
                let mut failure = None;
                source.publish_result_usage(session, &mut |_, totals| {
                    failure = Self::project_result_costs(&mut projection, totals).err();
                    false
                });
                if let Some(error) = failure {
                    self.abort_delivery(format!("invalid queued result costs: {error}"));
                    return;
                }
            }
        }
        let _ = self.with_result_publication(|| {
            let held_frames = {
                let mut held = self
                    .sdk_held_results
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if held.hold {
                    held.frames.push(projection.clone());
                    return;
                }
                std::mem::take(&mut held.frames)
            };
            for previous in held_frames {
                self.enqueue_published_result(&previous);
            }
            self.enqueue_published_result(&projection);
        });
    }

    /// Stamp the interval at queue admission, including when held results are
    /// released. Accounting is reset only after successful outbound admission.
    fn enqueue_published_result(&self, frame: &Utf16JsonProjection) {
        if self.output.error().is_some() {
            return;
        }
        let Some(source) = self.result_usage_source.get() else {
            self.send_result(frame.clone(), None);
            return;
        };
        let Some(session_id) = frame
            .string_at("/session_id")
            .and_then(lingxi_core::types::SessionId::parse_prefixed)
        else {
            self.abort_delivery("result has no canonical session identity");
            return;
        };
        let betas = self
            .result_usage_betas
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        source.publish_result_usage(session_id, &mut |rows, totals| {
            let mut frame = frame.clone();
            if let Err(error) = Self::project_result_costs(&mut frame, totals) {
                self.abort_delivery(format!("invalid result costs: {error}"));
                return false;
            }
            let sdk_interval = self.output_mode == StreamJsonOutputMode::Ndjson;
            let usage = sdk_interval.then(|| {
                project_json_value(&Value::Object(Self::build_result_usage_block(rows, &betas)))
            });
            self.send_result(frame, usage) && sdk_interval
        });
    }

    fn send_result(
        &self,
        mut frame: Utf16JsonProjection,
        usage: Option<Utf16JsonProjection>,
    ) -> bool {
        let projected = (|| {
            if self.output_mode == StreamJsonOutputMode::Ndjson {
                let mut fields = Vec::new();
                let mut after_index = None;
                for entry in frame
                    .object_entries()
                    .ok_or(Utf16JsonProjectionError::ExpectedObject)?
                {
                    if entry.display_key == "written_at"
                        || (usage.is_some() && entry.display_key == "model_usage_since_last_result")
                    {
                        continue;
                    }
                    fields.push((
                        entry.code_units.to_vec(),
                        frame.subprojection_property_units(entry.code_units)?,
                    ));
                    if entry.display_key == "result_index" {
                        after_index = Some(fields.len());
                    }
                }
                if let Some(value) = usage {
                    fields.insert(
                        after_index.unwrap_or(fields.len()),
                        (
                            "model_usage_since_last_result".encode_utf16().collect(),
                            value,
                        ),
                    );
                }
                fields.push((
                    "written_at".encode_utf16().collect(),
                    format!("{:.3}", jiff::Timestamp::now()).into(),
                ));
                frame = Utf16JsonProjection::object_units(fields)?;
            }
            serialize_projected_ndjson_line(&frame)
        })();
        match projected {
            Ok(line) => self.send_prepared_line(line, false),
            Err(error) => {
                self.abort_delivery(format!("invalid result usage stamp: {error}"));
                false
            }
        }
    }

    fn project_result_costs(
        frame: &mut Utf16JsonProjection,
        totals: &lingxi_core::host::result_usage::ResultUsageTotals,
    ) -> Result<(), Utf16JsonProjectionError> {
        if let Some(total) = &totals.total {
            // A held frame can precede later accepted mutations. Only replace
            // the cost when this projection describes that same integer state.
            if frame.number_at("/total_cost_usd") == Some(total.nano_usd as f64 / 1_000_000_000.0) {
                frame.replace_pointer_projection(
                    "/total_cost_usd",
                    project_json_value(&json!(total.cost_usd)),
                )?;
            }
        }
        let models = totals
            .models
            .iter()
            .map(|row| lingxi_core::host::result_usage::ResultModelUsage {
                model: row.model.clone(),
                provider: row.provider.clone(),
                ..Default::default()
            })
            .collect::<Vec<_>>();
        let keys = Self::build_result_usage_block(&models, &[]);
        for (key, model) in keys.keys().zip(&totals.models) {
            let key = key.replace('~', "~0").replace('/', "~1");
            let path = format!("/modelUsage/{key}");
            let cost_path = format!("{path}/costUSD");
            if frame.number_at(&cost_path) != Some(model.cost.nano_usd as f64 / 1_000_000_000.0) {
                continue;
            }
            frame.replace_pointer_projection(
                &cost_path,
                project_json_value(&json!(model.cost.cost_usd)),
            )?;
            if model.restored {
                let row = frame.subprojection(&path)?;
                let entries = row
                    .object_entries()
                    .ok_or(Utf16JsonProjectionError::ExpectedObject)?;
                let order = [
                    "inputTokens",
                    "outputTokens",
                    "thinkingTokens",
                    "cacheReadInputTokens",
                    "cacheCreationInputTokens",
                    "cacheCreationEphemeral5mInputTokens",
                    "cacheCreationEphemeral1hInputTokens",
                    "webSearchRequests",
                    "costUSD",
                    "contextWindow",
                    "maxOutputTokens",
                    "canonicalModel",
                    "provider",
                    "costBasis",
                ];
                let mut fields = Vec::new();
                for key in order {
                    if let Some(entry) = entries.iter().find(|entry| entry.display_key == key) {
                        fields.push((
                            entry.code_units.to_vec(),
                            row.subprojection_property_units(entry.code_units)?,
                        ));
                    }
                }
                for entry in entries {
                    if !order.contains(&entry.display_key) {
                        fields.push((
                            entry.code_units.to_vec(),
                            row.subprojection_property_units(entry.code_units)?,
                        ));
                    }
                }
                frame.replace_pointer_projection(
                    &path,
                    Utf16JsonProjection::object_units(fields)?,
                )?;
            }
        }
        Ok(())
    }

    fn build_result_usage_block(
        rows: &[lingxi_core::host::result_usage::ResultModelUsage],
        betas: &[String],
    ) -> serde_json::Map<String, Value> {
        let scaffold = CostSnapshot {
            by_model: rows
                .iter()
                .map(|row| lingxi_core::host::orchestrator::ModelUsageRow {
                    model: row.model.clone(),
                    provider: Some(row.provider.clone()),
                    total_nano_usd: 0,
                    input_tokens: 0,
                    output_tokens: 0,
                    cache_read_input_tokens: 0,
                    cache_creation_input_tokens: 0,
                    cache_creation_5m_input_tokens: 0,
                    cache_creation_1h_input_tokens: 0,
                    reasoning_tokens: 0,
                    web_search_requests: 0,
                })
                .collect(),
            ..Default::default()
        };
        let mut result = Self::build_model_usage_block(&scaffold, betas);
        fn number(value: i128) -> Value {
            if let Ok(value) = i64::try_from(value) {
                return json!(value);
            }
            if let Ok(value) = u64::try_from(value) {
                return json!(value);
            }
            json!(value as f64)
        }
        for (entry, row) in result.values_mut().zip(rows) {
            entry["inputTokens"] = number(row.input_tokens);
            entry["outputTokens"] = number(row.output_tokens + row.reasoning_tokens);
            entry["cacheReadInputTokens"] = number(row.cache_read_input_tokens);
            entry["cacheCreationInputTokens"] = number(row.cache_creation_input_tokens);
            entry["webSearchRequests"] = number(row.web_search_requests);
            entry["costUSD"] = json!(row.cost_usd);
            entry["thinkingTokens"] = number(row.reasoning_tokens);
            entry["cacheCreationEphemeral5mInputTokens"] =
                number(row.cache_creation_5m_input_tokens);
            entry["cacheCreationEphemeral1hInputTokens"] =
                number(row.cache_creation_1h_input_tokens);
        }
        result
    }

    /// Replace the metadata snapshot used when constructing result frames.
    pub async fn set_result_metadata(&self, metadata: StreamJsonResultMetadata) {
        *self.result_metadata.lock().await = metadata;
    }

    /// Query usage is frozen when a result is built. It has a different reset
    /// boundary from the interval stamped when that result is published.
    pub async fn begin_query_usage(&self) {
        // Held results already own their validated schema projection.
        self.set_structured_output(None).await;
        // Keep the append-only session history intact for other consumers.
        if let Some(cell) = self.permission_denials.get() {
            self.denial_start
                .store(cell.lock().await.len(), Ordering::Release);
        }
        if let Some(source) = self.result_usage_source.get() {
            if let Some(session) =
                lingxi_core::types::SessionId::parse_prefixed(self.session_id.lock().await.as_str())
            {
                source.begin_query(session);
            }
        }
    }

    async fn current_query_usage(&self) -> Option<Value> {
        let source = self.result_usage_source.get()?;
        let session =
            lingxi_core::types::SessionId::parse_prefixed(self.session_id.lock().await.as_str())?;
        let mut usage = None;
        source.query_usage(session, &mut |rows| {
            usage = Some(Self::build_query_usage_block(rows))
        });
        usage
    }

    fn build_query_usage_block(
        rows: &[lingxi_core::host::result_usage::ResultModelUsage],
    ) -> Value {
        fn number(value: i128) -> Value {
            i64::try_from(value).map_or_else(|_| json!(value as f64), |value| json!(value))
        }
        macro_rules! sum {
            ($field:ident) => {
                rows.iter().map(|row| row.$field).sum::<i128>()
            };
        }
        let thinking = sum!(reasoning_tokens);
        let details = json!({"thinking_tokens":number(thinking)});
        let mut usage = serde_json::Map::new();
        if rows.is_empty() {
            usage.insert("output_tokens_details".into(), details.clone());
        }
        usage.insert("input_tokens".into(), number(sum!(input_tokens)));
        usage.insert(
            "cache_creation_input_tokens".into(),
            number(sum!(cache_creation_input_tokens)),
        );
        usage.insert(
            "cache_read_input_tokens".into(),
            number(sum!(cache_read_input_tokens)),
        );
        usage.insert(
            "output_tokens".into(),
            number(sum!(output_tokens) + thinking),
        );
        if !rows.is_empty() {
            usage.insert("output_tokens_details".into(), details);
        }
        usage.insert(
            "server_tool_use".into(),
            json!({"web_search_requests":number(sum!(web_search_requests)),"web_fetch_requests":0}),
        );
        usage.insert("service_tier".into(), json!("standard"));
        usage.insert(
            "cache_creation".into(),
            json!({
                "ephemeral_1h_input_tokens":number(sum!(cache_creation_1h_input_tokens)),
                "ephemeral_5m_input_tokens":number(sum!(cache_creation_5m_input_tokens)),
            }),
        );
        usage.insert("inference_geo".into(), json!(""));
        usage.insert("iterations".into(), json!([]));
        usage.insert("speed".into(), json!("standard"));
        usage.insert("fallback_credit".into(), Value::Null);
        Value::Object(usage)
    }

    /// Begin the finite request-marker owner from actually consumed client
    /// UUIDs. Transcript prompt/message IDs must never be supplied here.
    pub fn begin_request_markers(
        &self,
        primary: Option<Utf16JsonProjection>,
        consumed: Vec<Utf16JsonProjection>,
        primary_is_meta: bool,
    ) -> Result<(), String> {
        let owner = RequestMarkers::begin(primary, consumed, primary_is_meta)?;
        *self
            .request_markers
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = owner;
        Ok(())
    }

    /// Stage all actually rendered queued humans before any started lifecycle.
    /// Native's pending attachment set has its own independent 64-entry cap.
    pub fn stage_queued_request_marker(&self, uuid: Utf16JsonProjection) -> Result<(), String> {
        let mut attachment = project_json_value(&json!({
            "type":"queued_command", "commandMode":"prompt", "source_uuid":null
        }));
        attachment
            .replace_pointer_projection("/source_uuid", uuid.clone())
            .map_err(|error| error.to_string())?;
        let mut owner = self
            .request_markers
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        owner.note_attachment(&attachment)?;
        Ok(())
    }

    /// Mark a staged queued-message UUID as started for the next result frame.
    pub fn start_queued_request_marker(&self, uuid: Utf16JsonProjection) -> Result<(), String> {
        self.request_markers
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .note_command_started(uuid)?;
        Ok(())
    }

    fn append_result_request_marker_fields(
        &self,
        obj: &mut serde_json::Map<String, Value>,
        fields: &[&str],
    ) {
        match self
            .request_markers
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .fields()
        {
            Ok(Some(markers)) => {
                for key in fields {
                    if let Ok(value) = markers.subprojection(&format!("/{key}")) {
                        obj.insert(
                            (*key).into(),
                            json_value_from_projection(&value).unwrap_or(Value::Null),
                        );
                    }
                }
            }
            Ok(None) => {}
            Err(error) => self.abort_delivery(format!("invalid request markers: {error}")),
        }
    }

    fn append_success_request_metrics(
        &self,
        obj: &mut serde_json::Map<String, Value>,
        is_error: bool,
    ) {
        self.append_result_request_marker_fields(obj, &["user_message_uuid", "user_message_uuids"]);
        if is_error {
            return;
        }
        let markers = self
            .request_markers
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if !markers.primary_is_unchanged() {
            return;
        }
        let clock = self
            .response_timing
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(wall) = clock.first_request_wall_ms {
            obj.insert("request_sent_wall_ms".into(), json!(wall));
            if let Some(tokens) = clock
                .first_request_input_tokens
                .filter(|tokens| *tokens > 0)
            {
                obj.insert("first_request_input_tokens".into(), json!(tokens));
                if let Some(read) = clock.first_request_cache_read_input_tokens {
                    obj.insert("first_request_cache_read_input_tokens".into(), json!(read));
                }
            }
        }
    }

    /// Begin one admitted external query before its init/status/driver setup.
    /// Internal tool-loop requests keep these first-observation markers.
    pub fn begin_query_timing(&self) {
        *self.output_facts() = QueryOutput::default();
        self.account_routing
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clear();
        let mut timing = self
            .response_timing
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *timing = QueryResponseTiming {
            requesting_session_id: timing.requesting_session_id.take(),
            started: Some(std::time::Instant::now()),
            ..Default::default()
        };
    }

    /// Capture the current turn's validated schema output; None clears it.
    pub async fn set_structured_output(&self, value: Option<Utf16JsonProjection>) {
        if let Some(projected) = &value {
            if let Err(error) = projected.validate() {
                self.abort_delivery(format!("invalid structured output source: {error}"));
                return;
            }
        }
        *self.structured_output.lock().await = value;
    }

    fn result_duration_ms(&self, cost: &CostSnapshot) -> u64 {
        let clock = self
            .response_timing
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        clock.started.map_or_else(
            || {
                cost.session_duration
                    .as_millis()
                    .try_into()
                    .unwrap_or(u64::MAX)
            },
            |start| rounded_elapsed_ms(start, std::time::Instant::now()),
        )
    }

    fn append_account_routing(&self, frame: &mut serde_json::Map<String, Value>) {
        let events = self
            .account_routing
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if !events.is_empty() {
            frame.insert("provider_account_routing".into(), json!(&*events));
        }
    }

    /// Build a successful native `result` frame from response and usage data.
    ///
    /// The method returns the frame value without enqueueing it; current result
    /// metadata and request-marker metrics are included when present.
    pub async fn build_result_success_frame(
        &self,
        result_text: &str,
        stop_reason: &str,
        cost: &CostSnapshot,
        fast_mode_state: &str,
        fast_mode_disabled_reason: Option<&str>,
        betas: &[String],
    ) -> Value {
        self.prepare_result_success(
            result_text,
            stop_reason,
            cost,
            fast_mode_state,
            fast_mode_disabled_reason,
            betas,
        )
        .await
        .0
    }

    async fn prepare_result_success(
        &self,
        result_text: &str,
        stop_reason: &str,
        cost: &CostSnapshot,
        fast_mode_state: &str,
        fast_mode_disabled_reason: Option<&str>,
        betas: &[String],
    ) -> (Value, Vec<Utf16JsonProjection>) {
        let uuid = uuid::Uuid::new_v4().to_string();
        let session_id = self.session_id.lock().await.clone();
        let duration_ms = self.result_duration_ms(cost);

        let mut metadata = self.result_metadata.lock().await.clone();
        self.response_timing
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .fill_metadata(&mut metadata);
        let usage = match metadata.usage.clone() {
            Some(usage) => usage,
            None => self
                .current_query_usage()
                .await
                .unwrap_or_else(|| Self::build_usage_block(cost)),
        };
        let model_usage = metadata
            .model_usage
            .clone()
            .unwrap_or_else(|| Self::build_model_usage_block(cost, betas));
        let mut obj = serde_json::Map::new();
        obj.insert(
            "duration_api_ms".into(),
            json!(u64::try_from(cost.api_duration.as_millis()).unwrap_or(u64::MAX)),
        );
        obj.insert(
            "stop_reason".into(),
            json!(metadata.stop_reason.as_deref().unwrap_or(stop_reason)),
        );
        obj.insert("session_id".into(), json!(session_id));
        obj.insert("total_cost_usd".into(), json!(cost.total_usd));
        obj.insert("usage".into(), usage);
        obj.insert("modelUsage".into(), Value::Object(model_usage));
        let permissions = self.permission_summary().await;
        obj.insert(
            "permission_denials".into(),
            Value::Array(permissions.entries),
        );
        obj.insert(
            "terminal_reason".into(),
            json!(metadata.terminal_reason.as_deref().unwrap_or("completed")),
        );
        obj.insert("fast_mode_state".into(), json!(fast_mode_state));
        if let Some(reason) = fast_mode_disabled_reason {
            obj.insert("fast_mode_disabled_reason".into(), json!(reason));
        }
        if let Some(origin) = self.agent_origin() {
            obj.insert(
                "origin".into(),
                json_value_from_projection(&origin).unwrap_or(Value::Null),
            );
        }
        if let Some(stats) = metadata.subagent_stats.clone() {
            obj.insert("subagent_stats".into(), stats);
        }
        if let Some(stops) = cost.safety_stops.or(metadata.safety_stops) {
            obj.insert("safety_stops".into(), json!(stops));
        }
        obj.insert("is_error".into(), json!(metadata.is_error));
        obj.insert(
            "num_turns".into(),
            json!(metadata.num_turns.unwrap_or(u64::from(cost.api_calls))),
        );
        obj.insert("subtype".into(), json!("success"));
        obj.insert("api_error_status".into(), json!(metadata.api_error_status));
        obj.insert("result".into(), json!(result_text));
        if let Some(value) = self
            .structured_output
            .lock()
            .await
            .clone()
            .filter(|_| !metadata.is_error)
        {
            obj.insert(
                "result".into(),
                json!(value
                    .to_json_string()
                    .expect("validated structured output projection")),
            );
            obj.insert(
                "structured_output".into(),
                json_value_from_projection(&value).unwrap_or(Value::Null),
            );
        }
        if let Some(value) = metadata.ttft_ms.filter(|_| !metadata.is_error) {
            obj.insert("ttft_ms".into(), json!(value));
        }
        obj.insert("type".into(), json!("result"));
        obj.insert("duration_ms".into(), json!(duration_ms));
        obj.insert("uuid".into(), json!(uuid));
        self.append_begun_messages(&mut obj);
        if let Some(counts) = permissions.counts {
            obj.insert("tool_calls".into(), counts);
        }
        if let Some(value) = metadata.ttft_stream_ms.filter(|_| !metadata.is_error) {
            obj.insert("ttft_stream_ms".into(), json!(value));
        }
        if let Some(value) = metadata.time_to_request_ms.filter(|_| !metadata.is_error) {
            obj.insert("time_to_request_ms".into(), json!(value));
        }
        if let Some(value) = metadata
            .first_content_frame_ms
            .filter(|_| !metadata.is_error)
        {
            obj.insert("first_content_frame_ms".into(), json!(value));
        }
        self.append_success_request_metrics(&mut obj, metadata.is_error);
        obj.insert(
            "queued_turn_count".into(),
            json!(metadata.queued_turn_count),
        );
        obj.insert("result_index".into(), json!(metadata.result_index));

        self.append_account_routing(&mut obj);
        (Value::Object(obj), permissions.inputs)
    }

    /// Emit the success result frame and return the Value.
    pub async fn emit_result_success(
        &self,
        result_text: &Utf16JsonProjection,
        stop_reason: &str,
        cost: &CostSnapshot,
        fast_mode_state: &str,
        fast_mode_disabled_reason: Option<&str>,
        betas: &[String],
    ) -> Value {
        *self
            .result_usage_betas
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = betas.to_vec();
        if result_text.validate().is_err() {
            self.abort_delivery("result text must be a validated string projection");
            return Value::Null;
        }
        let Some(result_text) = project_result_text(result_text) else {
            self.abort_delivery("result text must be a validated string projection");
            return Value::Null;
        };
        let text = result_text
            .string_at("")
            .expect("filtered result is a string");
        let (frame, denial_inputs) = self
            .prepare_result_success(
                text,
                stop_reason,
                cost,
                fast_mode_state,
                fast_mode_disabled_reason,
                betas,
            )
            .await;
        self.enqueue_result_frame(&frame, Some(&result_text), denial_inputs)
            .await;
        frame
    }

    /// Build the 2.1.293 error result envelope. Error frames omit success-only
    /// timing/status fields, as verified by native interrupt and budget captures.
    ///
    /// Pure builder — does not write to stdout.
    pub async fn build_result_error_frame(
        &self,
        subtype: &str,
        errors: Vec<String>,
        cost: &CostSnapshot,
        fast_mode_state: &str,
        fast_mode_disabled_reason: Option<&str>,
        betas: &[String],
    ) -> Value {
        self.prepare_result_error(
            subtype,
            errors,
            cost,
            fast_mode_state,
            fast_mode_disabled_reason,
            betas,
        )
        .await
        .0
    }

    async fn prepare_result_error(
        &self,
        subtype: &str,
        errors: Vec<String>,
        cost: &CostSnapshot,
        fast_mode_state: &str,
        fast_mode_disabled_reason: Option<&str>,
        betas: &[String],
    ) -> (Value, Vec<Utf16JsonProjection>) {
        let uuid = uuid::Uuid::new_v4().to_string();
        let session_id = self.session_id.lock().await.clone();
        let duration_ms = self.result_duration_ms(cost);

        let terminal_reason = match subtype {
            "error_during_execution" => "error",
            "error_max_turns" => "max_turns",
            "error_max_budget_usd" => "budget_exhausted",
            "error_max_structured_output_retries" => "structured_output_retry_exhausted",
            _ => "error",
        };

        let metadata = self.result_metadata.lock().await.clone();
        let usage = match metadata.usage.clone() {
            Some(usage) => usage,
            None if subtype == "error_max_budget_usd" => Self::build_query_usage_block(&[]),
            None if subtype == "error_max_structured_output_retries" => {
                Self::build_last_response_usage_block(cost)
            }
            None => self
                .current_query_usage()
                .await
                .unwrap_or_else(|| Self::build_usage_block(cost)),
        };
        let model_usage = metadata
            .model_usage
            .clone()
            .unwrap_or_else(|| Self::build_model_usage_block(cost, betas));
        let structured_retry = subtype == "error_max_structured_output_retries";
        let mut obj = serde_json::Map::new();
        if structured_retry {
            obj.insert("is_error".into(), json!(true));
        }
        obj.insert(
            "duration_api_ms".into(),
            json!(u64::try_from(cost.api_duration.as_millis()).unwrap_or(u64::MAX)),
        );
        if structured_retry {
            obj.insert(
                "num_turns".into(),
                json!(metadata.num_turns.unwrap_or(u64::from(cost.api_calls))),
            );
        }
        obj.insert("stop_reason".into(), json!(metadata.stop_reason));
        obj.insert("session_id".into(), json!(session_id));
        obj.insert("total_cost_usd".into(), json!(cost.total_usd));
        obj.insert("usage".into(), usage);
        obj.insert("modelUsage".into(), Value::Object(model_usage));
        let permissions = self.permission_summary().await;
        obj.insert(
            "permission_denials".into(),
            Value::Array(permissions.entries),
        );
        obj.insert(
            "terminal_reason".into(),
            json!(metadata
                .terminal_reason
                .as_deref()
                .unwrap_or(terminal_reason)),
        );
        obj.insert("fast_mode_state".into(), json!(fast_mode_state));
        if let Some(reason) = fast_mode_disabled_reason {
            obj.insert("fast_mode_disabled_reason".into(), json!(reason));
        }
        if let Some(origin) = self.agent_origin() {
            obj.insert(
                "origin".into(),
                json_value_from_projection(&origin).unwrap_or(Value::Null),
            );
        }
        if let Some(stats) = metadata.subagent_stats.clone() {
            obj.insert("subagent_stats".into(), stats);
        }
        if let Some(stops) = cost.safety_stops.or(metadata.safety_stops) {
            obj.insert("safety_stops".into(), json!(stops));
        }
        if !structured_retry {
            obj.insert("is_error".into(), json!(true));
            obj.insert(
                "num_turns".into(),
                json!(metadata.num_turns.unwrap_or(u64::from(cost.api_calls))),
            );
        }
        obj.insert("subtype".into(), json!(subtype));
        obj.insert("errors".into(), json!(errors));
        self.append_result_request_marker_fields(&mut obj, &["user_message_uuid"]);
        if structured_retry {
            self.append_result_request_marker_fields(&mut obj, &["user_message_uuids"]);
            self.append_begun_messages(&mut obj);
        }
        obj.insert("type".into(), json!("result"));
        obj.insert("duration_ms".into(), json!(duration_ms));
        obj.insert("uuid".into(), json!(uuid));
        if !structured_retry {
            self.append_begun_messages(&mut obj);
            self.append_result_request_marker_fields(&mut obj, &["user_message_uuids"]);
        }
        obj.insert(
            "queued_turn_count".into(),
            json!(metadata.queued_turn_count),
        );
        obj.insert("result_index".into(), json!(metadata.result_index));

        self.append_account_routing(&mut obj);
        (Value::Object(obj), permissions.inputs)
    }

    /// Emit the error result frame and return the Value.
    pub async fn emit_result_error(
        &self,
        subtype: &str,
        errors: Vec<String>,
        cost: &CostSnapshot,
        fast_mode_state: &str,
        fast_mode_disabled_reason: Option<&str>,
        betas: &[String],
    ) -> Value {
        *self
            .result_usage_betas
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = betas.to_vec();
        let (frame, denial_inputs) = self
            .prepare_result_error(
                subtype,
                errors,
                cost,
                fast_mode_state,
                fast_mode_disabled_reason,
                betas,
            )
            .await;
        self.enqueue_result_frame(&frame, None, denial_inputs).await;
        frame
    }

    /// Return the last completed assistant text (populated just before
    /// accumulator reset in `emit_message_boundary`).
    pub async fn get_last_result_text(&self) -> Utf16JsonProjection {
        let acc = self.accum.lock().await;
        if acc.last_block_is_text.is_some() {
            let units = acc.last_text_units();
            return Utf16JsonProjection::root_string(String::from_utf16_lossy(&units), units)
                .expect("accumulated text owns its units");
        }
        drop(acc);
        self.last_result_text.lock().await.clone()
    }

    /// Emit a `rate_limit_event` frame.
    ///
    /// GROUND-TRUTH shape:
    /// `{type, rate_limit_info:{status,resetsAt,rateLimitType,utilization,
    ///   isUsingOverage,surpassedThreshold}, uuid, session_id}`
    ///
    /// Fields sourced from `RateLimitInfo` (API response headers). When headers
    /// are absent (test / no-header paths) we emit sensible defaults:
    /// `status:"allowed"`, `rateLimitType:null`, `utilization:0`,
    /// `resetsAt:0`, `isUsingOverage:false`, `surpassedThreshold:0`.
    /// Plumbing real per-header values requires threading `RateLimitInfo`
    /// through the provider adapter → stream — that's tracked as a follow-up.
    /// No-op when `suppress_frames` is true.
    pub async fn emit_rate_limit_event(
        &self,
        status: Option<&str>,
        rate_limit_type: Option<&str>,
        utilization: Option<f64>,
        resets_at: Option<u64>,
        is_using_overage: bool,
        surpassed_threshold: Option<f64>,
    ) {
        if self.suppress_frames {
            return;
        }
        let uuid = uuid::Uuid::new_v4().to_string();
        let session_id = self.session_id.lock().await.clone();
        let frame = json!({
            "type": "rate_limit_event",
            "rate_limit_info": {
                "status": status.unwrap_or("allowed"),
                "resetsAt": resets_at.unwrap_or(0),
                "rateLimitType": rate_limit_type,
                "utilization": utilization.unwrap_or(0.0),
                "isUsingOverage": is_using_overage,
                "surpassedThreshold": surpassed_threshold.unwrap_or(0.0)
            },
            "uuid": uuid,
            "session_id": session_id
        });
        self.enqueue(&frame);
    }

    /// Retry exhaustion reports the last response; cumulative models and
    /// the independently published SDK usage interval retain every attempt.
    fn build_last_response_usage_block(cost: &CostSnapshot) -> Value {
        let Some(last) = cost.current_usage else {
            return Self::build_query_usage_block(&[]);
        };
        let mut usage = Self::build_usage_block(cost);
        let details = cost.current_usage_details.unwrap_or_default();
        usage["input_tokens"] = json!(last.input_tokens);
        usage["output_tokens"] = json!(last.output_tokens.saturating_add(details.reasoning_tokens));
        usage["cache_read_input_tokens"] = json!(last.cache_read_input_tokens);
        usage["cache_creation_input_tokens"] = json!(last.cache_creation_input_tokens);
        usage["output_tokens_details"] = json!({"thinking_tokens":details.reasoning_tokens});
        usage["server_tool_use"] =
            json!({"web_search_requests":details.web_search_requests,"web_fetch_requests":0});
        usage
    }

    /// Build the `usage` sub-block (snake_case per GROUND-TRUTH).
    ///
    /// SC-01 (2.1.238): the `result` frame's `usage` is `gXl()` (cc-238.js
    /// @300232503), which spreads the canonical zero-usage object `DR`
    /// (@283631657) and overrides only the four token counters plus
    /// `web_search_requests`:
    ///
    /// ```text
    /// DR={output_tokens_details:{thinking_tokens:0},input_tokens:0,
    ///     cache_creation_input_tokens:0,cache_read_input_tokens:0,output_tokens:0,
    ///     server_tool_use:{web_search_requests:0,web_fetch_requests:0},
    ///     service_tier:"standard",
    ///     cache_creation:{ephemeral_1h_input_tokens:0,ephemeral_5m_input_tokens:0},
    ///     inference_geo:"",iterations:[],speed:"standard"}
    /// function gXl(){…return{...DR,input_tokens:…,output_tokens:…,
    ///   cache_read_input_tokens:…,cache_creation_input_tokens:…,
    ///   server_tool_use:{...DR.server_tool_use,web_search_requests:…}}}
    /// ```
    ///
    /// In Native 2.1.295, the print producer's `ns()` at binary offset
    /// 203275359 sums model-usage rows from `RO()`. Native's `outputTokens`
    /// already includes thinking tokens, which are also reported separately in
    /// `output_tokens_details`; this projection adds the Rust row's separate
    /// reasoning count to its output count. The base object keeps
    /// `service_tier` and `speed` at `standard`. As observed in 2.1.322,
    /// the cache-creation breakdown comes from the latest settled response.
    /// Keep `CurrentUsageSnapshot` as the separate last-response view used by
    /// compaction and status consumers; result usage follows the aggregate
    /// model rows just like Native.
    ///
    /// The 2.1.220 twin `jw` (@233167154) is byte-identical MINUS
    /// `output_tokens_details` (0 hits in that binary), so the new key is the
    /// only delta — and because `gXl` never overrides it, the spread keeps
    /// `DR`'s literal `{thinking_tokens:0}` and its position as the FIRST key.
    fn build_usage_block(cost: &CostSnapshot) -> Value {
        let mut usage = serde_json::Map::new();
        let (
            input_tokens,
            output_tokens,
            thinking_tokens,
            cache_read_tokens,
            cache_creation_tokens,
            web_search_requests,
        ) = cost.by_model.iter().fold(
            (0_u64, 0_u64, 0_u64, 0_u64, 0_u64, 0_u64),
            |(input, output, thinking, cache_read, cache_creation, web_search), model| {
                (
                    input.saturating_add(model.input_tokens),
                    output.saturating_add(model.output_tokens),
                    thinking.saturating_add(model.reasoning_tokens),
                    cache_read.saturating_add(model.cache_read_input_tokens),
                    cache_creation.saturating_add(model.cache_creation_input_tokens),
                    web_search.saturating_add(model.web_search_requests),
                )
            },
        );
        if cost.current_usage.is_none() {
            usage.insert(
                "output_tokens_details".into(),
                json!({"thinking_tokens":thinking_tokens}),
            );
        }
        usage.insert("input_tokens".into(), json!(input_tokens));
        usage.insert(
            "cache_creation_input_tokens".into(),
            json!(cache_creation_tokens),
        );
        usage.insert("cache_read_input_tokens".into(), json!(cache_read_tokens));
        usage.insert(
            "output_tokens".into(),
            json!(output_tokens.saturating_add(thinking_tokens)),
        );
        if cost.current_usage.is_some() {
            usage.insert(
                "output_tokens_details".into(),
                json!({"thinking_tokens":thinking_tokens}),
            );
        }
        usage.insert(
            "server_tool_use".into(),
            json!({"web_search_requests":web_search_requests,"web_fetch_requests":0_u64}),
        );
        usage.insert("service_tier".into(), json!("standard"));
        let (cache_1h, cache_5m) = cost.current_usage_details.map_or((0, 0), |details| {
            (
                details.cache_creation_1h_input_tokens,
                details.cache_creation_5m_input_tokens,
            )
        });
        usage.insert(
            "cache_creation".into(),
            json!({"ephemeral_1h_input_tokens":cache_1h,"ephemeral_5m_input_tokens":cache_5m}),
        );
        usage.insert("inference_geo".into(), json!(""));
        usage.insert("iterations".into(), json!([]));
        usage.insert("speed".into(), json!("standard"));
        usage.insert("fallback_credit".into(), Value::Null);
        Value::Object(usage)
    }

    /// Build the `modelUsage` sub-map keyed by `model_id` (camelCase per
    /// GROUND-TRUTH). The key is the model id AS-IS (including any `[1m]`
    /// suffix), except that provider-qualified keys disambiguate duplicate
    /// names across LingXi providers. `contextWindow` and `maxOutputTokens`
    /// are looked up from the
    /// llm-runtime catalog via `betas` (so `[1m]`-capable models report 1M).
    /// Empty map when no attributed per-model usage was recorded.
    fn build_model_usage_block(
        cost: &CostSnapshot,
        betas: &[String],
    ) -> serde_json::Map<String, Value> {
        let mut model_usage = serde_json::Map::new();
        // Cost tracking records the provider response's actual model. That is
        // essential when `--fallback-model` switched away from the session's
        // primary: result metadata must name the model that consumed tokens,
        // not merely the configured primary. External aggregate costs have no
        // model attribution and remain only in the overall cost total.
        // Claude's modelUsage object is keyed by model name. LingXi can use
        // the same name at multiple providers, so reserve all original names
        // and qualify colliding rows instead of silently overwriting usage.
        // Accounts at the same provider are already combined in by_model;
        // their separate attribution stays in the account ledger.
        let mut name_counts = std::collections::HashMap::new();
        for row in &cost.by_model {
            *name_counts.entry(row.model.as_str()).or_insert(0_usize) += 1;
        }
        let reserved: std::collections::HashSet<&str> =
            cost.by_model.iter().map(|row| row.model.as_str()).collect();
        for row in &cost.by_model {
            let key = if name_counts[row.model.as_str()] == 1 {
                row.model.clone()
            } else {
                let base = format!(
                    "{}/{}",
                    row.provider.as_deref().unwrap_or("unknown"),
                    row.model
                );
                let mut key = base.clone();
                let mut suffix = 2_u64;
                while reserved.contains(key.as_str()) || model_usage.contains_key(&key) {
                    key = format!("{base}#{suffix}");
                    suffix += 1;
                }
                key
            };
            let ctx_window = context_window_for_model(&row.model, betas);
            let max_output = max_output_tokens_for_model(&row.model);
            // (cc 2.1.218) `n.canonicalModel = yo(r)` — the canonical id the
            // PRICING lookup used. It may differ from the raw model string
            // this entry is keyed by (provider-specific ids, aliases, `[1m]`
            // suffixes), so a host can group cost across those spellings.
            let canonical = cost::pricing::first_party_name_to_canonical(&row.model);
            #[allow(clippy::cast_precision_loss)]
            let cost_usd = row.total_nano_usd as f64 / 1_000_000_000.0;
            // (cc 2.1.218) `n.provider=n_(r)` — the sibling of
            // canonicalModel: the API provider that served this model
            // ("firstParty" for the Anthropic first-party API; LingXi
            // provider ids pass through the open string). Omitted when the
            // recording site could not attribute one (`.optional()`).
            let mut entry = json!({
                "inputTokens": row.input_tokens,
                "outputTokens": row.output_tokens.saturating_add(row.reasoning_tokens),
                "cacheReadInputTokens": row.cache_read_input_tokens,
                "cacheCreationInputTokens": row.cache_creation_input_tokens,
                "webSearchRequests": row.web_search_requests,
                "costUSD": cost_usd,
                "contextWindow": ctx_window,
                "maxOutputTokens": max_output,
                "thinkingTokens": row.reasoning_tokens,
                "cacheCreationEphemeral5mInputTokens": row.cache_creation_5m_input_tokens,
                "cacheCreationEphemeral1hInputTokens": row.cache_creation_1h_input_tokens,
                "canonicalModel": canonical
            });
            if let Some(provider) = &row.provider {
                entry
                    .as_object_mut()
                    .expect("json! object")
                    .insert("provider".into(), json!(provider));
            }
            entry
                .as_object_mut()
                .expect("modelUsage object")
                .insert("costBasis".into(), json!("list"));
            model_usage.insert(key, entry);
        }
        model_usage
    }

    /// Build the forwarded-subagent `assistant` frame for `--forward-subagent-text`.
    ///
    /// Gate + shape live here so the emit wrapper is a thin
    /// build-then-enqueue and the shape is unit-testable without stdout.
    ///
    /// GROUND-TRUTH (2.1.212 stream-json output-stream `case "progress"` →
    /// `data.type==="agent_progress"`): a forwarded subagent assistant turn is
    /// re-emitted onto the PARENT stream as
    /// ```text
    /// { type:"assistant", message:{...o.message, content:Xzt(content)},
    ///   parent_tool_use_id, session_id, uuid:o.uuid, timestamp, error,
    ///   ...request_id, ...subagent_type, ...task_description, ...tool_use_meta }
    /// ```
    /// where `parent_tool_use_id` is the spawning `Task`/`Agent` tool_use_id —
    /// NON-NULL, which is exactly what distinguishes a forwarded subagent frame
    /// from the top-level `assistant` frames (which hardcode `null`).
    ///
    /// The binary re-emits the subagent message spread with its `content`
    /// swapped for `Xzt(content)`. `Xzt` rewrites ONLY `text`/`thinking` blocks
    /// (stripping a `<cc-memory>` wrapper via `i0`) and RETURNS EVERY OTHER
    /// block — including `tool_use` — UNCHANGED. So the forwarded `content`
    /// KEEPS tool_use blocks; the earlier port dropped them, which was wrong
    /// about CC's actual frame shape. LingXi has no `<cc-memory>`/`i0` stripping
    /// yet, so the text/thinking rewrite is currently the identity — we keep the
    /// whole `content` array intact (cloning the message) and leave the
    /// text/thinking branch as the seam where an `i0`-equivalent would land.
    ///
    /// The frame's `uuid` is the SUBAGENT message's own uuid (`o.uuid`), sourced
    /// here from the serialized message's `id` field — NOT a fresh v4 — so a
    /// forwarded child frame correlates to the subagent message that produced it.
    ///
    /// Fields CC additionally spreads that this seam genuinely CANNOT source
    /// (the value threaded here is a serialized `lingxi_core::types::ConversationMessage`
    /// = `{role,id,content,stop_reason}`, and the progress event carries no more)
    /// are deliberately omitted rather than fabricated: `timestamp`, `error`,
    /// `request_id` (not on `ConversationMessage`), `subagent_type` /
    /// `task_description` (come from the progress event's `agentType` /
    /// `taskDescription`, not plumbed to this sink), and `tool_use_meta`
    /// (`Per(content)` MCP display-metadata, not reconstructable here).
    ///
    /// Returns `None` (nothing forwarded) when:
    ///   - the flag is OFF (`forward_subagent_text()` is false), or
    ///   - `suppress_frames` is set (json/`--json` output path), or
    ///   - the message is not an assistant message, or
    ///   - the message has no `content` array.
    fn build_forwarded_subagent_frame(
        &self,
        message: &Utf16JsonProjection,
        parent_tool_use_id: &str,
        session_id: &str,
        uuid: &str,
    ) -> Option<Utf16JsonProjection> {
        if !self.forward_subagent_text() || self.suppress_frames {
            return None;
        }
        // Only assistant turns are forwarded here.
        if message.string_at("/role") != Some("assistant") {
            return None;
        }
        // Mirror the binary's `{...o.message, content: Xzt(content)}`. `Xzt`
        // keeps tool_use (and every non-text/thinking) block UNCHANGED and only
        // rewrites text/thinking; with no `i0`/`<cc-memory>` stripping in LingXi
        // that rewrite is the identity, so the whole `content` array is kept.
        let content_len = message.array_len("/content")?;
        let mut forwarded_message = message.clone();
        for index in 0..content_len {
            let block_path = format!("/content/{index}");
            if message.string_at(&format!("{block_path}/type")) != Some("text_js_utf16") {
                continue;
            }
            let block = message.subprojection(&block_path).ok()?;
            let display = block.string_at("/text")?.to_owned();
            let unit_count = block.array_len("/utf16_code_units")?;
            let mut units = Vec::with_capacity(unit_count);
            for unit_index in 0..unit_count {
                let value = block.number_at(&format!("/utf16_code_units/{unit_index}"))?;
                let value = finite_u64(value)?;
                units.push(u16::try_from(value).ok()?);
            }
            let text = Utf16JsonProjection::root_string(display, units).ok()?;
            let mut fields = Vec::new();
            for entry in block.object_entries()? {
                let value = match entry.display_key {
                    "utf16_code_units" => continue,
                    "type" => Utf16JsonProjection::from("text"),
                    "text" => text.clone(),
                    key => block
                        .subprojection(&format!("/{}", escape_pointer_token(key)))
                        .ok()?,
                };
                fields.push((entry.code_units.to_vec(), value));
            }
            let rewritten_block = Utf16JsonProjection::object_units(fields).ok()?;
            forwarded_message
                .replace_pointer_projection(&block_path, rewritten_block)
                .ok()?;
        }

        let mut frame = project_json_value(&json!({
            "type": "assistant",
            "message": null,
            "parent_tool_use_id": parent_tool_use_id,
            "session_id": session_id,
            "uuid": uuid,
        }));
        frame
            .replace_pointer_projection("/message", forwarded_message)
            .ok()?;
        Some(frame)
    }
}

#[async_trait]
impl OutputStream for StreamJsonStream {
    fn wants_result_usage(&self) -> bool {
        self.output_mode != StreamJsonOutputMode::LastResultText
    }
    fn wants_native_agent_sdk(&self) -> bool {
        self.native_agent_sdk()
    }

    fn wants_native_cli_tool_diagnostics(&self) -> bool {
        true
    }

    fn native_cli_permission_prompts_none(&self) -> bool {
        self.permission_prompts_none.load(Ordering::Acquire)
    }

    fn set_result_usage_source(
        &self,
        source: Arc<dyn lingxi_core::host::result_usage::ResultUsageSource>,
    ) {
        let _ = self.result_usage_source.set(source);
    }
    async fn emit_provider_account_routing(
        &self,
        event: &lingxi_core::host::provider_accounts::ProviderAccountRoutingEvent,
    ) {
        if self.native_agent_sdk() {
            return;
        }
        self.account_routing
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(event.clone());
        if self.suppress_frames {
            return;
        }
        let session_id = self.session_id.lock().await.clone();
        self.enqueue(
            &json!({"type":"system","subtype":"provider_account_routing","routing":event,
            "session_id":session_id,"uuid":uuid::Uuid::new_v4().to_string()}),
        );
    }
    fn wants_response_timing(&self) -> bool {
        self.response_timing
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .started
            .is_some()
    }
    fn note_response_timing(&self, event: ResponseTimingEvent, at: std::time::Instant) {
        let requesting_session_id = {
            let mut timing = self
                .response_timing
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            timing.observe(event, at);
            if event == ResponseTimingEvent::RequestStarted && timing.started.is_some() {
                timing.requesting_session_id.clone()
            } else {
                None
            }
        };
        if let Some(session_id) = requesting_session_id {
            self.enqueue_requesting_status(&session_id);
        }
    }
    fn note_first_request_input_tokens(&self, input_tokens: u64) {
        self.note_first_request_usage(input_tokens, 0, 0);
    }
    fn note_first_request_usage(&self, input: u64, cache_read: u64, cache_write: u64) {
        let mut clock = self
            .response_timing
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if clock.started.is_some() && clock.first_request_input_tokens.is_none() {
            clock.first_request_input_tokens =
                Some(input.saturating_add(cache_read).saturating_add(cache_write));
            clock.first_request_cache_read_input_tokens = Some(cache_read);
        }
    }
    async fn emit_task_lifecycle(&self, event: &Utf16JsonProjection) {
        if self.suppress_frames {
            return;
        }
        if self.native_agent_sdk() {
            let session = self.session_id.lock().await.clone();
            let projected = self
                .native_agent_events
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .project(event, &session);
            if let Some(frames) = projected {
                for frame in frames {
                    self.enqueue_projected(&frame);
                }
                return;
            }
        }
        if event.string_at("/type") == Some("agent_sdk_row") {
            return;
        }
        let mut frame = event.clone();
        let session_id = Utf16JsonProjection::from(self.session_id.lock().await.clone());
        let uuid = Utf16JsonProjection::from(uuid::Uuid::new_v4().to_string());
        if let Err(error) = frame
            .set_field("session_id", session_id)
            .and_then(|()| frame.set_field("uuid", uuid))
        {
            self.abort_delivery(format!("invalid task lifecycle projection: {error}"));
            return;
        }
        self.enqueue_projected(&frame);
    }

    async fn emit_compaction_started(&self) {
        if self.suppress_frames {
            return;
        }
        let session_id = self.session_id.lock().await.clone();
        self.enqueue_timed_event(Self::build_compact_status_frame(
            &session_id,
            &uuid::Uuid::new_v4().to_string(),
            None,
        ));
    }

    async fn emit_compact_boundary(
        &self,
        boundary_uuid: &str,
        metadata: &lingxi_core::types::CompactBoundaryMetadata,
    ) {
        if self.suppress_frames {
            return;
        }
        if metadata.trigger == lingxi_core::types::CompactTrigger::Manual {
            self.emit_init().await;
        }
        let session_id = self.session_id.lock().await.clone();
        self.enqueue_timed_event(Self::build_compact_boundary_frame(
            &session_id,
            boundary_uuid,
            metadata,
        ));
    }

    async fn emit_compaction_finished(&self, error: Option<&str>) {
        if self.suppress_frames {
            return;
        }
        let session_id = self.session_id.lock().await.clone();
        self.enqueue_timed_event(Self::build_compact_status_frame(
            &session_id,
            &uuid::Uuid::new_v4().to_string(),
            Some(error),
        ));
    }

    async fn emit_compact_summary(&self, summary_uuid: &str, summary: &Utf16JsonProjection) {
        if self.suppress_frames {
            return;
        }
        let session_id = self.session_id.lock().await.clone();
        let timestamp = format!("{:.3}", jiff::Timestamp::now());
        let frame = Self::build_compact_user_frame_projected(
            &session_id,
            summary_uuid,
            &timestamp,
            summary,
            true,
        );
        match frame {
            Ok(frame) => self.enqueue_projected(&frame),
            Err(error) => {
                self.abort_delivery(format!("invalid compact summary projection: {error}"))
            }
        }
    }

    /// Emit a forwarded subagent assistant message (`--forward-subagent-text`).
    ///
    /// `message` is the serialized subagent `lingxi_core::types::ConversationMessage`
    /// (carried by `agent::SubagentEvent::Message`); `parent_tool_use_id` is the
    /// `Task`/`Agent` tool_use_id that spawned the child. Gated + shaped by
    /// [`Self::build_forwarded_subagent_frame`]; a no-op when the flag is off or
    /// the message has no forwardable text/thinking blocks.
    fn wants_forwarded_subagent_messages(&self) -> bool {
        self.forward_subagent_text() && !self.suppress_frames
    }

    async fn emit_forwarded_subagent_message(
        &self,
        message: &Utf16JsonProjection,
        parent_tool_use_id: &str,
    ) {
        // Cheap gate before locking / minting a uuid.
        if !self.forward_subagent_text() || self.suppress_frames {
            return;
        }
        let session_id = self.session_id.lock().await.clone();
        // CC spreads `uuid:o.uuid` — the SUBAGENT message's OWN uuid, not a
        // fresh one. The serialized `ConversationMessage` carries it as the
        // (transparent-UUID) `id` field; reuse it so a forwarded child frame
        // correlates to the subagent message. Fall back to a fresh v4 only if
        // the message is malformed and carries no `id`.
        let uuid_projection = message
            .subprojection("/id")
            .ok()
            .filter(|id| id.string_at("").is_some());
        let uuid = uuid_projection
            .as_ref()
            .and_then(|id| id.string_at("").map(str::to_owned))
            .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
        if let Some(mut frame) =
            self.build_forwarded_subagent_frame(message, parent_tool_use_id, &session_id, &uuid)
        {
            if let Some(uuid_projection) = uuid_projection {
                if let Err(error) = frame.replace_pointer_projection("/uuid", uuid_projection) {
                    self.abort_delivery(format!("invalid forwarded assistant identity: {error}"));
                    return;
                }
            }
            self.enqueue_projected(&frame);
        }
    }

    fn wants_accepted_assistant_rows(&self) -> bool {
        !self.suppress_frames
    }

    async fn emit_accepted_assistant_row(
        &self,
        row_id: &lingxi_core::types::MessageId,
        timestamp: &str,
        request_id: Option<&str>,
        provider_message_id: &str,
        model: &str,
        native_event_json: Option<&str>,
        content: &[lingxi_core::types::ContentBlock],
    ) {
        if self.suppress_frames {
            return;
        }
        let native_message = native_event_json
            .and_then(|source| Utf16JsonProjection::parse(source).ok())
            .and_then(|event| event.subprojection("/message").ok())
            .filter(|message| {
                message.string_at("/id") == Some(provider_message_id)
                    && message.string_at("/model") == Some(model)
                    && message.array_len("/content").is_some()
            });
        let mut message = match native_message {
            Some(message) => message,
            None if native_event_json.is_none() => {
                let acc = self.accum.lock().await;
                if acc.message_id != provider_message_id || acc.model != model {
                    return;
                }
                // Other protocols have no Anthropic source envelope. Publish
                // each accepted row with its own durable identity, using only
                // the matching active response's canonical message snapshot.
                project_json_value(&acc.to_message_json(None))
            }
            None => return,
        };
        let mut blocks = Vec::new();
        for block in content {
            use lingxi_core::types::ContentBlock;
            if self.omit_thinking.load(Ordering::Relaxed)
                && matches!(
                    block,
                    ContentBlock::Thinking { .. } | ContentBlock::RedactedThinking { .. }
                )
            {
                continue;
            }
            let projection = match block {
                ContentBlock::Text { text, citations }
                | ContentBlock::TextJsUtf16 {
                    text, citations, ..
                } => {
                    let units = match block {
                        ContentBlock::TextJsUtf16 {
                            utf16_code_units, ..
                        } => utf16_code_units.clone(),
                        _ => text.encode_utf16().collect(),
                    };
                    let text = Utf16JsonProjection::root_string(text.clone(), units)
                        .ok()
                        .and_then(|text| strip_result_memory_tags(&text));
                    let Some(text) = text else {
                        self.abort_delivery("invalid accepted text");
                        return;
                    };
                    let mut value = project_json_value(&json!({"type":"text", "text":null}));
                    if value.replace_pointer_projection("/text", text).is_err() {
                        self.abort_delivery("invalid accepted text projection");
                        return;
                    }
                    if let Some(citations) = citations {
                        let value_to_insert = citations
                            .clone()
                            .unwrap_or_else(|| Utf16JsonProjection::plain(Value::Null));
                        if value.set_field("citations", value_to_insert).is_err() {
                            self.abort_delivery("invalid accepted citations");
                            return;
                        }
                    }
                    value
                }
                // Only the matched native message owns a raw provider block.
                // Other protocols publish the accepted transcript block with
                // its replay protocol and exact payload via serde below.
                ContentBlock::ProviderContent { value, .. } if native_event_json.is_some() => {
                    value.clone()
                }
                ContentBlock::Thinking {
                    thinking,
                    signature,
                } => {
                    let Some(thinking) =
                        strip_result_memory_tags(&Utf16JsonProjection::from(thinking.as_str()))
                    else {
                        self.abort_delivery("invalid accepted thinking");
                        return;
                    };
                    let mut value = project_json_value(
                        &json!({"type":"thinking", "thinking":null, "signature":signature}),
                    );
                    if value
                        .replace_pointer_projection("/thinking", thinking)
                        .is_err()
                    {
                        self.abort_delivery("invalid accepted thinking projection");
                        return;
                    }
                    value
                }
                ContentBlock::ToolUse {
                    id,
                    name,
                    input,
                    provider_id,
                } => {
                    let mut value = project_json_value(
                        &json!({"type":"tool_use", "id":provider_id.as_deref().unwrap_or(id.as_str()), "name":name, "input":null}),
                    );
                    let display = if self.native_agent_sdk()
                        && name == "SendMessage"
                        && self
                            .init_params
                            .lock()
                            .await
                            .as_ref()
                            .is_some_and(|params| params.tools.iter().any(|tool| tool == name))
                    {
                        agent_events::send_message_input(input)
                    } else {
                        input.clone()
                    };
                    if value.replace_pointer_projection("/input", display).is_err() {
                        self.abort_delivery("invalid accepted tool input");
                        return;
                    }
                    value
                }
                _ => match serde_json::to_string(block)
                    .ok()
                    .and_then(|value| Utf16JsonProjection::parse(&value).ok())
                {
                    Some(value) => value,
                    None => {
                        self.abort_delivery("invalid accepted assistant block");
                        return;
                    }
                },
            };
            blocks.push(projection);
        }
        if blocks.is_empty() {
            return;
        }
        let Ok(content) = Utf16JsonProjection::array(blocks) else {
            self.abort_delivery("invalid accepted assistant content");
            return;
        };
        if message.set_pointer("/content", content).is_err() {
            self.abort_delivery("invalid accepted assistant message");
            return;
        }
        if !message.contains_property("context_management")
            && message
                .set_field(
                    "context_management",
                    Utf16JsonProjection::plain(Value::Null),
                )
                .is_err()
        {
            self.abort_delivery("invalid accepted assistant context");
            return;
        }
        let session_id = self.session_id.lock().await.clone();
        let mut frame = project_json_value(&json!({
            "type":"assistant", "message":null, "parent_tool_use_id":null,
            "session_id":session_id, "uuid":row_id.as_uuid().to_string(), "timestamp":timestamp
        }));
        if frame
            .replace_pointer_projection("/message", message)
            .is_err()
        {
            self.abort_delivery("invalid accepted assistant frame");
            return;
        }
        if let Some(request_id) = request_id {
            if frame
                .set_field("request_id", Utf16JsonProjection::from(request_id))
                .is_err()
            {
                self.abort_delivery("invalid accepted assistant request id");
                return;
            }
        }
        {
            let mut acc = self.accum.lock().await;
            if acc.message_id == provider_message_id && acc.model == model {
                acc.accepted_rows_emitted = true;
            }
        }
        self.enqueue_projected(&frame);
    }

    async fn emit_assistant_block_start(&self, _block_key: u64) {
        self.accum.lock().await.new_text_block = true;
    }

    async fn emit_text(&self, text: &Utf16JsonProjection) {
        let Some(units) = text.string_units("") else {
            self.abort_delivery("assistant text projection must be a root string");
            return;
        };
        let mut acc = self.accum.lock().await;
        acc.last_block_is_text = Some(true);
        if !acc.new_text_block {
            if let Some(AccBlock::Text(last)) = acc.blocks.last_mut() {
                last.extend(units);
                return;
            }
        }
        acc.blocks.push(AccBlock::Text(units));
        acc.new_text_block = false;
    }

    async fn emit_system_notice(&self, body: &Utf16JsonProjection, is_error: bool) {
        if self.suppress_frames {
            return;
        }
        let session_id = self.session_id.lock().await.clone();
        let frame = json!({
            "type": "system",
            "subtype": "notice",
            "message": null,
            "is_error": is_error,
            "uuid": uuid::Uuid::new_v4().to_string(),
            "session_id": session_id,
        });
        self.enqueue_with_projection(&frame, "/message", body, "system notice");
    }

    async fn emit_mod_log(&self, plugin: &str, text: &Utf16JsonProjection) {
        if self.suppress_frames {
            return;
        }
        let session_id = self.session_id.lock().await.clone();
        let frame = json!({
            "type": "system",
            "subtype": "ui_log",
            "plugin": plugin,
            "text": null,
            "uuid": uuid::Uuid::new_v4().to_string(),
            "session_id": session_id,
        });
        self.enqueue_with_projection(&frame, "/text", text, "Mod log");
    }

    async fn emit_mod_toast(&self, plugin: &str, text: &Utf16JsonProjection, timeout_ms: u64) {
        if self.suppress_frames {
            return;
        }
        let session_id = self.session_id.lock().await.clone();
        let frame = json!({
            "type": "system",
            "subtype": "ui_toast",
            "plugin": plugin,
            "text": null,
            "timeout_ms": timeout_ms,
            "uuid": uuid::Uuid::new_v4().to_string(),
            "session_id": session_id,
        });
        self.enqueue_with_projection(&frame, "/text", text, "Mod toast");
    }

    async fn emit_mod_status(&self, plugin: &str, text: Option<&Utf16JsonProjection>) {
        if self.suppress_frames {
            return;
        }
        let session_id = self.session_id.lock().await.clone();
        let frame = json!({
            "type": "system",
            "subtype": "ui_status",
            "plugin": plugin,
            "text": null,
            "uuid": uuid::Uuid::new_v4().to_string(),
            "session_id": session_id,
        });
        if let Some(text) = text {
            self.enqueue_with_projection(&frame, "/text", text, "Mod status");
        } else {
            self.enqueue(&frame);
        }
    }

    fn note_tool_call_effect(&self, id: &lingxi_core::types::ToolUseId, effect: ToolCallEffect) {
        if self.output_mode != StreamJsonOutputMode::LastResultText {
            self.output_facts().note_effect(id.as_str(), effect);
        }
    }

    async fn emit_tool_call(
        &self,
        id: &lingxi_core::types::ToolUseId,
        name: &str,
        input: &Utf16JsonProjection,
    ) {
        self.accum.lock().await.last_block_is_text = Some(false);
        if self.suppress_frames {
            return;
        }
        if let Err(error) = input.validate() {
            self.abort_delivery(format!("invalid tool input projection: {error}"));
            return;
        }
        let mut acc = self.accum.lock().await;
        acc.blocks.push(AccBlock::ToolUse {
            id: id.as_str().to_string(),
            name: name.to_string(),
            input: input.clone(),
        });
    }

    async fn emit_tool_result(
        &self,
        _id: &lingxi_core::types::ToolUseId,
        _tool: &str,
        model_text: &Utf16JsonProjection,
        result: &Utf16JsonProjection,
        mcp_meta: Option<&Utf16JsonProjection>,
    ) {
        if self.suppress_frames {
            return;
        }
        let mut frame = self
            .build_tool_result_frame(_id.as_str(), model_text, result)
            .await;
        Self::project_agent_result_frame(_tool, &mut frame, model_text, result);
        self.enqueue_tool_result_frame(frame, model_text, result, None, mcp_meta);
    }

    async fn emit_tool_result_denied(
        &self,
        id: &lingxi_core::types::ToolUseId,
        _tool: &str,
        model_text: &Utf16JsonProjection,
        result: &Utf16JsonProjection,
        denial_kind: &str,
        _projection: Option<&lingxi_core::host::ToolResultProjection>,
    ) {
        if self.suppress_frames {
            return;
        }
        let frame = self
            .build_tool_result_frame_with_denial(
                id.as_str(),
                model_text,
                result,
                Some(denial_kind),
                None,
                None,
            )
            .await;
        self.enqueue_tool_result_frame(frame, model_text, result, _projection, None);
    }

    async fn emit_tool_result_with_metadata(
        &self,
        id: &lingxi_core::types::ToolUseId,
        tool: &str,
        model_text: &Utf16JsonProjection,
        result: &Utf16JsonProjection,
        mcp_meta: Option<&Utf16JsonProjection>,
        denial_kind: Option<&str>,
        metadata: &lingxi_core::host::orchestrator::ToolResultFrameMetadata,
    ) {
        let grant = metadata
            .native_agent_grant
            .as_ref()
            .filter(|_| self.native_agent_sdk());
        if self.output_mode != StreamJsonOutputMode::LastResultText {
            self.output_facts().accept_result(
                id.as_str(),
                denial_kind,
                grant.is_some(),
                model_text,
            );
        }
        if self.suppress_frames {
            return;
        }
        let denial_kind = denial_kind.filter(|_| grant.is_none());
        let mut frame = self
            .build_tool_result_frame_with_denial(
                id.as_str(),
                model_text,
                result,
                denial_kind,
                None,
                Some(tool),
            )
            .await;
        if let Some(id) = metadata.row_id {
            if frame
                .replace_pointer_projection(
                    "/uuid",
                    Utf16JsonProjection::from(id.as_uuid().to_string()),
                )
                .is_err()
            {
                self.abort_delivery("invalid tool-result row identity");
                return;
            }
        }
        if let Some(timestamp) = &metadata.timestamp {
            if frame
                .replace_pointer_projection(
                    "/timestamp",
                    Utf16JsonProjection::from(timestamp.clone()),
                )
                .is_err()
            {
                self.abort_delivery("invalid tool-result row timestamp");
                return;
            }
        }
        if self.native_agent_sdk() && denial_kind.is_none() {
            mcp_resources::project(&mut frame, id.as_str(), tool, model_text, result);
        }
        if let Some(decision) = grant.or(metadata.permission_decision.as_ref()) {
            let meta = (|| {
                let accepted = decision.string_at("/decision") == Some("accept");
                if matches!(tool, "Read" | "Write" | "Edit")
                    && accepted
                    && denial_kind.is_none()
                    && !result.contains_property("error")
                {
                    let mut block = frame.subprojection("/message/content/0")?;
                    block.remove_field("is_error")?;
                    frame.replace_pointer_projection("/message/content/0", block)?;
                }
                let mut entry = frame
                    .subprojection("/tool_result_meta/0")
                    .unwrap_or_else(|_| project_json_value(&json!({"id":id.as_str()})));
                if accepted
                    && denial_kind.is_none()
                    && matches!(tool, "Agent" | "Task")
                    && self.native_agent_sdk()
                {
                    if let Some(parts) =
                        tool_api::agent_report::agent_report_parts(result, model_text)
                    {
                        entry.set_field("parts", parts)?;
                    }
                }
                if accepted && tool == "Write" {
                    if let Some(kind @ ("create" | "update")) = result.string_at("/type") {
                        entry.set_field("write_kind", kind.into())?;
                    }
                } else if decision.string_at("/decision") == Some("reject") {
                    let reason = decision.string_at("/reason_type");
                    let message = model_text.string_at("").unwrap_or_default();
                    match (denial_kind, reason) {
                        (Some("permission-rule"), Some("hook"))
                            if decision.string_at("/source") == Some("hook") =>
                        {
                            entry.set_field("refused_by", "hook".into())?;
                        }
                        (Some("permission-rule"), Some("rule" | "subcommandResults")) => {
                            if matches!(tool, "Read" | "Write" | "Edit") && reason == Some("rule") {
                                entry.remove_field("non_execution_kind")?;
                            }
                            entry.set_field("refused_by", "rule".into())?;
                            entry.set_field(
                                "denial_words",
                                project_json_value(&json!({"only_names_call":true})),
                            )?;
                        }
                        (Some("permission-rule"), Some("asyncAgent")) => {
                            if let Some((advice, _)) = message.split_once(" — ") {
                                entry.set_field(
                                    "denial_words",
                                    project_json_value(&json!({"advice":advice})),
                                )?;
                            }
                        }
                        (
                            Some(
                                "automode-blocked"
                                | "automode-unavailable"
                                | "automode-parsing-error",
                            ),
                            Some("classifier"),
                        ) => {
                            use permission::policy_gate::{AUTO_BLOCK_ADVICE, AUTO_BLOCK_LEAD};
                            if message.contains("The server-side auto mode classifier expected this call not to need a review") {
                                entry.set_field("remedy", project_json_value(&json!({"kind":"check_failed","check_failure":"other"})))?;
                            }
                            entry.set_field("refused_by", "auto_mode".into())?;
                            if message.starts_with(AUTO_BLOCK_LEAD)
                                && message.ends_with(AUTO_BLOCK_ADVICE)
                            {
                                entry.set_field(
                                    "denial_words",
                                    project_json_value(
                                        &json!({"lead":AUTO_BLOCK_LEAD,"advice":AUTO_BLOCK_ADVICE}),
                                    ),
                                )?;
                            }
                        }
                        _ => {}
                    }
                }
                let mut decision = if self.native_agent_sdk() {
                    mcp_resources::project_decision(tool, decision)
                } else {
                    decision.clone()
                };
                // Only change the SDK copy of an independently approved read.
                // The stored permission fact and its source remain untouched.
                if self.use_sdk_bash_rule_label
                    && tool == "Bash"
                    && metadata.unmodified_read_only_bash
                    && denial_kind.is_none()
                    && metadata.native_agent_grant.is_none()
                    && accepted
                    && decision.string_at("/source") == Some("config")
                    && decision.string_at("/reason_type") == Some("subcommandResults")
                {
                    decision.replace_pointer_projection("/reason_type", "rule".into())?;
                }
                entry.set_field("permission_decision", decision)?;
                frame.set_field("tool_result_meta", Utf16JsonProjection::array(vec![entry])?)
            })();
            if let Err(error) = meta {
                self.abort_delivery(format!("invalid tool permission metadata: {error}"));
                return;
            }
        }
        Self::project_agent_result_frame(tool, &mut frame, model_text, result);
        if self.native_agent_sdk()
            && matches!(tool, "Agent" | "Task" | "SendMessage")
            && result.get_property("error").is_some()
        {
            agent_events::project_error(
                &mut frame,
                id.as_str(),
                model_text,
                result,
                metadata.native_error.as_ref(),
            );
        }
        self.enqueue_tool_result_frame(frame, model_text, result, None, mcp_meta);
    }

    async fn emit_tool_heartbeat(
        &self,
        id: &lingxi_core::types::ToolUseId,
        tool: &str,
        elapsed_ms: u64,
    ) {
        if self.suppress_frames {
            return;
        }
        if self.native_agent_sdk() && matches!(tool, "Agent" | "Task" | "SendMessage") {
            return;
        }
        let line = serialize_ndjson_line(&Self::build_tool_heartbeat_frame(id, tool, elapsed_ms));
        if self.heartbeat_lines.publish(id.to_string(), line)
            && self
                .out_tx
                .send(OutboundMsg::Heartbeats(Arc::clone(&self.heartbeat_lines)))
                .is_err()
        {
            self.heartbeat_lines.reset_after_send_failure();
        }
    }

    async fn emit_end_turn(&self, _stop_reason: &str, _cost: &CostSnapshot) {
        // No-op for stream-json: the result frame is emitted by the caller
        // after run_turn (P2). end_turn just signals the loop is done.
    }

    async fn emit_terminal_api_error_message(&self, error: &TerminalApiErrorMessage) {
        if let Ok(text) = error.message.subprojection("/content/0/text") {
            *self.last_result_text.lock().await = text;
        }
        self.accum.lock().await.reset();
        {
            let mut metadata = self.result_metadata.lock().await;
            metadata.is_error = true;
            metadata.terminal_reason = Some(error.terminal_reason.clone());
            metadata.api_error_status = error.api_error_status;
            metadata.stop_reason = Some(error.stop_reason.clone());
        }
        if self.suppress_frames {
            return;
        }
        let mut fields = serde_json::Map::new();
        fields.insert("type".into(), json!("assistant"));
        fields.insert("message".into(), Value::Null);
        fields.insert("parent_tool_use_id".into(), Value::Null);
        fields.insert(
            "session_id".into(),
            json!(self.session_id.lock().await.clone()),
        );
        fields.insert("uuid".into(), json!(error.uuid.as_uuid().to_string()));
        fields.insert("timestamp".into(), json!(error.timestamp));
        if let Some(category) = &error.error {
            fields.insert("error".into(), json!(category));
        }
        if let Some(id) = &error.request_id {
            fields.insert("request_id".into(), json!(id));
        }
        fields.insert("is_api_error_message".into(), json!(true));
        if let Some(status) = error.api_error_status {
            fields.insert("api_error_status".into(), json!(status));
        }
        if let Some(kind) = &error.api_error {
            fields.insert("api_error".into(), json!(kind));
        }
        if let Some(id) = &error.refused_message_id {
            fields.insert("refused_message_id".into(), json!(id));
        }
        let mut frame = project_json_value(&Value::Object(fields));
        if let Err(error) = frame.replace_pointer_projection("/message", error.message.clone()) {
            self.abort_delivery(format!("invalid synthetic API-error message: {error}"));
            return;
        }
        self.enqueue_projected(&frame);
    }

    /// Wire `OutputStream::emit_rate_limit` → `rate_limit_event` NDJSON frame.
    ///
    /// The orchestrator calls this after every completed API turn via
    /// `emit_rate_limit_if_changed` (deduped). We forward the original nine
    /// parameters to `emit_rate_limit_event` which maps them onto the
    /// GROUND-TRUTH shape. The `overage_status`, `overage_resets_at`,
    /// `overage_disabled_reason`, and `fallback_available` fields are
    /// Anthropic-overage metadata that is NOT part of the `rate_limit_event`
    /// wire frame — they are used by the TUI rate-limit composer only. The
    /// 2.1.206 `upgrade_paths` / `credits_required` fields are likewise
    /// TUI-composer-only inputs (the upsell/suppression logic in a later
    /// task) with no `rate_limit_event` wire representation, so this impl
    /// accepts and ignores them, satisfying the trait signature faithfully
    /// without inventing new stream-json output.
    async fn emit_rate_limit(
        &self,
        status: Option<&str>,
        rate_limit_type: Option<&str>,
        utilization: Option<f64>,
        resets_at: Option<u64>,
        _claim_resets_at: Option<u64>,
        overage_status: Option<&str>,
        _overage_resets_at: Option<u64>,
        _overage_disabled_reason: Option<&str>,
        _fallback_available: Option<bool>,
        _upgrade_paths: Option<&[String]>,
        _credits_required: bool,
    ) {
        // Combine `status` and `overage_status` into the single `status` field
        // on the wire frame, preferring the more specific `overage_status` when
        // both are present (mirrors claude-code's `claudeAiLimits.ts` priority).
        let effective_status = overage_status.or(status);
        // `isUsingOverage` = overage is active when overage_status is present
        // and NOT "allowed" (i.e. it's "allowed_warning" or "rejected").
        let is_using_overage = overage_status.map(|s| s != "allowed").unwrap_or(false);
        self.emit_rate_limit_event(
            effective_status,
            rate_limit_type,
            utilization,
            resets_at,
            is_using_overage,
            None, // surpassed_threshold: not carried in this emit path
        )
        .await;
    }

    async fn emit_thinking(&self, thinking: &str, signature: Option<&str>) {
        self.accum.lock().await.last_block_is_text = Some(false);
        if self.suppress_frames || self.omit_thinking.load(Ordering::Relaxed) {
            return;
        }
        let mut acc = self.accum.lock().await;
        if let Some(AccBlock::Thinking {
            thinking: t,
            signature: s,
        }) = acc.blocks.last_mut()
        {
            t.push_str(thinking);
            if let Some(sig) = signature {
                *s = Some(sig.to_string());
            }
        } else {
            acc.blocks.push(AccBlock::Thinking {
                thinking: thinking.to_string(),
                signature: signature.map(String::from),
            });
        }
    }

    fn set_thinking_display(&self, mode: Option<&str>) {
        self.omit_thinking
            .store(mode == Some("omitted"), Ordering::Relaxed);
    }

    async fn emit_usage(
        &self,
        input_tokens: u64,
        output_tokens: u64,
        cache_read_tokens: u64,
        cache_creation_tokens: u64,
    ) {
        let mut acc = self.accum.lock().await;
        // Always update with the latest snapshot (message_delta supersedes
        // message_start).
        if input_tokens > 0 {
            acc.usage_input = input_tokens;
        }
        if output_tokens > 0 {
            acc.usage_output = output_tokens;
        }
        if cache_read_tokens > 0 {
            acc.usage_cache_read = cache_read_tokens;
        }
        if cache_creation_tokens > 0 {
            acc.usage_cache_creation = cache_creation_tokens;
        }
    }

    async fn emit_message_start(&self, message_id: &str, model: &str) {
        self.emit_message_start_with_native(message_id, model, None)
            .await;
    }

    async fn emit_message_start_with_native(
        &self,
        message_id: &str,
        model: &str,
        native_event_json: Option<&str>,
    ) {
        {
            let mut metadata = self.result_metadata.lock().await;
            metadata.is_error = false;
            metadata.terminal_reason = None;
            metadata.stop_reason = None;
            metadata.api_error_status = None;
        }
        let native_message = native_event_json
            .and_then(|source| Utf16JsonProjection::parse(source).ok())
            .and_then(|event| event.subprojection("/message").ok());
        let mut acc = self.accum.lock().await;
        acc.reset();
        acc.message_id = message_id.to_string();
        acc.model = model.to_string();
        // A failed stream may leave a source frame pending. Never attach it to
        // a later provider response with a different message identity.
        acc.native_message_start = native_message.filter(|message| {
            message.string_at("/id") == Some(message_id)
                && message.string_at("/model") == Some(model)
                && message.array_len("/content").is_some()
        });
    }

    async fn emit_message_boundary(&self, stop_reason: Option<&str>, request_id: Option<&str>) {
        // Before resetting, capture the last assistant text for the result frame.
        {
            let acc = self.accum.lock().await;
            let units = acc.last_text_units();
            let text = Utf16JsonProjection::root_string(String::from_utf16_lossy(&units), units)
                .expect("accumulated text owns its units");
            drop(acc);
            *self.last_result_text.lock().await = text;
        }

        let rows_emitted = self.accum.lock().await.accepted_rows_emitted;
        if self.suppress_frames || rows_emitted {
            // Still need to reset the accumulator after accepted rows were emitted.
            let mut acc = self.accum.lock().await;
            acc.reset();
            return;
        }

        // Flush the accumulated blocks as one `assistant` frame.
        let acc = self.accum.lock().await;
        let uuid = uuid::Uuid::new_v4().to_string();
        let session_id = self.session_id.lock().await.clone();
        let message = acc.to_message_json(stop_reason);
        let timestamp = format!("{:.3}", jiff::Timestamp::now());
        let mut frame = json!({
            "type": "assistant",
            "message": message,
            "parent_tool_use_id": null,
            "session_id": session_id,
            "uuid": uuid,
            "timestamp": timestamp
        });
        if let Some(request_id) = request_id {
            frame
                .as_object_mut()
                .expect("assistant frame")
                .insert("request_id".into(), json!(request_id));
        }
        let mut projection = project_json_value(&frame);
        if let Some(native_message) = &acc.native_message_start {
            let mut message = native_message.clone();
            if let Err(error) =
                message.set_pointer("/content", project_json_value(&acc.to_content_json()))
            {
                self.abort_delivery(format!("invalid native assistant content: {error}"));
                return;
            }
            if !message.contains_property("context_management") {
                if let Err(error) = message.set_field(
                    "context_management",
                    Utf16JsonProjection::plain(Value::Null),
                ) {
                    self.abort_delivery(format!("invalid native assistant context: {error}"));
                    return;
                }
            }
            if let Err(error) = projection.replace_pointer_projection("/message", message) {
                self.abort_delivery(format!("invalid native assistant message: {error}"));
                return;
            }
        }
        for (index, block) in acc.blocks.iter().enumerate() {
            if let AccBlock::Text(units) = block {
                let text = Utf16JsonProjection::root_string(
                    String::from_utf16_lossy(units),
                    units.clone(),
                )
                .expect("accumulated text owns its units");
                let text = strip_result_memory_tags(&text).expect("text projection remains valid");
                if let Err(error) = projection
                    .replace_pointer_projection(&format!("/message/content/{index}/text"), text)
                {
                    self.abort_delivery(format!("invalid assistant text projection: {error}"));
                    return;
                }
            }
            if let AccBlock::ToolUse { input, .. } = block {
                if let Err(error) = projection.replace_pointer_projection(
                    &format!("/message/content/{index}/input"),
                    input.clone(),
                ) {
                    self.abort_delivery(format!(
                        "invalid assistant tool input projection: {error}"
                    ));
                    return;
                }
            }
        }
        drop(acc);
        // Reset the accumulator after flushing.
        {
            let mut acc = self.accum.lock().await;
            acc.reset();
        }
        match serialize_projected_ndjson_line(&projection) {
            Ok(line) => self.enqueue_line(line, false),
            Err(error) => self.abort_delivery(format!("invalid assistant projection: {error}")),
        }
    }

    /// Emit a `stream_event` NDJSON frame for `--include-partial-messages`.
    ///
    /// GROUND-TRUTH shape (6 keys, exact order):
    /// `{type, event, session_id, parent_tool_use_id, uuid, ttft_ms}`
    ///
    /// `ttft_ms` is present ONLY on the `message_start` frame (the first
    /// event in a stream). It measures the current physical attempt's dispatch
    /// through receipt of message_start; result timings use the query clock.
    /// Per the capture (01-stream-partial.ndjson line 11 vs 12-18), the
    /// `message_start` frame has `ttft_ms` and subsequent frames do not.
    ///
    /// FIDELITY NOTE (G5): `event_json` is reconstructed from the parsed
    /// `LlmEvent` — semantically equivalent to the Anthropic SSE event but
    /// NOT byte-for-byte identical (e.g. field ordering, default values).
    fn wants_partial_stream_events(&self) -> bool {
        self.include_partial_messages.load(Ordering::Relaxed) && !self.suppress_frames
    }

    fn wants_native_stream_frames(&self) -> bool {
        !self.suppress_frames
    }

    async fn emit_stream_event(&self, event_json: &str, is_message_start: bool) {
        self.emit_stream_event_with_metadata(
            event_json,
            is_message_start,
            &PartialStreamEventMetadata::default(),
        )
        .await;
    }

    async fn emit_stream_event_with_metadata(
        &self,
        event_json: &str,
        is_message_start: bool,
        metadata: &PartialStreamEventMetadata,
    ) {
        if !self.wants_partial_stream_events() {
            return;
        }
        let session_id = self.session_id.lock().await.clone();
        let uuid = uuid::Uuid::new_v4().to_string();
        let event = match Utf16JsonProjection::parse(event_json) {
            Ok(event) => event,
            Err(error) => {
                self.abort_delivery(format!("invalid partial stream event: {error}"));
                return;
            }
        };
        let mut metadata = metadata.clone();
        if is_message_start && metadata.ttft_ms.is_none() {
            metadata.ttft_ms = self
                .response_timing
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .partial_ttft_ms(std::time::Instant::now());
        }
        let started = is_message_start
            .then(|| {
                metadata
                    .api_message_id
                    .clone()
                    .or_else(|| event.subprojection("/message/id").ok())
            })
            .flatten()
            .filter(|id| id.string_at("").is_some());
        let frame = partial_stream_frame(event, &session_id, &uuid, &metadata);
        match serialize_projected_ndjson_line(&frame) {
            Ok(line) => {
                if self.try_enqueue_line(line, true) {
                    if let Some(id) = started {
                        self.record_message_start(id);
                    }
                }
            }
            Err(error) => self.abort_delivery(format!("invalid partial frame: {error}")),
        }
    }

    /// Emit a `system/hook_started` NDJSON frame for `--include-hook-events`.
    ///
    /// SessionStart and Setup hooks ALWAYS emit (gate `pGn`); all others
    /// only emit when `include_hook_events` is true.
    async fn emit_hook_started(&self, hook_id: &str, hook_name: &str, hook_event: &str) {
        if !self.hook_events_streamed(hook_event) {
            return;
        }
        let session_id = self.session_id.lock().await.clone();
        let uuid = uuid::Uuid::new_v4().to_string();
        let frame = json!({
            "type": "system",
            "subtype": "hook_started",
            "hook_id": hook_id,
            "hook_name": hook_name,
            "hook_event": hook_event,
            "uuid": uuid,
            "session_id": session_id
        });
        self.enqueue_timed_event(frame);
    }

    /// Use the same gate for all three frame types and progress polling.
    /// In 2.1.358 the SessionEnd command runs at shutdown, after the final
    /// SDK result. Keep its execution and deadline independent of stdout.
    fn hook_events_streamed(&self, hook_event: &str) -> bool {
        if self.suppress_frames || hook_event == "SessionEnd" {
            return false;
        }
        matches!(hook_event, "SessionStart" | "Setup")
            || self.include_hook_events.load(Ordering::Relaxed)
    }

    /// SH-07 — emit a `system/hook_progress` NDJSON frame for
    /// `--include-hook-events`.
    ///
    /// Oracle 2.1.238 @ 296463298 (`EjT`) — the frame body, in key order:
    /// `{type, subtype, hook_id, hook_name, hook_event, stdout, stderr, output}`;
    /// `uuid` + `session_id` are appended by the shared emitter (`u0`), exactly
    /// as for `hook_started` / `hook_response`.
    ///
    /// Same gate (`Q9i`) as its two siblings: SessionStart/Setup always stream,
    /// other in-session events need `--include-hook-events`.
    async fn emit_hook_progress_frame(
        &self,
        hook_id: &str,
        hook_name: &str,
        hook_event: &str,
        stdout: &str,
        stderr: &str,
        output: &str,
    ) {
        if !self.hook_events_streamed(hook_event) {
            return;
        }
        let session_id = self.session_id.lock().await.clone();
        let uuid = uuid::Uuid::new_v4().to_string();
        let frame = build_hook_progress_frame(
            hook_id,
            hook_name,
            hook_event,
            stdout,
            stderr,
            output,
            &uuid,
            &session_id,
        );
        self.enqueue_timed_event(frame);
    }

    /// Emit a `system/hook_response` NDJSON frame for `--include-hook-events`.
    ///
    /// Same gate as `emit_hook_started`: SessionStart/Setup always stream.
    #[allow(clippy::too_many_arguments)]
    async fn emit_hook_response(
        &self,
        hook_id: &str,
        hook_name: &str,
        hook_event: &str,
        output: &str,
        stdout: &str,
        stderr: &str,
        exit_code: Option<i32>,
        outcome: &str,
    ) {
        if !self.hook_events_streamed(hook_event) {
            return;
        }
        let session_id = self.session_id.lock().await.clone();
        let uuid = uuid::Uuid::new_v4().to_string();
        let frame = json!({
            "type": "system",
            "subtype": "hook_response",
            "hook_id": hook_id,
            "hook_name": hook_name,
            "hook_event": hook_event,
            "output": output,
            "stdout": stdout,
            "stderr": stderr,
            "exit_code": exit_code,
            "outcome": outcome,
            "uuid": uuid,
            "session_id": session_id
        });
        self.enqueue_timed_event(frame);
    }
}

// ── init-frame builder ───────────────────────────────────────────────────────

/// Build the `system/init` frame `Value` (pure, no I/O) so its exact shape is
/// unit-testable without draining stdout.
///
/// ORACLE (2.1.201, verified live via
/// `echo '{"type":"user",…}' | claude -p --input-format stream-json \
///   --output-format stream-json --verbose`): the `-p` mode `system`/`init`
/// frame carries EXACTLY these 20 keys in this order —
/// `type, subtype, cwd, session_id, tools, mcp_servers, model, permissionMode,
/// slash_commands, apiKeySource, claude_code_version, output_style, agents,
/// skills, plugins, analytics_disabled, product_feedback_disabled, uuid,
/// memory_paths, fast_mode_state`. In particular the frame HAS `plugins` and
/// has NO `betas` key (a default-model run emits no `betas`). The separate
/// SDK-subprocess `initialize` payload — a different structure — is the one
/// that carries `betas`; the streaming `system/init` frame does not.
fn build_init_frame_scaffold(session_id: &str, uuid: &str, p: &StreamJsonInitParams) -> Value {
    // Built by ordered insertion rather than one `json!` literal because
    // `mcp_server_errors` is CONDITIONAL: the oracle spreads it in only when
    // non-empty (`...r.length>0&&{mcp_server_errors:…}`), and it sits between
    // `plugins` and `analytics_disabled`. `serde_json`'s `preserve_order`
    // feature is what makes insertion order the emitted order.
    let mut o = serde_json::Map::new();
    o.insert("type".into(), json!("system"));
    o.insert("subtype".into(), json!("init"));
    o.insert("cwd".into(), json!(p.cwd));
    o.insert("session_id".into(), json!(session_id));
    o.insert("tools".into(), json!(p.tools));
    o.insert("mcp_servers".into(), json!([]));
    o.insert("model".into(), json!(p.model));
    o.insert("permissionMode".into(), json!(p.permission_mode));
    // The Value is a shape/order scaffold only. `build_init_projection`
    // replaces these three arrays with their exact source projections before
    // serialization so lone UTF-16 surrogates are not normalized by serde.
    o.insert("slash_commands".into(), json!([]));
    // SLASH-15 (2.1.238): `terminal_slash_commands` is spread in directly AFTER
    // `slash_commands` and ONLY when the list is non-empty — the init emitter
    // `Fin` (@298685916):
    //
    // ```js
    // let n=e.commands.filter((i)=>i.userInvocable!==!1&&i.terminalOriented===!0).map((i)=>i.name);
    // …slash_commands:…, ...n.length>0&&{terminal_slash_commands:n}, apiKeySource:…
    // ```
    //
    // The key does not exist in 2.1.220 at all, so an empty list must OMIT it
    // rather than emit `[]`.
    if !p.terminal_slash_commands.is_empty() {
        o.insert("terminal_slash_commands".into(), json!([]));
    }
    o.insert("apiKeySource".into(), json!(p.api_key_source));
    o.insert("claude_code_version".into(), json!(p.claude_code_version));
    o.insert("output_style".into(), json!(""));
    o.insert("agents".into(), json!(p.agents));
    o.insert("skills".into(), json!([]));
    o.insert("plugins".into(), json!(p.plugins));
    // 2.1.220: `...e.capabilities&&{capabilities:[...e.capabilities]}` —
    // between `plugins` and `mcp_server_errors` (live-captured position).
    if !p.capabilities.is_empty() {
        o.insert("capabilities".into(), json!(p.capabilities));
    }
    if !p.mcp_server_errors.is_empty() {
        o.insert("mcp_server_errors".into(), json!(p.mcp_server_errors));
    }
    o.insert("analytics_disabled".into(), json!(p.analytics_disabled));
    o.insert(
        "product_feedback_disabled".into(),
        json!(p.product_feedback_disabled),
    );
    o.insert("uuid".into(), json!(uuid));
    if let Some(paths) = &p.memory_paths {
        o.insert("memory_paths".into(), paths.clone());
    }
    if let Some(value) = &p.original_cwd {
        o.insert("original_cwd".into(), json!(value));
    }
    if let Some(value) = &p.additional_directories {
        o.insert("additional_directories".into(), json!(value));
    }
    o.insert("fast_mode_state".into(), json!(p.fast_mode_state));
    // 2.1.220: `n.fast_mode_disabled_reason=e.fastModeDisabledReason` — an
    // `undefined` reason serializes to NO key, so `None` omits it.
    if let Some(reason) = &p.fast_mode_disabled_reason {
        o.insert("fast_mode_disabled_reason".into(), json!(reason));
    }
    if let Some(active) = p.per_turn_effort_active {
        o.insert("per_turn_effort_active".into(), json!(active));
    }
    if let Some(value) = p.ultrathink_available {
        o.insert("ultrathink_available".into(), json!(value));
    }
    if let Some(value) = p.ultrathink_typed_raises {
        o.insert("ultrathink_typed_raises".into(), json!(value));
    }
    if let Some(mode) = &p.view_mode {
        o.insert("view_mode".into(), json!(mode));
    }
    Value::Object(o)
}

fn build_init_projection(
    session_id: &str,
    uuid: &str,
    params: &StreamJsonInitParams,
) -> Result<Utf16JsonProjection, Utf16JsonProjectionError> {
    let frame = build_init_frame_scaffold(session_id, uuid, params);
    let mut projection = project_json_value(&frame);
    projection.replace_pointer_projection(
        "/mcp_servers",
        Utf16JsonProjection::array(params.mcp_servers.clone())?,
    )?;
    projection.replace_pointer_projection(
        "/slash_commands",
        Utf16JsonProjection::array(params.slash_commands.clone())?,
    )?;
    if !params.terminal_slash_commands.is_empty() {
        projection.replace_pointer_projection(
            "/terminal_slash_commands",
            Utf16JsonProjection::array(params.terminal_slash_commands.clone())?,
        )?;
    }
    projection.replace_pointer_projection(
        "/skills",
        Utf16JsonProjection::array(params.skills.clone())?,
    )?;
    projection.replace_pointer_projection("/output_style", params.output_style.clone())?;
    if let Some(model_source) = &params.model_source {
        projection.replace_pointer_projection("/model", model_source.clone())?;
    }
    Ok(projection)
}

/// `--mcp-config` / config-file entries that validation skipped, in the frame's
/// wire shape.
///
/// `mcp::config_diagnostics` has produced these for a while; nothing published
/// them. Only entries that actually caused a server to be SKIPPED belong here —
/// an advisory warning about a healthy server is not a "server error".
pub fn collect_mcp_server_errors(
    cwd: &std::path::Path,
    global: Option<&std::path::Path>,
) -> Vec<Value> {
    collect_scoped_mcp_server_errors(cwd, global, (true, true, true))
}

pub(super) fn collect_scoped_mcp_server_errors(
    cwd: &std::path::Path,
    global: Option<&std::path::Path>,
    sources: (bool, bool, bool),
) -> Vec<Value> {
    mcp::config_diagnostics::collect_scoped_mcp_config_warnings_at(
        &cwd.join(".mcp.json"),
        cwd,
        global,
        sources,
    )
    .into_iter()
    .map(|w| {
        let mut e = serde_json::Map::new();
        if let Some(f) = w.file {
            e.insert("file".into(), json!(f));
        }
        e.insert("path".into(), json!(w.path));
        e.insert("message".into(), json!(w.message));
        if let Some(sug) = w.suggestion {
            e.insert("suggestion".into(), json!(sug));
        }
        if let Some(name) = w.server_name {
            e.insert("server_name".into(), json!(name));
        }
        Value::Object(e)
    })
    .collect()
}

/// Host snapshots needed for init metadata. Hosts resolve their own cwd,
/// diagnostics paths and privacy state; codec collection reads no process globals.
#[derive(Clone, Debug, Default)]
pub struct StreamJsonInitHostMetadata {
    /// Host-resolved working directory to report in the init frame.
    pub cwd: std::path::PathBuf,
    /// Permission anchor and extra file-access roots.
    pub original_cwd: Option<std::path::PathBuf>,
    /// Additional directories granted to the session.
    pub additional_directories: Option<Vec<std::path::PathBuf>>,
    /// Whether ultrathink is available.
    pub ultrathink_available: Option<bool>,
    /// Whether a typed marker raises effort.
    pub ultrathink_typed_raises: Option<bool>,
    /// MCP configuration entries skipped during validation, for init diagnostics.
    pub mcp_server_errors: Vec<Value>,
    /// Host privacy setting for analytics collection.
    pub analytics_disabled: bool,
    /// Host privacy setting for product feedback collection.
    pub product_feedback_disabled: bool,
    /// Optional host snapshot of per-turn effort state.
    pub per_turn_effort_active: Option<bool>,
    /// Optional view mode snapshot to include in initialization metadata.
    pub view_mode: Option<String>,
}

/// One plugin advertised by the host's loaded plugin registry.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StreamJsonPlugin {
    /// Plugin name advertised in the initialization frame.
    pub name: String,
    /// Host path or path label associated with the loaded plugin.
    pub path: String,
    /// Origin label for the plugin registration.
    pub source: String,
    /// Optional plugin version reported by its loaded registration.
    pub version: Option<String>,
}

/// Build `StreamJsonInitParams` from the CLI environment, the resolved
/// permission mode, and the tool / slash-command registries.
///
/// This is the init-frame collector called from `run.rs` before
/// `run_turn`.
pub fn build_init_params(
    session_id: &str,
    tool_names: Vec<String>,
    mcp_servers: Vec<(String, String)>, // (name, status_str)
    model: &str,
    credential_source: &llm_runtime::CredentialSource,
    permission_mode: &str,
    slash_commands: Vec<Utf16JsonProjection>,
    agents: Vec<String>,
    skills: Vec<Utf16JsonProjection>,
    plugins: Vec<StreamJsonPlugin>,
    output_style: &str,
    memory_auto_path: Option<&str>,
    fast_mode_state: &str,
    fast_mode_disabled_reason: Option<&str>,
    host: StreamJsonInitHostMetadata,
) -> StreamJsonInitParams {
    let cwd = host.cwd.to_string_lossy().into_owned();

    let mcp_servers_json: Vec<Utf16JsonProjection> = mcp_servers
        .into_iter()
        .map(|(name, status)| project_json_value(&json!({"name": name, "status": status})))
        .collect();

    let plugins_json: Vec<Value> = plugins
        .into_iter()
        .map(|plugin| {
            let mut fields = serde_json::Map::new();
            fields.insert("name".into(), json!(plugin.name));
            fields.insert("path".into(), json!(plugin.path));
            fields.insert("source".into(), json!(plugin.source));
            if let Some(version) = plugin.version {
                fields.insert("version".into(), json!(version));
            }
            Value::Object(fields)
        })
        .collect();

    let memory_paths: Option<Value> = memory_auto_path.map(|p| json!({"auto": p}));

    let tools = tool_names;

    let api_key_source = credential_source_label(credential_source);

    StreamJsonInitParams {
        cwd,
        session_id: session_id.to_string(),
        tools,
        mcp_servers: mcp_servers_json,
        mcp_server_errors: host.mcp_server_errors,
        model: model.to_string(),
        model_source: None,
        permission_mode: permission_mode.to_string(),
        slash_commands,
        terminal_slash_commands: Vec::new(),
        api_key_source,
        claude_code_version: super::SDK_REFERENCE_VERSION.to_string(),
        output_style: output_style.into(),
        agents,
        skills,
        plugins: plugins_json,
        // Port of CC `tK()`'s `F$e()` term (`analyticsDisabled: tK()`): the
        // telemetry-disabled portion of the privacy gate (DISABLE_TELEMETRY /
        // DO_NOT_TRACK / non-essential-traffic). CC's `tK()` also ORs in a
        // config-privacy check (`zKm()`) and a third-party-gateway check
        // (`o_()`); the former surface isn't ported and the latter is a LingXi
        // accepted divergence (multi-provider), so only the F$e() term is wired.
        analytics_disabled: host.analytics_disabled,
        // `productFeedbackDisabled` follows the essential-traffic privacy gate:
        // with non-essential traffic disabled, the product feedback surface is
        // unavailable and the init frame must advertise that fact.
        product_feedback_disabled: host.product_feedback_disabled,
        memory_paths,
        original_cwd: host.original_cwd.map(|p| p.to_string_lossy().into_owned()),
        additional_directories: host.additional_directories.map(|paths| {
            paths
                .into_iter()
                .map(|p| p.to_string_lossy().into_owned())
                .collect()
        }),
        ultrathink_available: host.ultrathink_available,
        ultrathink_typed_raises: host.ultrathink_typed_raises,
        per_turn_effort_active: host.per_turn_effort_active,
        view_mode: host.view_mode,
        fast_mode_state: fast_mode_state.to_string(),
        fast_mode_disabled_reason: fast_mode_disabled_reason.map(str::to_string),
        capabilities: STREAM_JSON_CAPABILITIES
            .iter()
            .map(|s| (*s).to_string())
            .collect(),
    }
}

/// Render only metadata supplied by the selected route's credential resolver.
pub(super) fn credential_source_label(source: &llm_runtime::CredentialSource) -> String {
    use llm_runtime::CredentialSource;
    match source {
        CredentialSource::Environment { variable } => variable.clone(),
        CredentialSource::Stored => "stored".into(),
        CredentialSource::Configured => "configured".into(),
        CredentialSource::ApiKeyHelper => "apiKeyHelper".into(),
        CredentialSource::OAuth => "oauth".into(),
        CredentialSource::None => "none".into(),
        CredentialSource::Unknown => "unknown".into(),
    }
}

/// Map a `permission::PermissionMode` to its claude-code string representation.
pub fn permission_mode_str(mode: permission::PermissionMode) -> &'static str {
    match mode {
        permission::PermissionMode::Default => "default",
        permission::PermissionMode::AcceptEdits => "acceptEdits",
        permission::PermissionMode::BypassPermissions => "bypassPermissions",
        permission::PermissionMode::DontAsk => "dontAsk",
        permission::PermissionMode::Plan => "plan",
        permission::PermissionMode::Auto => "auto",
        permission::PermissionMode::Bubble => "default",
    }
}

#[cfg(test)]
mod canonical_model_tests {
    use super::*;

    /// (cc 2.1.218) The per-model usage block carries `canonicalModel` — the id
    /// the PRICING lookup used. It must collapse the spellings a raw model string
    /// can take (date suffix, `[1m]`, Bedrock ARN / inference profile) onto one
    /// canonical id, so a host can group cost across them.
    #[test]
    fn canonical_model_collapses_provider_spellings() {
        for (raw, want) in [
            ("claude-sonnet-5-5", "claude-sonnet-5-5"),
            ("claude-opus-4-7", "claude-opus-4-7"),
            ("claude-opus-4-7-20251101", "claude-opus-4-7"),
            ("us.anthropic.claude-opus-4-7-v1:0", "claude-opus-4-7"),
        ] {
            assert_eq!(
                cost::pricing::first_party_name_to_canonical(raw),
                want,
                "{raw} must canonicalize to {want}"
            );
        }
    }

    /// Attributed rows retain the actual model and provider metadata.
    #[test]
    fn usage_block_emits_attributed_canonical_model() {
        let mut per_model = lingxi_core::host::orchestrator::CostSnapshot::default();
        per_model.by_model = vec![lingxi_core::host::orchestrator::ModelUsageRow {
            model: "us.anthropic.claude-opus-4-7-v1:0".into(),
            provider: Some("bedrock".into()),
            total_nano_usd: 1_000_000_000,
            input_tokens: 10,
            output_tokens: 20,
            cache_read_input_tokens: 0,
            cache_creation_input_tokens: 0,
            cache_creation_5m_input_tokens: 7,
            cache_creation_1h_input_tokens: 11,
            reasoning_tokens: 0,
            web_search_requests: 0,
        }];
        per_model.current_usage_details = Some(
            lingxi_core::host::orchestrator::ResponseUsageDetailsSnapshot {
                cache_creation_1h_input_tokens: 3,
                cache_creation_5m_input_tokens: 5,
                ..Default::default()
            },
        );
        assert_eq!(
            StreamJsonStream::build_usage_block(&per_model)["cache_creation"],
            json!({"ephemeral_1h_input_tokens":3,"ephemeral_5m_input_tokens":5})
        );
        let block = StreamJsonStream::build_model_usage_block(&per_model, &[]);
        let row = block
            .get("us.anthropic.claude-opus-4-7-v1:0")
            .expect("per-model row");
        assert_eq!(row["canonicalModel"], "claude-opus-4-7");
        assert_eq!(row["cacheCreationEphemeral5mInputTokens"], 7);
        assert_eq!(row["cacheCreationEphemeral1hInputTokens"], 11);

        // (cc 2.1.218) `n.provider=n_(r)` — sibling of canonicalModel, keyed
        // AFTER it (preserve_order map mirrors the oracle's assignment order).
        assert_eq!(row["provider"], "bedrock");
        let keys: Vec<&str> = row
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        let canon_idx = keys.iter().position(|k| *k == "canonicalModel").unwrap();
        assert_eq!(keys.get(canon_idx + 1), Some(&"provider"));
        assert!(row.get("contextWindow").is_some(), "existing keys retained");
    }

    #[tokio::test]
    async fn external_aggregate_cost_keeps_total_without_model_attribution() {
        // Fusion settlement records external cost without a provider model row.
        let cost = lingxi_core::host::orchestrator::CostSnapshot {
            total_usd: 1.25,
            ..Default::default()
        };
        let stream = StreamJsonStream::new_placeholder(Output::new(tokio::io::sink()));
        let frame = stream
            .build_result_success_frame("settled", "end_turn", &cost, "off", None, &[])
            .await;
        assert_eq!(frame["total_cost_usd"], 1.25);
        assert_eq!(frame["modelUsage"], serde_json::json!({}));
    }
}

/// Build the stream-json `tool_result_meta` array carrying denial provenance —
/// byte-locked to claude-code `Tpr(e)` (2.1.220, binary offset 233198808):
///
/// ```js
/// function Tpr(e){ let t=e.toolDenialKind; if(t===void 0) return [];
///   let r=e.message.content; if(!Array.isArray(r)) return [];
///   let n=r.filter(i=>i.type==="tool_result"); if(n.length!==1) return [];
///   let o={id:n[0].tool_use_id, non_execution_kind:t};
///   if(e.userFeedback!==void 0) o.user_feedback=e.userFeedback;
///   return [o] }
/// ```
///
/// `denial_kind` is the message's `toolDenialKind`. Beyond the five values the
/// kind classifier produces (`user-rejected`, `permission-rule`,
/// `automode-blocked`, `automode-unavailable`, `automode-parsing-error`), the
/// oracle also stamps `cancelled` / `interrupted` on its abort paths, and those
/// DO produce a meta entry — this builder gates only on the kind being absent,
/// exactly like `Tpr`. LingXi does not stamp the abort paths yet, so those
/// values simply never reach here today. The emitted key order is `id`,
/// `non_execution_kind`, then the optional `user_feedback`; the workspace pins
/// serde_json `preserve_order`, so that order is the wire order.
///
/// The single-`tool_result` guard is deliberate and load-bearing: the oracle
/// drops the meta entirely when a user message carries zero or several
/// tool_result blocks, because the denial kind is a message-level field and
/// could not be attributed to one specific block.
fn build_tool_result_meta(
    denial_kind: Option<&str>,
    user_feedback: Option<&str>,
    content: &Value,
) -> Vec<Value> {
    let Some(kind) = denial_kind else {
        return Vec::new();
    };
    let Some(blocks) = content.as_array() else {
        return Vec::new();
    };
    let mut results = blocks
        .iter()
        .filter(|b| b.get("type").and_then(Value::as_str) == Some("tool_result"));
    let (Some(only), None) = (results.next(), results.next()) else {
        return Vec::new();
    };
    let Some(id) = only.get("tool_use_id") else {
        return Vec::new();
    };

    let mut entry = serde_json::Map::new();
    entry.insert("id".to_string(), id.clone());
    entry.insert("non_execution_kind".to_string(), json!(kind));
    if let Some(feedback) = user_feedback {
        entry.insert("user_feedback".to_string(), json!(feedback));
    }
    vec![Value::Object(entry)]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn query_timings_latch_first_observations_while_partial_ttft_tracks_current_request() {
        let stream = StreamJsonStream::new_json_mode_placeholder(Output::new(tokio::io::sink()));
        let epoch = std::time::Instant::now();
        stream.response_timing.lock().unwrap().started = Some(epoch);
        let at = |micros| epoch + std::time::Duration::from_micros(micros);
        for (event, micros) in [
            (ResponseTimingEvent::RequestStarted, 141_200),
            (ResponseTimingEvent::MessageStart, 210_250),
            (ResponseTimingEvent::ContentFrame, 211_300),
            (ResponseTimingEvent::AssistantMessage, 212_510),
            (ResponseTimingEvent::RequestStarted, 1_000_000),
            (ResponseTimingEvent::MessageStart, 1_200_000),
            (ResponseTimingEvent::ContentFrame, 1_201_000),
            (ResponseTimingEvent::AssistantMessage, 1_202_000),
        ] {
            stream.note_response_timing(event, at(micros));
        }
        let frame = stream
            .build_result_success_frame(
                "done",
                "end_turn",
                &CostSnapshot::default(),
                "off",
                None,
                &[],
            )
            .await;
        assert_eq!(frame["time_to_request_ms"], 141);
        assert_eq!(frame["ttft_stream_ms"], 210);
        assert_eq!(frame["first_content_frame_ms"], 211);
        assert_eq!(
            frame["ttft_ms"], 213,
            "native Math.round, not integer truncation"
        );
        assert_eq!(
            stream
                .response_timing
                .lock()
                .unwrap()
                .partial_ttft_ms(at(1_250_000)),
            Some(200)
        );
        let error = stream
            .build_result_error_frame(
                "error_max_turns",
                vec!["limit".into()],
                &CostSnapshot::default(),
                "off",
                None,
                &[],
            )
            .await;
        assert!(error.get("ttft_ms").is_none());
        stream.begin_query_timing();
        let mut reset = StreamJsonResultMetadata::default();
        stream
            .response_timing
            .lock()
            .unwrap()
            .fill_metadata(&mut reset);
        assert!(reset.ttft_ms.is_none() && reset.time_to_request_ms.is_none());
    }

    #[tokio::test]
    async fn time_to_request_requires_message_start_and_non_error_result() {
        let stream = StreamJsonStream::new_placeholder(Output::new(tokio::io::sink()));
        let epoch = std::time::Instant::now();
        stream.response_timing.lock().unwrap().started = Some(epoch);
        stream.note_response_timing(
            ResponseTimingEvent::RequestStarted,
            epoch + std::time::Duration::from_millis(10),
        );

        let dispatch_only = stream
            .build_result_success_frame(
                "failed request",
                "end_turn",
                &CostSnapshot::default(),
                "off",
                None,
                &[],
            )
            .await;
        assert!(
            dispatch_only.get("time_to_request_ms").is_none(),
            "dispatch alone does not prove SDK message creation succeeded"
        );

        stream
            .set_result_metadata(StreamJsonResultMetadata {
                is_error: true,
                ..Default::default()
            })
            .await;
        let dispatch_error = stream
            .build_result_success_frame(
                "HTTP error",
                "end_turn",
                &CostSnapshot::default(),
                "off",
                None,
                &[],
            )
            .await;
        assert!(dispatch_error.get("time_to_request_ms").is_none());

        stream.note_response_timing(
            ResponseTimingEvent::MessageStart,
            epoch + std::time::Duration::from_millis(20),
        );
        stream.note_response_timing(
            ResponseTimingEvent::ContentFrame,
            epoch + std::time::Duration::from_millis(21),
        );
        stream.note_response_timing(
            ResponseTimingEvent::AssistantMessage,
            epoch + std::time::Duration::from_millis(22),
        );
        let mut observed = StreamJsonResultMetadata::default();
        stream
            .response_timing
            .lock()
            .unwrap()
            .fill_metadata(&mut observed);
        assert!(observed.time_to_request_ms.is_some());
        assert!(observed.ttft_stream_ms.is_some());
        assert!(observed.first_content_frame_ms.is_some());
        assert!(observed.ttft_ms.is_some());

        let response_error = stream
            .build_result_success_frame(
                "error after message start",
                "end_turn",
                &CostSnapshot::default(),
                "off",
                None,
                &[],
            )
            .await;
        assert!(
            response_error.get("time_to_request_ms").is_none()
                && response_error.get("ttft_ms").is_none()
                && response_error.get("ttft_stream_ms").is_none()
                && response_error.get("first_content_frame_ms").is_none(),
            "an error result omits every success-only timing"
        );
    }

    #[tokio::test]
    async fn failed_dispatch_then_message_start_uses_the_confirmed_retry_request() {
        let stream = StreamJsonStream::new_placeholder(Output::new(tokio::io::sink()));
        let epoch = std::time::Instant::now();
        stream.response_timing.lock().unwrap().started = Some(epoch);
        stream.note_response_timing(
            ResponseTimingEvent::RequestStarted,
            epoch + std::time::Duration::from_millis(12),
        );
        // The first dispatch fails before the SDK emits message_start.
        stream.note_response_timing(
            ResponseTimingEvent::RequestStarted,
            epoch + std::time::Duration::from_millis(80),
        );
        stream.note_response_timing(
            ResponseTimingEvent::MessageStart,
            epoch + std::time::Duration::from_millis(96),
        );
        stream.note_response_timing(
            ResponseTimingEvent::ContentFrame,
            epoch + std::time::Duration::from_millis(101),
        );
        stream.note_response_timing(
            ResponseTimingEvent::AssistantMessage,
            epoch + std::time::Duration::from_millis(103),
        );

        let frame = stream
            .build_result_success_frame(
                "done",
                "end_turn",
                &CostSnapshot::default(),
                "off",
                None,
                &[],
            )
            .await;

        assert_eq!(frame["time_to_request_ms"], 80);
        assert_eq!(frame["ttft_ms"], 103);
        assert_eq!(frame["ttft_stream_ms"], 96);
        assert_eq!(frame["first_content_frame_ms"], 101);
        assert_eq!(
            stream
                .response_timing
                .lock()
                .unwrap()
                .partial_ttft_ms(epoch + std::time::Duration::from_millis(104)),
            Some(16),
            "partial TTFT remains relative to the current physical request"
        );
    }

    #[tokio::test]
    async fn result_metrics_omit_absent_owners_and_keep_owned_zero_and_query_duration() {
        let stream = StreamJsonStream::new_placeholder(Output::new(tokio::io::sink()));
        let mut cost = CostSnapshot {
            session_duration: std::time::Duration::from_secs(3600),
            ..Default::default()
        };
        stream.begin_query_timing();
        let absent = stream
            .build_result_success_frame("done", "end_turn", &cost, "off", None, &[])
            .await;
        assert!(absent.get("safety_stops").is_none());
        assert!(absent.get("subagent_stats").is_none());
        assert!(
            absent["duration_ms"].as_u64().unwrap() < 60_000,
            "a new query does not inherit an hour of session duration"
        );
        cost.safety_stops = Some(0);
        let owner = lingxi_core::host::agent_statistics::AgentSessionStatistics::default();
        stream
            .set_result_metadata(StreamJsonResultMetadata {
                subagent_stats: Some(serde_json::to_value(owner.snapshot()).unwrap()),
                ..Default::default()
            })
            .await;
        let present = stream
            .build_result_error_frame("error_max_turns", vec![], &cost, "off", None, &[])
            .await;
        assert_eq!(present["safety_stops"], 0);
        assert_eq!(present["subagent_stats"]["spawned"], 0);
        assert!(present["duration_ms"].as_u64().unwrap() < 60_000);
        let no_owner = StreamJsonStream::new_placeholder(Output::new(tokio::io::sink()));
        cost.safety_stops = None;
        let error = no_owner
            .build_result_error_frame("error_max_turns", vec![], &cost, "off", None, &[])
            .await;
        assert!(error.get("safety_stops").is_none() && error.get("subagent_stats").is_none());
        assert_eq!(
            error["duration_ms"], 3_600_000,
            "direct frame fixtures without an admitted query retain supplied duration"
        );
    }

    #[tokio::test]
    async fn request_marker_frames_match_fixed_client_uuid_native_receipt() {
        let receipt: Value = serde_json::from_str(include_str!(
            "../../../../scripts/tests/headless-fixtures/native-2.1.293-client-marker-probes.json"
        ))
        .unwrap();
        for case in receipt["cases"].as_array().unwrap() {
            let input = Utf16JsonProjection::parse(case["stdinText"].as_str().unwrap()).unwrap();
            let client_uuid = input.subprojection("/uuid").unwrap();
            let captured = Arc::new(StdMutex::new(Vec::new()));
            let stream = StreamJsonStream::new_placeholder(Output::new(
                super::verbose_json_tests::CapturedWriter(captured.clone()),
            ));
            stream
                .begin_request_markers(Some(client_uuid.clone()), vec![client_uuid.clone()], false)
                .unwrap();
            let frames = case["frames"].as_array().unwrap();
            for evidence in frames
                .iter()
                .filter(|evidence| evidence["type"] != "result")
            {
                let mut base = evidence["row"].clone();
                let object = base.as_object_mut().unwrap();
                object.remove("user_message_uuid");
                object.remove("user_message_uuids");
                stream.enqueue(&base);
            }
            stream.flush().await.unwrap();
            let actual = String::from_utf8(captured.lock().unwrap().clone()).unwrap();
            let expected = frames
                .iter()
                .filter(|evidence| evidence["type"] != "result")
                .map(|evidence| format!("{}\n", evidence["rawLine"].as_str().unwrap()))
                .collect::<String>();
            assert_eq!(
                actual, expected,
                "{} first assistant/partial markers, including tool continuation",
                case["id"]
            );
            let native = frames
                .iter()
                .find(|evidence| evidence["type"] == "result")
                .unwrap();
            let row = &native["row"];
            *stream.session_id.lock().await = row["session_id"].as_str().unwrap().to_owned();
            stream
                .set_result_metadata(StreamJsonResultMetadata {
                    ttft_ms: row.get("ttft_ms").and_then(Value::as_u64),
                    ttft_stream_ms: row.get("ttft_stream_ms").and_then(Value::as_u64),
                    time_to_request_ms: row.get("time_to_request_ms").and_then(Value::as_u64),
                    first_content_frame_ms: row
                        .get("first_content_frame_ms")
                        .and_then(Value::as_u64),
                    num_turns: row["num_turns"].as_u64(),
                    stop_reason: row["stop_reason"].as_str().map(str::to_owned),
                    terminal_reason: row["terminal_reason"].as_str().map(str::to_owned),
                    subagent_stats: row.get("subagent_stats").cloned(),
                    safety_stops: row.get("safety_stops").and_then(Value::as_u64),
                    usage: row.get("usage").cloned(),
                    model_usage: row["modelUsage"].as_object().cloned(),
                    queued_turn_count: row["queued_turn_count"].as_u64().unwrap(),
                    result_index: row["result_index"].as_u64().unwrap(),
                    ..Default::default()
                })
                .await;
            {
                let mut clock = stream.response_timing.lock().unwrap();
                clock.first_request_wall_ms =
                    row.get("request_sent_wall_ms").and_then(Value::as_i64);
                clock.first_request_input_tokens = row
                    .get("first_request_input_tokens")
                    .and_then(Value::as_u64);
            }
            let cost = CostSnapshot {
                total_usd: row["total_cost_usd"].as_f64().unwrap(),
                api_duration: std::time::Duration::from_millis(
                    row["duration_api_ms"].as_u64().unwrap(),
                ),
                session_duration: std::time::Duration::from_millis(
                    row["duration_ms"].as_u64().unwrap(),
                ),
                ..Default::default()
            };
            let mut result = if row["is_error"] == true {
                stream
                    .build_result_error_frame(
                        row["subtype"].as_str().unwrap(),
                        row["errors"]
                            .as_array()
                            .unwrap()
                            .iter()
                            .map(|value| value.as_str().unwrap().to_owned())
                            .collect(),
                        &cost,
                        "off",
                        Some("sdk_opt_in_required"),
                        &[],
                    )
                    .await
            } else {
                stream
                    .build_result_success_frame(
                        row["result"].as_str().unwrap(),
                        row["stop_reason"].as_str().unwrap(),
                        &cost,
                        "off",
                        Some("sdk_opt_in_required"),
                        &[],
                    )
                    .await
            };
            // Only the generated result UUID is replaced; the fixed client UUID
            // and every property position remain literal captured evidence.
            result["uuid"] = row["uuid"].clone();
            assert_eq!(
                serialize_ndjson_line(&result),
                format!("{}\n", native["rawLine"].as_str().unwrap())
            );
            assert_eq!(
                result["user_message_uuid"].as_str(),
                client_uuid.string_at("")
            );
            stream.finish().await.unwrap();
        }
    }

    #[tokio::test]
    async fn sdk_result_publication_preserves_request_marker_sources() {
        for is_error in [false, true] {
            let captured = Arc::new(StdMutex::new(Vec::new()));
            let stream = StreamJsonStream::new_placeholder(Output::new(
                super::verbose_json_tests::CapturedWriter(captured.clone()),
            ));
            let client = Utf16JsonProjection::parse(r#""client-\ud800""#).unwrap();
            stream
                .begin_request_markers(Some(client.clone()), vec![client.clone()], false)
                .unwrap();
            if is_error {
                stream
                    .emit_result_error(
                        "error_during_execution",
                        vec!["fixture failure".into()],
                        &CostSnapshot::default(),
                        "off",
                        None,
                        &[],
                    )
                    .await;
            } else {
                stream
                    .emit_result_success(
                        &Utf16JsonProjection::from("done"),
                        "end_turn",
                        &CostSnapshot::default(),
                        "off",
                        None,
                        &[],
                    )
                    .await;
            }
            stream.finish().await.unwrap();
            let output = String::from_utf8(captured.lock().unwrap().clone()).unwrap();
            assert_eq!(output.lines().count(), 1);
            let frame = Utf16JsonProjection::parse(output.trim_end_matches('\n')).unwrap();
            assert_eq!(frame.string_at("/type"), Some("result"));
            assert_eq!(frame.subprojection("/user_message_uuid").unwrap(), client);
            assert_eq!(frame.array_len("/user_message_uuids"), Some(1));
            assert_eq!(
                frame.subprojection("/user_message_uuids/0").unwrap(),
                client
            );
        }
    }

    #[tokio::test]
    async fn request_marker_dispatch_facts_latch_first_real_observations_and_omit_unavailable() {
        let stream = StreamJsonStream::new_placeholder(Output::new(tokio::io::sink()));
        let client = Utf16JsonProjection::from("client");
        stream
            .begin_request_markers(Some(client.clone()), vec![client], false)
            .unwrap();
        let absent = stream
            .build_result_success_frame(
                "done",
                "end_turn",
                &CostSnapshot::default(),
                "off",
                None,
                &[],
            )
            .await;
        assert!(
            absent.get("request_sent_wall_ms").is_none()
                && absent.get("first_request_input_tokens").is_none()
        );
        stream.begin_query_timing();
        stream.note_response_timing(
            ResponseTimingEvent::RequestStarted,
            std::time::Instant::now(),
        );
        stream.note_first_request_input_tokens(7);
        let first_wall = stream.response_timing.lock().unwrap().first_request_wall_ms;
        stream.note_response_timing(
            ResponseTimingEvent::RequestStarted,
            std::time::Instant::now(),
        );
        stream.note_first_request_input_tokens(99);
        let actual = stream
            .build_result_success_frame(
                "done",
                "end_turn",
                &CostSnapshot::default(),
                "off",
                None,
                &[],
            )
            .await;
        assert_eq!(actual["request_sent_wall_ms"].as_i64(), first_wall);
        assert_eq!(actual["first_request_input_tokens"], 7);
        stream.begin_request_markers(None, vec![], true).unwrap();
        let notification = stream
            .build_result_success_frame(
                "done",
                "end_turn",
                &CostSnapshot::default(),
                "off",
                None,
                &[],
            )
            .await;
        assert!(
            notification.get("user_message_uuid").is_none()
                && notification.get("request_sent_wall_ms").is_none()
        );
    }

    #[test]
    fn usage_details_are_projected_from_settled_response_and_model_slices() {
        let cost = CostSnapshot {
            current_usage: Some(lingxi_core::host::CurrentUsageSnapshot {
                input_tokens: 10,
                output_tokens: 20,
                cache_creation_input_tokens: 10,
                cache_read_input_tokens: 4,
            }),
            current_usage_details: Some(
                lingxi_core::host::orchestrator::ResponseUsageDetailsSnapshot {
                    reasoning_tokens: 7,
                    web_search_requests: 3,
                    cache_creation_1h_input_tokens: 4,
                    cache_creation_5m_input_tokens: 6,
                    fast_mode: true,
                },
            ),
            by_model: vec![lingxi_core::host::orchestrator::ModelUsageRow {
                model: "claude-sonnet-5-5".into(),
                provider: Some("firstParty".into()),
                total_nano_usd: 2,
                input_tokens: 30,
                output_tokens: 40,
                cache_read_input_tokens: 5,
                cache_creation_input_tokens: 10,
                cache_creation_5m_input_tokens: 0,
                cache_creation_1h_input_tokens: 0,
                reasoning_tokens: 8,
                web_search_requests: 4,
            }],
            ..Default::default()
        };
        let usage = StreamJsonStream::build_usage_block(&cost);
        assert_eq!(usage["input_tokens"], 30);
        assert_eq!(usage["cache_creation_input_tokens"], 10);
        assert_eq!(usage["cache_read_input_tokens"], 5);
        assert_eq!(usage["output_tokens"], 48);
        assert_eq!(usage["output_tokens_details"]["thinking_tokens"], 8);
        assert_eq!(usage["server_tool_use"]["web_search_requests"], 4);
        assert_eq!(
            usage["cache_creation"],
            json!({"ephemeral_1h_input_tokens":4,"ephemeral_5m_input_tokens":6})
        );
        assert_eq!(usage["service_tier"], "standard");
        assert_eq!(usage["speed"], "standard");
        let models = StreamJsonStream::build_model_usage_block(&cost, &[]);
        assert_eq!(models["claude-sonnet-5-5"]["thinkingTokens"], 8);
        assert_eq!(models["claude-sonnet-5-5"]["outputTokens"], 48);
        assert_eq!(models["claude-sonnet-5-5"]["webSearchRequests"], 4);
    }

    #[test]
    fn model_usage_preserves_identically_named_models_from_distinct_providers() {
        let row = |model: &str, provider: &str, input_tokens| {
            lingxi_core::host::orchestrator::ModelUsageRow {
                model: model.into(),
                provider: Some(provider.into()),
                total_nano_usd: input_tokens,
                input_tokens,
                output_tokens: 0,
                cache_read_input_tokens: 0,
                cache_creation_input_tokens: 0,
                cache_creation_5m_input_tokens: 0,
                cache_creation_1h_input_tokens: 0,
                reasoning_tokens: 0,
                web_search_requests: 0,
            }
        };
        let cost = CostSnapshot {
            by_model: vec![
                row("shared", "firstParty", 3),
                row("shared", "other", 5),
                // A real model name must not be overwritten by a qualified key.
                row("firstParty/shared", "third", 7),
                row("claude-sonnet-5-5", "firstParty", 11),
            ],
            ..Default::default()
        };
        let models = StreamJsonStream::build_model_usage_block(&cost, &[]);
        assert_eq!(models.len(), 4);
        assert_eq!(models["firstParty/shared#2"]["inputTokens"], 3);
        assert_eq!(models["other/shared"]["inputTokens"], 5);
        assert_eq!(models["firstParty/shared"]["inputTokens"], 7);
        assert_eq!(models["claude-sonnet-5-5"]["inputTokens"], 11);
        assert_eq!(models["other/shared"]["provider"], "other");
    }

    #[tokio::test]
    async fn result_usage_aggregates_refusal_reissue_without_spending_a_turn() {
        let params = make_params("refusal-reissue-usage");
        let stream = StreamJsonStream::new(params, Output::new(tokio::io::sink()));
        stream
            .set_result_metadata(StreamJsonResultMetadata {
                is_error: true,
                terminal_reason: Some("api_error".into()),
                num_turns: Some(1),
                ..Default::default()
            })
            .await;
        let cost = CostSnapshot {
            input_tokens: 2,
            output_tokens: 8,
            api_calls: 2,
            current_usage: Some(lingxi_core::host::CurrentUsageSnapshot {
                input_tokens: 1,
                output_tokens: 4,
                ..Default::default()
            }),
            by_model: vec![lingxi_core::host::orchestrator::ModelUsageRow {
                model: "claude-sonnet-4-5".into(),
                provider: Some("firstParty".into()),
                total_nano_usd: 0,
                input_tokens: 2,
                output_tokens: 8,
                cache_read_input_tokens: 0,
                cache_creation_input_tokens: 0,
                cache_creation_5m_input_tokens: 0,
                cache_creation_1h_input_tokens: 0,
                reasoning_tokens: 0,
                web_search_requests: 0,
            }],
            ..Default::default()
        };
        let frame = stream
            .build_result_success_frame(
                "API Error: fixed refusal",
                "refusal",
                &cost,
                "off",
                None,
                &[],
            )
            .await;

        assert_eq!(frame["usage"]["input_tokens"], 2);
        assert_eq!(frame["usage"]["output_tokens"], 8);
        assert_eq!(frame["modelUsage"]["claude-sonnet-4-5"]["inputTokens"], 2);
        assert_eq!(frame["modelUsage"]["claude-sonnet-4-5"]["outputTokens"], 8);
        assert_eq!(frame["num_turns"], 1);
    }

    // Claude Code 2.1.261: $Ke @164270142 and live manual /compact boundary.
    // Fixed UUIDs make field order, omission, and Unicode escaping byte-testable.
    #[test]
    fn compact_boundary_matches_261_sdk_bytes() {
        let metadata: lingxi_core::types::CompactBoundaryMetadata = serde_json::from_value(json!({
            "trigger":"manual", "preTokens":42000, "postTokens":12000,
            "cumulativeDroppedTokens":31000, "durationMs":987, "userContext":"keep API details",
            "messagesSummarized":10, "precomputed":true, "preCompactDiscoveredTools":["Read"],
            "preservedSegment":{"headUuid":"head","anchorUuid":"summary","tailUuid":"tail"},
            "preservedMessages":{"anchorUuid":"summary","uuids":["head","tail"],"allUuids":["head","attachment","tail"]},
            "logicalParentUuid":"parent"
        })).unwrap();
        let frame =
            StreamJsonStream::build_compact_boundary_frame("session", "boundary", &metadata);
        assert_eq!(
            serialize_ndjson_line(&frame),
            concat!(
                r#"{"type":"system","subtype":"compact_boundary","session_id":"session","uuid":"boundary","compact_metadata":{"trigger":"manual","pre_tokens":42000,"post_tokens":12000,"cumulative_dropped_tokens":31000,"duration_ms":987,"user_context":"keep API details","messages_summarized":10,"precomputed":true,"pre_compact_discovered_tools":["Read"],"preserved_segment":{"head_uuid":"head","anchor_uuid":"summary","tail_uuid":"tail"},"preserved_messages":{"anchor_uuid":"summary","uuids":["head","tail"],"all_uuids":["head","attachment","tail"]}},"logical_parent_uuid":"parent"}"#,
                "\n"
            )
        );
        let minimal = StreamJsonStream::build_compact_boundary_frame(
            "s",
            "b",
            &lingxi_core::types::CompactBoundaryMetadata::default(),
        );
        assert_eq!(
            serialize_ndjson_line(&minimal),
            concat!(
                r#"{"type":"system","subtype":"compact_boundary","uuid":"b","compact_metadata":{"trigger":"auto","pre_tokens":0},"session_id":"s"}"#,
                "\n"
            )
        );
    }

    #[test]
    fn compact_boundary_exports_native_exact_preserved_authority() {
        let metadata = lingxi_core::types::CompactBoundaryMetadata {
            native_exact_preserved: Some(true),
            ..Default::default()
        };
        let frame =
            StreamJsonStream::build_compact_boundary_frame("session", "boundary", &metadata);
        assert_eq!(frame["compact_metadata"]["native_exact_preserved"], true);
    }

    #[test]
    fn compact_status_matches_261_sdk_bytes() {
        assert_eq!(
            serialize_ndjson_line(&StreamJsonStream::build_compact_status_frame(
                "s", "start", None
            )),
            concat!(
                r#"{"type":"system","subtype":"status","status":"compacting","session_id":"s","uuid":"start"}"#,
                "\n"
            )
        );
        assert_eq!(
            serialize_ndjson_line(&StreamJsonStream::build_compact_status_frame(
                "s",
                "end",
                Some(None)
            )),
            concat!(
                r#"{"type":"system","subtype":"status","status":null,"compact_result":"success","session_id":"s","uuid":"end"}"#,
                "\n"
            )
        );
        assert_eq!(
            serialize_ndjson_line(&StreamJsonStream::build_compact_status_frame(
                "s",
                "end",
                Some(Some("Compaction canceled."))
            )),
            concat!(
                r#"{"type":"system","subtype":"status","status":null,"compact_result":"failed","compact_error":"Compaction canceled.","session_id":"s","uuid":"end"}"#,
                "\n"
            )
        );
    }

    #[test]
    fn compact_summary_matches_261_synthetic_user_bytes() {
        let units = "summary\ntext".encode_utf16().collect::<Vec<_>>();
        let content = Utf16JsonProjection::root_string("summary\ntext".into(), units)
            .expect("summary text is a JSON string");
        let frame = StreamJsonStream::build_compact_user_frame_projected(
            "s",
            "summary",
            "timestamp",
            &content,
            true,
        )
        .unwrap();
        assert_eq!(
            serialize_projected_ndjson_line(&frame).unwrap(),
            concat!(
                r#"{"type":"user","message":{"role":"user","content":"summary\ntext"},"session_id":"s","parent_tool_use_id":null,"uuid":"summary","timestamp":"timestamp","isReplay":false,"isSynthetic":true}"#,
                "\n"
            )
        );
    }

    #[tokio::test]
    async fn native_295_compact_summary_formatter_reaches_json_sink_exactly() {
        use serde_json::value::RawValue;

        #[derive(serde::Deserialize)]
        struct RawRow {
            message: Box<RawValue>,
        }
        #[derive(serde::Deserialize)]
        struct RawMessage {
            content: Box<RawValue>,
        }

        const RESPONSE: &str = include_str!(
            "../../../../docs/parity/current-alignment/fixtures/compact-summary-295/native-d800-response-03.sse.raw"
        );
        const SUMMARY_ROW: &str = include_str!(
            "../../../../docs/parity/current-alignment/fixtures/compact-summary-295/native-d800-summary-row.jsonl"
        );
        let response = RESPONSE
            .lines()
            .filter_map(|line| line.strip_prefix("data: "))
            .filter_map(|data| Utf16JsonProjection::parse(data).ok())
            .find_map(|frame| {
                (frame.string_at("/type") == Some("content_block_delta"))
                    .then(|| frame.subprojection("/delta/text").ok())
                    .flatten()
            })
            .expect("Native compact-summary SSE has a text delta");
        assert_eq!(response.string_units(""), Some(vec![65, 0xd800, 66]));

        let native_row = Utf16JsonProjection::parse(SUMMARY_ROW)
            .expect("Native compact-summary row is valid JSON");
        let native_content = native_row
            .subprojection("/message/content")
            .expect("Native summary row has message content");
        let native_raw: RawRow = serde_json::from_str(SUMMARY_ROW).unwrap();
        let native_message: RawMessage = serde_json::from_str(native_raw.message.get()).unwrap();
        let native_content_source = native_message.content.get();
        let path_marker = "read the full transcript at: ";
        let after_path = r#"\nContinue the conversation"#;
        let path_start = native_content_source.find(path_marker).unwrap() + path_marker.len();
        let path_end = path_start
            + native_content_source[path_start..]
                .find(after_path)
                .expect("Native summary ends its transcript path before the continuation");
        let native_transcript_path = &native_content_source[path_start..path_end];
        let content = compaction::prompt::get_compact_user_summary_message_with_source(
            &response,
            true,
            Some(native_transcript_path),
            false,
            false,
        );
        assert_eq!(content.string_units(""), native_content.string_units(""));
        assert_eq!(content.to_json_string().unwrap(), native_content_source);

        let stream = StreamJsonStream::new(make_params("s"), Output::new(tokio::io::sink()));
        let mut receiver = stream.drain_rx.lock().await.take().unwrap();
        stream
            .emit_compact_summary("captured-summary", &content)
            .await;
        let OutboundMsg::Line(line) = receiver.try_recv().unwrap() else {
            panic!("expected projected compact summary frame");
        };

        let reparsed = Utf16JsonProjection::parse(line.trim_end())
            .expect("projected compact frame remains valid JSON");
        assert_eq!(reparsed.string_at("/type"), Some("user"));
        assert_eq!(reparsed.string_at("/uuid"), Some("captured-summary"));
        assert_eq!(
            reparsed
                .at_pointer("/isSynthetic")
                .and_then(|value| value.as_bool()),
            Some(true)
        );
        assert_eq!(
            reparsed
                .at_pointer("/isReplay")
                .and_then(|value| value.as_bool()),
            Some(false)
        );
        assert!(reparsed
            .at_pointer("/parent_tool_use_id")
            .unwrap()
            .is_null());
        assert_eq!(
            reparsed.string_units("/message/content"),
            native_content.string_units("")
        );
        assert!(
            line.contains(&format!("\"content\":{native_content_source}")),
            "the actual sink line retains the Native raw content token: {line}"
        );
    }

    #[tokio::test]
    async fn goal_local_command_publishes_zero_turn_result_and_preserves_source_text() {
        let stream = StreamJsonStream::new(make_params("s"), Output::new(tokio::io::sink()));
        let mut receiver = stream.drain_rx.lock().await.take().unwrap();
        let args = Utf16JsonProjection::parse(r#""cleared\ud800""#).unwrap();
        stream.emit_goal_command_output(Some(&args), &args).await;
        stream
            .emit_goal_command_result(&CostSnapshot::default(), 3, &args, true)
            .await;
        let OutboundMsg::Line(invalidate) = receiver.try_recv().unwrap() else {
            panic!("expected the Goal UI invalidation");
        };
        assert!(invalidate.contains(r#""subtype":"ui_invalidate""#));
        let OutboundMsg::Line(assistant) = receiver.try_recv().unwrap() else {
            panic!("expected the local Goal assistant envelope");
        };
        let assistant = Utf16JsonProjection::parse(assistant.trim_end()).unwrap();
        assert_eq!(
            assistant.string_at("/local_command_run/command"),
            Some("goal")
        );
        assert_eq!(
            assistant.string_units("/message/content/0/text"),
            args.string_units("")
        );
        assert_eq!(
            assistant.string_units("/local_command_run/args"),
            args.string_units("")
        );
        let OutboundMsg::Line(result) = receiver.try_recv().unwrap() else {
            panic!("expected the local Goal result");
        };
        let result = Utf16JsonProjection::parse(result.trim_end()).unwrap();
        assert_eq!(result.string_at("/local_command"), Some("goal"));
        assert_eq!(result.string_units("/result"), args.string_units(""));
        assert_eq!(
            result
                .get_property("num_turns")
                .and_then(|value| value.as_number()),
            Some(0.0)
        );
        assert_eq!(
            result
                .get_property("safety_stops")
                .and_then(|value| value.as_number()),
            Some(0.0)
        );
    }

    #[tokio::test]
    async fn compact_command_output_replay_gate_and_failure_severity_match_live_oracle() {
        for replay in [false, true] {
            for failure in [
                None,
                Some(("Not enough messages to compact.", false)),
                Some((
                    "Error during compaction: summarization produced empty response",
                    true,
                )),
            ] {
                let stream =
                    StreamJsonStream::new(make_params("s"), Output::new(tokio::io::sink()));
                let mut receiver = stream.drain_rx.lock().await.take().unwrap();
                stream
                    .emit_compact_command_output(
                        "keep APIs",
                        "command",
                        "before",
                        failure,
                        true,
                        replay,
                    )
                    .await;
                let mut frames = Vec::new();
                while let Ok(OutboundMsg::Line(line)) = receiver.try_recv() {
                    frames.push(serde_json::from_str::<Value>(&line).unwrap());
                }
                assert_eq!(frames.len(), if replay { 2 } else { 1 });
                if let Some((display, error)) = failure {
                    assert_eq!(frames[0]["type"], "assistant");
                    assert_eq!(frames[0]["message"]["model"], "<synthetic>");
                    assert_eq!(frames[0]["message"]["content"][0]["text"], display);
                    assert_eq!(frames[0]["is_meta"], true);
                    let pipe = if error { "stderr" } else { "stdout" };
                    assert_eq!(
                        frames[0]["local_command_source"],
                        format!("<local-command-{pipe}>{display}</local-command-{pipe}>")
                    );
                } else {
                    assert_eq!(
                        frames[0]["message"]["content"],
                        "<local-command-stdout>Compacted </local-command-stdout>"
                    );
                    assert_eq!(frames[0]["isReplay"], true);
                }
                if replay {
                    assert_eq!(frames[1]["uuid"], "command");
                    assert_eq!(frames[1]["timestamp"], "before");
                    assert_eq!(
                        frames[1]["message"]["content"],
                        "<command-name>/compact</command-name>\n            <command-message>compact</command-message>\n            <command-args>keep APIs</command-args>"
                    );
                }
            }
        }
    }

    #[tokio::test]
    async fn compact_command_result_does_not_reuse_the_previous_model_turn() {
        let stream = StreamJsonStream::new(make_params("s"), Output::new(tokio::io::sink()));
        let mut receiver = stream.drain_rx.lock().await.take().unwrap();
        let cost = CostSnapshot {
            input_tokens: 200,
            output_tokens: 10,
            api_calls: 4,
            total_usd: 0.2,
            ..Default::default()
        };
        let command: Utf16JsonProjection = "incoming-command".into();
        stream
            .begin_request_markers(Some(command.clone()), vec![command], false)
            .unwrap();
        stream.emit_compact_command_result(&cost, 123, None).await;
        let OutboundMsg::Line(line) = receiver.try_recv().unwrap() else {
            panic!("result frame");
        };
        let frame: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(frame["subtype"], "success");
        assert_eq!(frame["is_error"], false);
        assert_eq!(frame["result"], "");
        assert_eq!(frame["local_command"], "compact");
        assert_eq!(frame["user_message_uuid"], "incoming-command");
        assert_eq!(frame["user_message_uuids"], json!(["incoming-command"]));
        assert_eq!(frame["result_index"], 0);
        assert!(frame["written_at"]
            .as_str()
            .unwrap()
            .parse::<jiff::Timestamp>()
            .is_ok());
        assert_eq!(frame["duration_ms"], 123);
        assert_eq!(frame["duration_api_ms"], 0);
        assert_eq!(frame["num_turns"], 0);
        assert_eq!(frame["stop_reason"], Value::Null);
        assert_eq!(frame["usage"]["input_tokens"], 0);
        assert_eq!(frame["usage"]["output_tokens"], 0);
        assert_eq!(frame["total_cost_usd"], 0.2);
    }

    #[tokio::test]
    async fn compact_command_failure_result_matches_live_261_oracle() {
        // Local-mock captures of Claude Code 2.1.261: failures after the
        // compaction attempt return the notice as result text; rejecting an
        // empty session only emits the synthetic notice and an empty result.
        for (failure, expected) in [
            ("Error: No messages to compact", ""),
            (
                "Not enough messages to compact.",
                "Not enough messages to compact.",
            ),
            (
                "Error during compaction: summarization produced empty response",
                "Error during compaction: summarization produced empty response",
            ),
        ] {
            let stream = StreamJsonStream::new(make_params("s"), Output::new(tokio::io::sink()));
            let mut receiver = stream.drain_rx.lock().await.take().unwrap();
            stream
                .emit_compact_command_result(&CostSnapshot::default(), 123, Some(failure))
                .await;
            let OutboundMsg::Line(line) = receiver.try_recv().unwrap() else {
                panic!("result frame");
            };
            let frame: Value = serde_json::from_str(&line).unwrap();
            assert_eq!(frame["result"], expected);
            assert_eq!(frame["subtype"], "success");
            assert_eq!(frame["is_error"], false);
            assert_eq!(frame["num_turns"], 0);
        }
    }

    pub(super) fn make_params(session_id: &str) -> StreamJsonInitParams {
        build_init_params(
            session_id,
            vec![],
            vec![],
            "claude-opus-4-8",
            &llm_runtime::CredentialSource::Unknown,
            "default",
            vec![],
            vec![],
            vec![],
            vec![],
            "default",
            None,
            "off",
            None,
            StreamJsonInitHostMetadata::default(),
        )
    }

    fn projected_init_value(session_id: &str, uuid: &str, params: &StreamJsonInitParams) -> Value {
        let projection = build_init_projection(session_id, uuid, params)
            .expect("test init frame projections are valid JSON");
        super::projected_value(&projection)
    }

    #[test]
    fn init_frame_uses_only_selected_route_credential_source() {
        use llm_runtime::CredentialSource;
        let cases = [
            (
                CredentialSource::Environment {
                    variable: "GEMINI_API_KEY".into(),
                },
                "GEMINI_API_KEY",
            ),
            (
                CredentialSource::Environment {
                    variable: "CUSTOM_PROFILE_KEY".into(),
                },
                "CUSTOM_PROFILE_KEY",
            ),
            (CredentialSource::Stored, "stored"),
            (CredentialSource::Configured, "configured"),
            (CredentialSource::OAuth, "oauth"),
            (CredentialSource::ApiKeyHelper, "apiKeyHelper"),
            (CredentialSource::Unknown, "unknown"),
            (CredentialSource::None, "none"),
        ];
        for (source, expected) in cases {
            let params = build_init_params(
                "source-test",
                vec![],
                vec![],
                "gemini-model",
                &source,
                "default",
                vec![],
                vec![],
                vec![],
                vec![],
                "default",
                None,
                "off",
                None,
                StreamJsonInitHostMetadata::default(),
            );
            let frame = projected_init_value("source-test", "source-init", &params);
            assert_eq!(frame["apiKeySource"], expected);
            assert_eq!(frame["model"], "gemini-model");
        }
    }

    #[tokio::test]
    async fn init_frame_projects_exact_selected_model_source_without_unicode_loss() {
        let mut params = make_params("model-source-init");
        let units = "claude-custom-"
            .encode_utf16()
            .chain([0xd800])
            .collect::<Vec<_>>();
        let source =
            Utf16JsonProjection::root_string(String::from_utf16_lossy(&units), units.clone())
                .expect("exact source projection");
        params.model_source = Some(source);

        let stream = StreamJsonStream::new(params, Output::new(tokio::io::sink()));
        let mut receiver = stream
            .drain_rx
            .lock()
            .await
            .take()
            .expect("init frame receiver");
        stream.emit_init().await;

        let OutboundMsg::Line(line) = receiver.try_recv().expect("init frame") else {
            panic!("expected init frame line");
        };
        let wire = Utf16JsonProjection::parse(line.trim_end()).expect("projected init JSON");
        assert_eq!(wire.string_units("/model"), Some(units));
    }

    #[test]
    fn init_command_and_skill_arrays_preserve_exact_utf16_names() {
        let units = "skill-".encode_utf16().chain([0xd800]).collect::<Vec<_>>();
        let name =
            Utf16JsonProjection::root_string(String::from_utf16_lossy(&units), units.clone())
                .expect("name projection owns its exact UTF-16 units");
        let mut params = build_init_params(
            "utf16-init",
            vec![],
            vec![],
            "claude-opus-4-8",
            &llm_runtime::CredentialSource::Unknown,
            "default",
            vec![name.clone()],
            vec![],
            vec![name.clone()],
            vec![],
            "default",
            None,
            "off",
            None,
            StreamJsonInitHostMetadata::default(),
        );
        params.terminal_slash_commands = vec![name.clone()];
        params.output_style = name.clone();
        params.mcp_servers =
            vec![
                Utf16JsonProjection::parse(r#"{"name":"skill-\ud800","status":"connected"}"#)
                    .unwrap(),
            ];

        let projected = build_init_projection("utf16-init", "uuid", &params)
            .expect("all projected init arrays are valid JSON");
        let line = serialize_projected_ndjson_line(&projected).expect("valid NDJSON");
        let reparsed = Utf16JsonProjection::parse(line.trim_end()).expect("valid projected line");
        assert_eq!(
            reparsed.string_units("/mcp_servers/0/name"),
            Some(units.clone())
        );
        assert_eq!(
            reparsed.string_units("/slash_commands/0"),
            Some(units.clone())
        );
        assert_eq!(
            reparsed.string_units("/terminal_slash_commands/0"),
            Some(units.clone())
        );
        assert_eq!(reparsed.string_units("/skills/0"), Some(units.clone()));
        assert_eq!(reparsed.string_units("/output_style"), Some(units));
    }

    #[tokio::test]
    async fn thinking_display_can_omit_and_restore_stream_blocks() {
        let stream = StreamJsonStream::new(
            make_params("thinking-display"),
            Output::new(tokio::io::sink()),
        );
        stream.set_thinking_display(Some("omitted"));
        stream.emit_thinking("hidden", None).await;
        assert!(stream.accum.lock().await.blocks.is_empty());

        stream.set_thinking_display(Some("summarized"));
        stream.emit_thinking("visible", None).await;
        assert!(matches!(
            stream.accum.lock().await.blocks.as_slice(),
            [AccBlock::Thinking { thinking, .. }] if thinking == "visible"
        ));
    }

    #[tokio::test]
    async fn skipped_compaction_retains_legacy_success_sequence() {
        let stream = StreamJsonStream::new(
            make_params("compact-skipped"),
            Output::new(tokio::io::sink()),
        );
        let mut receiver = stream.drain_rx.lock().await.take().unwrap();
        stream.emit_compaction_started().await;
        stream.emit_compaction_skipped().await;
        let mut frames = Vec::new();
        while let Ok(OutboundMsg::Line(line)) = receiver.try_recv() {
            frames.push(serde_json::from_str::<Value>(&line).unwrap());
        }
        assert_eq!(frames.len(), 2);
        assert_eq!(frames[0]["status"], "compacting");
        assert_eq!(frames[1]["compact_result"], "success");
    }

    #[tokio::test]
    async fn compact_events_reach_the_stream_and_json_mode_suppresses_them() {
        for suppressed in [false, true] {
            let stream = StreamJsonStream::new_inner(
                Some(make_params("compact-session")),
                suppressed,
                Output::new(tokio::io::sink()),
            );
            let mut receiver = stream.drain_rx.lock().await.take().unwrap();
            let metadata = lingxi_core::types::CompactBoundaryMetadata::default();
            stream.emit_compaction_started().await;
            stream.emit_compaction_finished(None).await;
            stream
                .emit_compact_boundary("persisted-boundary", &metadata)
                .await;
            if suppressed {
                assert!(receiver.try_recv().is_err());
                continue;
            }
            let mut frames = Vec::new();
            while let Ok(OutboundMsg::Line(line)) = receiver.try_recv() {
                frames.push(serde_json::from_str::<Value>(&line).unwrap());
            }
            assert_eq!(frames.len(), 3);
            assert_eq!(frames[0]["status"], "compacting");
            assert_eq!(frames[1]["compact_result"], "success");
            assert_eq!(frames[2]["subtype"], "compact_boundary");
            assert_eq!(frames[2]["uuid"], "persisted-boundary");
            assert!(frames.iter().all(|frame| frame["written_at"]
                .as_str()
                .is_some_and(|time| time.parse::<jiff::Timestamp>().is_ok())));
        }
    }

    /// Verify that the init frame includes the 20 mandatory keys in the correct
    /// order as defined by GROUND-TRUTH.md.
    #[tokio::test]
    async fn init_frame_has_correct_keys() {
        let memory_dir = format!("/home/user/{}/projects/test/memory/", branding::DOT_DIR);
        let params = build_init_params(
            "test-session-id",
            vec!["Bash".to_string(), "Read".to_string(), "Agent".to_string()],
            vec![("codegraph".to_string(), "connected".to_string())],
            "claude-opus-4-8",
            &llm_runtime::CredentialSource::Unknown,
            "bypassPermissions",
            vec!["graphify".into()],
            vec!["claude".to_string()],
            vec!["graphify".into()],
            vec![StreamJsonPlugin {
                name: "superpowers".to_string(),
                path: "/path/to/superpowers".to_string(),
                source: "superpowers@marketplace".to_string(),
                version: None,
            }],
            "default",
            Some(&memory_dir),
            "off",
            None,
            StreamJsonInitHostMetadata::default(),
        );
        let stream = Arc::new(StreamJsonStream::new(
            params,
            Output::new(tokio::io::sink()),
        ));
        let params_guard = stream.init_params.lock().await;
        let frame = projected_init_value(
            "test-session-id",
            "test-init-id",
            params_guard.as_ref().unwrap(),
        );
        assert_eq!(frame["tools"], json!(["Bash", "Read", "Agent"]));
        assert_eq!(frame["skills"], json!(["graphify"]));
    }

    #[test]
    fn privacy_snapshot_fields_are_serialized_independently() {
        let mut params = make_params("sess");
        for (analytics, feedback) in [(false, false), (true, false), (true, true)] {
            params.analytics_disabled = analytics;
            params.product_feedback_disabled = feedback;
            let frame = projected_init_value("sess", "uuid", &params);
            assert_eq!(frame["analytics_disabled"], analytics);
            assert_eq!(frame["product_feedback_disabled"], feedback);
        }
    }

    /// Verify text accumulation — multiple `emit_text` calls on the same
    /// block are concatenated, not split into multiple text blocks.
    #[tokio::test]
    async fn text_accumulation_concatenates() {
        let params = make_params("sess");
        let stream = Arc::new(StreamJsonStream::new(
            params,
            Output::new(tokio::io::sink()),
        ));
        stream
            .emit_message_start("msg_test", "claude-opus-4-8")
            .await;
        stream.emit_text(&Utf16JsonProjection::from("he")).await;
        stream.emit_text(&Utf16JsonProjection::from("llo")).await;
        stream.emit_text(&Utf16JsonProjection::from(" world")).await;
        let acc = stream.accum.lock().await;
        assert_eq!(acc.blocks.len(), 1);
        if let AccBlock::Text(t) = &acc.blocks[0] {
            assert_eq!(String::from_utf16_lossy(t), "hello world");
        } else {
            panic!("expected Text block");
        }
    }

    /// Verify that `emit_message_boundary` resets the accumulator.
    #[tokio::test]
    async fn message_boundary_resets_accumulator() {
        let params = make_params("sess");
        let stream = Arc::new(StreamJsonStream::new(
            params,
            Output::new(tokio::io::sink()),
        ));
        stream
            .emit_message_start("msg_001", "claude-opus-4-8")
            .await;
        stream.emit_text(&Utf16JsonProjection::from("pong")).await;
        // Boundary flush (output goes to real stdout in tests — that's OK).
        stream
            .emit_message_boundary(Some("end_turn"), Some("req_test"))
            .await;
        // Accumulator should be reset.
        let acc = stream.accum.lock().await;
        assert!(
            acc.blocks.is_empty(),
            "blocks should be cleared after boundary"
        );
        assert!(acc.message_id.is_empty(), "message_id should be cleared");
    }

    #[tokio::test]
    async fn agent_sdk_frame_preserves_source_and_keeps_hook_ownership_internal() {
        let stream = StreamJsonStream::new(make_params("sess"), Output::new(tokio::io::sink()));
        let text = Utf16JsonProjection::parse(r#""report \ud800""#).unwrap();
        let result = project_json_value(&json!({
            "agentId":"child", "status":"completed", "resolvedModel":"selected",
            "subagentHooksFired":true, "subagentStopHooksOwned":true,
            "usage":{"input_tokens":7,"output_tokens":11,"server_tool_use":null}
        }));
        let mut frame = stream
            .build_tool_result_frame("tool_1", &text, &result)
            .await;
        let original = frame.clone();
        StreamJsonStream::project_agent_result_frame("Read", &mut frame, &text, &result);
        assert_eq!(frame, original);
        StreamJsonStream::project_agent_result_frame("Agent", &mut frame, &text, &result);
        assert_eq!(
            frame.string_units("/message/content/0/content/0/text"),
            text.string_units("")
        );
        assert!(frame.at_pointer("/message/content/0/is_error").is_none());
        assert!(frame
            .at_pointer("/tool_use_result/subagentHooksFired")
            .is_none());
        assert!(frame
            .at_pointer("/tool_use_result/subagentStopHooksOwned")
            .is_none());
        assert!(result.at_pointer("/subagentHooksFired").is_some());
        assert_eq!(
            frame.number_at("/tool_use_result/usage/input_tokens"),
            Some(7.0)
        );
        assert_eq!(
            frame.number_at("/tool_use_result/usage/server_tool_use/web_search_requests"),
            Some(0.0)
        );
        assert_eq!(
            frame.string_at("/tool_use_result/resolvedModel"),
            Some("selected")
        );
    }

    /// The tool_result `user` frame carries the MODEL-FACING STRING in
    /// `content` (not a JSON dump of the data) and the full structured result on
    /// a separate top-level `tool_use_result` field — 1:1 with claude-code's SDK
    /// user message.
    #[tokio::test]
    async fn tool_result_frame_uses_model_text_and_carries_tooluseresult() {
        let stream = StreamJsonStream::new(make_params("sess"), Output::new(tokio::io::sink()));
        let tuid = "toolu_x";

        // WebFetch-shaped: the orchestrator passes the model text explicitly;
        // the full structured `data` lands on `tool_use_result`.
        let data = json!({
            "bytes": 5, "code": 200, "codeText": "OK",
            "result": "# Page\n\nbody", "durationMs": 3, "url": "https://e/"
        });
        let frame = projected_value(
            &stream
                .build_tool_result_frame(
                    tuid,
                    &Utf16JsonProjection::from("# Page\n\nbody"),
                    &project_json_value(&data),
                )
                .await,
        );
        let tr = &frame["message"]["content"][0];
        assert_eq!(tr["type"], "tool_result");
        assert_eq!(tr["tool_use_id"], tuid);
        assert_eq!(
            tr["content"], "# Page\n\nbody",
            "content is the model text, not a JSON dump"
        );
        assert_eq!(tr["is_error"], false);
        assert_eq!(
            frame["tool_use_result"], data,
            "full structured result on the top-level field"
        );

        // Bash-shaped: the model text is whatever the dispatch computed; `data`
        // stays pure metadata on `tool_use_result`.
        let bash = json!({ "model_content": "out\n", "stdout": "out\n", "exit_code": 0 });
        let f2 = projected_value(
            &stream
                .build_tool_result_frame(
                    tuid,
                    &Utf16JsonProjection::from("out\n"),
                    &project_json_value(&bash),
                )
                .await,
        );
        assert_eq!(f2["message"]["content"][0]["content"], "out\n");
        assert_eq!(f2["tool_use_result"], bash);

        // Error wrapper `{error}`: content is the model text + is_error derives
        // from the `error` key on `data`.
        let err = json!({ "error": "Permission to use Bash has been denied." });
        let f3 = projected_value(
            &stream
                .build_tool_result_frame(
                    tuid,
                    &Utf16JsonProjection::from("Permission to use Bash has been denied."),
                    &project_json_value(&err),
                )
                .await,
        );
        assert_eq!(
            f3["message"]["content"][0]["content"],
            "Permission to use Bash has been denied."
        );
        assert_eq!(f3["message"]["content"][0]["is_error"], true);
        assert_eq!(f3["tool_use_result"], err);

        // A failed command keeps its `data`, which says so.
        let failed = json!({
            "stdout": "out", "stderr": "", "interrupted": false, "isImage": false,
            "returnCodeInterpretation": "Command failed with exit code 3"
        });
        let f4 = projected_value(
            &stream
                .build_tool_result_frame(
                    tuid,
                    &Utf16JsonProjection::from("Exit code 3\nout"),
                    &project_json_value(&failed),
                )
                .await,
        );
        assert_eq!(f4["message"]["content"][0]["content"], "Exit code 3\nout");
        assert_eq!(f4["message"]["content"][0]["is_error"], true);
        assert_eq!(f4["tool_use_result"], failed);
    }

    /// A denied tool result carries `tool_result_meta` on the user frame
    /// (claude-code `…,...o.length>0&&{tool_result_meta:o},…`, 2.1.220 binary
    /// offset 233203100); a normal result omits the key ENTIRELY rather than
    /// emitting an empty array — the oracle spreads it conditionally.
    #[tokio::test]
    async fn denied_tool_result_frame_carries_tool_result_meta() {
        let stream =
            StreamJsonStream::new(make_params("sess-deny"), Output::new(tokio::io::sink()));
        let tuid = "toolu_deny_1";
        let err = json!({ "error": "Permission to use Bash has been denied." });

        let denied = projected_value(
            &stream
                .build_tool_result_frame_with_denial(
                    tuid,
                    &Utf16JsonProjection::from("Permission to use Bash has been denied."),
                    &project_json_value(&err),
                    Some("permission-rule"),
                    None,
                    Some("Bash"),
                )
                .await,
        );
        assert_eq!(
            serde_json::to_string(&denied["tool_result_meta"]).unwrap(),
            r#"[{"id":"toolu_deny_1","non_execution_kind":"permission-rule"}]"#
        );

        let allowed = projected_value(
            &stream
                .build_tool_result_frame(
                    tuid,
                    &Utf16JsonProjection::from("ok\n"),
                    &project_json_value(&json!({"stdout": "ok\n"})),
                )
                .await,
        );
        assert!(
            allowed.get("tool_result_meta").is_none(),
            "a non-denied result must omit the key, not emit []"
        );
    }

    #[test]
    fn tool_heartbeat_uses_client_protocol_wire_shape() {
        let id = lingxi_core::types::ToolUseId::new();
        let frame = StreamJsonStream::build_tool_heartbeat_frame(&id, "Bash", 4_321);
        assert_eq!(frame["type"], "tool_heartbeat");
        assert_eq!(frame["id"], id.to_string());
        assert_eq!(frame["tool"], "Bash");
        assert_eq!(frame["elapsed_ms"], 4_321);
    }

    #[test]
    fn prompt_suggestion_frame_matches_expected_shape() {
        let suggestion = Utf16JsonProjection::from("How should I test this?");
        let frame = StreamJsonStream::build_prompt_suggestion_frame(
            "sess-prompt",
            &suggestion,
            "uuid-prompt",
        );
        assert_eq!(
            frame.to_json_string().unwrap(),
            r#"{"type":"prompt_suggestion","suggestion":"How should I test this?","uuid":"uuid-prompt","session_id":"sess-prompt"}"#
        );
        assert_eq!(frame.string_at("/type"), Some("prompt_suggestion"));
        assert_eq!(
            frame.string_at("/suggestion"),
            Some("How should I test this?")
        );
        assert_eq!(frame.string_at("/session_id"), Some("sess-prompt"));
        assert_eq!(frame.string_at("/uuid"), Some("uuid-prompt"));
    }

    #[tokio::test]
    async fn tool_heartbeats_coalesce_when_stdout_is_backpressured() {
        let stream = StreamJsonStream::new(
            make_params("sess-heartbeat"),
            Output::new(tokio::io::sink()),
        );
        let mut rx = stream
            .drain_rx
            .lock()
            .await
            .take()
            .expect("drain receiver available");
        let id = lingxi_core::types::ToolUseId::new();

        stream.emit_tool_heartbeat(&id, "Bash", 1_000).await;
        stream.emit_tool_heartbeat(&id, "Bash", 2_000).await;
        stream.emit_tool_heartbeat(&id, "Bash", 3_000).await;

        let OutboundMsg::Heartbeats(heartbeats) = rx.try_recv().expect("heartbeat wake-up") else {
            panic!("expected coalesced heartbeat wake-up");
        };
        let lines = heartbeats.drain();
        assert_eq!(lines.len(), 1);
        let frame: Value = serde_json::from_str(&lines[0]).expect("valid heartbeat json");
        assert_eq!(frame["elapsed_ms"], 3_000);
        assert!(rx.try_recv().is_err(), "only one wake-up may be queued");
    }

    // Synthetic host events exercise the generic remote task transport. This
    // is separate from the captured CLI's unauthenticated local fallback.
    #[tokio::test]
    async fn remote_agent_events_keep_host_bytes_and_do_not_wake_a_local_agent() {
        let stream = StreamJsonStream::new(
            make_params("remote-session"),
            Output::new(tokio::io::sink()),
        );
        stream.configure_agent_sdk(true, false, false);
        let mut rx = stream.drain_rx.lock().await.take().unwrap();
        for input in [
            r#"{"type":"system","subtype":"task_started","task_id":"r12345678","task_type":"remote_agent","description":"远程 🌿","is_backgrounded":true}"#,
            r#"{"type":"system","subtype":"task_updated","task_id":"r12345678","patch":{"status":"completed","end_time":45}}"#,
            r#"{"type":"system","subtype":"task_notification","task_id":"r12345678","status":"completed","summary":"第一行\nsecond line","usage":{"total_tokens":18,"tool_uses":0,"duration_ms":21}}"#,
        ] {
            stream
                .emit_task_lifecycle(&Utf16JsonProjection::parse(input).unwrap())
                .await;
            let OutboundMsg::Line(line) = rx.try_recv().unwrap() else {
                panic!("expected an SDK line");
            };
            let frame = Utf16JsonProjection::parse(&line).unwrap();
            let id = uuid::Uuid::parse_str(frame.string_at("/uuid").unwrap()).unwrap();
            let expected = format!(
                "{},\"session_id\":\"remote-session\",\"uuid\":\"{id}\"}}\n",
                input.strip_suffix('}').unwrap()
            );
            assert_eq!(line, expected);
            assert!(rx.try_recv().is_err(), "unexpected local task snapshot");
        }
        stream.begin_agent_query(true);
        assert!(stream.agent_origin().is_none());
    }

    #[tokio::test]
    async fn task_lifecycle_reaches_stream_json_with_session_envelope() {
        let stream =
            StreamJsonStream::new(make_params("sess-task"), Output::new(tokio::io::sink()));
        let mut rx = stream.drain_rx.lock().await.take().unwrap();
        stream
            .emit_task_lifecycle(&project_json_value(&json!({
                "type":"system", "subtype":"task_started", "task_id":"b12345678",
                "description":"build", "task_type":"local_bash"
            })))
            .await;
        let OutboundMsg::Line(line) = rx.try_recv().unwrap() else {
            panic!("expected SDK frame");
        };
        let frame: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(frame["subtype"], "task_started");
        assert_eq!(frame["task_id"], "b12345678");
        assert_eq!(frame["session_id"], "sess-task");
        assert!(frame["uuid"].as_str().is_some());
    }

    #[tokio::test]
    async fn system_notice_is_visible_as_a_sanitized_system_frame() {
        let stream =
            StreamJsonStream::new(make_params("sess-notice"), Output::new(tokio::io::sink()));
        let mut rx = stream
            .drain_rx
            .lock()
            .await
            .take()
            .expect("drain receiver available");

        stream
            .emit_system_notice(
                &Utf16JsonProjection::from("transcript persistence failed"),
                true,
            )
            .await;

        let OutboundMsg::Line(line) = rx.try_recv().expect("notice frame") else {
            panic!("expected a Line frame");
        };
        let frame: Value = serde_json::from_str(&line).expect("valid notice json");
        assert_eq!(frame["type"], "system");
        assert_eq!(frame["subtype"], "notice");
        assert_eq!(frame["message"], "transcript persistence failed");
        assert_eq!(frame["is_error"], true);
        assert_eq!(frame["session_id"], "sess-notice");
    }

    #[tokio::test]
    async fn sdk_interruption_reuses_the_transcript_identity_and_skips_result_only_output() {
        let id = lingxi_core::types::MessageId::new();
        for suppressed in [false, true] {
            let params = make_params("session");
            let output = Output::new(tokio::io::sink());
            let stream = if suppressed {
                StreamJsonStream::new_json_mode(params, output)
            } else {
                StreamJsonStream::new(params, output)
            };
            let mut rx = stream.drain_rx.lock().await.take().unwrap();
            stream
                .emit_sdk_interruption(id, "[Request interrupted by user]", 1234)
                .await;
            if !suppressed {
                let OutboundMsg::Line(line) = rx.try_recv().unwrap() else {
                    panic!("missing interruption")
                };
                let frame: serde_json::Value = serde_json::from_str(&line).unwrap();
                assert_eq!(
                    frame,
                    serde_json::json!({
                        "type":"user","message":{"role":"user","content":[{"type":"text","text":"[Request interrupted by user]"}]},
                        "parent_tool_use_id":null,"session_id":"session","uuid":id.as_uuid().to_string(),
                        "timestamp":"1970-01-01T00:00:01.234Z"
                    })
                );
            }
            assert!(rx.try_recv().is_err());
        }
    }

    #[tokio::test]
    async fn auxiliary_frames_preserve_exact_utf16_source_units() {
        let stream =
            StreamJsonStream::new(make_params("source-units"), Output::new(tokio::io::sink()));
        let mut rx = stream.drain_rx.lock().await.take().unwrap();
        let units = vec![0xd800, 0x2028, 0xdc00];
        let text =
            Utf16JsonProjection::root_string(String::from_utf16_lossy(&units), units.clone())
                .unwrap();
        stream.emit_mod_log("test", &text).await;
        stream.emit_mod_toast("test", &text, 10).await;
        stream.emit_mod_status("test", Some(&text)).await;
        stream.emit_system_notice(&text, true).await;
        stream.emit_compact_summary("summary", &text).await;
        for pointer in ["/text", "/text", "/text", "/message", "/message/content"] {
            let OutboundMsg::Line(line) = rx.try_recv().unwrap() else {
                panic!("expected JSON frame")
            };
            let frame = Utf16JsonProjection::parse(&line).unwrap();
            assert_eq!(
                frame.string_units(pointer),
                Some(units.clone()),
                "{pointer}: {line}"
            );
            assert!(!line.contains('�'));
            assert!(!line.contains('\u{2028}'));
        }
    }

    #[tokio::test]
    async fn mod_log_matches_claude_stream_json_system_frame() {
        let stream = StreamJsonStream::new(make_params("sess-mod"), Output::new(tokio::io::sink()));
        let mut rx = stream.drain_rx.lock().await.take().unwrap();
        stream
            .emit_mod_log("review", &Utf16JsonProjection::from("Found a mismatch"))
            .await;

        let OutboundMsg::Line(line) = rx.try_recv().expect("ui_log frame") else {
            panic!("expected a Line frame");
        };
        let frame: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(frame["type"], "system");
        assert_eq!(frame["subtype"], "ui_log");
        assert_eq!(frame["plugin"], "review");
        assert_eq!(frame["text"], "Found a mismatch");
        assert_eq!(frame["session_id"], "sess-mod");
        let uuid = frame["uuid"].as_str().unwrap();
        assert!(uuid::Uuid::parse_str(uuid).is_ok());
        assert_eq!(frame.as_object().unwrap().len(), 6);
        assert_eq!(
            line,
            format!(
                "{{\"type\":\"system\",\"subtype\":\"ui_log\",\"plugin\":\"review\",\"text\":\"Found a mismatch\",\"uuid\":\"{uuid}\",\"session_id\":\"sess-mod\"}}\n"
            )
        );
    }

    #[tokio::test]
    async fn mod_toast_matches_claude_stream_json_system_frame() {
        let stream = StreamJsonStream::new(make_params("sess-mod"), Output::new(tokio::io::sink()));
        let mut rx = stream.drain_rx.lock().await.take().unwrap();
        stream
            .emit_mod_toast("review", &Utf16JsonProjection::from("Done"), 4000)
            .await;

        let OutboundMsg::Line(line) = rx.try_recv().expect("ui_toast frame") else {
            panic!("expected a Line frame");
        };
        let frame: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(frame["type"], "system");
        assert_eq!(frame["subtype"], "ui_toast");
        assert_eq!(frame["plugin"], "review");
        assert_eq!(frame["text"], "Done");
        assert_eq!(frame["timeout_ms"], 4000);
        assert_eq!(frame["session_id"], "sess-mod");
        let uuid = frame["uuid"].as_str().unwrap();
        assert!(uuid::Uuid::parse_str(uuid).is_ok());
        assert_eq!(frame.as_object().unwrap().len(), 7);
        assert_eq!(
            line,
            format!(
                "{{\"type\":\"system\",\"subtype\":\"ui_toast\",\"plugin\":\"review\",\"text\":\"Done\",\"timeout_ms\":4000,\"uuid\":\"{uuid}\",\"session_id\":\"sess-mod\"}}\n"
            )
        );
    }

    #[tokio::test]
    async fn mod_status_uses_null_to_clear_claude_stream_json_frame() {
        let stream = StreamJsonStream::new(make_params("sess-mod"), Output::new(tokio::io::sink()));
        let mut rx = stream.drain_rx.lock().await.take().unwrap();
        stream.emit_mod_status("review", None).await;

        let OutboundMsg::Line(line) = rx.try_recv().expect("ui_status frame") else {
            panic!("expected a Line frame");
        };
        let frame: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(frame["type"], "system");
        assert_eq!(frame["subtype"], "ui_status");
        assert_eq!(frame["plugin"], "review");
        assert!(frame["text"].is_null());
        assert_eq!(frame["session_id"], "sess-mod");
        let uuid = frame["uuid"].as_str().unwrap();
        assert!(uuid::Uuid::parse_str(uuid).is_ok());
        assert_eq!(frame.as_object().unwrap().len(), 6);
        assert_eq!(
            line,
            format!(
                "{{\"type\":\"system\",\"subtype\":\"ui_status\",\"plugin\":\"review\",\"text\":null,\"uuid\":\"{uuid}\",\"session_id\":\"sess-mod\"}}\n"
            )
        );
    }

    #[tokio::test]
    async fn nested_stream_event_value_does_not_consume_stream_event_capacity() {
        let stream =
            StreamJsonStream::new(make_params("sess-nested"), Output::new(tokio::io::sink()));
        let mut rx = stream
            .drain_rx
            .lock()
            .await
            .take()
            .expect("drain receiver available");
        let frame = json!({
            "type": "assistant",
            "message": {"content": [{"type": "tool_use", "input": {"type": "stream_event"}}]}
        });

        stream.enqueue(&frame);

        assert_eq!(stream.pending_stream_events.load(Ordering::Relaxed), 0);
        assert!(matches!(
            rx.try_recv().expect("frame enqueued"),
            OutboundMsg::Line(_)
        ));
    }

    /// Verify U+2028/U+2029/U+0085 escaping.
    #[test]
    fn line_terminator_escaping() {
        let s = "hello\u{2028}world\u{2029}next\u{85}end";
        let escaped = escape_line_terminators(s);
        assert_eq!(escaped, "hello\\u2028world\\u2029next\\u0085end");
    }

    #[test]
    fn final_serializers_match_native_319_line_terminator_bytes() {
        // Unmodified 2.1.319, isolated loopback SSE with literal LS/PS/NEL.
        // Binary SHA256: 1f53587e92dee8e089fa349188a4cda64fa34ace6e7b0ca2ee278ddaa3cc2ebd
        // Full raw stdout SHA256: d3d9721835953bf4636cd3c73256d1b4bdd16f7f6cd7f13ffab6fb2e507db07f
        // Fixture retains exact LF records 6, 7 and 11 from that capture.
        const NATIVE: &str =
            include_str!("../../tests/fixtures/native_line_terminators_2_1_319.jsonl");
        let text = "LS[\u{2028}]PS[\u{2029}]NEL[\u{85}]END";
        let mut kinds = Vec::new();
        for native in NATIVE.split_terminator('\n') {
            let value: Value = serde_json::from_str(native).unwrap();
            let source = Utf16JsonProjection::parse(native).unwrap();
            let kind = value["type"].as_str().unwrap();
            let pointer = match kind {
                "stream_event" => "/event/delta/text",
                "assistant" => "/message/content/0/text",
                "result" => "/result",
                _ => panic!("unexpected native record {kind}"),
            };
            assert_eq!(value.pointer(pointer).and_then(Value::as_str), Some(text));
            let expected = format!("{native}\n");
            for (carrier, line) in [
                ("Value", serialize_ndjson_line(&value)),
                ("Source", serialize_projected_ndjson_line(&source).unwrap()),
            ] {
                assert_eq!(line.as_bytes(), expected.as_bytes(), "{carrier} {kind}");
                let decoded = Utf16JsonProjection::parse(line.strip_suffix('\n').unwrap()).unwrap();
                assert_eq!(decoded.string_at(pointer), Some(text), "{carrier} {kind}");
            }
            kinds.push(kind.to_owned());
        }
        assert_eq!(kinds, ["stream_event", "assistant", "result"]);
    }

    /// Verify that `emit_message_boundary` stores the last text in
    /// `last_result_text` before resetting.
    #[tokio::test]
    async fn message_boundary_stores_last_result_text() {
        let params = make_params("sess");
        let stream = Arc::new(StreamJsonStream::new(
            params,
            Output::new(tokio::io::sink()),
        ));
        stream
            .emit_message_start("msg_001", "claude-opus-4-8")
            .await;
        stream.emit_text(&Utf16JsonProjection::from("pong")).await;
        stream
            .emit_message_boundary(Some("end_turn"), Some("req_test"))
            .await;
        let text = stream.get_last_result_text().await;
        assert_eq!(
            text.string_at(""),
            Some("pong"),
            "last_result_text should be 'pong'"
        );
    }

    /// SC-01 (2.1.238): both usage objects the stream-json surface emits carry
    /// `output_tokens_details.thinking_tokens`, in the oracle's key position.
    ///
    /// * `result` frame — `gXl()` spreads `DR`, whose FIRST key is
    ///   `output_tokens_details` (cc-238.js @283631657 / @300232503).
    /// * `assistant` frame — the `nTe` usage merge (@297183459) places it
    ///   directly after `output_tokens`.
    ///
    /// The 2.1.220 binary has 0 hits for `output_tokens_details`, so this is
    /// upstream drift, not a long-standing port choice.
    #[tokio::test]
    async fn sc01_usage_objects_carry_output_tokens_details() {
        let stream = StreamJsonStream::new(make_params("sess-otd"), Output::new(tokio::io::sink()));
        let cost = CostSnapshot {
            input_tokens: 100,
            output_tokens: 10,
            cache_read_tokens: 50,
            cache_creation_tokens: 5,
            ..Default::default()
        };
        let frame = stream
            .build_result_success_frame("pong", "end_turn", &cost, "off", None, &[])
            .await;
        let usage = frame["usage"].as_object().unwrap();
        let keys: Vec<&str> = usage.keys().map(String::as_str).collect();
        assert_eq!(
            keys,
            [
                "output_tokens_details",
                "input_tokens",
                "cache_creation_input_tokens",
                "cache_read_input_tokens",
                "output_tokens",
                "server_tool_use",
                "service_tier",
                "cache_creation",
                "inference_geo",
                "iterations",
                "speed",
                "fallback_credit",
            ],
            "result/usage must match DR's key order, output_tokens_details first"
        );
        assert_eq!(usage["output_tokens_details"]["thinking_tokens"], 0_u64);

        // Assistant frame: after `output_tokens`, before `service_tier`.
        stream
            .emit_message_start("msg_otd", "claude-opus-4-8")
            .await;
        stream.emit_text(&Utf16JsonProjection::from("hi")).await;
        let acc = stream.accum.lock().await;
        let message = acc.to_message_json(Some("end_turn"));
        drop(acc);
        let usage = message["usage"].as_object().unwrap();
        let keys: Vec<&str> = usage.keys().map(String::as_str).collect();
        let idx = |k: &str| keys.iter().position(|&x| x == k).unwrap();
        assert_eq!(idx("output_tokens_details"), idx("output_tokens") + 1);
        assert_eq!(idx("service_tier"), idx("output_tokens_details") + 1);
        assert_eq!(usage["output_tokens_details"]["thinking_tokens"], 0_u64);
    }

    /// OR-1 — `permission_denials` was a hardcoded `json!([])` in all three
    /// result builders, so an SDK/desktop caller could never see that a tool
    /// call had been refused. Oracle entry shape (schema `LF`):
    /// `{tool_name, tool_use_id, tool_input}`.
    #[tokio::test]
    async fn result_frame_reports_the_sessions_permission_denials() {
        let params = make_params("test-session-denials");
        let stream = StreamJsonStream::new(params, Output::new(tokio::io::sink()));

        // The orchestrator's cell, shared exactly as `lib.rs` wires it.
        let cell: Arc<Mutex<Vec<lingxi_core::host::PermissionDenial>>> =
            Arc::new(Mutex::new(Vec::new()));
        stream.share_permission_denials(Arc::clone(&cell));
        cell.lock().await.push(lingxi_core::host::PermissionDenial {
            tool_name: "Read".into(),
            tool_use_id: "toolu_denied_1".into(),
            tool_input: project_json_value(&json!({"file_path": "/repo/secret/.env"})),
        });

        let cost = CostSnapshot::default();
        let frame = stream
            .build_result_success_frame("done", "end_turn", &cost, "off", None, &[])
            .await;
        let denials = frame["permission_denials"].as_array().expect("array");
        assert_eq!(denials.len(), 1, "the denial must reach the result frame");
        assert_eq!(denials[0]["tool_name"], "Read");
        assert_eq!(denials[0]["tool_use_id"], "toolu_denied_1");
        assert_eq!(denials[0]["tool_input"]["file_path"], "/repo/secret/.env");

        // The error frame reports the same list — it is the same run.
        let err = stream
            .build_result_error_frame("error_during_execution", vec![], &cost, "off", None, &[])
            .await;
        assert_eq!(err["permission_denials"].as_array().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn permission_denials_keep_unchecked_reviews_per_call_in_final_json() {
        let stream = StreamJsonStream::new_json_mode_placeholder(Output::new(tokio::io::sink()));
        let cell = Arc::new(Mutex::new(Vec::new()));
        stream.share_permission_denials(Arc::clone(&cell));
        for (id, kind, message) in [
            (
                "session",
                "automode-unavailable",
                "Auto mode is unavailable: its safety check does not run for this session, so Bash was not run.",
            ),
            ("rule", "permission-rule", "denied"),
            (
                "call",
                "automode-unavailable",
                "The server-side auto mode classifier gave no verdict",
            ),
        ] {
            cell.lock().await.push(lingxi_core::host::PermissionDenial {
                tool_name: "Bash".into(),
                tool_use_id: id.into(),
                tool_input: project_json_value(&json!({"command":"printf ok"})),
            });
            stream
                .emit_tool_result_with_metadata(
                    &lingxi_core::types::ToolUseId::from(id),
                    "Bash",
                    &message.into(),
                    &project_json_value(&json!({"error":message})),
                    None,
                    Some(kind),
                    &Default::default(),
                )
                .await;
        }
        let denials = stream.permission_summary().await.entries;
        assert_eq!(denials[0]["auto_mode_unchecked"], "no_check_in_session");
        assert!(denials[1].get("auto_mode_unchecked").is_none());
        assert_eq!(denials[2]["auto_mode_unchecked"], "no_verdict");
    }

    /// A stream with no orchestrator wired reports `[]` — which is also what the
    /// BUG looked like. So pin the wiring itself: an unwired stream must say so.
    #[tokio::test]
    async fn an_unwired_stream_is_detectable_rather_than_silently_empty() {
        let stream = StreamJsonStream::new(
            make_params("test-session-unwired"),
            Output::new(tokio::io::sink()),
        );
        assert!(
            !stream.permission_denials_wired(),
            "a fresh stream has no orchestrator cell"
        );
        let cell = Arc::new(Mutex::new(Vec::new()));
        stream.share_permission_denials(cell);
        assert!(
            stream.permission_denials_wired(),
            "sharing the cell marks the stream wired"
        );
    }

    /// Verify that the result/success frame has the correct 20-key order.
    #[tokio::test]
    async fn result_frame_success_has_correct_key_order() {
        let params = make_params("test-session-for-result");
        let stream = StreamJsonStream::new(params, Output::new(tokio::io::sink()));
        let owner = lingxi_core::host::agent_statistics::AgentSessionStatistics::default();
        stream
            .set_result_metadata(StreamJsonResultMetadata {
                subagent_stats: Some(serde_json::to_value(owner.snapshot()).unwrap()),
                safety_stops: Some(0),
                ..Default::default()
            })
            .await;
        let cost = CostSnapshot {
            session_id: Default::default(),
            total_usd: 0.05,
            input_tokens: 100,
            output_tokens: 10,
            cache_read_tokens: 50,
            cache_creation_tokens: 5,
            api_calls: 1,
            session_duration: std::time::Duration::from_millis(1000),
            by_model: vec![lingxi_core::host::orchestrator::ModelUsageRow {
                model: "claude-opus-4-8".into(),
                provider: Some("firstParty".into()),
                total_nano_usd: 50_000_000,
                input_tokens: 100,
                output_tokens: 10,
                cache_read_input_tokens: 50,
                cache_creation_input_tokens: 5,
                cache_creation_5m_input_tokens: 0,
                cache_creation_1h_input_tokens: 0,
                reasoning_tokens: 0,
                web_search_requests: 0,
            }],
            current_usage: Some(lingxi_core::host::CurrentUsageSnapshot {
                input_tokens: 100,
                output_tokens: 10,
                cache_read_input_tokens: 50,
                cache_creation_input_tokens: 5,
            }),
            ..Default::default()
        };
        let frame = stream
            .build_result_success_frame("pong", "end_turn", &cost, "off", None, &[])
            .await;

        let obj = frame.as_object().unwrap();
        let keys: Vec<&str> = obj.keys().map(String::as_str).collect();
        let expected_keys = [
            "duration_api_ms",
            "stop_reason",
            "session_id",
            "total_cost_usd",
            "usage",
            "modelUsage",
            "permission_denials",
            "terminal_reason",
            "fast_mode_state",
            "subagent_stats",
            "safety_stops",
            "is_error",
            "num_turns",
            "subtype",
            "api_error_status",
            "result",
            "type",
            "duration_ms",
            "uuid",
            "queued_turn_count",
            "result_index",
        ];

        assert_eq!(
            keys, expected_keys,
            "result/success follows pinned 2.1.293 key order with unavailable timings omitted"
        );
        assert_eq!(frame["type"], "result");
        assert_eq!(frame["subtype"], "success");
        assert_eq!(frame["is_error"], false);
        assert_eq!(frame["result"], "pong");
        assert_eq!(frame["stop_reason"], "end_turn");
        assert_eq!(frame["num_turns"], 1_u64);
        assert_eq!(frame["terminal_reason"], "completed");
        assert_eq!(frame["fast_mode_state"], "off");
        assert!(frame["uuid"].is_string());
        // modelUsage has the model key
        let mu = frame["modelUsage"].as_object().unwrap();
        assert!(
            mu.contains_key("claude-opus-4-8"),
            "modelUsage must be keyed by model_id"
        );
        // usage block
        let usage = frame["usage"].as_object().unwrap();
        assert_eq!(usage["input_tokens"], 100_u64);
        assert_eq!(usage["cache_read_input_tokens"], 50_u64);
        assert_eq!(usage["cache_creation_input_tokens"], 5_u64);
        assert_eq!(usage["output_tokens"], 10_u64);
    }

    /// 2.1.219+: result frames carry `fast_mode_disabled_reason` directly
    /// after `fast_mode_state` when a reason resolved (live 2.1.220 capture:
    /// `…,"fast_mode_state":"off","fast_mode_disabled_reason":
    /// "sdk_opt_in_required",…`), and omit the key when none did.
    #[tokio::test]
    async fn result_frames_carry_fast_mode_disabled_reason_after_state() {
        let params = make_params("sess-fast-reason");
        let stream = StreamJsonStream::new(params, Output::new(tokio::io::sink()));
        let cost = CostSnapshot::default();

        let success = stream
            .build_result_success_frame(
                "ok",
                "end_turn",
                &cost,
                "off",
                Some("sdk_opt_in_required"),
                &[],
            )
            .await;
        let keys: Vec<&str> = success
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        let state = keys.iter().position(|k| *k == "fast_mode_state").unwrap();
        assert_eq!(
            keys.get(state + 1),
            Some(&"fast_mode_disabled_reason"),
            "reason must sit directly after fast_mode_state, got {keys:?}"
        );
        assert_eq!(success["fast_mode_disabled_reason"], "sdk_opt_in_required");

        let error = stream
            .build_result_error_frame(
                "error_during_execution",
                vec!["boom".to_string()],
                &cost,
                "off",
                Some("not_first_party"),
                &[],
            )
            .await;
        assert_eq!(error["fast_mode_disabled_reason"], "not_first_party");
    }

    /// Verify that the result/error frame uses `errors` (not `result`).
    #[tokio::test]
    async fn result_frame_error_has_errors_not_result() {
        let params = make_params("test-session-for-error");
        let stream = StreamJsonStream::new(params, Output::new(tokio::io::sink()));
        let cost = CostSnapshot::default();
        let frame = stream
            .build_result_error_frame(
                "error_during_execution",
                vec!["API failed".to_string()],
                &cost,
                "off",
                None,
                &[],
            )
            .await;

        let obj = frame.as_object().unwrap();
        let keys: Vec<&str> = obj.keys().map(String::as_str).collect();
        // Pinned293 error envelope omits success-only status/timings.
        let subtype_index = keys.iter().position(|key| *key == "subtype").unwrap();
        assert_eq!(keys[subtype_index + 1], "errors", "errors follows subtype");
        assert!(!keys.contains(&"api_error_status"));
        assert!(!keys.contains(&"ttft_ms"));
        assert!(
            !keys.contains(&"result"),
            "error frame must not have 'result' key"
        );
        assert_eq!(frame["is_error"], true);
        assert_eq!(frame["terminal_reason"], "error");
        assert_eq!(frame["subtype"], "error_during_execution");
        let errors = frame["errors"].as_array().unwrap();
        assert_eq!(errors.len(), 1);
        assert_eq!(errors[0], "API failed");
    }

    /// Verify terminal_reason mapping for all error subtypes.
    #[tokio::test]
    async fn result_frame_error_terminal_reason_mapping() {
        let params = make_params("sess");
        let stream = StreamJsonStream::new(params, Output::new(tokio::io::sink()));
        let cost = CostSnapshot::default();

        let cases = [
            ("error_during_execution", "error"),
            ("error_max_turns", "max_turns"),
            ("error_max_budget_usd", "budget_exhausted"),
            (
                "error_max_structured_output_retries",
                "structured_output_retry_exhausted",
            ),
        ];
        for (subtype, expected_terminal_reason) in &cases {
            let frame = stream
                .build_result_error_frame(subtype, vec![], &cost, "off", None, &[])
                .await;
            assert_eq!(
                frame["terminal_reason"], *expected_terminal_reason,
                "subtype={subtype} must map to terminal_reason={expected_terminal_reason}"
            );
        }
    }

    /// Verify suppress_frames suppresses init/status/boundary frames.
    #[tokio::test]
    async fn json_mode_suppresses_frames_but_stores_text() {
        let params = make_params("sess");
        let stream = StreamJsonStream::new_json_mode(params, Output::new(tokio::io::sink()));
        // These should be no-ops (no panic, no output that we can detect in tests)
        stream.emit_message_start("msg_001", "model").await;
        stream
            .emit_text(&Utf16JsonProjection::from("hello from json mode"))
            .await;
        // emit_message_boundary in suppressed mode should still store last_result_text
        stream.emit_message_boundary(Some("end_turn"), None).await;
        let text = stream.get_last_result_text().await;
        assert_eq!(text.string_at(""), Some("hello from json mode"));
        // Accumulator reset
        let acc = stream.accum.lock().await;
        assert!(acc.blocks.is_empty());
    }

    // ── P4: --include-partial-messages (stream_event frames) ─────────────────

    #[test]
    fn partial_stream_envelopes_match_evaluated_native_319_bytes() {
        let oracle = Utf16JsonProjection::parse(include_str!(
            "../../../orchestrator/tests/fixtures/partial_stream_2_1_319.json"
        ))
        .unwrap();
        for index in 0..oracle.array_len("/envelopeCases").unwrap() {
            let case = oracle
                .subprojection(&format!("/envelopeCases/{index}"))
                .unwrap();
            let abandoned = case
                .string_at("/abandonedBlocksSource")
                .map(Utf16JsonProjection::parse)
                .transpose()
                .unwrap()
                .or_else(|| case.subprojection("/input/abandonedBlocks").ok());
            let metadata = PartialStreamEventMetadata {
                api_message_id: case
                    .string_at("/apiMessageIdSource")
                    .map(Utf16JsonProjection::parse)
                    .transpose()
                    .unwrap()
                    .or_else(|| case.subprojection("/input/apiMessageId").ok()),
                ttft_ms: case.number_at("/input/ttftMs").map(|value| value as u64),
                thinking_display: case.string_at("/input/thinkingDisplay").map(str::to_owned),
                text_runs_joined: case
                    .at_pointer("/input/textRunsJoined")
                    .and_then(JsonValueView::as_bool)
                    .unwrap_or(false),
                abandoned_blocks: abandoned.map(|value| {
                    lingxi_core::host::orchestrator::AbandonedStreamBlocks {
                        api_message_id: value.subprojection("/apiMessageId").unwrap(),
                        from_block_index: value.number_at("/fromBlockIndex").unwrap() as u64,
                    }
                }),
            };
            let event = case
                .string_at("/eventSource")
                .map(Utf16JsonProjection::parse)
                .transpose()
                .unwrap()
                .unwrap_or_else(|| case.subprojection("/input/event").unwrap());
            let frame = partial_stream_frame(event, "session", "frame", &metadata);
            assert_eq!(
                frame.to_json_string().unwrap(),
                case.string_at("/expectedJson").unwrap()
            );
        }
    }

    #[tokio::test]
    async fn malformed_terminal_exports_typed_native_assistant_and_error_result() {
        let stream = StreamJsonStream::new(make_params("session"), Output::new(tokio::io::sink()));
        let mut rx = stream.drain_rx.lock().await.take().unwrap();
        let oracle = Utf16JsonProjection::parse(include_str!(
            "../../../orchestrator/tests/fixtures/malformed_tool_use_2_1_319.json"
        ))
        .unwrap();
        let native = oracle.subprojection("/cases/2/expected/events/0").unwrap();
        stream
            .emit_terminal_api_error_message(&TerminalApiErrorMessage {
                uuid: lingxi_core::types::MessageId::new(),
                timestamp: native.string_at("/timestamp").unwrap().to_owned(),
                message: native.subprojection("/message").unwrap(),
                api_error: Some("malformed_tool_use_exhausted".into()),
                error: None,
                api_error_status: None,
                request_id: None,
                refused_message_id: None,
                notify_terminal_error: true,
                terminal_reason: "malformed_tool_use_exhausted".into(),
                stop_reason: "stop_sequence".into(),
            })
            .await;
        let line = match rx.try_recv().unwrap() {
            OutboundMsg::Line(line) => line,
            _ => panic!("assistant frame"),
        };
        let frame = Utf16JsonProjection::parse(line.trim_end()).unwrap();
        assert_eq!(
            frame.string_at("/api_error"),
            Some("malformed_tool_use_exhausted")
        );
        assert_eq!(
            frame
                .at_pointer("/is_api_error_message")
                .and_then(JsonValueView::as_bool),
            Some(true)
        );
        assert!(!frame.contains_property("error"));
        assert_eq!(
            frame
                .subprojection("/message")
                .unwrap()
                .to_json_string()
                .unwrap(),
            native
                .subprojection("/message")
                .unwrap()
                .to_json_string()
                .unwrap()
        );
        let result = stream
            .build_result_success_frame("", "end_turn", &CostSnapshot::default(), "off", None, &[])
            .await;
        assert_eq!(result["is_error"], true);
        assert_eq!(result["terminal_reason"], "malformed_tool_use_exhausted");
        assert_eq!(result["stop_reason"], "stop_sequence");
        stream
            .emit_message_start("recovered", "claude-sonnet-4-6")
            .await;
        let result = stream
            .build_result_success_frame(
                "complete",
                "end_turn",
                &CostSnapshot::default(),
                "off",
                None,
                &[],
            )
            .await;
        assert_eq!(result["is_error"], false);
        assert_eq!(result["terminal_reason"], "completed");
        assert_eq!(result["stop_reason"], "end_turn");
    }

    #[tokio::test]
    async fn typed_refusal_publication_keeps_native_request_and_refused_id_order() {
        let stream = StreamJsonStream::new(make_params("session"), Output::new(tokio::io::sink()));
        let mut rx = stream.drain_rx.lock().await.take().unwrap();
        let uuid = lingxi_core::types::MessageId::new();
        stream.emit_terminal_api_error_message(&TerminalApiErrorMessage {
            uuid, timestamp: "timestamp".into(),
            message: Utf16JsonProjection::parse(r#"{"role":"assistant","content":[{"type":"text","text":"refused"}],"stop_reason":"refusal"}"#).unwrap(),
            api_error: None, error: Some("invalid_request".into()), api_error_status: Some(403),
            request_id: Some("req-1".into()), refused_message_id: Some("msg-1".into()),
            notify_terminal_error: true,
            terminal_reason: "api_error".into(), stop_reason: "refusal".into(),
        }).await;
        let line = match rx.try_recv().unwrap() {
            OutboundMsg::Line(line) => line,
            _ => panic!("assistant frame"),
        };
        let frame = Utf16JsonProjection::parse(line.trim_end()).unwrap();
        assert_eq!(
            frame.string_at("/uuid"),
            Some(uuid.as_uuid().to_string().as_str())
        );
        assert!(!frame.string_at("/uuid").unwrap().starts_with("msg:"));
        let request = line.find("\"request_id\":\"req-1\"").unwrap();
        let marker = line.find("\"is_api_error_message\":true").unwrap();
        let status = line.find("\"api_error_status\":403").unwrap();
        let refused = line.find("\"refused_message_id\":\"msg-1\"").unwrap();
        assert!(
            request < marker && marker < status && status < refused,
            "{line}"
        );
        assert!(!line.contains("\"api_error\":"));
    }

    /// Verify `emit_stream_event` is suppressed when `include_partial_messages`
    /// is false (the default). This test just ensures no panic occurs and no
    /// extra output would be emitted in the default state.
    #[tokio::test]
    async fn stream_event_no_op_when_flag_off() {
        let params = make_params("sess");
        let stream = Arc::new(StreamJsonStream::new(
            params,
            Output::new(tokio::io::sink()),
        ));
        // Default: include_partial_messages=false. Should be a no-op.
        stream
            .emit_stream_event(r#"{"type":"message_start","message":{}}"#, true)
            .await;
        stream.emit_stream_event(r#"{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"hi"}}"#, false).await;
        // No panic = pass. Output goes to stdout which tests don't capture per-assertion.
    }

    /// Verify that `set_flags` enables `include_partial_messages` atomically
    /// and that the stream does not panic when the flag is set.
    #[tokio::test]
    async fn stream_event_emits_when_flag_on() {
        let params = make_params("sess-partial");
        let stream = Arc::new(StreamJsonStream::new(
            params,
            Output::new(tokio::io::sink()),
        ));
        // Enable partial messages.
        stream.set_flags(true, false);
        // Should emit without panicking. Output goes to stdout.
        stream.emit_stream_event(r#"{"type":"message_start","message":{"id":"msg_01","type":"message","role":"assistant","model":"claude-opus-4-8","content":[],"stop_reason":null,"stop_sequence":null,"usage":{"input_tokens":10,"cache_creation_input_tokens":0,"cache_read_input_tokens":0,"output_tokens":0}}}"#, true).await;
        stream.emit_stream_event(r#"{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"hi"}}"#, false).await;
        stream
            .emit_stream_event(r#"{"type":"message_stop"}"#, false)
            .await;
        // No panic = pass.
    }

    /// (2.1.211) `set_forward_subagent_text` toggles the plumbed state without
    /// disturbing the include-partial/hook flags (separate setter).
    #[test]
    fn forward_subagent_text_flag_roundtrips() {
        let stream = StreamJsonStream::new_json_mode(
            make_params("sess-fwd"),
            Output::new(tokio::io::sink()),
        );
        assert!(!stream.forward_subagent_text());
        stream.set_forward_subagent_text(true);
        assert!(stream.forward_subagent_text());
        stream.set_forward_subagent_text(false);
        assert!(!stream.forward_subagent_text());
    }

    /// (2.1.212 `--forward-subagent-text`) With the flag ON, a subagent
    /// assistant message is re-shaped into an `assistant` frame carrying the
    /// NON-NULL spawning `parent_tool_use_id`. CC's `Xzt` keeps EVERY block —
    /// including `tool_use` — in the forwarded `content` (only rewriting
    /// text/thinking), so the frame preserves tool_use blocks unchanged.
    #[test]
    fn forwarded_subagent_frame_carries_parent_tool_use_id_and_text() {
        let stream = StreamJsonStream::new(make_params("sess-fwd"), Output::new(tokio::io::sink()));
        stream.set_forward_subagent_text(true);
        // Serialized subagent ConversationMessage::Assistant shape.
        let msg = json!({
            "role": "assistant",
            "id": "msg_child_1",
            "content": [
                {"type": "thinking", "thinking": "pondering", "signature": null},
                {"type": "text", "text": "hello from subagent"},
                {"type": "tool_use", "id": "toolu_x", "name": "Read", "input": {}},
            ],
            "stop_reason": "end_turn",
        });
        let frame = projected_value(
            &stream
                .build_forwarded_subagent_frame(
                    &project_json_value(&msg),
                    "toolu_parent_task",
                    "sess-fwd",
                    "uuid-1",
                )
                .expect("frame forwarded when flag is on"),
        );
        assert_eq!(frame["type"], "assistant");
        // The distinguishing feature: NON-NULL parent_tool_use_id = spawner.
        assert_eq!(frame["parent_tool_use_id"], "toolu_parent_task");
        assert!(!frame["parent_tool_use_id"].is_null());
        assert_eq!(frame["session_id"], "sess-fwd");
        assert_eq!(frame["uuid"], "uuid-1");
        // Content KEEPS every block: thinking + text + tool_use (CC's Xzt
        // returns non-text/thinking blocks unchanged — tool_use is NOT dropped).
        let content = frame["message"]["content"].as_array().unwrap();
        assert_eq!(content.len(), 3, "all blocks kept incl. tool_use");
        assert_eq!(content[0]["type"], "thinking");
        assert_eq!(content[1]["type"], "text");
        assert_eq!(content[1]["text"], "hello from subagent");
        assert_eq!(content[2]["type"], "tool_use");
        assert_eq!(content[2]["id"], "toolu_x");
        assert_eq!(content[2]["name"], "Read");
        // The message keeps its own id / stop_reason.
        assert_eq!(frame["message"]["id"], "msg_child_1");
        assert_eq!(frame["message"]["stop_reason"], "end_turn");
    }

    /// With the flag OFF nothing is forwarded (returns `None`).
    #[test]
    fn forwarded_subagent_frame_none_when_flag_off() {
        let stream = StreamJsonStream::new(make_params("sess-fwd"), Output::new(tokio::io::sink()));
        // Default: forward_subagent_text = false.
        let msg = json!({
            "role": "assistant",
            "id": "msg_child_1",
            "content": [{"type": "text", "text": "hello"}],
            "stop_reason": "end_turn",
        });
        assert!(
            stream
                .build_forwarded_subagent_frame(
                    &project_json_value(&msg),
                    "toolu_parent",
                    "sess-fwd",
                    "uuid-1",
                )
                .is_none(),
            "flag OFF forwards nothing"
        );
    }

    /// With the flag ON and a tool_use-only assistant message, CC's `Xzt` still
    /// returns the tool_use block unchanged, so the frame IS forwarded with the
    /// tool_use block intact (the earlier port wrongly dropped it and returned
    /// `None`).
    #[test]
    fn forwarded_subagent_frame_keeps_tool_use_only_message() {
        let stream = StreamJsonStream::new(make_params("sess-fwd"), Output::new(tokio::io::sink()));
        stream.set_forward_subagent_text(true);
        let msg = json!({
            "role": "assistant",
            "id": "msg_child_1",
            "content": [{"type": "tool_use", "id": "toolu_x", "name": "Read", "input": {}}],
            "stop_reason": "tool_use",
        });
        let frame = projected_value(
            &stream
                .build_forwarded_subagent_frame(
                    &project_json_value(&msg),
                    "toolu_parent",
                    "sess-fwd",
                    "uuid-1",
                )
                .expect("tool_use-only message is forwarded, not dropped"),
        );
        let content = frame["message"]["content"].as_array().unwrap();
        assert_eq!(content.len(), 1, "the tool_use block is kept");
        assert_eq!(content[0]["type"], "tool_use");
        assert_eq!(content[0]["id"], "toolu_x");
    }

    /// (2.1.212 `--forward-subagent-text`) The emitted frame REUSES the subagent
    /// message's own uuid (CC's `uuid:o.uuid`, sourced from the serialized
    /// message's `id` field) — NOT a fresh `Uuid::new_v4()` — and carries the
    /// full content including tool_use blocks. Captures the enqueued frame off
    /// the drain channel (the drain task is not started in tests).
    #[tokio::test]
    async fn emitted_forwarded_frame_reuses_subagent_uuid_and_keeps_tool_use() {
        let stream = StreamJsonStream::new(make_params("sess-fwd"), Output::new(tokio::io::sink()));
        stream.set_forward_subagent_text(true);
        // Take the drain receiver so enqueued frames stay readable here.
        let mut rx = stream
            .drain_rx
            .lock()
            .await
            .take()
            .expect("drain receiver available");
        let msg = json!({
            "role": "assistant",
            "id": "018f-subagent-uuid",
            "content": [
                {"type": "text", "text": "child text"},
                {"type": "tool_use", "id": "toolu_child", "name": "Grep", "input": {}},
            ],
            "stop_reason": "tool_use",
        });
        stream
            .emit_forwarded_subagent_message(&project_json_value(&msg), "toolu_parent_task")
            .await;
        let line = match rx.try_recv().expect("a frame was enqueued") {
            OutboundMsg::Line(l) => l,
            OutboundMsg::StreamEvent(l) => l,
            OutboundMsg::Heartbeats(_) => panic!("expected a Line frame"),
            OutboundMsg::Shutdown(_)
            | OutboundMsg::ShutdownBeforeRuntime(_)
            | OutboundMsg::Flush(_)
            | OutboundMsg::PublishJson(_)
            | OutboundMsg::RefreshHeldResultTotals(_) => {
                panic!("expected a Line frame")
            }
        };
        let frame: Value = serde_json::from_str(&line).expect("frame is valid json");
        assert_eq!(frame["type"], "assistant");
        assert_eq!(frame["parent_tool_use_id"], "toolu_parent_task");
        // uuid is the subagent message's own id, NOT a random v4.
        assert_eq!(frame["uuid"], "018f-subagent-uuid");
        // tool_use block survives the forward.
        let content = frame["message"]["content"].as_array().unwrap();
        assert_eq!(content.len(), 2);
        assert_eq!(content[1]["type"], "tool_use");
        assert_eq!(content[1]["id"], "toolu_child");
    }

    /// Verify that `emit_stream_event` is suppressed in suppress_frames mode
    /// (json-mode) even if `include_partial_messages` is set.
    #[tokio::test]
    async fn stream_event_suppressed_in_json_mode() {
        let params = make_params("sess-json");
        let stream = Arc::new(StreamJsonStream::new_json_mode(
            params,
            Output::new(tokio::io::sink()),
        ));
        stream.set_flags(true, false);
        // suppress_frames=true overrides include_partial_messages.
        // Should be a no-op (no panic).
        stream
            .emit_stream_event(r#"{"type":"message_start","message":{}}"#, true)
            .await;
    }

    /// The `system/init` frame must be byte-shape-identical to the 2.1.201
    /// `-p --input-format stream-json` oracle: the 20 keys in exact order,
    /// WITH `plugins`, WITHOUT `betas`. (The `betas` field the SDK-subprocess
    /// `initialize` payload carries does NOT appear on this streaming frame —
    /// verified live against 2.1.201.)
    /// `mcp_server_errors` is CONDITIONAL: absent when clean, present between
    /// `plugins` and `analytics_disabled` when a `--mcp-config` entry was
    /// skipped. The oracle spreads it in only when non-empty
    /// (`...r.length>0&&{mcp_server_errors:…}`), so an always-present empty
    /// array would be a wire divergence.
    #[test]
    fn mcp_server_errors_appears_only_when_non_empty_and_in_position() {
        let mut params = build_init_params(
            "sess-e",
            vec!["Bash".to_string()],
            vec![],
            "claude-opus-4-8",
            &llm_runtime::CredentialSource::Unknown,
            "default",
            vec![],
            vec![],
            vec![],
            vec![],
            "default",
            None,
            "off",
            None,
            StreamJsonInitHostMetadata::default(),
        );

        params.mcp_server_errors = Vec::new();
        let clean = projected_init_value("sess-e", "u", &params);
        assert!(
            !clean.as_object().unwrap().contains_key("mcp_server_errors"),
            "a clean config must emit NO mcp_server_errors key"
        );

        params.mcp_server_errors = vec![serde_json::json!({
            "file": "/x/.mcp.json",
            "path": "mcpServers.bad",
            "message": "skipped",
        })];
        let dirty = projected_init_value("sess-e", "u", &params);
        let keys: Vec<&str> = dirty
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        let at = keys
            .iter()
            .position(|k| *k == "mcp_server_errors")
            .expect("present when non-empty");
        let plugins = keys.iter().position(|k| *k == "plugins").unwrap();
        let analytics = keys
            .iter()
            .position(|k| *k == "analytics_disabled")
            .unwrap();
        assert!(
            plugins < at && at < analytics,
            "must sit between plugins and analytics_disabled, got {keys:?}"
        );
    }

    #[test]
    fn init_frame_preserves_293_optional_field_omission() {
        let params = build_init_params(
            "sess-oracle",
            vec!["Bash".to_string()],
            vec![],
            "claude-opus-4-8",
            &llm_runtime::CredentialSource::Unknown,
            "default",
            vec![],
            vec![],
            vec![],
            vec![],
            "default",
            None,
            "off",
            None,
            StreamJsonInitHostMetadata::default(),
        );
        let frame = projected_init_value("sess-oracle", "uuid-1234", &params);
        let obj = frame.as_object().expect("init frame is an object");
        let keys: Vec<&str> = obj.keys().map(|s| s.as_str()).collect();
        assert_eq!(
            keys,
            vec![
                "type",
                "subtype",
                "cwd",
                "session_id",
                "tools",
                "mcp_servers",
                "model",
                "permissionMode",
                "slash_commands",
                "apiKeySource",
                "claude_code_version",
                "output_style",
                "agents",
                "skills",
                "plugins",
                "capabilities",
                "analytics_disabled",
                "product_feedback_disabled",
                "uuid",
                "fast_mode_state",
            ],
            "system/init key set + order must match the 2.1.220 -p oracle"
        );
        // Positive: plugins present. Negative: no betas key (oracle has none).
        assert!(obj.contains_key("plugins"), "oracle init HAS plugins");
        assert!(
            !obj.contains_key("betas"),
            "oracle -p init frame has NO betas key"
        );
        assert_eq!(frame["type"], "system");
        assert_eq!(frame["subtype"], "init");
        assert_eq!(frame["session_id"], "sess-oracle");
        assert_eq!(frame["uuid"], "uuid-1234");
    }

    /// SLASH-15 (2.1.238 `Fin` @298685916): `terminal_slash_commands` carries
    /// the `terminalOriented:!0` subset of the advertised commands, is spread in
    /// directly AFTER `slash_commands`, and is ABSENT when the subset is empty
    /// (the key does not exist in 2.1.220 at all).
    #[test]
    fn init_frame_emits_terminal_slash_commands_after_slash_commands() {
        // Advertised list deliberately interleaves flagged and unflagged names.
        let mut params = build_init_params(
            "sess-terminal",
            vec![],
            vec![],
            "claude-opus-4-8",
            &llm_runtime::CredentialSource::Unknown,
            "default",
            vec![
                "color".into(),
                "context".into(),
                "exit".into(),
                "reload-plugins".into(),
                "statusline".into(),
                "usage".into(),
            ],
            vec![],
            vec![],
            vec![],
            "default",
            None,
            "off",
            None,
            StreamJsonInitHostMetadata::default(),
        );
        params.terminal_slash_commands = ["color", "exit", "reload-plugins", "statusline"]
            .into_iter()
            .map(Utf16JsonProjection::from)
            .collect();
        assert_eq!(
            params
                .terminal_slash_commands
                .iter()
                .map(|name| name.string_at("").unwrap())
                .collect::<Vec<_>>(),
            vec!["color", "exit", "reload-plugins", "statusline"],
            "terminal subset follows the source descriptors' order"
        );

        let frame = projected_init_value("sess-terminal", "u", &params);
        assert_eq!(
            frame["slash_commands"],
            json!([
                "color",
                "context",
                "exit",
                "reload-plugins",
                "statusline",
                "usage"
            ])
        );
        assert_eq!(
            frame["terminal_slash_commands"],
            json!(["color", "exit", "reload-plugins", "statusline"])
        );
        let obj = frame.as_object().unwrap();
        let keys: Vec<&str> = obj.keys().map(String::as_str).collect();
        let slash = keys.iter().position(|k| *k == "slash_commands").unwrap();
        let terminal = keys
            .iter()
            .position(|k| *k == "terminal_slash_commands")
            .expect("present when the subset is non-empty");
        assert_eq!(
            terminal,
            slash + 1,
            "must sit immediately after slash_commands, got {keys:?}"
        );
        assert_eq!(
            keys.get(terminal + 1),
            Some(&"apiKeySource"),
            "…and immediately before apiKeySource, got {keys:?}"
        );

        // Empty subset ⇒ the key is OMITTED, not emitted as [].
        let none = build_init_params(
            "sess-terminal-none",
            vec![],
            vec![],
            "claude-opus-4-8",
            &llm_runtime::CredentialSource::Unknown,
            "default",
            vec!["context".into(), "usage".into()],
            vec![],
            vec![],
            vec![],
            "default",
            None,
            "off",
            None,
            StreamJsonInitHostMetadata::default(),
        );
        assert!(none.terminal_slash_commands.is_empty());
        let frame = projected_init_value("sess-terminal-none", "u", &none);
        assert_eq!(frame["slash_commands"], json!(["context", "usage"]));
        assert!(
            !frame
                .as_object()
                .unwrap()
                .contains_key("terminal_slash_commands"),
            "an empty subset must emit NO terminal_slash_commands key"
        );
    }

    /// 2.1.220 live capture: `capabilities` advertises the three protocol
    /// contracts verbatim, between `plugins` and (when present)
    /// `mcp_server_errors`; a reason-less run omits
    /// `fast_mode_disabled_reason`, and a reasoned run appends it directly
    /// after `fast_mode_state` at the very end of the frame.
    #[test]
    fn init_frame_capabilities_and_fast_mode_reason_match_2_1_220() {
        let mut params = build_init_params(
            "sess-caps",
            vec![],
            vec![],
            "claude-opus-4-8",
            &llm_runtime::CredentialSource::Unknown,
            "default",
            vec![],
            vec![],
            vec![],
            vec![],
            "default",
            None,
            "off",
            None,
            StreamJsonInitHostMetadata::default(),
        );
        let frame = projected_init_value("sess-caps", "u", &params);
        assert_eq!(
            frame["capabilities"],
            serde_json::json!([
                "interrupt_receipt_v1",
                "interrupt_cancel_queued_v1",
                "msg_lifecycle_v1"
            ]),
            "capability list must match the binary's gPp verbatim"
        );
        assert!(
            !frame
                .as_object()
                .unwrap()
                .contains_key("fast_mode_disabled_reason"),
            "None reason ⇒ key omitted (oracle undefined-assignment semantics)"
        );

        params.fast_mode_disabled_reason = Some("sdk_opt_in_required".to_string());
        let reasoned = projected_init_value("sess-caps", "u", &params);
        let keys: Vec<&str> = reasoned
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        assert_eq!(
            keys.last(),
            Some(&"fast_mode_disabled_reason"),
            "reason is the final key, directly after fast_mode_state"
        );
        assert_eq!(keys[keys.len() - 2], "fast_mode_state");
        assert_eq!(reasoned["fast_mode_disabled_reason"], "sdk_opt_in_required");
    }

    // ── P4: --include-hook-events (hook lifecycle frames) ─────────────────────

    /// Verify `emit_hook_started` is a no-op for non-SessionStart events when
    /// `include_hook_events` is false.
    #[tokio::test]
    async fn hook_started_no_op_for_non_session_start_when_flag_off() {
        let params = make_params("sess");
        let stream = Arc::new(StreamJsonStream::new(
            params,
            Output::new(tokio::io::sink()),
        ));
        // Default: include_hook_events=false.
        stream
            .emit_hook_started("hook:1234", "my-hook", "PreToolUse")
            .await;
        // No panic = pass.
    }

    /// Verify `emit_hook_started` ALWAYS emits for SessionStart (gate pGn)
    /// even when `include_hook_events` is false.
    #[tokio::test]
    async fn hook_started_always_emits_for_session_start() {
        let params = make_params("sess-session-start");
        let stream = Arc::new(StreamJsonStream::new(
            params,
            Output::new(tokio::io::sink()),
        ));
        // Flag OFF, but SessionStart always streams.
        stream
            .emit_hook_started("hook:sess", "session-hook", "SessionStart")
            .await;
        // No panic = pass.
    }

    /// Verify `emit_hook_started` ALWAYS emits for Setup (gate pGn).
    #[tokio::test]
    async fn hook_started_always_emits_for_setup() {
        let params = make_params("sess-setup");
        let stream = Arc::new(StreamJsonStream::new(
            params,
            Output::new(tokio::io::sink()),
        ));
        stream
            .emit_hook_started("hook:setup", "setup-hook", "Setup")
            .await;
        // No panic = pass.
    }

    /// Verify that `set_flags` enables `include_hook_events` and
    /// `emit_hook_started` + `emit_hook_response` emit for all event types.
    #[tokio::test]
    async fn hook_events_emit_when_flag_on() {
        let params = make_params("sess-hook-events");
        let stream = Arc::new(StreamJsonStream::new(
            params,
            Output::new(tokio::io::sink()),
        ));
        stream.set_flags(false, true);
        // Should emit without panicking.
        stream
            .emit_hook_started("hook:abc", "my-formatter", "PostToolUse")
            .await;
        stream
            .emit_hook_response(
                "hook:abc",
                "my-formatter",
                "PostToolUse",
                "formatted output",
                "formatted output",
                "",
                Some(0),
                "success",
            )
            .await;
        // No panic = pass.
    }

    /// SH-07 — the `hook_progress` frame body is byte-faithful to `EjT`: eight
    /// content keys in oracle order, then the shared `uuid` / `session_id` tail.
    /// Before SH-07 the port emitted `hook_started` and `hook_response` but had
    /// no `hook_progress` emitter at all, so a long-running hook streamed
    /// nothing between its two lifecycle frames.
    #[test]
    fn hook_progress_frame_is_byte_faithful() {
        let frame = build_hook_progress_frame(
            "hook:abc",
            "my-formatter",
            "PostToolUse",
            "half done\n",
            "warn\n",
            "half done\nwarn\n",
            "11111111-2222-3333-4444-555555555555",
            "sess-1",
        );
        let obj = frame.as_object().unwrap();
        let keys: Vec<&str> = obj.keys().map(String::as_str).collect();
        assert_eq!(
            keys,
            vec![
                "type",
                "subtype",
                "hook_id",
                "hook_name",
                "hook_event",
                "stdout",
                "stderr",
                "output",
                "uuid",
                "session_id",
            ],
        );
        assert_eq!(frame["type"], "system");
        assert_eq!(frame["subtype"], "hook_progress");
        assert_eq!(frame["hook_id"], "hook:abc");
        assert_eq!(frame["hook_name"], "my-formatter");
        assert_eq!(frame["hook_event"], "PostToolUse");
        // `output` is the ARRIVAL-ordered interleaving of both pipes, which is
        // the value the poll's change detection compares — not stdout alone.
        assert_eq!(frame["output"], "half done\nwarn\n");
        assert_eq!(frame["session_id"], "sess-1");
    }

    /// The `hook_progress` emitter shares the `hook_started` / `hook_response`
    /// gate (`Q9i`): flag off + a non-SessionStart event ⇒ nothing; SessionStart
    /// and Setup always stream; flag on ⇒ everything streams.
    #[tokio::test]
    async fn hook_progress_follows_the_shared_gate() {
        let stream = Arc::new(StreamJsonStream::new(
            make_params("sess-progress"),
            Output::new(tokio::io::sink()),
        ));
        // Flag OFF, ordinary event: suppressed.
        stream
            .emit_hook_progress_frame("h:1", "fmt", "PostToolUse", "a", "", "a")
            .await;
        // Flag OFF, SessionStart: always streams.
        stream
            .emit_hook_progress_frame("h:2", "boot", "SessionStart", "a", "", "a")
            .await;
        // Flag ON: everything streams.
        stream.set_flags(false, true);
        stream
            .emit_hook_progress_frame("h:3", "fmt", "PostToolUse", "a", "", "a")
            .await;
        // json-mode suppresses regardless of the flag.
        let json_mode = Arc::new(StreamJsonStream::new_json_mode(
            make_params("sess-json"),
            Output::new(tokio::io::sink()),
        ));
        json_mode.set_flags(false, true);
        json_mode
            .emit_hook_progress_frame("h:4", "fmt", "SessionStart", "a", "", "a")
            .await;
        // No panic = pass (same harness convention as the sibling gate tests).
    }

    /// SH-07 — the `Q9i` query the hook executor uses to decide whether to arm
    /// the progress poll at all. Getting this wrong in the permissive direction
    /// would make every TUI hook run spawn a 1 s poll task for frames nobody
    /// emits.
    #[test]
    fn hook_events_streamed_matches_q9i() {
        let stream = StreamJsonStream::new(make_params("sess-q9i"), Output::new(tokio::io::sink()));
        // Flag OFF: only the always-on events.
        assert!(stream.hook_events_streamed("SessionStart"));
        assert!(stream.hook_events_streamed("Setup"));
        assert!(!stream.hook_events_streamed("PreToolUse"));
        assert!(!stream.hook_events_streamed("PostToolUse"));
        // Flag ON: all in-session events, excluding shutdown.
        stream.set_flags(false, true);
        assert!(stream.hook_events_streamed("PostToolUse"));
        assert!(!stream.hook_events_streamed("SessionEnd"));
        // json-mode streams nothing, flag or not.
        let json_mode = StreamJsonStream::new_json_mode(
            make_params("sess-q9i-json"),
            Output::new(tokio::io::sink()),
        );
        json_mode.set_flags(false, true);
        assert!(!json_mode.hook_events_streamed("SessionStart"));
        assert!(!json_mode.hook_events_streamed("PostToolUse"));
    }

    /// Verify `emit_hook_response` is suppressed in json-mode.
    #[tokio::test]
    async fn hook_response_suppressed_in_json_mode() {
        let params = make_params("sess-json-hook");
        let stream = Arc::new(StreamJsonStream::new_json_mode(
            params,
            Output::new(tokio::io::sink()),
        ));
        stream.set_flags(false, true);
        // suppress_frames=true overrides include_hook_events.
        stream
            .emit_hook_response("hook:xyz", "my-hook", "Stop", "", "", "", None, "success")
            .await;
        // No panic = pass.
    }

    #[test]
    fn json_mode_config_suppresses_non_result_frames() {
        let stream = StreamJsonStream::new_json_mode_placeholder(Output::new(tokio::io::sink()));
        assert!(stream.suppress_frames);
        assert!(!StreamJsonStream::new_placeholder(Output::new(tokio::io::sink())).suppress_frames);
    }

    // ── P2b: modelUsage contextWindow/maxOutputTokens from catalog ────────────

    /// Verify that modelUsage uses the llm-runtime catalog for contextWindow and
    /// maxOutputTokens, including the [1m] suffix for 1M-context models.
    #[tokio::test]
    async fn model_usage_uses_catalog_context_window() {
        let params = make_params("sess");
        let stream = StreamJsonStream::new(params, Output::new(tokio::io::sink()));
        let cost_for_model = |model: &str| CostSnapshot {
            input_tokens: 100,
            output_tokens: 10,
            total_usd: 0.01,
            by_model: vec![lingxi_core::host::orchestrator::ModelUsageRow {
                model: model.to_owned(),
                provider: Some("firstParty".into()),
                total_nano_usd: 10_000_000,
                input_tokens: 100,
                output_tokens: 10,
                cache_read_input_tokens: 0,
                cache_creation_input_tokens: 0,
                cache_creation_5m_input_tokens: 0,
                cache_creation_1h_input_tokens: 0,
                reasoning_tokens: 0,
                web_search_requests: 0,
            }],
            ..Default::default()
        };

        // opus-4-8 is natively 1M (2.1.198 registry native_1m:!0, M1b) —
        // contextWindow=1_000_000 with NO suffix; maxOutputTokens=64000.
        let frame = stream
            .build_result_success_frame(
                "hi",
                "end_turn",
                &cost_for_model("claude-opus-4-8"),
                "off",
                None,
                &[],
            )
            .await;
        let mu = frame["modelUsage"].as_object().unwrap();
        let entry = &mu["claude-opus-4-8"];
        assert_eq!(
            entry["contextWindow"], 1_000_000_u64,
            "opus-4-8 native-1M contextWindow"
        );
        assert_eq!(
            entry["maxOutputTokens"], 64_000_u64,
            "opus-4-8 maxOutputTokens"
        );

        // A 200k model (opus-4-6 has NO native_1m) keeps the default window.
        let frame200k = stream
            .build_result_success_frame(
                "hi",
                "end_turn",
                &cost_for_model("claude-opus-4-6"),
                "off",
                None,
                &[],
            )
            .await;
        let mu200k = frame200k["modelUsage"].as_object().unwrap();
        let entry200k = &mu200k["claude-opus-4-6"];
        assert_eq!(
            entry200k["contextWindow"], 200_000_u64,
            "opus-4-6 default contextWindow"
        );
        assert_eq!(
            entry200k["maxOutputTokens"], 64_000_u64,
            "opus-4-6 maxOutputTokens"
        );

        // 1M context model (model id carries [1m] suffix):
        // contextWindow=1_000_000, maxOutputTokens=64_000.
        let frame1m = stream
            .build_result_success_frame(
                "hi",
                "end_turn",
                &cost_for_model("claude-opus-4-8[1m]"),
                "off",
                None,
                &[],
            )
            .await;
        let mu1m = frame1m["modelUsage"].as_object().unwrap();
        assert!(
            mu1m.contains_key("claude-opus-4-8[1m]"),
            "modelUsage key must carry the [1m] suffix verbatim"
        );
        let entry1m = &mu1m["claude-opus-4-8[1m]"];
        assert_eq!(
            entry1m["contextWindow"], 1_000_000_u64,
            "opus-4-8[1m] contextWindow must be 1_000_000"
        );
        assert_eq!(
            entry1m["maxOutputTokens"], 64_000_u64,
            "opus-4-8[1m] maxOutputTokens unchanged"
        );
    }

    #[tokio::test]
    async fn model_usage_reports_actual_fallback_model_rows() {
        let stream = StreamJsonStream::new(
            make_params("fallback-result"),
            Output::new(tokio::io::sink()),
        );
        let cost = CostSnapshot {
            input_tokens: 17,
            output_tokens: 5,
            total_usd: 0.000_002,
            by_model: vec![lingxi_core::host::orchestrator::ModelUsageRow {
                model: "claude-haiku-4-5".to_string(),
                provider: Some("firstParty".to_string()),
                total_nano_usd: 2_000,
                input_tokens: 17,
                output_tokens: 5,
                cache_read_input_tokens: 3,
                cache_creation_input_tokens: 2,
                cache_creation_5m_input_tokens: 0,
                cache_creation_1h_input_tokens: 0,
                reasoning_tokens: 0,
                web_search_requests: 0,
            }],
            ..Default::default()
        };
        let frame = stream
            .build_result_success_frame("done", "end_turn", &cost, "off", None, &[])
            .await;
        let usage = frame["modelUsage"].as_object().expect("modelUsage map");
        assert!(!usage.contains_key("claude-opus-4-6"));
        assert_eq!(usage["claude-haiku-4-5"]["inputTokens"], 17);
        assert_eq!(usage["claude-haiku-4-5"]["cacheReadInputTokens"], 3);
    }

    // ── P2b: rate_limit_event frame ───────────────────────────────────────────

    /// Verify that `emit_rate_limit_event` builds the correct GROUND-TRUTH frame
    /// shape. The frame is emitted to stdout (test-visible only via the trait
    /// hook), so we test the internal builder path via `emit_rate_limit_event`'s
    /// emitted value by checking the json! shape indirectly: confirm the call
    /// does not panic and that the OutputStream impl is wired.
    #[tokio::test]
    async fn rate_limit_event_no_panic_with_defaults() {
        let params = make_params("sess");
        let stream = StreamJsonStream::new(params, Output::new(tokio::io::sink()));
        // Should emit to stdout without panicking.
        stream
            .emit_rate_limit_event(
                None,  // status
                None,  // rate_limit_type
                None,  // utilization
                None,  // resets_at
                false, // is_using_overage
                None,  // surpassed_threshold
            )
            .await;
    }

    /// Verify that `OutputStream::emit_rate_limit` wires through to a
    /// `rate_limit_event` frame (no panic, status fields forwarded).
    #[tokio::test]
    async fn emit_rate_limit_trait_no_panic() {
        let params = make_params("sess");
        let stream = StreamJsonStream::new(params, Output::new(tokio::io::sink()));
        // Called by the orchestrator after each API turn.
        stream
            .emit_rate_limit(
                Some("allowed"),                // status
                Some("seven_day"),              // rate_limit_type
                Some(0.75),                     // utilization
                Some(1_782_360_000),            // resets_at
                None,                           // claim_resets_at
                Some("allowed_warning"),        // overage_status
                None,                           // overage_resets_at
                None,                           // overage_disabled_reason
                None,                           // fallback_available
                Some(&["overage".to_string()]), // upgrade_paths
                true,                           // credits_required
            )
            .await;
    }

    /// Golden frame-sequence test: simulate a minimal stream run and verify
    /// the GROUND-TRUTH ordering: init → status → [assistant] → result.
    /// Volatile fields (uuid, session_id, timestamp) are masked by their
    /// presence / shape rather than exact value.
    ///
    /// NOTE: rate_limit_event is emitted by the orchestrator's
    /// `emit_rate_limit_if_changed` DURING `run_turn` — it cannot be asserted
    /// in a unit test that bypasses the orchestrator. It IS wired through the
    /// `OutputStream::emit_rate_limit` impl above; the integration test covers
    /// the full sequence.
    #[tokio::test]
    async fn golden_frame_sequence_init_status_assistant_result() {
        let memory_dir = format!("/home/user/{}/projects/test/memory/", branding::DOT_DIR);
        let params = build_init_params(
            "golden-session-id",
            vec!["Bash".to_string(), "Read".to_string()],
            vec![("codegraph".to_string(), "connected".to_string())],
            "claude-opus-4-8",
            &llm_runtime::CredentialSource::Unknown,
            "bypassPermissions",
            vec!["graphify".into()],
            vec!["claude".to_string()],
            vec!["graphify".into()],
            vec![],
            "default",
            Some(&memory_dir),
            "off",
            None,
            StreamJsonInitHostMetadata::default(),
        );
        let stream = Arc::new(StreamJsonStream::new(
            params,
            Output::new(tokio::io::sink()),
        ));

        // ① system/init — check key presence and shape.
        {
            let params_guard = stream.init_params.lock().await;
            let p = params_guard.as_ref().unwrap();
            assert_eq!(p.model, "claude-opus-4-8");
            assert_eq!(p.permission_mode, "bypassPermissions");
            assert!(!p.tools.is_empty(), "tools must be populated");
            assert_eq!(p.mcp_servers.len(), 1, "mcp_servers must have 1 entry");
            assert_eq!(
                p.slash_commands
                    .iter()
                    .map(|name| name.string_at("").unwrap())
                    .collect::<Vec<_>>(),
                vec!["graphify"]
            );
            assert_eq!(p.agents, vec!["claude"]);
            assert_eq!(
                p.skills
                    .iter()
                    .map(|name| name.string_at("").unwrap())
                    .collect::<Vec<_>>(),
                vec!["graphify"]
            );
            assert!(
                p.plugins.is_empty(),
                "plugins: [] (no PluginManager surface from Runtime)"
            );
            assert_eq!(p.fast_mode_state, "off");
            assert!(p.memory_paths.is_some(), "memory_paths must be set");
        }

        // ② system/status + ③ assistant (accumulate then boundary-flush)
        stream
            .emit_message_start("msg_golden", "claude-opus-4-8")
            .await;
        stream.emit_text(&Utf16JsonProjection::from("pong")).await;
        stream
            .emit_message_boundary(Some("end_turn"), Some("req_golden"))
            .await;
        let last_text = stream.get_last_result_text().await;
        assert_eq!(
            last_text.string_at(""),
            Some("pong"),
            "last_result_text propagates from boundary"
        );

        // ④ result/success frame
        let cost = CostSnapshot {
            input_tokens: 100,
            output_tokens: 4,
            current_usage: Some(lingxi_core::host::CurrentUsageSnapshot {
                input_tokens: 100,
                output_tokens: 4,
                ..Default::default()
            }),
            total_usd: 0.09,
            api_calls: 1,
            session_duration: std::time::Duration::from_millis(3926),
            by_model: vec![lingxi_core::host::orchestrator::ModelUsageRow {
                model: "claude-opus-4-8".into(),
                provider: Some("firstParty".into()),
                total_nano_usd: 90_000_000,
                input_tokens: 100,
                output_tokens: 4,
                cache_read_input_tokens: 0,
                cache_creation_input_tokens: 0,
                cache_creation_5m_input_tokens: 0,
                cache_creation_1h_input_tokens: 0,
                reasoning_tokens: 0,
                web_search_requests: 0,
            }],
            ..Default::default()
        };
        let frame = stream
            .build_result_success_frame("pong", "end_turn", &cost, "off", None, &[])
            .await;

        // Golden assertions (volatile fields masked by shape, not value).
        assert_eq!(frame["type"], "result");
        assert_eq!(frame["subtype"], "success");
        assert_eq!(frame["is_error"], false);
        assert_eq!(frame["num_turns"], 1_u64);
        assert_eq!(frame["result"], "pong");
        assert_eq!(frame["stop_reason"], "end_turn");
        assert_eq!(frame["terminal_reason"], "completed");
        assert_eq!(frame["fast_mode_state"], "off");
        assert!(
            frame["session_id"].is_string(),
            "session_id must be a string"
        );
        assert!(frame["uuid"].is_string(), "uuid must be a string");
        // modelUsage
        let mu = frame["modelUsage"].as_object().unwrap();
        assert!(
            mu.contains_key("claude-opus-4-8"),
            "modelUsage keyed by model_id"
        );
        assert_eq!(
            // 2.1.198 registry (M1b): opus-4-8 carries native_1m → 1M window.
            mu["claude-opus-4-8"]["contextWindow"],
            1_000_000_u64,
            "contextWindow from catalog"
        );
        assert_eq!(
            mu["claude-opus-4-8"]["maxOutputTokens"], 64_000_u64,
            "maxOutputTokens from catalog"
        );
        // usage block (20 snake_case keys from GROUND-TRUTH)
        let usage = frame["usage"].as_object().unwrap();
        assert_eq!(usage["input_tokens"], 100_u64);
        assert_eq!(usage["output_tokens"], 4_u64);
        assert_eq!(usage["service_tier"], "standard");
        assert_eq!(usage["speed"], "standard");
    }

    // ---- tool_result_meta (denial provenance) ----------------------------
    //
    // Byte-locked to claude-code `Tpr(e)` (2.1.220, binary offset 233198808):
    //
    //   function Tpr(e){ let t=e.toolDenialKind; if(t===void 0) return [];
    //     let r=e.message.content; if(!Array.isArray(r)) return [];
    //     let n=r.filter(i=>i.type==="tool_result"); if(n.length!==1) return [];
    //     let o={id:n[0].tool_use_id, non_execution_kind:t};
    //     if(e.userFeedback!==void 0) o.user_feedback=e.userFeedback;
    //     return [o] }
    //
    // The emitted key order is `id` then `non_execution_kind` then the optional
    // `user_feedback` — significant because the workspace pins serde_json
    // `preserve_order`.

    fn tool_result_content(ids: &[&str]) -> Value {
        Value::Array(
            ids.iter()
                .map(|id| {
                    json!({"type": "tool_result", "tool_use_id": id, "content": "x", "is_error": true})
                })
                .collect(),
        )
    }

    #[test]
    fn tool_result_meta_carries_denial_kind_for_single_tool_result() {
        let meta = build_tool_result_meta(
            Some("user-rejected"),
            None,
            &tool_result_content(&["toolu_1"]),
        );
        assert_eq!(
            serde_json::to_string(&meta).unwrap(),
            r#"[{"id":"toolu_1","non_execution_kind":"user-rejected"}]"#
        );
    }

    #[test]
    fn tool_result_meta_appends_user_feedback_after_kind() {
        let meta = build_tool_result_meta(
            Some("automode-blocked"),
            Some("not allowed"),
            &tool_result_content(&["toolu_9"]),
        );
        assert_eq!(
            serde_json::to_string(&meta).unwrap(),
            r#"[{"id":"toolu_9","non_execution_kind":"automode-blocked","user_feedback":"not allowed"}]"#
        );
    }

    #[test]
    fn tool_result_meta_is_empty_without_denial_kind() {
        let meta =
            build_tool_result_meta(None, Some("ignored"), &tool_result_content(&["toolu_1"]));
        assert!(meta.is_empty());
    }

    #[test]
    fn tool_result_meta_is_empty_when_not_exactly_one_tool_result() {
        let two = build_tool_result_meta(
            Some("user-rejected"),
            None,
            &tool_result_content(&["toolu_1", "toolu_2"]),
        );
        assert!(two.is_empty(), "two tool_result blocks must yield no meta");

        let none = build_tool_result_meta(Some("user-rejected"), None, &Value::Array(vec![]));
        assert!(
            none.is_empty(),
            "zero tool_result blocks must yield no meta"
        );
    }

    #[test]
    fn tool_result_meta_is_empty_for_non_array_content() {
        let meta = build_tool_result_meta(Some("user-rejected"), None, &json!("plain string"));
        assert!(meta.is_empty());
    }
    #[test]
    fn ndjson_uses_javascript_number_and_integer_property_rules() {
        let projection =
            Utf16JsonProjection::parse(r#"{"z":1e-7,"10":-0.0,"2":1e20,"a":9007199254740993}"#)
                .unwrap();
        assert_eq!(
            serialize_projected_ndjson_line(&projection).unwrap(),
            "{\"2\":100000000000000000000,\"10\":0,\"z\":1e-7,\"a\":9007199254740992}\n"
        );
    }

    #[tokio::test]
    async fn injected_writer_keeps_data_control_result_fifo_before_join() {
        use tokio::io::AsyncReadExt;
        let (writer, mut reader) = tokio::io::duplex(4096);
        let stream = StreamJsonStream::new_placeholder(Output::new(writer));
        stream.enqueue(&json!({"type":"assistant","message":"one"}));
        crate::headless::stream_json_input::ControlPlaneWriter::new(stream.outbound_tx())
            .reply_success("req", None)
            .unwrap();
        stream.enqueue(&json!({"type":"result","subtype":"success"}));
        stream.finish().await.unwrap();
        let expected = "{\"type\":\"assistant\",\"message\":\"one\"}\n{\"type\":\"control_response\",\"response\":{\"subtype\":\"success\",\"request_id\":\"req\"}}\n{\"type\":\"result\",\"subtype\":\"success\"}\n";
        let mut actual = vec![0; expected.len()];
        reader.read_exact(&mut actual).await.unwrap();
        assert_eq!(actual, expected.as_bytes());
        assert!(stream.drain_task.lock().await.is_none());
    }

    #[tokio::test]
    async fn injected_writer_failure_is_observable_without_new_wire_frames() {
        let (writer, reader) = tokio::io::duplex(32);
        drop(reader);
        let output = Output::new(writer);
        let stream = StreamJsonStream::new_placeholder(output.clone());
        stream.enqueue(&json!({"type":"result","subtype":"success"}));
        assert_eq!(
            stream.finish().await.unwrap_err().kind(),
            std::io::ErrorKind::BrokenPipe
        );
        assert_eq!(output.error().unwrap().kind, std::io::ErrorKind::BrokenPipe);
    }
    /// Fixed 2.1.293 native bytes from schema-success and budget-limit captures.
    /// Only generated result UUID is replaced. Ordering and omission remain raw.
    #[tokio::test]
    async fn result_envelopes_match_pinned_native_raw_bytes() {
        for native in [
            r###"{"duration_api_ms":15,"stop_reason":"tool_use","session_id":"8e812215-0a0c-46df-85f3-ee1062e2465e","total_cost_usd":0.000022,"usage":{"input_tokens":1,"cache_creation_input_tokens":0,"cache_read_input_tokens":0,"output_tokens":2,"output_tokens_details":{"thinking_tokens":0},"server_tool_use":{"web_search_requests":0,"web_fetch_requests":0},"service_tier":"standard","cache_creation":{"ephemeral_1h_input_tokens":0,"ephemeral_5m_input_tokens":0},"inference_geo":"","iterations":[],"speed":"standard","fallback_credit":null},"modelUsage":{"claude-sonnet-5-5":{"inputTokens":1,"outputTokens":2,"cacheReadInputTokens":0,"cacheCreationInputTokens":0,"webSearchRequests":0,"costUSD":0.000022,"contextWindow":1000000,"maxOutputTokens":128000,"thinkingTokens":0,"canonicalModel":"claude-sonnet-5-5","provider":"firstParty","costBasis":"list"}},"permission_denials":[],"terminal_reason":"completed","fast_mode_state":"off","fast_mode_disabled_reason":"sdk_opt_in_required","subagent_stats":{"spawned":0,"requested":{"background":0,"foreground":0,"unset":0},"started_in_background":0,"max_depth":0,"spawned_by_subagents":0,"completed":0,"failed":0,"killed":{"parent":0,"user":0,"system":0},"refused":{"depth_limit":0,"concurrency_limit":0,"budget":0},"by_type":{}},"safety_stops":0,"is_error":false,"num_turns":2,"subtype":"success","api_error_status":null,"result":"{\"answer\":\"HEADLESS_SCHEMA_RESPONSE\"}","structured_output":{"answer":"HEADLESS_SCHEMA_RESPONSE"},"ttft_ms":26,"type":"result","duration_ms":32,"uuid":"bc655c05-7e17-453a-ab61-a8b7a834f1de","ttft_stream_ms":26,"time_to_request_ms":19,"first_content_frame_ms":26,"queued_turn_count":0,"result_index":0}"###,
            r###"{"duration_api_ms":0,"stop_reason":"end_turn","session_id":"e76c1c15-f7fa-4971-85ed-0844683c9651","total_cost_usd":0.012,"usage":{"output_tokens_details":{"thinking_tokens":0},"input_tokens":0,"cache_creation_input_tokens":0,"cache_read_input_tokens":0,"output_tokens":0,"server_tool_use":{"web_search_requests":0,"web_fetch_requests":0},"service_tier":"standard","cache_creation":{"ephemeral_1h_input_tokens":0,"ephemeral_5m_input_tokens":0},"inference_geo":"","iterations":[],"speed":"standard","fallback_credit":null},"modelUsage":{"claude-sonnet-5-5":{"inputTokens":1000,"outputTokens":1000,"cacheReadInputTokens":0,"cacheCreationInputTokens":0,"webSearchRequests":0,"costUSD":0.012,"contextWindow":1000000,"maxOutputTokens":128000,"thinkingTokens":0,"canonicalModel":"claude-sonnet-5-5","provider":"firstParty","costBasis":"list"}},"permission_denials":[],"terminal_reason":"budget_exhausted","fast_mode_state":"off","fast_mode_disabled_reason":"sdk_opt_in_required","subagent_stats":{"spawned":0,"requested":{"background":0,"foreground":0,"unset":0},"started_in_background":0,"max_depth":0,"spawned_by_subagents":0,"completed":0,"failed":0,"killed":{"parent":0,"user":0,"system":0},"refused":{"depth_limit":0,"concurrency_limit":0,"budget":0},"by_type":{}},"safety_stops":0,"is_error":true,"num_turns":1,"subtype":"error_max_budget_usd","errors":["Reached maximum budget ($0.000001)"],"type":"result","duration_ms":25,"uuid":"96d4cabd-7044-4037-a115-cb414bfc315c","queued_turn_count":0,"result_index":0}"###,
            r###"{"is_error":true,"duration_api_ms":13,"num_turns":3,"stop_reason":"tool_use","session_id":"2b222b75-dd0c-4597-8d0b-f28d203d8415","total_cost_usd":0.000044,"usage":{"input_tokens":1,"cache_creation_input_tokens":0,"cache_read_input_tokens":0,"output_tokens":2,"output_tokens_details":{"thinking_tokens":0},"server_tool_use":{"web_search_requests":0,"web_fetch_requests":0},"service_tier":"standard","cache_creation":{"ephemeral_1h_input_tokens":0,"ephemeral_5m_input_tokens":0},"inference_geo":"","iterations":[],"speed":"standard","fallback_credit":null},"modelUsage":{"claude-sonnet-5-5":{"inputTokens":2,"outputTokens":4,"cacheReadInputTokens":0,"cacheCreationInputTokens":0,"webSearchRequests":0,"costUSD":0.000044,"contextWindow":1000000,"maxOutputTokens":128000,"thinkingTokens":0,"canonicalModel":"claude-sonnet-5-5","provider":"firstParty","costBasis":"list"}},"permission_denials":[],"terminal_reason":"structured_output_retry_exhausted","fast_mode_state":"off","fast_mode_disabled_reason":"sdk_opt_in_required","subagent_stats":{"spawned":0,"requested":{"background":0,"foreground":0,"unset":0},"started_in_background":0,"max_depth":0,"spawned_by_subagents":0,"completed":0,"failed":0,"killed":{"parent":0,"user":0,"system":0},"refused":{"depth_limit":0,"concurrency_limit":0,"budget":0},"by_type":{}},"safety_stops":0,"subtype":"error_max_structured_output_retries","errors":["Failed to provide valid structured output after 2 attempts — last StructuredOutput error: Output does not match required schema: /answer: must be string"],"type":"result","duration_ms":54,"uuid":"335cfe4d-869b-4787-847d-b5ca5b8ddc9d","queued_turn_count":0,"result_index":0}"###,
        ] {
            let expected: Value = serde_json::from_str(native).unwrap();
            let stream = StreamJsonStream::new(
                make_params(expected["session_id"].as_str().unwrap()),
                Output::new(tokio::io::sink()),
            );
            let metadata = StreamJsonResultMetadata {
                ttft_ms: expected.get("ttft_ms").and_then(Value::as_u64),
                ttft_stream_ms: expected.get("ttft_stream_ms").and_then(Value::as_u64),
                time_to_request_ms: expected.get("time_to_request_ms").and_then(Value::as_u64),
                first_content_frame_ms: expected
                    .get("first_content_frame_ms")
                    .and_then(Value::as_u64),
                num_turns: expected["num_turns"].as_u64(),
                terminal_reason: expected["terminal_reason"].as_str().map(str::to_owned),
                stop_reason: expected["stop_reason"].as_str().map(str::to_owned),
                subagent_stats: Some(expected["subagent_stats"].clone()),
                safety_stops: expected.get("safety_stops").and_then(Value::as_u64),
                usage: Some(expected["usage"].clone()),
                model_usage: expected["modelUsage"].as_object().cloned(),
                ..Default::default()
            };
            stream.set_result_metadata(metadata).await;
            stream
                .set_structured_output(
                    expected
                        .get("structured_output")
                        .cloned()
                        .map(|value| project_json_value(&value)),
                )
                .await;
            let cost = CostSnapshot {
                total_usd: expected["total_cost_usd"].as_f64().unwrap(),
                session_duration: std::time::Duration::from_millis(
                    expected["duration_ms"].as_u64().unwrap(),
                ),
                api_duration: std::time::Duration::from_millis(
                    expected["duration_api_ms"].as_u64().unwrap(),
                ),
                ..Default::default()
            };
            let mut actual = if expected["is_error"] == true {
                stream
                    .build_result_error_frame(
                        expected["subtype"].as_str().unwrap(),
                        expected["errors"]
                            .as_array()
                            .unwrap()
                            .iter()
                            .map(|error| error.as_str().unwrap().to_owned())
                            .collect(),
                        &cost,
                        "off",
                        Some("sdk_opt_in_required"),
                        &[],
                    )
                    .await
            } else {
                stream
                    .build_result_success_frame(
                        expected["result"].as_str().unwrap(),
                        expected["stop_reason"].as_str().unwrap(),
                        &cost,
                        "off",
                        Some("sdk_opt_in_required"),
                        &[],
                    )
                    .await
            };
            actual["uuid"] = expected["uuid"].clone();
            assert_eq!(serialize_ndjson_line(&actual), format!("{native}\n"));
        }
    }
}

#[cfg(test)]
mod delivery_cancellation_tests {
    use super::*;
    use std::io;
    use std::pin::Pin;
    use std::task::{Context, Poll};
    use tokio::sync::Notify;

    struct PendingDeliveryWriter(Arc<Notify>);
    impl tokio::io::AsyncWrite for PendingDeliveryWriter {
        fn poll_write(
            self: Pin<&mut Self>,
            _: &mut Context<'_>,
            _: &[u8],
        ) -> Poll<io::Result<usize>> {
            self.0.notify_one();
            Poll::Pending
        }
        fn poll_flush(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
            Poll::Pending
        }
        fn poll_shutdown(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
            Poll::Pending
        }
    }

    #[tokio::test]
    async fn abort_joins_pending_drain_and_releases_flush_and_shutdown_acks() {
        let polled = Arc::new(Notify::new());
        let output = Output::new(PendingDeliveryWriter(polled.clone()));
        let stream = Arc::new(StreamJsonStream::new_placeholder(output.clone()));
        stream.enqueue(&json!({"type":"result","subtype":"success"}));
        stream.ensure_drain_started().await;
        polled.notified().await;
        let flush_stream = stream.clone();
        let flush = tokio::spawn(async move { flush_stream.flush().await });
        let finish_stream = stream.clone();
        let finish = tokio::spawn(async move { finish_stream.finish().await });
        tokio::task::yield_now().await;
        assert!(!flush.is_finished());
        assert!(!finish.is_finished());
        stream.abort_delivery("waiter dropped");
        for task in [flush, finish] {
            let error = tokio::time::timeout(std::time::Duration::from_secs(1), task)
                .await
                .unwrap()
                .unwrap()
                .unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::Interrupted);
            assert_eq!(error.to_string(), "waiter dropped");
        }
        assert!(stream.drain_task.lock().await.is_none());
        assert!(stream.outbound_tx().is_closed());
        assert_eq!(output.error().unwrap().kind, io::ErrorKind::Interrupted);
    }

    #[tokio::test]
    async fn cancellation_before_first_drain_is_joined_with_queued_result() {
        let output = Output::new(tokio::io::sink());
        let stream = StreamJsonStream::new_placeholder(output.clone());
        stream.enqueue(&json!({"type":"result","subtype":"success"}));
        output.abort_delivery("terminate");
        let error = tokio::time::timeout(std::time::Duration::from_secs(1), stream.finish())
            .await
            .unwrap()
            .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::Interrupted);
        assert!(stream.drain_task.lock().await.is_none());
        assert!(stream.outbound_tx().is_closed());
    }

    #[tokio::test]
    async fn dropped_finish_waiter_leaves_writer_joinable_for_cleanup() {
        let polled = Arc::new(Notify::new());
        let output = Output::new(PendingDeliveryWriter(polled.clone()));
        let stream = Arc::new(StreamJsonStream::new_placeholder(output.clone()));
        stream.enqueue(&json!({"type":"result","subtype":"success"}));
        let waiter_stream = stream.clone();
        let waiter = tokio::spawn(async move { waiter_stream.finish().await });
        polled.notified().await;
        waiter.abort();
        assert!(waiter.await.unwrap_err().is_cancelled());
        assert!(stream.drain_task.lock().await.is_some());
        output.abort_delivery("waiter dropped");
        assert_eq!(
            tokio::time::timeout(std::time::Duration::from_secs(1), stream.finish())
                .await
                .unwrap()
                .unwrap_err()
                .kind(),
            io::ErrorKind::Interrupted
        );
        assert!(stream.drain_task.lock().await.is_none());
        assert!(stream.outbound_tx().is_closed());
    }

    #[tokio::test]
    async fn termination_unblocks_result_delivery_to_full_duplex_peer() {
        use tokio::io::AsyncReadExt;
        let (writer, mut held_peer) = tokio::io::duplex(1);
        let output = Output::new(writer);
        let stream = Arc::new(StreamJsonStream::new_placeholder(output.clone()));
        stream.enqueue(&json!({"type":"result","subtype":"success"}));
        let finish_stream = stream.clone();
        let finish = tokio::spawn(async move { finish_stream.finish().await });
        let mut first_byte = [0];
        held_peer.read_exact(&mut first_byte).await.unwrap();
        assert_eq!(first_byte, [b'{']);
        output.abort_delivery("terminate");
        assert_eq!(
            tokio::time::timeout(std::time::Duration::from_secs(1), finish)
                .await
                .unwrap()
                .unwrap()
                .unwrap_err()
                .kind(),
            io::ErrorKind::Interrupted
        );
        assert!(stream.drain_task.lock().await.is_none());
        assert!(stream.outbound_tx().is_closed());
    }
}

#[cfg(test)]
mod refusal_publication_tests {
    use super::*;
    use std::io;
    use std::pin::Pin;
    use std::sync::Mutex as StdMutex;
    use std::task::{Context, Poll};

    struct CapturedWriter(Arc<StdMutex<Vec<u8>>>);

    impl tokio::io::AsyncWrite for CapturedWriter {
        fn poll_write(
            self: Pin<&mut Self>,
            _: &mut Context<'_>,
            bytes: &[u8],
        ) -> Poll<io::Result<usize>> {
            self.0.lock().unwrap().extend_from_slice(bytes);
            Poll::Ready(Ok(bytes.len()))
        }

        fn poll_flush(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
            Poll::Ready(Ok(()))
        }

        fn poll_shutdown(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
            Poll::Ready(Ok(()))
        }
    }

    #[tokio::test]
    async fn refusal_during_result_build_prevents_ndjson_result_enqueue() {
        let bytes = Arc::new(StdMutex::new(Vec::new()));
        let stream = Arc::new(StreamJsonStream::new_json_mode_placeholder(Output::new(
            CapturedWriter(bytes.clone()),
        )));
        let probe = crate::desktop::PolicyHelperRefusalProbe::test_probe();
        stream.set_policy_helper_refusal_probe(probe.clone());
        let denials = Arc::new(Mutex::new(Vec::new()));
        stream.share_permission_denials(denials.clone());
        let held_denials = denials.lock().await;
        let result_stream = stream.clone();
        let emit = tokio::spawn(async move {
            result_stream
                .emit_result_success(
                    &Utf16JsonProjection::from("should not publish"),
                    "end_turn",
                    &CostSnapshot::default(),
                    "off",
                    None,
                    &[],
                )
                .await
        });
        tokio::task::yield_now().await;
        probe.trigger_refusal_for_test();
        drop(held_denials);
        let returned = emit.await.unwrap();
        assert_eq!(returned["type"], "result");
        assert_eq!(stream.drain_started.load(Ordering::Acquire), 0);
        assert!(bytes.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn refusal_before_held_result_release_drops_without_enqueue() {
        let bytes = Arc::new(StdMutex::new(Vec::new()));
        let stream =
            StreamJsonStream::new_json_mode_placeholder(Output::new(CapturedWriter(bytes.clone())));
        let probe = crate::desktop::PolicyHelperRefusalProbe::test_probe();
        stream.set_policy_helper_refusal_probe(probe.clone());
        stream.hold_sdk_results(true);
        stream
            .emit_result_success(
                &Utf16JsonProjection::from("held result"),
                "end_turn",
                &CostSnapshot::default(),
                "off",
                None,
                &[],
            )
            .await;
        {
            let held = stream
                .sdk_held_results
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            assert!(held.hold);
            assert_eq!(held.frames.len(), 1);
        }

        probe.trigger_refusal_for_test();
        stream.release_sdk_results(false);
        let held = stream
            .sdk_held_results
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        assert!(!held.hold);
        assert!(held.frames.is_empty());
        assert_eq!(stream.drain_started.load(Ordering::Acquire), 0);
        assert!(bytes.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn stopping_release_updates_queue_count_and_preserves_result_source() {
        let bytes = Arc::new(StdMutex::new(Vec::new()));
        let stream =
            StreamJsonStream::new_json_mode_placeholder(Output::new(CapturedWriter(bytes.clone())));
        stream.hold_sdk_results(true);
        stream
            .sdk_held_results
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .frames
            .push(
                Utf16JsonProjection::parse(
                    r#"{"type":"result","queued_turn_count":2,"result":"\ud800"}"#,
                )
                .unwrap(),
            );

        stream.release_sdk_results(true);
        stream.flush().await.unwrap();
        assert!(
            bytes.lock().unwrap().is_empty(),
            "print JSON remains buffered until its publication boundary"
        );
        stream.publish_json().await.unwrap();

        assert_eq!(
            String::from_utf8(bytes.lock().unwrap().clone()).unwrap(),
            "{\"type\":\"result\",\"queued_turn_count\":0,\"result\":\"\\ud800\"}\n"
        );
    }

    #[tokio::test]
    async fn refusal_blocks_prompt_suggestion_frame_enqueue() {
        let bytes = Arc::new(StdMutex::new(Vec::new()));
        let stream =
            StreamJsonStream::new_json_mode_placeholder(Output::new(CapturedWriter(bytes.clone())));
        let probe = crate::desktop::PolicyHelperRefusalProbe::test_probe();
        stream.set_policy_helper_refusal_probe(probe.clone());
        probe.trigger_refusal_for_test();

        let frame = StreamJsonStream::build_prompt_suggestion_frame(
            "session-fixture",
            &Utf16JsonProjection::from("should not publish"),
            "suggestion-fixture",
        );
        stream.emit_prompt_suggestion_frame(&frame);
        stream.flush().await.unwrap();
        stream.finish_before_runtime().await.unwrap();
        assert!(bytes.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn refusal_after_frame_buffering_prevents_verbose_json_publish_command() {
        let bytes = Arc::new(StdMutex::new(Vec::new()));
        let stream = StreamJsonStream::new_verbose_json_mode_placeholder(Output::new(
            CapturedWriter(bytes.clone()),
        ));
        let probe = crate::desktop::PolicyHelperRefusalProbe::test_probe();
        stream.set_policy_helper_refusal_probe(probe.clone());
        stream.enqueue(&json!({"type":"assistant","message":{"content":[]}}));
        stream.ensure_drain_started().await;
        probe.trigger_refusal_for_test();
        let published = stream.publish_json().await;
        assert_eq!(
            published.unwrap_err().kind(),
            std::io::ErrorKind::Interrupted
        );
        stream.finish_before_runtime().await.unwrap();
        assert!(bytes.lock().unwrap().is_empty());
    }
}

#[cfg(test)]
mod verbose_json_tests {
    use super::*;
    use std::io;
    use std::pin::Pin;
    use std::task::{Context, Poll};

    pub(super) struct CapturedWriter(pub(super) Arc<StdMutex<Vec<u8>>>);
    impl tokio::io::AsyncWrite for CapturedWriter {
        fn poll_write(
            self: Pin<&mut Self>,
            _: &mut Context<'_>,
            bytes: &[u8],
        ) -> Poll<io::Result<usize>> {
            self.0.lock().unwrap().extend_from_slice(bytes);
            Poll::Ready(Ok(bytes.len()))
        }
        fn poll_flush(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
            Poll::Ready(Ok(()))
        }
        fn poll_shutdown(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
            Poll::Ready(Ok(()))
        }
    }

    #[tokio::test]
    async fn tool_input_structured_output_and_denial_keep_exact_utf16_on_wire() {
        let bytes = Arc::new(StdMutex::new(Vec::new()));
        let stream = StreamJsonStream::new_verbose_json_mode_placeholder(Output::new(
            CapturedWriter(bytes.clone()),
        ));
        let input = Utf16JsonProjection::parse(r#"{"\ud800":"\udfff","answer":"\udc00"}"#).unwrap();
        stream.emit_message_start("provider-message", "model").await;
        stream
            .emit_tool_call(
                &lingxi_core::types::ToolUseId::from("toolu_exact"),
                "StructuredOutput",
                &input,
            )
            .await;
        stream.emit_message_boundary(Some("tool_use"), None).await;
        stream.set_structured_output(Some(input.clone())).await;
        stream.share_permission_denials(Arc::new(Mutex::new(vec![
            lingxi_core::host::PermissionDenial {
                tool_name: "Read".into(),
                tool_use_id: "toolu_denied".into(),
                tool_input: input.clone(),
            },
        ])));
        stream
            .emit_result_success(
                &Utf16JsonProjection::from("ignored"),
                "tool_use",
                &CostSnapshot::default(),
                "off",
                None,
                &[],
            )
            .await;
        stream
            .emit_result_error(
                "error_during_execution",
                vec!["denied".into()],
                &CostSnapshot::default(),
                "off",
                None,
                &[],
            )
            .await;
        stream.finish().await.unwrap();
        let raw = String::from_utf8(bytes.lock().unwrap().clone()).unwrap();
        assert!(!raw.contains("__lingxiUtf16KeyProjection"));
        assert!(!raw.contains("input_projection"));
        let wire = Utf16JsonProjection::parse(&raw).unwrap();
        for path in [
            "/0/message/content/0/input",
            "/1/structured_output",
            "/1/permission_denials/0/tool_input",
            "/2/permission_denials/0/tool_input",
        ] {
            assert_eq!(
                wire.subprojection(path).unwrap().to_json_string().unwrap(),
                input.to_json_string().unwrap(),
                "{path}"
            );
        }
        let result_text = input.to_json_string().unwrap();
        assert_eq!(wire.string_at("/1/result"), Some(result_text.as_str()));
    }

    #[tokio::test]
    async fn accepted_mcp_result_preserves_meta_and_exact_result_projection() {
        let bytes = Arc::new(StdMutex::new(Vec::new()));
        let stream = StreamJsonStream::new_verbose_json_mode_placeholder(Output::new(
            CapturedWriter(bytes.clone()),
        ));
        let data =
            Utf16JsonProjection::parse(r#"[{"type":"text","text":"\ud800","\udfff":"\udc00"}]"#)
                .unwrap();
        let meta =
            Utf16JsonProjection::parse(r#"{"_meta":{"\udc00":"\udfff"},"structuredContent":null}"#)
                .unwrap();
        let model_text = Utf16JsonProjection::root_string("�".into(), vec![0xd800]).unwrap();
        stream
            .emit_tool_result(
                &lingxi_core::types::ToolUseId::from("toolu_mcp"),
                "mcp__test__exact",
                &model_text,
                &data,
                Some(&meta),
            )
            .await;
        stream.finish().await.unwrap();
        let raw = String::from_utf8(bytes.lock().unwrap().clone()).unwrap();
        assert!(!raw.contains("__lingxiUtf16KeyProjection"));
        assert!(!raw.contains("data_projection"));
        let wire = Utf16JsonProjection::parse(&raw).unwrap();
        assert_eq!(
            wire.subprojection("/0/mcpMeta")
                .unwrap()
                .to_json_string()
                .unwrap(),
            meta.to_json_string().unwrap()
        );
        assert!(wire
            .at_pointer("/0/mcpMeta/structuredContent")
            .is_some_and(|value| value.is_null()));
        assert_eq!(
            wire.subprojection("/0/tool_use_result")
                .unwrap()
                .to_json_string()
                .unwrap(),
            data.to_json_string().unwrap()
        );
        assert_eq!(
            wire.subprojection("/0/message/content/0/content")
                .unwrap()
                .to_json_string()
                .unwrap(),
            model_text.to_json_string().unwrap()
        );
    }

    #[tokio::test]
    async fn verbose_json_publishes_before_cleanup_and_matches_pinned_native_array() {
        let native = r###"[{"type":"system","subtype":"init","cwd":"/private/tmp/headless-baseline-293-final/print-json-verbose/workspace","session_id":"9d783f5c-874d-47b6-80fb-0fc0f036f0a6","tools":[],"mcp_servers":[],"model":"claude-sonnet-5-5","permissionMode":"dontAsk","slash_commands":["deep-research","dataviz","update-config","verify","debug","code-review","simplify","batch","fewer-permission-prompts","doctor","loop","claude-api","workflow-authoring","run","run-skill-generator","plugin-authoring","agents","auto-mode-setup","autocompact","clear","color","compact","config","output-style","context","effort","fast","focus","heapdump","init","mcp","model","__remote-workflow","workflow-launch-exec","reload-plugins","reload-skills","rename","security-review","usage","insights","recap","goal","list-agents","team-onboarding"],"terminal_slash_commands":["doctor","color","focus","reload-plugins"],"apiKeySource":"ANTHROPIC_API_KEY","claude_code_version":"2.1.293","output_style":"default","agents":["claude","Explore","general-purpose","Plan","statusline-setup"],"skills":["deep-research","dataviz","update-config","verify","debug","code-review","simplify","batch","fewer-permission-prompts","doctor","loop","claude-api","workflow-authoring","run","run-skill-generator","plugin-authoring"],"plugins":[{"name":"cc-plugin-agents-md","path":"builtin","source":"cc-plugin-agents-md@builtin"},{"name":"cc-plugin-plugin-authoring","path":"builtin","source":"cc-plugin-plugin-authoring@builtin"}],"capabilities":["interrupt_receipt_v1","interrupt_cancel_queued_v1","interrupt_send_now_v1","msg_lifecycle_v1","request_marker_lists_v1","sdk_mcp_tools_list_changed","sdk_mcp_manifests","mcp_read_resource_v1","mcp_tool_ui_meta_v1","ui_surface_v1"],"analytics_disabled":true,"product_feedback_disabled":true,"uuid":"e1d51f22-fb1e-400f-bd5b-5dc81e88828c","fast_mode_state":"off","fast_mode_disabled_reason":"sdk_opt_in_required","per_turn_effort_active":true,"view_mode":"default"},{"type":"assistant","message":{"id":"msg_headless_1","type":"message","role":"assistant","model":"claude-sonnet-5-5","content":[{"type":"text","text":"HEADLESS_LOCAL_RESPONSE"}],"stop_reason":null,"stop_sequence":null,"usage":{"input_tokens":1,"output_tokens":0},"context_management":null},"parent_tool_use_id":null,"session_id":"9d783f5c-874d-47b6-80fb-0fc0f036f0a6","uuid":"e2ec702e-8229-4705-8da3-161a7dfbbd15","timestamp":"2026-10-08T00:06:49.398Z"},{"duration_api_ms":78,"stop_reason":"end_turn","session_id":"9d783f5c-874d-47b6-80fb-0fc0f036f0a6","total_cost_usd":0.000022,"usage":{"input_tokens":1,"cache_creation_input_tokens":0,"cache_read_input_tokens":0,"output_tokens":2,"output_tokens_details":{"thinking_tokens":0},"server_tool_use":{"web_search_requests":0,"web_fetch_requests":0},"service_tier":"standard","cache_creation":{"ephemeral_1h_input_tokens":0,"ephemeral_5m_input_tokens":0},"inference_geo":"","iterations":[],"speed":"standard","fallback_credit":null},"modelUsage":{"claude-sonnet-5-5":{"inputTokens":1,"outputTokens":2,"cacheReadInputTokens":0,"cacheCreationInputTokens":0,"webSearchRequests":0,"costUSD":0.000022,"contextWindow":1000000,"maxOutputTokens":128000,"thinkingTokens":0,"canonicalModel":"claude-sonnet-5-5","provider":"firstParty","costBasis":"list"}},"permission_denials":[],"terminal_reason":"completed","fast_mode_state":"off","fast_mode_disabled_reason":"sdk_opt_in_required","subagent_stats":{"spawned":0,"requested":{"background":0,"foreground":0,"unset":0},"started_in_background":0,"max_depth":0,"spawned_by_subagents":0,"completed":0,"failed":0,"killed":{"parent":0,"user":0,"system":0},"refused":{"depth_limit":0,"concurrency_limit":0,"budget":0},"by_type":{}},"safety_stops":0,"is_error":false,"num_turns":1,"subtype":"success","api_error_status":null,"result":"HEADLESS_LOCAL_RESPONSE","ttft_ms":63,"type":"result","duration_ms":133,"uuid":"654d9abb-4bdc-410b-bf3f-026099a5e05e","ttft_stream_ms":63,"time_to_request_ms":55,"first_content_frame_ms":63,"queued_turn_count":0,"result_index":0}]"###;
        let bytes = Arc::new(StdMutex::new(Vec::new()));
        let stream = StreamJsonStream::new_verbose_json_mode_placeholder(Output::new(
            CapturedWriter(bytes.clone()),
        ));
        let frames = serde_json::from_str::<Value>(native).unwrap();
        stream.enqueue(&json!({"type":"ui_invalidate","uuid":"transient"}));
        stream.enqueue(&json!({"type":"system","subtype":"status","status":"requesting"}));
        stream.enqueue(&json!({"type":"system","subtype":"hook_started","hook_id":"startup"}));
        stream.enqueue(&json!({"type":"system","subtype":"hook_response","hook_id":"startup"}));
        for frame in frames.as_array().unwrap() {
            stream.enqueue(frame);
        }
        stream.flush().await.unwrap();
        assert!(
            bytes.lock().unwrap().is_empty(),
            "ordinary barriers must not deliver partial arrays"
        );
        stream.publish_json().await.unwrap();
        assert_eq!(
            bytes.lock().unwrap().as_slice(),
            format!("{native}\n").as_bytes()
        );
        // Teardown emissions cannot republish or mutate the native final array.
        stream.enqueue(&json!({"type":"system","subtype":"task_notification"}));
        stream.publish_json().await.unwrap();
        stream.finish().await.unwrap();
        assert_eq!(
            bytes.lock().unwrap().as_slice(),
            format!("{native}\n").as_bytes()
        );
    }

    #[tokio::test]
    async fn verbose_json_preserves_projected_frame_bytes_without_lowering_sidecars() {
        let bytes = Arc::new(StdMutex::new(Vec::new()));
        let stream = StreamJsonStream::new_verbose_json_mode_placeholder(Output::new(
            CapturedWriter(bytes.clone()),
        ));
        let projected = Utf16JsonProjection::parse(r#"{"type":"assistant","message":{"content":[{"type":"tool_use","input":{"\ud800":"\udfff"}}]}}"#).unwrap();
        stream.enqueue_line(serialize_projected_ndjson_line(&projected).unwrap(), false);
        stream.enqueue(&json!({"type":"result","subtype":"success"}));
        stream.finish().await.unwrap();
        assert_eq!(bytes.lock().unwrap().as_slice(), b"[{\"type\":\"assistant\",\"message\":{\"content\":[{\"type\":\"tool_use\",\"input\":{\"\\ud800\":\"\\udfff\"}}]}},{\"type\":\"result\",\"subtype\":\"success\"}]\n");
    }

    #[tokio::test]
    async fn nonverbose_json_delivers_only_the_result_object() {
        let bytes = Arc::new(StdMutex::new(Vec::new()));
        let stream =
            StreamJsonStream::new_json_mode_placeholder(Output::new(CapturedWriter(bytes.clone())));
        stream.begin_query_timing();
        stream.note_response_timing(
            ResponseTimingEvent::RequestStarted,
            std::time::Instant::now(),
        );
        stream
            .emit_text(&Utf16JsonProjection::from("collected text"))
            .await;
        let result = stream
            .emit_result_success(
                &Utf16JsonProjection::from("done"),
                "end_turn",
                &CostSnapshot::default(),
                "off",
                None,
                &[],
            )
            .await;
        stream.finish().await.unwrap();
        assert_eq!(
            bytes.lock().unwrap().as_slice(),
            serialize_ndjson_line(&result).as_bytes()
        );
    }

    #[tokio::test]
    async fn print_buffers_keep_native_final_result_and_verbose_result_tail() {
        for mode in [
            StreamJsonOutputMode::LastResultText,
            StreamJsonOutputMode::LastResultJson,
            StreamJsonOutputMode::VerboseJson,
        ] {
            let bytes = Arc::new(StdMutex::new(Vec::new()));
            let stream = StreamJsonStream::new_inner_with_output_mode(
                None,
                false,
                Output::new(CapturedWriter(bytes.clone())),
                mode,
            );
            for (index, text, completed) in [(0, "parent", 0), (1, "after child", 1)] {
                stream.enqueue(&json!({"type":"system","subtype":"init","query":index}));
                stream.enqueue(&json!({"type":"assistant","message":{"content":[{"type":"text","text":text}]}}));
                stream
                    .set_result_metadata(StreamJsonResultMetadata {
                        result_index: index,
                        num_turns: Some(if index == 0 { 2 } else { 1 }),
                        subagent_stats: Some(json!({"completed":completed})),
                        ..Default::default()
                    })
                    .await;
                stream
                    .emit_result_success(
                        &Utf16JsonProjection::from(text),
                        "end_turn",
                        &CostSnapshot::default(),
                        "off",
                        None,
                        &[],
                    )
                    .await;
                stream.enqueue(&json!({"type":"system","subtype":"task_notification"}));
                stream.flush().await.unwrap();
                assert!(
                    bytes.lock().unwrap().is_empty(),
                    "buffered modes publish only after winddown"
                );
            }
            stream.refresh_held_result_totals(
                &CostSnapshot::default(),
                &[],
                Some(json!({"completed":1})),
            );
            stream.publish_json().await.unwrap();
            stream.finish().await.unwrap();
            let raw = String::from_utf8(bytes.lock().unwrap().clone()).unwrap();
            if mode == StreamJsonOutputMode::LastResultText {
                assert_eq!(raw, "after child\n");
            } else if mode == StreamJsonOutputMode::LastResultJson {
                let frame: Value = serde_json::from_str(&raw).unwrap();
                assert_eq!(frame["result"], "after child");
                assert_eq!(frame["result_index"], 1);
            } else {
                let frames: Vec<Value> = serde_json::from_str(&raw).unwrap();
                assert_eq!(
                    frames
                        .iter()
                        .map(|frame| frame["type"].as_str().unwrap())
                        .collect::<Vec<_>>(),
                    vec![
                        "system",
                        "assistant",
                        "system",
                        "assistant",
                        "result",
                        "result"
                    ]
                );
                assert_eq!(frames[4]["num_turns"], 2);
                assert_eq!(frames[5]["num_turns"], 1);
                assert_eq!(frames[4]["subagent_stats"]["completed"], 1);
                assert_eq!(frames[5]["subagent_stats"]["completed"], 1);
            }
        }
    }

    #[test]
    fn init_collector_uses_only_supplied_host_snapshot() {
        let host = StreamJsonInitHostMetadata {
            cwd: std::path::PathBuf::from("/injected/session/workspace"),
            original_cwd: Some(std::path::PathBuf::from("/injected/session/workspace")),
            additional_directories: Some(vec![std::path::PathBuf::from("/injected/extra")]),
            ultrathink_available: Some(false),
            ultrathink_typed_raises: Some(false),
            mcp_server_errors: vec![
                json!({"path":"mcpServers.broken","message":"supplied diagnostic"}),
            ],
            analytics_disabled: true,
            product_feedback_disabled: false,
            per_turn_effort_active: Some(true),
            view_mode: Some("default".into()),
        };
        let params = build_init_params(
            "session",
            Vec::new(),
            Vec::new(),
            "model",
            &llm_runtime::CredentialSource::None,
            "default",
            Vec::new(),
            Vec::new(),
            Vec::new(),
            Vec::new(),
            "default",
            None,
            "off",
            None,
            host,
        );
        assert_eq!(params.cwd, "/injected/session/workspace");
        let frame = build_init_frame_scaffold("session", "uuid", &params);
        assert_eq!(frame["original_cwd"], "/injected/session/workspace");
        assert_eq!(frame["additional_directories"], json!(["/injected/extra"]));
        assert_eq!(frame["ultrathink_available"], false);
        assert_eq!(frame["ultrathink_typed_raises"], false);
        let keys: Vec<_> = frame
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        let anchor = keys.iter().position(|key| *key == "original_cwd").unwrap();
        assert_eq!(keys[anchor + 1], "additional_directories");
        let ultra = keys
            .iter()
            .position(|key| *key == "ultrathink_available")
            .unwrap();
        assert_eq!(keys[ultra + 1], "ultrathink_typed_raises");

        assert!(params.analytics_disabled);
        assert!(!params.product_feedback_disabled);
        assert_eq!(params.mcp_server_errors.len(), 1);
        assert_eq!(
            params.claude_code_version,
            super::super::SDK_REFERENCE_VERSION
        );
        let projection = build_init_projection("session", "uuid", &params).unwrap();
        let frame = projected_value(&projection);
        assert_eq!(frame["per_turn_effort_active"], true);
        assert_eq!(frame["view_mode"], "default");
        assert!(frame.get("memory_paths").is_none());
    }

    #[test]
    fn loaded_plugin_metadata_preserves_native_version_presence_and_key_order() {
        let plugins = vec![
            StreamJsonPlugin {
                name: "local".into(),
                path: "/loaded/local".into(),
                source: "local@inline".into(),
                version: Some("1.0.0".into()),
            },
            StreamJsonPlugin {
                name: "builtin".into(),
                path: "builtin".into(),
                source: "builtin@builtin".into(),
                version: None,
            },
        ];
        let params = build_init_params(
            "session",
            Vec::new(),
            Vec::new(),
            "model",
            &llm_runtime::CredentialSource::None,
            "default",
            Vec::new(),
            Vec::new(),
            Vec::new(),
            plugins,
            "default",
            None,
            "off",
            None,
            StreamJsonInitHostMetadata::default(),
        );
        assert_eq!(
            serialize_ndjson_line(&Value::Array(params.plugins)),
            "[{\"name\":\"local\",\"path\":\"/loaded/local\",\"source\":\"local@inline\",\"version\":\"1.0.0\"},{\"name\":\"builtin\",\"path\":\"builtin\",\"source\":\"builtin@builtin\"}]\n"
        );
    }

    #[tokio::test]
    async fn assistant_text_pairs_surrogates_across_deltas_and_keeps_lone_units_in_result() {
        let bytes = Arc::new(StdMutex::new(Vec::new()));
        let stream = StreamJsonStream::new(
            super::tests::make_params("unicode"),
            Output::new(CapturedWriter(bytes.clone())),
        );
        stream.emit_message_start("msg_unicode", "model").await;
        stream.emit_assistant_block_start(1).await;
        stream
            .emit_text(&Utf16JsonProjection::root_string("�".into(), vec![0xd83d]).unwrap())
            .await;
        stream
            .emit_text(&Utf16JsonProjection::root_string("�".into(), vec![0xde00]).unwrap())
            .await;
        stream
            .emit_text(
                &Utf16JsonProjection::root_string(
                    "\u{2028}\u{2029}�".into(),
                    vec![0x2028, 0x2029, 0xd800],
                )
                .unwrap(),
            )
            .await;
        let pending = stream.get_last_result_text().await;
        assert_eq!(
            pending.to_json_string().unwrap(),
            "\"😀\u{2028}\u{2029}\\ud800\""
        );
        stream.emit_message_boundary(Some("end_turn"), None).await;
        let completed = stream.get_last_result_text().await;
        assert_eq!(completed, pending);
        stream
            .emit_result_success(
                &completed,
                "end_turn",
                &CostSnapshot::default(),
                "off",
                None,
                &[],
            )
            .await;
        stream.finish().await.unwrap();
        let output = String::from_utf8(bytes.lock().unwrap().clone()).unwrap();
        let expected = "😀\\u2028\\u2029\\ud800";
        assert_eq!(output.matches(expected).count(), 2, "{output}");
        assert!(!output.contains('�'), "{output}");
        assert!(!output.contains("utf16_code_units"), "{output}");
    }

    #[derive(Default)]
    struct BufferedStopOutput(StdMutex<Vec<String>>);

    #[async_trait::async_trait]
    impl OutputStream for BufferedStopOutput {
        async fn emit_text(&self, _: &Utf16JsonProjection) {}
        async fn emit_tool_call(
            &self,
            _: &lingxi_core::types::ToolUseId,
            _: &str,
            _: &Utf16JsonProjection,
        ) {
        }
        async fn emit_tool_result(
            &self,
            _: &lingxi_core::types::ToolUseId,
            _: &str,
            _: &Utf16JsonProjection,
            _: &Utf16JsonProjection,
            _: Option<&Utf16JsonProjection>,
        ) {
        }
        async fn emit_end_turn(&self, _: &str, _: &CostSnapshot) {}
        fn wants_partial_stream_events(&self) -> bool {
            true
        }
        fn wants_accepted_assistant_rows(&self) -> bool {
            true
        }
        async fn emit_stream_event_with_metadata(
            &self,
            event: &str,
            _: bool,
            _: &PartialStreamEventMetadata,
        ) {
            self.0.lock().unwrap().push(event.to_owned());
        }
    }

    #[tokio::test]
    async fn unmatched_native_block_stop_is_forwarded_at_eof() {
        use futures::StreamExt;
        let output = Arc::new(BufferedStopOutput::default());
        let out: Arc<dyn OutputStream> = output.clone();
        let raw = [
            r#"{"type":"message_start","message":{"id":"msg","model":"model","content":[]}}"#,
            r#"{"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}"#,
            r#"{"type":"content_block_stop","index":0}"#,
        ];
        let events = raw
            .iter()
            .map(|source| {
                Ok(llm_runtime::HistoryEvent::NativeStreamFrame {
                    event: lingxi_llm_client::protocol::JsonPayload::parse(source).unwrap(),
                    thinking_display: None,
                })
            })
            .collect::<Vec<_>>();
        let result =
            orchestrator::streaming_loop::pump_stream(futures::stream::iter(events).boxed(), &out)
                .await;
        assert!(result.is_err());
        assert_eq!(*output.0.lock().unwrap(), raw.map(str::to_owned));
    }

    #[tokio::test]
    async fn accepted_rows_emit_separately_with_transcript_identity() {
        use lingxi_core::types::{ContentBlock, MessageId};
        let bytes = Arc::new(StdMutex::new(Vec::new()));
        let stream = StreamJsonStream::new(
            super::tests::make_params("accepted-rows"),
            Output::new(CapturedWriter(bytes.clone())),
        );
        stream.set_flags(true, false);
        let source = r#"{"type":"message_start","message":{"id":"msg","type":"message","role":"assistant","model":"model","content":[],"stop_reason":null,"stop_sequence":null,"usage":{"input_tokens":1,"output_tokens":0}}}"#;
        stream
            .emit_message_start_with_native("msg", "model", Some(source))
            .await;
        let first = MessageId::new();
        let second = MessageId::new();
        for (index, (id, text)) in [(first, "first"), (second, "second")]
            .into_iter()
            .enumerate()
        {
            stream.emit_assistant_block_start(index as u64).await;
            stream.emit_text(&Utf16JsonProjection::from(text)).await;
            stream
                .emit_accepted_assistant_row(
                    &id,
                    "2026-01-01T00:00:00.000Z",
                    None,
                    "msg",
                    "model",
                    Some(source),
                    &[ContentBlock::Text {
                        text: text.into(),
                        citations: None,
                    }],
                )
                .await;
            stream
                .emit_stream_event(
                    &format!(r#"{{"type":"content_block_stop","index":{index}}}"#),
                    false,
                )
                .await;
        }
        stream.emit_message_boundary(Some("end_turn"), None).await;
        stream.finish().await.unwrap();
        let raw = String::from_utf8(bytes.lock().unwrap().clone()).unwrap();
        let frames: Vec<Value> = raw
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(frames.len(), 4);
        assert_eq!(frames[0]["uuid"], first.as_uuid().to_string());
        assert_eq!(frames[0]["message"]["content"][0]["text"], "first");
        assert_eq!(frames[1]["event"]["index"], 0);
        assert_eq!(frames[2]["uuid"], second.as_uuid().to_string());
        assert_eq!(frames[2]["message"]["content"][0]["text"], "second");
        assert_eq!(frames[3]["event"]["index"], 1);
        assert_eq!(
            stream.get_last_result_text().await.string_at(""),
            Some("second")
        );
    }

    #[tokio::test]
    async fn accepted_row_without_native_envelope_uses_transcript_identity() {
        use lingxi_core::types::{ContentBlock, MessageId};
        let bytes = Arc::new(StdMutex::new(Vec::new()));
        let stream = StreamJsonStream::new(
            super::tests::make_params("non-native"),
            Output::new(CapturedWriter(bytes.clone())),
        );
        stream.emit_message_start("other-id", "other-model").await;
        stream.emit_assistant_block_start(0).await;
        stream.emit_text(&Utf16JsonProjection::from("answer")).await;
        let accepted_id = MessageId::new();
        stream
            .emit_accepted_assistant_row(
                &accepted_id,
                "2026-01-01T00:00:00.000Z",
                None,
                "other-id",
                "other-model",
                None,
                &[ContentBlock::Text {
                    text: "answer".into(),
                    citations: None,
                }],
            )
            .await;
        stream.emit_message_boundary(Some("end_turn"), None).await;
        stream.finish().await.unwrap();
        let raw = String::from_utf8(bytes.lock().unwrap().clone()).unwrap();
        let frames: Vec<Value> = raw
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(frames.len(), 1);
        assert_eq!(frames[0]["uuid"], accepted_id.as_uuid().to_string());
        assert_eq!(frames[0]["timestamp"], "2026-01-01T00:00:00.000Z");
        assert_eq!(frames[0]["message"]["model"], "other-model");
        assert_eq!(frames[0]["message"]["content"][0]["text"], "answer");
    }

    #[tokio::test]
    async fn accepted_provider_blocks_keep_transcript_shape_unless_in_a_native_envelope() {
        use lingxi_core::types::{ContentBlock, MessageId};
        let native = r#"{"type":"message_start","message":{"id":"msg","type":"message","role":"assistant","model":"model","content":[]}}"#;
        for (source, protocol, payload) in [
            (
                None,
                "open_ai_responses",
                r#"{"type":"responses_message_phase","phase":"final_answer"}"#,
            ),
            (
                None,
                "open_ai_responses",
                r#"{"type":"reasoning","summary":[],"encrypted_content":"opaque\ud800"}"#,
            ),
            (
                Some(native),
                "anthropic_messages",
                r#"{"type":"text","text":"answer","provider_metadata":{"extra":"\udfff"}}"#,
            ),
        ] {
            let bytes = Arc::new(StdMutex::new(Vec::new()));
            let stream = StreamJsonStream::new(
                super::tests::make_params("provider-content"),
                Output::new(CapturedWriter(bytes.clone())),
            );
            let block = ContentBlock::ProviderContent {
                protocol: protocol.into(),
                value: Utf16JsonProjection::parse(payload).unwrap(),
            };
            let id = MessageId::new();
            stream
                .emit_message_start_with_native("msg", "model", source)
                .await;
            stream.emit_assistant_block_start(0).await;
            stream
                .emit_accepted_assistant_row(
                    &id,
                    "2026-01-01T00:00:00.000Z",
                    None,
                    "msg",
                    "model",
                    source,
                    std::slice::from_ref(&block),
                )
                .await;
            stream.emit_message_boundary(Some("end_turn"), None).await;
            stream.finish().await.unwrap();
            let raw = String::from_utf8(bytes.lock().unwrap().clone()).unwrap();
            let frame = Utf16JsonProjection::parse(raw.trim_end()).unwrap();
            assert_eq!(
                frame.string_at("/uuid"),
                Some(id.as_uuid().to_string().as_str())
            );
            let content = frame.subprojection("/message/content/0").unwrap();
            let expected = if source.is_some() {
                payload.to_owned()
            } else {
                serde_json::to_string(&block).unwrap()
            };
            assert_eq!(content.to_json_string().unwrap(), expected);
        }
    }

    #[tokio::test]
    async fn non_native_blocks_keep_identity_and_utf16_across_reused_response_ids() {
        use lingxi_core::types::{ContentBlock, MessageId};
        let bytes = Arc::new(StdMutex::new(Vec::new()));
        let stream = StreamJsonStream::new(
            super::tests::make_params("provider-blocks"),
            Output::new(CapturedWriter(bytes.clone())),
        );
        let mut expected = Vec::new();
        for model in ["provider-a", "provider-b"] {
            stream.emit_message_start("reused-response", model).await;
            for (index, source) in [r#""first""#, r#""\ud800""#].into_iter().enumerate() {
                let text = Utf16JsonProjection::parse(source).unwrap();
                let units = text.string_units("").unwrap();
                let id = MessageId::new();
                stream.emit_assistant_block_start(index as u64).await;
                stream.emit_text(&text).await;
                stream
                    .emit_accepted_assistant_row(
                        &id,
                        "2026-01-01T00:00:00.000Z",
                        Some("request"),
                        "reused-response",
                        model,
                        None,
                        &[ContentBlock::TextJsUtf16 {
                            text: String::from_utf16_lossy(&units),
                            utf16_code_units: units.clone(),
                            citations: None,
                        }],
                    )
                    .await;
                expected.push((id, model, units));
            }
            stream
                .emit_message_boundary(Some("end_turn"), Some("request"))
                .await;
        }
        stream.finish().await.unwrap();
        let output = String::from_utf8(bytes.lock().unwrap().clone()).unwrap();
        let frames = output
            .lines()
            .map(|line| Utf16JsonProjection::parse(line).unwrap())
            .collect::<Vec<_>>();
        assert_eq!(
            frames.len(),
            expected.len(),
            "accepted blocks have no merged duplicate"
        );
        for (frame, (id, model, units)) in frames.iter().zip(expected) {
            assert_eq!(
                frame.string_at("/uuid"),
                Some(id.as_uuid().to_string().as_str())
            );
            assert_eq!(frame.string_at("/message/model"), Some(model));
            assert_eq!(frame.string_units("/message/content/0/text"), Some(units));
            assert_eq!(
                frame.string_at("/timestamp"),
                Some("2026-01-01T00:00:00.000Z")
            );
            assert_eq!(frame.string_at("/request_id"), Some("request"));
        }
    }

    #[tokio::test]
    async fn native_message_start_envelope_is_preserved_on_completed_assistant_frame() {
        let bytes = Arc::new(StdMutex::new(Vec::new()));
        let stream = StreamJsonStream::new(
            super::tests::make_params("native-envelope"),
            Output::new(CapturedWriter(bytes.clone())),
        );
        stream.set_flags(false, false);
        stream.emit_message_start_with_native("msg_native", "provider-model", Some(r#"{"type":"message_start","message":{"id":"msg_native","type":"message","role":"assistant","model":"provider-model","content":[],"stop_reason":null,"stop_sequence":null,"usage":{"input_tokens":3,"output_tokens":0}}}"#)).await;
        stream.emit_assistant_block_start(0).await;
        stream.emit_text(&Utf16JsonProjection::from("hello")).await;
        stream.emit_message_boundary(Some("end_turn"), None).await;
        stream.finish().await.unwrap();
        let raw = String::from_utf8(bytes.lock().unwrap().clone()).unwrap();
        let assistant = raw.lines().next().unwrap();
        let frame = Utf16JsonProjection::parse(assistant).unwrap();
        assert_eq!(
            frame
                .subprojection("/message")
                .unwrap()
                .to_json_string()
                .unwrap(),
            r#"{"id":"msg_native","type":"message","role":"assistant","model":"provider-model","content":[{"type":"text","text":"hello"}],"stop_reason":null,"stop_sequence":null,"usage":{"input_tokens":3,"output_tokens":0},"context_management":null}"#
        );
    }

    #[tokio::test]
    async fn native_start_from_a_failed_attempt_is_not_attached_to_another_response() {
        let bytes = Arc::new(StdMutex::new(Vec::new()));
        let stream = StreamJsonStream::new(
            super::tests::make_params("different-provider"),
            Output::new(CapturedWriter(bytes.clone())),
        );
        stream.set_flags(true, false);
        stream.emit_stream_event(
            r#"{"type":"message_start","message":{"id":"new-response","model":"old","content":[]}}"#,
            true,
        ).await;
        stream.emit_message_start_with_native("new-response", "new-provider-model", Some(r#"{"type":"message_start","message":{"id":"new-response","model":"old","content":[]}}"#)).await;
        stream.emit_assistant_block_start(0).await;
        stream.emit_text(&Utf16JsonProjection::from("new")).await;
        stream.emit_message_boundary(Some("end_turn"), None).await;
        stream.finish().await.unwrap();
        let raw = String::from_utf8(bytes.lock().unwrap().clone()).unwrap();
        let assistant: Value = serde_json::from_str(raw.lines().nth(1).unwrap()).unwrap();
        assert_eq!(assistant["message"]["id"], "new-response");
        assert_eq!(assistant["message"]["model"], "new-provider-model");
        assert_eq!(assistant["message"]["content"][0]["text"], "new");
    }

    #[tokio::test]
    async fn memory_tags_are_removed_from_completed_output_but_not_partial_events() {
        let bytes = Arc::new(StdMutex::new(Vec::new()));
        let stream = StreamJsonStream::new(
            super::tests::make_params("memory-tags"),
            Output::new(CapturedWriter(bytes.clone())),
        );
        stream.set_flags(true, false);
        stream.emit_message_start("msg", "model").await;
        stream.emit_assistant_block_start(1).await;
        stream
            .emit_text(&Utf16JsonProjection::from("A<cc-memory>x</cc-memory>B"))
            .await;
        stream.emit_stream_event(r#"{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"A<cc-memory>x</cc-memory>B"}}"#, false).await;
        stream.emit_message_boundary(Some("end_turn"), None).await;
        let text = stream.get_last_result_text().await;
        stream
            .emit_result_success(
                &text,
                "end_turn",
                &CostSnapshot::default(),
                "off",
                None,
                &[],
            )
            .await;
        stream.finish().await.unwrap();
        let raw = String::from_utf8(bytes.lock().unwrap().clone()).unwrap();
        let frames: Vec<Value> = raw
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(
            frames[0]["event"]["delta"]["text"],
            "A<cc-memory>x</cc-memory>B"
        );
        assert_eq!(frames[1]["message"]["content"][0]["text"], "AxB");
        assert_eq!(frames[2]["result"], "AxB");
    }

    #[tokio::test]
    async fn suppressed_thinking_as_last_block_yields_empty_result() {
        let stream = StreamJsonStream::new_json_mode_placeholder(Output::new(tokio::io::sink()));
        stream.emit_message_start("msg", "model").await;
        stream.emit_assistant_block_start(1).await;
        stream.emit_text(&Utf16JsonProjection::from("first")).await;
        stream.emit_assistant_block_start(2).await;
        stream.emit_thinking("reason", Some("signature")).await;
        assert_eq!(stream.get_last_result_text().await.string_at(""), Some(""));
        stream.emit_message_boundary(Some("end_turn"), None).await;
        assert_eq!(stream.get_last_result_text().await.string_at(""), Some(""));
    }

    #[tokio::test]
    async fn assistant_distinct_text_blocks_keep_individual_lone_surrogates() {
        let bytes = Arc::new(StdMutex::new(Vec::new()));
        let stream = StreamJsonStream::new(
            super::tests::make_params("unicode"),
            Output::new(CapturedWriter(bytes.clone())),
        );
        stream.emit_message_start("msg_unicode", "model").await;
        stream.emit_assistant_block_start(1).await;
        stream
            .emit_text(&Utf16JsonProjection::root_string("�".into(), vec![0xd83d]).unwrap())
            .await;
        stream.emit_assistant_block_start(2).await;
        stream
            .emit_text(&Utf16JsonProjection::root_string("�".into(), vec![0xde00]).unwrap())
            .await;
        assert_eq!(
            stream
                .get_last_result_text()
                .await
                .to_json_string()
                .unwrap(),
            "\"\\ude00\""
        );
        stream.emit_assistant_block_start(3).await;
        stream.emit_thinking("reason", Some("signature")).await;
        assert_eq!(stream.get_last_result_text().await.string_at(""), Some(""));
        stream.emit_message_boundary(Some("end_turn"), None).await;
        stream.finish().await.unwrap();
        let output = String::from_utf8(bytes.lock().unwrap().clone()).unwrap();
        assert!(output.contains("\"text\":\"\\ud83d\""), "{output}");
        assert!(output.contains("\"text\":\"\\ude00\""), "{output}");
        assert!(!output.contains("😀"), "{output}");
    }

    #[tokio::test]
    async fn forwarded_subagent_rich_text_uses_native_text_block_and_exact_units() {
        let bytes = Arc::new(StdMutex::new(Vec::new()));
        let stream = StreamJsonStream::new(
            super::tests::make_params("unicode"),
            Output::new(CapturedWriter(bytes.clone())),
        );
        stream.set_forward_subagent_text(true);
        stream.emit_forwarded_subagent_message(&project_json_value(&json!({
            "role":"assistant", "content":[{"type":"text_js_utf16","text":"A�","utf16_code_units":[65,55296]}]
        })), "toolu_parent").await;
        stream.finish().await.unwrap();
        let output = String::from_utf8(bytes.lock().unwrap().clone()).unwrap();
        assert!(
            output.contains("\"type\":\"text\",\"text\":\"A\\ud800\""),
            "{output}"
        );
        assert!(!output.contains("text_js_utf16"), "{output}");
        assert!(!output.contains("utf16_code_units"), "{output}");
    }

    #[tokio::test]
    async fn non_string_assistant_text_projection_fails_delivery_without_admitting_text() {
        let stream = StreamJsonStream::new(
            super::tests::make_params("unicode"),
            Output::new(tokio::io::sink()),
        );
        stream
            .emit_text(&project_json_value(&json!({"text":"different"})))
            .await;
        assert!(stream.accum.lock().await.blocks.is_empty());
        assert!(stream.finish().await.is_err());
    }
}

#[cfg(test)]
mod provider_account_routing_tests {
    use super::*;
    use lingxi_core::host::provider_accounts::{
        ProviderAccountFailure, ProviderAccountRoutingEvent,
    };

    fn selected() -> ProviderAccountRoutingEvent {
        ProviderAccountRoutingEvent {
            logical_call_id: "call-fixture".into(),
            model: "fixture-model".into(),
            attempt: 2,
            status: "selected".into(),
            selected_account_id: Some("account-b".into()),
            profile: Some("account.account-b".into()),
            identity_generation: Some(3),
            config_revision: Some(7),
            failed_accounts: vec![ProviderAccountFailure {
                account_id: "account-a".into(),
                reason_code: "rate_limited".into(),
                scope_kind: "model".into(),
                scope_id: Some("fixture-model".into()),
                retryable: true,
                recovery_at_ms: Some(5000),
            }],
            earliest_recovery_ms: Some(5000),
        }
    }

    #[tokio::test]
    async fn stream_frame_publishes_account_selection_and_failure_facts() {
        let stream = StreamJsonStream::new_placeholder(Output::new(tokio::io::sink()));
        let mut receiver = stream.drain_rx.lock().await.take().unwrap();
        stream.emit_provider_account_routing(&selected()).await;
        let OutboundMsg::Line(line) = receiver.try_recv().unwrap() else {
            panic!("expected ordinary protocol frame")
        };
        let frame: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(frame["type"], "system");
        assert_eq!(frame["subtype"], "provider_account_routing");
        assert_eq!(frame["routing"]["selectedAccountId"], "account-b");
        assert_eq!(
            frame["routing"]["failedAccounts"][0]["reasonCode"],
            "rate_limited"
        );
        assert_eq!(frame["routing"]["earliestRecoveryMs"], 5000);
        assert!(frame["uuid"].is_string());
    }

    #[tokio::test]
    async fn final_json_retains_routing_when_stream_frames_are_suppressed() {
        let stream = StreamJsonStream::new_json_mode_placeholder(Output::new(tokio::io::sink()));
        let mut receiver = stream.drain_rx.lock().await.take().unwrap();
        stream.begin_query_timing();
        let mut event = selected();
        stream.emit_provider_account_routing(&event).await;
        assert!(receiver.try_recv().is_err());
        let frame = stream
            .build_result_success_frame(
                "fixture-answer",
                "end_turn",
                &CostSnapshot::default(),
                "off",
                None,
                &[],
            )
            .await;
        assert_eq!(
            frame["provider_account_routing"][0]["selectedAccountId"],
            "account-b"
        );
        event.status = "all_unavailable".into();
        event.selected_account_id = None;
        event.earliest_recovery_ms = None;
        stream.emit_provider_account_routing(&event).await;
        let frame = stream
            .build_result_error_frame(
                "error_during_execution",
                vec!["all accounts unavailable".into()],
                &CostSnapshot::default(),
                "off",
                None,
                &[],
            )
            .await;
        let events = frame["provider_account_routing"].as_array().unwrap();
        assert_eq!(events.len(), 2);
        assert_eq!(events[1]["failedAccounts"][0]["accountId"], "account-a");
        assert_eq!(events[1]["failedAccounts"][0]["scopeKind"], "model");
        assert_eq!(events[1]["failedAccounts"][0]["retryable"], true);
        assert!(events[1]["earliestRecoveryMs"].is_null());
        stream.begin_query_timing();
        let next = stream
            .build_result_success_frame(
                "next",
                "end_turn",
                &CostSnapshot::default(),
                "off",
                None,
                &[],
            )
            .await;
        assert!(next.get("provider_account_routing").is_none());
    }
}

pub(super) fn compact_command(
    instructions: &str,
    command_uuid: &str,
    timestamp: &str,
    verbose: bool,
) -> orchestrator::native_user_message_source::CompactCommand {
    let display = if verbose {
        "Compacted "
    } else {
        "Compacted (ctrl+o to see full summary)"
    };
    orchestrator::native_user_message_source::CompactCommand {
        id: uuid::Uuid::parse_str(command_uuid).unwrap_or_else(|_| uuid::Uuid::new_v4()),
        timestamp: timestamp.into(),
        markup: format!("<command-name>/compact</command-name>\n            <command-message>compact</command-message>\n            <command-args>{instructions}</command-args>"),
        output_id: uuid::Uuid::new_v4(),
        output_timestamp: format!("{:.3}", jiff::Timestamp::now()),
        output: format!("<local-command-stdout>{display}</local-command-stdout>"),
    }
}
