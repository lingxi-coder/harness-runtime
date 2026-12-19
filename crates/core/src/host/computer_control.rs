//! `ComputerControl` — screen-capture + input-automation seam (M8-P10).
//!
//! Implemented natively per platform: a desktop automation backend, or
//! Swift/Kotlin via `UniFFI` on mobile (the callback-interface annotations land
//! in P12). The `tool-computer-use` tool (P11b) routes through this trait, so
//! Rust drives the host's screen + input without knowing the backend.
//!
//! Contract alignment (parity with claude-code's `@ant/computer-use-mcp` /
//! `executor.ts`): every action the real product exposes has a method here.
//! Actions a given backend can't perform default to
//! [`ComputerError::Unsupported`] via a provided trait-method body, so a
//! partial implementor (or a future mobile `UniFFI` impl) only needs to
//! override what it actually supports — adding a method here never breaks an
//! existing implementor.

use async_trait::async_trait;
use thiserror::Error;

/// Shared key identities for host grants, held-input tracking and platform parsing.
pub fn canonical_computer_key(key: &str) -> String {
    match key.to_ascii_lowercase().as_str() {
        "command" | "meta" | "super" | "win" | "windows" => "cmd".into(),
        "control" => "ctrl".into(),
        "option" | "opt" => "alt".into(),
        "enter" => "return".into(),
        "esc" => "escape".into(),
        "spacebar" | " " => "space".into(),
        "del" => "delete".into(),
        "uparrow" => "up".into(),
        "downarrow" => "down".into(),
        "leftarrow" => "left".into(),
        "rightarrow" => "right".into(),
        "page_up" => "pageup".into(),
        "page_down" => "pagedown".into(),
        "caps_lock" => "capslock".into(),
        _ => key.to_ascii_lowercase(),
    }
}

/// The display and window protocols both size the physical source image using
/// 28 px tiles and a 1568 px / 1568 token budget, before request-specific scale.
#[must_use]
pub fn computer_image_dimensions(width: u32, height: u32) -> (u32, u32) {
    let tiles = |w: u32, h: u32| u64::from(w.div_ceil(28)) * u64::from(h.div_ceil(28));
    if width == 0 || height == 0 {
        return (width, height);
    }
    if width <= 1568 && height <= 1568 && tiles(width, height) <= 1568 {
        return (width, height);
    }
    if height > width {
        let (w, h) = computer_image_dimensions(height, width);
        return (h, w);
    }
    let ratio = f64::from(width) / f64::from(height);
    let (mut low, mut high) = (1, width);
    loop {
        if low + 1 == high {
            return (low, ((f64::from(low) / ratio).round() as u32).max(1));
        }
        let mid = low + (high - low) / 2;
        let h = ((f64::from(mid) / ratio).round() as u32).max(1);
        if mid <= 1568 && tiles(mid, h) <= 1568 {
            low = mid;
        } else {
            high = mid;
        }
    }
}

/// A captured screen image (PNG-encoded) plus its pixel dimensions. Reused for
/// both `screenshot` (full display) and `zoom` (region capture) — parity with
/// upstream's shared `ScreenshotResult` shape.
#[derive(Debug, Clone)]
pub struct Screenshot {
    /// Image width in pixels.
    pub width: u32,
    /// Image height in pixels.
    pub height: u32,
    /// PNG-encoded image bytes.
    pub png_bytes: Vec<u8>,
}

/// Host-only native display capture request. Region uses selected-display logical points (x,y,width,height);
/// output dimensions are the reviewed model image budget.
#[derive(Debug, Clone)]
pub struct FilteredCaptureRequest {
    pub display_id: u32,
    pub source_rect: Option<[f64; 4]>,
    pub output_width: u32,
    pub output_height: u32,
}
#[derive(Debug, Clone)]
pub struct FilteredCapture {
    pub jpeg_bytes: Vec<u8>,
    pub output_width: u32,
    pub output_height: u32,
    pub source_width: u32,
    pub source_height: u32,
    pub geometry: ComputerFrameGeometry,
}

