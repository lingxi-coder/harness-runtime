//! `tool-computer-use` (M8-P11b) — the `computer` tool.
//!
//! Screen capture + mouse/keyboard/clipboard/app automation, routed to
//! `ctx.computer_control` (`Arc<dyn ComputerControl>`). `None` unless a
//! backend is wired — the real macOS backend
//! (`platform-macos-computer-control`) on desktop, or a mobile `UniFFI` impl.
//! Pure-Rust dispatch.
//!
//! Separate model-facing MCP tools share the host's Computer Use and browser
//! adapters. The browser also retains its portable tool for other model routes.
//! Requests use a dedicated `ComputerAccessResolver` even in generic tool bypass
//! modes. The Desktop host's device policy is rechecked before effects, between
//! batch operations and before publishing a new observation. Policy revisions
//! revoke session app and capability grants and invalidate cached frames.

#![forbid(unsafe_code)]
// Dead code kept visible, not swept: this crate had 1 item(s) rustc could
// reach from nothing when the workspace was measured (2026-09-16). The lint
// stays `warn` at the workspace level so a NEW crate still inherits it; this
// allow is scoped here so the count is per crate and repayable by deleting this
// line. This is the category where "named, computed, never wired" hides — some
// of these read like features that were built and never connected. Each wants a
// decision (delete, or wire), not a blanket deletion.
// ⚠️ The count above is ONE macOS, lib-target measurement. It is not a list of
// deletable items — see docs/HANDOFF-dead-code-adjudication-2026-09-17.md,
// which records two near-misses where it said "dead" about live code.
#![allow(dead_code)]

use async_trait::async_trait;
use lingxi_core::types::utf16_json::{JsonValueView, Utf16JsonProjection};
use once_cell::sync::Lazy;
use permission::result::PermissionMetadata;
use permission::{PermissionDecisionReason, PermissionResult};
use serde_json::{json, Value};
use std::sync::Mutex;

use tool_api::context::ToolUseContext;
use tool_api::progress::ToolProgressSender;
use tool_api::tool_trait::{
    DescriptionOptions, PromptOptions, Tool, ToolCallResult, ToolError, ToolStaticContext,
    ValidationError,
};
use tool_api::BuiltinToolContext;

mod access_resolver;
mod app_policy;
mod background_protocol;
mod browser;
mod device_policy;
mod display_protocol;
mod escape_protocol;
mod grant_protocol;
mod key_policy;
mod lock;
#[cfg(all(test, target_os = "macos"))]
mod native_acceptance_tests;
mod permission_model;
mod permission_result;
mod policy_execution;
mod protocol_result;
mod protocol_tools;
mod session_protocol;
mod validate;

pub use access_resolver::{
    AutoGrantResolver, ComputerAccessResolver, DenyAllResolver, TuiBridgeResolver,
};
use permission_model::{AppTier, GrantFlags, SessionState};

/// Tool name byte-lock.
pub const TOOL_NAME: &str = "computer";

/// Cross-session lock-held error string (parity with `wrapper.tsx`
/// `formatLockHeld`). `holder` is truncated to the first 8 chars, matching the
/// upstream `holder.slice(0, 8)`. Not currently called anywhere — the actual
/// lock (see [`lock`]) identifies its holder by PID, not a session id, so
/// there is no live call site for this UI-level "who's holding it" phrasing
/// yet; kept for a future approval-time surface (e.g. `request_access`
/// showing who's active) that does have a session id to report.
#[must_use]
pub fn format_lock_held(holder: &str) -> String {
    let short: String = holder.chars().take(8).collect();
    format!(
        "Computer use is in use by another Claude session ({short}…). Wait for that session to finish or run /exit there."
    )
}

/// Tool-call-time lock message (parity with the binary's `cu_lock_held`
/// code path — distinct from [`format_lock_held`], which is the UI-level
/// approval-time message).
pub const LOCK_HELD_AT_CALL: &str = "Another Claude session is currently using the computer. Wait for the user to acknowledge it is finished (stop button in the Claude window), or find a non-computer-use approach if one is readily apparent.";

/// Exact native reference messages. Runtime progress uses these messages with
/// the product name substituted; foreground registration and turn cleanup live
/// in `escape_protocol`, backed by the macOS global Escape event tap.
pub const NOTIFY_ENTER_ESC: &str = "Claude is using your computer · press Esc to stop";
/// Fallback selected only when the host cannot register the Escape hook.
pub const NOTIFY_ENTER_CTRL_C: &str = "Claude is using your computer · press Ctrl+C to stop";
/// Exit notification paired with foreground registration at turn cleanup.
pub const NOTIFY_EXIT: &str = "Claude is done using your computer";

/// `ComputerTool` — screenshot + mouse/keyboard/clipboard/app automation.
#[derive(Clone)]
pub struct ComputerTool {
    policy_path: Option<std::path::PathBuf>,
    os_permissions_revoked: std::sync::Arc<std::sync::atomic::AtomicBool>,
    ctx: BuiltinToolContext,
    state: std::sync::Arc<Mutex<SessionState>>,
    access_resolver: std::sync::Arc<dyn ComputerAccessResolver>,
    /// Resolved once at construction (not re-read per call) — the directory
    /// the atomic desktop lease locks in. Overridable in tests via
    /// [`Self::with_lock_home`] so they never touch the real
    /// `$HOME/.lingxi` (or a concurrently-running real session's lock).
    lock_home: std::path::PathBuf,
    runtime: std::sync::Arc<Mutex<ExecutionState>>,
    protocol: std::sync::Arc<Mutex<session_protocol::ProtocolState>>,
    protocol_display: std::sync::Arc<Mutex<display_protocol::DisplayProtocolState>>,
    advertise_combined: bool,
    calls_in_flight: std::sync::Arc<std::sync::atomic::AtomicUsize>,
    escape_aborted: std::sync::Arc<std::sync::atomic::AtomicBool>,
    escape_calls: std::sync::Arc<Mutex<escape_protocol::EscapeCalls>>,
    escape_lifecycle: std::sync::Arc<Mutex<()>>,
    escape_generation: std::sync::Arc<std::sync::atomic::AtomicU64>,
}

impl ComputerTool {
    /// Construct from the builtin tool context, denying every
    /// `request_access` call (no live UI to ask — see
    /// [`Self::with_access_resolver`] for the interactive path).
    #[must_use]
    pub fn new(ctx: BuiltinToolContext) -> Self {
        Self::with_access_resolver(ctx, std::sync::Arc::new(DenyAllResolver))
    }

    /// Construct with an explicit `request_access` resolver — the desktop
    /// composition root wires a [`TuiBridgeResolver`] here when a live TUI is
    /// present, matching how `tool_ui::AskUserQuestionTool` takes its
    /// resolver.
    #[must_use]
    pub fn with_access_resolver(
        ctx: BuiltinToolContext,
        access_resolver: std::sync::Arc<dyn ComputerAccessResolver>,
    ) -> Self {
        Self {
            os_permissions_revoked: Default::default(),
            policy_path: std::env::var_os(branding::DESKTOP_COMPUTER_POLICY_ENV)
                .map(std::path::PathBuf::from),
            ctx,
            state: std::sync::Arc::new(Mutex::new(SessionState::default())),
            access_resolver,
            lock_home: lock::lingxi_config_home_dir(),
            runtime: std::sync::Arc::new(Mutex::new(ExecutionState::default())),
            protocol: Default::default(),
            protocol_display: Default::default(),
            advertise_combined: true,
            calls_in_flight: Default::default(),
            escape_aborted: Default::default(),
            escape_calls: Default::default(),
            escape_lifecycle: Default::default(),
            escape_generation: Default::default(),
        }
    }

    #[must_use]
    /// Use the trusted Desktop host device-policy file for live execution checks.
    pub fn with_device_policy_path(mut self, path: std::path::PathBuf) -> Self {
        self.policy_path = Some(path);
        self
    }

    /// Redirect the cross-session lock to `home` instead of the real
    /// `$HOME/.lingxi` — test-only, so the test suite never contends with
    /// (or corrupts) an actual concurrently-running session's lock file.
    #[cfg(test)]
    #[must_use]
    pub(crate) fn with_lock_home(mut self, home: std::path::PathBuf) -> Self {
        self.lock_home = home;
        self
    }
}

/// All actions exposed by the schema. Parity with the upstream tool set
/// (binary-verified: `computer_batch`, `middle_click`, `write_clipboard`,
/// `left_mouse_up`, `list_granted_applications`, `left_click_drag`,
/// `switch_display`, `open_application`, `left_mouse_down`, `hold_key`,
/// `read_clipboard`, `right_click`, `double_click`, `cursor_position`,
/// `left_click`, `triple_click`, `mouse_move`, plus `screenshot`/`zoom`/
/// `type`/`key`/`scroll`/`wait`/`request_access`). `display_size` is a `LingXi`
/// addition (not a standalone upstream tool — upstream folds display size
/// into `screenshot`/`zoom` internally); kept for callers that just want
/// dimensions without a capture.
const ACTIONS: &[&str] = &[
    "mouse_click",
    "key_down",
    "key_up",
    "screenshot",
    "display_size",
    "cursor_position",
    "mouse_move",
    "left_click",
    "right_click",
    "middle_click",
    "double_click",
    "triple_click",
    "left_click_drag",
    "left_mouse_down",
    "left_mouse_up",
    "type",
    "key",
    "hold_key",
    "scroll",
    "wait",
    "zoom",
    "read_clipboard",
    "write_clipboard",
    "open_application",
    "computer_batch",
    "switch_display",
    "list_granted_applications",
    "request_access",
];

/// Actions valid as items inside a `computer_batch` (everything except the
/// meta/session tools — matches the binary's per-batch-item allow-check).
fn allowed_in_batch(action: &str) -> bool {
    !matches!(
        action,
        "computer_batch" | "request_access" | "list_granted_applications" | "switch_display"
    )
}

static INPUT_SCHEMA: Lazy<Utf16JsonProjection> = Lazy::new(|| {
    tool_api::tool_trait::generated_builtin_schema(&json!({
        "type": "object",
        "properties": {
            "action": {
                "type": "string",
                "enum": ACTIONS
            },
            // Anthropic computer-use convention: [x, y] pixel tuple.
            "coordinate": {
                "type": "array",
                "items": { "type": "integer", "minimum": 0 },
                "minItems": 2,
                "maxItems": 2
            },
            // Drag origin for `left_click_drag`.
            "start_coordinate": {
                "type": "array",
                "items": { "type": "integer", "minimum": 0 },
                "minItems": 2,
                "maxItems": 2
            },
            // Zoom region: [x0, y0, x1, y1] (top-left, bottom-right corners —
            // matches the binary's validated shape, NOT a width/height box).
            "region": {
                "type": "array",
                "items": { "type": "integer", "minimum": 0 },
                "minItems": 4,
                "maxItems": 4
            },
            // Scroll direction + tick count. `scroll_direction`/`scroll_amount`
            // are the binary-verified field names; `direction`/`amount` are
            // kept as a legacy fallback so existing callers do not break.
            "scroll_direction": {
                "type": "string",
                "enum": ["up", "down", "left", "right"]
            },
            "scroll_amount": { "type": "integer", "minimum": 0, "maximum": 100 },
            "direction": {
                "type": "string",
                "enum": ["up", "down", "left", "right"]
            },
            "amount": { "type": "integer", "minimum": 0 },
            // Seconds to wait / hold a key.
            // Ceiling matches `validate::duration_secs`'s enforced bound —
            // advertised in the schema so the model isn't told a wider range
            // than what actually gets accepted.
            "duration": { "type": "number", "minimum": 0, "maximum": 300 },
            // Text for `type` / key name for `key`/`hold_key` / clipboard write.
            "text": { "type": "string" },
            // Repeat count for `key` (positive integer, max 100).
            "keys": { "type": "array", "items": {"type":"string"}, "minItems":1, "maxItems":32 },
            "modifiers": { "type":"array", "items":{"type":"string"}, "maxItems":32 },
            "button": {"type":"string", "enum":["left","right","middle","back","forward"]},
            "path": {"type":"array", "items":{"type":"array", "items":{"type":"integer","minimum":0}, "minItems":2,"maxItems":2}, "minItems":2,"maxItems":1000},
            "pixel_delta": {"type":"array", "items":{"type":"integer","minimum":-100000,"maximum":100000}, "minItems":2,"maxItems":2},
            "use_current_cursor": {"type":"boolean"},
            "press_enter": {"type":"boolean"},
            "repeat": { "type": "integer", "minimum": 1, "maximum": 100 },
            // Bundle id or display name for `open_application`.
            "bundle_id": { "type": "string" },
            // `computer_batch`: sequential sub-actions, stop on first error.
            "actions": {
                "type": "array",
                "items": { "type": "object" }
            },
            // `switch_display`: a monitor name from the screenshot note, or
            // "auto" to return to automatic selection.
            "display": { "type": "string" },
            // `request_access`: app display names or bundle ids to grant.
            "apps": {
                "type": "array",
                "items": { "type": "string" }
            },
            // `request_access`: one-sentence explanation shown to the user.
            "reason": { "type": "string" },
            // Access tiers are computed by application category, never by the model.
            // `request_access` grant flags — camelCase matches the binary's
            // own (Anthropic-internal-extension) field names verbatim; every
            // other field above follows the public computer-use snake_case
            // convention. This mixed casing is upstream's, not a LingXi typo.
            "clipboardRead": { "type": "boolean" },
            "clipboardWrite": { "type": "boolean" },
            "systemKeyCombos": { "type": "boolean" },
            // Legacy flat fallbacks (kept so existing callers do not break).
            "x": { "type": "integer", "minimum": 0 },
            "y": { "type": "integer", "minimum": 0 },
            "dx": { "type": "integer" },
            "dy": { "type": "integer" }
        },
        "required": ["action"]
    }))
});

/// One-line dim summary per action, mirroring `toolRendering.tsx`
/// `RESULT_SUMMARY`. Surfaced to the user, so wording is byte-identical.
fn result_summary(action: &str) -> Option<&'static str> {
    Some(match action {
        "screenshot" | "zoom" => "Captured",
        "request_access" => "Access updated",
        "mouse_click" | "left_click" | "right_click" | "middle_click" | "double_click"
        | "triple_click" => "Clicked",
        "type" => "Typed",
        "key" | "key_down" | "left_mouse_down" => "Pressed",
        "hold_key" => "Held",
        "scroll" => "Scrolled",
        "left_click_drag" => "Dragged",
        "left_mouse_up" | "key_up" => "Released",
        "open_application" => "Opened",
        "mouse_move" => "Moved",
        "write_clipboard" => "Written",
        "wait" => "Waited",
        _ => return None,
    })
}

fn map_err(e: &ComputerError) -> ToolError {
    match e {
        ComputerError::PermissionDenied(m) => ToolError::PermissionDenied(m.clone().into()),
        other => ToolError::Internal(other.to_string()),
    }
}

/// A note guiding the model to `switch_display` when more than one display
/// is connected — the schema's only real way to discover monitor names
/// (there's no standalone `list_displays` action exposed to the model).
/// `None` when there's nothing to switch between (0 or 1 display).
fn multi_display_note(
    displays: &[lingxi_core::host::computer_control::DisplayInfo],
) -> Option<String> {
    if displays.len() < 2 {
        return None;
    }
    let names = displays
        .iter()
        .map(|d| {
            if d.is_primary {
                format!("\"{}\" (primary)", d.name)
            } else {
                format!("\"{}\"", d.name)
            }
        })
        .collect::<Vec<_>>()
        .join(", ");
    Some(format!(
        "Multiple displays connected: {names}. Call switch_display with one of these names to target it."
    ))
}

/// Build the `{"type":"image","file":{...}}` result shape for `screenshot`/
/// `zoom` — parity with `tool-file`'s Read-on-image path
/// (`tools/file/src/read.rs`'s `read_image_result`): the real captured
/// pixels ride to the model via `content_blocks`, derived generically from
/// this exact shape by `orchestrator`'s `image_tool_result_blocks`, instead
/// of the metadata-only `{width,height,png_bytes_len}` this used to return —
/// which told the model NOTHING about what was actually on screen, yet
/// didn't stop it from confidently describing a screen it had never
/// actually seen (confirmed via live interactive testing). Downsized/
/// re-encoded through the SAME shared image budget every other tool in this
/// codebase already uses (`tool_api::util::image_budget`), since a raw
/// Retina screenshot (often 3000+ px wide) is well past both Anthropic's
/// image size limit and this crate's own multi-MB context-bloat concern.
// Internal transport only: the MCP display adapter applies its own pinned
// image budget once, to the actual capture pixels. Never exposed as input.
#[derive(Clone, Copy)]
enum CaptureFormat {
    Generic,
    Png,
    Native {
        width: u32,
        height: u32,
        region: Option<[f64; 4]>,
    },
}

fn raw_image_action_result(
    shot: lingxi_core::host::computer_control::Screenshot,
    extra_note: Option<&str>,
) -> Value {
    use base64::Engine;
    let mut data = json!({"type":"image","file":{
        "base64":base64::engine::general_purpose::STANDARD.encode(&shot.png_bytes),
        "type":"image/png", "originalSize":shot.png_bytes.len()
    },"width":shot.width,"height":shot.height});
    if let Some(note) = extra_note {
        data["note"] = json!(note);
    }
    data
}

