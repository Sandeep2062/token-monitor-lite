//! Shortcut-backend tests.
//!
//! The X11 backend needs a real display and is left to the acceptance harness; the
//! registry-backed backend proves the ownership rules — one holder per chord, and
//! dropping a guard releases it — on every CI.

use super::*;
use crate::window::Shortcut;

#[test]
fn a_registered_chord_is_held_until_its_guard_is_dropped() {
    let backend = RecordingBackend::new();
    let shortcut = Shortcut::parse("Ctrl+Shift+Space").expect("valid");
    let guard = backend.register(&shortcut).expect("registered");
    assert_eq!(guard.chord(), "Control+Shift+Space");
    assert_eq!(
        backend.registry().held(),
        vec!["Control+Shift+Space".to_owned()]
    );

    drop(guard);
    assert!(
        backend.registry().held().is_empty(),
        "dropping the guard must release the chord"
    );
}

#[test]
fn a_second_registration_of_the_same_chord_is_refused() {
    let backend = RecordingBackend::new();
    let shortcut = Shortcut::parse("Ctrl+Alt+K").expect("valid");
    let _first = backend.register(&shortcut).expect("first wins");
    match backend.register(&shortcut) {
        Err(error) => assert_eq!(error, ShortcutError::AlreadyTaken),
        Ok(_) => panic!("a second registration must be refused"),
    }
}

#[test]
fn different_chords_coexist() {
    let backend = RecordingBackend::new();
    let one = Shortcut::parse("Ctrl+Alt+K").expect("valid");
    let two = Shortcut::parse("Ctrl+Shift+J").expect("valid");
    let _a = backend.register(&one).expect("first");
    let _b = backend.register(&two).expect("second");
    assert_eq!(backend.registry().held().len(), 2);
}

#[test]
fn re_registration_after_release_succeeds() {
    let backend = RecordingBackend::new();
    let shortcut = Shortcut::parse("Ctrl+Alt+K").expect("valid");
    drop(backend.register(&shortcut).expect("first"));
    // A user who turns the shortcut off and on again must be able to re-claim it.
    backend
        .register(&shortcut)
        .expect("re-registered after release");
}

#[test]
fn the_unsupported_backend_says_why() {
    let backend = UnsupportedBackend::new("Wayland has no global shortcut protocol");
    assert_eq!(
        backend.support(),
        Support::Unsupported("Wayland has no global shortcut protocol")
    );
    let shortcut = Shortcut::parse("Ctrl+Alt+K").expect("valid");
    match backend.register(&shortcut) {
        Err(ShortcutError::Unsupported(Support::Unsupported(reason))) => {
            assert!(reason.contains("Wayland"));
        }
        Err(other) => panic!("expected an unsupported error, got {other:?}"),
        Ok(_) => panic!("an unsupported backend must not register"),
    }
}

#[test]
fn an_unsupported_error_renders_its_reason() {
    let error = ShortcutError::Unsupported(Support::Unsupported("no display"));
    assert_eq!(error.to_string(), "no display");
}
