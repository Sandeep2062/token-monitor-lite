//! Pure bounded presentation over immutable monitor snapshots. This module
//! performs no I/O and never exposes source paths or parser diagnostics.

use crate::accounting::TokenCounts;
use crate::aggregation::BucketTimezone;
use crate::aggregation::SessionModelRollup;
use crate::analytics::{
    DayState, UsagePeriod, daily_series, model_breakdown, monthly_rollups, period_totals,
};
use crate::application::{
    ApplicationCommand, ApplicationNotice, ApplicationSnapshot, CredentialAvailability,
    ProviderCredentialEntry, SettingsDraft, SettingsView, SourceChoice,
};
use crate::credentials::CredentialMaterial;
use crate::pricing::{CostEstimate, PricingCatalog, estimate};
use crate::runtime::{MonitorSnapshot, SourceHealthStatus, WatchStatus};
use crate::sources::{SourceFormat, SourceId};
use crate::storage::{ActivationState, ImportState, PreserveState};
use chrono::{DateTime, Datelike as _};
use std::cmp::Reverse;
use std::collections::BTreeSet;
use std::str::FromStr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

pub const SESSION_PAGE_SIZE: usize = 50;
pub const HOME_RECENT_LIMIT: usize = 5;
/// Days of history the Trends view spans.
///
/// Matches `analytics::MAX_TREND_DAYS`, which is the reference's "roughly the last
/// 370 days" (`docs/export.md`). Daily granularity, not monthly: the monthly
/// rollups are derived from this same series.
pub const TREND_DAYS: usize = crate::analytics::MAX_TREND_DAYS;

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct SessionIdentity {
    pub client: String,
    pub session: String,
    pub model: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SessionRow {
    pub identity: SessionIdentity,
    pub selection_key: String,
    /// The resolved display title, empty when none is known or titles are hidden.
    pub title: String,
    /// The project label, empty when unknown.
    pub project: String,
    /// The relationship group, empty when the session stands alone.
    pub group: String,
    pub last_activity: String,
    pub input: String,
    pub output: String,
    pub cache: String,
    pub reasoning: String,
    pub tracked_tokens: String,
    pub cost: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SourceSeverity {
    Healthy,
    Waiting,
    Retained,
    WatcherUnavailable,
    Failed,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SourceHealthRow {
    pub name: String,
    pub format: String,
    /// The client, so a row identifies itself without its path.
    pub client: String,
    /// `detected`, `missing`, `unavailable` or `not-applicable`: whether the store
    /// was found, which is a different question from what reading it returned.
    pub availability: String,
    pub status: String,
    pub detail: String,
    pub severity: SourceSeverity,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HomeSummary {
    pub tracked_tokens: String,
    /// The same total as a number, for callers that need to abbreviate it.
    pub tracked: u128,
    pub input: String,
    pub output: String,
    pub cache: String,
    pub reasoning: String,
    pub cost: String,
    pub has_usage: bool,
    pub empty_message: String,
    pub source_headline: String,
    pub period_heading: String,
    pub period_index: i32,
    pub input_permille: i32,
    pub output_permille: i32,
    pub cache_permille: i32,
    pub reasoning_permille: i32,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SettingsClientRow {
    pub id: String,
    pub label: String,
    pub enabled: bool,
    pub committed: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SettingsSourceRow {
    pub id: String,
    pub name: String,
    pub client: String,
    pub selected: bool,
    pub committed: bool,
    pub status: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ImportReportRow {
    pub artifact: String,
    pub preservation: String,
    pub semantic_import: String,
    pub activation: String,
    pub records: String,
}

#[derive(Clone, Debug, PartialEq)]
pub struct SettingsPresentation {
    pub revision: u64,
    pub committed_timezone: String,
    pub draft_timezone: String,
    pub clients: Vec<SettingsClientRow>,
    pub sources: Vec<SettingsSourceRow>,
    pub import_rows: Vec<ImportReportRow>,
    pub credential_status: String,
    pub save_enabled: bool,
    pub cancel_enabled: bool,
    pub validation_notice: String,
    pub notice: String,
    pub committed_close_to_tray: bool,
    pub draft_close_to_tray: bool,
    pub tray_capable: bool,
    /// The folder auto-export writes to, or empty when it is off.
    pub export_folder: String,
    pub export_notice: String,
    /// Whether auto-export is on, so the button can say which way it will go.
    pub export_enabled: bool,
    /// Appearance, currency and language choices, in display order.
    pub theme_options: Vec<ChoiceRow>,
    pub density_options: Vec<ChoiceRow>,
    pub motion_options: Vec<ChoiceRow>,
    pub currency_options: Vec<ChoiceRow>,
    pub language_options: Vec<ChoiceRow>,
    /// Short lines summarising the committed values.
    pub appearance_summary: String,
    pub currency_summary: String,
    pub language_summary: String,
    /// Unreadable fields found in the settings file, so the UI can say it is
    /// using a default rather than implying the file agreed.
    pub settings_warnings: String,
    /// The providers a credential can be entered for, in catalog order.
    pub limit_providers: Vec<LimitCredentialProviderRow>,
    /// Which provider's credential fields are shown.
    pub selected_limit_provider: String,
    /// The selected provider's credential fields, with unsaved drafts only.
    pub limit_credential_fields: Vec<LimitCredentialFieldRow>,
    /// Non-secret choices for the selected provider, with the draft ticked.
    pub limit_setting_options: Vec<LimitSettingOptionRow>,
    pub volcengine_region_draft: String,
    pub volcengine_agent_region_draft: String,
    /// The last credential save or clear, in words.
    pub limit_credential_notice: String,
    /// Whether a non-empty draft or a changed setting exists to save.
    pub limit_credential_save_enabled: bool,
    /// Whether anything is configured that a clear could remove.
    pub limit_credential_clear_enabled: bool,

    // --- Main: Home modules and display currency ---
    pub home_module_rows: Vec<HomeModuleRow>,
    pub currency_rate_mode_options: Vec<ChoiceRow>,
    /// The manual rate for the selected currency, or empty when none is set.
    pub currency_rate_draft: String,
    /// The effective rate and its source, in words.
    pub currency_rate_summary: String,
    pub unit_options: Vec<ChoiceRow>,
    pub unit_summary: String,

    // --- Window ---
    pub window_behavior_options: Vec<ChoiceRow>,
    pub tray_mode: bool,
    pub tray_content_options: Vec<ChoiceRow>,
    pub background_opacity: i32,

    // --- Appearance: custom colours ---
    pub color_rows: Vec<ColorRow>,

    // --- Collection: aliases and custom pricing ---
    pub alias_grouping_options: Vec<ChoiceRow>,
    pub alias_rows: Vec<AliasRow>,
    pub custom_price_rows: Vec<CustomPriceRow>,

    // --- Limits ---
    pub limits_enabled: bool,
    pub limits_refresh_mode_options: Vec<ChoiceRow>,
    pub limits_refresh_ms: u64,
    pub show_limit_used: bool,
    pub mask_limit_emails: bool,

    // --- Subscriptions ---
    pub subscription_rows: Vec<SubscriptionRow>,

    // --- OS integration ---
    pub start_at_login: bool,
    /// Whether the OS reflects the stored intent; false when a write failed.
    pub start_at_login_applied: bool,
    /// The stored chord, or empty when unset.
    pub window_shortcut: String,
    /// Why a chord could not be registered, or empty.
    pub window_shortcut_notice: String,
}

impl Default for SettingsPresentation {
    fn default() -> Self {
        Self {
            revision: 0,
            committed_timezone: "UTC".to_owned(),
            draft_timezone: "UTC".to_owned(),
            clients: client_rows(
                &SettingsView {
                    revision: 0,
                    enabled_clients: Vec::new(),
                    timezone: "UTC".to_owned(),
                    selected_source_ids: Vec::new(),
                    sources: Vec::new(),
                    close_to_tray: false,
                    export_folder: None,
                    export_interval_seconds: crate::export::schedule::DEFAULT_INTERVAL_SECONDS,
                    appearance: crate::settings::SettingsValues::default(),
                    hidden_home_modules: Vec::new(),
                    limit_providers: None,
                    provider_settings: crate::config::ProviderLimitsSettings::default(),
                },
                None,
            ),
            sources: Vec::new(),
            import_rows: Vec::new(),
            credential_status: "Unavailable".to_owned(),
            save_enabled: false,
            cancel_enabled: false,
            validation_notice: String::new(),
            notice: "Settings are unavailable until startup completes.".to_owned(),
            committed_close_to_tray: false,
            draft_close_to_tray: false,
            tray_capable: crate::tray::tray_capable(),
            export_folder: String::new(),
            export_notice: String::new(),
            export_enabled: false,
            theme_options: theme_options(crate::settings::ThemeMode::System),
            density_options: density_options(crate::settings::Density::Comfortable),
            motion_options: motion_options(crate::settings::MotionPreference::System),
            currency_options: currency_options(crate::currency::Currency::Usd),
            language_options: language_options(crate::settings::Language::En),
            appearance_summary: String::new(),
            currency_summary: String::new(),
            language_summary: String::new(),
            settings_warnings: String::new(),
            limit_providers: Vec::new(),
            selected_limit_provider: "zai".to_owned(),
            limit_credential_fields: Vec::new(),
            limit_setting_options: Vec::new(),
            volcengine_region_draft: crate::config::ProviderLimitsSettings::default()
                .volcengine_region,
            volcengine_agent_region_draft: crate::config::ProviderLimitsSettings::default()
                .volcengine_agent_region,
            limit_credential_notice: String::new(),
            limit_credential_save_enabled: false,
            limit_credential_clear_enabled: false,
            home_module_rows: home_module_rows(&crate::settings::HomeModule::DEFAULT, &[]),
            currency_rate_mode_options: rate_mode_options(crate::settings::RateMode::Auto),
            currency_rate_draft: String::new(),
            currency_rate_summary: String::new(),
            unit_options: unit_options(crate::settings::TokenUnits::Western),
            unit_summary: String::new(),
            window_behavior_options: window_behavior_options(
                crate::settings::WindowBehavior::Floating,
            ),
            tray_mode: false,
            tray_content_options: tray_content_options(crate::settings::TrayContent::Tokens),
            background_opacity: i32::from(crate::settings::DEFAULT_BACKGROUND_OPACITY),
            color_rows: color_rows(&crate::settings::ThemeColors::default()),
            alias_grouping_options: alias_grouping_options(crate::settings::AliasGrouping::Off),
            alias_rows: Vec::new(),
            custom_price_rows: Vec::new(),
            limits_enabled: true,
            limits_refresh_mode_options: refresh_mode_options(crate::limits::RefreshMode::Fixed),
            limits_refresh_ms: crate::settings::DEFAULT_LIMITS_REFRESH_MS,
            show_limit_used: false,
            mask_limit_emails: false,
            subscription_rows: Vec::new(),
            start_at_login: false,
            start_at_login_applied: false,
            window_shortcut: String::new(),
            window_shortcut_notice: String::new(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TrendRow {
    pub label: String,
    pub total: String,
    pub permille: i32,
}

/// How a heatmap cell should be drawn.
///
/// `Unknown` is a distinct state, never the empty one: a day with no evidence must
/// not look like a day with zero usage.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HeatCell {
    Unknown,
    Empty,
    Level1,
    Level2,
    Level3,
    Level4,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HeatmapCell {
    /// ISO date, for the accessible label.
    pub date: String,
    pub level: HeatCell,
    /// Full text, e.g. "2026-07-03 · 12,345 tokens" or "2026-07-03 · unknown".
    pub tooltip: String,
}

/// One row of the heatmap grid: a weekday across 53 weeks.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HeatmapRow {
    /// `Mon` … `Sun`.
    pub weekday: String,
    pub cells: Vec<HeatmapCell>,
}

/// A month of the history.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MonthRow {
    /// `YYYY-MM`.
    pub month: String,
    pub total: String,
    pub permille: i32,
    /// True when some of the month's days are unknown.
    pub partial: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TrendsPresentation {
    pub headline: String,
    /// Generation speed over the window, or a reason there is no reading.
    ///
    /// Derived from summed timed-output counters, never from a per-day average of
    /// rates: see `history::daily::Speed`.
    pub speed: String,
    pub rows: Vec<TrendRow>,
    /// Monthly rollups, oldest first.
    pub months: Vec<MonthRow>,
    /// Seven weekday rows of 53 cells, oldest week first.
    pub heatmap: Vec<HeatmapRow>,
    /// The heatmap's legend text, so a reader knows what `Unknown` looks like.
    pub heatmap_note: String,
    /// Days counted as observed versus unknown in the window.
    pub known_days: usize,
    pub unknown_days: usize,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ModelRow {
    pub label: String,
    pub total: String,
    pub cost: String,
    pub permille: i32,
}

/// The resolved appearance the window should draw with.
///
/// Resolved from the *committed* settings, not the draft: the theme applies when
/// Save succeeds, like every other setting, so an abandoned draft cannot leave the
/// window repainted in a theme that was never stored.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AppearancePresentation {
    pub theme: crate::settings::ThemeMode,
    pub dark: bool,
    pub density: crate::settings::Density,
    pub reduced_motion: bool,
    pub language: crate::settings::Language,
    pub currency: crate::currency::Currency,
}

/// Committed window lifecycle settings, as `main.rs` needs them.
///
/// Kept apart from [`AppearancePresentation`] because these change the OS window
/// (stacking, size, tray) rather than the palette, and because `main.rs` applies
/// them through the platform layer, not through a Slint property alone.
#[derive(Clone, Debug, PartialEq)]
pub struct WindowPresentation {
    pub behavior: crate::settings::WindowBehavior,
    pub tray_mode: bool,
    pub tray_content: crate::settings::TrayContent,
    pub close_to_tray: bool,
    /// Logical size before scale, from the Slint `preferred-width`/`height`.
    pub logical_size: (u32, u32),
    pub scale: f32,
    pub hidden_by_user: bool,
}

impl Default for WindowPresentation {
    fn default() -> Self {
        Self {
            behavior: crate::settings::WindowBehavior::Floating,
            tray_mode: false,
            tray_content: crate::settings::TrayContent::Tokens,
            close_to_tray: false,
            logical_size: (1180, 760),
            scale: 1.0,
            hidden_by_user: false,
        }
    }
}

impl Default for AppearancePresentation {
    fn default() -> Self {
        Self {
            theme: crate::settings::ThemeMode::System,
            dark: true,
            density: crate::settings::Density::Comfortable,
            reduced_motion: false,
            language: crate::settings::Language::En,
            currency: crate::currency::Currency::Usd,
        }
    }
}

impl AppearancePresentation {
    fn resolve(values: &crate::settings::SettingsValues, system_locale: &str) -> Self {
        let system = crate::system_palette::detect();
        Self {
            theme: values.theme,
            dark: values.theme.is_dark(system.dark),
            density: values.density,
            reduced_motion: values.motion.should_reduce(system.reduce_motion),
            language: values.language.resolve(system_locale),
            currency: values.currency,
        }
    }

    /// Format a USD amount for display. Accounting stays in USD; only the text
    /// changes, which is why this returns a string.
    pub fn format_cost(&self, usd: f64) -> String {
        self.currency.format_from_usd(usd)
    }
}

/// One selectable option in a settings section.
///
/// `label` is the source string Slint translates; `selected` drives both the tick
/// and the accessible state, so a screen reader reports the same choice the eye
/// sees.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ChoiceRow {
    /// The wire value, used as the identity when the row is clicked.
    pub value: String,
    pub label: String,
    pub selected: bool,
}

fn theme_options(current: crate::settings::ThemeMode) -> Vec<ChoiceRow> {
    use crate::settings::ThemeMode;
    [ThemeMode::System, ThemeMode::Light, ThemeMode::Dark]
        .into_iter()
        .map(|mode| ChoiceRow {
            value: mode.wire().to_owned(),
            label: match mode {
                ThemeMode::System => "System",
                ThemeMode::Light => "Light",
                ThemeMode::Dark => "Dark",
            }
            .to_owned(),
            selected: mode == current,
        })
        .collect()
}

fn density_options(current: crate::settings::Density) -> Vec<ChoiceRow> {
    use crate::settings::Density;
    [Density::Comfortable, Density::Compact]
        .into_iter()
        .map(|density| ChoiceRow {
            value: density.wire().to_owned(),
            label: match density {
                Density::Comfortable => "Comfortable",
                Density::Compact => "Compact",
            }
            .to_owned(),
            selected: density == current,
        })
        .collect()
}

fn motion_options(current: crate::settings::MotionPreference) -> Vec<ChoiceRow> {
    use crate::settings::MotionPreference;
    [
        MotionPreference::System,
        MotionPreference::On,
        MotionPreference::Off,
    ]
    .into_iter()
    .map(|motion| ChoiceRow {
        value: motion.wire().to_owned(),
        label: match motion {
            MotionPreference::System => "System",
            MotionPreference::On => "On",
            MotionPreference::Off => "Off",
        }
        .to_owned(),
        selected: motion == current,
    })
    .collect()
}

fn currency_options(current: crate::currency::Currency) -> Vec<ChoiceRow> {
    use crate::currency::Currency;
    [
        (Currency::Usd, "USD - US Dollar"),
        (Currency::Twd, "TWD - New Taiwan Dollar"),
        (Currency::Hkd, "HKD - Hong Kong Dollar"),
        (Currency::Cny, "CNY - Chinese Yuan"),
    ]
    .into_iter()
    .map(|(currency, label)| ChoiceRow {
        value: currency.code().to_owned(),
        label: label.to_owned(),
        selected: currency == current,
    })
    .collect()
}

/// One Home module row: its id, its label, and whether it is shown.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HomeModuleRow {
    pub id: String,
    pub label: String,
    pub visible: bool,
    /// Position in the order, 1-based, so the user can see and reason about it.
    pub position: usize,
}

/// One custom colour override row.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ColorRow {
    pub key: String,
    pub label: String,
    /// The effective hex, showing the reference default when unset.
    pub value: String,
    /// Whether this is an override rather than the default.
    pub overridden: bool,
}

/// One model alias row.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AliasRow {
    pub alias: String,
    pub canonical: String,
}

/// One custom pricing row, with the numbers pre-formatted for display.
#[derive(Clone, Debug, PartialEq)]
pub struct CustomPriceRow {
    pub model: String,
    pub input: String,
    pub output: String,
    pub cache_read: String,
    pub cache_write: String,
}

/// One subscription row, with the amount already formatted in its own currency.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SubscriptionRow {
    pub id: String,
    pub provider: String,
    pub kind: String,
    pub plan: String,
    pub amount: String,
    pub cadence: String,
    pub renews: String,
}

fn home_module_label(module: crate::settings::HomeModule) -> &'static str {
    use crate::settings::HomeModule;
    match module {
        HomeModule::Limits => "Limits",
        HomeModule::Tool => "Tools",
        HomeModule::Model => "Models",
        HomeModule::Session => "Sessions",
        HomeModule::Device => "Devices",
        HomeModule::Trends => "Trends",
    }
}

/// The reference's default palette, so an unset override shows what is in effect.
fn default_theme_color(key: &str) -> &'static str {
    match key {
        "accent" => "#b7ead4",
        "chart" => "#73bdf5",
        "bg" => "#303438",
        "text" => "#eef5fb",
        "muted" => "#a3adbb",
        _ => "#000000",
    }
}

fn color_label(key: &str) -> &'static str {
    match key {
        "accent" => "Accent",
        "chart" => "Chart",
        "bg" => "Background",
        "text" => "Text",
        "muted" => "Muted text",
        _ => "Colour",
    }
}

fn rate_mode_options(current: crate::settings::RateMode) -> Vec<ChoiceRow> {
    use crate::settings::RateMode;
    RateMode::ALL
        .into_iter()
        .map(|mode| ChoiceRow {
            value: mode.wire().to_owned(),
            label: match mode {
                RateMode::Auto => "Auto rate",
                RateMode::Manual => "Manual rate",
            }
            .to_owned(),
            selected: mode == current,
        })
        .collect()
}

fn unit_options(current: crate::settings::TokenUnits) -> Vec<ChoiceRow> {
    use crate::settings::TokenUnits;
    TokenUnits::ALL
        .into_iter()
        .map(|units| ChoiceRow {
            value: units.wire().to_owned(),
            label: match units {
                TokenUnits::Western => "Western (1.2M)",
                TokenUnits::Localized => "Localized units",
            }
            .to_owned(),
            selected: units == current,
        })
        .collect()
}

fn window_behavior_options(current: crate::settings::WindowBehavior) -> Vec<ChoiceRow> {
    use crate::settings::WindowBehavior;
    WindowBehavior::ALL
        .into_iter()
        .map(|behavior| ChoiceRow {
            value: behavior.wire().to_owned(),
            label: match behavior {
                WindowBehavior::Floating => "Float above other apps",
                WindowBehavior::Normal => "Normal window",
                WindowBehavior::Desktop => "Desktop pinned",
            }
            .to_owned(),
            selected: behavior == current,
        })
        .collect()
}

fn tray_content_options(current: crate::settings::TrayContent) -> Vec<ChoiceRow> {
    use crate::settings::TrayContent;
    TrayContent::ALL
        .into_iter()
        .map(|content| ChoiceRow {
            value: content.wire().to_owned(),
            label: tray_content_label(content).to_owned(),
            selected: content == current,
        })
        .collect()
}

fn tray_content_label(content: crate::settings::TrayContent) -> &'static str {
    use crate::settings::TrayContent;
    match content {
        TrayContent::Tokens => "Today's tokens",
        TrayContent::Cost => "Today's cost",
        TrayContent::Both => "Today's tokens and cost",
        TrayContent::TokensMonth => "This month's tokens",
        TrayContent::CostMonth => "This month's cost",
        TrayContent::BothMonth => "This month's tokens and cost",
        TrayContent::TokensAll => "All-time tokens",
        TrayContent::CostAll => "All-time cost",
        TrayContent::BothAll => "All-time tokens and cost",
        TrayContent::LimitsAllSessions => "Limits and live sessions",
        TrayContent::LiveTokenRate => "Live token rate",
        TrayContent::Bars => "Usage bars",
        TrayContent::BarsSession => "Session bars",
        TrayContent::BarsWeekly => "Weekly bars",
        TrayContent::BarsAllSessions => "All-session bars",
        TrayContent::Icon => "Icon only",
        TrayContent::Custom => "Custom layout",
    }
}

fn alias_grouping_options(current: crate::settings::AliasGrouping) -> Vec<ChoiceRow> {
    use crate::settings::AliasGrouping;
    AliasGrouping::ALL
        .into_iter()
        .map(|grouping| ChoiceRow {
            value: grouping.wire().to_owned(),
            label: match grouping {
                AliasGrouping::Off => "Off",
                AliasGrouping::Duplicates => "Group duplicates",
                AliasGrouping::Prefix => "Group by prefix",
            }
            .to_owned(),
            selected: grouping == current,
        })
        .collect()
}

fn refresh_mode_options(current: crate::limits::RefreshMode) -> Vec<ChoiceRow> {
    use crate::limits::RefreshMode;
    RefreshMode::ALL
        .into_iter()
        .map(|mode| ChoiceRow {
            value: mode.wire().to_owned(),
            label: match mode {
                RefreshMode::Fixed => "Fixed interval",
                RefreshMode::Adaptive => "Adaptive to usage",
            }
            .to_owned(),
            selected: mode == current,
        })
        .collect()
}

/// Replace (or add) one currency's manual rate.
fn set_rate(rates: &mut Vec<(String, f64)>, code: &str, rate: f64) {
    if let Some(existing) = rates.iter_mut().find(|(key, _)| key == code) {
        existing.1 = rate;
    } else {
        rates.push((code.to_owned(), rate));
        rates.sort_by(|left, right| left.0.cmp(&right.0));
    }
}

/// What the display rate currently is, and where it came from.
fn currency_rate_summary(
    currency: crate::currency::Currency,
    mode: crate::settings::RateMode,
    rates: &[(String, f64)],
    draft: Option<&str>,
) -> String {
    if currency == crate::currency::Currency::Usd {
        // USD is the base: its rate is 1 by definition and is not overridable.
        return "USD is the base currency · rate 1".to_owned();
    }
    let code = currency.code();
    let stored = rates
        .iter()
        .find(|(key, _)| key == code)
        .map(|(_, rate)| *rate);
    match mode {
        crate::settings::RateMode::Auto => {
            let rate = stored.unwrap_or_else(|| currency.per_usd());
            format!("Automatic rate · 1 USD = {rate:.4} {code}")
        }
        crate::settings::RateMode::Manual => {
            let typed = draft
                .and_then(|value| crate::currency::parse_rate_override(code, value))
                .or(stored);
            match typed {
                Some(rate) => format!("Manual rate · 1 USD = {rate:.4} {code}"),
                None => format!("Manual rate · enter how many {code} one USD buys"),
            }
        }
    }
}

fn home_module_rows(
    modules: &[crate::settings::HomeModule],
    hidden: &[crate::settings::HomeModule],
) -> Vec<HomeModuleRow> {
    modules
        .iter()
        .enumerate()
        .map(|(index, module)| HomeModuleRow {
            id: module.id().to_owned(),
            label: home_module_label(*module).to_owned(),
            visible: !hidden.contains(module),
            position: index + 1,
        })
        .collect()
}

fn color_rows(colors: &crate::settings::ThemeColors) -> Vec<ColorRow> {
    crate::settings::ThemeColors::KEYS
        .iter()
        .map(|key| {
            let overridden = colors.get(key).is_some();
            ColorRow {
                key: (*key).to_owned(),
                label: color_label(key).to_owned(),
                value: colors
                    .get(key)
                    .unwrap_or_else(|| default_theme_color(key))
                    .to_owned(),
                overridden,
            }
        })
        .collect()
}

fn alias_rows(aliases: &[(String, String)]) -> Vec<AliasRow> {
    aliases
        .iter()
        .map(|(alias, canonical)| AliasRow {
            alias: alias.clone(),
            canonical: canonical.clone(),
        })
        .collect()
}

fn custom_price_rows(prices: &[crate::settings::CustomPrice]) -> Vec<CustomPriceRow> {
    let show = |value: Option<f64>| match value {
        Some(number) => crate::export::csv::format_usd((number * 1_000_000_000.0) as i128),
        // An absent price is "not set", not zero — the distinction the reference
        // keeps between `undefined` and an explicit `0`.
        None => String::new(),
    };
    prices
        .iter()
        .map(|price| CustomPriceRow {
            model: price.model_id.clone(),
            input: show(price.input_per_m),
            output: show(price.output_per_m),
            cache_read: show(price.cache_read_per_m),
            cache_write: show(price.cache_write_per_m),
        })
        .collect()
}

fn subscription_rows(
    subscriptions: &[crate::settings::Subscription],
    currency: crate::currency::Currency,
) -> Vec<SubscriptionRow> {
    subscriptions
        .iter()
        .map(|subscription| {
            // The amount is stored in hundredths of its own currency, formatted in
            // that currency; it is not converted to USD, because a subscription is
            // a bill the user pays, not usage this app accounts for.
            let code = crate::currency::Currency::parse(&subscription.currency).unwrap_or(currency);
            let amount =
                code.format_from_usd(subscription.amount_minor as f64 / 100.0 / code.per_usd());
            let cadence = match subscription.interval {
                crate::settings::BillingInterval::Month => "per month",
                crate::settings::BillingInterval::Year => "per year",
                crate::settings::BillingInterval::Week => "per week",
            };
            let cadence = if subscription.interval_count > 1 {
                format!(
                    "every {} {}",
                    subscription.interval_count,
                    match subscription.interval {
                        crate::settings::BillingInterval::Month => "months",
                        crate::settings::BillingInterval::Year => "years",
                        crate::settings::BillingInterval::Week => "weeks",
                    }
                )
            } else {
                cadence.to_owned()
            };
            SubscriptionRow {
                id: subscription.id.clone(),
                provider: subscription.provider.clone(),
                kind: match subscription.kind {
                    crate::settings::SubscriptionKind::Subscription => "Plan",
                    crate::settings::SubscriptionKind::Topup => "Top-ups",
                }
                .to_owned(),
                plan: subscription.plan_name.clone(),
                amount,
                cadence,
                renews: if subscription.auto_renew {
                    "Renews automatically"
                } else {
                    "Does not renew"
                }
                .to_owned(),
            }
        })
        .collect()
}

fn language_options(current: crate::settings::Language) -> Vec<ChoiceRow> {
    use crate::settings::Language;
    [
        (Language::Auto, "Auto (system)"),
        (Language::En, "English"),
        (Language::ZhTw, "繁體中文"),
        (Language::ZhCn, "简体中文"),
        (Language::Ko, "한국어"),
        (Language::Ja, "日本語"),
        (Language::PtBr, "Português (Brasil)"),
    ]
    .into_iter()
    .map(|(language, label)| ChoiceRow {
        value: language.wire().to_owned(),
        label: label.to_owned(),
        selected: language == current,
    })
    .collect()
}

/// The operating system's locale tag, or empty when it cannot be determined.
///
/// Read from the conventional environment variables rather than a platform crate:
/// they are what every desktop on the three targets sets, and an absent or
/// unreadable value simply resolves to English. `LANGUAGE` is a `:`-separated
/// preference list, so its first usable entry wins.
pub fn system_locale() -> String {
    fn first_usable(value: &str) -> Option<String> {
        value
            .split(':')
            .map(str::trim)
            .find(|part| !part.is_empty() && *part != "C" && *part != "POSIX")
            .map(str::to_owned)
    }
    for key in ["LC_ALL", "LC_MESSAGES", "LANG", "LANGUAGE"] {
        if let Ok(value) = std::env::var(key)
            && let Some(tag) = first_usable(&value)
        {
            return tag;
        }
    }
    String::new()
}

fn theme_label(mode: crate::settings::ThemeMode) -> &'static str {
    use crate::settings::ThemeMode;
    match mode {
        ThemeMode::System => "System",
        ThemeMode::Light => "Light",
        ThemeMode::Dark => "Dark",
    }
}