fn image_action_result(
    shot: lingxi_core::host::computer_control::Screenshot,
    extra_note: Option<&str>,
) -> Result<Value, ToolError> {
    let original_size = u64::try_from(shot.png_bytes.len()).unwrap_or(u64::MAX);
    let processed =
        tool_api::util::image_budget::process_image(shot.png_bytes).map_err(ToolError::Internal)?;
    let mut file = json!({
        "base64": processed.base64,
        "type": processed.media_type,
        "originalSize": original_size,
    });
    let mut notes: Vec<String> = extra_note.map(str::to_string).into_iter().collect();
    if let Some((ow, oh, dw, dh)) = processed.resized {
        file["dimensions"] = json!({
            "originalWidth": ow,
            "originalHeight": oh,
            "displayWidth": dw,
            "displayHeight": dh,
        });
        // Click/scroll/drag coordinates are always in the REAL screen's
        // pixel space (`width`/`height` below) — not the possibly-downscaled
        // space of the image the model is actually looking at. Without this
        // note the model would have no way to know the two differ, and
        // every subsequent coordinate it picks off the image would land in
        // the wrong place.
        let scale = f64::from(ow) / f64::from(dw.max(1));
        notes.push(format!(
            "Image downscaled from {ow}x{oh} to {dw}x{dh} to fit size limits. Mouse/click coordinates must stay in the ORIGINAL {ow}x{oh} space (this result's width/height) — multiply any coordinate read off the displayed image by {scale:.2}."
        ));
    }
    let mut data = json!({
        "type": "image",
        "file": file,
        "width": shot.width,
        "height": shot.height,
    });
    if !notes.is_empty() {
        data["note"] = json!(notes.join(" "));
    }
    Ok(data)
}

/// Read a `[x, y]` tuple under `key`, falling back to the legacy flat `x`/`y`
/// scalars when reading the `"coordinate"` key. Returns `None` if absent.
fn coord(input: &Utf16JsonProjection, key: &str) -> Option<(u32, u32)> {
    validate::require_coord(input, key).ok()
}

fn exact_string(value: JsonValueView<'_>) -> Option<String> {
    String::from_utf16(value.code_units()?).ok()
}

fn exact_string_property(input: &Utf16JsonProjection, key: &str) -> Option<String> {
    exact_string(input.get_property(key)?)
}

/// Translate a `scroll_direction`/`scroll_amount` (or legacy `direction`/
/// `amount`) pair into `(dx, dy)` ticks, validating both fields (bounds on
/// `scroll_amount` matter — an unvalidated value used to flow straight
/// through to the native scroll call with no cap). Falls back to the legacy
/// flat `dx`/`dy` when neither `scroll_direction` nor `direction` is
/// supplied. One tick ≈ `amount` (default 3).
fn scroll_delta(input: &Utf16JsonProjection) -> Result<(i32, i32), ToolError> {
    if let Some(dir) = validate::scroll_direction(input)? {
        let amount = validate::scroll_amount(input)?;
        return Ok(match dir {
            "up" => (0, -amount),
            "down" => (0, amount),
            "left" => (-amount, 0),
            "right" => (amount, 0),
            _ => unreachable!("scroll_direction validated to one of up/down/left/right"),
        });
    }
    #[allow(clippy::cast_possible_truncation)] // scroll delta never exceeds i32
    let dx = signed_delta(input, "dx")?;
    #[allow(clippy::cast_possible_truncation)] // scroll delta never exceeds i32
    let dy = signed_delta(input, "dy")?;
    Ok((dx, dy))
}

#[async_trait]
impl Tool for ComputerTool {
    fn name(&self) -> &str {
        TOOL_NAME
    }
    fn input_schema(&self) -> &Utf16JsonProjection {
        &INPUT_SCHEMA
    }
    fn input_repair_metadata(&self) -> tool_api::tool_trait::ToolInputRepairMetadata {
        use tool_api::tool_trait::{
            ToolInputRepairMetadata, ToolInputRepairSchema, ToolInputSchemaProvenance,
        };

        ToolInputRepairMetadata::Known {
            schema: ToolInputRepairSchema::Advertised,
            schema_provenance: ToolInputSchemaProvenance::GeneratedBuiltin,
            exempt_top_level_keys: None,
        }
    }
    fn is_enabled(&self, _: &ToolStaticContext) -> bool {
        // Gate on backend presence: advertising a tool that can only ever
        // fail (every real action returns "not available on this platform")
        // is worse than not listing it. Upstream gates the whole MCP surface
        // behind a subscription tier + GrowthBook flag (`getChicagoEnabled`)
        // — LingXi has neither concept, so backend-presence is the closest
        // faithful analog: "can this actually do anything."
        self.advertise_combined && self.ctx.computer_control.is_some()
    }
    fn max_result_size_chars(&self) -> usize {
        4096
    }
    fn is_concurrency_safe(&self, _: &Utf16JsonProjection) -> bool {
        false
    }
    fn is_read_only(&self, input: &Utf16JsonProjection) -> bool {
        matches!(
            input
                .get_property("action")
                .and_then(|value| value.as_str()),
            Some(
                "screenshot"
                    | "display_size"
                    | "cursor_position"
                    | "zoom"
                    | "read_clipboard"
                    | "wait"
                    | "list_granted_applications"
            )
        )
    }

    async fn check_permissions(
        &self,
        _input: &Utf16JsonProjection,
        _: &ToolUseContext,
    ) -> PermissionResult {
        // Parity note: claude-code does NOT permission-prompt per action — the
        // `mcp__computer-use__*` tools are pre-added to allowedTools, and the
        // dedicated `request_access` tool handles session-scoped approval via
        // its own bespoke two-panel dialog (app allowlist + grant-flag
        // checkboxes, or a TCC-permission panel). LingXi's `request_access`
        // owns its OWN interactivity the same way — via `self.access_resolver`
        // inside `handle_request_access`, exactly how `AskUserQuestionTool`
        // pauses on its own resolver rather than routing through this generic
        // gate — so this hook always allows; per-app/per-capability
        // enforcement happens inside `call()` against the session's allowlist
        // + grant flags, and `request_access` itself against the resolver's
        // real answer, not here.
        PermissionResult::Allow {
            reason: PermissionDecisionReason::Other {
                reason: "computer tool — OS screen-recording/accessibility prompt gates use".into(),
            },
            updated_input: None,
            update_destination: None,
            metadata: PermissionMetadata::default(),
        }
    }

    async fn description(&self, input: &Utf16JsonProjection, _: &DescriptionOptions) -> String {
        let action = input
            .get_property("action")
            .and_then(|value| value.as_str())
            .unwrap_or("screenshot");
        format!("Computer action: {action}")
    }

    async fn prompt(&self, _: &PromptOptions) -> Utf16JsonProjection {
        "Capture the screen and drive the mouse/keyboard/clipboard/apps.".into()
    }

    async fn validate_input(
        &self,
        input: &Utf16JsonProjection,
        _: &ToolUseContext,
    ) -> Result<(), ValidationError> {
        match input
            .get_property("action")
            .and_then(|value| value.as_str())
        {
            Some(a) if ACTIONS.contains(&a) => self
                .validate_final_input(a, input)
                .map_err(|e| ValidationError(e.model_facing_message())),
            Some(a) => Err(ValidationError(format!("unknown action: {a}").into())),
            None => Err(ValidationError("`action` is required".into())),
        }
    }

    async fn call(
        &self,
        input: Utf16JsonProjection,
        ctx: ToolUseContext,
        progress_tx: ToolProgressSender,
    ) -> Result<ToolCallResult, ToolError> {
        self.call_with_capture_format(input, ctx, progress_tx, CaptureFormat::Generic)
            .await
    }

    fn map_result_text(&self, result: &Utf16JsonProjection) -> Option<Utf16JsonProjection> {
        tool_api::tool_result_media::computer_batch_model_text(result)
    }
    fn native_computer_capabilities(
        &self,
    ) -> Option<lingxi_llm_client::protocol::computer::ComputerCapabilities> {
        self.native_capabilities()
    }
    fn lower_computer_operation(
        &self,
        operation: &lingxi_llm_client::protocol::computer::ComputerOperation,
        frame: &lingxi_llm_client::protocol::computer::ComputerFrame,
    ) -> Result<Value, ToolError> {
        self.lower_native(operation, frame)
    }
    async fn native_computer_frame(
        &self,
        ctx: &ToolUseContext,
    ) -> Result<Option<lingxi_llm_client::protocol::computer::ComputerFrame>, ToolError> {
        self.ready_frame(ctx).await
    }
    async fn invalidate_computer_observation(&self, ctx: &ToolUseContext) -> Result<(), ToolError> {
        self.invalidate_frame(ctx).await;
        Ok(())
    }
    async fn computer_model_output(
        &self,
        ctx: &ToolUseContext,
        content: &Utf16JsonProjection,
        blocks: Option<&[Utf16JsonProjection]>,
    ) -> Result<(), ToolError> {
        self.apply_model_observation(ctx, content, blocks).await
    }
    async fn begin_computer_sequence(&self, ctx: &ToolUseContext) -> Result<(), ToolError> {
        self.sync_policy(ctx).await?;
        let _call = self.acquire_call("screenshot", ctx).await?;
        let generation = self.desktop_generation()?;
        let mut runtime = self
            .runtime
            .lock()
            .map_err(|_| ToolError::Internal("computer state poisoned".into()))?;
        runtime.sequence_generation = Some(generation);
        runtime.sequence = true;
        Ok(())
    }
    async fn end_computer_sequence(&self, ctx: &ToolUseContext) -> Result<(), ToolError> {
        let owner = Self::owner(ctx).await;
        let mut runtime = self
            .runtime
            .lock()
            .map_err(|_| ToolError::Internal("computer state poisoned".into()))?;
        if runtime.owner.as_ref() == Some(&owner) {
            runtime.sequence = false;
            runtime.sequence_generation = None;
            if runtime.sequence_dirty {
                runtime.frames.remove(&owner);
                runtime.pending_observations.remove(&owner);
                runtime
                    .snapshots
                    .retain(|_, snapshot| snapshot.owner != owner);
            }
            runtime.sequence_dirty = false;
            let current = runtime
                .frames
                .values()
                .map(|frame| frame.frame.geometry_version.clone())
                .collect::<std::collections::HashSet<_>>();
            runtime
                .snapshots
                .retain(|version, _| current.contains(version));
            if runtime.held_keys.is_empty()
                && !runtime.held_mouse
                && !runtime.active
                && !runtime.backend_inputs_dirty
                && !runtime.backend_mouse_dirty
                && !runtime.observation_invalidation_pending
            {
                runtime.lease = None;
                runtime.owner = None;
            }
        }
        Ok(())
    }
    async fn cleanup_computer_inputs(&self, ctx: &ToolUseContext) -> Result<(), ToolError> {
        // Best-effort restoration of this owner's saved clipboard is cleanup,
        // including cancellation/revocation, not a new model clipboard request.
        let clipboard_result = self.restore_protocol_clipboard(ctx).await;
        let escape_result = self.stop_escape_registration(ctx).await;
        let sequence_result = self.end_computer_sequence(ctx).await;
        let cleanup_result = self.release_owned_inputs(ctx).await;
        let owner = Self::owner(ctx).await;
        let mut protocol = self
            .protocol
            .lock()
            .map_err(|_| ToolError::Internal("computer protocol state poisoned".into()))?;
        protocol.background.clear_owner(&owner);
        protocol.teach_active = false;
        clipboard_result?;
        cleanup_result?;
        sequence_result?;
        escape_result?;
        Ok(())
    }
}

impl ComputerTool {
    /// Resolve a caller-supplied app identifier (a display name, e.g. what
    /// the model reads off a screenshot, OR an already-correct bundle id) to
    /// the OS-canonical bundle id `enforce_tier` will actually look up against
    /// `frontmost_app()`. Without this, granting "Slack" via `request_access`
    /// and then having Slack become frontmost (reported as bundle id
    /// `com.tinyspeck.slackmacgap`) would silently fail every tier check —
    /// the allowlist key and the lookup key would just never match. Mirrors
    /// the same exact-id-then-case-insensitive-name resolution the macOS
    /// backend's own `open_application` already does internally. Falls back
    /// to the identifier as given when there's no backend to resolve against,
    /// or when nothing in the installed-apps list matches (a still-plausible
    /// bundle id the enumeration didn't happen to cover).
    async fn resolve_app_identifier(&self, name: &str) -> String {
        let Some(cc) = self.ctx.computer_control.as_ref() else {
            return name.to_string();
        };
        let Ok(installed) = cc.list_installed_apps().await else {
            return name.to_string();
        };
        installed
            .iter()
            .find(|a| a.bundle_id == name)
            .or_else(|| {
                installed
                    .iter()
                    .find(|a| a.display_name.eq_ignore_ascii_case(name))
            })
            .map_or_else(|| name.to_string(), |a| a.bundle_id.clone())
    }

    async fn handle_request_access(
        &self,
        input: &Utf16JsonProjection,
        ctx: &ToolUseContext,
    ) -> Result<ToolCallResult, ToolError> {
        let revision = self.sync_policy(ctx).await?;
        let apps = input.get_property("apps").ok_or_else(|| {
            ToolError::InvalidInput("\"apps\" must be an array of strings.".into())
        })?;
        let len = apps.array_len().ok_or_else(|| {
            ToolError::InvalidInput("\"apps\" must be an array of strings.".into())
        })?;
        let raw_apps = (0..len)
            .map(|index| {
                apps.get_index(index).and_then(exact_string).ok_or_else(|| {
                    ToolError::InvalidInput("\"apps\" must be an array of strings.".into())
                })
            })
            .collect::<Result<Vec<_>, _>>()?;
        let reason = input
            .get_property("reason")
            .and_then(exact_string)
            .ok_or_else(|| ToolError::InvalidInput("reason is required".into()))?;
        let prompted_os_permissions = match self.ctx.computer_control.as_ref() {
            Some(cc) => cc.check_os_permissions().await,
            None => None,
        };
        // Explicit setup uses the OS grant result, independently of live AX
        // target availability. Effects still require read_os_permissions.
        let setup_permissions = match prompted_os_permissions {
            Some(state) => Some(state),
            None => self.read_os_permissions(ctx).await?,
        };
        let tcc_state = setup_permissions.and_then(|(acc, rec)| {
            (!acc || !rec).then_some(permission::computer_access::TccState {
                accessibility: acc,
                screen_recording: rec,
            })
        });
        self.check_cancel(ctx)?;
        self.check_policy_revision(revision.as_deref())?;
        if let Some(tcc_state) = tcc_state {
            self.revoke_os_permissions(ctx).await?;
            let request = permission::computer_access::ComputerAccessRequest {
                reason,
                apps: vec![],
                tier: AppTier::Full.to_bridge(),
                clipboard_read: false,
                clipboard_write: false,
                system_key_combos: false,
                tcc_state: Some(tcc_state),
                interaction: None,
            };
            self.check_cancel(ctx)?;
            if let Some(cancel) = &ctx.cancel {
                tokio::select! { biased; () = cancel.cancelled() => return Err(ToolError::Aborted), _ = self.access_resolver.resolve(request) => {} }
            } else {
                self.access_resolver.resolve(request).await;
            }
            self.check_cancel(ctx)?;
            self.check_policy_revision(revision.as_deref())?;
            let prompted = if let Some(cc) = &self.ctx.computer_control {
                cc.check_os_permissions().await
            } else {
                None
            };
            let permissions = match prompted {
                Some(state) => Some(state),
                None => self.read_os_permissions(ctx).await?,
            }
            .unwrap_or((false, false));
            self.check_cancel(ctx)?;
            self.check_policy_revision(revision.as_deref())?;
            return Ok(permission_result::tcc_setup_result(permissions));
        }
        let installed = if let Some(cc) = &self.ctx.computer_control {
            cc.list_installed_apps().await.unwrap_or_default()
        } else {
            vec![]
        };
        let policy = self.policy_snapshot()?;
        let mut candidates = Vec::new();
        let mut denied = Vec::new();
        for name in raw_apps {
            let app = installed.iter().find(|a| a.bundle_id == name).or_else(|| {
                installed
                    .iter()
                    .find(|a| a.display_name.eq_ignore_ascii_case(&name))
            });
            let (id, display_name) = app.map_or((name.clone(), name), |a| {
                (a.bundle_id.clone(), a.display_name.clone())
            });
            if app_policy::blocked(Some(&id), &display_name)
                || policy
                    .as_ref()
                    .is_some_and(|(_, p)| p.denies(&id, &display_name))
            {
                denied.push(id);
            } else if !candidates.iter().any(|(existing, _)| existing == &id) {
                let tier = app_policy::maximum_tier(Some(&id), &display_name);
                candidates.push((id, tier));
            }
        }
        let requested_flags = GrantFlags {
            clipboard_read: input
                .get_property("clipboardRead")
                .and_then(|v| v.as_bool())
                == Some(true),
            clipboard_write: input
                .get_property("clipboardWrite")
                .and_then(|v| v.as_bool())
                == Some(true),
            system_key_combos: input
                .get_property("systemKeyCombos")
                .and_then(|v| v.as_bool())
                == Some(true),
        };
        let (missing, previous_flags) = {
            let state = self
                .state
                .lock()
                .map_err(|_| ToolError::Internal("computer state poisoned".into()))?;
            (
                candidates
                    .iter()
                    .filter(|(id, _)| state.tier_for(id).is_none())
                    .cloned()
                    .collect::<Vec<_>>(),
                state.grant_flags,
            )
        };
        let flags = GrantFlags {
            clipboard_read: requested_flags.clipboard_read && !previous_flags.clipboard_read,
            clipboard_write: requested_flags.clipboard_write && !previous_flags.clipboard_write,
            system_key_combos: requested_flags.system_key_combos
                && !previous_flags.system_key_combos,
        };
        let request = permission::computer_access::ComputerAccessRequest {
            reason,
            apps: missing
                .iter()
                .map(|(label, _)| permission::computer_access::RequestedApp {
                    label: label.clone(),
                })
                .collect(),
            tier: missing
                .iter()
                .map(|(_, tier)| *tier)
                .max()
                .unwrap_or(AppTier::Read)
                .to_bridge(),
            clipboard_read: flags.clipboard_read,
            clipboard_write: flags.clipboard_write,
            system_key_combos: flags.system_key_combos,
            tcc_state: None,
            interaction: None,
        };
        self.check_cancel(ctx)?;
        let response = if missing.is_empty()
            && !flags.clipboard_read
            && !flags.clipboard_write
            && !flags.system_key_combos
        {
            permission::computer_access::ComputerAccessResponse::default()
        } else if let Some(cancel) = &ctx.cancel {
            tokio::select! { biased; () = cancel.cancelled() => return Err(ToolError::Aborted), response = self.access_resolver.resolve(request) => response }
        } else {
            self.access_resolver.resolve(request).await
        };
        self.check_cancel(ctx)?;
        self.check_policy_revision(revision.as_deref())?;
        self.check_current_os_permissions(ctx).await?;
        self.check_cancel(ctx)?;
        self.check_policy_revision(revision.as_deref())?;
        let mut state = self
            .state
            .lock()
            .map_err(|_| ToolError::Internal("computer state poisoned".into()))?;
        for (id, tier) in &missing {
            if response.granted_apps.contains(id) {
                state.grant_app(id.clone(), *tier);
            }
        }
        state.merge_grant_flags(GrantFlags {
            clipboard_read: flags.clipboard_read && response.clipboard_read,
            clipboard_write: flags.clipboard_write && response.clipboard_write,
            system_key_combos: flags.system_key_combos && response.system_key_combos,
        });
        let granted = candidates
            .iter()
            .filter(|(id, _)| state.tier_for(id).is_some())
            .map(|(id, _)| id.clone())
            .collect::<Vec<_>>();
        if !granted.is_empty() {
            self.os_permissions_revoked
                .store(false, std::sync::atomic::Ordering::SeqCst);
        }
        denied.extend(
            candidates
                .iter()
                .filter(|(id, _)| !granted.contains(id))
                .map(|(id, _)| id.clone()),
        );
        let grant_flags = json!({"clipboardRead":state.grant_flags.clipboard_read,"clipboardWrite":state.grant_flags.clipboard_write,"systemKeyCombos":state.grant_flags.system_key_combos});
        Ok(finish(
            json!({ "granted":granted, "denied":denied, "grant_flags":grant_flags }),
            "request_access",
        ))
    }

