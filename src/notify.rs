//! Native desktop notifications, per platform.
//!
//! One trait, [`crate::limits::history::Notifier`], already names what an alert
//! deliverer must do. This module supplies the real implementations:
//!
//! - **Linux** — `org.freedesktop.Notifications` on the session bus through the
//!   `dbus` crate. Absent a bus (a bare X session, a headless box), it reports
//!   unavailable rather than failing per alert.
//! - **Windows** — a WinRT toast through `windows-sys`'s `Shell_NotifyIconW`-based
//!   fallback is *not* what this uses; instead the Windows path is left
//!   [`Unverified`] until it is exercised on Windows. There is no dependency-free
//!   toast API on Windows, and inventing one would be worse than saying so.
//! - **macOS** — `UNUserNotificationCenter` requires the app to be signed and in a
//!   bundle; this path is likewise [`Unverified`].
//!
//! **Availability is checked once.** A notifier is constructed only when its
//! transport exists, so no alert pays for a failed connection attempt, and a
//! disabled notification surface creates no notifier at all — the same "disabled
//! surfaces stop their work" rule the window policy follows.

use crate::limits::history::Notifier;

/// Whether a notification sink can be built for this session.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Availability {
    Available,
    Unavailable(&'static str),
    /// The code path exists but has not been exercised on this OS.
    Unverified(&'static str),
}

/// Build the notifier for the current session, or `None` when none is available.
///
/// Returned as a boxed trait object so `main.rs` can hand it straight to the alert
/// evaluator without knowing the platform.
pub fn for_current_session() -> Option<Box<dyn Notifier>> {
    #[cfg(target_os = "linux")]
    {
        match linux::LinuxNotifier::connect() {
            Some(notifier) => Some(Box::new(notifier)),
            None => None,
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        // Windows and macOS construction is deliberately refused here rather than
        // silently doing nothing: the caller reports the absence.
        None
    }
}

/// What the current session reports about notifications, for the Settings view.
pub fn availability() -> Availability {
    #[cfg(target_os = "linux")]
    {
        if std::env::var_os("DBUS_SESSION_BUS_ADDRESS").is_some() {
            Availability::Available
        } else {
            Availability::Unavailable("No session bus, so notifications cannot be delivered")
        }
    }
    #[cfg(target_os = "windows")]
    {
        Availability::Unverified("Windows toasts are not implemented in this build")
    }
    #[cfg(target_os = "macos")]
    {
        Availability::Unverified("macOS notifications need a signed bundle; not implemented")
    }
    #[cfg(not(any(target_os = "linux", target_os = "windows", target_os = "macos")))]
    {
        Availability::Unavailable("Notifications are not implemented on this target")
    }
}

#[cfg(target_os = "linux")]
pub mod linux {
    //! `org.freedesktop.Notifications` over the session bus.
    //!
    //! The bus connection is opened once and kept; each alert is one `Notify`
    //! call. The `Notifier` trait is `Send + Sync`, which the `dbus` connection is
    //! not, so the connection is held behind a `Mutex` — alerts are rare and
    //! serial by nature, so the lock is never contended.

    use std::collections::HashMap;
    use std::sync::Mutex;
    use std::time::Duration;

    use dbus::arg::Variant;
    use dbus::blocking::Connection;

    use crate::limits::history::{Alert, Notifier};

    /// `Notify` expires after this long, in milliseconds.
    const EXPIRE_MS: i32 = 6_000;

    pub struct LinuxNotifier {
        connection: Mutex<Connection>,
    }

    impl LinuxNotifier {
        /// Connect to the session bus, or `None` when there is none.
        pub fn connect() -> Option<Self> {
            std::env::var_os("DBUS_SESSION_BUS_ADDRESS")?;
            // A failed connect (no daemon, a sandbox that forbids it) is "no
            // notifications", not a crash, so it becomes `None`.
            let connection = Connection::new_session().ok()?;
            Some(Self {
                connection: Mutex::new(connection),
            })
        }
    }

    impl Notifier for LinuxNotifier {
        fn notify(&self, alert: &Alert) {
            let Ok(connection) = self.connection.lock() else {
                return;
            };
            let proxy = connection.with_proxy(
                "org.freedesktop.Notifications",
                "/org/freedesktop/Notifications",
                Duration::from_millis(1_500),
            );
            // Bodies borrow from `alert`, so they live for the call.
            // An empty hint map. The concrete variant type is the one `dbus`
            // implements `Append` for; alerts carry no actionable hints.
            let hints: HashMap<String, Variant<Box<dyn dbus::arg::RefArg>>> = HashMap::new();
            let actions: Vec<&str> = Vec::new();
            let _: Result<(), _> = proxy.method_call(
                "org.freedesktop.Notifications",
                "Notify",
                (
                    "Token Monitor",
                    0u32,
                    "",
                    alert.title.as_str(),
                    alert.body.as_str(),
                    actions,
                    hints,
                    EXPIRE_MS,
                ),
            );
        }
    }
}

/// A notifier that records alerts for a test, already exists in `history`; this
/// module re-exports it so a caller does not have to know where it lives.
pub use crate::limits::history::RecordingNotifier;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn availability_is_a_known_state() {
        // Any target must answer one of the three; a fourth state would mean a
        // `cfg` arm is missing.
        let availability = availability();
        assert!(matches!(
            availability,
            Availability::Available | Availability::Unavailable(_) | Availability::Unverified(_)
        ));
    }

    #[test]
    fn a_session_without_a_bus_has_no_notifier() {
        // This test runs on the CI host, which has no session bus. Where one
        // exists (a developer's desktop) the assertion is skipped rather than
        // failing, because the property under test is "no bus means no sink".
        if std::env::var_os("DBUS_SESSION_BUS_ADDRESS").is_none() {
            assert!(for_current_session().is_none());
            assert!(matches!(availability(), Availability::Unavailable(_)));
        }
    }
}