fn density_label(density: crate::settings::Density) -> &'static str {
    use crate::settings::Density;
    match density {
        Density::Comfortable => "Comfortable",
        Density::Compact => "Compact",
    }
}

fn motion_label(motion: crate::settings::MotionPreference) -> &'static str {
    use crate::settings::MotionPreference;
    match motion {
        MotionPreference::System => "System",
        MotionPreference::On => "On",
        MotionPreference::Off => "Off",
    }
}

fn language_label(language: crate::settings::Language) -> &'static str {
    use crate::settings::Language;
    match language {
        Language::Auto => "Auto (system)",
        Language::En => "English",
        Language::ZhTw => "繁體中文",
        Language::ZhCn => "简体中文",
        Language::Ko => "한국어",
        Language::Ja => "日本語",
        Language::PtBr => "Português (Brasil)",
    }
}

/// Say plainly that a stored value could not be read.
///
/// An unreadable field is not an error: the app is running on the default. But
/// saying nothing would let a person believe their setting took effect, so the
/// line names the fields and offers the Save-again fix.
fn settings_warnings(values: &crate::settings::SettingsValues) -> String {
    if values.unreadable.is_empty() {
        return String::new();
    }
    format!(
        "Using defaults: {} could not be read. Saving will replace the stored value.",
        values.unreadable.join(", ")
    )
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ModelsPresentation {
    pub headline: String,
    pub rows: Vec<ModelRow>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SessionDetail {
    pub heading: String,
    pub selected_model: String,
    pub tracked: String,
    pub input: String,
    pub output: String,
    pub cache: String,
    pub reasoning: String,
    pub first_seen: String,
    pub last_seen: String,
    pub models: Vec<ModelRow>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UpdatePresentation {
    pub status: String,
    pub available: bool,
    pub busy: bool,
}

impl Default for UpdatePresentation {
    fn default() -> Self {
        Self {
            status: "Check GitHub Releases for a newer version.".to_owned(),
            available: false,
            busy: false,
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct UiPresentation {
    pub generation: u64,
    /// Committed window lifecycle settings for the platform layer.
    pub window: WindowPresentation,
    /// Palette, density, motion and language, resolved from committed settings.
    pub appearance: AppearancePresentation,
    pub home: HomeSummary,
    pub trends: TrendsPresentation,
    pub models: ModelsPresentation,
    pub detail: Option<SessionDetail>,
    pub update: UpdatePresentation,
    pub recent_sessions: Vec<SessionRow>,
    pub sessions: Vec<SessionRow>,
    pub sources: Vec<SourceHealthRow>,
    pub page_label: String,
    pub can_previous: bool,
    pub can_next: bool,
    pub search_query: String,
    pub selected_session: Option<SessionIdentity>,
    pub selection_notice: Option<String>,
    pub refresh_available: bool,
    pub watch_status: String,
    pub settings: SettingsPresentation,
    pub tray: TrayPresentation,
    pub quota: QuotaPresentation,
}

/// One provider a credential can be entered for.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LimitCredentialProviderRow {
    pub id: String,
    pub label: String,
    pub configured: bool,
    pub selected: bool,
}

/// One credential field of the selected provider.
///
/// `draft_value` is only unsaved text typed in this session. It is never filled
/// from the keyring, so a stored secret cannot reach the window.
#[derive(Clone, PartialEq, Eq)]
pub struct LimitCredentialFieldRow {
    pub logical_id: String,
    pub label: String,
    pub placeholder: String,
    pub secret: bool,
    pub configured: bool,
    pub draft_value: String,
}

impl std::fmt::Debug for LimitCredentialFieldRow {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // Never the bytes: only whether something was typed.
        let draft = if self.draft_value.is_empty() {
            "[empty]"
        } else {
            "[redacted]"
        };
        formatter
            .debug_struct("LimitCredentialFieldRow")
            .field("logical_id", &self.logical_id)
            .field("label", &self.label)
            .field("placeholder", &self.placeholder)
            .field("secret", &self.secret)
            .field("configured", &self.configured)
            .field("draft_value", &draft)
            .finish()
    }
}

/// One non-secret provider setting option (a region, a site, a variant).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LimitSettingOptionRow {
    /// The settings key the choice writes, e.g. `zaiApiRegion`.
    pub key: String,
    /// The group and option in words, e.g. `Region · Global`.
    pub label: String,
    /// The wire value, e.g. `global`.
    pub value: String,
    pub selected: bool,
}

/// One provider's quota as Home renders it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct QuotaRow {
    pub provider: String,
    /// Provider plus account, for the bar's heading.
    pub heading: String,
    /// Every window this row reports, as its own bar.
    pub windows: Vec<QuotaWindow>,
    /// The status in words, already user-facing.
    pub status: String,
    /// True when the row is retained from an earlier attempt.
    pub stale: bool,
    /// True when the status is one a reader should act on.
    pub attention: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct QuotaWindow {
    pub label: String,
    /// Consumed percentage, 0..100.
    pub used_percent: i32,
    /// Free text beside the bar: "42% used" or "Not reported".
    pub amount: String,
    /// Reset time, or empty when the provider did not say.
    pub reset: String,
    /// Whether the bar should be drawn. False for a balance, an unlimited
    /// allowance, or a spend counter: a meter there would claim a denominator
    /// the provider never sent.
    pub show_meter: bool,
}

/// Home's quota bars.
///
/// Empty is a legitimate state: no provider configured, no credential, or no
/// successful probe yet. It renders as an explanation, never as a zero bar.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct QuotaPresentation {
    pub headline: String,
    pub rows: Vec<QuotaRow>,
    /// Why there are no bars, when there are none.
    pub notice: Option<String>,
}

impl Default for QuotaPresentation {
    fn default() -> Self {
        Self {
            headline: "Provider limits".to_owned(),
            rows: Vec::new(),
            notice: Some("No provider limits yet".to_owned()),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TrayPresentation {
    /// Today's tracked tokens, compacted for the badge.
    pub tokens: String,
    /// Today's cost, compacted for the badge.
    pub cost: String,
    /// Full, unabbreviated text for the hover tooltip and the menu-bar title.
    pub tooltip: String,
    /// Today's tracked tokens and cost as the window formats them.
    pub full_tokens: String,
    pub full_cost: String,
}

impl Default for TrayPresentation {
    fn default() -> Self {
        Self {
            tokens: "0".to_owned(),
            cost: "—".to_owned(),
            tooltip: "Token Monitor Lite — today 0 tokens · —".to_owned(),
            full_tokens: "0".to_owned(),
            full_cost: "—".to_owned(),
        }
    }
}

pub struct UiController {
    snapshot: Option<Arc<MonitorSnapshot>>,
    application_snapshot: Option<Arc<ApplicationSnapshot>>,
    tray_available: bool,
    settings_draft: Option<SettingsDraft>,
    startup_notice: Option<String>,
    command_notice: Option<String>,
    search_query: String,
    page: usize,
    selected_session: Option<SessionIdentity>,
    selection_notice: Option<String>,
    period: UsagePeriod,
    clock_ms: Option<i64>,
    update: UpdatePresentation,
    pricing: Arc<PricingCatalog>,
    limits: Vec<crate::limits::LimitsProvider>,
    limits_notice: Option<String>,
    limits_updated_ms: Option<i64>,
    export_notice: String,
    /// The last committed appearance, so a monitor-only update keeps painting
    /// with the settings the user actually saved.
    committed_appearance: crate::settings::SettingsValues,
    /// The provider whose credential fields Settings shows.
    selected_limit_provider: String,
    /// Unsaved credential text, keyed by logical id. Never filled from the
    /// keyring: a stored secret does not reach the window.
    limit_credential_inputs: std::collections::BTreeMap<String, String>,
    /// Unsaved non-secret provider settings, kept apart from the committed ones
    /// so a save can send exactly what changed.
    limit_settings_draft: Option<crate::config::ProviderLimitsSettings>,
    /// Presentation metadata per session. Titles and project labels only; never a
    /// transcript.
    session_meta: SessionMetaIndex,
    /// The manual rate text for the selected currency, as typed and unsaved.
    currency_rate_draft: Option<String>,
    /// Whether the user hid the window (tray toggle), so the render gate and the
    /// close-request policy agree on the same state.
    window_hidden_by_user: bool,
    /// Whether the OS currently reflects start-at-login.
    start_at_login_applied: bool,
    /// Why the last shortcut registration failed, or empty.
    window_shortcut_notice: String,
}

impl Default for UiController {
    fn default() -> Self {
        Self {
            snapshot: None,
            application_snapshot: None,
            tray_available: crate::tray::tray_capable(),
            settings_draft: None,
            startup_notice: None,
            command_notice: None,
            search_query: String::new(),
            page: 0,
            selected_session: None,
            selection_notice: None,
            period: UsagePeriod::default(),
            clock_ms: None,
            update: UpdatePresentation::default(),
            pricing: PricingCatalog::bundled(),
            limits: Vec::new(),
            limits_notice: None,
            limits_updated_ms: None,
            export_notice: String::new(),
            committed_appearance: crate::settings::SettingsValues::default(),
            // `zai` is the default selection: it is the first provider in the
            // panel with a region choice, so the initial view is not empty.
            selected_limit_provider: "zai".to_owned(),
            limit_credential_inputs: std::collections::BTreeMap::new(),
            limit_settings_draft: None,
            session_meta: SessionMetaIndex::new(),
            currency_rate_draft: None,
            window_hidden_by_user: false,
            start_at_login_applied: false,
            window_shortcut_notice: String::new(),
        }
    }
}

/// Presentation metadata for one session, resolved once per presentation so the
/// row builder does not walk the caches per field.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SessionMeta {
    pub title: String,
    pub project: String,
    pub group: String,
}

/// The session metadata a view reads.
///
/// Holds only what is safe to cache: titles, project labels and relationship
/// groups. A transcript never enters this struct — that is what keeps memory
/// bounded, and it is why `SessionDetail` is composed because a person selected a
/// session rather than held with the snapshot.
#[derive(Debug, Default)]
pub struct SessionMetaIndex {
    entries: std::collections::BTreeMap<(String, String), SessionMeta>,
    /// Sessions hidden from the list, so a grouped child can be collapsed.
    hidden: std::collections::BTreeSet<(String, String)>,
}

impl SessionMetaIndex {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn set(&mut self, client: &str, session: &str, meta: SessionMeta) {
        self.entries
            .insert((client.to_owned(), session.to_owned()), meta);
    }

    pub fn lookup(&self, client: &str, session: &str) -> SessionMeta {
        self.entries
            .get(&(client.to_owned(), session.to_owned()))
            .cloned()
            .unwrap_or_default()
    }

    pub fn hide(&mut self, client: &str, session: &str) {
        self.hidden.insert((client.to_owned(), session.to_owned()));
    }

    /// Whether a session is suppressed from the list.
    ///
    /// Display hiding only: the session keeps its usage, its history and its
    /// archive row. This is the "display hiding independent from sync consent"
    /// rule — nothing here changes what is collected or stored.
    pub fn is_hidden(&self, client: &str, session: &str) -> bool {
        self.hidden
            .contains(&(client.to_owned(), session.to_owned()))
    }

    /// Build the index from a metadata cache.
    ///
    /// Titles and projects come from `sessions::metadata`; relationships are
    /// grouped once per client so a member's group is known without a search per
    /// row.
    pub fn from_cache(
        cache: &crate::sessions::MetadataCache,
        visibility: crate::sessions::TitleVisibility,
        clients: &[&str],
    ) -> Self {
        let mut index = Self::new();
        let mut groups = std::collections::BTreeMap::new();
        for client in clients {
            let relations = cache.relations(client);
            if relations.is_empty() {
                continue;
            }
            for (session, grouping) in crate::sessions::group_sessions(relations) {
                groups.insert(((*client).to_owned(), session), grouping);
            }
        }
        for ((client, session), _) in cache.titles_and_projects() {
            let title = cache
                .title(&client, &session)
                .map(|title| visibility.display(Some(title), &session).to_owned())
                .unwrap_or_default();
            let project = cache
                .project(&client, &session)
                .filter(|project| !project.label.is_empty())
                .map(|project| project.label.clone())
                .unwrap_or_default();
            let group = groups
                .get(&(client.clone(), session.clone()))
                .filter(|grouping| grouping.conflict.is_none())
                .map(|grouping| grouping.group.clone())
                .unwrap_or_default();
            index.set(
                &client,
                &session,
                SessionMeta {
                    title,
                    project,
                    group,
                },
            );
        }
        index
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}

impl UiController {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn set_pricing_catalog(&mut self, catalog: Arc<PricingCatalog>) {
        self.pricing = catalog;
    }

    pub fn accept_snapshot(&mut self, snapshot: Arc<MonitorSnapshot>) -> bool {
        if self
            .snapshot
            .as_ref()
            .is_some_and(|current| snapshot.generation <= current.generation)
        {
            return false;
        }

        self.selection_notice = None;
        if let Some(selected) = self.selected_session.as_ref()
            && !snapshot
                .canonical
                .session_models
                .iter()
                .any(|row| identity(row) == *selected)
        {
            self.selected_session = None;
            self.selection_notice =
                Some("The selected session is no longer in the captured snapshot.".to_owned());
        }
        self.snapshot = Some(snapshot);
        self.clamp_page();
        true
    }

    pub fn accept_application_snapshot(&mut self, snapshot: Arc<ApplicationSnapshot>) -> bool {
        if self
            .application_snapshot
            .as_ref()
            .is_some_and(|current| snapshot.revision <= current.revision)
        {
            return false;
        }

        let settings_changed = self
            .application_snapshot
            .as_ref()
            .is_none_or(|current| current.settings.revision != snapshot.settings.revision);
        if let Some(draft) = snapshot.draft.clone() {
            self.settings_draft = Some(draft);
        } else if settings_changed || self.settings_draft.is_none() {
            self.settings_draft = Some(snapshot.settings.open_draft());
        }
        if let Some(monitor) = snapshot.monitor.clone() {
            self.accept_snapshot(monitor);
        }
        self.application_snapshot = Some(snapshot);
        self.startup_notice = None;
        self.command_notice = None;
        true
    }

    pub fn set_startup_notice(&mut self, notice: &str) {
        self.startup_notice = Some(notice.to_owned());
    }

    pub fn set_command_notice(&mut self, notice: &str) {
        self.command_notice = Some(notice.to_owned());
    }

    pub fn set_settings_timezone(&mut self, timezone: &str) {
        if let Some(draft) = self.settings_draft.as_mut() {
            draft.timezone.clear();
            draft.timezone.push_str(timezone);
        }
    }

    pub fn set_settings_close_to_tray(&mut self, close_to_tray: bool) {
        if let Some(draft) = self.settings_draft.as_mut() {
            draft.close_to_tray = close_to_tray;
        }
    }

    /// Set the export folder in the draft. An empty string turns auto-export off.
    ///
    /// Folders are validated on save, not here: a user may pick a folder that is
    /// currently unavailable and still expect the draft to keep it so Save can
    /// explain the problem.
    pub fn set_export_folder(&mut self, folder: &str) {
        if let Some(draft) = self.settings_draft.as_mut() {
            let trimmed = folder.trim();
            draft.export_folder = if trimmed.is_empty() {
                None
            } else {
                Some(trimmed.to_owned())
            };
        }
    }

    /// Replace the short line under the export controls.
    pub fn set_export_notice(&mut self, notice: impl Into<String>) {
        self.export_notice = notice.into();
    }

    /// Set the theme in the draft.
    ///
    /// The draft only: nothing repaints from this, because the revisioned save is
    /// what makes a choice real. An unreadable value is ignored rather than
    /// defaulted, so a stray click cannot silently discard the stored choice.
    pub fn set_theme(&mut self, value: &str) {
        if let (Some(draft), Some(mode)) = (
            self.settings_draft.as_mut(),
            crate::settings::ThemeMode::parse(value),
        ) {
            draft.appearance.theme = mode;
        }
    }

    pub fn set_density(&mut self, value: &str) {
        if let (Some(draft), Some(density)) = (
            self.settings_draft.as_mut(),
            crate::settings::Density::parse(value),
        ) {
            draft.appearance.density = density;
        }
    }

    pub fn set_motion(&mut self, value: &str) {
        if let (Some(draft), Some(motion)) = (
            self.settings_draft.as_mut(),
            crate::settings::MotionPreference::parse(value),
        ) {
            draft.appearance.motion = motion;
        }
    }

    pub fn set_currency(&mut self, value: &str) {
        if let (Some(draft), Some(currency)) = (
            self.settings_draft.as_mut(),
            crate::currency::Currency::parse(value),
        ) {
            draft.appearance.currency = currency;
        }
    }

    pub fn set_language(&mut self, value: &str) {
        if let (Some(draft), Some(language)) = (
            self.settings_draft.as_mut(),
            crate::settings::Language::parse(value),
        ) {
            draft.appearance.language = language;
        }
    }

    /// Move a Home module up or down in the shown order.
    ///
    /// Reordering is a draft edit like any other: nothing is saved until Save.
    pub fn move_home_module(&mut self, id: &str, delta: i32) {
        let Some(module) = crate::settings::HomeModule::parse(id) else {
            return;
        };
        let Some(draft) = self.settings_draft.as_mut() else {
            return;
        };
        let order = &mut draft.appearance.home_modules;
        let Some(index) = order.iter().position(|item| *item == module) else {
            return;
        };
        let target = index as i64 + i64::from(delta);
        if target < 0 || target >= order.len() as i64 {
            return;
        }
        let target = target as usize;
        order.swap(index, target);
    }

    /// Show or hide a Home module.
    pub fn toggle_home_module(&mut self, id: &str) {
        let Some(module) = crate::settings::HomeModule::parse(id) else {
            return;
        };
        let Some(draft) = self.settings_draft.as_mut() else {
            return;
        };
        if let Some(index) = draft
            .hidden_home_modules
            .iter()
            .position(|item| *item == module)
        {
            draft.hidden_home_modules.remove(index);
        } else {
            draft.hidden_home_modules.push(module);
        }
    }

    /// Set the rate mode (auto or manual).
    pub fn set_rate_mode(&mut self, value: &str) {
        if let (Some(draft), Some(mode)) = (
            self.settings_draft.as_mut(),
            crate::settings::RateMode::parse(value),
        ) {
            draft.appearance.rate_mode = mode;
        }
    }

    /// Type a manual rate. The text is kept as typed; only a valid positive number
    /// is committed to the draft, so an unfinished entry does not clear a saved one.
    pub fn set_currency_rate(&mut self, value: &str) {
        self.currency_rate_draft = Some(value.to_owned());
        let code = self
            .settings_draft
            .as_ref()
            .map(|draft| draft.appearance.currency.code().to_owned());
        let Some(code) = code else {
            return;
        };
        let Some(rate) = crate::currency::parse_rate_override(&code, value) else {
            return;
        };
        if !(crate::settings::MIN_RATE_OVERRIDE..=crate::settings::MAX_RATE_OVERRIDE)
            .contains(&rate)
        {
            return;
        }
        if let Some(draft) = self.settings_draft.as_mut() {
            set_rate(&mut draft.appearance.currency_rates, &code, rate);
        }
    }

    pub fn set_units(&mut self, value: &str) {
        if let (Some(draft), Some(units)) = (
            self.settings_draft.as_mut(),
            crate::settings::TokenUnits::parse(value),
        ) {
            draft.appearance.units = units;
        }
    }

    pub fn set_window_behavior(&mut self, value: &str) {
        if let (Some(draft), Some(behavior)) = (
            self.settings_draft.as_mut(),
            crate::settings::WindowBehavior::parse(value),
        ) {
            draft.appearance.window_behavior = behavior;
        }
    }

    pub fn set_tray_mode(&mut self, enabled: bool) {
        if let Some(draft) = self.settings_draft.as_mut() {
            draft.appearance.tray_mode = enabled;
        }
    }

    pub fn set_tray_content(&mut self, value: &str) {
        if let (Some(draft), Some(content)) = (
            self.settings_draft.as_mut(),
            crate::settings::TrayContent::parse(value),
        ) {
            draft.appearance.tray_content = content;
        }
    }

    /// Set the background-image opacity, clamped to 0–100.
    pub fn set_background_opacity(&mut self, value: i32) {
        if let Some(draft) = self.settings_draft.as_mut() {
            draft.appearance.background_opacity = value.clamp(0, 100) as u8;
        }
    }

    /// Set one custom colour. An invalid hex is ignored so a half-typed value
    /// cannot clear a stored override; an empty value clears it.
    pub fn set_theme_color(&mut self, key: &str, value: &str) {
        let Some(draft) = self.settings_draft.as_mut() else {
            return;
        };
        if value.trim().is_empty() {
            draft.appearance.theme_colors.set(key, None);
        } else if let Some(hex) = crate::settings::normalize_hex(value) {
            draft.appearance.theme_colors.set(key, Some(&hex));
        }
    }

    pub fn set_alias_grouping(&mut self, value: &str) {
        if let (Some(draft), Some(grouping)) = (
            self.settings_draft.as_mut(),
            crate::settings::AliasGrouping::parse(value),
        ) {
            draft.appearance.alias_grouping = grouping;
        }
    }

    /// Add or replace an alias.
    ///
    /// A pair the reference would reject (an alias that maps onto itself, or an
    /// over-long id) is ignored, so the stored list only ever grows with valid rows.
    pub fn add_model_alias(&mut self, alias: &str, canonical: &str) {
        if !crate::settings::valid_alias(alias, canonical) {
            return;
        }
        let alias = alias.trim().to_owned();
        let canonical = canonical.trim().to_owned();
        let Some(draft) = self.settings_draft.as_mut() else {
            return;
        };
        let list = &mut draft.appearance.model_aliases;
        if let Some(existing) = list.iter_mut().find(|(key, _)| key == &alias) {
            existing.1 = canonical;
        } else if list.len() < crate::settings::MAX_MODEL_ALIASES {
            list.push((alias, canonical));
            list.sort_by(|left, right| left.0.cmp(&right.0));
        }
    }

    pub fn remove_model_alias(&mut self, alias: &str) {
        let Some(draft) = self.settings_draft.as_mut() else {
            return;
        };
        draft
            .appearance
            .model_aliases
            .retain(|(key, _)| key != alias);
    }

    /// Add or replace a custom price. Invalid values are ignored.
    pub fn add_custom_price(&mut self, model: &str, input: Option<f64>, output: Option<f64>) {
        let Some(entry) = crate::settings::CustomPrice::new(model, input, output, None, None, None)
        else {
            return;
        };
        let Some(draft) = self.settings_draft.as_mut() else {
            return;
        };
        let list = &mut draft.appearance.custom_pricing;
        if let Some(existing) = list.iter_mut().find(|item| item.model_id == entry.model_id) {
            *existing = entry;
        } else {
            list.push(entry);
        }
    }

    pub fn remove_custom_price(&mut self, model: &str) {
        let Some(draft) = self.settings_draft.as_mut() else {
            return;
        };
        draft
            .appearance
            .custom_pricing
            .retain(|item| item.model_id != model);
    }

    pub fn set_limits_enabled(&mut self, enabled: bool) {
        if let Some(draft) = self.settings_draft.as_mut() {
            draft.appearance.limits_enabled = enabled;
        }
    }

    pub fn set_limits_refresh_mode(&mut self, value: &str) {
        if let (Some(draft), Some(mode)) = (
            self.settings_draft.as_mut(),
            crate::limits::RefreshMode::parse(value),
        ) {
            draft.appearance.limits_refresh_mode = mode;
        }
    }

    /// Set the probe interval in seconds, clamped by the reader the same way.
    pub fn set_limits_refresh_seconds(&mut self, seconds: u64) {
        if let Some(draft) = self.settings_draft.as_mut() {
            draft.appearance.limits_refresh_ms = seconds.clamp(1, 86_400).saturating_mul(1_000);
        }
    }

    pub fn set_show_limit_used(&mut self, enabled: bool) {
        if let Some(draft) = self.settings_draft.as_mut() {
            draft.appearance.show_limit_used = enabled;
        }
    }

    pub fn set_mask_limit_emails(&mut self, enabled: bool) {
        if let Some(draft) = self.settings_draft.as_mut() {
            draft.appearance.mask_limit_emails = enabled;
        }
    }

    /// Add or replace a subscription. A record without its anchor is ignored: a
    /// recurring plan needs a start date, a top-up ledger needs at least one entry.
    pub fn upsert_subscription(&mut self, subscription: crate::settings::Subscription) {
        if subscription.provider.trim().is_empty() {
            return;
        }
        match subscription.kind {
            crate::settings::SubscriptionKind::Topup => {
                if subscription.top_ups.is_empty() {
                    return;
                }
            }
            crate::settings::SubscriptionKind::Subscription => {
                if subscription.start_date.len() != 10 {
                    return;
                }
            }
        }
        let Some(draft) = self.settings_draft.as_mut() else {
            return;
        };
        let list = &mut draft.appearance.subscriptions;
        if let Some(existing) = list.iter_mut().find(|item| item.id == subscription.id) {
            *existing = subscription;
        } else {
            list.push(subscription);
        }
    }

    pub fn remove_subscription(&mut self, id: &str) {
        let Some(draft) = self.settings_draft.as_mut() else {
            return;
        };
        draft.appearance.subscriptions.retain(|item| item.id != id);
    }

    /// Record whether the window is hidden, so the next presentation gates
    /// rendering on it.
    pub fn set_window_hidden(&mut self, hidden: bool) {
        self.window_hidden_by_user = hidden;
    }

    pub fn window_hidden(&self) -> bool {
        self.window_hidden_by_user
    }

    /// Record what the OS actually did about start-at-login.
    pub fn set_start_at_login_applied(&mut self, applied: bool) {
        self.start_at_login_applied = applied;
    }

    /// Set the start-at-login intent in the draft.
    pub fn set_start_at_login(&mut self, enabled: bool) {
        if let Some(draft) = self.settings_draft.as_mut() {
            draft.appearance.start_at_login = enabled;
        }
    }

    /// Set the shortcut chord in the draft.
    ///
    /// An empty string clears it. A chord that does not parse leaves the draft
    /// untouched and records why, so a half-typed chord does not clear a working
    /// one or capture a wrong key.
    pub fn set_window_shortcut(&mut self, value: &str) {
        let trimmed = value.trim();
        if trimmed.is_empty() {
            if let Some(draft) = self.settings_draft.as_mut() {
                draft.appearance.window_shortcut = None;
            }
            self.window_shortcut_notice.clear();
            return;
        }
        match crate::window::Shortcut::parse(trimmed) {
            Ok(shortcut) => {
                if let Some(draft) = self.settings_draft.as_mut() {
                    draft.appearance.window_shortcut = Some(shortcut);
                }
                self.window_shortcut_notice.clear();
            }
            Err(error) => {
                self.window_shortcut_notice = error.to_string();
            }
        }
    }

    pub fn set_shortcut_notice(&mut self, notice: impl Into<String>) {
        self.window_shortcut_notice = notice.into();
    }

    /// The language the window should currently render in.
    ///
    /// Taken from the committed snapshot rather than the draft: a language change
    /// applies when it is saved, like every other setting, so an in-progress
    /// selection cannot leave the interface half-translated.
    pub fn active_language(&self) -> crate::settings::Language {
        self.application_snapshot
            .as_ref()
            .map(|snapshot| {
                snapshot
                    .settings
                    .appearance
                    .language
                    .resolve(&system_locale())
            })
            .unwrap_or(crate::settings::Language::En)
    }

    /// Record whether a tray icon was actually created.
    ///
    /// The platform may be capable and still fail to produce an icon, so the
    /// setting is only offered when the icon exists to come back to.
    pub fn set_tray_available(&mut self, available: bool) {
        self.tray_available = available;
    }

    pub fn set_settings_client_enabled(&mut self, client: &str, enabled: bool) {
        if !is_supported_client(client) {
            return;
        }
        let Some(draft) = self.settings_draft.as_mut() else {
            return;
        };
        draft.enabled_clients.retain(|value| value != client);
        if enabled {
            draft.enabled_clients.push(client.to_owned());
            draft.enabled_clients.sort();
        } else {
            let available: BTreeSet<&str> = self
                .application_snapshot
                .as_ref()
                .into_iter()
                .flat_map(|snapshot| snapshot.settings.sources.iter())
                .filter(|source| source.client == client)
                .map(|source| source.id.as_str())
                .collect();
            draft
                .selected_source_ids
                .retain(|id| !available.contains(id.as_str()));
        }
    }

    pub fn select_all_settings_sources(&mut self) {
        let Some(snapshot) = self.application_snapshot.as_ref() else {
            return;
        };
        let Some(draft) = self.settings_draft.as_mut() else {
            return;
        };
        let enabled = draft.enabled_clients.clone();
        draft.selected_source_ids = snapshot
            .settings
            .sources
            .iter()
            .filter(|source| {
                safe_source(source)
                    && (source.client == "mixed" || enabled.contains(&source.client))
            })
            .map(|source| source.id.clone())
            .collect();
    }

    pub fn set_settings_source_selected(&mut self, source_id: &str, selected: bool) {
        let Some(snapshot) = self.application_snapshot.as_ref() else {
            return;
        };
        let Some(source) = snapshot
            .settings
            .sources
            .iter()
            .find(|source| source.id == source_id && safe_source(source))
        else {
            return;
        };
        let Some(draft) = self.settings_draft.as_mut() else {
            return;
        };
        draft.selected_source_ids.retain(|id| id != source_id);
        if selected && draft.enabled_clients.contains(&source.client) {
            draft.selected_source_ids.push(source_id.to_owned());
            draft.selected_source_ids.sort();
        }
    }

    pub fn settings_save_draft(&self) -> Option<SettingsDraft> {
        let snapshot = self.application_snapshot.as_ref()?;
        let draft = self.settings_draft.as_ref()?;
        (draft != &snapshot.settings.open_draft()
            && settings_validation_notice(&snapshot.settings, draft).is_none())
        .then(|| draft.clone())
    }

    pub fn settings_draft_base_revision(&self) -> Option<u64> {
        self.settings_draft
            .as_ref()
            .map(|draft| draft.base_revision)
    }

    pub fn cancel_settings_draft(&mut self) {
        if let Some(snapshot) = self.application_snapshot.as_ref() {
            self.settings_draft = Some(snapshot.settings.open_draft());
        }
    }

    pub fn set_search(&mut self, query: &str) {
        self.search_query.clear();
        self.search_query.push_str(query);
        self.page = 0;
    }

    pub fn set_period(&mut self, period: UsagePeriod) {
        self.period = period;
    }

    pub fn set_period_index(&mut self, index: usize) {
        if let Some(period) = UsagePeriod::from_index(index) {
            self.period = period;
        }
    }

    /// The unsaved non-secret provider settings, on top of the committed ones.
    pub(crate) fn limit_settings(&self) -> crate::config::ProviderLimitsSettings {
        self.limit_settings_draft
            .clone()
            .unwrap_or_else(|| self.committed_provider_settings())
    }

    fn committed_provider_settings(&self) -> crate::config::ProviderLimitsSettings {
        self.application_snapshot
            .as_ref()
            .map(|snapshot| snapshot.provider_settings.clone())
            .unwrap_or_default()
    }

    /// Show one provider's credential fields, discarding unsaved text.
    ///
    /// The drafts are cleared so a half-typed secret for one provider can never
    /// be saved against another.
    pub fn select_limit_provider(&mut self, id: &str) {
        if limit_provider_definition(id).is_none() {
            return;
        }
        if self.selected_limit_provider != id {
            self.selected_limit_provider.clear();
            self.selected_limit_provider.push_str(id);
            self.limit_credential_inputs.clear();
            self.limit_settings_draft = None;
        }
    }

    /// Record one unsaved credential field for the selected provider.
    ///
    /// A field that does not belong to the selected provider is ignored, so the
    /// draft map can never claim another provider's keyring entry.
    pub fn set_limit_credential_field(&mut self, logical_id: &str, value: &str) {
        let Some(field) = limit_credential_field(&self.selected_limit_provider, logical_id) else {
            return;
        };
        if value.is_empty() {
            self.limit_credential_inputs.remove(field.logical_id);
        } else {
            self.limit_credential_inputs
                .insert(field.logical_id.to_owned(), value.to_owned());
        }
    }

    /// Record one unsaved non-secret provider setting.
    pub fn set_limit_setting(&mut self, key: &str, value: &str) {
        let mut settings = self.limit_settings();
        match limit_setting_target(key) {
            Some("zai_api_region") => settings.zai_api_region = value.to_owned(),
            Some("minimax_api_region") => settings.minimax_api_region = value.to_owned(),
            Some("minimax_billing_mode") => settings.minimax_billing_mode = value.to_owned(),
            Some("volcengine_region") => settings.volcengine_region = value.to_owned(),
            Some("volcengine_agent_region") => settings.volcengine_agent_region = value.to_owned(),
            Some("qoder_site") => settings.qoder_site = value.to_owned(),
            Some("alibaba_variant") => settings.alibaba_variant = value.to_owned(),
            _ => return,
        }
        self.limit_settings_draft = Some(settings);
    }

    /// The command that writes the selected provider's credentials.
    ///
    /// Every non-empty draft becomes a [`ProviderCredentialEntry`]; the material
    /// zeroes itself when the worker consumes it, and its `Debug` prints
    /// `[redacted]`. An empty draft is not an entry: clearing is the separate
    /// clear command.
    pub fn save_limit_credentials_command(&mut self) -> Result<ApplicationCommand, String> {
        let provider = self.selected_limit_provider.clone();
        let Some(definition) = limit_provider_definition(&provider) else {
            return Err("That provider does not take entered credentials.".to_owned());
        };
        let mut entries = Vec::new();
        for field in definition.fields {
            let Some(value) = self.limit_credential_inputs.get(field.logical_id) else {
                continue;
            };
            let value = value.trim();
            if value.is_empty() {
                continue;
            }
            let material = CredentialMaterial::from_secret_bytes(value.as_bytes().to_vec())
                .map_err(|_| "Enter a credential value first.".to_owned())?;
            entries.push(ProviderCredentialEntry {
                logical_id: field.logical_id.to_owned(),
                value: Some(material),
            });
        }
        let settings = self.limit_settings();
        let settings_changed = self
            .application_snapshot
            .as_ref()
            .is_none_or(|snapshot| snapshot.provider_settings != settings);
        if entries.is_empty() && !settings_changed {
            return Err("Enter a credential or change a provider setting first.".to_owned());
        }
        self.limit_credential_inputs.clear();
        Ok(ApplicationCommand::SaveProviderCredentials {
            provider,
            entries,
            settings: Some(settings),
        })
    }

    /// The command that clears every credential the selected provider owns.
    ///
    /// Returns `None` when nothing is configured, so a disabled button can never
    /// issue a no-op write.
    pub fn clear_limit_credentials_command(&mut self) -> Option<ApplicationCommand> {
        let provider = self.selected_limit_provider.clone();
        let definition = limit_provider_definition(&provider)?;
        let configured = self
            .application_snapshot
            .as_ref()
            .map(|snapshot| &snapshot.configured_limit_credentials);
        let any_configured = configured.is_some_and(|configured| {
            definition
                .fields
                .iter()
                .any(|field| configured.contains(field.logical_id))
        });
        if !any_configured {
            return None;
        }
        self.limit_credential_inputs.clear();
        Some(ApplicationCommand::SaveProviderCredentials {
            provider,
            entries: definition
                .fields
                .iter()
                .map(|field| ProviderCredentialEntry {
                    logical_id: field.logical_id.to_owned(),
                    value: None,
                })
                .collect(),
            settings: None,
        })
    }

    pub fn set_clock_ms(&mut self, clock_ms: i64) {
        self.clock_ms = Some(clock_ms);
    }

    pub fn set_update_checking(&mut self) {
        self.update = UpdatePresentation {
            status: "Checking for updates…".to_owned(),
            available: false,
            busy: true,
        };
    }

    pub fn set_update_available(&mut self, version: &str) {
        self.update = UpdatePresentation {
            status: format!("Update v{version} is available."),
            available: true,
            busy: false,
        };
    }

    pub fn set_update_current(&mut self, version: &str) {
        self.update = UpdatePresentation {
            status: format!("You're up to date (v{version})."),
            available: false,
            busy: false,
        };
    }

    pub fn set_update_unavailable(&mut self) {
        self.update = UpdatePresentation {
            status: "Update check unavailable. Try again later.".to_owned(),
            available: false,
            busy: false,
        };
    }

    pub fn set_update_downloading(&mut self) {
        self.update = UpdatePresentation {
            status: "Downloading and verifying the update…".to_owned(),
            available: true,
            busy: true,
        };
    }

    pub fn set_update_installing(&mut self) {
        self.update = UpdatePresentation {
            status: "Installing update. The application will close.".to_owned(),
            available: false,
            busy: true,
        };
    }

    pub fn set_update_manual(&mut self, path: &str) {
        self.update = UpdatePresentation {
            status: format!("Update downloaded to {path}. Install it manually."),
            available: false,
            busy: false,
        };
    }

    pub fn set_update_install_failed(&mut self) {
        self.update = UpdatePresentation {
            status: "Update could not be installed. Try again later.".to_owned(),
            available: false,
            busy: false,
        };
    }

    pub fn next_page(&mut self) {
        let page_count = self.page_count();
        if self.page + 1 < page_count {
            self.page += 1;
        }
    }

    pub fn previous_page(&mut self) {
        self.page = self.page.saturating_sub(1);
    }

    pub fn select_session(&mut self, selection_key: &str) -> bool {
        let Some(snapshot) = self.snapshot.as_ref() else {
            return false;
        };
        let selected = sorted_sessions(snapshot)
            .into_iter()
            .find(|row| selection_key_for(row) == selection_key)
            .map(identity);
        if selected.is_none() {
            return false;
        }
        self.selected_session = selected;
        self.selection_notice = None;
        true
    }

    pub fn clear_session_selection(&mut self) {
        self.selected_session = None;
        self.selection_notice = None;
    }

    pub fn presentation(&self) -> UiPresentation {
        let Some(snapshot) = self.snapshot.as_ref() else {
            let mut presentation = empty_presentation(&self.search_query);
            presentation.settings = self.settings_presentation();
            presentation.update = self.update.clone();
            presentation.quota = self.quota_presentation();
            return presentation;
        };
        let sorted = sorted_sessions(snapshot)
            .into_iter()
            .filter(|row| {
                !self
                    .session_meta
                    .is_hidden(&row.key.client, &row.key.session)
            })
            .collect::<Vec<_>>();
        let pricing = self.pricing.as_ref();
        let recent_sessions = sorted
            .iter()
            .take(HOME_RECENT_LIMIT)
            .map(|row| session_row(row, pricing, &self.session_meta))
            .collect();
        let filtered = sorted
            .into_iter()
            .filter(|row| matches_query(row, &self.search_query))
            .collect::<Vec<_>>();
        let page_count = page_count(filtered.len());
        let page = self.page.min(page_count.saturating_sub(1));
        let start = page.saturating_mul(SESSION_PAGE_SIZE).min(filtered.len());
        let end = start.saturating_add(SESSION_PAGE_SIZE).min(filtered.len());
        let sessions = filtered[start..end]
            .iter()
            .map(|row| session_row(row, pricing, &self.session_meta))
            .collect();
        let sources = source_rows(snapshot);

        UiPresentation {
            generation: snapshot.generation,
            window: {
                let appearance = self
                    .application_snapshot
                    .as_ref()
                    .map(|snapshot| &snapshot.settings.appearance)
                    .unwrap_or(&self.committed_appearance);
                WindowPresentation {
                    behavior: appearance.window_behavior,
                    tray_mode: appearance.tray_mode,
                    tray_content: appearance.tray_content,
                    close_to_tray: self
                        .application_snapshot
                        .as_ref()
                        .is_some_and(|snapshot| snapshot.settings.close_to_tray),
                    logical_size: (1180, 760),
                    scale: 1.0,
                    hidden_by_user: self.window_hidden_by_user,
                }
            },
            // Committed settings, not the draft: an unsaved choice must not
            // repaint the window.
            appearance: AppearancePresentation::resolve(
                self.application_snapshot
                    .as_ref()
                    .map(|snapshot| &snapshot.settings.appearance)
                    .unwrap_or(&self.committed_appearance),
                &system_locale(),
            ),
            home: home_summary(snapshot, &sources, self.period, self.clock_ms, pricing),
            tray: tray_presentation(snapshot, self.clock_ms, pricing),
            trends: trends_presentation(
                snapshot,
                self.application_snapshot
                    .as_ref()
                    .map(|snapshot| snapshot.daily_history.as_slice())
                    .unwrap_or_default(),
                self.clock_ms,
            ),
            models: models_presentation(snapshot, self.period, self.clock_ms, pricing),
            detail: session_detail(snapshot, self.selected_session.as_ref(), pricing),
            update: self.update.clone(),
            recent_sessions,
            sessions,
            sources,
            page_label: format!("{} / {page_count}", page + 1),
            can_previous: page > 0,
            can_next: page + 1 < page_count,
            search_query: self.search_query.clone(),
            selected_session: self.selected_session.clone(),
            selection_notice: self.selection_notice.clone(),
            refresh_available: !snapshot.source_health.is_empty(),
            watch_status: match snapshot.watch_status {
                WatchStatus::Available => "Watching configured sources".to_owned(),
                WatchStatus::Polling => match snapshot.watch_mode_note() {
                    Some(note) => format!("Watching by {note}"),
                    None => "Watching by polling".to_owned(),
                },
                WatchStatus::Degraded => match snapshot.watch_mode_note() {
                    Some(note) => format!("Updates unreliable · {note}"),
                    None => "Updates unreliable · polling is failing".to_owned(),
                },
                WatchStatus::Unavailable => "Watcher unavailable · refresh manually".to_owned(),
            },
            settings: self.settings_presentation(),
            quota: self.quota_presentation(),
        }
    }

    /// Accept a limits snapshot and say whether anything changed.
    ///
    /// Called from the same delivery pass as the monitor snapshot, so the quota
    /// bars add no timer. A row is only replaced when its content differs, which
    /// keeps the comparison cheap and stops a repaint per delivery.
    pub fn accept_limits(
        &mut self,
        rows: Vec<crate::limits::LimitsProvider>,
        notice: Option<String>,
        now_ms: i64,
    ) -> bool {
        let changed = self.limits != rows || self.limits_notice != notice;
        if changed {
            self.limits = rows;
            self.limits_notice = notice;
            self.limits_updated_ms = Some(now_ms);
        }
        changed
    }

    /// Home's quota bars, projected from the retained rows.
    pub fn quota_presentation(&self) -> QuotaPresentation {
        // Reset text is relative to the clock the rows were measured at, so it is
        // the same instant every other projection uses.
        quota_presentation(&self.limits, self.limits_notice.as_deref(), self.clock_ms)
    }

    fn settings_presentation(&self) -> SettingsPresentation {
        let Some(snapshot) = self.application_snapshot.as_ref() else {
            let mut empty = SettingsPresentation::default();
            if let Some(notice) = &self.startup_notice {
                empty.notice = notice.clone();
            }
            // Keep the provider the user picked and anything typed, even before a
            // snapshot exists: the panel is usable (if not savable) from the start.
            let settings = self.limit_settings();
            let fields = limit_credential_rows(
                &BTreeSet::new(),
                &self.selected_limit_provider,
                &self.limit_credential_inputs,
            );
            empty.limit_providers =
                limit_provider_rows(&BTreeSet::new(), &self.selected_limit_provider);
            empty.selected_limit_provider = self.selected_limit_provider.clone();
            empty.limit_setting_options =
                limit_setting_options(&self.selected_limit_provider, &settings);
            empty.volcengine_region_draft = settings.volcengine_region.clone();
            empty.volcengine_agent_region_draft = settings.volcengine_agent_region.clone();
            empty.limit_credential_save_enabled = !fields
                .iter()
                .all(|field| field.draft_value.trim().is_empty())
                || self.limit_settings_draft.is_some();
            empty.limit_credential_fields = fields;
            return empty;
        };
        let draft = self
            .settings_draft
            .as_ref()
            .cloned()
            .unwrap_or_else(|| snapshot.settings.open_draft());
        let validation = settings_validation_notice(&snapshot.settings, &draft);
        let dirty = draft != snapshot.settings.open_draft();
        // The credential panel has its own unsaved state, separate from the
        // settings draft: a typed secret or a changed provider setting.
        let limit_settings = self.limit_settings();
        let limit_fields_dirty = definition_has_draft(
            limit_provider_definition(&self.selected_limit_provider),
            &self.limit_credential_inputs,
        );
        let sources = snapshot
            .settings
            .sources
            .iter()
            .filter(|source| safe_source(source))
            .enumerate()
            .map(|(index, source)| SettingsSourceRow {
                id: source.id.clone(),
                name: format!("Source {}", index + 1),
                client: client_label(&source.client).to_owned(),
                selected: draft.selected_source_ids.contains(&source.id),
                committed: snapshot.settings.selected_source_ids.contains(&source.id),
                status: if source.client == "mixed"
                    || draft.enabled_clients.contains(&source.client)
                {
                    "Available"
                } else {
                    "Unavailable · client disabled"
                }
                .to_owned(),
            })
            .collect();
        let import_rows = snapshot
            .import_report
            .items
            .iter()
            .map(|item| ImportReportRow {
                artifact: artifact_label(&item.artifact_kind).to_owned(),
                preservation: preservation_label(item.preservation).to_owned(),
                semantic_import: import_label(item.import).to_owned(),
                activation: activation_label(item.activation).to_owned(),
                records: format_number(u128::from(item.records)),
            })
            .collect();

        SettingsPresentation {
            revision: snapshot.settings.revision,
            committed_timezone: safe_committed_timezone(&snapshot.settings.timezone),
            draft_timezone: safe_editable_text(&draft.timezone),
            clients: client_rows(&snapshot.settings, Some(&draft)),
            sources,
            import_rows,
            credential_status: credential_status(snapshot),
            save_enabled: dirty && validation.is_none(),
            cancel_enabled: dirty,
            validation_notice: validation.unwrap_or_default(),
            notice: self.command_notice.clone().unwrap_or_else(|| {
                snapshot
                    .notice
                    .as_ref()
                    .map(application_notice)
                    .unwrap_or_default()
                    .to_owned()
            }),
            committed_close_to_tray: snapshot.settings.close_to_tray,
            draft_close_to_tray: draft.close_to_tray,
            tray_capable: self.tray_available,
            export_folder: draft.export_folder.clone().unwrap_or_default(),
            export_enabled: draft.export_folder.is_some(),
            export_notice: self.export_notice.clone(),
            theme_options: theme_options(draft.appearance.theme),
            density_options: density_options(draft.appearance.density),
            motion_options: motion_options(draft.appearance.motion),
            currency_options: currency_options(draft.appearance.currency),
            language_options: language_options(draft.appearance.language),
            appearance_summary: format!(
                "{} · {} · {}",
                theme_label(draft.appearance.theme),
                density_label(draft.appearance.density),
                motion_label(draft.appearance.motion)
            ),
            // The committed currency, not the draft: this line explains what the
            // amounts on screen are actually displayed in.
            currency_summary: format!(
                "Displaying in {} · accounting stays in USD",
                snapshot.settings.appearance.currency.code()
            ),
            language_summary: format!(
                "Interface language: {}",
                language_label(draft.appearance.language)
            ),
            settings_warnings: settings_warnings(&snapshot.settings.appearance),
            limit_providers: limit_provider_rows(
                &snapshot.configured_limit_credentials,
                &self.selected_limit_provider,
            ),
            selected_limit_provider: self.selected_limit_provider.clone(),
            limit_credential_fields: limit_credential_rows(
                &snapshot.configured_limit_credentials,
                &self.selected_limit_provider,
                &self.limit_credential_inputs,
            ),
            home_module_rows: home_module_rows(
                &draft.appearance.home_modules,
                &draft.hidden_home_modules,
            ),
            currency_rate_mode_options: rate_mode_options(draft.appearance.rate_mode),
            currency_rate_draft: self.currency_rate_draft.clone().unwrap_or_default(),
            currency_rate_summary: currency_rate_summary(
                draft.appearance.currency,
                draft.appearance.rate_mode,
                &draft.appearance.currency_rates,
                self.currency_rate_draft.as_deref(),
            ),
            unit_options: unit_options(draft.appearance.units),
            unit_summary: format!(
                "Token numbers: {}",
                match draft.appearance.units {
                    crate::settings::TokenUnits::Western => "Western (1.2M)",
                    crate::settings::TokenUnits::Localized => "Localized units",
                }
            ),
            window_behavior_options: window_behavior_options(draft.appearance.window_behavior),
            tray_mode: draft.appearance.tray_mode,
            tray_content_options: tray_content_options(draft.appearance.tray_content),
            background_opacity: i32::from(draft.appearance.background_opacity),
            color_rows: color_rows(&draft.appearance.theme_colors),
            alias_grouping_options: alias_grouping_options(draft.appearance.alias_grouping),
            alias_rows: alias_rows(&draft.appearance.model_aliases),
            custom_price_rows: custom_price_rows(&draft.appearance.custom_pricing),
            limits_enabled: draft.appearance.limits_enabled,
            limits_refresh_mode_options: refresh_mode_options(draft.appearance.limits_refresh_mode),
            limits_refresh_ms: draft.appearance.limits_refresh_ms,
            show_limit_used: draft.appearance.show_limit_used,
            mask_limit_emails: draft.appearance.mask_limit_emails,
            subscription_rows: subscription_rows(
                &draft.appearance.subscriptions,
                draft.appearance.currency,
            ),
            start_at_login: draft.appearance.start_at_login,
            // `main.rs` fills the applied state after it talks to the OS; the
            // presentation reports intent, and a mismatch is surfaced there.
            start_at_login_applied: self.start_at_login_applied,
            window_shortcut: draft
                .appearance
                .window_shortcut
                .as_ref()
                .map(|shortcut| shortcut.to_string_chord())
                .unwrap_or_default(),
            window_shortcut_notice: self.window_shortcut_notice.clone(),
            limit_setting_options: limit_setting_options(
                &self.selected_limit_provider,
                &limit_settings,
            ),
            volcengine_region_draft: limit_settings.volcengine_region.clone(),
            volcengine_agent_region_draft: limit_settings.volcengine_agent_region.clone(),
            limit_credential_notice: snapshot.limit_credential_notice.clone().unwrap_or_default(),
            limit_credential_save_enabled: limit_fields_dirty
                || self.limit_settings_draft.is_some(),
            limit_credential_clear_enabled: limit_provider_definition(
                &self.selected_limit_provider,
            )
            .is_some_and(|definition| {
                definition.fields.iter().any(|field| {
                    snapshot
                        .configured_limit_credentials
                        .contains(field.logical_id)
                })
            }),
        }
    }

    fn page_count(&self) -> usize {
        let count = self.snapshot.as_ref().map_or(0, |snapshot| {
            snapshot
                .canonical
                .session_models
                .iter()
                .filter(|row| matches_query(row, &self.search_query))
                .count()
        });
        page_count(count)
    }

    fn clamp_page(&mut self) {
        self.page = self.page.min(self.page_count().saturating_sub(1));
    }
}

fn credential_status(snapshot: &ApplicationSnapshot) -> String {
    match (
        snapshot.credential_status.pending,
        snapshot.credential_status.availability,
    ) {
        (true, CredentialAvailability::Available) => "Pending verification".to_owned(),
        (true, CredentialAvailability::Unavailable) => {
            "Pending · platform credential storage unavailable".to_owned()
        }
        (false, CredentialAvailability::Available) => "Available".to_owned(),
        (false, CredentialAvailability::Unavailable) => "Unavailable".to_owned(),
    }
}

pub struct SnapshotMailbox {
    pending: Mutex<Option<Arc<MonitorSnapshot>>>,
    scheduled: AtomicBool,
}

impl Default for SnapshotMailbox {
    fn default() -> Self {
        Self {
            pending: Mutex::new(None),
            scheduled: AtomicBool::new(false),
        }
    }
}

impl SnapshotMailbox {
    /// Retains only `snapshot`. `true` means the caller owns scheduling the
    /// next event-loop delivery.
    pub fn submit(&self, snapshot: Arc<MonitorSnapshot>) -> bool {
        let Ok(mut pending) = self.pending.lock() else {
            return false;
        };
        *pending = Some(snapshot);
        drop(pending);
        self.scheduled
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
    }

    pub fn take(&self) -> Option<Arc<MonitorSnapshot>> {
        self.pending.lock().ok()?.take()
    }

    /// Completes one delivery. `true` means a submission raced with delivery
    /// while scheduling was already owned, so the caller must schedule once.
    pub fn finish_delivery(&self) -> bool {
        self.scheduled.store(false, Ordering::Release);
        let has_pending = self.pending.lock().is_ok_and(|pending| pending.is_some());
        has_pending
            && self
                .scheduled
                .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
                .is_ok()
    }
}

fn empty_presentation(search_query: &str) -> UiPresentation {
    UiPresentation {
        generation: 0,
        window: WindowPresentation::default(),
        // Before startup completes there are no committed settings, so the window
        // shows the palette it has always used rather than flickering to light.
        appearance: AppearancePresentation::default(),
        home: HomeSummary {
            tracked_tokens: "0".to_owned(),
            tracked: 0,
            input: "0".to_owned(),
            output: "0".to_owned(),
            cache: "0".to_owned(),
            reasoning: "0".to_owned(),
            cost: "Unavailable".to_owned(),
            has_usage: false,
            empty_message: "No sources configured".to_owned(),
            source_headline: "No configured sources".to_owned(),
            period_heading: "TRACKED TOKENS · TODAY".to_owned(),
            period_index: 0,
            input_permille: 0,
            output_permille: 0,
            cache_permille: 0,
            reasoning_permille: 0,
        },
        trends: TrendsPresentation {
            headline: format!("Daily tracked tokens · last {TREND_DAYS} days"),
            ..TrendsPresentation::default()
        },
        models: ModelsPresentation {
            headline: "Model share".to_owned(),
            rows: Vec::new(),
        },
        detail: None,
        update: UpdatePresentation::default(),
        tray: TrayPresentation::default(),
        recent_sessions: Vec::new(),
        sessions: Vec::new(),
        sources: Vec::new(),
        page_label: "1 / 1".to_owned(),
        can_previous: false,
        can_next: false,
        search_query: search_query.to_owned(),
        selected_session: None,
        selection_notice: None,
        refresh_available: false,
        watch_status: "No sources configured".to_owned(),
        settings: SettingsPresentation::default(),
        quota: QuotaPresentation::default(),
    }
}

fn client_rows(settings: &SettingsView, draft: Option<&SettingsDraft>) -> Vec<SettingsClientRow> {
    crate::catalog::catalog()
        .clients
        .iter()
        .map(|row| row.id.as_str())
        .map(|client| SettingsClientRow {
            id: client.to_owned(),
            label: client_label(client).to_owned(),
            enabled: draft.map_or_else(
                || settings.enabled_clients.contains(&client.to_owned()),
                |draft| draft.enabled_clients.contains(&client.to_owned()),
            ),
            committed: settings.enabled_clients.contains(&client.to_owned()),
        })
        .collect()
}

fn settings_validation_notice(settings: &SettingsView, draft: &SettingsDraft) -> Option<String> {
    if draft.base_revision != settings.revision {
        return Some("Reload or cancel before saving these edits.".to_owned());
    }
    if BucketTimezone::from_str(&draft.timezone).is_err() {
        return Some("Enter a valid IANA timezone.".to_owned());
    }
    let clients = draft.enabled_clients.iter().collect::<BTreeSet<_>>();
    if clients.len() != draft.enabled_clients.len()
        || draft
            .enabled_clients
            .iter()
            .any(|client| !is_supported_client(client))
    {
        return Some("Choose only supported clients.".to_owned());
    }
    let selected = draft.selected_source_ids.iter().collect::<BTreeSet<_>>();
    if selected.len() != draft.selected_source_ids.len()
        || draft.selected_source_ids.iter().any(|id| {
            !settings.sources.iter().any(|source| {
                source.id == *id
                    && safe_source(source)
                    && (source.client == "mixed" || draft.enabled_clients.contains(&source.client))
            })
        })
    {
        return Some("Choose only available sources.".to_owned());
    }
    None
}

fn safe_source(source: &SourceChoice) -> bool {
    is_selectable_source_client(&source.client) && SourceId::parse_storage_key(&source.id).is_some()
}

fn is_selectable_source_client(client: &str) -> bool {
    client == "mixed" || crate::catalog::tracks_client(client)
}

fn is_supported_client(client: &str) -> bool {
    crate::catalog::tracks_client(client)
}

/// A quota provider's catalog name.
///
/// Providers and clients are different vocabularies: a provider id is what
/// `assets/catalog.json` names, and its label is what a reader recognises. The
/// two overlap for some ids (`zed`, `opencode`) and diverge for others (`zai` is
/// `GLM`, `minimax` is `MiniMax`), so this is a separate table rather than a
/// reuse of [`client_label`].
fn provider_label(provider: &str) -> &'static str {
    match provider {
        "claude" => "Claude CLI",
        "codex" => "Codex",
        "opencode" => "OpenCode",
        "cursor" => "Cursor",
        "antigravity" => "Antigravity",
        "cline" => "Cline",
        "factory" => "Factory Droid",
        "kimi" => "Kimi",
        "grok" => "Grok",
        "copilot" => "GitHub Copilot",
        "zed" => "Zed",
        "commandcode" => "Command Code",
        "mimo" => "Xiaomi MiMo",
        "muse" => "Muse",
        "zai" => "GLM",
        "zaiteam" => "GLM Team",
        "kiro" => "Kiro",
        "workbuddy" => "WorkBuddy",
        "qoder" => "Qoder",
        "deepseek" => "DeepSeek",
        "devin" => "Devin",
        "minimax" => "MiniMax",
        "mistral" => "Mistral",
        "typesafe" => "TypeSafe",
        "openrouter" => "OpenRouter",
        "volcengine" => "Volcengine",
        "ollama" => "Ollama",
        "trae" => "Trae",
        "alibaba" => "Alibaba Cloud",
        "stepfun" => "StepFun",
        "notion" => "Notion",
        "manus" => "Manus",
        "hark" => "Hark",
        "opendesign" => "OpenDesign",
        "thirdparty" => "Third-party APIs",
        other => client_label(other),
    }
}

fn client_label(client: &str) -> &'static str {
    match client {
        "amp" => "Amp",
        "antigravity" => "Antigravity",
        "claude" => "Claude CLI",
        "cline" => "Cline",
        "codebuddy" => "CodeBuddy",
        "codex" => "Codex CLI",
        "copilot" => "GitHub Copilot",
        "droid" => "Droid",
        "cursor" => "Cursor",
        "gemini" => "Gemini CLI",
        "goose" => "Goose",
        "hermes" => "Hermes Agent",
        "kilo" => "Kilo",
        "kimi" => "Kimi CLI",
        "grok" => "Grok Build",
        "commandcode" => "Command Code",
        "mcode" => "MiniMax Code",
        "mimo" => "Xiaomi MiMo",
        "zcode" => "ZCode",
        "kiro" => "Kiro",
        "proma" => "Proma",
        "catpaw" => "CatPaw",
        "bb" => "BB",
        "cherrystudio" => "Cherry Studio",
        "unsloth" => "Unsloth",
        "devin" => "Devin",
        "fx" => "fx",
        "mistral" => "Mistral Vibe",
        "prime-agent" => "Prime Agent",
        "jcode" => "Jcode",
        "roocode" => "Roo Code",
        "qoder" => "Qoder",
        "qodercn" => "Qoder CN",
        "dsh" => "DeepSeek Harness",
        "lmstudio" => "LM Studio",
        "openclaw" => "OpenClaw",
        "muse" => "Muse Code",
        "omp" => "Oh My Pi",
        "opencode" => "OpenCode",
        "pi" => "Pi",
        "qwen" => "Qwen",
        "reasonix" => "Reasonix",
        "senpi" => "OmO Native",
        "kimchi" => "Kimchi Coding",
        "mux" => "Mux",
        "junie" => "Junie",
        "augment" => "Augment Code",
        "gjc" => "gajae-code",
        "opencodereview" => "OpenCodeReview",
        "codebuff" => "Codebuff",
        "freebuff" => "Freebuff",
        "trae" => "Trae",
        "workbuddy" => "WorkBuddy",
        "zed" => "Zed",
        "mixed" => "Session archive",
        _ => "Unavailable client",
    }
}

/// One credential field the Settings panel can write.
struct LimitCredentialFieldDefinition {
    logical_id: &'static str,
    label: &'static str,
    placeholder: &'static str,
    /// Whether the value is a secret and must be typed into a password field.
    secret: bool,
}

/// One provider the Settings credential panel can write.
struct LimitProviderDefinition {
    id: &'static str,
    label: &'static str,
    fields: &'static [LimitCredentialFieldDefinition],
}

/// Every provider a credential can be entered for, in catalog order.
///
/// `claude` and `codex` keep their own sign-in flows and are not listed. A lane
/// whose supported credential is not a secret (an organization id) lists it
/// beside the secret it accompanies.
const LIMIT_PROVIDERS: &[LimitProviderDefinition] = &[
    LimitProviderDefinition {
        id: "opencode",
        label: "OpenCode",
        fields: &[LimitCredentialFieldDefinition {
            logical_id: "providers/opencode/apiKey",
            label: "Go API key",
            placeholder: "Paste your OpenCode Go key",
            secret: true,
        }],
    },
    LimitProviderDefinition {
        id: "cursor",
        label: "Cursor",
        fields: &[LimitCredentialFieldDefinition {
            logical_id: "providers/cursor/cookie",
            label: "Session cookie",
            placeholder: "WorkosCursorSessionToken value",
            secret: true,
        }],
    },
    LimitProviderDefinition {
        id: "antigravity",
        label: "Antigravity",
        fields: &[LimitCredentialFieldDefinition {
            logical_id: "providers/antigravity/credentials",
            label: "Credential document",
            placeholder: "{\"accessToken\":\"\u{2026}\",\"refreshToken\":\"\u{2026}\"}",
            secret: true,
        }],
    },
    LimitProviderDefinition {
        id: "cline",
        label: "Cline",
        fields: &[LimitCredentialFieldDefinition {
            logical_id: "providers/cline/apiKey",
            label: "API key",
            placeholder: "Paste your Cline API key",
            secret: true,
        }],
    },
    LimitProviderDefinition {
        id: "factory",
        label: "Factory Droid",
        fields: &[LimitCredentialFieldDefinition {
            logical_id: "providers/factory/apiKey",
            label: "API key",
            placeholder: "Paste your Factory API key",
            secret: true,
        }],
    },
    LimitProviderDefinition {
        id: "kimi",
        label: "Kimi",
        fields: &[
            LimitCredentialFieldDefinition {
                logical_id: "providers/kimi/apiKey",
                label: "Code API key",
                placeholder: "Paste your Kimi Code API key",
                secret: true,
            },
            LimitCredentialFieldDefinition {
                logical_id: "providers/kimi/webAccessToken",
                label: "Web token",
                placeholder: "Optional kimi-auth token",
                secret: true,
            },
        ],
    },
    LimitProviderDefinition {
        id: "grok",
        label: "Grok",
        fields: &[LimitCredentialFieldDefinition {
            logical_id: "providers/grok/bearerToken",
            label: "Bearer token",
            placeholder: "Paste your Grok bearer token",
            secret: true,
        }],
    },
    LimitProviderDefinition {
        id: "copilot",
        label: "GitHub Copilot",
        fields: &[
            LimitCredentialFieldDefinition {
                logical_id: "providers/copilot/apiToken",
                label: "API token",
                placeholder: "Paste your GitHub Copilot token",
                secret: true,
            },
            LimitCredentialFieldDefinition {
                logical_id: "providers/copilot/enterpriseHost",
                label: "Enterprise host",
                placeholder: "github.com",
                secret: false,
            },
        ],
    },
    LimitProviderDefinition {
        id: "mimo",
        label: "Xiaomi MiMo",
        fields: &[LimitCredentialFieldDefinition {
            logical_id: "providers/mimo/cookie",
            label: "Console cookie",
            placeholder: "api-platform_serviceToken=\\u{2026}; userId=\\u{2026}",
            secret: true,
        }],
    },
    LimitProviderDefinition {
        id: "zai",
        label: "Z.ai / GLM",
        fields: &[LimitCredentialFieldDefinition {
            logical_id: "providers/zai/apiKey",
            label: "API key",
            placeholder: "Paste your Z.ai API key",
            secret: true,
        }],
    },
    LimitProviderDefinition {
        id: "zaiteam",
        label: "GLM Team",
        fields: &[
            LimitCredentialFieldDefinition {
                logical_id: "providers/zaiTeam/apiKey",
                label: "API key",
                placeholder: "Paste your GLM Team API key",
                secret: true,
            },
            LimitCredentialFieldDefinition {
                logical_id: "providers/zaiTeam/organizationId",
                label: "Organization ID",
                placeholder: "Team organization id",
                secret: false,
            },
            LimitCredentialFieldDefinition {
                logical_id: "providers/zaiTeam/projectId",
                label: "Project ID",
                placeholder: "Team project id",
                secret: false,
            },
        ],
    },
    LimitProviderDefinition {
        id: "deepseek",
        label: "DeepSeek",
        fields: &[
            LimitCredentialFieldDefinition {
                logical_id: "providers/deepseek/apiKey",
                label: "API key",
                placeholder: "Paste your DeepSeek API key",
                secret: true,
            },
            LimitCredentialFieldDefinition {
                logical_id: "providers/deepseek/webToken",
                label: "Web token",
                placeholder: "Optional console session token",
                secret: true,
            },
        ],
    },
    LimitProviderDefinition {
        id: "minimax",
        label: "Minimax",
        fields: &[LimitCredentialFieldDefinition {
            logical_id: "providers/minimax/apiKey",
            label: "API key",
            placeholder: "Paste your MiniMax API key",
            secret: true,
        }],
    },
    LimitProviderDefinition {
        id: "mistral",
        label: "Mistral",
        fields: &[LimitCredentialFieldDefinition {
            logical_id: "providers/mistral/cookie",
            label: "Session cookie",
            placeholder: "ory_session_\\u{2026}",
            secret: true,
        }],
    },
    LimitProviderDefinition {
        id: "openrouter",
        label: "OpenRouter",
        fields: &[LimitCredentialFieldDefinition {
            logical_id: "providers/openrouter/apiKey",
            label: "API key",
            placeholder: "sk-or-v1-\\u{2026}",
            secret: true,
        }],
    },
    LimitProviderDefinition {
        id: "volcengine",
        label: "Volcengine",
        fields: &[
            LimitCredentialFieldDefinition {
                logical_id: "providers/volcengine/accessKeyId",
                label: "Access key ID",
                placeholder: "AKLT\\u{2026}",
                secret: true,
            },
            LimitCredentialFieldDefinition {
                logical_id: "providers/volcengine/apiKey",
                label: "API key",
                placeholder: "Ark API key",
                secret: true,
            },
            LimitCredentialFieldDefinition {
                logical_id: "providers/volcengine/secretAccessKey",
                label: "Secret access key",
                placeholder: "Secret for the access key",
                secret: true,
            },
            LimitCredentialFieldDefinition {
                logical_id: "providers/volcengine/agentAccessKeyId",
                label: "Agent access key ID",
                placeholder: "Optional agent access key",
                secret: true,
            },
            LimitCredentialFieldDefinition {
                logical_id: "providers/volcengine/agentSecretAccessKey",
                label: "Agent secret access key",
                placeholder: "Secret for the agent access key",
                secret: true,
            },
        ],
    },
    LimitProviderDefinition {
        id: "stepfun",
        label: "StepFun",
        fields: &[LimitCredentialFieldDefinition {
            logical_id: "providers/stepfun/token",
            label: "Oasis token",
            placeholder: "Oasis-Token=\\u{2026}",
            secret: true,
        }],
    },
    LimitProviderDefinition {
        id: "workbuddy",
        label: "WorkBuddy",
        fields: &[
            LimitCredentialFieldDefinition {
                logical_id: "providers/workbuddy/accessToken",
                label: "Access token",
                placeholder: "Paste your WorkBuddy access token",
                secret: true,
            },
            LimitCredentialFieldDefinition {
                logical_id: "providers/workbuddy/userId",
                label: "User ID",
                placeholder: "WorkBuddy user id",
                secret: false,
            },
            LimitCredentialFieldDefinition {
                logical_id: "providers/workbuddy/enterpriseId",
                label: "Enterprise ID",
                placeholder: "Optional enterprise id",
                secret: false,
            },
            LimitCredentialFieldDefinition {
                logical_id: "providers/workbuddy/realm",
                label: "Realm",
                placeholder: "cn or ai",
                secret: false,
            },
            LimitCredentialFieldDefinition {
                logical_id: "providers/workbuddy/domain",
                label: "Domain",
                placeholder: "Optional account domain",
                secret: false,
            },
        ],
    },
    LimitProviderDefinition {
        id: "hark",
        label: "Hark",
        fields: &[LimitCredentialFieldDefinition {
            logical_id: "providers/hark/cookie",
            label: "Session cookie",
            placeholder: "__Secure-hark.session_token=\\u{2026}",
            secret: true,
        }],
    },
    LimitProviderDefinition {
        id: "zed",
        label: "Zed",
        fields: &[LimitCredentialFieldDefinition {
            logical_id: "providers/zed/cookie",
            label: "Session cookie",
            placeholder: "Paste your dashboard.zed.dev Cookie header",
            secret: true,
        }],
    },
    LimitProviderDefinition {
        id: "commandcode",
        label: "Command Code",
        fields: &[LimitCredentialFieldDefinition {
            logical_id: "providers/commandcode/cookie",
            label: "Session cookie",
            placeholder: r#"Cookie header or a "Copy as cURL" capture"#,
            secret: true,
        }],
    },
    LimitProviderDefinition {
        id: "muse",
        label: "Muse",
        fields: &[LimitCredentialFieldDefinition {
            logical_id: "providers/muse/webCookie",
            label: "Web cookie",
            placeholder: "Paste your muse.ai Cookie header",
            secret: true,
        }],
    },
    LimitProviderDefinition {
        id: "qoder",
        label: "Qoder",
        fields: &[LimitCredentialFieldDefinition {
            logical_id: "providers/qoder/cookie",
            label: "Session cookie",
            placeholder: "Paste your Qoder Cookie header",
            secret: true,
        }],
    },
    LimitProviderDefinition {
        id: "devin",
        label: "Devin",
        fields: &[
            LimitCredentialFieldDefinition {
                logical_id: "providers/devin/bearerToken",
                label: "Bearer token",
                placeholder: "Paste your Devin bearer token",
                secret: true,
            },
            LimitCredentialFieldDefinition {
                logical_id: "providers/devin/organization",
                label: "Organization",
                placeholder: "acme, org/acme, or a settings URL",
                secret: false,
            },
        ],
    },
    LimitProviderDefinition {
        id: "typesafe",
        label: "TypeSafe",
        fields: &[LimitCredentialFieldDefinition {
            logical_id: "providers/typesafe/cookie",
            label: "Session cookie",
            placeholder: "Paste your console.typesafe.ai Cookie header",
            secret: true,
        }],
    },
    LimitProviderDefinition {
        id: "ollama",
        label: "Ollama",
        fields: &[
            LimitCredentialFieldDefinition {
                logical_id: "providers/ollama/apiKey",
                label: "API key",
                placeholder: "Paste your Ollama Cloud API key",
                secret: true,
            },
            LimitCredentialFieldDefinition {
                logical_id: "providers/ollama/cookie",
                label: "Web cookie (not supported here)",
                placeholder: "Optional; the API key is the supported lane",
                secret: true,
            },
        ],
    },
    LimitProviderDefinition {
        id: "trae",
        label: "Trae CN",
        fields: &[
            LimitCredentialFieldDefinition {
                logical_id: "providers/trae/accessToken",
                label: "Access token",
                placeholder: "Cloud-IDE-Token",
                secret: true,
            },
            LimitCredentialFieldDefinition {
                logical_id: "providers/trae/cookie",
                label: "Web cookie (not supported here)",
                placeholder: "Optional; the access token is the supported lane",
                secret: true,
            },
        ],
    },
    LimitProviderDefinition {
        id: "alibaba",
        label: "Alibaba Cloud",
        fields: &[LimitCredentialFieldDefinition {
            logical_id: "providers/alibaba/cookie",
            label: "Console cookie",
            placeholder: "Paste the Cookie header from the token-plan console",
            secret: true,
        }],
    },
    LimitProviderDefinition {
        id: "notion",
        label: "Notion AI",
        fields: &[LimitCredentialFieldDefinition {
            logical_id: "providers/notion/cookie",
            label: "Session cookie (fixture-only)",
            placeholder: "Stored, but this lane makes no live request",
            secret: true,
        }],
    },
    LimitProviderDefinition {
        id: "manus",
        label: "Manus",
        fields: &[LimitCredentialFieldDefinition {
            logical_id: "providers/manus/sessionToken",
            label: "Session token",
            placeholder: "Paste the session_id value or a Cookie header",
            secret: true,
        }],
    },
    LimitProviderDefinition {
        id: "opendesign",
        label: "OpenDesign",
        fields: &[LimitCredentialFieldDefinition {
            logical_id: "providers/opendesign/cookie",
            label: "Session cookie",
            placeholder: "Paste your open-design.ai Cookie header",
            secret: true,
        }],
    },
    LimitProviderDefinition {
        id: "thirdparty",
        label: "Third-party APIs",
        fields: &[LimitCredentialFieldDefinition {
            logical_id: "providers/thirdparty/profiles",
            label: "Profiles (JSON)",
            placeholder: "{\"Mine\":{\"adapter\":\"newapi-account\",\"baseUrl\":\"https://\u{2026}\",\"accessToken\":\"\u{2026}\"}}",
            secret: true,
        }],
    },
];

fn limit_provider_definition(id: &str) -> Option<&'static LimitProviderDefinition> {
    LIMIT_PROVIDERS.iter().find(|provider| provider.id == id)
}

fn limit_credential_field(
    provider_id: &str,
    logical_id: &str,
) -> Option<&'static LimitCredentialFieldDefinition> {
    limit_provider_definition(provider_id)?
        .fields
        .iter()
        .find(|field| field.logical_id == logical_id)
}

fn limit_provider_rows(
    configured: &BTreeSet<String>,
    selected: &str,
) -> Vec<LimitCredentialProviderRow> {
    LIMIT_PROVIDERS
        .iter()
        .map(|provider| LimitCredentialProviderRow {
            id: provider.id.to_owned(),
            label: provider.label.to_owned(),
            configured: provider
                .fields
                .iter()
                .any(|field| configured.contains(field.logical_id)),
            selected: provider.id == selected,
        })
        .collect()
}

fn limit_credential_rows(
    configured: &BTreeSet<String>,
    provider_id: &str,
    drafts: &std::collections::BTreeMap<String, String>,
) -> Vec<LimitCredentialFieldRow> {
    let Some(provider) = limit_provider_definition(provider_id) else {
        return Vec::new();
    };
    provider
        .fields
        .iter()
        .map(|field| LimitCredentialFieldRow {
            logical_id: field.logical_id.to_owned(),
            label: field.label.to_owned(),
            placeholder: field.placeholder.to_owned(),
            secret: field.secret,
            configured: configured.contains(field.logical_id),
            // Drafts only. A stored secret is never read into the window.
            draft_value: drafts.get(field.logical_id).cloned().unwrap_or_default(),
        })
        .collect()
}

/// The region/site/variant choices for the selected provider, draft ticked.
fn limit_setting_options(
    provider_id: &str,
    settings: &crate::config::ProviderLimitsSettings,
) -> Vec<LimitSettingOptionRow> {
    let mut rows = Vec::new();
    let mut push = |key: &str, group: &str, value: &str, label: &str, selected: bool| {
        rows.push(LimitSettingOptionRow {
            key: key.to_owned(),
            label: format!("{group} \u{b7} {label}"),
            value: value.to_owned(),
            selected,
        });
    };
    match provider_id {
        "zai" => {
            for (value, label) in [("global", "Global"), ("bigmodel-cn", "BigModel China")] {
                push(
                    "zaiApiRegion",
                    "Region",
                    value,
                    label,
                    settings.zai_api_region == value,
                );
            }
        }
        "minimax" => {
            for (value, label) in [("token-plan", "Token Plan"), ("api", "Pay-as-you-go")] {
                push(
                    "minimaxBillingMode",
                    "Billing mode",
                    value,
                    label,
                    settings.minimax_billing_mode == value,
                );
            }
            for (value, label) in [("", "Auto"), ("en", "Global"), ("cn", "China")] {
                push(
                    "minimaxApiRegion",
                    "Region",
                    value,
                    label,
                    settings.minimax_api_region == value,
                );
            }
        }
        "qoder" => {
            for (value, label) in [("global", "Global"), ("cn", "China")] {
                push(
                    "qoderSite",
                    "Site",
                    value,
                    label,
                    settings.qoder_site == value,
                );
            }
        }
        "alibaba" => {
            for (value, label) in [
                ("cn", "Bailian \u{b7} Team"),
                ("intl", "Model Studio \u{b7} Team"),
                ("cn-personal", "Bailian \u{b7} Personal"),
                ("intl-personal", "Model Studio \u{b7} Personal"),
            ] {
                push(
                    "alibabaVariant",
                    "Console",
                    value,
                    label,
                    settings.alibaba_variant == value,
                );
            }
        }
        _ => {}
    }
    rows
}

/// The settings field a choice key writes, accepting both wire and Rust names.
fn limit_setting_target(key: &str) -> Option<&'static str> {
    Some(match key.trim() {
        "zaiApiRegion" | "zai_api_region" => "zai_api_region",
        "minimaxApiRegion" | "minimax_api_region" => "minimax_api_region",
        "minimaxBillingMode" | "minimax_billing_mode" => "minimax_billing_mode",
        "volcengineRegion" | "volcengine_region" => "volcengine_region",
        "volcengineAgentRegion" | "volcengine_agent_region" => "volcengine_agent_region",
        "qoderSite" | "qoder_site" => "qoder_site",
        "alibabaVariant" | "alibaba_variant" => "alibaba_variant",
        _ => return None,
    })
}

