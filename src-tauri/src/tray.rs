//! macOS tray icon, popover show/hide, blur-grace, and staying alive
//! while that popover is hidden.

use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Instant;

#[cfg(target_os = "macos")]
use objc2_foundation::{NSProcessInfo, NSString};
use tauri::image::Image;
use tauri::tray::{MouseButton, MouseButtonState, TrayIcon, TrayIconBuilder, TrayIconEvent};
use tauri::{
    App, AppHandle, Emitter, Manager, PhysicalPosition, Position, Rect, Size, WebviewWindow,
};
use tauri_plugin_global_shortcut::{Code, GlobalShortcutExt as _, Shortcut};
use tokio::sync::Notify;

/// Skip hide-on-blur for this long after a tray click shows the window.
/// macOS focuses out immediately after that show.
const TRAY_SHOW_BLUR_GRACE_MS: u64 = 500;

/// Ignore a tray mouse-up that arrives this soon after hide-on-blur.
/// macOS 27 gives the status item key focus on mouse-down, so blur
/// hides the popover ~80ms before the mouse-up that would toggle it.
const TRAY_CLICK_CLOSE_GRACE_MS: u64 = 250;

/// Stored in a timestamp atomic that has never been written.
const NEVER: u64 = u64::MAX;

/// What the tray icon shows. Chosen by the poller, drawn here.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TrayIconKind {
    Default,
    Warn,
    Crit,
    Restart,
}

/// Tray PNGs, decoded once at startup.
struct TrayIcons {
    default: Image<'static>,
    warn: Image<'static>,
    crit: Image<'static>,
    restart: Image<'static>,
}

#[derive(Debug, thiserror::Error)]
enum IconDecodeError {
    #[error("failed to decode tray PNG")]
    Png(#[from] png::DecodingError),
    #[error("tray PNG dimensions exceed memory limits")]
    TooLarge,
    #[error("unsupported tray PNG color type: {0:?}")]
    UnsupportedColorType(png::ColorType),
}

impl TrayIcons {
    fn decode() -> Result<Self, IconDecodeError> {
        Ok(Self {
            default: decode_png(include_bytes!("../icons/tray-default.png"))?,
            warn: decode_png(include_bytes!("../icons/tray-warn.png"))?,
            crit: decode_png(include_bytes!("../icons/tray-crit.png"))?,
            restart: decode_png(include_bytes!("../icons/tray-restart.png"))?,
        })
    }

    /// The image for `kind` and whether macOS should tint it as a
    /// template (only the monochrome default icon).
    fn get(&self, kind: TrayIconKind) -> (&Image<'static>, bool) {
        match kind {
            TrayIconKind::Default => (&self.default, true),
            TrayIconKind::Warn => (&self.warn, false),
            TrayIconKind::Crit => (&self.crit, false),
            TrayIconKind::Restart => (&self.restart, false),
        }
    }
}

/// Decode an embedded PNG into an owned 4-byte-per-pixel RGBA [`Image`] using
/// `png` directly (already linked by `tray-icon` and `muda`) so the build does
/// not pull in the full `image` crate and its color-management stack.
fn decode_png(bytes: &[u8]) -> Result<Image<'static>, IconDecodeError> {
    let mut decoder = png::Decoder::new(std::io::Cursor::new(bytes));
    decoder.set_transformations(
        png::Transformations::EXPAND | png::Transformations::STRIP_16 | png::Transformations::ALPHA,
    );
    let mut reader = decoder.read_info()?;
    let buf_size = reader
        .output_buffer_size()
        .ok_or(IconDecodeError::TooLarge)?;
    let mut buf = vec![0; buf_size];
    let info = reader.next_frame(&mut buf)?;
    buf.truncate(info.buffer_size());

    // `EXPAND | STRIP_16 | ALPHA` turns RGB and indexed images into `Rgba`,
    // but leaves grayscale images as 2-byte `GrayscaleAlpha`. Expand those so
    // `tauri::image::Image::new_owned` always receives 4-byte RGBA pixels.
    let rgba = match info.color_type {
        png::ColorType::Rgba => buf,
        png::ColorType::GrayscaleAlpha => {
            let mut out = Vec::with_capacity(buf.len() * 2);
            for &[l, a] in buf.as_chunks::<2>().0 {
                out.extend_from_slice(&[l, l, l, a]);
            }
            out
        }
        other => return Err(IconDecodeError::UnsupportedColorType(other)),
    };
    Ok(Image::new_owned(rgba, info.width, info.height))
}