    fn handle_list_granted(&self) -> ToolCallResult {
        let state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let apps: Vec<Value> = state
            .allowed_apps
            .iter()
            .map(|a| json!({ "name": a.bundle_id, "tier": a.tier.as_str() }))
            .collect();
        let data = json!({
            "apps": apps,
            "clipboardRead": state.grant_flags.clipboard_read,
            "clipboardWrite": state.grant_flags.clipboard_write,
            "systemKeyCombos": state.grant_flags.system_key_combos,
        });
        finish(data, "list_granted_applications")
    }

    async fn handle_switch_display(
        &self,
        input: &Utf16JsonProjection,
    ) -> Result<ToolCallResult, ToolError> {
        let display = exact_string_property(input, "display")
            .ok_or_else(|| ToolError::InvalidInput("display is required".into()))?;

        if display.eq_ignore_ascii_case("auto") {
            // Best-effort: sync the backend's own pin back to automatic
            // selection too (a prior named switch_display may have pinned
            // it there). `Unsupported` means the backend has no such
            // concept at all (single-display / mobile) — nothing to reset,
            // not a failure. Any other error is real and surfaces.
            if let Some(cc) = self.ctx.computer_control.as_ref() {
                if let Err(e) = cc.select_display(None).await {
                    if !matches!(e, ComputerError::Unsupported(_)) {
                        return Err(map_err(&e));
                    }
                }
            }
            let mut state = self
                .state
                .lock()
                .map_err(|_| ToolError::Internal("computer-use session state poisoned".into()))?;
            state.clear_display_pin();
            drop(state);
            return Ok(finish(
                json!({ "ok": true, "note": "Returned to automatic monitor selection. Call screenshot to continue." }),
                "switch_display",
            ));
        }

        // Resolving a name to a display id needs a live backend; without one
        // there is nothing to switch between (`feature_unavailable` in the
        // binary's own wording for this exact case).
        let Some(cc) = self.ctx.computer_control.as_ref() else {
            return Err(ToolError::Internal(
                "Display switching is not available in this session.".into(),
            ));
        };
        let displays = cc.list_displays().await.map_err(|e| map_err(&e))?;
        let Some(matched) = displays
            .iter()
            .find(|d| d.name.eq_ignore_ascii_case(&display))
        else {
            let available = if displays.is_empty() {
                "none detected".to_string()
            } else {
                displays
                    .iter()
                    .map(|d| format!("\"{}\"", d.name))
                    .collect::<Vec<_>>()
                    .join(", ")
            };
            return Err(ToolError::InvalidInput(
                format!("No display named \"{display}\". Available: {available}.").into(),
            ));
        };
        let id = matched.id;
        let resolved_name = matched.name.clone();
        cc.select_display(Some(id)).await.map_err(|e| map_err(&e))?;

        let mut state = self
            .state
            .lock()
            .map_err(|_| ToolError::Internal("computer-use session state poisoned".into()))?;
        state.pin_display(id, &resolved_name);
        drop(state);
        Ok(finish(
            json!({ "ok": true, "note": format!("Switched to monitor \"{resolved_name}\". Call screenshot to see it.") }),
            "switch_display",
        ))
    }

    async fn handle_batch(
        &self,
        input: &Utf16JsonProjection,
        ctx: &ToolUseContext,
        progress_tx: &ToolProgressSender,
    ) -> Result<ToolCallResult, ToolError> {
        let count = input
            .array_len("/actions")
            .ok_or_else(|| ToolError::InvalidInput("actions must be a non-empty array".into()))?;
        if count == 0 {
            return Err(ToolError::InvalidInput(
                "actions must be a non-empty array".into(),
            ));
        }
        let mut results = Vec::with_capacity(count);
        for i in 0..count {
            let item_pointer = format!("/actions/{i}");
            let item = input.subprojection(&item_pointer).map_err(|_| {
                ToolError::InvalidInput(format!("actions[{i}] must be an object").into())
            })?;
            if item
                .at_pointer("")
                .and_then(|value| value.object_entries())
                .is_none()
            {
                return Err(ToolError::InvalidInput(
                    format!("actions[{i}] must be an object").into(),
                ));
            }
            let Some(sub_action) = item.get_property("action").and_then(|value| value.as_str())
            else {
                return Err(ToolError::InvalidInput(
                    format!("actions[{i}].action must be a string").into(),
                ));
            };
            if !allowed_in_batch(sub_action) || !ACTIONS.contains(&sub_action) {
                return Err(ToolError::InvalidInput(
                    format!("actions[{i}].action=\"{sub_action}\" is not allowed in a batch")
                        .into(),
                ));
            }
            let _ = (ctx, progress_tx); // batch sub-actions don't emit per-item progress yet
            match self
                .execute_one(sub_action, &item, ctx, CaptureFormat::Generic)
                .await
            {
                Ok(data) => results.push(json!({ "action": sub_action, "result": data })),
                Err(e) => {
                    self.invalidate_frame(ctx).await;
                    self.release_owned_inputs(ctx).await?;
                    return Ok(batch_failure_result(
                        sub_action,
                        results.len(),
                        &results,
                        e.model_facing_message(),
                    ));
                }
            }
        }
        Ok(finish(
            json!({ "stepsCompleted": results.len(), "results": results }),
            "computer_batch",
        ))
    }

    /// Enforce the frontmost-app tier gate for actions that touch the screen.
    /// Read-only/meta actions, and anything called with NO live backend at
    /// all, are waved through — there's nothing to compare against, matching
    /// `check_permissions`'s "OS prompt gates use" stance for a backend-less
    /// session. Once a backend IS present, everything else fails CLOSED: an
    /// empty allowlist, an unresolvable frontmost app, and an ungranted or
    /// under-tiered app are all denied, not silently allowed — a transient
    /// "can't tell what's frontmost" is not the same as "nothing to check".
    async fn enforce_tier(
        &self,
        action: &str,
    ) -> Result<Option<lingxi_core::host::computer_control::AppInfo>, ToolError> {
        let required = match action {
            "right_click" | "middle_click" | "mouse_click" | "type" | "key" | "hold_key"
            | "key_down" | "key_up" => Some(AppTier::Full),
            "mouse_move" | "left_click" | "double_click" | "triple_click" | "scroll"
            | "left_click_drag" | "left_mouse_down" | "left_mouse_up" | "cursor_position" => {
                Some(AppTier::Click)
            }
            _ => None,
        };
        let Some(required) = required else {
            return Ok(None);
        };
        let Some(cc) = self.ctx.computer_control.as_ref() else {
            return Ok(None);
        };
        {
            // Scoped so the guard drops before the `.await` below — held
            // across an await point, a `std::sync::MutexGuard` makes the
            // whole future `!Send`, which `async_trait` requires.
            let state = self
                .state
                .lock()
                .map_err(|_| ToolError::Internal("computer-use session state poisoned".into()))?;
            if state.allowed_apps.is_empty() {
                // Nothing granted yet at all — matches the binary's
                // "No applications are granted for this session. Call
                // request_access first." (allowlist_empty).
                return Err(ToolError::PermissionDenied(
                    "No applications are granted for this session. Call request_access first."
                        .into(),
                ));
            }
        }
        // A live backend that can't currently name the frontmost app
        // (transient OS state, or a process with no bundle id) is "unknown",
        // not "nothing to check" — fail closed rather than silently letting
        // an ungranted app through this window.
        let Ok(Some(front)) = cc.frontmost_app().await else {
            return Err(ToolError::PermissionDenied(
                "Could not determine the frontmost application. Take a fresh screenshot and try again.".into(),
            ));
        };
        let state = self
            .state
            .lock()
            .map_err(|_| ToolError::Internal("computer-use session state poisoned".into()))?;
        match state.tier_for(&front.bundle_id) {
            None => Err(ToolError::PermissionDenied(format!(
                "\"{}\" is not in the allowed applications. Call request_access to add it.",
                front.display_name
            ).into())),
            Some(tier) if tier < required => Err(ToolError::PermissionDenied(format!(
                "\"{}\" is granted at tier \"{}\"; this action requires tier \"{}\". Call request_access to upgrade it.",
                front.display_name,
                tier.as_str(),
                required.as_str()
            ).into())),
            Some(_) => Ok(Some(front)),
        }
    }

    /// Dispatch one action to the `ComputerControl` seam (or handle it
    /// locally for actions with no host capability, like `wait`). Shared by
    /// the top-level `call()` and `computer_batch`'s sequential loop.
    // One match arm per action, mirroring the flat action-enum schema above —
    // splitting it up would just scatter the dispatch table across more
    // indirection without shrinking it.
    #[allow(clippy::too_many_lines)]
    async fn call_with_capture_format(
        &self,
        input: Utf16JsonProjection,
        ctx: ToolUseContext,
        progress_tx: ToolProgressSender,
        capture_format: CaptureFormat,
    ) -> Result<ToolCallResult, ToolError> {
        let _flight = escape_protocol::CallFlight::begin(
            &self.calls_in_flight,
            &self.escape_calls,
            Self::owner(&ctx).await,
            ctx.cancel.clone(),
        );
        let action = input
            .get_property("action")
            .and_then(|value| value.as_str())
            .ok_or_else(|| ToolError::InvalidInput("`action` is required".into()))?
            .to_string();

        if let Err(error) = self.check_cancel(&ctx) {
            self.invalidate_frame(&ctx).await;
            self.release_owned_inputs(&ctx).await?;
            return Err(error);
        }
        self.validate_final_input(&action, &input)?;
        if let Err(error) = self.sync_policy(&ctx).await {
            self.invalidate_frame(&ctx).await;
            self.release_owned_inputs(&ctx).await?;
            return Err(error);
        }
        if !matches!(
            action.as_str(),
            "request_access" | "key_up" | "left_mouse_up"
        ) {
            self.check_live_os_permissions(&ctx).await?;
        }
        let dirty = {
            let runtime = self
                .runtime
                .lock()
                .map_err(|_| ToolError::Internal("computer state poisoned".into()))?;
            runtime.backend_inputs_dirty
                || runtime.backend_mouse_dirty
                || runtime.observation_invalidation_pending
        };
        if dirty {
            self.release_owned_inputs(&ctx).await?;
        }
        let _lease = self.acquire_call(&action, &ctx).await?;
        if _lease.is_some() {
            self.ensure_escape_registration(&ctx, &progress_tx).await?;
        }
        if action != "screenshot" {
            let owner = Self::owner(&ctx).await;
            self.runtime
                .lock()
                .map_err(|_| ToolError::Internal("computer state poisoned".into()))?
                .pending_observations
                .remove(&owner);
        }
        self.check_cancel(&ctx)?;

        let result = match action.as_str() {
            "request_access" => self.handle_request_access(&input, &ctx).await,
            "list_granted_applications" => Ok(self.handle_list_granted()),
            "switch_display" => {
                self.invalidate_frame(&ctx).await;
                self.handle_switch_display(&input).await
            }
            "computer_batch" => self.handle_batch(&input, &ctx, &progress_tx).await,
            _ => self
                .execute_one(&action, &input, &ctx, capture_format)
                .await
                .map(|data| finish(data, &action)),
        };
        if result.is_err()
            || ctx
                .cancel
                .as_ref()
                .is_some_and(|token| token.is_cancelled())
        {
            self.invalidate_frame(&ctx).await;
            self.release_owned_inputs(&ctx).await?;
        }
        if action != "computer_batch" {
            self.check_cancel(&ctx)?;
        }
        result
    }

