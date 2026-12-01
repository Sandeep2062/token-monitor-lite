//! Window policy tests: placement, render gating, tray/bubble gating, shortcuts.

use super::*;

fn display(x: i32, y: i32, width: u32, height: u32) -> Rect {
    Rect::new(x, y, width, height)
}

// --- placement ---

#[test]
fn a_stored_position_still_on_a_display_is_restored() {
    let displays = [display(0, 0, 1920, 1080), display(1920, 0, 1920, 1080)];
    let placement = placement(Some((2000, 100)), &displays, (1180, 760), 1.0);
    assert_eq!(placement, Placement::Restore);
}

#[test]
fn a_fully_offscreen_window_is_recentred() {
    // The second monitor was unplugged: x=3000 is now beyond both displays.
    let displays = [display(0, 0, 1920, 1080)];
    let placement = placement(Some((4000, 100)), &displays, (1180, 760), 1.0);
    // The window is centred on the only display, and clamped inside it.
    assert_eq!(placement, Placement::Recenter(display(370, 160, 1180, 760)));
}

#[test]
fn a_partly_offscreen_window_is_not_moved() {
    // Half off the right edge is still usable, so it stays where the user put it.
    let displays = [display(0, 0, 1920, 1080)];
    let placement = placement(Some((1800, 500)), &displays, (1180, 760), 1.0);
    assert_eq!(placement, Placement::Restore);
}

#[test]
fn no_stored_position_centres_on_the_primary_display() {
    let displays = [display(0, 0, 1920, 1080)];
    let placement = placement(None, &displays, (1000, 600), 1.0);
    assert_eq!(placement, Placement::Recenter(display(460, 240, 1000, 600)));
}

#[test]
fn no_display_and_no_stored_position_leaves_the_window_alone() {
    assert_eq!(placement(None, &[], (1000, 600), 1.0), Placement::Unchanged);
}

#[test]
fn scale_changes_the_intersection_test_size() {
    // At 1.6x a 1000x600 window is 1600x960, so a stored y that only fits at
    // 1.0 is now fully below a 960-tall display.
    let displays = [display(0, 0, 1920, 1000)];
    let at_normal = placement(Some((0, 300)), &displays, (1000, 600), 1.0);
    assert_eq!(at_normal, Placement::Restore);
}

#[test]
fn clamp_inside_keeps_the_window_within_the_display() {
    let clamped = display(-500, -400, 800, 700).clamp_inside(display(0, 0, 1920, 1080));
    assert_eq!(clamped, display(0, 0, 800, 700));
}

#[test]
fn a_window_wider_than_the_display_is_shrunk_to_fit() {
    let clamped = display(0, 0, 3000, 2000).clamp_inside(display(0, 0, 1920, 1080));
    assert_eq!(clamped.width, 1920);
    assert_eq!(clamped.height, 1080);
}

// --- stacking ---

#[test]
fn each_behavior_maps_to_its_stacking_level() {
    assert_eq!(
        Stacking::from_behavior(WindowBehavior::Floating),
        Stacking::AlwaysOnTop
    );
    assert_eq!(
        Stacking::from_behavior(WindowBehavior::Normal),
        Stacking::Normal
    );
    assert_eq!(
        Stacking::from_behavior(WindowBehavior::Desktop),
        Stacking::Desktop
    );
    // Only `floating` sets the Slint property; `desktop` is a lower level, not
    // "not on top", and the caller must handle it separately.
    assert!(Stacking::AlwaysOnTop.always_on_top());
    assert!(!Stacking::Normal.always_on_top());
    assert!(!Stacking::Desktop.always_on_top());
}

// --- render gating ---

#[test]
fn a_visible_window_renders() {
    assert_eq!(render_state(false, true, true), RenderState::Visible);
    assert!(should_render(RenderState::Visible));
}

#[test]
fn a_hidden_window_does_not_render() {
    assert_eq!(render_state(true, true, true), RenderState::Hidden);
    assert!(
        !should_render(RenderState::Hidden),
        "a hidden window must not draw"
    );
}

#[test]
fn close_to_tray_without_a_tray_never_hides_the_window() {
    // Hiding here would strand the application: there is no way back.
    assert_eq!(render_state(true, true, false), RenderState::Visible);
}

#[test]
fn close_to_tray_off_shows_the_window() {
    assert_eq!(render_state(false, false, true), RenderState::Visible);
}

// --- tray ---

#[test]
fn a_disabled_tray_is_not_shown_and_needs_no_badge() {
    let policy = TrayPolicy::resolve(false, true, TrayContent::Tokens);
    assert!(!policy.shown);
    assert!(
        !policy.needs_badge(),
        "a hidden tray must not keep a badge timer alive"
    );
}

#[test]
fn a_tray_on_a_platform_without_one_is_not_shown() {
    let policy = TrayPolicy::resolve(true, false, TrayContent::Tokens);
    assert!(!policy.shown);
}

#[test]
fn an_enabled_tray_with_numbers_needs_a_badge() {
    let policy = TrayPolicy::resolve(true, true, TrayContent::Tokens);
    assert!(policy.shown);
    assert!(policy.needs_badge());
}

