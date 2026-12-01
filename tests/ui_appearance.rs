//! Appearance, currency and language in the settings presentation.
//!
//! These check the projection: which option is marked selected, what the summary
//! lines say, and — most importantly — that an unsaved draft does not repaint the
//! window while it does move the draft's own ticks.

use std::sync::Arc;

use token_monitor_lite::accounting::TokenCounts;
use token_monitor_lite::aggregation::CanonicalSnapshot;
use token_monitor_lite::application::{
    ApplicationSnapshot, CredentialAvailability, CredentialStatus, ImportReportView, SettingsView,
    SourceAvailability, SourceChoice,
};
use token_monitor_lite::currency::Currency;
use token_monitor_lite::limits::scheduler::LimitsSnapshot;
use token_monitor_lite::runtime::{MonitorSnapshot, RuntimeMetrics, WatchStatus};
use token_monitor_lite::settings::{
    BillingInterval, Density, HomeModule, Language, MotionPreference, RateMode, SettingsValues,
    Subscription, SubscriptionKind, ThemeColors, ThemeMode,
};
use token_monitor_lite::ui::UiController;

fn monitor() -> Arc<MonitorSnapshot> {
    Arc::new(MonitorSnapshot {
        generation: 1,
        watch_policy: token_monitor_lite::watch::WatchPolicy::native(),
        runtime_generation: 1,
        runtime_initialized: true,
        settings_generation: 1,
        day_generation: 1,
        pricing_generation: 1,
        canonical: Arc::new(CanonicalSnapshot {
            generation: 1,
            timezone_name: "UTC".to_owned(),
            totals: TokenCounts::default(),
            cache_write_1h: 0,
            day_models: Arc::from([]),
            session_models: Arc::from([]),
            session_days: Arc::from([]),
            retained_periods: Arc::from([]),
            sources: Arc::from([]),
        }),
        source_health: Arc::from([]),
        watch_status: WatchStatus::Available,
        metrics: RuntimeMetrics::default(),
    })
}

fn application_snapshot(appearance: SettingsValues) -> Arc<ApplicationSnapshot> {
    Arc::new(ApplicationSnapshot {
        revision: 1,
        settings: SettingsView {
            revision: 1,
            enabled_clients: vec!["claude".to_owned()],
            timezone: "UTC".to_owned(),
            selected_source_ids: Vec::new(),
            sources: Vec::<SourceChoice>::new(),
            close_to_tray: false,
            export_folder: None,
            export_interval_seconds: 60,
            appearance,
            hidden_home_modules: Vec::new(),
            limit_providers: None,
            provider_settings: token_monitor_lite::config::ProviderLimitsSettings::default(),
        },
        draft: None,
        import_report: ImportReportView::default(),
        monitor: None,
        source_availability: SourceAvailability::Unavailable,
        credential_status: CredentialStatus {
            availability: CredentialAvailability::Available,
            pending: false,
        },
        notice: None,
        limits: LimitsSnapshot::default(),
        provider_settings: token_monitor_lite::config::ProviderLimitsSettings::default(),
        daily_history: Vec::new(),
        configured_limit_credentials: Default::default(),
        limit_credential_notice: None,
        credential_probe_event: None,
    })
}

fn controller(appearance: SettingsValues) -> UiController {
    let mut controller = UiController::new();
    // A fixed clock keeps the projections deterministic.
    controller.set_clock_ms(1_794_571_200_000);
    controller.accept_snapshot(monitor());
    controller.accept_application_snapshot(application_snapshot(appearance));
    controller
}

#[test]
fn the_committed_theme_marks_exactly_one_option_selected() {
    for theme in ThemeMode::ALL {
        let values = SettingsValues {
            theme,
            ..SettingsValues::default()
        };
        let settings = controller(values).presentation().settings;
        assert_eq!(settings.theme_options.len(), 3);
        let selected = settings
            .theme_options
            .iter()
            .filter(|row| row.selected)
            .collect::<Vec<_>>();
        assert_eq!(selected.len(), 1, "theme {theme:?} selected {selected:?}");
        assert_eq!(selected[0].value, theme.wire());
    }
}