    async fn execute_one(
        &self,
        action: &str,
        input: &Utf16JsonProjection,
        ctx: &ToolUseContext,
        capture_format: CaptureFormat,
    ) -> Result<Value, ToolError> {
        // `wait` carries no host capability — it only pauses. Handled before
        // the seam check so it succeeds even when no ComputerControl is
        // wired, and before the tier gate since it never touches an app.
        self.check_cancel(ctx)?;
        let revision = self.sync_policy(ctx).await?;
        if !matches!(action, "key_up" | "left_mouse_up") {
            self.check_live_os_permissions(ctx).await?;
        }
        if self.ctx.computer_control.is_some()
            && self
                .state
                .lock()
                .map_err(|_| ToolError::Internal("computer state poisoned".into()))?
                .allowed_apps
                .is_empty()
        {
            return Err(ToolError::PermissionDenied(
                "No applications are granted for this session. Call request_access first.".into(),
            ));
        }
        if let Some(backend) = &self.ctx.computer_control {
            if backend
                .screen_locked()
                .await
                .map_err(|error| map_err(&error))?
            {
                return Err(ToolError::PermissionDenied(
                    "The screen is locked. Unlock it before using display-scope computer tools."
                        .into(),
                ));
            }
        }
        let pinned_input = self.pin_pointer_input(action, input).await?;
        let input = pinned_input.as_ref().unwrap_or(input);
        if action == "wait" {
            let secs = validate::wait_duration(input)?;
            self.wait_cancellable(secs, ctx).await?;
            self.check_policy_revision(revision.as_deref())?;
            return Ok(json!({ "ok":true,"waited_seconds":secs }));
        }

        let modifiers = extensions::keys(input, "modifiers")?;
        let has_held_keys = !self
            .runtime
            .lock()
            .map_err(|_| ToolError::Internal("computer state poisoned".into()))?
            .held_keys
            .is_empty();
        let tier_action = if action == "mouse_click"
            && input.string_at("/button") == Some("left")
            && !has_held_keys
        {
            "left_click"
        } else {
            action
        };
        let required_action = if !modifiers.is_empty()
            || has_held_keys
                && matches!(
                    action,
                    "mouse_move"
                        | "left_click"
                        | "double_click"
                        | "triple_click"
                        | "scroll"
                        | "left_click_drag"
                        | "left_mouse_down"
                        | "left_mouse_up"
                ) {
            "key"
        } else {
            tier_action
        };
        let checks_target = self
            .ctx
            .computer_control
            .as_ref()
            .is_some_and(|cc| cc.supports_target_application())
            && matches!(
                action,
                "mouse_move"
                    | "mouse_click"
                    | "left_click"
                    | "right_click"
                    | "middle_click"
                    | "double_click"
                    | "triple_click"
                    | "scroll"
                    | "left_click_drag"
                    | "left_mouse_down"
                    | "left_mouse_up"
            );
        let application = if checks_target
            && matches!(
                action,
                "mouse_move"
                    | "mouse_click"
                    | "left_click"
                    | "right_click"
                    | "middle_click"
                    | "double_click"
                    | "triple_click"
                    | "scroll"
                    | "left_click_drag"
                    | "left_mouse_down"
                    | "left_mouse_up"
            ) {
            self.enforce_target(input, required_action, ctx, revision.as_deref())
                .await?
        } else {
            self.enforce_tier(required_action).await?
        };

        let cc = self.ctx.computer_control.as_ref().ok_or_else(|| {
            ToolError::Internal("computer-control not available on this platform".into())
        })?;

        if !modifiers.is_empty() {
            cc.validate_keys(&modifiers)
                .await
                .map_err(|e| map_err(&e))?;
        }
        self.validate_host_parameters(action, input).await?;
        self.enforce_cumulative_shortcuts(&modifiers)?;
        self.validate_geometry(input, ctx).await?;
        let application = if application.is_none() && matches!(action, "screenshot" | "zoom") {
            // Observation attribution is best effort; icon metadata must not
            // prevent or indefinitely delay a successful capture.
            tokio::time::timeout(std::time::Duration::from_millis(200), cc.frontmost_app())
                .await
                .ok()
                .and_then(Result::ok)
                .flatten()
        } else {
            application
        };
        if changes_desktop(action) {
            self.mark_input_changed(ctx).await?;
        }
        self.check_policy_revision(revision.as_deref())?;
        if checks_target {
            self.enforce_target(input, required_action, ctx, revision.as_deref())
                .await?;
        } else {
            self.enforce_tier(required_action).await?;
        }
        self.check_cancel(ctx)?;
        self.check_policy_revision(revision.as_deref())?;
        if !matches!(action, "key_up" | "left_mouse_up") {
            self.check_live_os_permissions(ctx).await?;
        }
        let added = self
            .press_keys(
                &modifiers,
                action,
                input,
                required_action,
                ctx,
                revision.as_deref(),
            )
            .await?;
        let compound_click = matches!(
            action,
            "mouse_click"
                | "left_click"
                | "right_click"
                | "middle_click"
                | "double_click"
                | "triple_click"
        );
        if compound_click {
            self.runtime
                .lock()
                .map_err(|_| ToolError::Internal("computer state poisoned".into()))?
                .backend_mouse_dirty = true;
        }
        let result: Result<Value, ToolError> = async {
            if checks_target {
                self.enforce_target(input, required_action, ctx, revision.as_deref())
                    .await?;
            } else {
                self.enforce_tier(required_action).await?;
            }
            self.check_cancel(ctx)?;
            self.check_policy_revision(revision.as_deref())?;
            if !matches!(action, "key_up" | "left_mouse_up") {
                self.check_live_os_permissions(ctx).await?;
            }
            let value = self
                .execute_backend(
                    action,
                    input,
                    required_action,
                    ctx,
                    revision.as_deref(),
                    capture_format,
                )
                .await?;
            self.check_policy_revision(revision.as_deref())?;
            if !matches!(action, "key_up" | "left_mouse_up") {
                self.check_live_os_permissions(ctx).await?;
            }
            self.check_cancel(ctx)?;
            self.check_policy_revision(revision.as_deref())?;
            Ok(value)
        }
        .await;
        if compound_click && result.is_ok() {
            self.runtime
                .lock()
                .map_err(|_| ToolError::Internal("computer state poisoned".into()))?
                .backend_mouse_dirty = false;
        }
        let release = self.release_keys(&added).await;
        result.and_then(|mut value| {
            release?;
            // Retain the identity checked for this action. A transcript must
            // never substitute whichever application is frontmost when read.
            if let Some(application) = application {
                value["application"] = json!({
                    "bundle_id": application.bundle_id,
                    "name": application.display_name,
                });
            }
            Ok(value)
        })
    }

    fn require_grant_flag(
        &self,
        get: impl Fn(GrantFlags) -> bool,
        flag_name: &str,
    ) -> Result<(), ToolError> {
        let state = self
            .state
            .lock()
            .map_err(|_| ToolError::Internal("computer-use session state poisoned".into()))?;
        if get(state.grant_flags) {
            Ok(())
        } else {
            Err(ToolError::PermissionDenied(
                format!(
                    "Clipboard {} is not granted. Request `{flag_name}` via request_access.",
                    if flag_name == "clipboardRead" {
                        "read"
                    } else {
                        "write"
                    }
                )
                .into(),
            ))
        }
    }

    /// Clipboard and system shortcuts require independent opt-in grants.
    /// The classifier is checked by the versioned permission oracle.
    fn enforce_system_shortcut_grant(&self, chord: &str) -> Result<(), ToolError> {
        let (read, write) = key_policy::clipboard_flags(chord);
        if read {
            self.require_grant_flag(GrantFlags::clipboard_read_enabled, "clipboardRead")?;
        }
        if write {
            self.require_grant_flag(GrantFlags::clipboard_write_enabled, "clipboardWrite")?;
        }
        if !key_policy::system_shortcut(chord, cfg!(target_os = "macos")) {
            return Ok(());
        }
        let state = self
            .state
            .lock()
            .map_err(|_| ToolError::Internal("computer-use session state poisoned".into()))?;
        if state.grant_flags.system_key_combos {
            Ok(())
        } else {
            Err(ToolError::PermissionDenied(format!(
                "\"{chord}\" is a system-level shortcut. Request the `systemKeyCombos` grant via request_access to use it."
            ).into()))
        }
    }