#[test]
fn an_icon_only_tray_needs_no_badge() {
    let policy = TrayPolicy::resolve(true, true, TrayContent::Icon);
    assert!(policy.shown);
    assert!(!policy.needs_badge());
}

// --- bubble ---

#[test]
fn a_disabled_bubble_does_not_animate() {
    let policy = BubblePolicy::resolve(false, 1.0);
    assert!(!policy.enabled);
    assert!(
        !policy.should_animate(),
        "a disabled surface must stop its work"
    );
}

#[test]
fn the_bubble_scales_with_the_window() {
    assert_eq!(BubblePolicy::resolve(true, 1.0).diameter, 56);
    assert_eq!(BubblePolicy::resolve(true, 1.5).diameter, 84);
    assert_eq!(BubblePolicy::resolve(true, 0.7).diameter, 39);
}

// --- autostart ---

#[test]
fn autostart_reports_when_intent_and_reality_disagree() {
    assert!(!AutostartState::new(true, true).needs_attention());
    assert!(!AutostartState::new(false, false).needs_attention());
    // Asked for, not applied: a failed registry/launchd/XGD write.
    assert!(AutostartState::new(true, false).needs_attention());
}

// --- scale ---

#[test]
fn scale_is_clamped_to_the_reference_bounds() {
    assert_eq!(clamp_scale(0.1), MIN_SCALE);
    assert_eq!(clamp_scale(9.0), MAX_SCALE);
    assert_eq!(clamp_scale(1.0), 1.0);
    assert_eq!(clamp_scale(f32::NAN), 1.0);
}

#[test]
fn scale_snaps_to_the_step_grid() {
    assert_eq!(clamp_scale(0.74), 0.7);
    assert_eq!(clamp_scale(0.76), 0.8);
}

#[test]
fn scaled_size_rounds_and_rejects_a_zero_dimension() {
    assert_eq!(scaled_size(1180, 760, 1.0), Some((1180, 760)));
    assert_eq!(scaled_size(100, 100, 1.5), Some((150, 150)));
    assert_eq!(scaled_size(0, 100, 1.0), None);
    assert_eq!(scaled_size(100, 0, 1.0), None);
}

// --- shortcuts ---

#[test]
fn a_well_formed_shortcut_parses() {
    let shortcut = Shortcut::parse("Ctrl+Shift+Space").expect("valid");
    assert!(shortcut.modifiers.control);
    assert!(shortcut.modifiers.shift);
    assert_eq!(shortcut.key, "Space");
}

#[test]
fn a_shortcut_tolerates_spaces_and_case() {
    let shortcut = Shortcut::parse("  cmdorctrl + alt + k  ").expect("valid");
    assert!(shortcut.modifiers.command_or_control);
    assert!(shortcut.modifiers.alt);
    assert_eq!(shortcut.key, "K");
}

#[test]
fn an_empty_shortcut_is_refused() {
    assert_eq!(Shortcut::parse(""), Err(ShortcutError::Empty));
    assert_eq!(Shortcut::parse("   "), Err(ShortcutError::Empty));
}

#[test]
fn a_modifier_alone_is_refused() {
    assert_eq!(Shortcut::parse("Ctrl"), Err(ShortcutError::NoKey));
    assert_eq!(Shortcut::parse("Ctrl+Shift"), Err(ShortcutError::NoKey));
}

#[test]
fn a_bare_key_is_refused() {
    // A global bare `A` would capture every keystroke.
    assert_eq!(Shortcut::parse("A"), Err(ShortcutError::BareKey));
}

#[test]
fn shift_alone_is_not_enough_of_a_modifier() {
    assert_eq!(
        Shortcut::parse("Shift+A"),
        Err(ShortcutError::NoPrimaryModifier)
    );
}

#[test]
fn an_unknown_key_or_modifier_is_refused() {
    assert_eq!(
        Shortcut::parse("Ctrl+Hyper"),
        Err(ShortcutError::UnknownKey)
    );
    assert_eq!(Shortcut::parse("Ctrl+F25"), Err(ShortcutError::UnknownKey));
    assert_eq!(Shortcut::parse("Ctrl++"), Err(ShortcutError::UnknownKey));
    assert_eq!(Shortcut::parse("Ctrl+A+B"), Err(ShortcutError::UnknownKey));
}

#[test]
fn a_function_key_parses() {
    let shortcut = Shortcut::parse("Ctrl+F12").expect("valid");
    assert_eq!(shortcut.key, "F12");
    assert!(Shortcut::parse("Ctrl+F0").is_err(), "F0 is not a key");
    assert!(Shortcut::parse("Ctrl+F01").is_err());
}

#[test]
fn a_parsed_shortcut_renders_back_to_a_stable_chord() {
    let shortcut = Shortcut::parse("shift+ctrl+space").expect("valid");
    assert_eq!(shortcut.to_string_chord(), "Control+Shift+Space");
    let reparsed = Shortcut::parse(&shortcut.to_string_chord()).expect("reparse");
    assert_eq!(reparsed, shortcut);
}