fn tooltip(kind: TrayIconKind) -> &'static str {
    match kind {
        TrayIconKind::Default => "Observer Ward — all clear",
        TrayIconKind::Warn => "Observer Ward — warning",
        TrayIconKind::Crit => "Observer Ward — critical",
        TrayIconKind::Restart => "Observer Ward — restart detected",
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TrayLeftClickAction {
    Show,
    Hide,
    AlreadyClosed,
}

/// Milliseconds between two readings of the monotonic clock, or `None`
/// when `then` was never recorded.
fn since(now_ms: u64, then_ms: u64) -> Option<u64> {
    (then_ms != NEVER).then(|| now_ms.saturating_sub(then_ms))
}

fn tray_left_click_action(
    window_visible: bool,
    now_ms: u64,
    last_blur_hide_ms: u64,
) -> TrayLeftClickAction {
    if window_visible {
        return TrayLeftClickAction::Hide;
    }
    match since(now_ms, last_blur_hide_ms) {
        Some(elapsed) if elapsed < TRAY_CLICK_CLOSE_GRACE_MS => TrayLeftClickAction::AlreadyClosed,
        Some(_) | None => TrayLeftClickAction::Show,
    }
}

fn should_skip_blur_hide(now_ms: u64, last_tray_show_ms: u64, native_dialog_open: bool) -> bool {
    // A native panel (file picker) takes key focus from the popover; hiding
    // then would dismiss the form the user is filling in.
    native_dialog_open
        || since(now_ms, last_tray_show_ms).is_some_and(|elapsed| elapsed < TRAY_SHOW_BLUR_GRACE_MS)
}

/// Physical pixels of the status item that was clicked.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct TrayIconRect {
    x: i32,
    /// Top edge. On a macOS menu bar this is near zero.
    y: i32,
    width: i32,
}

/// Physical pixels of the popover's outer frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct PopoverSize {
    width: i32,
    height: i32,
}

/// Read the status-item rectangle from a tray click.
///
/// tray-icon 0.25 reports a physical rectangle, and Tauri stores it as
/// `Position::Physical` / `Size::Physical`. A logical rectangle is not
/// produced on this path. Returning `None` skips placement instead of
/// guessing a scale factor.
fn tray_icon_rect(rect: &Rect) -> Option<TrayIconRect> {
    let (x, y) = match rect.position {
        Position::Physical(position) => (position.x, position.y),
        Position::Logical(_) => return None,
    };
    let width = match rect.size {
        Size::Physical(size) => i32::try_from(size.width).ok()?,
        Size::Logical(_) => return None,
    };
    Some(TrayIconRect { x, y, width })
}

/// Physical-pixel bounds and scale factor of the monitor holding the tray icon.
#[derive(Debug, Clone, Copy, PartialEq)]
struct MonitorBounds {
    left: i32,
    right: i32,
    top: i32,
    bottom: i32,
    scale_factor: f64,
}

/// Logical screen-edge margin (pt) when clamping the popover horizontally.
const EDGE_MARGIN_LOGICAL: f64 = 8.0;

/// Top-left of a popover centered on a menu-bar icon, clamped horizontally
/// inside `bounds` (with a small inset) so a status icon near the right edge
/// of the menu bar never clips the popover off-screen.
///
/// The rect is already global physical pixels, so no monitor origin is added.
/// When `icon.y - popover.height` would sit above `bounds.top` (or overflow),
/// the top is pinned to the icon so the popover hangs downward.
fn popover_origin(
    icon: TrayIconRect,
    popover: PopoverSize,
    bounds: Option<MonitorBounds>,
) -> (i32, i32) {
    let centered = icon
        .x
        .saturating_add(icon.width / 2)
        .saturating_sub(popover.width / 2);
    let x = match bounds {
        Some(b) => {
            #[expect(
                clippy::cast_possible_truncation,
                reason = "small positive logical margin scaled by display DPI fits easily in i32"
            )]
            let margin = (EDGE_MARGIN_LOGICAL * b.scale_factor.max(1.0)).round() as i32;
            let min_x = b.left.saturating_add(margin);
            let max_x = b.right.saturating_sub(popover.width).saturating_sub(margin);
            if max_x <= min_x {
                let raw_max = b.right.saturating_sub(popover.width);
                if raw_max <= b.left {
                    b.left
                } else {
                    centered.clamp(b.left, raw_max)
                }
            } else {
                centered.clamp(min_x, max_x)
            }
        }
        None => centered,
    };
    let top_edge = bounds.map_or(0, |b| b.top);
    let y = match icon.y.checked_sub(popover.height) {
        Some(y) if y >= top_edge => y,
        Some(_) | None => icon.y,
    };
    (x, y)
}