    /// Enforce the cross-session computer lock (parity with the binary's
    /// `cu_lock_held` gate). Exempts the two purely session-local
    /// bookkeeping actions (`request_access`, `list_granted_applications`) —
    /// neither touches the shared physical machine, so two sessions doing
    /// their OWN permission bookkeeping concurrently is harmless. Every
    /// other action (including `switch_display` and `computer_batch`, which
    /// dispatch outside [`Self::execute_one`]) claims — or re-claims — the
    /// lock for this process, or fails with [`LOCK_HELD_AT_CALL`] when a
    /// different live process already holds it.
    async fn owner(ctx: &ToolUseContext) -> String {
        let session = if let Some(id) = &ctx.origin_session_id {
            id.to_string()
        } else if let Some(session) = &ctx.session {
            session.lock().await.session_id.to_string()
        } else {
            "legacy".into()
        };
        format!(
            "{}:{}",
            session,
            ctx.agent_id
                .as_ref()
                .map_or_else(|| "main".into(), ToString::to_string)
        )
    }
    async fn acquire_call(
        &self,
        action: &str,
        ctx: &ToolUseContext,
    ) -> Result<Option<CallLease<'_>>, ToolError> {
        if matches!(action, "request_access" | "list_granted_applications") {
            return Ok(None);
        }
        let owner = Self::owner(ctx).await;
        let lock_scope = self
            .ctx
            .computer_control
            .as_ref()
            .and_then(|backend| backend.desktop_lock_scope())
            .unwrap_or_else(|| self.lock_home.clone());
        let mut runtime = self
            .runtime
            .lock()
            .map_err(|_| ToolError::Internal("computer state poisoned".into()))?;
        if runtime.active || runtime.owner.as_ref().is_some_and(|o| o != &owner) {
            return Err(ToolError::PermissionDenied(LOCK_HELD_AT_CALL.into()));
        }
        if matches!(
            lock::check(&lock_scope, std::process::id() as i32),
            lock::Holder::Other { .. }
        ) {
            return Err(ToolError::PermissionDenied(LOCK_HELD_AT_CALL.into()));
        }
        if runtime.lease.is_none() {
            runtime.lease = Some(lock::DesktopLease::acquire(&lock_scope).map_err(|e| {
                if e.kind() == std::io::ErrorKind::WouldBlock {
                    ToolError::PermissionDenied(LOCK_HELD_AT_CALL.into())
                } else {
                    ToolError::Internal(format!("computer desktop lock unavailable: {e}"))
                }
            })?);
        }
        runtime.owner = Some(owner);
        runtime.active = true;
        Ok(Some(CallLease { tool: self }))
    }
    fn check_cancel(&self, ctx: &ToolUseContext) -> Result<(), ToolError> {
        if self
            .escape_aborted
            .load(std::sync::atomic::Ordering::SeqCst)
            || ctx
                .cancel
                .as_ref()
                .is_some_and(|token| token.is_cancelled())
        {
            Err(ToolError::Aborted)
        } else {
            Ok(())
        }
    }
    async fn wait_cancellable(&self, seconds: f64, ctx: &ToolUseContext) -> Result<(), ToolError> {
        self.check_cancel(ctx)?;
        let expected = self
            .state
            .lock()
            .map_err(|_| ToolError::Internal("computer state poisoned".into()))?
            .policy_revision
            .clone();
        let sleep = tokio::time::sleep(std::time::Duration::from_secs_f64(seconds));
        let changed = async {
            loop {
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                self.check_policy_revision(expected.as_deref())?;
                self.check_live_os_permissions(ctx).await?;
            }
        };
        let cancelled = async {
            if let Some(cancel) = &ctx.cancel {
                cancel.cancelled().await;
            } else {
                std::future::pending::<()>().await;
            }
        };
        tokio::select! { biased; ()=cancelled=>Err(ToolError::Aborted), result=changed=>result, ()=sleep=>Ok(()) }
    }
    fn validate_final_input(
        &self,
        action: &str,
        input: &Utf16JsonProjection,
    ) -> Result<(), ToolError> {
        if !ACTIONS.contains(&action) {
            return Err(ToolError::InvalidInput(
                format!("unknown action: {action}").into(),
            ));
        }
        extensions::validate(action, input)?;
        if action == "computer_batch" {
            let len = input
                .array_len("/actions")
                .filter(|len| *len > 0)
                .ok_or_else(|| {
                    ToolError::InvalidInput("actions must be a non-empty array".into())
                })?;
            if len > 1000 {
                return Err(ToolError::InvalidInput(
                    "actions exceeds maximum of 1000".into(),
                ));
            }
            for i in 0..len {
                let item = input.subprojection(&format!("/actions/{i}")).map_err(|_| {
                    ToolError::InvalidInput(format!("actions[{i}] must be an object").into())
                })?;
                if item
                    .at_pointer("")
                    .and_then(|value| value.object_entries())
                    .is_none()
                {
                    return Err(ToolError::InvalidInput(
                        format!("actions[{i}] must be an object").into(),
                    ));
                }
                let sub = item
                    .get_property("action")
                    .and_then(|value| value.as_str())
                    .ok_or_else(|| {
                        ToolError::InvalidInput(
                            format!("actions[{i}].action must be a string").into(),
                        )
                    })?;
                if !allowed_in_batch(sub) {
                    return Err(ToolError::InvalidInput(
                        format!("actions[{i}].action=\"{sub}\" is not allowed in a batch").into(),
                    ));
                }
                self.validate_final_input(sub, &item)?;
            }
        }
        Ok(())
    }

    async fn validate_host_parameters(
        &self,
        action: &str,
        input: &Utf16JsonProjection,
    ) -> Result<(), ToolError> {
        let cc = self
            .ctx
            .computer_control
            .as_ref()
            .ok_or_else(|| ToolError::Internal("computer unavailable".into()))?;
        // Text backends may emit Tab as a physical key while retaining held
        // modifiers. Validate the entire text before publishing any prefix.
        if action == "type" && validate::require_text(input)?.contains('\t') {
            self.enforce_cumulative_shortcuts(&["tab".into()])?;
        }
        if matches!(action, "key" | "hold_key" | "key_down" | "key_up") {
            let keys = if matches!(action, "key" | "hold_key") {
                extensions::keys(input, "keys")?
            } else {
                vec![validate::require_text(input)?]
            };
            // Current backends validate the full key set before posting events.
            // Older partial backends keep their own original key parser.
            if cc.capabilities().held_keys
                || input.get_property("keys").is_some()
                || matches!(action, "key_down" | "key_up")
            {
                cc.validate_keys(&keys).await.map_err(|e| map_err(&e))?;
            }
        }
        if action == "mouse_click"
            && matches!(input.string_at("/button"), Some("back" | "forward"))
            && !cc.capabilities().side_buttons
        {
            return Err(ToolError::InvalidInput(
                "backend does not support side buttons".into(),
            ));
        }
        if input.get_property("pixel_delta").is_some() && !cc.capabilities().pixel_scroll {
            return Err(ToolError::InvalidInput(
                "backend does not support pixel scrolling".into(),
            ));
        }
        let presses_left = matches!(
            action,
            "left_click_drag" | "left_mouse_down" | "left_click" | "double_click" | "triple_click"
        ) || (action == "mouse_click"
            && input.string_at("/button") == Some("left"));
        if presses_left
            && self
                .runtime
                .lock()
                .map_err(|_| ToolError::Internal("computer state poisoned".into()))?
                .held_mouse
        {
            return Err(ToolError::InvalidInput(
                "mouse button already held, call left_mouse_up first".into(),
            ));
        }
        if matches!(
            action,
            "mouse_move"
                | "mouse_click"
                | "left_click"
                | "right_click"
                | "middle_click"
                | "double_click"
                | "triple_click"
                | "left_click_drag"
                | "left_mouse_down"
                | "left_mouse_up"
                | "scroll"
                | "zoom"
        ) {
            let (width, height) = match cc.display_size().await {
                Ok(size) => size,
                Err(ComputerError::Unsupported(_)) => return Ok(()),
                Err(e) => return Err(map_err(&e)),
            };
            let mut points = Vec::new();
            for key in ["coordinate", "start_coordinate"] {
                if let Some(p) = coord(input, key) {
                    points.push(p);
                }
            }
            if let Some(path) = extensions::path(input)? {
                points.extend(path);
            }
            if points.iter().any(|(x, y)| *x >= width || *y >= height) {
                return Err(ToolError::InvalidInput(
                    "coordinate outside selected display".into(),
                ));
            }
            if action == "zoom" {
                let (_, _, x1, y1) = validate::require_region(input)?;
                if x1 > width || y1 > height {
                    return Err(ToolError::InvalidInput(
                        "region outside selected display".into(),
                    ));
                }
            }
        }
        Ok(())
    }

    async fn target_coordinate(
        &self,
        input: &Utf16JsonProjection,
    ) -> Result<(u32, u32), ToolError> {
        if input
            .get_property("use_current_cursor")
            .and_then(|value| value.as_bool())
            == Some(true)
        {
            self.ctx
                .computer_control
                .as_ref()
                .ok_or_else(|| ToolError::Internal("computer unavailable".into()))?
                .cursor_position()
                .await
                .map_err(|e| map_err(&e))
        } else {
            validate::require_coord(input, "coordinate")
        }
    }
    async fn native_filtered_capture(
        &self,
        region: Option<[f64; 4]>,
        width: u32,
        height: u32,
        allowed: &[String],
        ctx: &ToolUseContext,
    ) -> Result<Option<Value>, ToolError> {
        use base64::Engine;
        use lingxi_core::host::computer_control::FilteredCaptureRequest;
        let backend = self
            .ctx
            .computer_control
            .as_ref()
            .ok_or_else(|| ToolError::Internal("computer unavailable".into()))?;
        let Some(geometry) = backend.frame_geometry().await.map_err(|e| map_err(&e))? else {
            return Ok(None);
        };
        let request = FilteredCaptureRequest {
            display_id: geometry.display_id,
            source_rect: region,
            output_width: width,
            output_height: height,
        };
        let Some(capture) = backend
            .capture_filtered_display(&request, allowed)
            .await
            .map_err(|e| map_err(&e))?
        else {
            return Ok(None);
        };
        if capture.geometry != geometry
            || capture.output_width != width
            || capture.output_height != height
            || backend.frame_geometry().await.map_err(|e| map_err(&e))? != Some(geometry)
        {
            return Err(ToolError::PermissionDenied(
                "Display geometry changed during native capture; take a fresh screenshot.".into(),
            ));
        }
        let mut data = json!({"type":"image","file":{"base64":base64::engine::general_purpose::STANDARD.encode(&capture.jpeg_bytes),"type":"image/jpeg","originalSize":capture.jpeg_bytes.len(),"dimensions":{"originalWidth":capture.source_width,"originalHeight":capture.source_height,"displayWidth":width,"displayHeight":height}},"width":capture.source_width,"height":capture.source_height,"native_mcp_encoded":true,"screenshotFiltering":"native"});
        if let Some(region) = region {
            self.invalidate_frame(ctx).await;
            data["capture_region"] = json!(region);
        } else {
            self.record_frame(&mut data, ctx).await?;
        }
        Ok(Some(data))
    }

    async fn execute_backend(
        &self,
        action: &str,
        input: &Utf16JsonProjection,
        required_action: &str,
        ctx: &ToolUseContext,
        revision: Option<&str>,
        capture_format: CaptureFormat,
    ) -> Result<Value, ToolError> {
        let cc = self
            .ctx
            .computer_control
            .as_ref()
            .ok_or_else(|| ToolError::Internal("computer unavailable".into()))?;
        self.guard_effect(action, input, required_action, None, ctx, revision)
            .await?;
        if input
            .get_property("use_current_cursor")
            .and_then(|value| value.as_bool())
            == Some(true)
        {
            match action {
                "mouse_click" | "left_click" | "right_click" | "middle_click" | "double_click"
                | "triple_click" => {
                    let (button, count) = match action {
                        "right_click" => ("right", 1),
                        "middle_click" => ("middle", 1),
                        "double_click" => ("left", 2),
                        "triple_click" => ("left", 3),
                        "mouse_click" => (
                            input
                                .string_at("/button")
                                .ok_or_else(|| ToolError::InvalidInput("button required".into()))?,
                            1,
                        ),
                        _ => ("left", 1),
                    };
                    cc.click_current(button, count)
                        .await
                        .map_err(|e| map_err(&e))?;
                    return Ok(json!({"ok":true}));
                }
                "scroll" => {
                    let pixels = extensions::pixel_delta(input)?;
                    let (dx, dy) = pixels.unwrap_or(scroll_delta(input)?);
                    cc.scroll_current(dx, dy, pixels.is_some())
                        .await
                        .map_err(|e| map_err(&e))?;
                    return Ok(json!({"ok":true}));
                }
                _ => {}
            }
        }
        match action {
            "screenshot" => {
                let allowed = self.allowed_bundle_ids()?;
                if let CaptureFormat::Native { width, height, .. } = capture_format {
                    if let Some(data) = self
                        .native_filtered_capture(None, width, height, &allowed, ctx)
                        .await?
                    {
                        return Ok(data);
                    }
                }
                let s = cc
                    .screenshot_for_apps(&allowed)
                    .await
                    .map_err(|e| map_err(&e))?;
                // Best-effort: a backend that can't enumerate displays (or
                // reports just one) simply gets no note — never fail the
                // screenshot itself over this.
                let note = match cc.list_displays().await {
                    Ok(displays) => multi_display_note(&displays),
                    Err(_) => None,
                };
                let mut data = if !matches!(capture_format, CaptureFormat::Generic) {
                    raw_image_action_result(s, note.as_deref())
                } else {
                    image_action_result(s, note.as_deref())?
                };
                data["screenshotFiltering"] = json!(cc.screenshot_filtering());
                self.record_frame(&mut data, ctx).await?;
                Ok(data)
            }
            "display_size" => {
                let (w, h) = cc.display_size().await.map_err(|e| map_err(&e))?;
                Ok(json!({ "width": w, "height": h }))
            }
            "mouse_move" => {
                let (x, y) = validate::require_coord(input, "coordinate")?;
                cc.mouse_move(x, y).await.map_err(|e| map_err(&e))?;
                Ok(json!({ "ok": true }))
            }
            "left_click" => {
                let (x, y) = self.target_coordinate(input).await?;
                cc.left_click(x, y).await.map_err(|e| map_err(&e))?;
                Ok(json!({ "ok": true }))
            }
            "right_click" => {
                let (x, y) = self.target_coordinate(input).await?;
                cc.right_click(x, y).await.map_err(|e| map_err(&e))?;
                Ok(json!({ "ok": true }))
            }
            "middle_click" => {
                let (x, y) = self.target_coordinate(input).await?;
                cc.middle_click(x, y).await.map_err(|e| map_err(&e))?;
                Ok(json!({ "ok": true }))
            }
            "double_click" => {
                let (x, y) = self.target_coordinate(input).await?;
                cc.double_click(x, y).await.map_err(|e| map_err(&e))?;
                Ok(json!({ "ok": true }))
            }
            "triple_click" => {
                let (x, y) = self.target_coordinate(input).await?;
                cc.triple_click(x, y).await.map_err(|e| map_err(&e))?;
                Ok(json!({ "ok": true }))
            }
            "mouse_click" => {
                let (x, y) = self.target_coordinate(input).await?;
                let button = input
                    .string_at("/button")
                    .ok_or_else(|| ToolError::InvalidInput("button required".into()))?;
                cc.mouse_click(x, y, button)
                    .await
                    .map_err(|e| map_err(&e))?;
                Ok(json!({"ok":true}))
            }
            "left_click_drag" => {
                if let Some(path) = extensions::path(input)? {
                    let (x, y) = path[0];
                    self.guard_effect(action, input, required_action, Some((x, y)), ctx, revision)
                        .await?;
                    cc.mouse_move(x, y).await.map_err(|e| map_err(&e))?;
                    self.guard_effect(action, input, required_action, Some((x, y)), ctx, revision)
                        .await?;
                    cc.mouse_down().await.map_err(|e| map_err(&e))?;
                    self.runtime
                        .lock()
                        .map_err(|_| ToolError::Internal("computer state poisoned".into()))?
                        .held_mouse = true;
                    let mut result = Ok(());
                    for (x, y) in path.into_iter().skip(1) {
                        result = self
                            .guard_effect(
                                action,
                                input,
                                required_action,
                                Some((x, y)),
                                ctx,
                                revision,
                            )
                            .await;
                        if result.is_err() {
                            break;
                        }
                        result = cc.mouse_move(x, y).await.map_err(|e| map_err(&e));
                        if result.is_err() {
                            break;
                        }
                    }
                    let released = cc.mouse_up().await.map_err(|e| map_err(&e));
                    if released.is_ok() {
                        self.runtime
                            .lock()
                            .map_err(|_| ToolError::Internal("computer state poisoned".into()))?
                            .held_mouse = false;
                    }
                    result.and(released)?;
                } else {
                    let to = validate::require_coord(input, "coordinate")?;
                    let from = coord(input, "start_coordinate");
                    if let Some((x, y)) = from {
                        self.guard_effect(
                            action,
                            input,
                            required_action,
                            Some((x, y)),
                            ctx,
                            revision,
                        )
                        .await?;
                        cc.mouse_move(x, y).await.map_err(|e| map_err(&e))?;
                    }
                    self.guard_effect(action, input, required_action, from, ctx, revision)
                        .await?;
                    cc.mouse_down().await.map_err(|e| map_err(&e))?;
                    self.runtime
                        .lock()
                        .map_err(|_| ToolError::Internal("computer state poisoned".into()))?
                        .held_mouse = true;
                    let moved = match self
                        .guard_effect(action, input, required_action, Some(to), ctx, revision)
                        .await
                    {
                        Ok(()) => cc.mouse_move(to.0, to.1).await.map_err(|e| map_err(&e)),
                        Err(error) => Err(error),
                    };
                    let released = cc.mouse_up().await.map_err(|e| map_err(&e));
                    if released.is_ok() {
                        self.runtime
                            .lock()
                            .map_err(|_| ToolError::Internal("computer state poisoned".into()))?
                            .held_mouse = false;
                    }
                    moved.and(released)?;
                }
                Ok(json!({"ok":true}))
            }
            "left_mouse_down" => {
                {
                    let state = self.state.lock().map_err(|_| {
                        ToolError::Internal("computer-use session state poisoned".into())
                    })?;
                    if state.mouse_button_held {
                        return Err(ToolError::InvalidInput(
                            "mouse button already held, call left_mouse_up first".into(),
                        ));
                    }
                }
                // Only mark "held" once the press actually succeeds — flagging
                // it beforehand would permanently wedge every future
                // left_mouse_down behind a false "already held" error if
                // mouse_down() itself fails (nothing left_mouse_up could ever
                // clear, since nothing is really held).
                if let Some((x, y)) = coord(input, "coordinate") {
                    cc.mouse_move(x, y).await.map_err(|e| map_err(&e))?;
                }
                self.guard_effect(
                    action,
                    input,
                    required_action,
                    coord(input, "coordinate"),
                    ctx,
                    revision,
                )
                .await?;
                cc.mouse_down().await.map_err(|e| map_err(&e))?;
                self.runtime
                    .lock()
                    .map_err(|_| ToolError::Internal("computer state poisoned".into()))?
                    .held_mouse = true;
                if let Ok(mut state) = self.state.lock() {
                    state.mouse_button_held = true;
                }
                Ok(json!({ "ok": true }))
            }
            "left_mouse_up" => {
                // Mirror left_mouse_down: only clear "held" once the release
                // actually succeeds. Clearing it unconditionally first would,
                // on a mouse_up() failure, falsely tell the next
                // left_mouse_down the button is free — same bug class as the
                // one already fixed above, just on the release side.
                if let Some((x, y)) = coord(input, "coordinate") {
                    cc.mouse_move(x, y).await.map_err(|e| map_err(&e))?;
                }
                cc.mouse_up().await.map_err(|e| map_err(&e))?;
                self.runtime
                    .lock()
                    .map_err(|_| ToolError::Internal("computer state poisoned".into()))?
                    .held_mouse = false;
                if let Ok(mut state) = self.state.lock() {
                    state.mouse_button_held = false;
                }
                Ok(json!({ "ok": true }))
            }
            "cursor_position" => {
                let (x, y) = cc.cursor_position().await.map_err(|e| map_err(&e))?;
                Ok(json!({ "x": x, "y": y }))
            }
            "type" => {
                let text = validate::require_text(input)?;
                let tracked = cc.capabilities().held_keys;
                if tracked {
                    self.runtime
                        .lock()
                        .map_err(|_| ToolError::Internal("computer state poisoned".into()))?
                        .backend_inputs_dirty = true;
                }
                let typed = cc.type_text(text).await;
                if tracked && typed.is_ok() {
                    self.runtime
                        .lock()
                        .map_err(|_| ToolError::Internal("computer state poisoned".into()))?
                        .backend_inputs_dirty = false;
                }
                typed.map_err(|e| map_err(&e))?;
                if input
                    .get_property("press_enter")
                    .and_then(|value| value.as_bool())
                    == Some(true)
                {
                    self.guard_effect(action, input, required_action, None, ctx, revision)
                        .await?;
                    self.runtime
                        .lock()
                        .map_err(|_| ToolError::Internal("computer state poisoned".into()))?
                        .backend_inputs_dirty = true;
                    let result = cc.key("Return".into()).await;
                    if result.is_ok() {
                        self.runtime
                            .lock()
                            .map_err(|_| ToolError::Internal("computer state poisoned".into()))?
                            .backend_inputs_dirty = false;
                    }
                    result.map_err(|e| map_err(&e))?;
                }
                Ok(json!({ "ok": true }))
            }
            "key" => {
                let keys = extensions::keys(input, "keys")?;
                self.enforce_cumulative_shortcuts(&keys)?;
                let repeat = validate::key_repeat(input)?;
                if input.get_property("keys").is_some() {
                    cc.validate_keys(&keys).await.map_err(|e| map_err(&e))?;
                }
                for _ in 0..repeat {
                    self.guard_effect(action, input, required_action, None, ctx, revision)
                        .await?;
                    self.runtime
                        .lock()
                        .map_err(|_| ToolError::Internal("computer state poisoned".into()))?
                        .backend_inputs_dirty = true;
                    if keys.len() == 1 && canonical_key(&keys[0]) == "escape" {
                        cc.notify_expected_escape();
                    }
                    let result = if input.get_property("keys").is_some() {
                        cc.key_chord(keys.clone()).await
                    } else {
                        cc.key(validate::require_text(input)?).await
                    };
                    if result.is_ok() {
                        self.runtime
                            .lock()
                            .map_err(|_| ToolError::Internal("computer state poisoned".into()))?
                            .backend_inputs_dirty = false;
                    }
                    result.map_err(|e| map_err(&e))?;
                }
                Ok(json!({"ok":true,"repeat":repeat}))
            }
            "key_down" => {
                let key = validate::require_text(input)?;
                cc.validate_keys(std::slice::from_ref(&key))
                    .await
                    .map_err(|e| map_err(&e))?;
                self.enforce_cumulative_shortcuts(std::slice::from_ref(&key))?;
                self.press_keys(&[key], action, input, required_action, ctx, revision)
                    .await?;
                Ok(json!({"ok":true}))
            }
            "key_up" => {
                let key = canonical_key(&validate::require_text(input)?);
                if !self
                    .runtime
                    .lock()
                    .map_err(|_| ToolError::Internal("computer state poisoned".into()))?
                    .held_keys
                    .contains(&key)
                {
                    return Err(ToolError::InvalidInput(
                        "key is not held by this agent".into(),
                    ));
                }
                self.release_keys(&[key]).await?;
                Ok(json!({"ok":true}))
            }
            "hold_key" => {
                let keys = extensions::keys(input, "keys")?;
                let secs = validate::hold_duration(input)?;
                self.enforce_cumulative_shortcuts(&keys)?;
                cc.validate_keys(&keys).await.map_err(|e| map_err(&e))?;
                let added = self
                    .press_keys(&keys, action, input, required_action, ctx, revision)
                    .await?;
                let result = self.wait_cancellable(secs, ctx).await;
                let released = self.release_keys(&added).await;
                result.and(released)?;
                Ok(json!({"ok":true}))
            }
            "scroll" => {
                let (x, y) = self.target_coordinate(input).await?;
                if let Some((dx, dy)) = extensions::pixel_delta(input)? {
                    cc.scroll_pixels(x, y, dx, dy)
                        .await
                        .map_err(|e| map_err(&e))?;
                } else {
                    let (dx, dy) = scroll_delta(input)?;
                    cc.scroll(x, y, dx, dy).await.map_err(|e| map_err(&e))?;
                }
                Ok(json!({ "ok": true }))
            }
            "zoom" => {
                let (x0, y0, x1, y1) = validate::require_region(input)?;
                let allowed = self.allowed_bundle_ids()?;
                if let CaptureFormat::Native {
                    width,
                    height,
                    region,
                } = capture_format
                {
                    if let Some(data) = self
                        .native_filtered_capture(region, width, height, &allowed, ctx)
                        .await?
                    {
                        return Ok(data);
                    }
                }
                let s = cc
                    .zoom_for_apps(x0, y0, x1 - x0, y1 - y0, &allowed)
                    .await
                    .map_err(|e| map_err(&e))?;
                self.invalidate_frame(ctx).await;
                let mut data = if !matches!(capture_format, CaptureFormat::Generic) {
                    raw_image_action_result(s, None)
                } else {
                    image_action_result(s, None)?
                };
                data["capture_region"] = json!([x0, y0, x1, y1]);
                Ok(data)
            }
            "read_clipboard" => {
                self.require_grant_flag(GrantFlags::clipboard_read_enabled, "clipboardRead")?;
                let text = cc.read_clipboard().await.map_err(|e| map_err(&e))?;
                Ok(json!({ "text": text }))
            }
            "write_clipboard" => {
                self.require_grant_flag(GrantFlags::clipboard_write_enabled, "clipboardWrite")?;
                let text = validate::require_text(input)?;
                cc.write_clipboard(text).await.map_err(|e| map_err(&e))?;
                Ok(json!({ "ok": true }))
            }
            "open_application" => {
                let name = exact_string_property(input, "bundle_id")
                    .ok_or_else(|| ToolError::InvalidInput("bundle_id is required".into()))?;
                // Gate against the allowlist BEFORE launching anything — this
                // action had no permission check at all, letting the model
                // open arbitrary apps regardless of what request_access had
                // actually granted (bypassing the whole per-app model this
                // tool otherwise enforces). Any granted tier suffices (the
                // real system doesn't tier-gate opening, only interacting).
                let resolved = self.resolve_app_identifier(&name).await;
                let is_granted = self
                    .state
                    .lock()
                    .map_err(|_| ToolError::Internal("computer-use session state poisoned".into()))?
                    .tier_for(&resolved)
                    .is_some();
                if !is_granted {
                    return Err(ToolError::PermissionDenied(
                        format!(
                            "\"{name}\" is not granted for this session. Call request_access first."
                        )
                        .into(),
                    ));
                }
                self.guard_effect(action, input, required_action, None, ctx, revision)
                    .await?;
                cc.open_application(resolved.clone())
                    .await
                    .map_err(|e| map_err(&e))?;
                Ok(json!({ "ok": true, "opened": name,
                    "application": { "bundle_id": resolved, "name": name } }))
            }
            other => Err(ToolError::InvalidInput(
                format!("unknown action: {other}").into(),
            )),
        }
    }

    async fn press_keys(
        &self,
        keys: &[String],
        action: &str,
        input: &Utf16JsonProjection,
        required_action: &str,
        ctx: &ToolUseContext,
        revision: Option<&str>,
    ) -> Result<Vec<String>, ToolError> {
        let mut added = Vec::new();
        let Some(cc) = &self.ctx.computer_control else {
            return Ok(added);
        };
        for key in keys {
            let key = canonical_key(key);
            let already = self
                .runtime
                .lock()
                .map_err(|_| ToolError::Internal("computer state poisoned".into()))?
                .held_keys
                .contains(&key);
            if already {
                continue;
            }
            if let Err(error) = self
                .guard_effect(action, input, required_action, None, ctx, revision)
                .await
            {
                let _ = self.release_keys(&added).await;
                return Err(error);
            }
            if key == "escape" {
                cc.notify_expected_escape();
            }
            if let Err(error) = cc.key_down(key.clone()).await {
                let _ = self.release_keys(&added).await;
                return Err(map_err(&error));
            }
            self.runtime
                .lock()
                .map_err(|_| ToolError::Internal("computer state poisoned".into()))?
                .held_keys
                .insert(key.clone());
            added.push(key);
        }
        Ok(added)
    }
    async fn release_keys(&self, keys: &[String]) -> Result<(), ToolError> {
        let Some(cc) = &self.ctx.computer_control else {
            return Ok(());
        };
        let mut error = None;
        for key in keys.iter().rev() {
            match cc.key_up(key.clone()).await {
                Ok(()) => {
                    self.runtime
                        .lock()
                        .map_err(|_| ToolError::Internal("computer state poisoned".into()))?
                        .held_keys
                        .remove(key);
                }
                Err(e) => {
                    error = Some(map_err(&e));
                }
            }
        }
        error.map_or(Ok(()), Err)
    }
    async fn release_owned_inputs(&self, ctx: &ToolUseContext) -> Result<(), ToolError> {
        let owner = Self::owner(ctx).await;
        let (keys, mouse, backend_dirty, mouse_dirty, invalidation_pending) = {
            let runtime = self
                .runtime
                .lock()
                .map_err(|_| ToolError::Internal("computer state poisoned".into()))?;
            if runtime.owner.as_ref() != Some(&owner) {
                return Ok(());
            }
            (
                runtime.held_keys.iter().cloned().collect::<Vec<_>>(),
                runtime.held_mouse,
                runtime.backend_inputs_dirty,
                runtime.backend_mouse_dirty,
                runtime.observation_invalidation_pending,
            )
        };
        let observation_result =
            if !keys.is_empty() || mouse || backend_dirty || mouse_dirty || invalidation_pending {
                let result = self.mark_input_changed(ctx).await;
                // Cleanup terminates the frozen observation too. Releases can
                // activate a control or finish a drop after the last screenshot.
                self.invalidate_frame(ctx).await;
                result
            } else {
                Ok(())
            };
        let keys_result = self.release_keys(&keys).await;
        let backend_result = if backend_dirty {
            let result = self
                .ctx
                .computer_control
                .as_ref()
                .ok_or_else(|| ToolError::Internal("computer unavailable".into()))?
                .release_held_keys()
                .await
                .map_err(|e| map_err(&e));
            if result.is_ok() {
                let mut runtime = self
                    .runtime
                    .lock()
                    .map_err(|_| ToolError::Internal("computer state poisoned".into()))?;
                runtime.backend_inputs_dirty = false;
                runtime.held_keys.clear();
            }
            result
        } else {
            Ok(())
        };
        let mouse_result = if mouse {
            let result = self
                .ctx
                .computer_control
                .as_ref()
                .ok_or_else(|| ToolError::Internal("computer unavailable".into()))?
                .mouse_up()
                .await
                .map_err(|e| map_err(&e));
            if result.is_ok() {
                self.runtime
                    .lock()
                    .map_err(|_| ToolError::Internal("computer state poisoned".into()))?
                    .held_mouse = false;
                if let Ok(mut state) = self.state.lock() {
                    state.mouse_button_held = false;
                }
            }
            result
        } else {
            Ok(())
        };
        let backend_mouse_result = if mouse_dirty {
            let result = self
                .ctx
                .computer_control
                .as_ref()
                .ok_or_else(|| ToolError::Internal("computer unavailable".into()))?
                .release_held_buttons()
                .await
                .map_err(|e| map_err(&e));
            if result.is_ok() {
                self.runtime
                    .lock()
                    .map_err(|_| ToolError::Internal("computer state poisoned".into()))?
                    .backend_mouse_dirty = false;
            }
            result
        } else {
            Ok(())
        };
        {
            let mut runtime = self
                .runtime
                .lock()
                .map_err(|_| ToolError::Internal("computer state poisoned".into()))?;
            // Keep version-store retry separate from keyboard cleanup: a
            // mouse-only backend need not support releasing held keys.
            runtime.observation_invalidation_pending = observation_result.is_err();
            if !runtime.active
                && !runtime.sequence
                && runtime.held_keys.is_empty()
                && !runtime.held_mouse
                && !runtime.backend_inputs_dirty
                && !runtime.backend_mouse_dirty
                && !runtime.observation_invalidation_pending
            {
                runtime.lease = None;
                runtime.owner = None;
            }
        }
        observation_result
            .and(keys_result)
            .and(backend_result)
            .and(mouse_result)
            .and(backend_mouse_result)
    }
    fn enforce_cumulative_shortcuts(&self, keys: &[String]) -> Result<(), ToolError> {
        let mut held = self
            .runtime
            .lock()
            .map_err(|_| ToolError::Internal("computer state poisoned".into()))?
            .held_keys
            .iter()
            .cloned()
            .collect::<Vec<_>>();
        held.extend(keys.iter().map(|k| canonical_key(k)));
        // Check each main key against the complete held modifier set, including
        // a modifier added after its main key was held in an earlier call.
        let modifiers = held
            .iter()
            .filter(|k| matches!(k.as_str(), "cmd" | "ctrl" | "alt" | "shift"))
            .cloned()
            .collect::<Vec<_>>();
        for key in held
            .iter()
            .filter(|k| !matches!(k.as_str(), "cmd" | "ctrl" | "alt" | "shift"))
        {
            let mut chord = modifiers.clone();
            chord.push(key.clone());
            self.enforce_system_shortcut_grant(&chord.join("+"))?;
        }
        Ok(())
    }
}

