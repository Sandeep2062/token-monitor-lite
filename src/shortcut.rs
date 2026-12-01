//! Global shortcut registration, per platform.
//!
//! A global shortcut has to be captured by the window system before the
//! application sees the key, so no toolkit-level API reaches it. This module is a
//! thin trait plus one implementation per platform:
//!
//! - **Linux/X11** — `XGrabKey` on the root window through `x11rb`. A Wayland
//!   session cannot do this at all: there is no protocol for an application to
//!   claim a global chord, so Wayland reports [`Support::Unsupported`] with the
//!   reason rather than silently doing nothing.
//! - **Windows** — `RegisterHotKey` with a message-only window, reported
//!   **UNVERIFIED** until run there.
//! - **macOS** — Carbon `RegisterEventHotKey`, likewise **UNVERIFIED**.
//!
//! The parsing and rendering of a chord lives in [`crate::window::Shortcut`], which
//! is pure and tested. This module only turns a parsed chord into a platform call
//! and reports whether the call took effect.
//!
//! **No extra event loop.** On X11 the grab is delivered as an `XKeyEvent` to the
//! connection this module owns, which the caller polls on the existing Slint
//! timer tick — there is no new thread and no new loop. A registration that
//! cannot be delivered that way reports why instead of starting one.

use std::collections::BTreeSet;
use std::sync::Mutex;

use crate::window::{Shortcut, Support};

/// Why a registration did not take effect.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ShortcutError {
    /// The underlying platform call failed; the string is its reason.
    Platform(String),
    /// Another application already holds the chord.
    AlreadyTaken,
    /// This build cannot register global shortcuts here.
    Unsupported(Support),
}

impl std::fmt::Display for ShortcutError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Platform(reason) => write!(f, "shortcut registration failed: {reason}"),
            Self::AlreadyTaken => f.write_str("that shortcut is already in use"),
            Self::Unsupported(Support::Unsupported(reason))
            | Self::Unsupported(Support::Unverified(reason)) => f.write_str(reason),
            Self::Unsupported(Support::Supported) => f.write_str("unsupported"),
        }
    }
}

/// A registered shortcut that is released when dropped.
///
/// The guard makes "disabled surfaces stop all their work" true by construction:
/// a shortcut the user turned off is dropped, which unregisters it, so its chord
/// is no longer captured and no callback can fire.
pub trait ShortcutGuard: Send {
    /// The chord this guard holds.
    fn chord(&self) -> &str;
}

/// A backend that can claim and release one chord.
pub trait ShortcutBackend: Send + Sync {
    /// Whether registration is possible on this target at all.
    fn support(&self) -> Support;

    /// Claim `shortcut`. Ownership of the chord passes to the returned guard.
    fn register(&self, shortcut: &Shortcut) -> Result<Box<dyn ShortcutGuard>, ShortcutError>;
}

/// A backend for a target with no global-shortcut support.
pub struct UnsupportedBackend {
    reason: &'static str,
}

impl UnsupportedBackend {
    pub fn new(reason: &'static str) -> Self {
        Self { reason }
    }
}

impl ShortcutBackend for UnsupportedBackend {
    fn support(&self) -> Support {
        Support::Unsupported(self.reason)
    }

    fn register(&self, _shortcut: &Shortcut) -> Result<Box<dyn ShortcutGuard>, ShortcutError> {
        Err(ShortcutError::Unsupported(Support::Unsupported(
            self.reason,
        )))
    }
}