/// Whether any field of `definition` has unsaved text.
fn definition_has_draft(
    definition: Option<&'static LimitProviderDefinition>,
    drafts: &std::collections::BTreeMap<String, String>,
) -> bool {
    let Some(definition) = definition else {
        return false;
    };
    definition.fields.iter().any(|field| {
        drafts
            .get(field.logical_id)
            .is_some_and(|value| !value.trim().is_empty())
    })
}

fn safe_committed_timezone(timezone: &str) -> String {
    if BucketTimezone::from_str(timezone).is_ok() {
        timezone.to_owned()
    } else {
        "Unavailable".to_owned()
    }
}

fn safe_editable_text(value: &str) -> String {
    let path_like = value.starts_with('/')
        || value.starts_with("\\\\")
        || (value.len() >= 3
            && value.as_bytes()[0].is_ascii_alphabetic()
            && value.as_bytes()[1] == b':'
            && matches!(value.as_bytes()[2], b'/' | b'\\'));
    if value.len() > 128 || value.chars().any(char::is_control) || path_like {
        "Unavailable".to_owned()
    } else {
        value.to_owned()
    }
}

fn application_notice(notice: &ApplicationNotice) -> &'static str {
    match notice {
        ApplicationNotice::InvalidSettings(_) => "Review the settings before saving.",
        ApplicationNotice::Conflict => "Settings changed elsewhere. Your edits are retained.",
        ApplicationNotice::StorageUnavailable => {
            "Settings storage unavailable. Last saved values are still shown."
        }
        ApplicationNotice::MonitorUnavailable => {
            "Monitoring is unavailable. Last captured usage is still shown."
        }
        ApplicationNotice::DiscoveryUnavailable => {
            "Source discovery is unavailable. Last known sources are still shown."
        }
    }
}

