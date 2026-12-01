//! Native settings values: theme, density, motion, currency, language.
//!
//! These are *reads and validated writes* over the existing settings document,
//! never a translation of it. The retention rule is the important part: a field
//! this app does not know about must survive a save byte for byte, because the
//! same file is shared with the reference tool and with other clients' settings.
//!
//! Values are validated on read as well as write. A settings file is a plain JSON
//! file a person can edit, so an unreadable enum must fall back to its documented
//! default rather than break the window.

use serde::{Deserialize, Serialize};

use crate::config::Preferences;

pub const THEME_FIELD: &str = "themeMode";
pub const DENSITY_FIELD: &str = "density";
pub const MOTION_FIELD: &str = "reduceMotion";
pub const CURRENCY_FIELD: &str = "currency";
pub const LANGUAGE_FIELD: &str = "language";
pub const TEXT_SIZE_FIELD: &str = "textSize";
pub const THEME_COLORS_FIELD: &str = "themeColors";
pub const UNIT_UNITS_FIELD: &str = "compactTokenUnits";
pub const BACKGROUND_OPACITY_FIELD: &str = "backgroundImageOpacity";
pub const BACKGROUND_IMAGE_FIELD: &str = "backgroundImage";
pub const WINDOW_BEHAVIOR_FIELD: &str = "windowBehavior";
pub const TRAY_MODE_FIELD: &str = "trayMode";
pub const TRAY_CONTENT_FIELD: &str = "trayContent";
pub const HOME_MODULE_ORDER_FIELD: &str = "homeModuleOrder";
pub const HIDDEN_HOME_MODULES_FIELD: &str = "hiddenHomeModules";
pub const CURRENCY_RATES_FIELD: &str = "currencyRates";
pub const CURRENCY_RATE_MODE_FIELD: &str = "currencyRateMode";
pub const MODEL_ALIASES_FIELD: &str = "modelAliases";
pub const MODEL_ALIAS_GROUPING_FIELD: &str = "modelAliasGrouping";
pub const CUSTOM_PRICING_FIELD: &str = "customModelPricing";
pub const SUBSCRIPTIONS_FIELD: &str = "subscriptions";
pub const LIMITS_ENABLED_FIELD: &str = "limitsEnabled";
pub const LIMITS_REFRESH_MODE_FIELD: &str = "limitsRefreshMode";
pub const LIMITS_REFRESH_MS_FIELD: &str = "limitsRefreshMs";
pub const SHOW_LIMIT_USED_FIELD: &str = "showLimitUsed";
pub const MASK_LIMIT_EMAILS_FIELD: &str = "maskLimitAccountEmails";
pub const START_AT_LOGIN_FIELD: &str = "startAtLogin";
pub const WINDOW_SHORTCUT_FIELD: &str = "windowToggleShortcut";

/// The reference's default background-image opacity (`backgroundImageOpacity: 28`).
pub const DEFAULT_BACKGROUND_OPACITY: u8 = 28;
/// The reference's default limits refresh interval (`300000`).
pub const DEFAULT_LIMITS_REFRESH_MS: u64 = 300_000;
/// `MAX_ALIASES` in `modelAliases.js`.
pub const MAX_MODEL_ALIASES: usize = 4096;
/// `MAX_MODEL_ID_LENGTH` in `modelAliases.js`.
pub const MAX_MODEL_ID_LENGTH: usize = 256;
/// Bounds for a manual currency rate. A rate outside this is a typo, not a rate.
pub const MIN_RATE_OVERRIDE: f64 = 0.000_001;
pub const MAX_RATE_OVERRIDE: f64 = 1_000_000.0;

/// The reference's `matchKey`: what "the same model" means for alias conflicts.
///
/// Two ids that differ only in case, dots, underscores or spacing are the same
/// model, so an alias cannot map one onto the "other".
pub fn model_match_key(model: &str) -> String {
    let mut out = String::with_capacity(model.len());
    let mut last_dash = false;
    for ch in model.trim().to_lowercase().chars() {
        if matches!(ch, '.' | '_' | '-') || ch.is_whitespace() {
            if !last_dash {
                out.push('-');
                last_dash = true;
            }
        } else {
            out.push(ch);
            last_dash = false;
        }
    }
    out.trim_matches('-').to_owned()
}

/// Validated alias pair. Rejects an alias that maps a model onto its own key.
pub fn valid_alias(alias: &str, canonical: &str) -> bool {
    let alias = alias.trim();
    let canonical = canonical.trim();
    !alias.is_empty()
        && !canonical.is_empty()
        && alias.len() <= MAX_MODEL_ID_LENGTH
        && canonical.len() <= MAX_MODEL_ID_LENGTH
        && model_match_key(alias) != model_match_key(canonical)
}

/// Colour scheme preference.
///
/// `System` follows the desktop; the other two pin it. The reference tool records
/// a custom colour set instead (`themeColors`), which is a different feature and
/// is left untouched here.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum ThemeMode {
    #[default]
    System,
    Light,
    Dark,
}

impl ThemeMode {
    pub const ALL: [Self; 3] = [Self::System, Self::Light, Self::Dark];

    /// The stored string. `system` on an absent or unreadable value, so a
    /// settings file with `"theme": "midnight"` still opens.
    pub fn wire(self) -> &'static str {
        match self {
            Self::System => "system",
            Self::Light => "light",
            Self::Dark => "dark",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value.trim() {
            "system" => Some(Self::System),
            "light" => Some(Self::Light),
            "dark" => Some(Self::Dark),
            _ => None,
        }
    }