/// Attach the user-facing one-line summary (parity with `RESULT_SUMMARY`) to the
/// result payload and box it into a [`ToolCallResult`].
fn finish(mut data: Value, action: &str) -> ToolCallResult {
    if let Some(summary) = result_summary(action) {
        if let Some(obj) = data.as_object_mut() {
            obj.insert("summary".into(), json!(summary));
        }
    }
    // The `{"type":"image","file":{...}}` shape (`image_action_result`,
    // screenshot/zoom) rides its actual pixels to the model via
    // `content_blocks` (orchestrator's `image_tool_result_blocks`, derived
    // generically from this exact shape) — NOT via the JSON dump
    // `tool_result_to_model_text` would otherwise fall back to (metadata
    // only: width/height/byte-count). `model_content` here is deliberately a
    // short placeholder plus any resize/multi-display note, matching
    // `tool-file`'s Read-on-image path exactly.
    let source_data = tool_api::tool_trait::generated_builtin_result(&data);
    let model_content = (data.get("type").and_then(Value::as_str) == Some("image"))
        .then(|| match data.get("note").and_then(Value::as_str) {
            Some(note) => Utf16JsonProjection::from(format!(
                "[Image content provided in tool result.] {note}"
            )),
            None => Utf16JsonProjection::from("[Image content provided in tool result.]"),
        })
        .or_else(|| tool_api::tool_result_media::computer_batch_model_text(&source_data));
    ToolCallResult {
        data: source_data,
        model_content,
        new_messages: vec![],
        context_modifier: None,
        is_error: false,
        mcp_meta: None,
        subagent_hooks_fired: false,
    }
}

/// Build a failed batch result while carrying the sub-action's exact
/// model-facing error source through the structured stepFailed.error field.
fn batch_failure_result(
    action: &str,
    steps_completed: usize,
    results: &[Value],
    error: Utf16JsonProjection,
) -> ToolCallResult {
    let mut result = finish(
        json!({
            "stepsCompleted": steps_completed,
            "stepFailed": { "action": action, "error": "" },
            "results": results,
        }),
        "computer_batch",
    );
    result
        .data
        .replace_pointer_projection("/stepFailed/error", error)
        .expect("batch failure error field exists");
    result.model_content = tool_api::tool_result_media::computer_batch_model_text(&result.data);
    result
}

/// Exact in-process MCP names for the same trusted host profile used during
/// registration. Desktop uses these for its dedicated approval preauthorization.
#[must_use]
pub fn protocol_tool_names_for_host(
    backend: &dyn lingxi_core::host::computer_control::ComputerControl,
    supports_interactions: bool,
) -> Vec<String> {
    protocol_tools::tool_names(&session_protocol::protocol_capabilities_for_host(
        Some(backend),
        supports_interactions,
    ))
}

/// Explicit names for the same in-process browser tools registered below.
#[must_use]
pub fn browser_protocol_tool_names() -> Vec<String> {
    browser::protocol::tool_names()
}

/// Register the `computer` tool against `reg`, denying every
/// `request_access` call (no live UI to ask). Composition roots with a live
/// TUI should call [`register_all_with_access_resolver`] instead.
pub fn register_all(reg: &mut tool_api::ToolRegistry, ctx: tool_api::BuiltinToolContext) {
    use std::sync::Arc;
    if let Some(browser) = browser::BrowserTool::from_environment(Arc::new(DenyAllResolver)) {
        browser::protocol::register(reg, Arc::new(browser));
    }
    let mut computer = ComputerTool::new(ctx);
    computer.advertise_combined = false;
    let owner = Arc::new(computer);
    reg.register_builtin(owner.clone());
    protocol_tools::register(reg, owner);
}

/// Register the `computer` tool with an explicit `request_access` resolver —
/// the desktop composition root's entry point when a live TUI is present
/// (mirrors `tool_ui::register_all_with_ask_resolver`).
pub fn register_all_with_access_resolver(
    reg: &mut tool_api::ToolRegistry,
    ctx: tool_api::BuiltinToolContext,
    access_resolver: std::sync::Arc<dyn ComputerAccessResolver>,
) {
    use std::sync::Arc;
    if let Some(browser) = browser::BrowserTool::from_environment(access_resolver.clone()) {
        browser::protocol::register(reg, Arc::new(browser));
    }
    let mut computer = ComputerTool::with_access_resolver(ctx, access_resolver);
    computer.advertise_combined = false;
    let owner = Arc::new(computer);
    reg.register_builtin(owner.clone());
    protocol_tools::register(reg, owner);
}

#[cfg(test)]
fn test_projection(value: &Value) -> Utf16JsonProjection {
    Utf16JsonProjection::from_serde_value(value).expect("test JSON is valid")
}

#[cfg(test)]
fn test_data(value: &Utf16JsonProjection) -> Value {
    serde_json::from_str(
        &value
            .to_json_string()
            .expect("generated test result is valid JSON"),
    )
    .expect("generated test result is representable as serde_json::Value")
}

#[cfg(test)]
fn test_model_text(value: Option<&Utf16JsonProjection>) -> Option<&str> {
    value.and_then(|text| text.string_at(""))
}

#[cfg(test)]
trait ModelFacingErrorText {
    fn model_facing_text(&self) -> String;
}

#[cfg(test)]
impl ModelFacingErrorText for tool_api::tool_trait::ToolError {
    fn model_facing_text(&self) -> String {
        self.model_facing_message()
            .string_at("")
            .expect("tool errors carry a root-string model message")
            .to_owned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn schema_covers_full_action_set() {
        let schema: Value = serde_json::from_str(&INPUT_SCHEMA.to_json_string().unwrap()).unwrap();
        let actions = schema["properties"]["action"]["enum"]
            .as_array()
            .expect("action enum");
        for expect in ACTIONS {
            assert!(
                actions.iter().any(|v| v == expect),
                "missing action in schema: {expect}"
            );
        }
    }

    #[test]
    fn schema_has_tuple_and_legacy_coordinate_fields() {
        let schema: Value = serde_json::from_str(&INPUT_SCHEMA.to_json_string().unwrap()).unwrap();
        let props = &schema["properties"];
        assert_eq!(props["coordinate"]["type"], "array");
        assert_eq!(props["start_coordinate"]["type"], "array");
        assert_eq!(props["region"]["minItems"], 4);
        assert_eq!(props["region"]["maxItems"], 4);
        assert_eq!(props["scroll_direction"]["enum"][0], "up");
        assert!(props["scroll_amount"].is_object());
        assert!(props["duration"].is_object());
        assert!(props["bundle_id"].is_object());
        assert!(props["repeat"].is_object());
        assert!(props["actions"].is_object());
        assert!(props["display"].is_object());
        assert!(props["apps"].is_object());
        assert!(props["clipboardRead"].is_object());
        // Legacy flat fallback retained.
        assert_eq!(props["x"]["type"], "integer");
        assert_eq!(props["y"]["type"], "integer");
        assert_eq!(props["dx"]["type"], "integer");
        assert_eq!(props["direction"]["enum"][0], "up");
    }

    #[test]
    fn coord_reads_tuple_form() {
        let input = json!({ "coordinate": [12, 34] });
        assert_eq!(
            coord(&test_projection(&input), "coordinate"),
            Some((12, 34))
        );
        let start = json!({ "start_coordinate": [5, 6] });
        assert_eq!(
            coord(&test_projection(&start), "start_coordinate"),
            Some((5, 6))
        );
    }

    #[test]
    fn coord_falls_back_to_flat_xy_for_coordinate() {
        let input = json!({ "x": 7, "y": 8 });
        assert_eq!(coord(&test_projection(&input), "coordinate"), Some((7, 8)));
        assert_eq!(coord(&test_projection(&input), "start_coordinate"), None);
    }

    #[test]
    fn coord_rejects_malformed_tuple() {
        assert_eq!(
            coord(
                &test_projection(&json!({ "coordinate": [1] })),
                "coordinate"
            ),
            None
        );
        assert_eq!(
            coord(
                &test_projection(&json!({ "coordinate": [1, 2, 3] })),
                "coordinate"
            ),
            None
        );
        assert_eq!(coord(&test_projection(&json!({})), "coordinate"), None);
    }

    #[test]
    fn scroll_direction_translates_to_delta() {
        assert_eq!(
            scroll_delta(&test_projection(
                &json!({ "scroll_direction": "up", "scroll_amount": 5 })
            ))
            .unwrap(),
            (0, -5)
        );
        assert_eq!(
            scroll_delta(&test_projection(
                &json!({ "scroll_direction": "down", "scroll_amount": 2 })
            ))
            .unwrap(),
            (0, 2)
        );
        assert_eq!(
            scroll_delta(&test_projection(
                &json!({ "direction": "left", "amount": 4 })
            ))
            .unwrap(),
            (-4, 0)
        );
        assert_eq!(
            scroll_delta(&test_projection(&json!({ "scroll_direction": "right" }))).unwrap(),
            (3, 0)
        );
    }

    #[test]
    fn scroll_falls_back_to_flat_delta() {
        assert_eq!(
            scroll_delta(&test_projection(&json!({ "dx": 3, "dy": -2 }))).unwrap(),
            (3, -2)
        );
        assert_eq!(scroll_delta(&test_projection(&json!({}))).unwrap(), (0, 0));
    }

    #[test]
    fn scroll_delta_rejects_unbounded_amount() {
        assert_eq!(
            scroll_delta(&test_projection(
                &json!({ "scroll_direction": "up", "scroll_amount": 101 })
            ))
            .unwrap_err()
            .model_facing_text(),
            "scroll_amount exceeds maximum of 100"
        );
        assert_eq!(
            scroll_delta(&test_projection(
                &json!({ "scroll_direction": "up", "scroll_amount": -1 })
            ))
            .unwrap_err()
            .model_facing_text(),
            "scroll_amount must be a non-negative int"
        );
    }

    #[test]
    fn scroll_delta_rejects_invalid_direction() {
        assert_eq!(
            scroll_delta(&test_projection(&json!({ "scroll_direction": "sideways" })))
                .unwrap_err()
                .model_facing_text(),
            "scroll_direction must be 'up', 'down', 'left', or 'right'"
        );
    }

    #[test]
    fn result_summary_matches_upstream_wording() {
        assert_eq!(result_summary("screenshot"), Some("Captured"));
        assert_eq!(result_summary("zoom"), Some("Captured"));
        assert_eq!(result_summary("left_click"), Some("Clicked"));
        assert_eq!(result_summary("middle_click"), Some("Clicked"));
        assert_eq!(result_summary("triple_click"), Some("Clicked"));
        assert_eq!(result_summary("type"), Some("Typed"));
        assert_eq!(result_summary("key"), Some("Pressed"));
        assert_eq!(result_summary("hold_key"), Some("Held"));
        assert_eq!(result_summary("scroll"), Some("Scrolled"));
        assert_eq!(result_summary("left_click_drag"), Some("Dragged"));
        assert_eq!(result_summary("open_application"), Some("Opened"));
        assert_eq!(result_summary("request_access"), Some("Access updated"));
        assert_eq!(result_summary("display_size"), None);
    }

    #[test]
    fn lock_held_string_is_byte_faithful() {
        assert_eq!(
            format_lock_held("abcdefghijklmnop"),
            "Computer use is in use by another Claude session (abcdefgh…). Wait for that session to finish or run /exit there."
        );
        assert_eq!(
            format_lock_held("ab"),
            "Computer use is in use by another Claude session (ab…). Wait for that session to finish or run /exit there."
        );
    }

    #[test]
    fn notification_strings_are_byte_faithful() {
        assert_eq!(
            NOTIFY_ENTER_ESC,
            "Claude is using your computer · press Esc to stop"
        );
        assert_eq!(
            NOTIFY_ENTER_CTRL_C,
            "Claude is using your computer · press Ctrl+C to stop"
        );
        assert_eq!(NOTIFY_EXIT, "Claude is done using your computer");
    }

    #[test]
    fn finish_attaches_summary_only_when_known() {
        let r = finish(json!({ "ok": true }), "left_click");
        assert_eq!(test_data(&r.data)["summary"], "Clicked");
        let r2 = finish(json!({ "ok": true }), "display_size");
        assert!(test_data(&r2.data).get("summary").is_none());
    }

    #[test]
    fn batch_rejects_disallowed_nested_action() {
        assert!(allowed_in_batch("left_click"));
        assert!(!allowed_in_batch("computer_batch"));
        assert!(!allowed_in_batch("request_access"));
    }
}

/// Integration tests that drive `ComputerTool::call()`/`check_permissions()`
/// end-to-end through a mock `ComputerControl`, rather than testing pure
/// helper functions in isolation. Covers the security/correctness-critical
/// paths this review pass touched: the tier-enforcement gate, mouse-button
/// state bookkeeping around a failing native call, `computer_batch`'s
/// stop-on-first-error semantics, and `request_access`'s name-to-bundle-id
/// resolution.
#[cfg(test)]
mod integration_tests {
    use super::*;
    use lingxi_core::host::computer_control::{
        AppInfo, ComputerControl, ComputerError, DisplayInfo, Screenshot,
    };
    use std::sync::Mutex as StdMutex;