fn preservation_label(state: PreserveState) -> &'static str {
    match state {
        PreserveState::Preserved => "Preserved",
        PreserveState::NotPresent => "Not present",
        PreserveState::Failed => "Preservation failed",
    }
}

fn import_label(state: ImportState) -> &'static str {
    match state {
        ImportState::Imported => "Imported",
        ImportState::Unsupported => "Unsupported",
        ImportState::Excluded => "Excluded",
        ImportState::Failed => "Import failed",
        ImportState::NotAttempted => "Not attempted",
    }
}

fn activation_label(state: ActivationState) -> &'static str {
    match state {
        ActivationState::Activated => "Active",
        ActivationState::Inactive => "Inactive",
        ActivationState::Failed => "Activation failed",
        ActivationState::NotApplicable => "Not applicable",
    }
}

fn artifact_label(kind: &str) -> &'static str {
    match kind {
        "settings" => "Settings",
        "credentials" => "Credentials",
        "limits-history" => "Limits history",
        "hub-devices" => "Hub devices",
        "icloud-revisions" => "iCloud revisions",
        "session-usage-archive" => "Session usage archive",
        "session-usage-archive-wal" => "Session archive journal",
        "session-usage-archive-shm" => "Session archive shared state",
        "session-usage-archive-json" => "Session archive JSON",
        "daily-history-archive" => "Daily history archive",
        "codex-local-usage" => "Codex local usage",
        "codex-local-usage-wal" => "Codex usage journal",
        "codex-local-usage-shm" => "Codex usage shared state",
        "plugin-manager" => "Plugin manager",
        "plugin-package" => "Plugin package",
        "plugin-settings" => "Plugin settings",
        "plugin-data" => "Plugin data",
        "plugin-credentials" => "Plugin credentials",
        _ => "Retained legacy item",
    }
}