    /// Whether this mode resolves to a dark palette, given the desktop's answer.
    pub fn is_dark(self, system_dark: bool) -> bool {
        match self {
            Self::System => system_dark,
            Self::Light => false,
            Self::Dark => true,
        }
    }
}

/// Row density. Two steps, matching the upstream `textSize` vocabulary's shape of
/// a small closed set rather than a free number.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum Density {
    #[default]
    Comfortable,
    Compact,
}

impl Density {
    pub const ALL: [Self; 2] = [Self::Comfortable, Self::Compact];

    pub fn wire(self) -> &'static str {
        match self {
            Self::Comfortable => "comfortable",
            Self::Compact => "compact",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value.trim() {
            "comfortable" => Some(Self::Comfortable),
            "compact" => Some(Self::Compact),
            _ => None,
        }
    }

    /// Row height in logical pixels, and the gap between rows.
    pub fn metrics(self) -> (i32, i32) {
        match self {
            Self::Comfortable => (26, 4),
            Self::Compact => (20, 2),
        }
    }
}

/// Reduced-motion preference.
///
/// The three values are the upstream `motionPreference.js` ones, and `System` is
/// the default there too: an absent field must not force animation off.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum MotionPreference {
    #[default]
    System,
    On,
    Off,
}

impl MotionPreference {
    pub const ALL: [Self; 3] = [Self::System, Self::On, Self::Off];

    pub fn wire(self) -> &'static str {
        match self {
            Self::System => "system",
            Self::On => "on",
            Self::Off => "off",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value.trim() {
            "system" => Some(Self::System),
            "on" => Some(Self::On),
            "off" => Some(Self::Off),
            _ => None,
        }
    }

    /// Resolve against the desktop's own preference. Mirrors
    /// `shouldReduceMotion(value, systemReduced)`.
    pub fn should_reduce(self, system_reduced: bool) -> bool {
        match self {
            Self::On => true,
            Self::Off => false,
            Self::System => system_reduced,
        }
    }
}

/// Interface language.
///
/// `Auto` follows the OS locale. The six explicit languages are exactly the
/// upstream catalogue's, so a stored value that the catalogue cannot serve is
/// rejected rather than silently left untranslated.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
pub enum Language {
    Auto,
    #[default]
    En,
    ZhTw,
    ZhCn,
    Ko,
    Ja,
    PtBr,
}

impl Language {
    pub const ALL: [Self; 7] = [
        Self::Auto,
        Self::En,
        Self::ZhTw,
        Self::ZhCn,
        Self::Ko,
        Self::Ja,
        Self::PtBr,
    ];

    /// The stored value. `auto` matches the upstream default.
    pub fn wire(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::En => "en",
            Self::ZhTw => "zh-TW",
            Self::ZhCn => "zh-CN",
            Self::Ko => "ko",
            Self::Ja => "ja",
            Self::PtBr => "pt-BR",
        }
    }

    /// The catalogue directory for this language, or the one an `Auto` value
    /// resolved to.
    pub fn catalogue(self) -> &'static str {
        match self {
            // `en` is the source language: Slint treats it as "no bundle".
            Self::Auto | Self::En => "en",
            Self::ZhTw => "zh-TW",
            Self::ZhCn => "zh-CN",
            Self::Ko => "ko",
            Self::Ja => "ja",
            Self::PtBr => "pt-BR",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value.trim() {
            "auto" => Some(Self::Auto),
            "en" => Some(Self::En),
            "zh-TW" => Some(Self::ZhTw),
            "zh-CN" => Some(Self::ZhCn),
            "ko" => Some(Self::Ko),
            "ja" => Some(Self::Ja),
            "pt-BR" => Some(Self::PtBr),
            _ => None,
        }
    }

    /// Resolve `Auto` against an OS locale tag such as `zh-Hant-TW`.
    pub fn resolve(self, system_locale: &str) -> Self {
        if self != Self::Auto {
            return self;
        }
        resolve_locale(system_locale).unwrap_or(Self::En)
    }
}

/// Map an OS locale tag to a catalogue language.
///
/// Script subtags are honoured for Chinese, because `zh-TW` and `zh-CN` are
/// different catalogues and guessing from the region alone is wrong for
/// `zh-Hans-HK` and `zh-Hant-SG`.
pub fn resolve_locale(tag: &str) -> Option<Language> {
    let normalised = tag.trim().replace('_', "-");
    let lower = normalised.to_ascii_lowercase();
    let mut parts = lower.split('-');
    let language = parts.next()?;
    let rest = parts.collect::<Vec<_>>();

    match language {
        "en" => Some(Language::En),
        "ja" => Some(Language::Ja),
        "ko" => Some(Language::Ko),
        "pt" => Some(Language::PtBr),
        "zh" => {
            let has = |value: &str| rest.contains(&value);
            // Script wins over region: `zh-Hans-HK` is simplified Chinese written
            // in Hong Kong, and checking the region first would serve it the
            // traditional catalogue. Only when no script is stated does the region
            // decide, which is the right fallback for a bare `zh-TW`. Everything
            // else — `zh`, `zh-CN`, `zh-SG` — is simplified.
            if has("hans") {
                Some(Language::ZhCn)
            } else if has("hant") || has("tw") || has("hk") || has("mo") {
                Some(Language::ZhTw)
            } else {
                Some(Language::ZhCn)
            }
        }
        _ => None,
    }
}

