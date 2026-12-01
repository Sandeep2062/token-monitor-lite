//! Window lifecycle policy: where the window sits, how big it is, whether it
//! floats, and when it may be shown.
//!
//! Everything here is **pure**. It takes the stored settings and a display's
//! geometry and answers "what should the window do", without touching Slint, a
//! window system, or any platform API. `main.rs` reads the answers and applies
//! them; the platform-specific files report the geometry and whether the call is
//! supported at all.
//!
//! The design rule that shapes the rest: **a window that is hidden must not be
//! rendered, and a disabled surface must do no work**. A policy that says "hidden"
//! therefore also says "stop the render timer", and a policy that says "bubble
//! off" also says "drop its surface" — the caller is never expected to remember
//! that second half. `docs/migration/window-spec.md` records what is verified on
//! which platform.

use serde::{Deserialize, Serialize};

use crate::settings::{TrayContent, WindowBehavior};

/// A rectangle on one display, in physical pixels.
///
/// `x`/`y` are the **outer** top-left (frameless, so outer and inner agree), and
/// `width`/`height` exclude any frame. The whole struct is physical, because that
/// is what `winit` and every platform API below speaks; logical points are a
/// slide rule applied at the edge, not a stored unit.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Rect {
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
}

impl Rect {
    pub fn new(x: i32, y: i32, width: u32, height: u32) -> Self {
        Self {
            x,
            y,
            width,
            height,
        }
    }

    pub fn right(&self) -> i32 {
        self.x
            .saturating_add(i32::try_from(self.width).unwrap_or(i32::MAX))
    }

    pub fn bottom(&self) -> i32 {
        self.y
            .saturating_add(i32::try_from(self.height).unwrap_or(i32::MAX))
    }

    pub fn center(&self) -> (i32, i32) {
        (
            self.x + i32::try_from(self.width).unwrap_or(0) / 2,
            self.y + i32::try_from(self.height).unwrap_or(0) / 2,
        )
    }

    /// Whether a window placed at `self` is at least partly on `display`.
    ///
    /// "Partly" is deliberate: a window dragged half off the right edge is still
    /// usable, so it is restored to a visible position only when no part of it
    /// remains. A fully off-screen window is unrecoverable without this.
    pub fn intersects(&self, display: Rect) -> bool {
        self.x < display.right()
            && self.right() > display.x
            && self.y < display.bottom()
            && self.bottom() > display.y
    }

    /// Clamp a window so it fits entirely inside `display`.
    pub fn clamp_inside(&self, display: Rect) -> Rect {
        let width = self.width.min(display.width.max(1));
        let height = self.height.min(display.height.max(1));
        let max_x = display.right() - i32::try_from(width).unwrap_or(0);
        let max_y = display.bottom() - i32::try_from(height).unwrap_or(0);
        Rect {
            x: self.x.clamp(display.x, max_x.max(display.x)),
            y: self.y.clamp(display.y, max_y.max(display.y)),
            width,
            height,
        }
    }
}

/// Where to place a window.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Placement {
    /// Keep the stored position; it is still on a display.
    Restore,
    /// The stored position is off every display, so put it here instead.
    Recenter(Rect),
    /// No usable stored position and no display to centre on.
    Unchanged,
}

/// What the window does about always-on-top, from [`WindowBehavior`].
///
/// `Desktop` means "pinned behind normal windows", which is not the same as
/// "not on top": it needs a *lower* level, and the caller must be told to use it
/// rather than simply clearing the always-on-top flag.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Stacking {
    AlwaysOnTop,
    Normal,
    Desktop,
}

impl Stacking {
    pub fn from_behavior(behavior: WindowBehavior) -> Self {
        match behavior {
            WindowBehavior::Floating => Self::AlwaysOnTop,
            WindowBehavior::Normal => Self::Normal,
            WindowBehavior::Desktop => Self::Desktop,
        }
    }