fn page_count(row_count: usize) -> usize {
    row_count.div_ceil(SESSION_PAGE_SIZE).max(1)
}

fn sorted_sessions(snapshot: &MonitorSnapshot) -> Vec<&SessionModelRollup> {
    let mut rows = snapshot.canonical.session_models.iter().collect::<Vec<_>>();
    rows.sort_by_key(|row| (Reverse(row.last_seen_ms), identity(row)));
    rows
}

fn identity(row: &SessionModelRollup) -> SessionIdentity {
    SessionIdentity {
        client: row.key.client.clone(),
        session: row.key.session.clone(),
        model: row.model.clone(),
    }
}

fn selection_key_for(row: &SessionModelRollup) -> String {
    serde_json::to_string(&(&row.key.client, &row.key.session, &row.model))
        .expect("session identity strings always serialize")
}

fn matches_query(row: &SessionModelRollup, query: &str) -> bool {
    let haystack = format!("{} {} {}", row.key.client, row.key.session, row.model).to_lowercase();
    query
        .split_whitespace()
        .all(|term| haystack.contains(&term.to_lowercase()))
}

fn session_row(
    row: &SessionModelRollup,
    pricing: &PricingCatalog,
    session_meta: &SessionMetaIndex,
) -> SessionRow {
    let cache = u128::from(row.tokens.cache_read) + u128::from(row.tokens.cache_write);
    let meta = session_meta.lookup(&row.key.client, &row.key.session);
    let total = tracked_total(row.tokens);
    let cost = if row.cost_tokens > 0 && u128::from(row.cost_tokens) >= total {
        CostEstimate::reported(row.cost_nano_usd)
    } else {
        estimate(
            pricing.resolve(Some(row.key.client.as_str()), &row.model),
            row.tokens,
            row.cache_write_1h,
            None,
        )
    };
    SessionRow {
        identity: identity(row),
        selection_key: selection_key_for(row),
        title: meta.title.clone(),
        project: meta.project.clone(),
        group: meta.group.clone(),
        last_activity: format_timestamp(row.last_seen_ms),
        input: format_number(u128::from(row.tokens.input)),
        output: format_number(u128::from(row.tokens.output)),
        cache: format_number(cache),
        reasoning: format_number(u128::from(row.tokens.reasoning)),
        tracked_tokens: format_number(tracked_total(row.tokens)),
        cost: cost.format(),
    }
}