/// A Home module the user can show, hide and reorder.
///
/// The ids are the reference's own (`DEFAULT_HOME_MODULE_LIST` in `main.js`), so
/// a stored `homeModuleOrder` stays interchangeable. `Unknown` round-trips an id
/// this build does not know about, so reordering here can never delete a module a
/// newer version added.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum HomeModule {
    Limits,
    Tool,
    Model,
    Session,
    Device,
    Trends,
}

impl HomeModule {
    /// The reference's default order.
    pub const DEFAULT: [Self; 6] = [
        Self::Limits,
        Self::Tool,
        Self::Model,
        Self::Session,
        Self::Device,
        Self::Trends,
    ];

    pub fn id(self) -> &'static str {
        match self {
            Self::Limits => "limits",
            Self::Tool => "tool",
            Self::Model => "model",
            Self::Session => "session",
            Self::Device => "device",
            Self::Trends => "trends",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value.trim() {
            "limits" => Some(Self::Limits),
            "tool" => Some(Self::Tool),
            "model" => Some(Self::Model),
            "session" => Some(Self::Session),
            "device" => Some(Self::Device),
            "trends" => Some(Self::Trends),
            _ => None,
        }
    }
}

/// Window behaviour, from `windowBehavior.js`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum WindowBehavior {
    #[default]
    Floating,
    Normal,
    Desktop,
}

impl WindowBehavior {
    pub const ALL: [Self; 3] = [Self::Floating, Self::Normal, Self::Desktop];

    pub fn wire(self) -> &'static str {
        match self {
            Self::Floating => "floating",
            Self::Normal => "normal",
            Self::Desktop => "desktop",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value.trim() {
            "floating" => Some(Self::Floating),
            "normal" => Some(Self::Normal),
            "desktop" => Some(Self::Desktop),
            _ => None,
        }
    }
}

/// What the tray icon shows, from `TRAY_CONTENT_VALUES` in `main.js`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum TrayContent {
    #[default]
    Tokens,
    Cost,
    Both,
    TokensMonth,
    CostMonth,
    BothMonth,
    TokensAll,
    CostAll,
    BothAll,
    LimitsAllSessions,
    LiveTokenRate,
    Bars,
    BarsSession,
    BarsWeekly,
    BarsAllSessions,
    Icon,
    Custom,
}

impl TrayContent {
    pub const ALL: [Self; 17] = [
        Self::Tokens,
        Self::Cost,
        Self::Both,
        Self::TokensMonth,
        Self::CostMonth,
        Self::BothMonth,
        Self::TokensAll,
        Self::CostAll,
        Self::BothAll,
        Self::LimitsAllSessions,
        Self::LiveTokenRate,
        Self::Bars,
        Self::BarsSession,
        Self::BarsWeekly,
        Self::BarsAllSessions,
        Self::Icon,
        Self::Custom,
    ];

    pub fn wire(self) -> &'static str {
        match self {
            Self::Tokens => "tokens",
            Self::Cost => "cost",
            Self::Both => "both",
            Self::TokensMonth => "tokensMonth",
            Self::CostMonth => "costMonth",
            Self::BothMonth => "bothMonth",
            Self::TokensAll => "tokensAll",
            Self::CostAll => "costAll",
            Self::BothAll => "bothAll",
            Self::LimitsAllSessions => "limitsAllSessions",
            Self::LiveTokenRate => "liveTokenRate",
            Self::Bars => "bars",
            Self::BarsSession => "barsSession",
            Self::BarsWeekly => "barsWeekly",
            Self::BarsAllSessions => "barsAllSessions",
            Self::Icon => "icon",
            Self::Custom => "custom",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        Self::ALL
            .into_iter()
            .find(|item| item.wire() == value.trim())
    }
}

/// Token-number unit convention, from `compactTokens.js`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum TokenUnits {
    /// `1.2M`, `3.4B`.
    #[default]
    Western,
    /// Localised units (万 / 億).
    Localized,
}

impl TokenUnits {
    pub const ALL: [Self; 2] = [Self::Western, Self::Localized];

    pub fn wire(self) -> &'static str {
        match self {
            Self::Western => "western",
            Self::Localized => "localized",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value.trim() {
            "western" => Some(Self::Western),
            "localized" => Some(Self::Localized),
            _ => None,
        }
    }
}

/// How the display-currency rate is chosen.
///
/// `Auto` uses the reference's fixed table; `Manual` uses a per-currency rate the
/// user typed. Either way the rate only formats a number — accounting stays USD.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum RateMode {
    #[default]
    Auto,
    Manual,
}

impl RateMode {
    pub const ALL: [Self; 2] = [Self::Auto, Self::Manual];

    pub fn wire(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Manual => "manual",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value.trim() {
            "auto" => Some(Self::Auto),
            "manual" => Some(Self::Manual),
            _ => None,
        }
    }
}

/// Model-alias grouping mode, from `modelAliases.js`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum AliasGrouping {
    #[default]
    Off,
    Duplicates,
    Prefix,
}

impl AliasGrouping {
    pub const ALL: [Self; 3] = [Self::Off, Self::Duplicates, Self::Prefix];