    /// The value to write into the Slint `Window.always-on-top` property.
    pub fn always_on_top(self) -> bool {
        matches!(self, Self::AlwaysOnTop)
    }
}

/// Whether a platform can honour a stacking request.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Support {
    Supported,
    /// The platform has the concept but this build does not drive it.
    Unverified(&'static str),
    Unsupported(&'static str),
}

impl Support {
    pub fn is_supported(self) -> bool {
        matches!(self, Self::Supported)
    }
}

/// Window scale, as a multiplier on the logical size.
///
/// The reference stores `zoomFactor` from 0.7 to 1.6 in 0.1 steps; keeping that
/// grid means the same stored file reads the same here.
pub const MIN_SCALE: f32 = 0.7;
pub const MAX_SCALE: f32 = 1.6;
pub const SCALE_STEP: f32 = 0.1;

/// Clamp a scale to the reference's bounds and its 0.1 grid.
pub fn clamp_scale(value: f32) -> f32 {
    if !value.is_finite() {
        return 1.0;
    }
    let stepped = (value / SCALE_STEP).round() * SCALE_STEP;
    stepped.clamp(MIN_SCALE, MAX_SCALE)
}

/// The window size for a logical size and a scale, in physical pixels.
///
/// A zero logical size (an unreadable stored value) yields `None` rather than a
/// degenerate window: the caller keeps the Slint `preferred-width`/`height`.
pub fn scaled_size(logical_width: u32, logical_height: u32, scale: f32) -> Option<(u32, u32)> {
    if logical_width == 0 || logical_height == 0 {
        return None;
    }
    let scale = clamp_scale(scale);
    let width = (logical_width as f32 * scale).round().max(1.0) as u32;
    let height = (logical_height as f32 * scale).round().max(1.0) as u32;
    Some((width, height))
}

/// Decide where to place the window.
///
/// `stored` is the last saved outer position, `displays` every display's
/// rectangle, and `scale` turns the logical size into the physical size the
/// intersection test needs.
pub fn placement(
    stored: Option<(i32, i32)>,
    displays: &[Rect],
    logical_size: (u32, u32),
    scale: f32,
) -> Placement {
    let Some((x, y)) = stored else {
        return match displays.first() {
            Some(display) => Placement::Recenter(centered(*display, logical_size, scale)),
            None => Placement::Unchanged,
        };
    };
    let Some((width, height)) = scaled_size(logical_size.0, logical_size.1, scale) else {
        return Placement::Unchanged;
    };
    let candidate = Rect::new(x, y, width, height);
    if displays
        .iter()
        .any(|display| candidate.intersects(*display))
    {
        return Placement::Restore;
    }
    match displays.first() {
        Some(display) => Placement::Recenter(centered(*display, logical_size, scale)),
        None => Placement::Unchanged,
    }
}

fn centered(display: Rect, logical_size: (u32, u32), scale: f32) -> Rect {
    let (width, height) = scaled_size(logical_size.0, logical_size.1, scale).unwrap_or((1, 1));
    let x = display.x
        + (i32::try_from(display.width).unwrap_or(0) - i32::try_from(width).unwrap_or(0)) / 2;
    let y = display.y
        + (i32::try_from(display.height).unwrap_or(0) - i32::try_from(height).unwrap_or(0)) / 2;
    Rect::new(x, y, width, height).clamp_inside(display)
}

/// Whether the window renders at all.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RenderState {
    /// Mapped and drawing.
    Visible,
    /// Hidden without a tray to return through. Nothing draws, and the window is
    /// the only surface, so the caller must not treat this as "closed to tray".
    Hidden,
}

/// What the window should be doing, given the stored settings and whether this
/// platform can show a tray.
///
/// `tray_available` is the platform answer, not the setting: on a Linux session
/// with no StatusNotifier host there is no icon, and hiding the window would
/// strand the application. The policy therefore refuses to hide in that case even
/// when the setting asks for it.
pub fn render_state(
    hidden_by_user: bool,
    close_to_tray: bool,
    tray_available: bool,
) -> RenderState {
    if hidden_by_user && tray_available && close_to_tray {
        RenderState::Hidden
    } else {
        RenderState::Visible
    }
}