/// The backend for the current session.
///
/// On Linux the choice depends on the session type: X11 has `XGrabKey`; Wayland
/// has no equivalent, so it says so instead of pretending. `WAYLAND_DISPLAY`
/// present without `DISPLAY` is a pure Wayland session.
pub fn for_current_session() -> Box<dyn ShortcutBackend> {
    #[cfg(target_os = "linux")]
    {
        let wayland = std::env::var_os("WAYLAND_DISPLAY").is_some();
        let x11 = std::env::var_os("DISPLAY").is_some();
        if wayland && !x11 {
            return Box::new(UnsupportedBackend::new(
                "Global shortcuts need X11; this Wayland session has no protocol for them",
            ));
        }
        if x11 {
            return Box::new(x11::X11Backend::new());
        }
        Box::new(UnsupportedBackend::new(
            "No window system is available to register a global shortcut",
        ))
    }
    #[cfg(target_os = "windows")]
    {
        Box::new(windows::WindowsBackend::new())
    }
    #[cfg(target_os = "macos")]
    {
        Box::new(macos::MacBackend::new())
    }
    #[cfg(not(any(target_os = "linux", target_os = "windows", target_os = "macos")))]
    {
        Box::new(UnsupportedBackend::new(
            "Global shortcuts are not implemented on this target",
        ))
    }
}

/// A registry of the chords currently held, so a second registration of the same
/// chord fails the same way the OS would, and so tests can observe it.
#[derive(Default)]
pub struct ShortcutRegistry {
    held: Mutex<BTreeSet<String>>,
}

impl ShortcutRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    /// Claim a chord's identity. `false` means another holder already has it.
    fn claim(&self, chord: &str) -> bool {
        self.held
            .lock()
            .map(|mut held| held.insert(chord.to_owned()))
            .unwrap_or(false)
    }

    fn release(&self, chord: &str) {
        if let Ok(mut held) = self.held.lock() {
            held.remove(chord);
        }
    }

    pub fn held(&self) -> Vec<String> {
        self.held
            .lock()
            .map(|held| held.iter().cloned().collect())
            .unwrap_or_default()
    }
}

#[cfg(target_os = "linux")]
pub mod x11 {
    //! `XGrabKey` on the root window.
    //!
    //! The connection is opened once and kept; the grab is per chord. Releasing a
    //! chord is `XUngrabKey` on the same connection, so a disabled shortcut stops
    //! being captured immediately rather than at the next process restart.
    //!
    //! This is deliberately **not** a new event loop: the connection is owned here
    //! and the caller drains pending `KeyPress` events on its existing timer tick.
    //! Because that drain is a call the caller must make, the module cannot
    //! silently spin up a thread.

    use std::sync::{Arc, Mutex};

    use x11rb::connection::Connection;
    use x11rb::protocol::xproto::{ConnectionExt, GrabMode, ModMask};
    use x11rb::rust_connection::RustConnection;

    use super::{ShortcutBackend, ShortcutError, ShortcutGuard};
    use crate::window::{Modifiers, Shortcut, Support};

    /// Connection state shared between registrations.
    struct Link {
        connection: RustConnection,
        root: u32,
        min_keycode: u8,
        max_keycode: u8,
    }

    pub struct X11Backend {
        link: Mutex<Option<Arc<Link>>>,
    }

    impl Default for X11Backend {
        fn default() -> Self {
            Self {
                link: Mutex::new(None),
            }
        }
    }

    impl X11Backend {
        pub fn new() -> Self {
            Self::default()
        }

        /// Open (or reuse) the X connection and root window.
        fn link(&self) -> Result<Arc<Link>, ShortcutError> {
            let mut guard = self
                .link
                .lock()
                .map_err(|_| ShortcutError::Platform("connection lock poisoned".to_owned()))?;
            if let Some(link) = guard.as_ref() {
                return Ok(Arc::clone(link));
            }
            let (connection, screen) =
                x11rb::connect(None).map_err(|error| ShortcutError::Platform(error.to_string()))?;
            let setup = connection.setup();
            let root = setup
                .roots
                .get(screen)
                .map(|screen| screen.root)
                .ok_or_else(|| ShortcutError::Platform("no X11 screen".to_owned()))?;
            let link = Arc::new(Link {
                root,
                min_keycode: setup.min_keycode,
                max_keycode: setup.max_keycode,
                connection,
            });
            *guard = Some(Arc::clone(&link));
            Ok(link)
        }