    /// Configurable stand-in for a real backend. Every method not
    /// explicitly exercised by a test returns a cheap default rather than
    /// `Unsupported`, so tests only need to set up the fields their
    /// scenario actually depends on.
    struct MockCc {
        frontmost: StdMutex<Result<Option<AppInfo>, ()>>,
        installed: Vec<AppInfo>,
        mouse_down_ok: bool,
        mouse_up_ok: bool,
        /// The displays `list_displays`/`switch_display` resolve against.
        displays: Vec<DisplayInfo>,
        /// Records the last `select_display` call, so tests can assert the
        /// tool resolved a name to the RIGHT id (not just that resolution
        /// succeeded) without a real backend to observe.
        selected_display: StdMutex<Option<u32>>,
        /// `screenshot()` returns `Unsupported` unless a test opts in — most
        /// scenarios here don't care about the captured image itself.
        screenshot_ok: bool,
    }

    impl Default for MockCc {
        fn default() -> Self {
            Self {
                frontmost: StdMutex::new(Ok(None)),
                installed: vec![],
                mouse_down_ok: true,
                mouse_up_ok: true,
                displays: vec![],
                selected_display: StdMutex::new(None),
                screenshot_ok: false,
            }
        }
    }

    fn app(bundle_id: &str, display_name: &str) -> AppInfo {
        AppInfo {
            bundle_id: bundle_id.to_string(),
            display_name: display_name.to_string(),
        }
    }

    fn display(id: u32, name: &str, is_primary: bool) -> DisplayInfo {
        DisplayInfo {
            id,
            name: name.to_string(),
            width: 1920,
            height: 1080,
            is_primary,
        }
    }

    /// A real, tiny, decodable PNG — `image_action_result` runs every
    /// screenshot through `tool_api::util::image_budget::process_image`,
    /// which needs an actually-decodable image, not an empty placeholder.
    fn tiny_png() -> Vec<u8> {
        let img = image::DynamicImage::ImageRgb8(image::RgbImage::new(4, 4));
        let mut buf = std::io::Cursor::new(Vec::new());
        img.write_to(&mut buf, image::ImageFormat::Png).unwrap();
        buf.into_inner()
    }

    #[async_trait]
    impl ComputerControl for MockCc {
        async fn open_application(&self, bundle_id: String) -> Result<(), ComputerError> {
            assert!(self.installed.iter().any(|app| app.bundle_id == bundle_id));
            Ok(())
        }
        async fn screenshot(&self) -> Result<Screenshot, ComputerError> {
            if self.screenshot_ok {
                Ok(Screenshot {
                    width: 100,
                    height: 100,
                    png_bytes: tiny_png(),
                })
            } else {
                Err(ComputerError::Unsupported("mock".into()))
            }
        }
        async fn display_size(&self) -> Result<(u32, u32), ComputerError> {
            Err(ComputerError::Unsupported("mock".into()))
        }
        async fn mouse_move(&self, _x: u32, _y: u32) -> Result<(), ComputerError> {
            Ok(())
        }
        async fn left_click(&self, _x: u32, _y: u32) -> Result<(), ComputerError> {
            Ok(())
        }
        async fn right_click(&self, _x: u32, _y: u32) -> Result<(), ComputerError> {
            Ok(())
        }
        async fn double_click(&self, _x: u32, _y: u32) -> Result<(), ComputerError> {
            Ok(())
        }
        async fn type_text(&self, _text: String) -> Result<(), ComputerError> {
            Ok(())
        }
        async fn key(&self, _key: String) -> Result<(), ComputerError> {
            Ok(())
        }
        async fn scroll(&self, _x: u32, _y: u32, _dx: i32, _dy: i32) -> Result<(), ComputerError> {
            Ok(())
        }
        async fn mouse_down(&self) -> Result<(), ComputerError> {
            if self.mouse_down_ok {
                Ok(())
            } else {
                Err(ComputerError::Other("mock mouse_down failure".into()))
            }
        }
        async fn mouse_up(&self) -> Result<(), ComputerError> {
            if self.mouse_up_ok {
                Ok(())
            } else {
                Err(ComputerError::Other("mock mouse_up failure".into()))
            }
        }
        async fn frontmost_app(&self) -> Result<Option<AppInfo>, ComputerError> {
            self.frontmost
                .lock()
                .unwrap()
                .clone()
                .map_err(|()| ComputerError::Other("mock frontmost_app failure".into()))
        }
        async fn list_installed_apps(&self) -> Result<Vec<AppInfo>, ComputerError> {
            Ok(self.installed.clone())
        }
        async fn list_displays(&self) -> Result<Vec<DisplayInfo>, ComputerError> {
            Ok(self.displays.clone())
        }
        async fn select_display(&self, id: Option<u32>) -> Result<(), ComputerError> {
            if let Some(id) = id {
                if !self.displays.iter().any(|d| d.id == id) {
                    return Err(ComputerError::Other(format!("display {id} not found")));
                }
            }
            *self.selected_display.lock().unwrap() = id;
            Ok(())
        }
    }

    /// A fresh, isolated directory for the cross-session lock — every test
    /// gets its own, so the suite never contends with (or corrupts) a real
    /// concurrently-running session's `~/.lingxi/computer-use.lock`.
    fn test_lock_home() -> std::path::PathBuf {
        use std::sync::atomic::{AtomicU64, Ordering};
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        std::env::temp_dir().join(format!(
            "lingxi-computeruse-test-{}-{n}",
            std::process::id()
        ))
    }

    fn tool_with(mock: MockCc) -> ComputerTool {
        let bus = std::sync::Arc::new(telemetry::AnalyticsBus::new());
        let fs = tool_api::test_support::make_dummy_fs();
        let mut ctx = tool_api::test_support::ctx_for_file_tools(fs, bus, vec![]);
        ctx.computer_control = Some(std::sync::Arc::new(mock));
        // AutoGrantResolver, not the production DenyAllResolver default —
        // these tests exercise the tool's OWN grant/tier bookkeeping (a
        // request_access call followed by tier-gated actions), not the
        // resolver's UI-vs-no-UI behavior (that's covered directly in
        // access_resolver.rs's own tests).
        ComputerTool::with_access_resolver(ctx, std::sync::Arc::new(AutoGrantResolver))
            .with_lock_home(test_lock_home())
    }

    /// Like [`tool_with`], but also hands back the `Arc<MockCc>` so a test
    /// can inspect `selected_display` afterward — the tool itself doesn't
    /// surface the pinned display anywhere in its public JSON responses.
    fn tool_with_shared_cc(mock: MockCc) -> (ComputerTool, std::sync::Arc<MockCc>) {
        let cc = std::sync::Arc::new(mock);
        let bus = std::sync::Arc::new(telemetry::AnalyticsBus::new());
        let fs = tool_api::test_support::make_dummy_fs();
        let mut ctx = tool_api::test_support::ctx_for_file_tools(fs, bus, vec![]);
        ctx.computer_control = Some(cc.clone());
        (
            ComputerTool::with_access_resolver(ctx, std::sync::Arc::new(AutoGrantResolver))
                .with_lock_home(test_lock_home()),
            cc,
        )
    }

    async fn call(tool: &ComputerTool, input: Value) -> Result<ToolCallResult, ToolError> {
        tool.call(
            test_projection(&input),
            tool_api::test_support::fresh_ctx(),
            tool_api::test_support::fresh_tx(),
        )
        .await
    }

    #[tokio::test]
    async fn enforce_tier_denies_when_allowlist_is_empty() {
        let tool = tool_with(MockCc::default());
        let err = call(
            &tool,
            json!({ "action": "left_click", "coordinate": [1, 2] }),
        )
        .await
        .unwrap_err();
        assert_eq!(
            err.to_string(),
            "permission denied: No applications are granted for this session. Call request_access first."
        );
    }

    #[tokio::test]
    async fn enforce_tier_denies_when_frontmost_is_unresolvable() {
        let mut mock = MockCc::default();
        *mock.frontmost.get_mut().unwrap() = Err(());
        let tool = tool_with(mock);
        // Grant something so the allowlist isn't empty — isolates the
        // "can't tell what's frontmost" branch specifically.
        call(
            &tool,
            json!({ "action": "request_access", "reason": "exercise the computer permission contract", "apps": ["Anything"] }),
        )
        .await
        .unwrap();
        let err = call(
            &tool,
            json!({ "action": "left_click", "coordinate": [1, 2] }),
        )
        .await
        .unwrap_err();
        assert_eq!(
            err.to_string(),
            "permission denied: Could not determine the frontmost application. Take a fresh screenshot and try again."
        );
    }

    #[tokio::test]
    async fn enforce_tier_denies_an_ungranted_frontmost_app() {
        let mut mock = MockCc::default();
        *mock.frontmost.get_mut().unwrap() = Ok(Some(app("com.other.app", "Other")));
        let tool = tool_with(mock);
        call(
            &tool,
            json!({ "action": "request_access", "reason": "exercise the computer permission contract", "apps": ["com.granted.app"] }),
        )
        .await
        .unwrap();
        let err = call(
            &tool,
            json!({ "action": "left_click", "coordinate": [1, 2] }),
        )
        .await
        .unwrap_err();
        assert_eq!(
            err.to_string(),
            "permission denied: \"Other\" is not in the allowed applications. Call request_access to add it."
        );
    }

    #[tokio::test]
    async fn enforce_tier_denies_an_under_tiered_app_for_a_full_tier_action() {
        let mut mock = MockCc::default();
        *mock.frontmost.get_mut().unwrap() = Ok(Some(app("com.apple.Terminal", "Terminal")));
        let tool = tool_with(mock);
        call(
            &tool,
            json!({ "action": "request_access", "reason": "exercise the computer permission contract", "apps": ["com.apple.Terminal"], "tier": "full" }),
        )
        .await
        .unwrap();
        // `type` requires Full; only Click was granted.
        let err = call(&tool, json!({ "action": "type", "text": "hi" }))
            .await
            .unwrap_err();
        assert_eq!(
            err.to_string(),
            "permission denied: \"Terminal\" is granted at tier \"click\"; this action requires tier \"full\". Call request_access to upgrade it."
        );
    }

    #[tokio::test]
    async fn enforce_tier_allows_a_sufficiently_tiered_app() {
        let mut mock = MockCc::default();
        *mock.frontmost.get_mut().unwrap() = Ok(Some(app("com.granted.app", "Granted")));
        let tool = tool_with(mock);
        call(
            &tool,
            json!({ "action": "request_access", "reason": "exercise the computer permission contract", "apps": ["com.granted.app"] }),
        )
        .await
        .unwrap();
        let result = call(
            &tool,
            json!({ "action": "left_click", "coordinate": [1, 2] }),
        )
        .await
        .unwrap();
        assert_eq!(test_data(&result.data)["ok"], true);
        assert_eq!(
            test_data(&result.data)["application"],
            json!({
                "bundle_id": "com.granted.app", "name": "Granted"
            })
        );
    }

    #[tokio::test]
    async fn request_access_resolves_display_name_to_bundle_id_for_later_tier_lookups() {
        // Grant by the DISPLAY NAME (all the model can normally read off a
        // screenshot) — the allowlist must still key on the bundle id that
        // `frontmost_app()` reports, or every subsequent tier check fails.
        let mock = MockCc {
            installed: vec![app("com.tinyspeck.slackmacgap", "Slack")],
            ..MockCc::default()
        };
        *mock.frontmost.lock().unwrap() = Ok(Some(app("com.tinyspeck.slackmacgap", "Slack")));
        let tool = tool_with(mock);
        call(
            &tool,
            json!({ "action": "request_access", "reason": "exercise the computer permission contract", "apps": ["Slack"] }),
        )
        .await
        .unwrap();
        let result = call(
            &tool,
            json!({ "action": "left_click", "coordinate": [1, 2] }),
        )
        .await
        .unwrap();
        assert_eq!(test_data(&result.data)["ok"], true);
    }

    #[tokio::test]
    async fn open_application_is_denied_without_a_grant() {
        let tool = tool_with(MockCc::default());
        let err = call(
            &tool,
            json!({ "action": "open_application", "bundle_id": "com.foo.bar" }),
        )
        .await
        .unwrap_err();
        assert_eq!(
            err.to_string(),
            "permission denied: No applications are granted for this session. Call request_access first."
        );
    }

    #[tokio::test]
    async fn opened_application_records_resolved_bundle_identity() {
        let mock = MockCc {
            installed: vec![app("com.apple.TextEdit", "TextEdit")],
            ..MockCc::default()
        };
        let tool = tool_with(mock);
        call(
            &tool,
            json!({"action": "request_access", "reason": "exercise the computer permission contract", "apps": ["TextEdit"]}),
        )
        .await
        .unwrap();
        let result = call(
            &tool,
            json!({"action": "open_application", "bundle_id": "TextEdit"}),
        )
        .await
        .unwrap();
        assert_eq!(
            test_data(&result.data)["application"],
            json!({
                "bundle_id": "com.apple.TextEdit", "name": "TextEdit"
            })
        );
    }

    #[tokio::test]
    async fn capture_application_identity_is_a_snapshot_and_optional() {
        let mock = MockCc {
            screenshot_ok: true,
            ..MockCc::default()
        };
        *mock.frontmost.lock().unwrap() = Ok(Some(app("com.apple.TextEdit", "TextEdit")));
        let (tool, cc) = tool_with_shared_cc(mock);
        call(&tool, json!({"action":"request_access","reason":"inspect the granted app", "apps":["com.apple.TextEdit"]})).await.unwrap();
        let result = call(&tool, json!({"action": "screenshot"})).await.unwrap();
        *cc.frontmost.lock().unwrap() = Err(());
        assert_eq!(
            test_data(&result.data)["application"]["bundle_id"],
            "com.apple.TextEdit"
        );
        let unknown = call(&tool, json!({"action": "screenshot"})).await.unwrap();
        assert!(test_data(&unknown.data).get("application").is_none());
    }

    #[tokio::test]
    async fn mouse_button_held_stays_false_when_mouse_down_fails() {
        let mock = MockCc {
            mouse_down_ok: false,
            ..MockCc::default()
        };
        *mock.frontmost.lock().unwrap() = Ok(Some(app("com.granted.app", "Granted")));
        let tool = tool_with(mock);
        call(
            &tool,
            json!({ "action": "request_access", "reason": "exercise the computer permission contract", "apps": ["com.granted.app"] }),
        )
        .await
        .unwrap();
        // The failed press must not leave `mouse_button_held` stuck `true` —
        // otherwise every later left_mouse_down would wrongly report
        // "already held" even though nothing is really held.
        assert!(call(&tool, json!({ "action": "left_mouse_down" }))
            .await
            .is_err());
        assert!(
            !tool.state.lock().unwrap().mouse_button_held,
            "a failed mouse_down() must not flag the button as held"
        );
    }

    #[tokio::test]
    async fn mouse_button_held_blocks_a_second_down_until_released() {
        let mut mock = MockCc::default();
        *mock.frontmost.get_mut().unwrap() = Ok(Some(app("com.granted.app", "Granted")));
        let tool = tool_with(mock);
        call(
            &tool,
            json!({ "action": "request_access", "reason": "exercise the computer permission contract", "apps": ["com.granted.app"] }),
        )
        .await
        .unwrap();
        call(&tool, json!({ "action": "left_mouse_down" }))
            .await
            .unwrap();
        let err = call(&tool, json!({ "action": "left_mouse_down" }))
            .await
            .unwrap_err();
        assert_eq!(
            err.model_facing_text(),
            "mouse button already held, call left_mouse_up first"
        );
        call(&tool, json!({ "action": "left_mouse_up" }))
            .await
            .unwrap();
        // Released — a second down is allowed again.
        assert!(call(&tool, json!({ "action": "left_mouse_down" }))
            .await
            .is_ok());
    }

    #[tokio::test]
    async fn mouse_button_held_stays_true_when_mouse_up_fails() {
        let mock = MockCc {
            mouse_up_ok: false,
            ..MockCc::default()
        };
        *mock.frontmost.lock().unwrap() = Ok(Some(app("com.granted.app", "Granted")));
        let tool = tool_with(mock);
        call(
            &tool,
            json!({ "action": "request_access", "reason": "exercise the computer permission contract", "apps": ["com.granted.app"] }),
        )
        .await
        .unwrap();
        call(&tool, json!({ "action": "left_mouse_down" }))
            .await
            .unwrap();
        assert!(call(&tool, json!({ "action": "left_mouse_up" }))
            .await
            .is_err());
        assert!(
            tool.state.lock().unwrap().mouse_button_held,
            "a failed mouse_up() must not falsely clear the held flag"
        );
    }

    #[tokio::test]
    async fn computer_batch_stops_on_first_error_and_reports_completed_steps() {
        let mut mock = MockCc::default();
        *mock.frontmost.get_mut().unwrap() = Ok(Some(app("com.apple.Terminal", "Terminal")));
        let tool = tool_with(mock);
        // Second action (`type`) needs Full tier; only Click is granted here
        // — it must fail and stop the batch there, not run the third action.
        call(
            &tool,
            json!({ "action": "request_access", "reason": "exercise the computer permission contract", "apps": ["com.apple.Terminal"], "tier": "full" }),
        )
        .await
        .unwrap();
        let result = call(
            &tool,
            json!({
                "action": "computer_batch",
                "actions": [
                    { "action": "left_click", "coordinate": [1, 2] },
                    { "action": "type", "text": "hi" },
                    { "action": "left_click", "coordinate": [3, 4] },
                ]
            }),
        )
        .await
        .unwrap();
        assert_eq!(test_data(&result.data)["stepsCompleted"], 1);
        assert!(test_data(&result.data).get("stepFailed").is_some());
        assert_eq!(
            test_data(&result.data)["results"].as_array().map(Vec::len),
            Some(1),
            "the batch must not run the third action after the second one failed"
        );
    }