fn monitor_bounds_for_icon(window: &WebviewWindow, icon: TrayIconRect) -> Option<MonitorBounds> {
    let icon_center_x = icon.x.saturating_add(icon.width / 2);
    let to_bounds = |monitor: &tauri::Monitor| -> Option<MonitorBounds> {
        let left = monitor.position().x;
        let top = monitor.position().y;
        let width = i32::try_from(monitor.size().width).ok()?;
        let height = i32::try_from(monitor.size().height).ok()?;
        Some(MonitorBounds {
            left,
            right: left.saturating_add(width),
            top,
            bottom: top.saturating_add(height),
            scale_factor: monitor.scale_factor(),
        })
    };
    if let Ok(monitors) = window.available_monitors() {
        // Match both X and Y so vertically stacked displays of different widths
        // resolve to the monitor that actually contains the tray icon.
        for monitor in &monitors {
            if let Some(bounds) = to_bounds(monitor)
                && icon_center_x >= bounds.left
                && icon_center_x < bounds.right
                && icon.y >= bounds.top
                && icon.y < bounds.bottom
            {
                return Some(bounds);
            }
        }
    }
    window
        .current_monitor()
        .ok()
        .flatten()
        .and_then(|m| to_bounds(&m))
}

#[expect(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "positive popover pixel dimensions rescaled by display DPI remain positive and fit u32"
)]
fn scale_popover_for_target(
    outer: tauri::PhysicalSize<u32>,
    current_scale: f64,
    target_scale: f64,
) -> Option<PopoverSize> {
    if current_scale <= 0.0 || target_scale <= 0.0 || (current_scale - target_scale).abs() < 1e-6 {
        return popover_size(outer.width, outer.height);
    }
    let ratio = target_scale / current_scale;
    let w = (f64::from(outer.width) * ratio).round() as u32;
    let h = (f64::from(outer.height) * ratio).round() as u32;
    popover_size(w, h)
}

fn popover_size(outer_width: u32, outer_height: u32) -> Option<PopoverSize> {
    Some(PopoverSize {
        width: i32::try_from(outer_width).ok()?,
        height: i32::try_from(outer_height).ok()?,
    })
}

/// Place the popover centered on the icon. A failure leaves it where it is
/// and still lets the caller show it: placement must not take the process down.
fn place_popover(window: &WebviewWindow, icon: TrayIconRect) {
    let outer = match window.outer_size() {
        Ok(outer) => outer,
        Err(e) => {
            tracing::warn!("failed to read popover size: {e}");
            return;
        }
    };
    let bounds = monitor_bounds_for_icon(window, icon);
    let current_scale = window.scale_factor().unwrap_or(1.0);
    let target_scale = bounds.map_or(current_scale, |b| b.scale_factor);
    let Some(popover) = scale_popover_for_target(outer, current_scale, target_scale) else {
        tracing::warn!("popover size does not fit in a screen coordinate");
        return;
    };
    let (x, y) = popover_origin(icon, popover, bounds);
    if let Err(e) = window.set_position(PhysicalPosition::new(x, y)) {
        tracing::warn!("failed to position window: {e}");
    }
}

/// Tray handle plus the click/blur bookkeeping, managed as Tauri state.
///
/// Timestamps are milliseconds since `epoch`, a monotonic `Instant`. Wall
/// clock time would let an NTP step or sleep/wake adjustment backwards
/// keep the grace windows open, swallowing clicks until it caught up.
pub(crate) struct TrayState {
    /// Behind a mutex so the icon, template flag and tooltip of one update
    /// are applied together, never interleaved with another update.
    icon: Mutex<TrayIcon>,
    icons: TrayIcons,
    epoch: Instant,
    /// Set when a tray click resets the icon, so the poller re-applies
    /// the current level even if it has not changed.
    icon_reset: AtomicBool,
    /// When a tray click last showed the window. The blur handler skips
    /// hide events within a short grace period after it.
    last_tray_show_ms: AtomicU64,
    /// When hide-on-blur last ran. Used to ignore the trailing tray
    /// mouse-up after macOS 27 steals key focus on mouse-down.
    last_blur_hide_ms: AtomicU64,
    /// Number of native dialogs opened from the popover that are still on
    /// screen. A count, not a flag, so closing one of two overlapping
    /// dialogs does not re-enable hide-on-blur under the other. Changed
    /// only through [`NativeDialogGuard`].
    native_dialogs_open: AtomicUsize,
    /// Last tray-icon rectangle clicked, so `resize_window` can re-anchor a
    /// visible popover if its height changes (e.g. on a bottom menu bar).
    last_icon: Mutex<Option<TrayIconRect>>,
    /// Shared visibility flag and poller wake handle so global shortcuts can
    /// toggle the popover with the exact same semantics as a tray click.
    is_visible: Arc<AtomicBool>,
    wake: Arc<Notify>,
}

impl TrayState {
    fn now_ms(&self) -> u64 {
        u64::try_from(self.epoch.elapsed().as_millis()).unwrap_or(NEVER - 1)
    }