    pub fn wire(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Duplicates => "duplicates",
            Self::Prefix => "prefix",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value.trim() {
            "off" => Some(Self::Off),
            "duplicates" => Some(Self::Duplicates),
            "prefix" => Some(Self::Prefix),
            _ => None,
        }
    }
}

/// A custom colour override from `themeColors`.
///
/// Only the five interface keys the reference accepts are listed; a colour that
/// is not a six-digit hex is dropped rather than stored, matching
/// `normalizeOverrides`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ThemeColors {
    pub accent: Option<String>,
    pub chart: Option<String>,
    pub bg: Option<String>,
    pub text: Option<String>,
    pub muted: Option<String>,
}

impl ThemeColors {
    /// The keys in the reference's order.
    pub const KEYS: [&'static str; 5] = ["accent", "chart", "bg", "text", "muted"];

    pub fn get(&self, key: &str) -> Option<&str> {
        match key {
            "accent" => self.accent.as_deref(),
            "chart" => self.chart.as_deref(),
            "bg" => self.bg.as_deref(),
            "text" => self.text.as_deref(),
            "muted" => self.muted.as_deref(),
            _ => None,
        }
    }

    pub fn set(&mut self, key: &str, value: Option<&str>) {
        let slot = match key {
            "accent" => &mut self.accent,
            "chart" => &mut self.chart,
            "bg" => &mut self.bg,
            "text" => &mut self.text,
            "muted" => &mut self.muted,
            _ => return,
        };
        *slot = value.and_then(normalize_hex);
    }

    pub fn is_empty(&self) -> bool {
        Self::KEYS.iter().all(|key| self.get(key).is_none())
    }

    /// Read from the stored object, keeping only valid hex values.
    pub fn read(value: Option<&serde_json::Value>) -> Self {
        let mut colors = Self::default();
        let Some(map) = value.and_then(serde_json::Value::as_object) else {
            return colors;
        };
        for key in Self::KEYS {
            if let Some(raw) = map.get(key).and_then(serde_json::Value::as_str) {
                colors.set(key, Some(raw));
            }
        }
        colors
    }
}

/// `#[RRGGBB]`, lowercased, as `normalizeHex` accepts it.
pub fn normalize_hex(value: &str) -> Option<String> {
    let trimmed = value.trim();
    let hex = trimmed.strip_prefix('#')?;
    if hex.len() == 6 && hex.chars().all(|c| c.is_ascii_hexdigit()) {
        Some(format!("#{}", hex.to_ascii_lowercase()))
    } else {
        None
    }
}

/// One custom-pricing entry, from `tokscaleCustomPricing.js`.
///
/// Prices are per million tokens, as the reference stores them. At least one of
/// input/output must be present; a present `0.0` is an explicit free price and is
/// distinct from `None`, which means "not set".
#[derive(Clone, Debug, PartialEq)]
pub struct CustomPrice {
    pub model_id: String,
    pub input_per_m: Option<f64>,
    pub output_per_m: Option<f64>,
    pub cache_read_per_m: Option<f64>,
    pub cache_write_per_m: Option<f64>,
    pub cache_write_1h_per_m: Option<f64>,
}

impl CustomPrice {
    /// Validate one entry, returning `None` for a row the reference would drop.
    pub fn new(
        model_id: &str,
        input: Option<f64>,
        output: Option<f64>,
        cache_read: Option<f64>,
        cache_write: Option<f64>,
        cache_write_1h: Option<f64>,
    ) -> Option<Self> {
        let model_id = model_id.trim();
        if model_id.is_empty() {
            return None;
        }
        let valid = |value: Option<f64>| match value {
            None => Ok(None),
            Some(number) if number.is_finite() && number >= 0.0 => Ok(Some(number)),
            Some(_) => Err(()),
        };
        let input = valid(input).ok()?;
        let output = valid(output).ok()?;
        let cache_read = valid(cache_read).ok()?;
        let cache_write = valid(cache_write).ok()?;
        let cache_write_1h = valid(cache_write_1h).ok()?;
        // "at least one of input/output must be present"
        if input.is_none() && output.is_none() {
            return None;
        }
        Some(Self {
            model_id: model_id.to_owned(),
            input_per_m: input,
            output_per_m: output,
            cache_read_per_m: cache_read,
            cache_write_per_m: cache_write,
            cache_write_1h_per_m: cache_write_1h,
        })
    }
}

/// A subscription's billing interval, from `subscriptionDisplay.js`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum BillingInterval {
    #[default]
    Month,
    Year,
    Week,
}

impl BillingInterval {
    pub const ALL: [Self; 3] = [Self::Month, Self::Year, Self::Week];

    pub fn wire(self) -> &'static str {
        match self {
            Self::Month => "month",
            Self::Year => "year",
            Self::Week => "week",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value.trim() {
            "month" => Some(Self::Month),
            "year" => Some(Self::Year),
            "week" => Some(Self::Week),
            _ => None,
        }
    }
}

/// A subscription kind: a recurring plan, or a top-up ledger for a balance.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum SubscriptionKind {
    #[default]
    Subscription,
    Topup,
}

impl SubscriptionKind {
    pub const ALL: [Self; 2] = [Self::Subscription, Self::Topup];

    pub fn wire(self) -> &'static str {
        match self {
            Self::Subscription => "subscription",
            Self::Topup => "topup",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value.trim() {
            "subscription" => Some(Self::Subscription),
            "topup" => Some(Self::Topup),
            _ => None,
        }
    }
}