#[test]
fn every_choice_group_offers_the_documented_values() {
    let settings = controller(SettingsValues::default())
        .presentation()
        .settings;
    assert_eq!(
        settings
            .theme_options
            .iter()
            .map(|row| row.value.as_str())
            .collect::<Vec<_>>(),
        ["system", "light", "dark"]
    );
    assert_eq!(
        settings
            .density_options
            .iter()
            .map(|row| row.value.as_str())
            .collect::<Vec<_>>(),
        ["comfortable", "compact"]
    );
    assert_eq!(
        settings
            .motion_options
            .iter()
            .map(|row| row.value.as_str())
            .collect::<Vec<_>>(),
        ["system", "on", "off"]
    );
    assert_eq!(
        settings
            .currency_options
            .iter()
            .map(|row| row.value.as_str())
            .collect::<Vec<_>>(),
        ["USD", "TWD", "HKD", "CNY"]
    );
    assert_eq!(
        settings
            .language_options
            .iter()
            .map(|row| row.value.as_str())
            .collect::<Vec<_>>(),
        ["auto", "en", "zh-TW", "zh-CN", "ko", "ja", "pt-BR"]
    );
}

#[test]
fn the_currency_summary_says_accounting_stays_in_usd() {
    // The one line a user reads before changing this must not imply totals move.
    let values = SettingsValues {
        currency: Currency::Twd,
        ..SettingsValues::default()
    };
    let settings = controller(values).presentation().settings;
    assert!(settings.currency_summary.contains("TWD"));
    assert!(
        settings
            .currency_summary
            .to_ascii_lowercase()
            .contains("usd"),
        "the summary must name the accounting currency: {}",
        settings.currency_summary
    );
}

#[test]
fn an_unreadable_setting_is_surfaced_not_swallowed() {
    let values = SettingsValues {
        unreadable: vec!["themeMode", "currency"],
        ..SettingsValues::default()
    };
    let settings = controller(values).presentation().settings;
    assert!(settings.settings_warnings.contains("themeMode"));
    assert!(settings.settings_warnings.contains("currency"));
}

#[test]
fn a_clean_document_has_no_warning_line() {
    let settings = controller(SettingsValues::default())
        .presentation()
        .settings;
    assert!(settings.settings_warnings.is_empty());
}

#[test]
fn editing_the_draft_moves_the_tick_without_repainting() {
    let mut controller = controller(SettingsValues::default());
    let before = controller.presentation();
    assert_eq!(before.appearance.theme, ThemeMode::System);
    assert_eq!(
        before.appearance.dark,
        token_monitor_lite::system_palette::detect().dark
    );

    controller.set_theme("light");
    controller.set_currency("TWD");
    let after = controller.presentation();
    // Still the committed appearance: nothing repaints before Save.
    assert_eq!(after.appearance.theme, ThemeMode::System);
    assert_eq!(after.appearance.currency, Currency::Usd);
    // But the draft's own ticks moved.
    let light = after
        .settings
        .theme_options
        .iter()
        .find(|row| row.value == "light")
        .expect("light option");
    assert!(light.selected, "the draft tick did not move");
    let twd = after
        .settings
        .currency_options
        .iter()
        .find(|row| row.value == "TWD")
        .expect("TWD option");
    assert!(twd.selected);
}

#[test]
fn an_unrecognised_choice_is_ignored_rather_than_defaulted() {
    // A stray or stale value must not silently reset the stored choice.
    let mut controller = controller(SettingsValues::default());
    controller.set_theme("midnight");
    controller.set_currency("EUR");
    controller.set_language("fr");
    let settings = controller.presentation().settings;
    let system = settings
        .theme_options
        .iter()
        .find(|row| row.value == "system")
        .expect("system option");
    assert!(system.selected, "an unknown theme reset the choice");
    let usd = settings
        .currency_options
        .iter()
        .find(|row| row.value == "USD")
        .expect("USD option");
    assert!(usd.selected);
}