fn source_rows(snapshot: &MonitorSnapshot) -> Vec<SourceHealthRow> {
    snapshot
        .source_health
        .iter()
        .enumerate()
        .map(|(index, source)| {
            let severity = match source.status {
                SourceHealthStatus::Retained => SourceSeverity::Retained,
                // Watching that has stopped, degraded, or fallen back to polling is
                // reported as a watcher condition, because that is what changed.
                SourceHealthStatus::Healthy | SourceHealthStatus::Pending
                    if matches!(
                        snapshot.watch_status,
                        WatchStatus::Unavailable | WatchStatus::Degraded
                    ) =>
                {
                    SourceSeverity::WatcherUnavailable
                }
                SourceHealthStatus::Healthy => SourceSeverity::Healthy,
                SourceHealthStatus::Pending => SourceSeverity::Waiting,
                _ if source.source_generation.is_some() => SourceSeverity::Retained,
                _ => SourceSeverity::Failed,
            };
            SourceHealthRow {
                name: format!("Source {}", index + 1),
                format: source_format(source.format).to_owned(),
                client: source.client.to_owned(),
                availability: source.availability.code().to_owned(),
                status: status_label(source.status).to_owned(),
                detail: match (severity, source.source_generation) {
                    (SourceSeverity::Retained, Some(generation)) => {
                        format!("Last-good generation {generation} is still shown")
                    }
                    (SourceSeverity::WatcherUnavailable, Some(generation)) => {
                        format!("Generation {generation} · manual refresh available")
                    }
                    (SourceSeverity::WatcherUnavailable, None) => {
                        match snapshot.watch_mode_note() {
                            Some(note) => format!("No successful observation · {note}"),
                            None => "No successful observation · refresh manually".to_owned(),
                        }
                    }
                    (SourceSeverity::Healthy, Some(generation)) => {
                        let mut detail = format!("Generation {generation}");
                        if source.declined_records > 0 {
                            // The totals are published and current, but they are
                            // short by the records the reader declined. Saying so
                            // is the difference between a monitor and a monitor
                            // you can trust.
                            detail.push_str(&format!(
                                " · {} record(s) declined",
                                source.declined_records
                            ));
                        }
                        if source.truncated_head {
                            // The scan covered the retained tail of an unbounded
                            // log, so older records are deliberately absent.
                            detail.push_str(" · older records outside the scan window");
                        }
                        if source.unmeasured_records > 0 {
                            // Real work with no recorded size: Kiro's Auto agent
                            // writes zero to mean "not measured". The totals are
                            // short by these turns, so say so.
                            detail.push_str(&format!(
                                " · {} turn(s) with no recorded counters",
                                source.unmeasured_records
                            ));
                        }
                        if source.declined_records == 0
                            && !source.truncated_head
                            && source.unmeasured_records == 0
                        {
                            detail.push_str(" · current snapshot");
                        }
                        detail
                    }
                    _ => "No successful observation".to_owned(),
                },
                severity,
            }
        })
        .collect()
}