/// Geometry of the selected display in capture pixels and global OS points.
#[derive(Debug, Clone, PartialEq)]
pub struct ComputerFrameGeometry {
    pub display_id: u32,
    pub pixel_width: u32,
    pub pixel_height: u32,
    pub origin_x: f64,
    pub origin_y: f64,
    pub scale: f64,
    pub version: String,
}

#[derive(Debug, Clone, Copy, Default)]
pub struct ComputerBackendCapabilities {
    pub held_keys: bool,
    pub pixel_scroll: bool,
    pub side_buttons: bool,
    pub frame_geometry: bool,
}

/// One connected display (`executor.ts` `listDisplays`/`DisplayGeometry`).
#[derive(Debug, Clone)]
pub struct DisplayInfo {
    /// Backend-assigned display id (stable for the process lifetime).
    pub id: u32,
    /// Human-readable name shown in `switch_display` guidance (e.g. "Built-in
    /// Retina Display").
    pub name: String,
    /// Width in pixels.
    pub width: u32,
    /// Height in pixels.
    pub height: u32,
    /// Whether this is the OS-designated primary/main display.
    pub is_primary: bool,
}

/// One installed or running application (`executor.ts`
/// `InstalledApp`/`RunningApp`/`FrontmostApp`).
#[derive(Debug, Clone)]
pub struct AppInfo {
    /// Bundle identifier (e.g. `com.tinyspeck.slackmacgap`) — the stable,
    /// locale-invariant identity used by the allowlist.
    pub bundle_id: String,
    /// Localized display name (e.g. "Slack").
    pub display_name: String,
}

/// Failure modes for [`ComputerControl`] operations.
#[derive(Debug, Clone, Error)]
pub enum ComputerError {
    /// The OS denied screen-recording / accessibility permission.
    #[error("computer-control permission denied: {0}")]
    PermissionDenied(String),
    /// The operation is not supported on this platform/backend.
    #[error("computer-control unsupported: {0}")]
    Unsupported(String),
    /// Any other backend failure.
    #[error("computer-control error: {0}")]
    Other(String),
}

