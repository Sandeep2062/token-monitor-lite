//! Window lifecycle as the application exposes it: the committed policy in the
//! presentation, the render gate, tray/disability gating, and autostart state.
//!
//! The OS calls themselves (hide/show/stacking, registry, LaunchAgent, X11 grab)
//! need a real session and are covered by the acceptance harness or marked
//! UNVERIFIED in `docs/migration/window-spec.md`. What is proven here is the
//! *decision* layer, which is what decides whether those calls ever happen.

use std::collections::BTreeMap;
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};

use token_monitor_lite::discovery::{HostPaths, HostPlatform, discover};
use token_monitor_lite::settings::{SettingsValues, TrayContent, WindowBehavior};
use token_monitor_lite::storage::{NativeSettings, StoreHandle};
use token_monitor_lite::window::{
    AutostartState, BubblePolicy, Placement, RenderState, Stacking, Support, TrayPolicy, placement,
    render_state, should_render,
};

static NEXT: AtomicUsize = AtomicUsize::new(0);

struct Tree(PathBuf);

impl Tree {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!(
            "tm-window-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&path).unwrap();
        Self(path)
    }

    fn paths(&self) -> HostPaths {
        HostPaths {
            platform: HostPlatform::Linux,
            home: self.0.clone(),
            app_data: None,
            local_app_data: None,
            xdg_config_home: None,
            xdg_data_home: None,
            xdg_state_home: None,
            legacy_shared_override: Some(self.0.join("legacy-shared")),
            native_data_override: Some(self.0.join("native-private")),
            enabled_clients: ["claude".to_owned()].into_iter().collect(),
            env_paths: BTreeMap::new(),
        }
    }
}

impl Drop for Tree {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn editor(
    tree: &Tree,
    json: &str,
) -> (token_monitor_lite::application::SettingsEditor, StoreHandle) {
    let discovery = discover(&tree.paths()).unwrap();
    let (store, _) = StoreHandle::open(discovery.native.clone()).unwrap();
    let stored = store
        .save_settings(0, NativeSettings::from_json_bytes(json.as_bytes()).unwrap())
        .unwrap();
    let editor = token_monitor_lite::application::SettingsEditor::new(&discovery, &stored).unwrap();
    (editor, store)
}

#[test]
fn the_committed_window_behavior_reaches_the_presentation() {
    let tree = Tree::new();
    let (editor, store) = editor(&tree, r#"{"windowBehavior":"desktop","trayMode":true}"#);
    let view = editor.view();
    assert_eq!(view.appearance.window_behavior, WindowBehavior::Desktop);
    assert!(view.appearance.tray_mode);
    // And the behavior maps to a stacking level the platform layer applies.
    assert_eq!(
        Stacking::from_behavior(view.appearance.window_behavior),
        Stacking::Desktop
    );
    store.shutdown().unwrap();
}

#[test]
fn a_window_hidden_by_the_user_does_not_render() {
    // The decision the render timer obeys.
    let state = render_state(true, true, true);
    assert_eq!(state, RenderState::Hidden);
    assert!(!should_render(state));
}

#[test]
fn hiding_without_a_tray_is_refused_by_the_policy() {
    // Even if the setting says close-to-tray, no tray means no hiding.
    assert_eq!(render_state(true, true, false), RenderState::Visible);
    assert!(should_render(RenderState::Visible));
}

#[test]
fn a_disabled_tray_does_not_need_a_badge() {
    let policy = TrayPolicy::resolve(false, true, TrayContent::Tokens);
    assert!(!policy.shown);
    assert!(!policy.needs_badge());
}

#[test]
fn the_tray_content_setting_survives_a_save() {
    let tree = Tree::new();
    let (editor, store) = editor(&tree, "{}");
    let mut draft = editor.open_draft();
    draft.appearance.tray_content = TrayContent::BarsWeekly;
    draft.appearance.tray_mode = true;
    draft.appearance.window_behavior = WindowBehavior::Floating;
    let settings = editor.validate(&draft).expect("valid");
    let value: serde_json::Value = serde_json::from_slice(settings.json_bytes()).unwrap();
    assert_eq!(value["trayContent"], "barsWeekly");
    assert_eq!(value["trayMode"], true);
    assert_eq!(value["windowBehavior"], "floating");
    store.shutdown().unwrap();
}

#[test]
fn a_disabled_bubble_stops_its_work() {
    let bubble = BubblePolicy::resolve(false, 1.0);
    assert!(!bubble.should_animate());
    let enabled = BubblePolicy::resolve(true, 1.0);
    assert!(enabled.should_animate());
}

#[test]
fn an_offscreen_restore_centres_on_a_current_display() {
    let displays = [token_monitor_lite::window::Rect::new(0, 0, 1920, 1080)];
    match placement(Some((5000, 5000)), &displays, (1180, 760), 1.0) {
        Placement::Recenter(rect) => {
            assert_eq!((rect.width, rect.height), (1180, 760));
            assert!(rect.x >= 0 && rect.y >= 0);
        }
        other => panic!("expected a recentre, got {other:?}"),
    }
}

#[test]
fn autostart_intent_and_reality_are_separate() {
    // The Settings surface reports a failed write rather than claiming success.
    assert!(AutostartState::new(true, false).needs_attention());
    assert!(!AutostartState::new(true, true).needs_attention());
}

#[test]
fn a_platform_without_shortcut_support_says_so() {
    // Wayland reports unsupported rather than silently doing nothing.
    let support = Support::Unsupported("Global shortcuts need X11");
    assert!(!support.is_supported());
    let verified = Support::Unverified("Windows shortcut backend is compiled but unverified");
    assert!(!verified.is_supported());
}

#[test]
fn a_scale_change_resizes_the_window_through_the_policy() {
    use token_monitor_lite::window::{clamp_scale, scaled_size};
    assert_eq!(scaled_size(1180, 760, clamp_scale(1.5)), Some((1770, 1140)));
    assert_eq!(scaled_size(1180, 760, clamp_scale(9.0)), Some((1888, 1216)));
}

#[test]
fn committed_values_drive_the_window_not_the_draft() {
    // A draft edit must not move or restack the window until Save. The
    // presentation reads committed settings, which this checks by reading the
    // editor view before and after an unsaved draft edit.
    let tree = Tree::new();
    let (editor, store) = editor(
        &tree,
        r#"{"windowBehavior":"floating","compactTokenUnits":"western"}"#,
    );
    let before = editor.view().appearance.window_behavior;
    let mut draft = editor.open_draft();
    draft.appearance.window_behavior = WindowBehavior::Desktop;
    // The committed view is unchanged by editing the draft.
    assert_eq!(editor.view().appearance.window_behavior, before);
    assert_ne!(draft.appearance.window_behavior, before);
    store.shutdown().unwrap();
}

#[test]
fn the_default_window_behavior_is_floating() {
    // `main.js` seeds `windowBehavior: 'floating'` unless always-on-top is off.
    assert_eq!(
        SettingsValues::default().window_behavior,
        WindowBehavior::Floating
    );
    assert_eq!(
        Stacking::from_behavior(SettingsValues::default().window_behavior),
        Stacking::AlwaysOnTop
    );
}