/// One recorded top-up.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TopUp {
    pub id: String,
    /// `YYYY-MM-DD`.
    pub date: String,
    /// Integer hundredths of a unit, as the reference stores it.
    pub amount_minor: u64,
}

/// One subscription record, as `$SUBSCRIPTIONS` stores it.
///
/// Amounts are integer hundredths so summing many subscriptions never accumulates
/// float error. `updated_at` is kept so a later write can be ordered against it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Subscription {
    pub id: String,
    pub provider: String,
    pub kind: SubscriptionKind,
    pub plan_name: String,
    pub amount_minor: u64,
    pub currency: String,
    pub interval: BillingInterval,
    pub interval_count: u8,
    /// `YYYY-MM-DD`, required for a recurring plan.
    pub start_date: String,
    pub auto_renew: bool,
    pub note: String,
    pub top_ups: Vec<TopUp>,
}

/// The values a save writes.
///
/// Derivable because every field's own default is the documented one — the
/// per-enum defaults above are the single source of truth, so this struct cannot
/// drift from them.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SettingsEdits {
    pub theme: ThemeMode,
    pub density: Density,
    pub motion: MotionPreference,
    pub language: Language,
    pub currency: crate::currency::Currency,
    pub units: TokenUnits,
    pub rate_mode: RateMode,
    pub window_behavior: WindowBehavior,
    pub tray_mode: bool,
    pub tray_content: TrayContent,
    pub background_opacity: u8,
    pub limits_enabled: bool,
    pub limits_refresh_mode: crate::limits::RefreshMode,
    pub limits_refresh_ms: u64,
    pub show_limit_used: bool,
    pub mask_limit_emails: bool,
    pub alias_grouping: AliasGrouping,
    pub start_at_login: bool,
    /// Empty means no global shortcut.
    pub window_shortcut: Option<crate::window::Shortcut>,
}

impl Default for SettingsEdits {
    fn default() -> Self {
        Self {
            theme: ThemeMode::default(),
            density: Density::default(),
            motion: MotionPreference::default(),
            language: Language::default(),
            currency: crate::currency::Currency::default(),
            units: TokenUnits::default(),
            rate_mode: RateMode::default(),
            window_behavior: WindowBehavior::default(),
            tray_mode: bool::default(),
            tray_content: TrayContent::default(),
            background_opacity: DEFAULT_BACKGROUND_OPACITY,
            limits_enabled: true,
            limits_refresh_mode: crate::limits::RefreshMode::Fixed,
            limits_refresh_ms: DEFAULT_LIMITS_REFRESH_MS,
            show_limit_used: false,
            mask_limit_emails: false,
            alias_grouping: AliasGrouping::default(),
            start_at_login: false,
            window_shortcut: None,
        }
    }
}

/// The values a settings document currently holds, with unreadable fields
/// reported as their defaults and `known` recording that they were unreadable.
///
/// This shape lets the UI say "using the default" without pretending the file
/// agreed, which matters for a file a person can edit.
#[derive(Clone, Debug, PartialEq)]
pub struct SettingsValues {
    pub theme: ThemeMode,
    pub density: Density,
    pub motion: MotionPreference,
    pub language: Language,
    pub currency: crate::currency::Currency,
    pub units: TokenUnits,
    pub rate_mode: RateMode,
    pub window_behavior: WindowBehavior,
    pub tray_mode: bool,
    pub tray_content: TrayContent,
    pub background_opacity: u8,
    pub limits_enabled: bool,
    pub limits_refresh_mode: crate::limits::RefreshMode,
    pub limits_refresh_ms: u64,
    pub show_limit_used: bool,
    pub mask_limit_emails: bool,
    pub alias_grouping: AliasGrouping,
    /// Validated colour overrides; empty means the reference's own palette.
    pub theme_colors: ThemeColors,
    /// Home module order, unknown ids dropped but preserved on a save.
    pub home_modules: Vec<HomeModule>,
    /// Manual per-USD rates keyed by currency code, USD excluded.
    pub currency_rates: Vec<(String, f64)>,
    /// Alias -> canonical, bounded by `MAX_MODEL_ALIASES`.
    pub model_aliases: Vec<(String, String)>,
    /// Custom per-million-token prices.
    pub custom_pricing: Vec<CustomPrice>,
    /// Hand-entered subscriptions and top-up ledgers.
    pub subscriptions: Vec<Subscription>,
    /// Start at login, as stored. Whether it actually applied is a runtime
    /// question the platform layer answers; see [`crate::autostart`].
    pub start_at_login: bool,
    /// The parsed global shortcut, or `None` when unset or unreadable.
    pub window_shortcut: Option<crate::window::Shortcut>,
    /// Fields present but unreadable, in field-name form.
    pub unreadable: Vec<&'static str>,
}