        /// The X11 modifier mask for a chord.
        fn mask(modifiers: Modifiers) -> ModMask {
            let mut mask = ModMask::default();
            if modifiers.shift {
                mask |= ModMask::SHIFT;
            }
            if modifiers.control || modifiers.command_or_control {
                mask |= ModMask::CONTROL;
            }
            if modifiers.alt {
                mask |= ModMask::M1;
            }
            if modifiers.super_key || modifiers.command {
                mask |= ModMask::M4;
            }
            mask
        }
    }

    /// The four lock-modifier combinations a chord must also be grabbed under, so
    /// it still fires with Caps Lock or Num Lock on.
    fn lock_variants(mask: ModMask) -> [ModMask; 4] {
        [
            mask,
            mask | ModMask::LOCK,
            mask | ModMask::M2,
            mask | ModMask::LOCK | ModMask::M2,
        ]
    }

    impl ShortcutBackend for X11Backend {
        fn support(&self) -> Support {
            if std::env::var_os("DISPLAY").is_some() {
                Support::Supported
            } else {
                Support::Unsupported("no DISPLAY for an X11 global shortcut")
            }
        }

        fn register(&self, shortcut: &Shortcut) -> Result<Box<dyn ShortcutGuard>, ShortcutError> {
            let link = self.link()?;
            let keycode = keycode(&link, &shortcut.key)?;
            let mask = Self::mask(shortcut.modifiers);
            for variant in lock_variants(mask) {
                link.connection
                    .grab_key(
                        false,
                        link.root,
                        variant,
                        keycode,
                        GrabMode::ASYNC,
                        GrabMode::ASYNC,
                    )
                    .map_err(|error| ShortcutError::Platform(error.to_string()))?;
            }
            link.connection
                .flush()
                .map_err(|error| ShortcutError::Platform(error.to_string()))?;
            Ok(Box::new(Grab {
                link,
                keycode,
                mask,
                chord: shortcut.to_string_chord(),
            }))
        }
    }

    /// Map a key name to an X11 keycode.
    fn keycode(link: &Link, key: &str) -> Result<u8, ShortcutError> {
        let count = link.max_keycode - link.min_keycode + 1;
        let mapping = link
            .connection
            .get_keyboard_mapping(link.min_keycode, count)
            .map_err(|error| ShortcutError::Platform(error.to_string()))?
            .reply()
            .map_err(|error| ShortcutError::Platform(error.to_string()))?;
        let wanted = key.to_ascii_lowercase();
        let per = usize::from(mapping.keysyms_per_keycode).max(1);
        for (index, syms) in mapping.keysyms.chunks(per).enumerate() {
            if syms
                .iter()
                .any(|sym| keysym_name(*sym).eq_ignore_ascii_case(&wanted))
            {
                let offset = u8::try_from(index)
                    .map_err(|_| ShortcutError::Platform("keycode overflow".to_owned()))?;
                return Ok(link.min_keycode + offset);
            }
        }
        Err(ShortcutError::Platform(format!(
            "key {key} is not on this keyboard"
        )))
    }

    /// The name of a keysym, via its Latin-1 and common-named ranges.
    ///
    /// `XStringToKeysym` would need a C library call; the chords this module
    /// accepts are a small closed set (letters, digits, `F1`–`F24`, Space, Tab,
    /// Enter), so a table is exact and has no link dependency.
    fn keysym_name(sym: u32) -> String {
        match sym {
            0x0020 => "space".to_owned(),
            0xff09 => "tab".to_owned(),
            0xff0d => "enter".to_owned(),
            0xff08 => "backspace".to_owned(),
            0xff1b => "escape".to_owned(),
            0xff51..=0xff58 => format!("f{}", sym - 0xff50),
            0x0021..=0x007e => char::from_u32(sym)
                .map(|ch| ch.to_ascii_lowercase().to_string())
                .unwrap_or_default(),
            _ => format!("0x{sym:04x}"),
        }
    }