/// The single place the UI reads for "should the render timer run".
///
/// Kept separate from [`render_state`] so a caller cannot draw a visible window
/// while thinking it is hidden, or skip a redraw of a window on screen.
pub fn should_render(state: RenderState) -> bool {
    matches!(state, RenderState::Visible)
}

/// What the tray icon shows, and whether it is shown at all.
///
/// A tray that is disabled does not render a badge and does not refresh: both
/// halves come from here so a disabled tray cannot keep a timer alive.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TrayPolicy {
    pub shown: bool,
    pub content: TrayContent,
}

impl TrayPolicy {
    /// `tray_mode` is the setting; `tray_available` is whether a tray can exist
    /// here at all (see [`crate::tray::tray_capable`]).
    pub fn resolve(tray_mode: bool, tray_available: bool, content: TrayContent) -> Self {
        Self {
            shown: tray_mode && tray_available,
            content,
        }
    }

    /// Whether the badge must be regenerated. A hidden tray never does.
    pub fn needs_badge(self) -> bool {
        self.shown && self.content != TrayContent::Icon
    }
}

/// Whether the floating bubble is on and how big it is.
///
/// The bubble is a separate small surface. When it is off, its surface is not
/// created and its animation timer does not run — the two things a disabled
/// surface would otherwise keep doing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BubblePolicy {
    pub enabled: bool,
    pub diameter: u32,
}

/// The bubble's size in physical pixels at a normal scale.
pub const BUBBLE_DIAMETER: u32 = 56;

impl BubblePolicy {
    pub fn resolve(enabled: bool, scale: f32) -> Self {
        let diameter = (BUBBLE_DIAMETER as f32 * clamp_scale(scale))
            .round()
            .max(1.0) as u32;
        Self { enabled, diameter }
    }

    pub fn should_animate(self) -> bool {
        self.enabled
    }
}

/// Autostart, as stored and as actually applied.
///
/// The stored value is intent; `applied` is what the OS currently reflects. They
/// can differ when the registry/launchd/XGD write failed, and reporting that
/// difference is the point of keeping both.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AutostartState {
    pub enabled: bool,
    pub applied: bool,
}

impl AutostartState {
    pub fn new(enabled: bool, applied: bool) -> Self {
        Self { enabled, applied }
    }

    /// Whether the UI should warn that intent and reality disagree.
    pub fn needs_attention(self) -> bool {
        self.enabled != self.applied
    }
}

/// A parsed global shortcut.
///
/// Modifiers are held as flags rather than a platform string so the same chord
/// can be translated per platform at the edge. The reference accepts
/// `CommandOrControl`, `Command`, `Control`, `Alt`, `Shift` and `Super` plus a
/// letter, digit, `F1`–`F24`, `Space`, `Tab` or `Enter`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Modifiers {
    pub command_or_control: bool,
    pub command: bool,
    pub control: bool,
    pub alt: bool,
    pub shift: bool,
    pub super_key: bool,
}

impl Modifiers {
    fn any(self) -> bool {
        self.command_or_control
            || self.command
            || self.control
            || self.alt
            || self.shift
            || self.super_key
    }
}

/// A validated global shortcut, e.g. `Ctrl+Shift+Space`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Shortcut {
    pub modifiers: Modifiers,
    pub key: String,
}

#[derive(Debug, PartialEq, Eq)]
pub enum ShortcutError {
    Empty,
    /// A modifier alone is not a shortcut: pressing Ctrl would toggle the window.
    NoPrimaryModifier,
    NoKey,
    UnknownKey,
    /// A key that needs a modifier to be a chord rather than a bare keystroke.
    BareKey,
}