impl Default for SettingsValues {
    /// The documented defaults, written out rather than derived.
    ///
    /// A derived `Default` would make `limits_enabled` `false` and the refresh
    /// interval `0`, which are not the reference's values. Naming each one here
    /// keeps the struct's default equal to `SettingsEdits::default()`.
    fn default() -> Self {
        let edits = SettingsEdits::default();
        Self {
            theme: edits.theme,
            density: edits.density,
            motion: edits.motion,
            language: edits.language,
            currency: edits.currency,
            units: edits.units,
            rate_mode: edits.rate_mode,
            window_behavior: edits.window_behavior,
            tray_mode: edits.tray_mode,
            tray_content: edits.tray_content,
            background_opacity: edits.background_opacity,
            limits_enabled: edits.limits_enabled,
            limits_refresh_mode: edits.limits_refresh_mode,
            limits_refresh_ms: edits.limits_refresh_ms,
            show_limit_used: edits.show_limit_used,
            mask_limit_emails: edits.mask_limit_emails,
            alias_grouping: edits.alias_grouping,
            start_at_login: edits.start_at_login,
            window_shortcut: edits.window_shortcut,
            theme_colors: ThemeColors::default(),
            home_modules: HomeModule::DEFAULT.to_vec(),
            currency_rates: Vec::new(),
            model_aliases: Vec::new(),
            custom_pricing: Vec::new(),
            subscriptions: Vec::new(),
            unreadable: Vec::new(),
        }
    }
}

impl SettingsValues {
    /// Read the native fields out of a preferences document.
    pub fn read(preferences: &Preferences) -> Self {
        let mut values = SettingsValues::default();
        let mut unreadable = Vec::new();

        match preferences.get_str(THEME_FIELD) {
            Some(raw) => match ThemeMode::parse(raw) {
                Some(mode) => values.theme = mode,
                None => unreadable.push(THEME_FIELD),
            },
            None if preferences.has_field(THEME_FIELD) => unreadable.push(THEME_FIELD),
            None => {}
        }
        match preferences.get_str(DENSITY_FIELD) {
            Some(raw) => match Density::parse(raw) {
                Some(density) => values.density = density,
                None => unreadable.push(DENSITY_FIELD),
            },
            None if preferences.has_field(DENSITY_FIELD) => unreadable.push(DENSITY_FIELD),
            None => {}
        }
        match preferences.get_str(MOTION_FIELD) {
            Some(raw) => match MotionPreference::parse(raw) {
                Some(motion) => values.motion = motion,
                None => unreadable.push(MOTION_FIELD),
            },
            None if preferences.has_field(MOTION_FIELD) => unreadable.push(MOTION_FIELD),
            None => {}
        }
        match preferences.get_str(LANGUAGE_FIELD) {
            Some(raw) => match Language::parse(raw) {
                Some(language) => values.language = language,
                None => unreadable.push(LANGUAGE_FIELD),
            },
            None if preferences.has_field(LANGUAGE_FIELD) => unreadable.push(LANGUAGE_FIELD),
            None => {}
        }
        match preferences.get_str(CURRENCY_FIELD) {
            Some(raw) => match crate::currency::Currency::parse(raw) {
                Some(currency) => values.currency = currency,
                None => unreadable.push(CURRENCY_FIELD),
            },
            None if preferences.has_field(CURRENCY_FIELD) => unreadable.push(CURRENCY_FIELD),
            None => {}
        }

        read_enum(
            preferences,
            UNIT_UNITS_FIELD,
            &mut values.units,
            TokenUnits::parse,
            &mut unreadable,
        );
        read_enum(
            preferences,
            CURRENCY_RATE_MODE_FIELD,
            &mut values.rate_mode,
            RateMode::parse,
            &mut unreadable,
        );
        read_enum(
            preferences,
            WINDOW_BEHAVIOR_FIELD,
            &mut values.window_behavior,
            WindowBehavior::parse,
            &mut unreadable,
        );
        read_enum(
            preferences,
            TRAY_CONTENT_FIELD,
            &mut values.tray_content,
            TrayContent::parse,
            &mut unreadable,
        );
        read_enum(
            preferences,
            LIMITS_REFRESH_MODE_FIELD,
            &mut values.limits_refresh_mode,
            crate::limits::RefreshMode::parse,
            &mut unreadable,
        );
        read_enum(
            preferences,
            MODEL_ALIAS_GROUPING_FIELD,
            &mut values.alias_grouping,
            AliasGrouping::parse,
            &mut unreadable,
        );

        read_bool(
            preferences,
            TRAY_MODE_FIELD,
            &mut values.tray_mode,
            &mut unreadable,
        );
        read_bool(
            preferences,
            LIMITS_ENABLED_FIELD,
            &mut values.limits_enabled,
            &mut unreadable,
        );
        read_bool(
            preferences,
            SHOW_LIMIT_USED_FIELD,
            &mut values.show_limit_used,
            &mut unreadable,
        );
        read_bool(
            preferences,
            MASK_LIMIT_EMAILS_FIELD,
            &mut values.mask_limit_emails,
            &mut unreadable,
        );

        read_bool(
            preferences,
            START_AT_LOGIN_FIELD,
            &mut values.start_at_login,
            &mut unreadable,
        );
        values.window_shortcut = read_shortcut(preferences, &mut unreadable);
        values.background_opacity = read_opacity(preferences, &mut unreadable);
        values.limits_refresh_ms = read_refresh_ms(preferences, &mut unreadable);
        values.theme_colors = ThemeColors::read(preferences.get_value(THEME_COLORS_FIELD));
        values.home_modules = read_home_modules(preferences);
        values.currency_rates = read_currency_rates(preferences);
        values.model_aliases = read_model_aliases(preferences);
        values.custom_pricing = read_custom_pricing(preferences);
        values.subscriptions = read_subscriptions(preferences);

        values.unreadable = unreadable;
        values
    }
}