/// Screen capture + mouse/keyboard automation.
///
/// Coordinates are in screen pixels with the origin at the top-left.
#[async_trait]
pub trait ComputerControl: Send + Sync {
    /// Stable lock directory for the physical desktop controlled by this backend.
    /// A real desktop backend must use an OS-owned identity independent of
    /// application config directories. `None` permits isolated fake backends.
    fn desktop_lock_scope(&self) -> Option<std::path::PathBuf> {
        None
    }
    fn capabilities(&self) -> ComputerBackendCapabilities {
        ComputerBackendCapabilities::default()
    }
    /// Capability of the separate native MCP screenshot/zoom entry point.
    /// Combined/portable screenshot filtering remains independently reported.
    fn supports_native_filtered_capture(&self) -> bool {
        false
    }
    /// Optional native, application-filtered capture at requested dimensions.
    /// `Some` retains the native CGImage/color pipeline through JPEG encoding;
    /// `None` selects the portable authorized-window/mask capture path.
    async fn capture_filtered_display(
        &self,
        _request: &FilteredCaptureRequest,
        _allowed_bundle_ids: &[String],
    ) -> Result<Option<FilteredCapture>, ComputerError> {
        Ok(None)
    }
    /// Optional native JPEG encoder for an already-resized PNG image. macOS
    /// matches the AppKit computer-use pipeline at compression factor 0.75;
    /// `None` preserves the caller's portable encoder on other backends.
    async fn encode_computer_jpeg(
        &self,
        _png_bytes: &[u8],
    ) -> Result<Option<Vec<u8>>, ComputerError> {
        Ok(None)
    }
    /// Install a foreground computer-use abort hook. `false` means the real
    /// hook could not be installed, so the host must retain its Ctrl+C fallback.
    fn register_escape_abort(&self, _callback: std::sync::Arc<dyn Fn() + Send + Sync>) -> bool {
        false
    }
    fn unregister_escape_abort(&self) {}
    /// Suppress abort for the next synthetic Escape press (expires after 100ms).
    fn notify_expected_escape(&self) {}
    /// Whether this backend exposes window-scoped Accessibility operations.
    /// The returned records are native executor data; host/session grants are
    /// enforced by the computer tool before reaching this seam.
    fn supports_app_scoped(&self) -> bool {
        false
    }
    /// A separate optional mechanism: AX-only backends cannot move a window
    /// between Spaces without a verified WindowServer implementation.
    fn supports_app_scoped_space_move(&self) -> bool {
        false
    }
    fn supports_app_scoped_raw_input(&self) -> bool {
        false
    }
    async fn app_scoped(
        &self,
        action: &str,
        app: &str,
        input: &crate::types::utf16_json::Utf16JsonProjection,
    ) -> Result<crate::types::utf16_json::Utf16JsonProjection, ComputerError> {
        let _ = (app, input);
        Err(ComputerError::Unsupported(format!("app_scoped {action}")))
    }
    /// Cancellation-aware native boundary. Backends with queued/blocking AX
    /// work override this and check immediately before every native mutation.
    async fn app_scoped_with_cancel(
        &self,
        action: &str,
        app: &str,
        input: &crate::types::utf16_json::Utf16JsonProjection,
        is_cancelled: std::sync::Arc<dyn Fn() -> bool + Send + Sync>,
    ) -> Result<crate::types::utf16_json::Utf16JsonProjection, ComputerError> {
        if is_cancelled() {
            return Err(ComputerError::Other("computer operation cancelled".into()));
        }
        self.app_scoped(action, app, input).await
    }
    async fn frame_geometry(&self) -> Result<Option<ComputerFrameGeometry>, ComputerError> {
        Ok(None)
    }
    async fn validate_keys(&self, keys: &[String]) -> Result<(), ComputerError> {
        let _ = keys;
        Err(ComputerError::Unsupported("validate_keys".into()))
    }
    async fn key_down(&self, key: String) -> Result<(), ComputerError> {
        let _ = key;
        Err(ComputerError::Unsupported("key_down".into()))
    }
    async fn key_up(&self, key: String) -> Result<(), ComputerError> {
        let _ = key;
        Err(ComputerError::Unsupported("key_up".into()))
    }
    /// Retry release of keys left by a failed compound keyboard operation.
    /// The caller must still own the exclusive desktop lease.
    async fn release_held_keys(&self) -> Result<(), ComputerError> {
        Err(ComputerError::Unsupported("release_held_keys".into()))
    }
    /// Retry all buttons left pressed by an interrupted compound click.
    /// The caller must retain the exclusive desktop lease until this succeeds.
    async fn release_held_buttons(&self) -> Result<(), ComputerError> {
        Err(ComputerError::Unsupported("release_held_buttons".into()))
    }
    async fn key_chord(&self, keys: Vec<String>) -> Result<(), ComputerError> {
        let _ = keys;
        Err(ComputerError::Unsupported("key_chord".into()))
    }
    async fn mouse_click(&self, x: u32, y: u32, button: &str) -> Result<(), ComputerError> {
        match button {
            "left" => self.left_click(x, y).await,
            "right" => self.right_click(x, y).await,
            "middle" => self.middle_click(x, y).await,
            _ => Err(ComputerError::Unsupported(format!("mouse button {button}"))),
        }
    }
    /// Click at the actual cursor without selecting/repositioning a display.
    async fn click_current(&self, button: &str, count: u32) -> Result<(), ComputerError> {
        let (x, y) = self.cursor_position().await?;
        match (button, count) {
            ("left", 2) => self.double_click(x, y).await,
            ("left", 3) => self.triple_click(x, y).await,
            (_, 1) => self.mouse_click(x, y, button).await,
            _ => Err(ComputerError::Unsupported(
                "current cursor click count".into(),
            )),
        }
    }
    /// Scroll at the actual cursor without repositioning it.
    async fn scroll_current(&self, dx: i32, dy: i32, pixels: bool) -> Result<(), ComputerError> {
        let (x, y) = self.cursor_position().await?;
        if pixels {
            self.scroll_pixels(x, y, dx, dy).await
        } else {
            self.scroll(x, y, dx, dy).await
        }
    }
    async fn scroll_pixels(&self, x: u32, y: u32, dx: i32, dy: i32) -> Result<(), ComputerError> {
        let _ = (x, y, dx, dy);
        Err(ComputerError::Unsupported("scroll_pixels".into()))
    }
    /// Capture the current (primary or last-targeted) display.
    async fn screenshot(&self) -> Result<Screenshot, ComputerError>;
    /// Capture capability reported truthfully to the model: native, mask, or none.
    fn screenshot_filtering(&self) -> &'static str {
        "none"
    }
    async fn screenshot_for_apps(&self, _allowed: &[String]) -> Result<Screenshot, ComputerError> {
        self.screenshot().await
    }
    async fn zoom_for_apps(
        &self,
        x: u32,
        y: u32,
        w: u32,
        h: u32,
        _allowed: &[String],
    ) -> Result<Screenshot, ComputerError> {
        self.zoom(x, y, w, h).await
    }
    fn supports_target_application(&self) -> bool {
        false
    }
    async fn screen_locked(&self) -> Result<bool, ComputerError> {
        Ok(false)
    }
    async fn target_application(&self, _x: u32, _y: u32) -> Result<Option<AppInfo>, ComputerError> {
        Err(ComputerError::Unsupported("target_application".into()))
    }
    /// Return the primary display size in pixels `(width, height)`.
    async fn display_size(&self) -> Result<(u32, u32), ComputerError>;
    /// Move the cursor to `(x, y)`.
    async fn mouse_move(&self, x: u32, y: u32) -> Result<(), ComputerError>;
    /// Left-click at `(x, y)`.
    async fn left_click(&self, x: u32, y: u32) -> Result<(), ComputerError>;
    /// Right-click at `(x, y)`.
    async fn right_click(&self, x: u32, y: u32) -> Result<(), ComputerError>;
    /// Double-click at `(x, y)`.
    async fn double_click(&self, x: u32, y: u32) -> Result<(), ComputerError>;
    /// Type a string of text at the current focus.
    async fn type_text(&self, text: String) -> Result<(), ComputerError>;
    /// Press a named key (e.g. `"Return"`, `"cmd+a"`).
    async fn key(&self, key: String) -> Result<(), ComputerError>;
    /// Scroll by `(dx, dy)` ticks at `(x, y)`.
    async fn scroll(&self, x: u32, y: u32, dx: i32, dy: i32) -> Result<(), ComputerError>;

    // ── M8-P11b extensions — full action-set parity ────────────────────────

    /// Middle-click (scroll-wheel click) at `(x, y)`.
    async fn middle_click(&self, x: u32, y: u32) -> Result<(), ComputerError> {
        let _ = (x, y);
        Err(ComputerError::Unsupported("middle_click".into()))
    }
    /// Triple-click at `(x, y)` (selects a line in most text editors).
    async fn triple_click(&self, x: u32, y: u32) -> Result<(), ComputerError> {
        let _ = (x, y);
        Err(ComputerError::Unsupported("triple_click".into()))
    }
    /// Press, move to `to`, and release. `from = None` drags from the current
    /// cursor position (parity with `left_click_drag`'s optional
    /// `start_coordinate`).
    async fn drag(&self, from: Option<(u32, u32)>, to: (u32, u32)) -> Result<(), ComputerError> {
        let _ = (from, to);
        Err(ComputerError::Unsupported("left_click_drag".into()))
    }
    /// Press the left mouse button at the current cursor position and leave
    /// it held (pairs with [`Self::mouse_up`]).
    async fn mouse_down(&self) -> Result<(), ComputerError> {
        Err(ComputerError::Unsupported("left_mouse_down".into()))
    }
    /// Release the left mouse button at the current cursor position.
    async fn mouse_up(&self) -> Result<(), ComputerError> {
        Err(ComputerError::Unsupported("left_mouse_up".into()))
    }
    /// Current cursor position `(x, y)`.
    async fn cursor_position(&self) -> Result<(u32, u32), ComputerError> {
        Err(ComputerError::Unsupported("cursor_position".into()))
    }
    /// Live global desktop coordinates in logical points, independent of the
    /// display selected for capture. `None` preserves older backend behavior.
    async fn global_cursor_position(&self) -> Result<Option<(f64, f64)>, ComputerError> {
        Ok(None)
    }
    /// Press and hold `key` for `duration_ms`, then release
    /// (parity with `holdKey`).
    async fn hold_key(&self, key: String, duration_ms: u64) -> Result<(), ComputerError> {
        let _ = (key, duration_ms);
        Err(ComputerError::Unsupported("hold_key".into()))
    }
    /// Capture a higher-resolution region `(x, y, w, h)` of the most recent
    /// screenshot's coordinate space (parity with `zoom`/`captureRegion`).
    async fn zoom(&self, x: u32, y: u32, w: u32, h: u32) -> Result<Screenshot, ComputerError> {
        let _ = (x, y, w, h);
        Err(ComputerError::Unsupported("zoom".into()))
    }
    /// Read the system clipboard as text.
    async fn read_clipboard(&self) -> Result<String, ComputerError> {
        Err(ComputerError::Unsupported("read_clipboard".into()))
    }
    /// Write text to the system clipboard.
    async fn write_clipboard(&self, text: String) -> Result<(), ComputerError> {
        let _ = text;
        Err(ComputerError::Unsupported("write_clipboard".into()))
    }
    /// Launch/activate an application by display name or bundle id.
    async fn open_application(&self, name_or_bundle_id: String) -> Result<(), ComputerError> {
        let _ = name_or_bundle_id;
        Err(ComputerError::Unsupported("open_application".into()))
    }
    /// Enumerate installed applications (for `request_access`'s app picker).
    async fn list_installed_apps(&self) -> Result<Vec<AppInfo>, ComputerError> {
        Err(ComputerError::Unsupported("list_installed_apps".into()))
    }
    /// Enumerate currently running (foreground) applications.
    async fn list_running_apps(&self) -> Result<Vec<AppInfo>, ComputerError> {
        Err(ComputerError::Unsupported("list_running_apps".into()))
    }
    /// The currently frontmost application, if any.
    async fn frontmost_app(&self) -> Result<Option<AppInfo>, ComputerError> {
        Err(ComputerError::Unsupported("frontmost_app".into()))
    }
    /// Enumerate connected displays (parity with `listDisplays`).
    async fn list_displays(&self) -> Result<Vec<DisplayInfo>, ComputerError> {
        Err(ComputerError::Unsupported("list_displays".into()))
    }
    /// Pin subsequent [`Self::screenshot`]/[`Self::zoom`] captures to the
    /// display with this id (one returned by [`Self::list_displays`]), or
    /// `None` to return to automatic (primary-display) selection. Parity
    /// with `switch_display`: the caller resolves a human-readable monitor
    /// name to an id via `list_displays` first, then pins it here — a
    /// single-display backend (or one with no display-switching concept,
    /// e.g. mobile) can leave this at its default.
    async fn select_display(&self, id: Option<u32>) -> Result<(), ComputerError> {
        let _ = id;
        Err(ComputerError::Unsupported("select_display".into()))
    }
    /// Hide one application's windows (parity with `prepareForAction`'s
    /// pre-action hide sequence).
    async fn hide_app(&self, bundle_id: &str) -> Result<(), ComputerError> {
        let _ = bundle_id;
        Err(ComputerError::Unsupported("hide_app".into()))
    }
    /// Unhide applications hidden during the turn (parity with
    /// `unhideComputerUseApps`, fired at turn-end cleanup).
    async fn unhide_apps(&self, bundle_ids: &[String]) -> Result<(), ComputerError> {
        let _ = bundle_ids;
        Err(ComputerError::Unsupported("unhide_apps".into()))
    }
    /// Whether the OS has granted the permissions automation needs
    /// (Accessibility + Screen Recording on macOS). `None` = the backend
    /// can't introspect this and the caller should just try the action.
    async fn check_os_permissions(&self) -> Option<(bool, bool)> {
        None
    }
    /// Query live permission state without prompting. Effects use this separate
    /// seam so a revoked grant cannot cause repeated OS prompts. `None` means
    /// this backend cannot inspect permissions; its native effect still gates use.
    /// Errors represent an unavailable query, not a confirmed revocation.
    async fn query_os_permissions(&self) -> Result<Option<(bool, bool)>, ComputerError> {
        Ok(None)
    }
}