    #[tokio::test]
    async fn computer_batch_step_failure_keeps_model_facing_validation_detail() {
        let mut mock = MockCc::default();
        *mock.frontmost.get_mut().unwrap() = Ok(Some(app("com.granted.app", "Granted")));
        let tool = tool_with(mock);
        call(
            &tool,
            json!({ "action": "request_access", "reason": "exercise the computer permission contract", "apps": ["com.granted.app"] }),
        )
        .await
        .unwrap();

        let result = call(
            &tool,
            json!({
                "action": "computer_batch",
                "actions": [
                    { "action": "left_mouse_down" },
                    { "action": "left_mouse_down" },
                ],
            }),
        )
        .await
        .unwrap();

        assert_eq!(result.data.number_at("/stepsCompleted"), Some(1.0));
        assert_eq!(
            result.data.string_at("/stepFailed/error"),
            Some("mouse button already held, call left_mouse_up first")
        );
        assert_eq!(result.data.array_len("/results"), Some(1));
        assert!(
            !tool.state.lock().unwrap().mouse_button_held,
            "batch failure cleanup must still release the held mouse button"
        );
    }

    #[test]
    fn computer_batch_step_failure_preserves_unpaired_error_source_units() {
        let units = vec![u16::from(b'A'), 0xd800, u16::from(b'B')];
        let error =
            Utf16JsonProjection::root_string(String::from_utf16_lossy(&units), units.clone())
                .unwrap();
        let result = batch_failure_result(
            "type",
            0,
            &[],
            ToolError::InvalidInput(error).model_facing_message(),
        );

        assert_eq!(result.data.string_units("/stepFailed/error"), Some(units));
    }

    #[tokio::test]
    async fn computer_batch_rejects_empty_actions_array() {
        let tool = tool_with(MockCc::default());
        let err = call(&tool, json!({ "action": "computer_batch", "actions": [] }))
            .await
            .unwrap_err();
        assert_eq!(err.model_facing_text(), "actions must be a non-empty array");
    }

    #[tokio::test]
    async fn check_permissions_always_allows_request_access_owns_its_own_interactivity() {
        // request_access no longer routes through the generic Ask gate — its
        // own resolver (access_resolver.rs) owns the interactive dialog now,
        // the same split AskUserQuestionTool uses. check_permissions is a
        // flat Allow for every action, including request_access itself.
        let tool = tool_with(MockCc::default());
        let ctx = tool_api::test_support::fresh_ctx();
        for action in ["request_access", "left_click"] {
            match tool
                .check_permissions(
                    &test_projection(&json!({ "action": action, "coordinate": [1, 2] })),
                    &ctx,
                )
                .await
            {
                PermissionResult::Allow { .. } => {}
                other => panic!("expected Allow for {action}, got {other:?}"),
            }
        }
    }

    #[tokio::test]
    async fn request_access_denies_everything_with_no_resolver_wired() {
        // ComputerTool::new (no explicit resolver) defaults to DenyAllResolver
        // — the safe failure mode when there's no live UI to ask.
        let bus = std::sync::Arc::new(telemetry::AnalyticsBus::new());
        let fs = tool_api::test_support::make_dummy_fs();
        let mut ctx = tool_api::test_support::ctx_for_file_tools(fs, bus, vec![]);
        let mut mock = MockCc::default();
        *mock.frontmost.get_mut().unwrap() = Ok(Some(app("com.granted.app", "Granted")));
        ctx.computer_control = Some(std::sync::Arc::new(mock));
        let tool = ComputerTool::new(ctx).with_lock_home(test_lock_home());
        let result = call(
            &tool,
            json!({ "action": "request_access", "reason": "exercise the computer permission contract", "apps": ["Granted"] }),
        )
        .await
        .unwrap();
        assert_eq!(
            test_data(&result.data)["granted"].as_array().map(Vec::len),
            Some(0)
        );
        let err = call(
            &tool,
            json!({ "action": "left_click", "coordinate": [1, 2] }),
        )
        .await
        .unwrap_err();
        assert_eq!(
            err.to_string(),
            "permission denied: No applications are granted for this session. Call request_access first."
        );
    }

    #[tokio::test]
    async fn request_access_reports_denied_apps_the_resolver_did_not_grant() {
        // A resolver that grants only PART of what was requested (the real
        // TUI checkbox panel lets the user uncheck individual apps).
        struct PartialGrantResolver;
        #[async_trait]
        impl ComputerAccessResolver for PartialGrantResolver {
            async fn resolve(
                &self,
                request: permission::computer_access::ComputerAccessRequest,
            ) -> permission::computer_access::ComputerAccessResponse {
                permission::computer_access::ComputerAccessResponse {
                    // Grant only the first requested app.
                    granted_apps: request.apps.into_iter().take(1).map(|a| a.label).collect(),
                    clipboard_read: false,
                    clipboard_write: false,
                    system_key_combos: false,
                    interaction_action: None,
                    preferred_mode: None,
                }
            }
        }
        let bus = std::sync::Arc::new(telemetry::AnalyticsBus::new());
        let fs = tool_api::test_support::make_dummy_fs();
        let mut ctx = tool_api::test_support::ctx_for_file_tools(fs, bus, vec![]);
        ctx.computer_control = Some(std::sync::Arc::new(MockCc::default()));
        let tool =
            ComputerTool::with_access_resolver(ctx, std::sync::Arc::new(PartialGrantResolver))
                .with_lock_home(test_lock_home());
        let result = call(
            &tool,
            json!({ "action": "request_access", "reason": "exercise the computer permission contract", "apps": ["com.a.app", "com.b.app"] }),
        )
        .await
        .unwrap();
        assert_eq!(test_data(&result.data)["granted"], json!(["com.a.app"]));
        assert_eq!(test_data(&result.data)["denied"], json!(["com.b.app"]));
    }

    #[tokio::test]
    async fn switch_display_resolves_name_case_insensitively_and_pins_the_backend() {
        let mock = MockCc {
            displays: vec![
                display(1, "Built-in Retina Display", true),
                display(2, "LG UltraFine", false),
            ],
            ..Default::default()
        };
        let (tool, cc) = tool_with_shared_cc(mock);
        let result = call(
            &tool,
            json!({ "action": "switch_display", "display": "lg ultrafine" }),
        )
        .await
        .unwrap();
        assert_eq!(test_data(&result.data)["ok"], true);
        assert!(
            test_data(&result.data)["note"]
                .as_str()
                .unwrap()
                .contains("LG UltraFine"),
            "{:?}",
            result.data
        );
        assert_eq!(*cc.selected_display.lock().unwrap(), Some(2));
    }

    #[tokio::test]
    async fn switch_display_rejects_an_unknown_name_and_lists_the_real_ones() {
        let mock = MockCc {
            displays: vec![display(1, "Built-in Retina Display", true)],
            ..Default::default()
        };
        let tool = tool_with(mock);
        let err = call(
            &tool,
            json!({ "action": "switch_display", "display": "Nonexistent Monitor" }),
        )
        .await
        .unwrap_err();
        let msg = err.model_facing_text();
        assert!(msg.contains("Nonexistent Monitor"), "{msg}");
        assert!(msg.contains("Built-in Retina Display"), "{msg}");
    }

    #[tokio::test]
    async fn switch_display_auto_resets_the_backend_pin() {
        let mock = MockCc {
            displays: vec![display(1, "A", true), display(2, "B", false)],
            ..Default::default()
        };
        let (tool, cc) = tool_with_shared_cc(mock);
        call(&tool, json!({ "action": "switch_display", "display": "B" }))
            .await
            .unwrap();
        assert_eq!(*cc.selected_display.lock().unwrap(), Some(2));
        let result = call(
            &tool,
            json!({ "action": "switch_display", "display": "auto" }),
        )
        .await
        .unwrap();
        assert_eq!(test_data(&result.data)["ok"], true);
        assert_eq!(*cc.selected_display.lock().unwrap(), None);
    }

    #[tokio::test]
    async fn switch_display_auto_succeeds_even_when_the_backend_never_supported_pinning() {
        // A minimal backend that doesn't override `select_display` at all —
        // exercises the trait's real default (`Unsupported`), proving `auto`
        // treats that as "nothing to reset" rather than a hard failure.
        struct NoDisplaySupport;
        #[async_trait]
        impl ComputerControl for NoDisplaySupport {
            async fn screenshot(&self) -> Result<Screenshot, ComputerError> {
                Err(ComputerError::Unsupported("mock".into()))
            }
            async fn display_size(&self) -> Result<(u32, u32), ComputerError> {
                Err(ComputerError::Unsupported("mock".into()))
            }
            async fn mouse_move(&self, _x: u32, _y: u32) -> Result<(), ComputerError> {
                Ok(())
            }
            async fn left_click(&self, _x: u32, _y: u32) -> Result<(), ComputerError> {
                Ok(())
            }
            async fn right_click(&self, _x: u32, _y: u32) -> Result<(), ComputerError> {
                Ok(())
            }
            async fn double_click(&self, _x: u32, _y: u32) -> Result<(), ComputerError> {
                Ok(())
            }
            async fn type_text(&self, _text: String) -> Result<(), ComputerError> {
                Ok(())
            }
            async fn key(&self, _key: String) -> Result<(), ComputerError> {
                Ok(())
            }
            async fn scroll(
                &self,
                _x: u32,
                _y: u32,
                _dx: i32,
                _dy: i32,
            ) -> Result<(), ComputerError> {
                Ok(())
            }
        }
        let bus = std::sync::Arc::new(telemetry::AnalyticsBus::new());
        let fs = tool_api::test_support::make_dummy_fs();
        let mut ctx = tool_api::test_support::ctx_for_file_tools(fs, bus, vec![]);
        ctx.computer_control = Some(std::sync::Arc::new(NoDisplaySupport));
        let tool = ComputerTool::with_access_resolver(ctx, std::sync::Arc::new(AutoGrantResolver))
            .with_lock_home(test_lock_home());
        let result = call(
            &tool,
            json!({ "action": "switch_display", "display": "auto" }),
        )
        .await
        .unwrap();
        assert_eq!(test_data(&result.data)["ok"], true);
    }

    #[tokio::test]
    async fn screenshot_note_lists_display_names_when_more_than_one_is_connected() {
        let mock = MockCc {
            displays: vec![
                display(1, "Built-in Retina Display", true),
                display(2, "LG UltraFine", false),
            ],
            screenshot_ok: true,
            ..Default::default()
        };
        let tool = tool_with(mock);
        call(&tool, json!({"action":"request_access","reason":"inspect the granted app", "apps":["com.apple.TextEdit"]})).await.unwrap();
        let result = call(&tool, json!({ "action": "screenshot" }))
            .await
            .unwrap();
        let data = test_data(&result.data);
        let note = data["note"]
            .as_str()
            .expect("note present for multi-display");
        assert!(note.contains("Built-in Retina Display"), "{note}");
        assert!(note.contains("LG UltraFine"), "{note}");
    }

    #[tokio::test]
    async fn screenshot_omits_the_note_for_a_single_display() {
        let mock = MockCc {
            displays: vec![display(1, "Built-in Retina Display", true)],
            screenshot_ok: true,
            ..Default::default()
        };
        let tool = tool_with(mock);
        call(&tool, json!({"action":"request_access","reason":"inspect the granted app", "apps":["com.apple.TextEdit"]})).await.unwrap();
        let result = call(&tool, json!({ "action": "screenshot" }))
            .await
            .unwrap();
        assert!(
            test_data(&result.data).get("note").is_none(),
            "{:?}",
            result.data
        );
    }

    /// Spawn a real, cheap, briefly-lived child process to stand in for "a
    /// live pid belonging to another session" — mirrors `lock::tests`'s own
    /// helper (kept separate: that one is private to its module).
    fn spawn_other_process() -> std::process::Child {
        std::process::Command::new(if cfg!(windows) { "cmd" } else { "sleep" })
            .args(if cfg!(windows) {
                vec!["/C", "ping -n 5 127.0.0.1 >NUL"]
            } else {
                vec!["5"]
            })
            .spawn()
            .expect("spawn a short-lived child process")
    }

    #[tokio::test]
    async fn a_live_other_session_sharing_the_lock_home_blocks_real_actions() {
        let home = test_lock_home();
        let mut other = spawn_other_process();
        lock::claim(&home, other.id() as i32);

        let tool = tool_with(MockCc::default()).with_lock_home(home);
        let err = call(&tool, json!({ "action": "screenshot" }))
            .await
            .unwrap_err();
        assert_eq!(
            err.to_string(),
            format!("permission denied: {LOCK_HELD_AT_CALL}")
        );

        let _ = other.kill();
        let _ = other.wait();
    }

    #[tokio::test]
    async fn request_access_and_list_granted_bypass_the_lock_entirely() {
        let home = test_lock_home();
        let mut other = spawn_other_process();
        lock::claim(&home, other.id() as i32);

        let tool = tool_with(MockCc::default()).with_lock_home(home);
        // Neither of these touches the shared physical machine, so they must
        // succeed even while a different live session holds the lock.
        call(
            &tool,
            json!({ "action": "request_access", "reason": "exercise the computer permission contract", "apps": ["Slack"] }),
        )
        .await
        .expect("request_access is exempt from the cross-session lock");
        call(&tool, json!({ "action": "list_granted_applications" }))
            .await
            .expect("list_granted_applications is exempt from the cross-session lock");

        let _ = other.kill();
        let _ = other.wait();
    }

    #[tokio::test]
    async fn a_stale_lock_from_a_dead_session_is_taken_over_rather_than_blocking() {
        let home = test_lock_home();
        let mut other = spawn_other_process();
        let other_pid = other.id() as i32;
        lock::claim(&home, other_pid);
        let _ = other.kill();
        let _ = other.wait(); // now genuinely dead — a stale lock, not a live holder

        let tool = tool_with(MockCc {
            screenshot_ok: true,
            ..Default::default()
        })
        .with_lock_home(home.clone());
        call(&tool, json!({"action":"request_access","reason":"inspect the granted app", "apps":["com.apple.TextEdit"]})).await.unwrap();
        call(&tool, json!({ "action": "screenshot" }))
            .await
            .expect("a dead holder's lock must be treated as stale, not blocking");
        // We took it over — it's now recorded as OUR pid, not the dead one.
        #[allow(clippy::cast_possible_wrap)]
        let my_pid = std::process::id() as i32;
        let _ = my_pid;
        assert!(lock::DesktopLease::acquire(&home).is_ok());
    }
}
use lingxi_core::host::computer_control::{canonical_computer_key as canonical_key, ComputerError};
#[cfg(test)]
mod device_policy_tests;
#[cfg(test)]
mod execution_tests;
mod extensions;
mod native;

#[derive(Default)]
struct ExecutionState {
    owner: Option<String>,
    active: bool,
    sequence: bool,
    sequence_generation: Option<u64>,
    sequence_dirty: bool,
    lease: Option<lock::DesktopLease>,
    held_keys: std::collections::BTreeSet<String>,
    held_mouse: bool,
    backend_inputs_dirty: bool,
    backend_mouse_dirty: bool,
    observation_invalidation_pending: bool,
    frames: std::collections::HashMap<String, native::ObservedFrame>,
    snapshots: std::collections::HashMap<String, native::ObservedFrame>,
    capture_generation: u64,
    pending_observations: std::collections::HashMap<String, Option<String>>,
}
struct CallLease<'a> {
    tool: &'a ComputerTool,
}
impl Drop for CallLease<'_> {
    fn drop(&mut self) {
        if let Ok(mut state) = self.tool.runtime.lock() {
            state.active = false;
            if !state.sequence
                && state.held_keys.is_empty()
                && !state.held_mouse
                && !state.backend_inputs_dirty
                && !state.backend_mouse_dirty
                && !state.observation_invalidation_pending
            {
                state.lease = None;
                state.owner = None;
            }
        }
    }
}

fn signed_delta(input: &Utf16JsonProjection, key: &str) -> Result<i32, ToolError> {
    input.get_property(key).map_or(Ok(0), |value| {
        value
            .as_number()
            .filter(|number| number.is_finite() && number.fract() == 0.0)
            .and_then(|number| {
                (number >= i64::MIN as f64 && number < i64::MAX as f64).then_some(number as i64)
            })
            .and_then(|number| i32::try_from(number).ok())
            .filter(|n| n.unsigned_abs() <= 100_000)
            .ok_or_else(|| {
                ToolError::InvalidInput(format!("{key} must be an integer within 100000").into())
            })
    })
}

fn changes_desktop(action: &str) -> bool {
    matches!(
        action,
        "mouse_move"
            | "mouse_click"
            | "left_click"
            | "right_click"
            | "middle_click"
            | "double_click"
            | "triple_click"
            | "left_click_drag"
            | "left_mouse_down"
            | "left_mouse_up"
            | "type"
            | "key"
            | "key_down"
            | "key_up"
            | "hold_key"
            | "scroll"
            | "write_clipboard"
            | "open_application"
    )
}