#[test]
fn the_language_names_stay_readable_in_every_locale() {
    let settings = controller(SettingsValues::default())
        .presentation()
        .settings;
    let labels = settings
        .language_options
        .iter()
        .map(|row| row.label.as_str())
        .collect::<Vec<_>>();
    for expected in [
        "繁體中文",
        "简体中文",
        "한국어",
        "日本語",
        "Português (Brasil)",
    ] {
        assert!(labels.contains(&expected), "missing {expected}");
    }
}

#[test]
fn the_appearance_summary_reflects_the_draft() {
    let mut controller = controller(SettingsValues::default());
    controller.set_theme("dark");
    controller.set_density("compact");
    let settings = controller.presentation().settings;
    assert!(settings.appearance_summary.contains("Dark"));
    assert!(settings.appearance_summary.contains("Compact"));
}

#[test]
fn every_committed_appearance_value_reaches_the_projection() {
    // One pass over all five fields, so a field wired to the wrong accessor shows
    // up as a mismatch rather than passing by default.
    let values = SettingsValues {
        theme: ThemeMode::Light,
        density: Density::Compact,
        motion: MotionPreference::Off,
        language: Language::Ko,
        currency: Currency::Hkd,
        ..SettingsValues::default()
    };
    let presentation = controller(values).presentation();
    assert_eq!(presentation.appearance.theme, ThemeMode::Light);
    assert!(!presentation.appearance.dark, "light mode must not be dark");
    assert_eq!(presentation.appearance.density, Density::Compact);
    assert!(
        !presentation.appearance.reduced_motion,
        "Off must not reduce"
    );
    assert_eq!(presentation.appearance.language, Language::Ko);
    assert_eq!(presentation.appearance.currency, Currency::Hkd);
}

// --- the settings sections added on top of the original five ---

#[test]
fn the_home_module_rows_show_order_and_visibility() {
    let mut modules = HomeModule::DEFAULT.to_vec();
    modules.swap(0, 5);
    modules.retain(|module| *module != HomeModule::Device);
    let values = SettingsValues {
        home_modules: modules,
        ..SettingsValues::default()
    };
    let settings = controller(values).presentation().settings;
    assert_eq!(settings.home_module_rows[0].id, "trends");
    assert_eq!(settings.home_module_rows[0].position, 1);
    // A module dropped from the order is not silently hidden: it is absent from
    // the rows entirely, which is what a save would then store.
    assert!(
        !settings
            .home_module_rows
            .iter()
            .any(|row| row.id == "device"),
        "a module removed from the order still rendered"
    );
}

#[test]
fn the_colour_rows_fall_back_to_the_reference_palette() {
    let settings = controller(SettingsValues::default())
        .presentation()
        .settings;
    let accent = settings
        .color_rows
        .iter()
        .find(|row| row.key == "accent")
        .expect("accent row");
    assert_eq!(accent.value, "#b7ead4", "the reference default");
    assert!(!accent.overridden, "an unset colour is not an override");
}

#[test]
fn an_overridden_colour_is_marked_and_shown() {
    let mut colors = ThemeColors::default();
    colors.set("accent", Some("#123456"));
    let values = SettingsValues {
        theme_colors: colors,
        ..SettingsValues::default()
    };
    let settings = controller(values).presentation().settings;
    let accent = settings
        .color_rows
        .iter()
        .find(|row| row.key == "accent")
        .unwrap();
    assert_eq!(accent.value, "#123456");
    assert!(accent.overridden);
}

#[test]
fn the_currency_rate_summary_names_the_mode_and_rate() {
    let values = SettingsValues {
        currency: Currency::Twd,
        rate_mode: RateMode::Manual,
        currency_rates: vec![("TWD".to_owned(), 40.0)],
        ..SettingsValues::default()
    };
    let settings = controller(values).presentation().settings;
    assert!(
        settings.currency_rate_summary.contains("40.0000"),
        "got {:?}",
        settings.currency_rate_summary
    );
    assert!(settings.currency_rate_summary.contains("Manual"));
}