    /// Draw `kind` on the tray icon.
    pub(crate) fn show_kind(&self, kind: TrayIconKind) {
        let (image, is_template) = self.icons.get(kind);
        let tray = self.icon.lock().unwrap_or_else(PoisonError::into_inner);

        if let Err(e) = tray.set_icon(Some(image.clone())) {
            tracing::warn!("failed to set tray icon: {e}");
        }
        if let Err(e) = tray.set_icon_as_template(is_template) {
            tracing::warn!("failed to set tray icon template flag: {e}");
        }
        if let Err(e) = tray.set_tooltip(Some(tooltip(kind))) {
            tracing::warn!("failed to set tray tooltip: {e}");
        }
    }

    /// True once after each tray click reset the icon.
    pub(crate) fn take_icon_reset(&self) -> bool {
        self.icon_reset.swap(false, Ordering::AcqRel)
    }
}

/// Keeps the popover from hiding on blur while a native dialog is open.
/// Clears the flag on drop, so an early return or a cancelled command
/// future cannot leave hide-on-blur disabled.
pub(crate) struct NativeDialogGuard(AppHandle);

impl NativeDialogGuard {
    pub(crate) fn open(app: &AppHandle) -> Self {
        if let Some(state) = app.try_state::<TrayState>() {
            state.native_dialogs_open.fetch_add(1, Ordering::Relaxed);
        }
        Self(app.clone())
    }
}

impl Drop for NativeDialogGuard {
    fn drop(&mut self) {
        if let Some(state) = self.0.try_state::<TrayState>() {
            // Saturating: TrayState is managed before any command can run,
            // so open and drop always see it, but never wrap on a mismatch.
            // The closure always returns Some, so the update cannot fail.
            let _always_ok =
                state
                    .native_dialogs_open
                    .try_update(Ordering::Relaxed, Ordering::Relaxed, |n| {
                        Some(n.saturating_sub(1))
                    });
        }
    }
}

/// Re-anchor `window` to the last clicked tray icon when it is visible, so
/// a deferred render that changes popover height keeps bottom-edge placement
/// aligned.
pub(crate) fn reanchor_popover(window: &WebviewWindow) {
    if !window.is_visible().unwrap_or(false) {
        return;
    }
    let Some(state) = window.app_handle().try_state::<TrayState>() else {
        return;
    };
    let icon = *state
        .last_icon
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    if let Some(icon) = icon {
        place_popover(window, icon);
    }
}

/// Keeps the process ineligible for automatic termination.
///
/// One unpaired `disableAutomaticTermination:` for the process
/// lifetime. `AppKit` turns that support on for an ordered-out window,
/// and setting `automaticTerminationSupportEnabled` to false is a
/// no-op. The counter is recorded before support is enabled and
/// applies once it is.
///
/// <https://developer.apple.com/documentation/foundation/processinfo/disableautomatictermination(_:)>
#[cfg(target_os = "macos")]
pub(crate) fn disable_automatic_termination() {
    let reason = NSString::from_str("hidden tray popover");
    NSProcessInfo::processInfo().disableAutomaticTermination(&reason);
}

pub(crate) fn setup_tray_and_window(
    app: &App,
    is_visible: &Arc<AtomicBool>,
    wake: &Arc<Notify>,
) -> Result<(), Box<dyn std::error::Error>> {
    let icons = TrayIcons::decode()?;

    // Do not attach an NSMenu to the status item. On macOS 27 AppKit
    // swallows mouse events while a menu is attached, so every click
    // only opens that menu and the popover never appears. Quit lives
    // in the popover footer instead. See tauri-apps/tray-icon#355.
    let tray_visible = Arc::clone(is_visible);
    let tray_wake = Arc::clone(wake);
    let tray = TrayIconBuilder::new()
        .icon(icons.default.clone())
        .icon_as_template(true)
        .tooltip(tooltip(TrayIconKind::Default))
        .on_tray_icon_event(move |tray, event| {
            if let TrayIconEvent::Click {
                button: MouseButton::Left,
                button_state: MouseButtonState::Up,
                rect,
                ..
            } = event
            {
                handle_tray_left_click(
                    tray.app_handle(),
                    &tray_visible,
                    &tray_wake,
                    tray_icon_rect(&rect),
                );
            }
        })
        .build(app)?;

    app.manage(TrayState {
        icon: Mutex::new(tray),
        icons,
        epoch: Instant::now(),
        icon_reset: AtomicBool::new(false),
        last_tray_show_ms: AtomicU64::new(NEVER),
        last_blur_hide_ms: AtomicU64::new(NEVER),
        native_dialogs_open: AtomicUsize::new(0),
        last_icon: Mutex::new(None),
        is_visible: Arc::clone(is_visible),
        wake: Arc::clone(wake),
    });

    let blur_handle = app.handle().clone();
    let blur_visible = Arc::clone(is_visible);
    let blur_wake = Arc::clone(wake);
    if let Some(window) = app.get_webview_window("main") {
        let w = window.clone();
        window.on_window_event(move |event| {
            if let tauri::WindowEvent::Focused(false) = event {
                handle_window_blur(&blur_handle, &w, &blur_visible, &blur_wake);
            }
        });
    }

    Ok(())
}