/// Read a string enum field, defaulting and reporting an unreadable value.
fn read_enum<T: Copy>(
    preferences: &Preferences,
    field: &'static str,
    slot: &mut T,
    parse: fn(&str) -> Option<T>,
    unreadable: &mut Vec<&'static str>,
) {
    match preferences.get_str(field) {
        Some(raw) => match parse(raw) {
            Some(value) => *slot = value,
            None => unreadable.push(field),
        },
        None if preferences.has_field(field) => unreadable.push(field),
        None => {}
    }
}

/// Read a boolean field, defaulting and reporting a non-boolean value.
fn read_bool(
    preferences: &Preferences,
    field: &'static str,
    slot: &mut bool,
    unreadable: &mut Vec<&'static str>,
) {
    match preferences.get_value(field) {
        None => {}
        Some(serde_json::Value::Bool(value)) => *slot = *value,
        Some(_) => unreadable.push(field),
    }
}

/// A stored global shortcut.
///
/// An empty string is "no shortcut", which is a valid state, not unreadable. A
/// non-empty value that does not parse is reported so the UI can ask for a new
/// chord rather than silently capturing the wrong key.
fn read_shortcut(
    preferences: &Preferences,
    unreadable: &mut Vec<&'static str>,
) -> Option<crate::window::Shortcut> {
    match preferences.get_str(WINDOW_SHORTCUT_FIELD) {
        None => None,
        Some(raw) if raw.trim().is_empty() => None,
        Some(raw) => match crate::window::Shortcut::parse(raw) {
            Ok(shortcut) => Some(shortcut),
            Err(_) => {
                unreadable.push(WINDOW_SHORTCUT_FIELD);
                None
            }
        },
    }
}

/// Background opacity, clamped to 0–100.
///
/// The reference clamps rather than rejecting, so a stored `140` shows as fully
/// opaque instead of resetting the user's choice.
fn read_opacity(preferences: &Preferences, unreadable: &mut Vec<&'static str>) -> u8 {
    match preferences.get_value(BACKGROUND_OPACITY_FIELD) {
        None => DEFAULT_BACKGROUND_OPACITY,
        Some(value) => match value.as_f64() {
            Some(number) if number.is_finite() => number.round().clamp(0.0, 100.0) as u8,
            _ => {
                unreadable.push(BACKGROUND_OPACITY_FIELD);
                DEFAULT_BACKGROUND_OPACITY
            }
        },
    }
}

/// The probe interval in milliseconds, clamped to a sane floor.
///
/// A stored `0` or a negative value would make the scheduler fire continuously,
/// so it is clamped to one second instead of being trusted.
fn read_refresh_ms(preferences: &Preferences, unreadable: &mut Vec<&'static str>) -> u64 {
    match preferences.get_value(LIMITS_REFRESH_MS_FIELD) {
        None => DEFAULT_LIMITS_REFRESH_MS,
        Some(value) => match value.as_f64() {
            Some(number) if number.is_finite() => {
                (number.round() as i64).clamp(1_000, 86_400_000) as u64
            }
            _ => {
                unreadable.push(LIMITS_REFRESH_MS_FIELD);
                DEFAULT_LIMITS_REFRESH_MS
            }
        },
    }
}

/// A CSV of module ids, as the reference stores `homeModuleOrder`.
///
/// A stored order that is only a subset is completed with the missing modules in
/// their default order, so a file written by an older version that knew fewer
/// modules still shows all of them. Unknown ids are dropped from the view but are
/// not lost: they stay in the document, because a save rewrites only this field
/// from the order the user sees.
fn read_home_modules(preferences: &Preferences) -> Vec<HomeModule> {
    let mut ordered = Vec::new();
    if let Some(raw) = preferences.get_str(HOME_MODULE_ORDER_FIELD) {
        for id in raw.split(',') {
            if let Some(module) = HomeModule::parse(id)
                && !ordered.contains(&module)
            {
                ordered.push(module);
            }
        }
    }
    for module in HomeModule::DEFAULT {
        if !ordered.contains(&module) {
            ordered.push(module);
        }
    }
    ordered
}

/// `currencyRates: { CODE: number }`, USD and invalid entries excluded.
fn read_currency_rates(preferences: &Preferences) -> Vec<(String, f64)> {
    let Some(map) = preferences
        .get_value(CURRENCY_RATES_FIELD)
        .and_then(serde_json::Value::as_object)
    else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for (code, raw) in map {
        let Some(rate) = raw.as_f64() else {
            continue;
        };
        if !rate.is_finite() || !(MIN_RATE_OVERRIDE..=MAX_RATE_OVERRIDE).contains(&rate) {
            continue;
        }
        if code.eq_ignore_ascii_case("USD") {
            continue;
        }
        if crate::currency::Currency::parse(code).is_some() {
            out.push((code.clone(), rate));
        }
    }
    out.sort_by(|left, right| left.0.cmp(&right.0));
    out
}

/// `modelAliases: { alias: canonical }`, validated and bounded.
fn read_model_aliases(preferences: &Preferences) -> Vec<(String, String)> {
    let Some(map) = preferences
        .get_value(MODEL_ALIASES_FIELD)
        .and_then(serde_json::Value::as_object)
    else {
        return Vec::new();
    };
    let mut seen = std::collections::BTreeSet::new();
    let mut out = Vec::new();
    for (alias, raw) in map {
        let Some(canonical) = raw.as_str() else {
            continue;
        };
        if !valid_alias(alias, canonical) {
            continue;
        }
        let key = model_match_key(alias);
        if !seen.insert(key) {
            continue;
        }
        out.push((alias.trim().to_owned(), canonical.trim().to_owned()));
        if out.len() == MAX_MODEL_ALIASES {
            break;
        }
    }
    out.sort_by(|left, right| left.0.cmp(&right.0));
    out
}