#[test]
fn usd_has_no_overridable_rate() {
    let settings = controller(SettingsValues::default())
        .presentation()
        .settings;
    assert!(settings.currency_rate_summary.contains("base currency"));
}

#[test]
fn subscription_rows_format_the_amount_in_its_own_currency() {
    let values = SettingsValues {
        subscriptions: vec![Subscription {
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
        }],
        ..SettingsValues::default()
    };
    let settings = controller(values).presentation().settings;
    assert_eq!(settings.subscription_rows.len(), 1);
    let row = &settings.subscription_rows[0];
    assert_eq!(row.amount, "$20.00");
    assert_eq!(row.cadence, "per month");
    assert!(row.renews.contains("Renews"));
}

#[test]
fn the_new_choice_sets_have_exactly_one_selection() {
    let settings = controller(SettingsValues::default())
        .presentation()
        .settings;
    for options in [
        &settings.currency_rate_mode_options,
        &settings.unit_options,
        &settings.window_behavior_options,
        &settings.tray_content_options,
        &settings.alias_grouping_options,
        &settings.limits_refresh_mode_options,
    ] {
        assert!(!options.is_empty());
        assert_eq!(
            options.iter().filter(|option| option.selected).count(),
            1,
            "a choice set must have exactly one selected option: {options:?}"
        );
    }
}

#[test]
fn the_controller_edits_the_new_fields_in_the_draft_only() {
    let mut controller = controller(SettingsValues::default());
    controller.set_window_behavior("desktop");
    controller.set_units("localized");
    controller.set_theme_color("bg", "#0b0c0e");
    controller.set_background_opacity(140);
    controller.move_home_module("trends", -1);
    controller.toggle_home_module("device");
    let settings = controller.presentation().settings;
    // Clamped, normalised, reordered — and every change visible in the draft.
    assert_eq!(settings.background_opacity, 100);
    assert_eq!(
        settings
            .color_rows
            .iter()
            .find(|row| row.key == "bg")
            .unwrap()
            .value,
        "#0b0c0e"
    );
    assert_eq!(settings.home_module_rows[4].id, "trends");
    assert!(
        !settings
            .home_module_rows
            .iter()
            .find(|row| row.id == "device")
            .unwrap()
            .visible
    );
}

#[test]
fn an_invalid_colour_does_not_clear_a_stored_one() {
    let mut controller = controller(SettingsValues::default());
    controller.set_theme_color("accent", "#112233");
    // A half-typed value is ignored rather than stored.
    controller.set_theme_color("accent", "#1122");
    let settings = controller.presentation().settings;
    assert_eq!(
        settings
            .color_rows
            .iter()
            .find(|row| row.key == "accent")
            .unwrap()
            .value,
        "#112233"
    );
}

#[test]
fn an_alias_onto_itself_is_never_added() {
    let mut controller = controller(SettingsValues::default());
    controller.add_model_alias("gpt 5", "GPT-5");
    controller.add_model_alias("gpt5-turbo", "gpt-5");
    let settings = controller.presentation().settings;
    assert_eq!(settings.alias_rows.len(), 1);
    assert_eq!(settings.alias_rows[0].alias, "gpt5-turbo");
}

#[test]
fn a_subscription_without_its_anchor_is_never_added() {
    let mut controller = controller(SettingsValues::default());
    controller.upsert_subscription(Subscription {
        id: "bad".to_owned(),
        provider: "claude".to_owned(),
        kind: SubscriptionKind::Subscription,
        plan_name: String::new(),
        amount_minor: 100,
        currency: "USD".to_owned(),
        interval: BillingInterval::Month,
        interval_count: 0,
        start_date: String::new(),
        auto_renew: true,
        note: String::new(),
        top_ups: Vec::new(),
    });
    assert!(
        controller
            .presentation()
            .settings
            .subscription_rows
            .is_empty()
    );
}