/// Toggle the popover from a global keyboard shortcut. Reuses the last clicked
/// tray-icon anchor when known, or anchors near the top-right of the primary
/// monitor before the tray icon has ever been clicked.
pub(crate) fn toggle_popover(app: &AppHandle) {
    let Some(window) = app.get_webview_window("main") else {
        return;
    };
    let Some(state) = app.try_state::<TrayState>() else {
        return;
    };
    if window.is_visible().unwrap_or(false) {
        hide_tray_window(&window, &state.is_visible, &state.wake);
        return;
    }
    let last_icon = *state
        .last_icon
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    let (anchor, remember) = match last_icon {
        Some(icon) => (Some(icon), true),
        None => (fallback_top_right_anchor(&window), false),
    };
    show_tray_window(
        &state,
        &window,
        &state.is_visible,
        &state.wake,
        anchor,
        remember,
    );
}

#[expect(
    clippy::cast_possible_truncation,
    reason = "small logical pixel offsets scaled by display DPI fit easily in i32"
)]
fn fallback_top_right_anchor(window: &WebviewWindow) -> Option<TrayIconRect> {
    let monitor = window.primary_monitor().ok().flatten()?;
    let work = monitor.work_area();
    let scale = monitor.scale_factor().max(1.0);
    let width = i32::try_from(work.size.width).ok()?;
    let right = work.position.x.saturating_add(width);
    let inset_x = (48.0 * scale).round() as i32;
    let icon_w = (32.0 * scale).round() as i32;
    Some(TrayIconRect {
        x: right.saturating_sub(inset_x),
        y: work.position.y,
        width: icon_w,
    })
}

fn is_function_key(code: Code) -> bool {
    matches!(
        code,
        Code::F1
            | Code::F2
            | Code::F3
            | Code::F4
            | Code::F5
            | Code::F6
            | Code::F7
            | Code::F8
            | Code::F9
            | Code::F10
            | Code::F11
            | Code::F12
            | Code::F13
            | Code::F14
            | Code::F15
            | Code::F16
            | Code::F17
            | Code::F18
            | Code::F19
            | Code::F20
            | Code::F21
            | Code::F22
            | Code::F23
            | Code::F24
    )
}

/// Parse `raw` as a global shortcut, rejecting bare non-function keys (such as
/// `"O"` or `"Space"`) that would hijack typing system-wide.
pub(crate) fn parse_safe_global_shortcut(
    raw: &str,
) -> Result<Shortcut, tauri_plugin_global_shortcut::Error> {
    let parsed = raw
        .parse::<Shortcut>()
        .map_err(|e| tauri_plugin_global_shortcut::Error::GlobalHotkey(e.to_string()))?;
    if parsed.mods.is_empty() && !is_function_key(parsed.key) {
        return Err(tauri_plugin_global_shortcut::Error::GlobalHotkey(
            "shortcut must include a modifier key (e.g. CmdOrCtrl+Shift+O) or use a function key"
                .to_string(),
        ));
    }
    Ok(parsed)
}

/// Replace any active global shortcut with `shortcut` (or unregister all when
/// `None`). Parses and validates `shortcut` first; if registering the new
/// shortcut fails (e.g. already taken by another app), restores `previous` so
/// an existing working hotkey is never left dead.
///
/// # Errors
///
/// Returns a [`tauri_plugin_global_shortcut::Error`] if `shortcut` cannot be
/// parsed, lacks a modifier key, or the OS refuses registration.
pub(crate) fn apply_global_shortcut(
    app: &AppHandle,
    shortcut: Option<&str>,
    previous: Option<&str>,
) -> Result<(), tauri_plugin_global_shortcut::Error> {
    let parsed = shortcut
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(parse_safe_global_shortcut)
        .transpose()?;
    let manager = app.global_shortcut();
    manager.unregister_all()?;
    if let Some(hotkey) = parsed
        && let Err(err) = manager.register(hotkey)
    {
        if let Some(prev) = previous
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .and_then(|s| parse_safe_global_shortcut(s).ok())
        {
            let _ = manager.register(prev);
        }
        return Err(err);
    }
    Ok(())
}