fn current_time_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .ok()
        .and_then(|duration| i64::try_from(duration.as_millis()).ok())
        .unwrap_or(0)
}

fn home_summary(
    snapshot: &MonitorSnapshot,
    sources: &[SourceHealthRow],
    period: UsagePeriod,
    clock_ms: Option<i64>,
    pricing: &PricingCatalog,
) -> HomeSummary {
    let now_ms = clock_ms.unwrap_or_else(current_time_ms);
    let periods = period_totals(&snapshot.canonical, now_ms).unwrap_or_default();
    let usage = periods.get(period);
    let cost = model_breakdown(&snapshot.canonical, period, now_ms, pricing)
        .ok()
        .filter(|rows| !rows.is_empty())
        .map(|rows| {
            rows.iter()
                .fold(CostEstimate::default(), |total, row| total.merge(row.cost))
                .format()
        })
        .unwrap_or_else(|| "—".to_owned());
    let totals = usage.tokens;
    let input = u128::from(totals.input);
    let output = u128::from(totals.output);
    let cache = u128::from(totals.cache_read) + u128::from(totals.cache_write);
    let reasoning = u128::from(totals.reasoning);
    let tracked = usage.total;
    let mut healthy = 0;
    let mut retained = 0;
    let mut failed = 0;
    let mut waiting = 0;
    for source in sources {
        match source.severity {
            SourceSeverity::Healthy => healthy += 1,
            SourceSeverity::Retained => retained += 1,
            SourceSeverity::Failed => failed += 1,
            SourceSeverity::Waiting | SourceSeverity::WatcherUnavailable => waiting += 1,
        }
    }
    let has_usage = !snapshot.canonical.session_models.is_empty()
        || !snapshot.canonical.retained_periods.is_empty();
    HomeSummary {
        tracked_tokens: format_number(tracked),
        tracked,
        input: format_number(input),
        output: format_number(output),
        cache: format_number(cache),
        reasoning: format_number(reasoning),
        cost,
        has_usage,
        empty_message: if has_usage {
            String::new()
        } else {
            "No supported usage yet".to_owned()
        },
        source_headline: format!(
            "Healthy {healthy} · Retained {retained} · Waiting {waiting} · Failed {failed}"
        ),
        period_heading: format!(
            "TRACKED TOKENS · {}",
            match period {
                UsagePeriod::Today => "TODAY",
                UsagePeriod::Month => "MONTH",
                UsagePeriod::AllTime => "ALL CAPTURED",
            }
        ),
        period_index: i32::try_from(period.index()).unwrap_or(0),
        input_permille: fraction_permille(input, tracked),
        output_permille: fraction_permille(output, tracked),
        cache_permille: fraction_permille(cache, tracked),
        reasoning_permille: fraction_permille(reasoning, tracked),
    }
}

/// Today's usage for the tray, independent of the period the window shows.
fn tray_presentation(
    snapshot: &MonitorSnapshot,
    clock_ms: Option<i64>,
    pricing: &PricingCatalog,
) -> TrayPresentation {
    let today = home_summary(snapshot, &[], UsagePeriod::Today, clock_ms, pricing);
    let tokens = crate::tray::compact_tokens(today.tracked);
    let cost = crate::tray::compact_cost(&today.cost);
    TrayPresentation {
        tooltip: crate::tray::tooltip(&today.tracked_tokens, &today.cost, &tokens, &cost),
        tokens,
        cost,
        full_tokens: today.tracked_tokens,
        full_cost: today.cost,
    }
}

/// Home's quota bars, projected from retained provider rows.
///
/// A provider that reports nothing produces no bar. The alternative — inventing
/// a 0 % meter — would tell a reader their quota is untouched when it is simply
/// unknown, which is the one thing a quota display must never do.
fn quota_presentation(
    rows: &[crate::limits::LimitsProvider],
    notice: Option<&str>,
    clock_ms: Option<i64>,
) -> QuotaPresentation {
    let now_ms = clock_ms.unwrap_or_else(current_time_ms);
    let rows: Vec<QuotaRow> = rows
        .iter()
        .filter(|row| !row.windows.is_empty() || !row.status.carries_quota())
        .map(|row| {
            // The heading is `provider · account_label · region`, with the plan
            // label standing in when there is no account label. The catalog name
            // is what a reader recognises, so it leads.
            let mut heading = if !row.account_label.is_empty() {
                format!(
                    "{} \u{b7} {}",
                    provider_label(&row.provider),
                    row.account_label
                )
            } else if !row.plan_label.is_empty() {
                format!(
                    "{} \u{b7} {}",
                    provider_label(&row.provider),
                    row.plan_label
                )
            } else {
                provider_label(&row.provider).to_owned()
            };
            if !row.region.is_empty() {
                heading.push_str(&format!(" \u{b7} {}", row.region));
            }
            let windows = row
                .windows
                .iter()
                .map(|window| {
                    let (show_meter, used_percent, amount) = quota_window_text(window);
                    QuotaWindow {
                        label: window
                            .label
                            .clone()
                            .unwrap_or_else(|| window_kind_label(window.kind)),
                        used_percent,
                        amount,
                        reset: reset_text(window, now_ms),
                        show_meter,
                    }
                })
                .collect();
            QuotaRow {
                provider: row.provider.clone(),
                heading,
                windows,
                status: limit_status_label(row.status),
                stale: row.stale,
                attention: row.status.needs_attention(),
            }
        })
        .collect();

    let empty = rows.is_empty();
    let headline = if empty {
        "Provider limits".to_owned()
    } else {
        format!("Provider limits \u{b7} {} tracked", rows.len())
    };
    let fallback = match notice {
        Some(notice) => Some(notice.to_owned()),
        None => Some("No provider limits yet".to_owned()),
    };
    QuotaPresentation {
        headline,
        rows,
        notice: if empty { fallback } else { None },
    }
}

/// One window's meter flag, percentage and side text.
///
/// A meter is drawn only when the provider gave a percentage and the window has
/// a denominator; everything else is words. A balance, an unlimited allowance
/// and a bare spend counter each have no denominator, so a bar there would claim
/// one they never sent.
fn quota_window_text(window: &crate::limits::Window) -> (bool, i32, String) {
    use crate::limits::window::WindowMetric;
    // An unlimited allowance is an explicit answer.
    if window
        .detail
        .as_deref()
        .is_some_and(|detail| detail == "unlimited")
    {
        return (false, 0, "Unlimited".to_owned());
    }
    // A currency balance: "$12.34 left", "\u{a5}50.00 left", "\u{20ac}7.50 left".
    if let Some(currency) = window.currency.as_deref()
        && matches!(
            currency,
            "USD" | "CNY" | "EUR" | "GBP" | "JPY" | "KRW" | "INR"
        )
        && let Some(remaining) = window.remaining
    {
        let symbol = currency_symbol(currency);
        return (
            false,
            0,
            format!("{symbol}{} left", format_plain_amount(remaining)),
        );
    }
    // A credits balance: "500 credits left".
    if window.metric == Some(WindowMetric::Credits)
        && let Some(remaining) = window.remaining
        && window.limit.is_none()
    {
        return (
            false,
            0,
            format!("{} credits left", format_count(remaining)),
        );
    }
    // A cap with a percentage: the meter and "N% used".
    if let Some(percent) = window.used_percent() {
        let rounded = percent.round();
        return (
            window.is_meterable(),
            rounded.clamp(0.0, 100.0) as i32,
            format!("{}% used", rounded as i64),
        );
    }
    // A bare spend counter: "1,234 used" (a count, so no decimals).
    if let Some(used) = window.used {
        return (false, 0, format!("{} used", format_count(used)));
    }
    (false, 0, "Not reported".to_owned())
}

/// The display symbol for a currency code.
fn currency_symbol(currency: &str) -> &'static str {
    match currency {
        "USD" => "$",
        "CNY" => "\u{a5}",
        "EUR" => "\u{20ac}",
        "GBP" => "\u{a3}",
        "JPY" => "\u{a5}",
        "KRW" => "\u{20a9}",
        "INR" => "\u{20b9}",
        _ => "",
    }
}

/// A plain count with thousands separators and no decimals.
fn format_count(value: f64) -> String {
    let whole = value.abs().trunc() as u128;
    let mut digits = whole.to_string();
    for index in (1..digits.len()).rev() {
        if (digits.len() - index).is_multiple_of(3) {
            digits.insert(index, ',');
        }
    }
    if value < 0.0 {
        format!("-{digits}")
    } else {
        digits
    }
}

/// A dollar amount with two decimals and thousands separators.
fn format_plain_amount(value: f64) -> String {
    let negative = value < 0.0;
    let value = value.abs();
    let whole = value.trunc() as u128;
    let cents = ((value - value.trunc()) * 100.0).round() as u128;
    let cents = if cents >= 100 { 100 } else { cents };
    let mut digits = whole.to_string();
    // Insert separators every three digits from the right.
    for index in (1..digits.len()).rev() {
        if (digits.len() - index).is_multiple_of(3) {
            digits.insert(index, ',');
        }
    }
    let sign = if negative { "-" } else { "" };
    format!("{sign}{digits}.{cents:02}")
}