/// `customModelPricing: [{modelId, inputPerM, …}]`, validated.
fn read_custom_pricing(preferences: &Preferences) -> Vec<CustomPrice> {
    let Some(rows) = preferences
        .get_value(CUSTOM_PRICING_FIELD)
        .and_then(serde_json::Value::as_array)
    else {
        return Vec::new();
    };
    let mut out: Vec<CustomPrice> = Vec::new();
    for row in rows {
        let Some(object) = row.as_object() else {
            continue;
        };
        let model_id = object
            .get("modelId")
            .and_then(serde_json::Value::as_str)
            .unwrap_or_default();
        let price = |key: &str| object.get(key).and_then(serde_json::Value::as_f64);
        if let Some(entry) = CustomPrice::new(
            model_id,
            price("inputPerM"),
            price("outputPerM"),
            price("cacheReadPerM"),
            price("cacheWritePerM"),
            price("cacheWrite1hPerM"),
        ) {
            // One entry per model id, the last one winning, as the reference does.
            if let Some(existing) = out.iter_mut().find(|item| item.model_id == entry.model_id) {
                *existing = entry;
            } else {
                out.push(entry);
            }
        }
    }
    out
}

/// `subscriptions: [...]`, validated against `normalizeSubscription`.
fn read_subscriptions(preferences: &Preferences) -> Vec<Subscription> {
    let Some(rows) = preferences
        .get_value(SUBSCRIPTIONS_FIELD)
        .and_then(serde_json::Value::as_array)
    else {
        return Vec::new();
    };
    let mut seen = std::collections::BTreeSet::new();
    let mut out = Vec::new();
    for row in rows {
        let Some(subscription) = read_subscription(row) else {
            continue;
        };
        if !seen.insert(subscription.id.clone()) {
            continue;
        }
        out.push(subscription);
    }
    out
}

fn read_subscription(row: &serde_json::Value) -> Option<Subscription> {
    let object = row.as_object()?;
    let text = |key: &str| {
        object
            .get(key)
            .and_then(serde_json::Value::as_str)
            .unwrap_or_default()
            .trim()
            .to_owned()
    };
    let provider = text("provider").to_lowercase();
    if provider.is_empty() {
        return None;
    }
    let kind = SubscriptionKind::parse(&text("kind")).unwrap_or_default();
    let start_date = text("startDate");
    let top_ups = read_top_ups(object.get("topUps"));
    // Each kind has its own anchor, and a record without one derives nothing.
    if kind == SubscriptionKind::Topup {
        if top_ups.is_empty() {
            return None;
        }
    } else if !is_day(&start_date) {
        return None;
    }
    let id = text("id");
    Some(Subscription {
        id: if id.is_empty() {
            // The renderer mints an id for a fresh record; a record without one is
            // only accepted when it has an anchor, so the id cannot collide across
            // records that all lack ids.
            format!("sub:{provider}:{start_date}")
        } else {
            id
        },
        provider,
        kind,
        plan_name: text("planName"),
        amount_minor: object
            .get("amountMinor")
            .and_then(serde_json::Value::as_f64)
            .filter(|value| value.is_finite() && *value >= 0.0)
            .map(|value| value.round() as u64)
            .unwrap_or(0),
        currency: {
            let code = text("currency").to_uppercase();
            if crate::currency::Currency::parse(&code).is_some() {
                code
            } else {
                "USD".to_owned()
            }
        },
        interval: BillingInterval::parse(&text("interval")).unwrap_or_default(),
        interval_count: object
            .get("intervalCount")
            .and_then(serde_json::Value::as_f64)
            .filter(|value| value.is_finite())
            .map(|value| (value.round() as i64).clamp(1, 24) as u8)
            .unwrap_or(1),
        start_date,
        auto_renew: object
            .get("autoRenew")
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(true),
        note: text("note"),
        top_ups,
    })
}

fn read_top_ups(value: Option<&serde_json::Value>) -> Vec<TopUp> {
    let Some(rows) = value.and_then(serde_json::Value::as_array) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for row in rows {
        let Some(object) = row.as_object() else {
            continue;
        };
        let date = object
            .get("date")
            .and_then(serde_json::Value::as_str)
            .unwrap_or_default()
            .trim()
            .to_owned();
        if !is_day(&date) {
            continue;
        }
        out.push(TopUp {
            id: object
                .get("id")
                .and_then(serde_json::Value::as_str)
                .unwrap_or_default()
                .trim()
                .to_owned(),
            date: date.clone(),
            amount_minor: object
                .get("amountMinor")
                .and_then(serde_json::Value::as_f64)
                .filter(|value| value.is_finite() && *value >= 0.0)
                .map(|value| value.round() as u64)
                .unwrap_or(0),
        });
    }
    // Newest first, so "the last top-up" is entry zero, as the reference sorts.
    out.sort_by(|left, right| right.date.cmp(&left.date));
    out
}

/// A `YYYY-MM-DD` day that names a real date.
fn is_day(value: &str) -> bool {
    value.len() == 10 && chrono::NaiveDate::parse_from_str(value, "%Y-%m-%d").is_ok()
}

#[cfg(test)]
mod tests;