fn handle_tray_left_click(
    app: &AppHandle,
    visible: &AtomicBool,
    wake: &Notify,
    icon: Option<TrayIconRect>,
) {
    let Some(window) = app.get_webview_window("main") else {
        return;
    };
    let Some(state) = app.try_state::<TrayState>() else {
        return;
    };
    let window_visible = window.is_visible().unwrap_or(false);
    let last_blur = state.last_blur_hide_ms.load(Ordering::Relaxed);

    match tray_left_click_action(window_visible, state.now_ms(), last_blur) {
        TrayLeftClickAction::Hide => hide_tray_window(&window, visible, wake),
        TrayLeftClickAction::AlreadyClosed => {}
        TrayLeftClickAction::Show => show_tray_window(&state, &window, visible, wake, icon, true),
    }
}

fn hide_tray_window(window: &WebviewWindow, visible: &AtomicBool, wake: &Notify) {
    if let Err(e) = window.hide() {
        tracing::warn!("failed to hide window: {e}");
    }
    if let Err(e) = window.emit("popover-visibility", false) {
        tracing::warn!("failed to emit popover-visibility(false): {e}");
    }
    visible.store(false, Ordering::Release);
    wake.notify_one();
}

/// Show the popover. Opening it acknowledges the current state, so the
/// icon drops back to the default until the poller sees a new level.
fn show_tray_window(
    state: &TrayState,
    window: &WebviewWindow,
    visible: &AtomicBool,
    wake: &Notify,
    icon: Option<TrayIconRect>,
    remember_anchor: bool,
) {
    state.show_kind(TrayIconKind::Default);
    state.icon_reset.store(true, Ordering::Release);
    state
        .last_tray_show_ms
        .store(state.now_ms(), Ordering::Relaxed);

    match icon {
        Some(icon) => {
            if remember_anchor {
                *state
                    .last_icon
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner) = Some(icon);
            }
            place_popover(window, icon);
        }
        None => {
            tracing::warn!("tray click had no physical icon rect; leaving the popover where it is");
        }
    }

    if let Err(e) = window.emit("popover-visibility", true) {
        tracing::warn!("failed to emit popover-visibility(true): {e}");
    }
    if let Err(e) = window.show() {
        tracing::warn!("failed to show window: {e}");
    }
    if let Err(e) = window.set_focus() {
        tracing::warn!("failed to focus window: {e}");
    }
    visible.store(true, Ordering::Release);
    wake.notify_one();
}

fn handle_window_blur(
    app: &AppHandle,
    window: &WebviewWindow,
    visible: &AtomicBool,
    wake: &Notify,
) {
    if !visible.load(Ordering::Acquire) {
        return;
    }
    if let Some(state) = app.try_state::<TrayState>() {
        let now = state.now_ms();
        let shown_at = state.last_tray_show_ms.load(Ordering::Relaxed);
        let dialog_open = state.native_dialogs_open.load(Ordering::Relaxed) > 0;
        if should_skip_blur_hide(now, shown_at, dialog_open) {
            return;
        }
        state.last_blur_hide_ms.store(now, Ordering::Relaxed);
    }
    hide_tray_window(window, visible, wake);
}

#[cfg(test)]
mod tests {
    #[cfg(target_os = "macos")]
    use super::disable_automatic_termination;
    use super::{
        MonitorBounds, NEVER, PopoverSize, TRAY_CLICK_CLOSE_GRACE_MS, TRAY_SHOW_BLUR_GRACE_MS,
        TrayIconKind, TrayIconRect, TrayIcons, TrayLeftClickAction, decode_png, popover_origin,
        popover_size, should_skip_blur_hide, tray_icon_rect, tray_left_click_action,
    };
    use tauri::{PhysicalPosition, PhysicalSize, Position, Rect, Size};

    #[cfg(target_os = "macos")]
    #[test]
    fn disable_automatic_termination_returns() {
        // The opt-out counter is a private ivar, so this only checks
        // that the call returns.
        disable_automatic_termination();
    }