impl std::fmt::Display for ShortcutError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Empty => f.write_str("shortcut is empty"),
            Self::NoPrimaryModifier => {
                f.write_str("a shortcut needs Ctrl, Cmd, Alt or Super, not only Shift")
            }
            Self::NoKey => f.write_str("a shortcut needs a key"),
            Self::UnknownKey => f.write_str("that key cannot be used"),
            Self::BareKey => f.write_str("a shortcut needs at least one modifier"),
        }
    }
}

impl Shortcut {
    /// Parse `Mod+Mod+Key`, case-insensitively, tolerating `+` around spaces.
    ///
    /// The rules are the reference's `windowShortcut.js`: at least one primary
    /// modifier (`Shift` alone is not enough), exactly one non-modifier key, and
    /// the key from the allowed set.
    pub fn parse(value: &str) -> Result<Self, ShortcutError> {
        let trimmed = value.trim();
        if trimmed.is_empty() {
            return Err(ShortcutError::Empty);
        }
        let mut modifiers = Modifiers::default();
        let mut key = None;
        for raw in trimmed.split('+') {
            let token = raw.trim();
            if token.is_empty() {
                // A trailing or doubled `+` is a typo, not a keystroke.
                return Err(ShortcutError::UnknownKey);
            }
            match token.to_ascii_lowercase().as_str() {
                "commandorcontrol" | "cmdorctrl" | "cmdorcontrol" => {
                    modifiers.command_or_control = true
                }
                "command" | "cmd" => modifiers.command = true,
                "control" | "ctrl" => modifiers.control = true,
                "alt" | "option" => modifiers.alt = true,
                "shift" => modifiers.shift = true,
                "super" | "meta" => modifiers.super_key = true,
                _ => {
                    if key.is_some() {
                        return Err(ShortcutError::UnknownKey);
                    }
                    key = Some(normalize_key(token).ok_or(ShortcutError::UnknownKey)?);
                }
            }
        }
        let Some(key) = key else {
            return Err(ShortcutError::NoKey);
        };
        if !modifiers.any() {
            return Err(ShortcutError::BareKey);
        }
        // Shift is a modifier but not a *primary* one: Ctrl+Shift+A is fine, but
        // Shift+A would trap ordinary capital typing system-wide.
        if modifiers.shift
            && !(modifiers.command_or_control
                || modifiers.command
                || modifiers.control
                || modifiers.alt
                || modifiers.super_key)
        {
            return Err(ShortcutError::NoPrimaryModifier);
        }
        Ok(Self { modifiers, key })
    }

    /// The chord as a stable string, modifiers in a fixed order.
    pub fn to_string_chord(&self) -> String {
        let mut parts = Vec::new();
        if self.modifiers.command_or_control {
            parts.push("CommandOrControl");
        }
        if self.modifiers.command {
            parts.push("Command");
        }
        if self.modifiers.control {
            parts.push("Control");
        }
        if self.modifiers.alt {
            parts.push("Alt");
        }
        if self.modifiers.shift {
            parts.push("Shift");
        }
        if self.modifiers.super_key {
            parts.push("Super");
        }
        parts.push(&self.key);
        parts.join("+")
    }
}

/// Accept a letter, digit, `F1`–`F24`, `Space`, `Tab` or `Enter`.
fn normalize_key(raw: &str) -> Option<String> {
    let upper = raw.to_ascii_uppercase();
    if upper.len() == 1 && upper.chars().all(|c| c.is_ascii_alphanumeric()) {
        return Some(upper);
    }
    if let Some(rest) = upper.strip_prefix('F')
        && let Ok(number) = rest.parse::<u8>()
        && (1..=24).contains(&number)
        && rest == number.to_string()
    {
        return Some(upper);
    }
    match raw.to_ascii_lowercase().as_str() {
        "space" => Some("Space".to_owned()),
        "tab" => Some("Tab".to_owned()),
        "enter" | "return" => Some("Enter".to_owned()),
        _ => None,
    }
}

#[cfg(test)]
mod tests;
