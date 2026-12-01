//! Autostart tests.
//!
//! The Linux path (XDG desktop entry) is exercised against a temporary config
//! home, so it runs on any CI. The Windows and macOS implementations compile on
//! their targets only; whether a real registry write or a real LaunchAgent loads
//! is **UNVERIFIED** until run on those systems (see `docs/migration/window-spec.md`).

use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};

use super::*;

static NEXT: AtomicUsize = AtomicUsize::new(0);

struct Temp(PathBuf);

impl Temp {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!(
            "tm-autostart-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&path).unwrap();
        Self(path)
    }
}

impl Drop for Temp {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn enabling_writes_an_entry_and_disabling_removes_it() {
    let temp = Temp::new();
    let autostart = linux_autostart(temp.0.clone());
    let exe = Path::new("/opt/token monitor/token-monitor-lite");

    assert!(!autostart.is_enabled(exe));
    assert!(autostart.set_enabled(exe, true).unwrap());
    assert!(autostart.is_enabled(exe));

    let path = temp.0.join("autostart").join(LINUX_DESKTOP_FILE);
    let contents = fs::read_to_string(&path).unwrap();
    assert!(contents.contains("[Desktop Entry]"));
    assert!(contents.contains("Type=Application"));
    assert!(contents.contains("X-GNOME-Autostart-enabled=true"));

    assert!(!autostart.set_enabled(exe, false).unwrap());
    assert!(!path.exists(), "disabling must remove the entry");
}

#[test]
fn an_entry_for_another_binary_is_not_counted_as_enabled() {
    let temp = Temp::new();
    let autostart = linux_autostart(temp.0.clone());
    let installed = Path::new("/usr/bin/token-monitor-lite");
    let other = Path::new("/usr/local/bin/token-monitor-lite");
    autostart.set_enabled(installed, true).unwrap();
    // The entry exists but points somewhere else: intent and reality disagree.
    assert!(autostart.is_enabled(installed));
    assert!(!autostart.is_enabled(other));
}

#[test]
fn a_path_with_spaces_and_field_codes_is_quoted_correctly() {
    let temp = Temp::new();
    let autostart = linux_autostart(temp.0.clone());
    let exe = Path::new("/opt/50% off/token monitor");
    autostart.set_enabled(exe, true).unwrap();
    let contents = fs::read_to_string(temp.0.join("autostart").join(LINUX_DESKTOP_FILE)).unwrap();
    let exec = contents
        .lines()
        .find(|line| line.starts_with("Exec="))
        .expect("Exec line");
    // A literal `%` is doubled so the desktop file parser does not treat it as a
    // field code; the path is double-quoted because it contains a space.
    assert!(exec.contains("50%% off"), "got {exec:?}");
    assert!(exec.starts_with("Exec=\""), "got {exec:?}");
    assert!(autostart.is_enabled(exe));
}

#[test]
fn a_path_with_a_quote_and_a_dollar_sign_is_escaped() {
    let temp = Temp::new();
    let autostart = linux_autostart(temp.0.clone());
    let exe = Path::new("/opt/a\"b$c/token-monitor-lite");
    autostart.set_enabled(exe, true).unwrap();
    assert!(
        autostart.is_enabled(exe),
        "the quoting must round-trip through the reader"
    );
}

#[test]
fn disabling_an_absent_entry_is_not_an_error() {
    let temp = Temp::new();
    let autostart = linux_autostart(temp.0.clone());
    let exe = Path::new("/usr/bin/token-monitor-lite");
    assert!(!autostart.set_enabled(exe, false).unwrap());
}

#[test]
fn the_location_names_the_desktop_entry() {
    let temp = Temp::new();
    let autostart = linux_autostart(temp.0.clone());
    let exe = Path::new("/usr/bin/token-monitor-lite");
    match autostart.location(exe) {
        Location::XdgDesktop(path) => {
            assert_eq!(path, temp.0.join("autostart").join(LINUX_DESKTOP_FILE));
        }
        other => panic!("unexpected location {other:?}"),
    }
}

#[test]
fn the_bundle_id_is_stable() {
    // A changed identifier would leave an old LaunchAgent installed and start the
    // app twice at login.
    assert_eq!(BUNDLE_ID, "io.github.sandeep2062.TokenMonitorLite");
}

#[test]
fn an_unsupported_target_reports_no_change() {
    let autostart = UnsupportedAutostart;
    let exe = Path::new("/nonexistent");
    assert!(!autostart.is_enabled(exe));
    assert!(!autostart.set_enabled(exe, true).unwrap());
}