    #[test]
    #[expect(
        clippy::expect_used,
        reason = "panicking on failure is standard in tests"
    )]
    fn bundled_tray_icons_decode_as_rgba() {
        let icons = TrayIcons::decode().expect("bundled tray icons decode");
        for kind in [
            TrayIconKind::Default,
            TrayIconKind::Warn,
            TrayIconKind::Crit,
            TrayIconKind::Restart,
        ] {
            let (image, _) = icons.get(kind);
            assert_eq!(image.width(), 64);
            assert_eq!(image.height(), 64);
            assert_eq!(image.rgba().len(), 64 * 64 * 4);
        }
    }

    #[test]
    #[expect(
        clippy::expect_used,
        reason = "panicking on failure is standard in tests"
    )]
    fn decode_png_normalizes_all_color_types_to_rgba() {
        let encode = |color: png::ColorType, palette: Option<&[u8]>, pixels: &[u8]| {
            let mut out = Vec::new();
            let mut encoder = png::Encoder::new(&mut out, 2, 1);
            encoder.set_color(color);
            encoder.set_depth(png::BitDepth::Eight);
            if let Some(palette) = palette {
                encoder.set_palette(palette);
            }
            let mut writer = encoder.write_header().expect("header");
            writer.write_image_data(pixels).expect("data");
            drop(writer);
            out
        };

        let gray =
            decode_png(&encode(png::ColorType::Grayscale, None, &[0x20, 0xF0])).expect("grayscale");
        assert_eq!(
            gray.rgba(),
            &[0x20, 0x20, 0x20, 0xFF, 0xF0, 0xF0, 0xF0, 0xFF]
        );

        let gray_alpha = decode_png(&encode(
            png::ColorType::GrayscaleAlpha,
            None,
            &[0x40, 0x80, 0xCC, 0x00],
        ))
        .expect("grayscale+alpha");
        assert_eq!(
            gray_alpha.rgba(),
            &[0x40, 0x40, 0x40, 0x80, 0xCC, 0xCC, 0xCC, 0x00]
        );

        let rgb = decode_png(&encode(png::ColorType::Rgb, None, &[1, 2, 3, 4, 5, 6])).expect("rgb");
        assert_eq!(rgb.rgba(), &[1, 2, 3, 0xFF, 4, 5, 6, 0xFF]);

        let indexed = decode_png(&encode(
            png::ColorType::Indexed,
            Some(&[10, 20, 30, 40, 50, 60]),
            &[0, 1],
        ))
        .expect("indexed");
        assert_eq!(indexed.rgba(), &[10, 20, 30, 0xFF, 40, 50, 60, 0xFF]);

        assert!(decode_png(b"not a png").is_err());
    }

    #[test]
    fn tray_left_click_hides_when_window_is_visible() {
        assert_eq!(
            tray_left_click_action(true, 10_000, NEVER),
            TrayLeftClickAction::Hide
        );
    }

    #[test]
    fn tray_left_click_shows_when_window_is_hidden() {
        assert_eq!(
            tray_left_click_action(false, 10_000, NEVER),
            TrayLeftClickAction::Show
        );
    }

    #[test]
    fn first_click_right_after_launch_shows() {
        // With a process-relative clock "now" is tiny at startup; a
        // never-recorded blur must not read as "just hidden".
        assert_eq!(
            tray_left_click_action(false, 5, NEVER),
            TrayLeftClickAction::Show
        );
        assert!(!should_skip_blur_hide(5, NEVER, false));
    }

    #[test]
    fn tray_left_click_ignores_reopen_when_blur_just_hid_the_window() {
        // macOS 27 steals key focus on tray mouse-down, so hide-on-blur
        // runs ~80ms before the mouse-up that would otherwise toggle.
        let hidden_at = 10_000;
        let mouse_up = hidden_at + 80;
        assert!(mouse_up - hidden_at < TRAY_CLICK_CLOSE_GRACE_MS);
        assert_eq!(
            tray_left_click_action(false, mouse_up, hidden_at),
            TrayLeftClickAction::AlreadyClosed
        );
    }

    #[test]
    fn tray_left_click_reopens_after_blur_close_grace() {
        let hidden_at = 10_000;
        let later = hidden_at + TRAY_CLICK_CLOSE_GRACE_MS;
        assert_eq!(
            tray_left_click_action(false, later, hidden_at),
            TrayLeftClickAction::Show
        );
    }

    #[test]
    fn blur_hide_is_skipped_within_show_grace() {
        let shown_at = 5_000;
        assert!(should_skip_blur_hide(
            shown_at + TRAY_SHOW_BLUR_GRACE_MS - 1,
            shown_at,
            false
        ));
        assert!(!should_skip_blur_hide(
            shown_at + TRAY_SHOW_BLUR_GRACE_MS,
            shown_at,
            false
        ));
    }

    #[test]
    fn blur_hide_is_skipped_while_native_dialog_is_open() {
        // The file picker steals key focus long after the show grace.
        let shown_at = 5_000;
        let much_later = shown_at + 60_000;
        assert!(should_skip_blur_hide(much_later, shown_at, true));
        assert!(!should_skip_blur_hide(much_later, shown_at, false));
    }

    #[test]
    fn popover_hangs_from_a_top_menu_bar() {
        // Icon frame from the 2026-10-08 death, after the menu bar moved
        // onto the built-in display. Subtracting the popover height would
        // place it above the screen.
        let (x, y) = popover_origin(
            TrayIconRect {
                x: 999,
                y: 4,
                width: 35,
            },
            PopoverSize {
                width: 380,
                height: 120,
            },
            None,
        );
        assert_eq!(x, 999 + 35 / 2 - 380 / 2);
        assert_eq!(y, 4);
    }

    #[test]
    fn popover_clamps_horizontally_and_respects_monitor_top() {
        let screen = MonitorBounds {
            left: 0,
            right: 2560,
            top: 0,
            bottom: 1440,
            scale_factor: 2.0,
        };
        let popover = PopoverSize {
            width: 800,
            height: 400,
        };
        // Icon near the right edge of a 2x Retina menu bar: clamped with 16px (8pt) margin.
        let (x, _) = popover_origin(
            TrayIconRect {
                x: 2450,
                y: 4,
                width: 40,
            },
            popover,
            Some(screen),
        );
        assert_eq!(x, 2560 - 800 - 16);

        // Icon near the left edge of a 1x secondary display with negative origin.
        let left_display = MonitorBounds {
            left: -1920,
            right: 0,
            top: 0,
            bottom: 1080,
            scale_factor: 1.0,
        };
        let (x, _) = popover_origin(
            TrayIconRect {
                x: -1900,
                y: 4,
                width: 40,
            },
            popover,
            Some(left_display),
        );
        assert_eq!(x, -1920 + 8);

        // Lower stacked display (top = 1080): popover hangs down below its menu bar
        // instead of overflowing upward into the upper display.
        let lower_display = MonitorBounds {
            left: 0,
            right: 1920,
            top: 1080,
            bottom: 2160,
            scale_factor: 1.0,
        };
        let (_, y) = popover_origin(
            TrayIconRect {
                x: 900,
                y: 1084,
                width: 30,
            },
            popover,
            Some(lower_display),
        );
        assert_eq!(y, 1084);

        // Narrower monitor than popover falls back to the monitor's left edge.
        let (x, _) = popover_origin(
            TrayIconRect {
                x: 100,
                y: 4,
                width: 20,
            },
            popover,
            Some(MonitorBounds {
                left: 50,
                right: 400,
                top: 0,
                bottom: 900,
                scale_factor: 1.0,
            }),
        );
        assert_eq!(x, 50);
    }

    #[test]
    fn popover_sits_above_an_icon_when_there_is_room() {
        let (x, y) = popover_origin(
            TrayIconRect {
                x: 1_000,
                y: 800,
                width: 36,
            },
            PopoverSize {
                width: 380,
                height: 120,
            },
            None,
        );
        assert_eq!(x, 1_000 + 36 / 2 - 380 / 2);
        assert_eq!(y, 800 - 120);
    }

    #[test]
    fn popover_touches_the_top_when_it_fits_exactly() {
        let (_, y) = popover_origin(
            TrayIconRect {
                x: 0,
                y: 120,
                width: 10,
            },
            PopoverSize {
                width: 10,
                height: 120,
            },
            None,
        );
        assert_eq!(y, 0);
    }

    #[test]
    fn popover_origin_does_not_panic_when_subtraction_overflows() {
        let (_, y) = popover_origin(
            TrayIconRect {
                x: i32::MAX,
                y: i32::MIN,
                width: i32::MAX,
            },
            PopoverSize {
                width: i32::MAX,
                height: 1,
            },
            None,
        );
        assert_eq!(y, i32::MIN);
    }

    #[test]
    fn tray_icon_rect_reads_a_physical_click() {
        let rect = Rect {
            position: Position::Physical(PhysicalPosition::new(999, 4)),
            size: Size::Physical(PhysicalSize::new(35, 29)),
        };
        assert_eq!(
            tray_icon_rect(&rect),
            Some(TrayIconRect {
                x: 999,
                y: 4,
                width: 35,
            })
        );
    }

    #[test]
    fn tray_icon_rect_rejects_a_logical_rect() {
        let rect = Rect {
            position: Position::Logical(tauri::LogicalPosition::new(10.0, 4.0)),
            size: Size::Physical(PhysicalSize::new(35, 29)),
        };
        assert_eq!(tray_icon_rect(&rect), None);
    }

    #[test]
    fn tray_icon_rect_rejects_a_width_that_does_not_fit_i32() {
        let rect = Rect {
            position: Position::Physical(PhysicalPosition::new(0, 0)),
            size: Size::Physical(PhysicalSize::new(u32::MAX, 1)),
        };
        assert_eq!(tray_icon_rect(&rect), None);
    }

    #[test]
    fn global_shortcut_requires_modifier_or_function_key() {
        assert!(super::parse_safe_global_shortcut("CmdOrCtrl+Shift+O").is_ok());
        assert!(super::parse_safe_global_shortcut("F12").is_ok());
        assert!(super::parse_safe_global_shortcut("O").is_err());
        assert!(super::parse_safe_global_shortcut("Space").is_err());
    }

    #[test]
    fn popover_size_rejects_a_dimension_that_does_not_fit_i32() {
        assert_eq!(
            popover_size(380, 120).map(|size| (size.width, size.height)),
            Some((380, 120))
        );
        assert!(popover_size(u32::MAX, 120).is_none());
    }
}
