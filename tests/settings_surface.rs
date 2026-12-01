//! Settings-surface tests for every section added on top of the original five.
//!
//! Two properties are the point of the file:
//!
//! - Every new field is **read** from the document, validated, and **written**
//!   back through the same revisioned save the existing fields use.
//! - An unknown field survives a save — at the top level, inside `themeColors`,
//!   and alongside the collections this app rewrites.

use std::collections::BTreeMap;
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};

use token_monitor_lite::config::{ExportEdits, Preferences, SectionEdits};
use token_monitor_lite::discovery::{HostPaths, HostPlatform, discover};
use token_monitor_lite::settings::{
    AliasGrouping, BillingInterval, CustomPrice, HomeModule, RateMode, SettingsEdits,
    SettingsValues, Subscription, SubscriptionKind, ThemeColors, TokenUnits, TrayContent,
    WindowBehavior,
};
use token_monitor_lite::storage::{NativeSettings, StoreHandle};

static NEXT: AtomicUsize = AtomicUsize::new(0);

struct Tree(PathBuf);

impl Tree {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!(
            "tm-settings-surface-{}-{}",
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

fn preferences(json: &str) -> Preferences {
    serde_json::from_str(json).expect("preferences")
}

/// The empty export view a save needs.
const NO_EXPORT: ExportEdits<'_> = ExportEdits {
    folder: None,
    interval_seconds: 60,
};

fn save(
    prefs: &Preferences,
    edits: &SettingsEdits,
    sections: &SectionEdits<'_>,
) -> serde_json::Value {
    let bytes = prefs
        .with_native_edits(&[], "UTC", &[], false, &NO_EXPORT, edits)
        .expect("scalar write");
    let merged = Preferences::from_bytes(&bytes).expect("reparse");
    let bytes = merged.with_section_edits(sections).expect("section write");
    serde_json::from_slice(&bytes).expect("json")
}

// --- defaults ---

#[test]
fn a_new_section_defaults_to_the_reference_value() {
    let values = SettingsValues::read(&preferences("{}"));
    assert_eq!(values.units, TokenUnits::Western);
    assert_eq!(values.rate_mode, RateMode::Auto);
    assert_eq!(values.window_behavior, WindowBehavior::Floating);
    assert!(!values.tray_mode);
    assert_eq!(values.tray_content, TrayContent::Tokens);
    assert_eq!(values.background_opacity, 28);
    assert!(values.limits_enabled);
    assert_eq!(
        values.limits_refresh_mode,
        token_monitor_lite::limits::RefreshMode::Fixed
    );
    assert_eq!(values.limits_refresh_ms, 300_000);
    assert!(!values.show_limit_used);
    assert!(!values.mask_limit_emails);
    assert_eq!(values.alias_grouping, AliasGrouping::Off);
    assert!(values.theme_colors.is_empty());
    assert!(values.currency_rates.is_empty());
    assert!(values.model_aliases.is_empty());
    assert!(values.custom_pricing.is_empty());
    assert!(values.subscriptions.is_empty());
    // Nothing was reported unreadable about an absent field.
    assert!(values.unreadable.is_empty());
    // The Home modules default to the reference's list, in its order.
    assert_eq!(values.home_modules, HomeModule::DEFAULT.to_vec());
}

#[test]
fn an_unreadable_new_field_is_reported_and_defaulted() {
    let values = SettingsValues::read(&preferences(
        r#"{"compactTokenUnits":"furlongs","windowBehavior":"levitating",
            "trayContent":"nonsense","limitsRefreshMode":"sometimes",
            "modelAliasGrouping":"alphabetical","backgroundImageOpacity":"opaque"}"#,
    ));
    assert_eq!(values.units, TokenUnits::Western);
    assert_eq!(values.window_behavior, WindowBehavior::Floating);
    assert_eq!(values.tray_content, TrayContent::Tokens);
    assert_eq!(
        values.limits_refresh_mode,
        token_monitor_lite::limits::RefreshMode::Fixed
    );
    assert_eq!(values.alias_grouping, AliasGrouping::Off);
    assert_eq!(values.background_opacity, 28);
    for field in [
        "compactTokenUnits",
        "windowBehavior",
        "trayContent",
        "limitsRefreshMode",
        "modelAliasGrouping",
        "backgroundImageOpacity",
    ] {
        assert!(
            values.unreadable.contains(&field),
            "{field} was not reported unreadable: {:?}",
            values.unreadable
        );
    }
}