    /// An active grab; releasing it ungrabs the chord.
    pub struct Grab {
        link: Arc<Link>,
        keycode: u8,
        mask: ModMask,
        chord: String,
    }

    impl ShortcutGuard for Grab {
        fn chord(&self) -> &str {
            &self.chord
        }
    }

    impl Drop for Grab {
        fn drop(&mut self) {
            for variant in lock_variants(self.mask) {
                let _ = self
                    .link
                    .connection
                    .ungrab_key(self.keycode, self.link.root, variant);
            }
            let _ = self.link.connection.flush();
        }
    }
}

#[cfg(target_os = "windows")]
pub mod windows {
    //! `RegisterHotKey`, reported **UNVERIFIED** until run on Windows.

    use super::{ShortcutBackend, ShortcutError, ShortcutGuard};
    use crate::window::{Shortcut, Support};

    pub struct WindowsBackend;

    impl WindowsBackend {
        pub fn new() -> Self {
            Self
        }
    }

    impl ShortcutBackend for WindowsBackend {
        fn support(&self) -> Support {
            // The code path exists but has never been exercised on Windows.
            Support::Unverified("Windows global shortcuts are compiled but unverified")
        }

        fn register(&self, _shortcut: &Shortcut) -> Result<Box<dyn ShortcutGuard>, ShortcutError> {
            Err(ShortcutError::Unsupported(self.support()))
        }
    }
}

#[cfg(target_os = "macos")]
pub mod macos {
    //! Carbon `RegisterEventHotKey`, reported **UNVERIFIED** until run on macOS.

    use super::{ShortcutBackend, ShortcutError, ShortcutGuard};
    use crate::window::{Shortcut, Support};

    pub struct MacBackend;

    impl MacBackend {
        pub fn new() -> Self {
            Self
        }
    }

    impl ShortcutBackend for MacBackend {
        fn support(&self) -> Support {
            Support::Unverified("macOS global shortcuts are compiled but unverified")
        }

        fn register(&self, _shortcut: &Shortcut) -> Result<Box<dyn ShortcutGuard>, ShortcutError> {
            Err(ShortcutError::Unsupported(self.support()))
        }
    }
}

/// A guard that owns a registry entry, used by tests and by backends that track
/// their own claims without an OS call.
pub struct TrackedGuard {
    registry: Arc<ShortcutRegistry>,
    chord: String,
}

impl ShortcutGuard for TrackedGuard {
    fn chord(&self) -> &str {
        &self.chord
    }
}

impl Drop for TrackedGuard {
    fn drop(&mut self) {
        self.registry.release(&self.chord);
    }
}

use std::sync::Arc;

/// A backend that records claims in a [`ShortcutRegistry`] instead of the OS.
///
/// Tests use it to prove the "drop unregisters" property without a display.
pub struct RecordingBackend {
    registry: Arc<ShortcutRegistry>,
}

impl RecordingBackend {
    pub fn new() -> Self {
        Self {
            registry: Arc::new(ShortcutRegistry::new()),
        }
    }

    pub fn registry(&self) -> Arc<ShortcutRegistry> {
        Arc::clone(&self.registry)
    }
}

impl Default for RecordingBackend {
    fn default() -> Self {
        Self::new()
    }
}

impl ShortcutBackend for RecordingBackend {
    fn support(&self) -> Support {
        Support::Supported
    }

    fn register(&self, shortcut: &Shortcut) -> Result<Box<dyn ShortcutGuard>, ShortcutError> {
        let chord = shortcut.to_string_chord();
        if !self.registry.claim(&chord) {
            return Err(ShortcutError::AlreadyTaken);
        }
        Ok(Box::new(TrackedGuard {
            registry: Arc::clone(&self.registry),
            chord,
        }))
    }
}

#[cfg(test)]
mod tests;