/// A window's cadence, in the same words the rest of the window uses.
fn window_kind_label(kind: crate::limits::WindowKind) -> String {
    match kind {
        crate::limits::WindowKind::Session => "Session".to_owned(),
        crate::limits::WindowKind::Daily => "Daily".to_owned(),
        crate::limits::WindowKind::Weekly => "Weekly".to_owned(),
        crate::limits::WindowKind::Billing => "Billing".to_owned(),
    }
}

/// A provider status in words a reader can act on.
fn limit_status_label(status: crate::limits::LimitStatus) -> String {
    match status {
        crate::limits::LimitStatus::Ok => "OK".to_owned(),
        crate::limits::LimitStatus::Disabled => "Disabled".to_owned(),
        crate::limits::LimitStatus::NotConfigured => "Not configured".to_owned(),
        crate::limits::LimitStatus::Unauthorized => "Sign in again".to_owned(),
        crate::limits::LimitStatus::RateLimited => "Rate limited".to_owned(),
        crate::limits::LimitStatus::SourceRateLimited => "Rate limited (one window)".to_owned(),
        crate::limits::LimitStatus::Timeout => "Timed out".to_owned(),
        crate::limits::LimitStatus::Unavailable => "Unavailable".to_owned(),
        crate::limits::LimitStatus::Error => "Error".to_owned(),
        // Not failures a reader can fix: one needs something this app does not
        // do, the other is a reading nobody has confirmed against a real
        // account. Both say so rather than reading as an outage.
        crate::limits::LimitStatus::Unsupported => "Not supported here".to_owned(),
        crate::limits::LimitStatus::Unverified => "Unverified".to_owned(),
    }
}

/// The reset time, relative where that is useful and absolute when it is not.
///
/// An absent or unparseable reset is empty rather than a guess: a wrong "resets
/// in 3 hours" is worse than no reset line.
fn reset_text(window: &crate::limits::Window, now_ms: i64) -> String {
    use crate::limits::window::BoundaryKind;
    if let Some(description) = &window.reset_description
        && !description.trim().is_empty()
    {
        return format!("Resets {description}");
    }
    let Some(reset_ms) = window.resets_at_ms() else {
        return String::new();
    };
    // The boundary decides the word: a quota that refills "resets", a grant that
    // lapses "expires", a meter that does both "changes".
    let (verb, due) = match window.boundary_kind {
        Some(BoundaryKind::Expiry) => ("Expire", "Expired"),
        Some(BoundaryKind::Mixed) => ("Change", "Changed"),
        _ => ("Reset", "Reset due"),
    };
    let remaining = reset_ms.saturating_sub(now_ms);
    if remaining <= 0 {
        return due.to_owned();
    }
    let minutes = remaining / 60_000;
    if minutes < 60 {
        return format!("{verb}s in {minutes}m");
    }
    let hours = minutes / 60;
    if hours < 48 {
        let rest = minutes % 60;
        return if rest == 0 {
            format!("{verb}s in {hours}h")
        } else {
            format!("{verb}s in {hours}h {rest}m")
        };
    }
    format!("{verb}s in {}d", hours / 24)
}

fn trends_presentation(
    snapshot: &MonitorSnapshot,
    history: &[crate::history::DailyRecord],
    clock_ms: Option<i64>,
) -> TrendsPresentation {
    let now_ms = clock_ms.unwrap_or_else(current_time_ms);
    let Ok(series) = daily_series(&snapshot.canonical, TREND_DAYS, now_ms) else {
        return TrendsPresentation {
            headline: "Trend history unavailable".to_owned(),
            speed: String::new(),
            heatmap_note: "Trend history unavailable".to_owned(),
            ..TrendsPresentation::default()
        };
    };

    // Speed comes from the *persisted* timed counters, which an in-memory series
    // does not carry: the canonical snapshot counts tokens, not durations.
    let speed = speed_from_history(history, &series, now_ms);
    let known_days = series
        .iter()
        .filter(|day| day.state != DayState::Unknown)
        .count();
    let unknown_days = series.len() - known_days;
    // Averages and totals use observed days only: an unknown day is not a zero,
    // so counting it would understate the mean.
    let busiest = series
        .iter()
        .filter(|day| day.state != DayState::Unknown)
        .map(|day| day.total)
        .max()
        .unwrap_or(0);
    let sum = series
        .iter()
        .filter(|day| day.state != DayState::Unknown)
        .fold(0_u128, |sum, day| sum.saturating_add(day.total));

    let rows = series
        .iter()
        .map(|day| TrendRow {
            label: day.day.format("%Y-%m-%d").to_string(),
            total: match day.state {
                DayState::Unknown => "unknown".to_owned(),
                _ => format_number(day.total),
            },
            permille: match day.state {
                DayState::Unknown => 0,
                _ => fraction_permille(day.total, busiest),
            },
        })
        .collect();

    let months = monthly_rollups(&series)
        .into_iter()
        .map(|month| MonthRow {
            month: month.month.clone(),
            total: format_number(month.total),
            permille: fraction_permille(month.total, busiest * 31),
            partial: !month.is_complete(),
        })
        .collect();

    let headline = format!(
        "Daily tracked tokens · last {} days · {} total{}",
        TREND_DAYS,
        format_number(sum),
        if unknown_days == 0 {
            String::new()
        } else {
            format!(" · {unknown_days} days unknown")
        }
    );
    TrendsPresentation {
        headline,
        speed,
        rows,
        months,
        heatmap: heatmap(&series, busiest),
        heatmap_note: "Unknown days are drawn distinctly and excluded from totals".to_owned(),
        known_days,
        unknown_days,
    }
}

/// Generation speed over the visible window.
///
/// The counters are summed across every known day and divided once, so the rate is
/// duration-weighted — a long slow day is not outvoted by a short fast one. No
/// duration is apportioned by tokens anywhere in this path; a day without timed
/// counters simply contributes nothing, and a window with none says so instead of
/// claiming zero.
fn speed_from_history(
    history: &[crate::history::DailyRecord],
    series: &[crate::analytics::DailyUsage],
    now_ms: i64,
) -> String {
    let Some(last) = series.last() else {
        return String::new();
    };
    let _ = now_ms;
    let today = last.day;
    let Ok(days) = crate::history::daily::pack(history, today, TREND_DAYS) else {
        return String::new();
    };
    let speed = crate::history::daily::Speed::from_days(&days);
    match speed.output_per_second {
        // A unit, not prose: "tok/s" is the same word in every locale.
        Some(rate) => format!(
            "Generation speed · {} tok/s · {} timed minutes",
            format_number(u128::from(rate.round().max(0.0) as u64)),
            format_number(u128::from(speed.timed.duration_ms / 60_000))
        ),
        None => "Generation speed · no timed output in this window".to_owned(),
    }
}

/// A 7 × 53 heatmap, oldest week first.
///
/// Columns are weeks so the grid reads like a calendar. A day outside the series
/// is `Unknown`, which the UI draws differently from `Empty` — the whole point of
/// tracking the state.
fn heatmap(series: &[crate::analytics::DailyUsage], busiest: u128) -> Vec<HeatmapRow> {
    const WEEKDAYS: [&str; 7] = ["Mon", "Tue", "Wed", "Thu", "Fri", "Sat", "Sun"];
    let mut rows: Vec<HeatmapRow> = WEEKDAYS
        .iter()
        .map(|weekday| HeatmapRow {
            weekday: (*weekday).to_owned(),
            cells: Vec::new(),
        })
        .collect();
    let Some(first) = series.first() else {
        return rows;
    };
    // Offset the first cell so each column is a real calendar week.
    let leading = first.day.weekday().num_days_from_monday() as usize;
    for row in rows.iter_mut().take(leading) {
        push_cell(row, None, busiest);
    }
    for day in series {
        let weekday = day.day.weekday().num_days_from_monday() as usize;
        push_cell(&mut rows[weekday], Some(day), busiest);
    }
    // Pad every row to a whole number of weeks so the grid is rectangular.
    let widest = rows.iter().map(|row| row.cells.len()).max().unwrap_or(0);
    for row in &mut rows {
        while row.cells.len() < widest {
            push_cell(row, None, busiest);
        }
    }
    rows
}

/// Append one cell. `None` means the day is outside the series at all, which is
/// still `Unknown` rather than empty.
fn push_cell(row: &mut HeatmapRow, day: Option<&crate::analytics::DailyUsage>, busiest: u128) {
    let cell = match day {
        None => HeatmapCell {
            date: String::new(),
            level: HeatCell::Unknown,
            tooltip: "No data for this day".to_owned(),
        },
        Some(day) => {
            let date = day.day.format("%Y-%m-%d").to_string();
            match day.state {
                DayState::Unknown => HeatmapCell {
                    date,
                    level: HeatCell::Unknown,
                    tooltip: "unknown".to_owned(),
                },
                _ => HeatmapCell {
                    date: date.clone(),
                    level: heat_level(day.total, busiest),
                    tooltip: format!("{date} · {} tokens", format_number(day.total)),
                },
            }
        }
    };
    row.cells.push(cell);
}

/// Intensity for a known day. Zero is its own level so it never reads as unknown.
fn heat_level(total: u128, busiest: u128) -> HeatCell {
    if total == 0 || busiest == 0 {
        return HeatCell::Empty;
    }
    match fraction_permille(total, busiest) {
        permille if permille >= 750 => HeatCell::Level4,
        permille if permille >= 500 => HeatCell::Level3,
        permille if permille >= 250 => HeatCell::Level2,
        _ => HeatCell::Level1,
    }
}

fn models_presentation(
    snapshot: &MonitorSnapshot,
    period: UsagePeriod,
    clock_ms: Option<i64>,
    pricing: &PricingCatalog,
) -> ModelsPresentation {
    let now_ms = clock_ms.unwrap_or_else(current_time_ms);
    let Ok(rows) = model_breakdown(&snapshot.canonical, period, now_ms, pricing) else {
        return ModelsPresentation {
            headline: "Model breakdown unavailable".to_owned(),
            rows: Vec::new(),
        };
    };
    let total = rows
        .iter()
        .fold(0_u128, |sum, row| sum.saturating_add(row.total));
    ModelsPresentation {
        headline: format!(
            "Model share · {} · {} tracked tokens",
            period.label(),
            format_number(total)
        ),
        rows: rows
            .iter()
            .map(|row| ModelRow {
                label: format!("{} · {}", row.client, row.model),
                total: format_number(row.total),
                cost: row.cost.format(),
                permille: fraction_permille(row.total, total),
            })
            .collect(),
    }
}

fn session_detail(
    snapshot: &MonitorSnapshot,
    selected: Option<&SessionIdentity>,
    pricing: &PricingCatalog,
) -> Option<SessionDetail> {
    let selected = selected?;
    let rows = snapshot
        .canonical
        .session_models
        .iter()
        .filter(|row| row.key.client == selected.client && row.key.session == selected.session)
        .collect::<Vec<_>>();
    if rows.is_empty() {
        return None;
    }
    let mut rows = rows;
    rows.sort_by(|left, right| {
        tracked_total(right.tokens)
            .cmp(&tracked_total(left.tokens))
            .then_with(|| left.model.cmp(&right.model))
    });
    let mut tokens = TokenCounts::default();
    let mut first_seen = i64::MAX;
    let mut last_seen = i64::MIN;
    for row in &rows {
        tokens = tokens.checked_add(row.tokens).ok()?;
        first_seen = first_seen.min(row.first_seen_ms);
        last_seen = last_seen.max(row.last_seen_ms);
    }
    let tracked = tracked_total(tokens);
    Some(SessionDetail {
        heading: format!("{} · {}", selected.client, selected.session),
        selected_model: selected.model.clone(),
        tracked: format_number(tracked),
        input: format_number(u128::from(tokens.input)),
        output: format_number(u128::from(tokens.output)),
        cache: format_number(u128::from(tokens.cache_read) + u128::from(tokens.cache_write)),
        reasoning: format_number(u128::from(tokens.reasoning)),
        first_seen: format_timestamp(first_seen),
        last_seen: format_timestamp(last_seen),
        models: rows
            .iter()
            .map(|row| {
                let total = tracked_total(row.tokens);
                ModelRow {
                    label: row.model.clone(),
                    total: format_number(total),
                    cost: estimate(
                        pricing.resolve(Some(row.key.client.as_str()), &row.model),
                        row.tokens,
                        row.cache_write_1h,
                        None,
                    )
                    .format(),
                    permille: fraction_permille(total, tracked),
                }
            })
            .collect(),
    })
}

fn tracked_total(tokens: TokenCounts) -> u128 {
    u128::from(tokens.input)
        + u128::from(tokens.output)
        + u128::from(tokens.cache_read)
        + u128::from(tokens.cache_write)
        + u128::from(tokens.reasoning)
}

fn fraction_permille(value: u128, total: u128) -> i32 {
    if total == 0 {
        return 0;
    }
    i32::try_from(value.saturating_mul(1_000) / total).unwrap_or(1_000)
}

fn format_number(value: u128) -> String {
    let digits = value.to_string();
    let mut formatted = String::with_capacity(digits.len() + digits.len() / 3);
    for (index, character) in digits.chars().enumerate() {
        if index > 0 && (digits.len() - index).is_multiple_of(3) {
            formatted.push(',');
        }
        formatted.push(character);
    }
    formatted
}

fn format_timestamp(timestamp_ms: i64) -> String {
    DateTime::from_timestamp_millis(timestamp_ms).map_or_else(
        || "Unavailable".to_owned(),
        |timestamp| timestamp.format("%Y-%m-%d %H:%M UTC").to_string(),
    )
}

fn source_format(format: SourceFormat) -> &'static str {
    match format {
        SourceFormat::ClaudeCli => "Claude CLI",
        SourceFormat::AmpJson => "Amp",
        SourceFormat::CodebuffJson => "Codebuff",
        SourceFormat::FreebuffJson => "Freebuff",
        SourceFormat::RooCodeJson => "Roo Code",
        SourceFormat::ClineTaskJson => "Cline",
        SourceFormat::KiloTaskJson => "Kilo Code",
        SourceFormat::CopilotChatSessionJsonl => "Copilot Chat",
        SourceFormat::CopilotCliJsonl => "Copilot CLI",
        SourceFormat::KiroSqlite => "Kiro",
        SourceFormat::DroidJson => "Droid",
        SourceFormat::KimiJsonl => "Kimi CLI",
        SourceFormat::CommandCodeJsonl => "Command Code",
        SourceFormat::GrokJsonl => "Grok Build",
        SourceFormat::ClineJson => "Cline",
        SourceFormat::CopilotJsonl => "GitHub Copilot",
        SourceFormat::CodexCli => "Codex CLI",
        SourceFormat::CursorCacheJson => "Cursor",
        SourceFormat::GeminiTranscript => "Gemini CLI",
        SourceFormat::GooseSqlite => "Goose",
        SourceFormat::HermesSqlite => "Hermes Agent",
        SourceFormat::KiloSqlite => "Kilo",
        SourceFormat::SessionArchiveSqlite => "Session archive",
        SourceFormat::CodexLocalUsageSqlite => "Codex local usage",
        SourceFormat::OpenCodeSqlite => "OpenCode",
        SourceFormat::CodeBuddyJsonl => "CodeBuddy",
        SourceFormat::WorkBuddyJsonl | SourceFormat::WorkBuddySqlite => "WorkBuddy",
        SourceFormat::PiJsonl => "Pi",
        SourceFormat::OmpJsonl => "Oh My Pi",
        SourceFormat::SenpiJsonl => "OmO Native",
        SourceFormat::KimchiJsonl => "Kimchi Coding",
        SourceFormat::MuxJson => "Mux",
        SourceFormat::JunieJsonl => "Junie",
        SourceFormat::AugmentJson => "Augment Code",
        SourceFormat::GjcJsonl => "gajae-code",
        SourceFormat::OpenCodeReviewJsonl => "OpenCodeReview",
        SourceFormat::TraeJson => "Trae",
        SourceFormat::AntigravityJsonl | SourceFormat::AntigravitySqlite => "Antigravity",
        SourceFormat::QwenJsonl => "Qwen",
        SourceFormat::ReasonixJsonl => "Reasonix",
        SourceFormat::MuseJsonl => "Muse Code",
        SourceFormat::McodeJsonl => "MiniMax Code",
        SourceFormat::MimoSqlite => "Xiaomi MiMo",
        SourceFormat::ZcodeJsonl | SourceFormat::ZcodeSqlite => "ZCode",
        SourceFormat::KiroJson => "Kiro",
        SourceFormat::PromaJsonl => "Proma",
        SourceFormat::CatpawSqlite => "CatPaw",
        SourceFormat::BbSqlite => "BB",
        SourceFormat::CherrystudioSqlite => "Cherry Studio",
        SourceFormat::UnslothSqlite => "Unsloth",
        SourceFormat::DevinSqlite => "Devin",
        SourceFormat::FxUsageJson => "fx",
        SourceFormat::VibeJson => "Mistral Vibe",
        SourceFormat::PrimeAgentJsonl => "Prime Agent",
        SourceFormat::JcodeJson => "Jcode",
        SourceFormat::QoderJsonl => "Qoder",
        SourceFormat::QodercnJsonl | SourceFormat::QodercnSqlite => "Qoder CN",
        SourceFormat::DshJsonl => "DeepSeek Harness",
        SourceFormat::LmstudioLog => "LM Studio",
        SourceFormat::OpenClawJsonl | SourceFormat::OpenClawSqlite => "OpenClaw",
        SourceFormat::ZedSqlite => "Zed",
    }
}

fn status_label(status: SourceHealthStatus) -> &'static str {
    match status {
        SourceHealthStatus::Pending => "Waiting",
        SourceHealthStatus::Healthy => "Healthy",
        SourceHealthStatus::Retained => "Retained after error",
        SourceHealthStatus::ReadFailed => "Read failed",
        SourceHealthStatus::DecodingFailed => "Decoding failed",
        SourceHealthStatus::SourceBusy => "Source busy",
        SourceHealthStatus::Unsupported => "Unsupported",
        SourceHealthStatus::CapacityExceeded => "Capacity exceeded",
        SourceHealthStatus::CanonicalizationFailed => "Canonicalization failed",
        SourceHealthStatus::PersistenceDelayed => "Persistence delayed",
    }
}