// --- Main: modules and rates ---

#[test]
fn a_stored_module_order_is_kept_and_completed() {
    // A file written by a version that knew only three modules still shows all six.
    let values = SettingsValues::read(&preferences(r#"{"homeModuleOrder":"session,tool"}"#));
    assert_eq!(values.home_modules[0], HomeModule::Session);
    assert_eq!(values.home_modules[1], HomeModule::Tool);
    assert_eq!(values.home_modules.len(), HomeModule::DEFAULT.len());
    // Every default module is present exactly once.
    for module in HomeModule::DEFAULT {
        assert!(values.home_modules.contains(&module), "{module:?} missing");
    }
}

#[test]
fn an_unknown_module_id_does_not_drop_the_known_ones() {
    let values = SettingsValues::read(&preferences(
        r#"{"homeModuleOrder":"trends,future-widget,limits"}"#,
    ));
    assert_eq!(values.home_modules[0], HomeModule::Trends);
    assert_eq!(values.home_modules[1], HomeModule::Limits);
    assert_eq!(values.home_modules.len(), HomeModule::DEFAULT.len());
}

#[test]
fn the_module_order_round_trips_through_a_save() {
    let mut values = SettingsValues::read(&preferences("{}"));
    values.home_modules.swap(0, 5);
    let edits = SettingsEdits::default();
    let sections = SectionEdits {
        theme_colors: &values.theme_colors,
        home_modules: &values.home_modules,
        ..SectionEdits::empty(&values.theme_colors)
    };
    let document = save(&preferences("{}"), &edits, &sections);
    assert_eq!(
        document["homeModuleOrder"],
        serde_json::json!("trends,tool,model,session,device,limits")
    );
    let reread = SettingsValues::read(
        &Preferences::from_bytes(serde_json::to_vec(&document).unwrap().as_slice()).unwrap(),
    );
    assert_eq!(reread.home_modules, values.home_modules);
}

#[test]
fn a_manual_rate_is_read_except_for_usd() {
    let values = SettingsValues::read(&preferences(
        r#"{"currencyRates":{"USD":9.9,"TWD":32.5,"ZZZ":4.0,"HKD":-1}}"#,
    ));
    // USD is the base and cannot be overridden; an unknown code and a negative
    // rate are dropped.
    assert_eq!(values.currency_rates, vec![("TWD".to_owned(), 32.5)]);
}

#[test]
fn a_manual_rate_formats_without_touching_accounting() {
    let currency = token_monitor_lite::currency::Currency::Twd;
    // A manual rate only changes the text.
    let text = currency.format_from_usd_at(1.0, 40.0);
    assert_eq!(text, "NT$40.00");
    // An invalid rate falls back to the fixed table rather than producing NaN.
    assert_eq!(
        currency.format_from_usd_at(1.0, f64::NAN),
        currency.format_from_usd(1.0)
    );
    assert_eq!(
        currency.format_from_usd_at(1.0, -3.0),
        currency.format_from_usd(1.0)
    );
}

#[test]
fn a_rate_override_rejects_nonsense() {
    use token_monitor_lite::currency::parse_rate_override;
    assert_eq!(parse_rate_override("TWD", "32.5"), Some(32.5));
    assert_eq!(parse_rate_override("TWD", "0"), None);
    assert_eq!(parse_rate_override("TWD", "-1"), None);
    assert_eq!(parse_rate_override("TWD", "abc"), None);
    assert_eq!(parse_rate_override("USD", "2"), None);
    assert_eq!(parse_rate_override("ZZZ", "2"), None);
}

// --- Window ---

#[test]
fn window_and_tray_fields_round_trip() {
    let values = SettingsValues::read(&preferences(
        r#"{"windowBehavior":"desktop","trayMode":true,"trayContent":"costMonth",
            "backgroundImageOpacity":55,"compactTokenUnits":"localized"}"#,
    ));
    assert_eq!(values.window_behavior, WindowBehavior::Desktop);
    assert!(values.tray_mode);
    assert_eq!(values.tray_content, TrayContent::CostMonth);
    assert_eq!(values.background_opacity, 55);
    assert_eq!(values.units, TokenUnits::Localized);

    let edits = SettingsEdits {
        window_behavior: values.window_behavior,
        tray_mode: values.tray_mode,
        tray_content: values.tray_content,
        background_opacity: values.background_opacity,
        units: values.units,
        ..SettingsEdits::default()
    };
    let sections = SectionEdits::empty(&values.theme_colors);
    let document = save(&preferences("{}"), &edits, &sections);
    assert_eq!(document["windowBehavior"], "desktop");
    assert_eq!(document["trayMode"], true);
    assert_eq!(document["trayContent"], "costMonth");
    assert_eq!(document["backgroundImageOpacity"], 55);
    assert_eq!(document["compactTokenUnits"], "localized");
}

#[test]
fn background_opacity_is_clamped_not_rejected() {
    let high = SettingsValues::read(&preferences(r#"{"backgroundImageOpacity":140}"#));
    assert_eq!(high.background_opacity, 100);
    let low = SettingsValues::read(&preferences(r#"{"backgroundImageOpacity":-5}"#));
    assert_eq!(low.background_opacity, 0);
    assert!(
        low.unreadable.is_empty(),
        "a clamp is not an unreadable value"
    );
}

// --- Appearance: custom colours ---

#[test]
fn custom_colours_keep_only_valid_hex_and_their_unknown_keys() {
    let colors = ThemeColors::read(Some(&serde_json::json!({
        "accent": "#ABCDEF",
        "bg": "not-a-colour",
        "text": "#12345",
        "muted": "#00ff00",
        "futureKey": "#123456"
    })));
    assert_eq!(
        colors.accent.as_deref(),
        Some("#abcdef"),
        "normalised lowercase"
    );
    assert!(colors.bg.is_none(), "a non-hex value is dropped");
    assert!(colors.text.is_none(), "a 5-digit hex is not a colour");
    assert_eq!(colors.muted.as_deref(), Some("#00ff00"));
    assert!(
        colors.get("futureKey").is_none(),
        "only known keys are shown"
    );
}

#[test]
fn an_unknown_key_inside_theme_colors_survives_a_save() {
    let prefs = preferences(r##"{"themeColors":{"accent":"#111111","futureKey":"#abcdef"}}"##);
    let colors = ThemeColors::read(prefs.get_value("themeColors"));
    let sections = SectionEdits {
        theme_colors: &colors,
        ..SectionEdits::empty(&colors)
    };
    let document = save(&prefs, &SettingsEdits::default(), &sections);
    // The key this app knows is preserved, and so is the one it does not.
    assert_eq!(document["themeColors"]["accent"], "#111111");
    assert_eq!(document["themeColors"]["futureKey"], "#abcdef");
}

#[test]
fn clearing_a_colour_removes_only_that_key() {
    let prefs = preferences(r##"{"themeColors":{"accent":"#111111","bg":"#222222"}}"##);
    let mut colors = ThemeColors::read(prefs.get_value("themeColors"));
    colors.set("accent", None);
    let sections = SectionEdits {
        theme_colors: &colors,
        ..SectionEdits::empty(&colors)
    };
    let document = save(&prefs, &SettingsEdits::default(), &sections);
    assert!(document["themeColors"].get("accent").is_none());
    assert_eq!(document["themeColors"]["bg"], "#222222");
}

// --- Collection: aliases and pricing ---

#[test]
fn model_aliases_are_validated_and_deduplicated() {
    let values = SettingsValues::read(&preferences(
        r#"{"modelAliases":{"Claude-Opus-4":"opus","claude_opus_4":"dup",
            "same":"same","":"empty","long":"x"}}"#,
    ));
    // Only one entry per match key, and an alias onto itself is dropped.
    let aliases = &values.model_aliases;
    assert_eq!(aliases.len(), 2, "{aliases:?}");
    assert!(
        aliases
            .iter()
            .any(|(alias, canonical)| alias == "Claude-Opus-4" && canonical == "opus")
    );
    assert!(aliases.iter().any(|(alias, _)| alias == "long"));
}

#[test]
fn an_alias_that_maps_a_model_onto_itself_is_rejected() {
    assert!(!token_monitor_lite::settings::valid_alias("gpt-5", "GPT 5"));
    assert!(token_monitor_lite::settings::valid_alias(
        "gpt5-turbo",
        "gpt-5"
    ));
    assert!(!token_monitor_lite::settings::valid_alias("", "x"));
}

#[test]
fn custom_pricing_requires_input_or_output_and_accepts_free() {
    let values = SettingsValues::read(&preferences(
        r#"{"customModelPricing":[
            {"modelId":"a","inputPerM":1.0,"outputPerM":2.0},
            {"modelId":"b","cacheReadPerM":3.0},
            {"modelId":"c","inputPerM":0},
            {"modelId":"","inputPerM":1.0},
            {"modelId":"d","inputPerM":-1.0}
        ]}"#,
    ));
    let ids = values
        .custom_pricing
        .iter()
        .map(|price| price.model_id.as_str())
        .collect::<Vec<_>>();
    // `b` has no input/output; `""` has no id; `d` has a negative price.
    assert_eq!(ids, vec!["a", "c"]);
    // An explicit zero is "free", not "unset".
    let free = &values.custom_pricing[1];
    assert_eq!(free.input_per_m, Some(0.0));
    assert_eq!(free.output_per_m, None);
}

#[test]
fn custom_pricing_omits_an_unset_price_and_keeps_zero() {
    let entry = CustomPrice::new("m", Some(0.0), Some(2.0), None, None, None).unwrap();
    let prefs = preferences("{}");
    let prices = [entry];
    let colors = ThemeColors::default();
    let sections = SectionEdits {
        custom_pricing: &prices,
        ..SectionEdits::empty(&colors)
    };
    let document = save(&prefs, &SettingsEdits::default(), &sections);
    let row = &document["customModelPricing"][0];
    assert_eq!(row["inputPerM"], 0.0, "a present zero is kept");
    assert_eq!(row["outputPerM"], 2.0);
    assert!(
        row.get("cacheReadPerM").is_none(),
        "an unset price is omitted"
    );
}

// --- Limits ---

#[test]
fn limits_fields_round_trip_and_report() {
    let values = SettingsValues::read(&preferences(
        r#"{"limitsEnabled":false,"limitsRefreshMode":"adaptive","limitsRefreshMs":900000,
            "showLimitUsed":true,"maskLimitAccountEmails":true}"#,
    ));
    assert!(!values.limits_enabled);
    assert_eq!(
        values.limits_refresh_mode,
        token_monitor_lite::limits::RefreshMode::Adaptive
    );
    assert_eq!(values.limits_refresh_ms, 900_000);
    assert!(values.show_limit_used);
    assert!(values.mask_limit_emails);
}

#[test]
fn a_zero_refresh_interval_is_clamped_so_the_scheduler_cannot_spin() {
    let values = SettingsValues::read(&preferences(r#"{"limitsRefreshMs":0}"#));
    assert_eq!(values.limits_refresh_ms, 1_000);
    let huge = SettingsValues::read(&preferences(r#"{"limitsRefreshMs":999999999}"#));
    assert_eq!(huge.limits_refresh_ms, 86_400_000);
}

// --- Subscriptions ---

#[test]
fn a_recurring_subscription_needs_a_start_date() {
    let values = SettingsValues::read(&preferences(
        r#"{"subscriptions":[
            {"id":"a","provider":"claude","kind":"subscription","startDate":"2026-01-01",
             "amountMinor":2000,"currency":"USD","interval":"month"},
            {"id":"b","provider":"codex","kind":"subscription"},
            {"provider":"gemini","startDate":"2026-02-02"}
        ]}"#,
    ));
    // `b` has no start date; the third has no id but does have an anchor, so it is
    // accepted and given a stable derived id.
    assert_eq!(values.subscriptions.len(), 2);
    let codex_like = values
        .subscriptions
        .iter()
        .find(|sub| sub.provider == "gemini")
        .expect("gemini subscription");
    assert!(codex_like.id.starts_with("sub:gemini:"));
}

#[test]
fn a_topup_ledger_needs_at_least_one_entry() {
    let values = SettingsValues::read(&preferences(
        r#"{"subscriptions":[
            {"id":"a","provider":"openrouter","kind":"topup","topUps":[]},
            {"id":"b","provider":"deepseek","kind":"topup",
             "topUps":[{"date":"2026-03-01","amountMinor":1500}]}
        ]}"#,
    ));
    assert_eq!(values.subscriptions.len(), 1);
    let ledger = &values.subscriptions[0];
    assert_eq!(ledger.kind, SubscriptionKind::Topup);
    assert_eq!(ledger.top_ups.len(), 1);
    assert_eq!(ledger.top_ups[0].amount_minor, 1500);
}

#[test]
fn subscription_amounts_are_integer_hundredths_and_round_trip() {
    let subscription = Subscription {
        id: "s1".to_owned(),
        provider: "claude".to_owned(),
        kind: SubscriptionKind::Subscription,
        plan_name: "Max".to_owned(),
        amount_minor: 2000,
        currency: "USD".to_owned(),
        interval: BillingInterval::Month,
        interval_count: 1,
        start_date: "2026-01-01".to_owned(),
        auto_renew: true,
        note: String::new(),
        top_ups: Vec::new(),
    };
    let list = [subscription.clone()];
    let prefs = preferences("{}");
    let colors = ThemeColors::default();
    let sections = SectionEdits {
        subscriptions: &list,
        ..SectionEdits::empty(&colors)
    };
    let document = save(&prefs, &SettingsEdits::default(), &sections);
    assert_eq!(document["subscriptions"][0]["amountMinor"], 2000);
    assert_eq!(document["subscriptions"][0]["kind"], "subscription");
    assert_eq!(document["subscriptions"][0]["currency"], "USD");
    // Reading it back yields the same record, which is the round trip that matters.
    let reread = SettingsValues::read(
        &Preferences::from_bytes(serde_json::to_vec(&document).unwrap().as_slice()).unwrap(),
    );
    assert_eq!(reread.subscriptions, vec![subscription]);
}

// --- unknown-field survival, across every new section ---

#[test]
fn every_unknown_field_survives_a_full_section_save() {
    let prefs = preferences(
        r##"{
            "futureTopLevel": {"nested": [1, 2, {"deep": true}]},
            "explicitNull": null,
            "themeColors": {"accent": "#111111", "futureColor": "#222222"},
            "homeModuleOrder": "limits,tool",
            "modelAliases": {"a":"b"},
            "subscriptions": [{"id":"s","provider":"p","kind":"subscription","startDate":"2026-01-01"}],
            "somethingNew": [true, false, null]
        }"##,
    );
    let mut values = SettingsValues::read(&prefs);
    // Change every collection this app owns.
    values.home_modules.swap(0, 1);
    values.model_aliases.push(("c".to_owned(), "d".to_owned()));
    values.theme_colors.set("bg", Some("#333333"));
    values.subscriptions.clear();

    let edits = SettingsEdits::default();
    let sections = SectionEdits {
        home_modules: &values.home_modules,
        hidden_home_modules: &[],
        theme_colors: &values.theme_colors,
        currency_rates: &values.currency_rates,
        model_aliases: &values.model_aliases,
        custom_pricing: &values.custom_pricing,
        subscriptions: &values.subscriptions,
    };
    let document = save(&prefs, &edits, &sections);

    assert_eq!(
        document["futureTopLevel"],
        serde_json::json!({"nested": [1, 2, {"deep": true}]})
    );
    assert_eq!(
        document["somethingNew"],
        serde_json::json!([true, false, null])
    );
    assert!(
        document.get("explicitNull").is_some(),
        "an explicit null stays"
    );
    assert_eq!(document["themeColors"]["futureColor"], "#222222");
    // And the edits actually landed.
    assert_eq!(
        document["homeModuleOrder"],
        "tool,limits,model,session,device,trends"
    );
    assert_eq!(document["modelAliases"]["c"], "d");
    assert_eq!(document["themeColors"]["bg"], "#333333");
    assert_eq!(document["subscriptions"], serde_json::json!([]));
}

#[test]
fn saving_twice_is_stable() {
    let prefs = preferences(r#"{"keepMe":{"x":1},"homeModuleOrder":"tool"}"#);
    let values = SettingsValues::read(&prefs);
    let sections = SectionEdits::empty(&values.theme_colors);
    let first = save(&prefs, &SettingsEdits::default(), &sections);
    let second = save(
        &Preferences::from_bytes(serde_json::to_vec(&first).unwrap().as_slice()).unwrap(),
        &SettingsEdits::default(),
        &sections,
    );
    assert_eq!(
        first, second,
        "a second save over its own output is a no-op"
    );
}

// --- the revisioned save, through the real editor and store ---

fn editor(
    tree: &Tree,
    json: &str,
) -> (
    token_monitor_lite::application::SettingsEditor,
    StoreHandle,
    u64,
) {
    let discovery = discover(&tree.paths()).unwrap();
    let (store, _) = StoreHandle::open(discovery.native.clone()).unwrap();
    let stored = store
        .save_settings(0, NativeSettings::from_json_bytes(json.as_bytes()).unwrap())
        .unwrap();
    let editor = token_monitor_lite::application::SettingsEditor::new(&discovery, &stored).unwrap();
    let revision = editor.view().revision;
    (editor, store, revision)
}

#[test]
fn the_editor_reads_every_new_section() {
    let tree = Tree::new();
    let (editor, store, _) = editor(
        &tree,
        r#"{"clients":"claude","timezone":"UTC","compactTokenUnits":"localized",
            "windowBehavior":"desktop","limitsRefreshMode":"adaptive",
            "homeModuleOrder":"trends,limits","modelAliases":{"a":"b"},
            "subscriptions":[{"id":"s","provider":"p","kind":"subscription","startDate":"2026-01-01"}]}"#,
    );
    let view = editor.view();
    assert_eq!(view.appearance.units, TokenUnits::Localized);
    assert_eq!(view.appearance.window_behavior, WindowBehavior::Desktop);
    assert_eq!(
        view.appearance.limits_refresh_mode,
        token_monitor_lite::limits::RefreshMode::Adaptive
    );
    assert_eq!(view.appearance.home_modules[0], HomeModule::Trends);
    assert_eq!(
        view.appearance.model_aliases,
        vec![("a".to_owned(), "b".to_owned())]
    );
    assert_eq!(view.appearance.subscriptions.len(), 1);
    store.shutdown().unwrap();
}

#[test]
fn the_editor_saves_the_new_sections_and_keeps_unknown_fields() {
    let tree = Tree::new();
    let (editor, store, _) = editor(
        &tree,
        r##"{"clients":"claude","futureTop":{"n":1},"themeColors":{"futureKey":"#111111"}}"##,
    );
    let mut draft = editor.open_draft();
    draft.appearance.window_behavior = WindowBehavior::Desktop;
    draft.appearance.units = TokenUnits::Localized;
    draft.appearance.home_modules.swap(0, 2);
    draft.appearance.theme_colors.set("accent", Some("#abc123"));
    draft.hidden_home_modules.push(HomeModule::Device);
    let settings = editor.validate(&draft).expect("valid");
    let value: serde_json::Value = serde_json::from_slice(settings.json_bytes()).unwrap();
    assert_eq!(value["windowBehavior"], "desktop");
    assert_eq!(value["compactTokenUnits"], "localized");
    assert_eq!(value["hiddenHomeModules"], "device");
    assert_eq!(value["themeColors"]["accent"], "#abc123");
    // Unknowns survive at both levels.
    assert_eq!(value["futureTop"], serde_json::json!({"n": 1}));
    assert_eq!(value["themeColors"]["futureKey"], "#111111");
    store.shutdown().unwrap();
}

#[test]
fn a_stale_revision_is_still_refused_after_the_new_fields() {
    let tree = Tree::new();
    let (editor, store, revision) = editor(&tree, "{}");
    let mut draft = editor.open_draft();
    draft.base_revision = revision.saturating_sub(1);
    draft.appearance.window_behavior = WindowBehavior::Desktop;
    let error = editor.validate(&draft).expect_err("stale must fail");
    assert!(
        error.has(
            token_monitor_lite::application::SettingsField::Revision,
            token_monitor_lite::application::SettingsReason::Stale
        ),
        "a stale revision must be reported as stale"
    );
    store.shutdown().unwrap();
}

// --- OS integration: start at login and the global shortcut ---

#[test]
fn start_at_login_and_a_valid_shortcut_are_read() {
    let values = SettingsValues::read(&preferences(
        r#"{"startAtLogin":true,"windowToggleShortcut":"Ctrl+Shift+Space"}"#,
    ));
    assert!(values.start_at_login);
    let shortcut = values.window_shortcut.expect("shortcut");
    assert_eq!(shortcut.to_string_chord(), "Control+Shift+Space");
}

#[test]
fn an_empty_shortcut_is_unset_not_unreadable() {
    let values = SettingsValues::read(&preferences(r#"{"windowToggleShortcut":""}"#));
    assert!(values.window_shortcut.is_none());
    assert!(
        values.unreadable.is_empty(),
        "an empty shortcut is a valid 'none', not a corrupt value"
    );
}

#[test]
fn an_unparseable_shortcut_is_reported() {
    let values = SettingsValues::read(&preferences(r#"{"windowToggleShortcut":"Hyper+Q"}"#));
    assert!(values.window_shortcut.is_none());
    assert!(values.unreadable.contains(&"windowToggleShortcut"));
}

#[test]
fn start_at_login_and_a_shortcut_round_trip_through_a_save() {
    let shortcut = token_monitor_lite::window::Shortcut::parse("CmdOrCtrl+Alt+K").unwrap();
    let prefs = preferences("{}");
    let values = SettingsValues::read(&prefs);
    let edits = SettingsEdits {
        start_at_login: true,
        window_shortcut: Some(shortcut),
        ..SettingsEdits::default()
    };
    let sections = SectionEdits::empty(&values.theme_colors);
    let document = save(&prefs, &edits, &sections);
    assert_eq!(document["startAtLogin"], true);
    assert_eq!(document["windowToggleShortcut"], "CommandOrControl+Alt+K");

    // Reading it back yields the same chord.
    let reread = SettingsValues::read(
        &Preferences::from_bytes(serde_json::to_vec(&document).unwrap().as_slice()).unwrap(),
    );
    assert_eq!(
        reread.window_shortcut.unwrap().to_string_chord(),
        "CommandOrControl+Alt+K"
    );
}

#[test]
fn clearing_the_shortcut_writes_an_empty_string_not_null() {
    // The reference stores `windowToggleShortcut: ''`; a `null` would be a type
    // change the reference's reader does not expect.
    let prefs = preferences(r#"{"windowToggleShortcut":"Ctrl+Q"}"#);
    let values = SettingsValues::read(&prefs);
    let edits = SettingsEdits {
        window_shortcut: None,
        ..SettingsEdits::default()
    };
    let sections = SectionEdits::empty(&values.theme_colors);
    let document = save(&prefs, &edits, &sections);
    assert_eq!(document["windowToggleShortcut"], "");
}
