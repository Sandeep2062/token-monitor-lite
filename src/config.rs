//! Read-only settings inspection. Captured values may include legacy secrets:
//! keep them in the backend, never send this object to a UI or sync endpoint.

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;
use std::fmt;
use std::fs::File;
use std::io::Read;
use std::path::Path;

const MAX_SETTINGS_BYTES: usize = 4 * 1024 * 1024;
const CREDENTIAL_SETTING_FIELDS: &[&str] = &[
    "alibabaCookie",
    "claudeWebCookie",
    "clineApiKey",
    "commandcodeCookie",
    "copilotApiToken",
    "deepseekApiKey",
    "deepseekWebToken",
    "devinBearerToken",
    "factoryApiKey",
    "hubHostSecret",
    "kimiApiKey",
    "kimiWebAccessToken",
    "manusSessionToken",
    "minimaxApiKey",
    "minimaxApiProfiles",
    "mistralCookie",
    "museWebCookie",
    "notionCookie",
    "ollamaApiKey",
    "ollamaCookie",
    "opencodeCookie",
    "opencodeProfiles",
    "opendesignCookie",
    "openrouterApiKey",
    "openrouterProfiles",
    "qoderCookie",
    "secret",
    "stepfunToken",
    "thirdPartyProfiles",
    "traeAccessToken",
    "traeCookie",
    "traeDeviceId",
    "typesafeCookie",
    "volcengineAccessKeyId",
    "volcengineAgentAccessKeyId",
    "volcengineAgentSecretAccessKey",
    "volcengineApiKey",
    "volcengineSecretAccessKey",
    "zaiApiKey",
    "zaiTeamApiKey",
    "zaiTeamOrganizationId",
    "zaiTeamProjectId",
    "zedCookie",
];

/// All settings keys survive roundtrip, including unknown keys and explicit
/// null. No first-run defaults or identity migrations run during inspection.
#[derive(Serialize, Deserialize)]
#[serde(try_from = "BTreeMap<String, Value>")]
pub struct Preferences {
    #[serde(flatten)]
    fields: BTreeMap<String, Value>,
}

impl TryFrom<BTreeMap<String, Value>> for Preferences {
    type Error = &'static str;

    fn try_from(fields: BTreeMap<String, Value>) -> Result<Self, Self::Error> {
        if fields
            .get("clients")
            .is_some_and(|value| !value.is_null() && !value.is_string())
        {
            return Err("clients must be a CSV string or null");
        }
        Ok(Self { fields })
    }
}

/// The non-secret per-provider knobs a probe consults.
///
/// These are display/probing preferences, not credentials: a region selects an
/// origin, a billing mode selects the Token Plan or the wallet. Nothing here can
/// carry a secret, so it is safe in the settings document. The shape mirrors
/// [`crate::limits::providers::ProviderProbeSettings`] without its clock and live
/// flag, which are supplied at probe time.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProviderLimitsSettings {
    pub zai_api_region: String,
    pub minimax_api_region: String,
    pub minimax_billing_mode: String,
    pub volcengine_region: String,
    pub volcengine_agent_region: String,
    /// Qoder's console: `global` or `cn`. The two sites are separate services
    /// with separate quota pools, so a cookie belongs to exactly one.
    pub qoder_site: String,
    /// Alibaba's console variant. Each binds a host, a gateway action and a
    /// window shape together, so it is one enum rather than two knobs that could
    /// pick a combination that does not exist.
    pub alibaba_variant: String,
}

impl Default for ProviderLimitsSettings {
    fn default() -> Self {
        Self {
            zai_api_region: "global".to_owned(),
            minimax_api_region: String::new(),
            minimax_billing_mode: "token-plan".to_owned(),
            volcengine_region: "cn-beijing".to_owned(),
            volcengine_agent_region: "cn-beijing".to_owned(),
            qoder_site: "global".to_owned(),
            alibaba_variant: "cn".to_owned(),
        }
    }
}

impl ProviderLimitsSettings {
    /// The `(settings key, value)` pairs this struct writes.
    fn wire_fields(&self) -> [(&'static str, &str); 7] {
        [
            ("zaiApiRegion", self.zai_api_region.as_str()),
            ("minimaxApiRegion", self.minimax_api_region.as_str()),
            ("minimaxBillingMode", self.minimax_billing_mode.as_str()),
            ("volcengineRegion", self.volcengine_region.as_str()),
            (
                "volcengineAgentRegion",
                self.volcengine_agent_region.as_str(),
            ),
            ("qoderSite", self.qoder_site.as_str()),
            ("alibabaVariant", self.alibaba_variant.as_str()),
        ]
    }

    /// The probe settings these values produce, stamped with `now_ms`.
    pub fn to_probe_settings(
        &self,
        now_ms: i64,
    ) -> crate::limits::providers::ProviderProbeSettings {
        crate::limits::providers::ProviderProbeSettings {
            zai_api_region: self.zai_api_region.clone(),
            minimax_api_region: self.minimax_api_region.clone(),
            minimax_billing_mode: self.minimax_billing_mode.clone(),
            volcengine_region: self.volcengine_region.clone(),
            volcengine_agent_region: self.volcengine_agent_region.clone(),
            qoder_site: self.qoder_site.clone(),
            alibaba_variant: self.alibaba_variant.clone(),
            now_ms,
            is_live_probe: false,
        }
    }
}

impl Preferences {
    /// Parse a document that a previous write produced.
    ///
    /// Used to chain two writes (scalars, then collection sections) so a save is
    /// one document; going through bytes keeps each step's own retention rule.
    pub fn from_bytes(bytes: &[u8]) -> Result<Self> {
        serde_json::from_slice(bytes).context("could not decode native settings")
    }

    pub fn clients(&self) -> Option<&str> {
        self.fields.get("clients").and_then(Value::as_str)
    }

    /// Read a string field by name.
    ///
    /// Read-only on purpose: writes go through [`Preferences::with_native_edits`],
    /// which clones the whole document before touching it. An API that could set
    /// one field would be an invitation to drop the others.
    pub fn get_str(&self, field: &str) -> Option<&str> {
        self.fields.get(field).and_then(Value::as_str)
    }

    /// Whether a field is present at all, even as `null`.
    ///
    /// Distinguishing "absent" from "present but unreadable" is what lets the
    /// settings surface report a default it is *using* without claiming the file
    /// agreed with it.
    pub fn has_field(&self, field: &str) -> bool {
        self.fields.contains_key(field)
    }

    /// The raw JSON of a field, for a shape a flat string accessor cannot carry
    /// (an object, an array). Read-only, like every other accessor here.
    pub fn get_value(&self, field: &str) -> Option<&Value> {
        self.fields.get(field)
    }

    pub fn has_clients(&self) -> bool {
        self.fields.contains_key("clients")
    }

    pub fn clients_is_null(&self) -> bool {
        self.fields.get("clients").is_some_and(Value::is_null)
    }

    pub fn recognized_credential_fields(&self) -> Vec<&str> {
        CREDENTIAL_SETTING_FIELDS
            .iter()
            .copied()
            .filter(|field| {
                self.fields
                    .get(*field)
                    .is_some_and(credential_value_present)
            })
            .collect()
    }

    /// Whether closing the window should hide it instead of quitting.
    ///
    /// Native-owned, like the timezone: absent or unreadable means the window
    /// close quits, which is the only behaviour that can never strand the app
    /// behind an icon that is not there.
    pub fn close_to_tray(&self) -> bool {
        self.fields
            .get("closeToTray")
            .and_then(Value::as_bool)
            .unwrap_or(false)
    }

    /// The limits providers a fresh install seeded, or the user's saved selection.
    ///
    /// `None` means the key is absent or null and the caller should keep every
    /// registered provider (the pre-seeding behaviour). An empty string is a real
    /// selection of no providers, so it stays `Some(vec![])` rather than
    /// collapsing into the absent case.
    pub fn limit_providers(&self) -> Option<Vec<&str>> {
        let list = self.fields.get("limitProviders").and_then(Value::as_str)?;
        Some(
            list.split(',')
                .map(str::trim)
                .filter(|provider| !provider.is_empty())
                .collect(),
        )
    }

    /// Seed the limits provider selection on a fresh install.
    ///
    /// Read-modify-write through [`Preferences::with_native_edits`] instead would
    /// drop the other native fields it owns, so this touches only
    /// `limitProviders` and retains every other value, including unknown keys.
    pub fn with_limit_providers_seeded(&self, providers: &[&str]) -> Result<Vec<u8>> {
        let mut fields = self.fields.clone();
        fields.insert(
            "limitProviders".to_owned(),
            Value::String(providers.join(",")),
        );
        serde_json::to_vec(&fields).context("could not encode native settings")
    }

    /// The non-secret provider knobs a probe consults, as saved.
    ///
    /// These are regions and billing modes, never a credential: a secret lives
    /// only in the keyring and is never read here. An absent or empty value falls
    /// back to the provider's own default, so a settings file written before this
    /// section existed reads as the default behaviour.
    pub fn provider_limits_settings(&self) -> ProviderLimitsSettings {
        ProviderLimitsSettings {
            zai_api_region: self
                .text_setting("zaiApiRegion")
                .unwrap_or_else(|| ProviderLimitsSettings::default().zai_api_region),
            minimax_api_region: self.text_setting("minimaxApiRegion").unwrap_or_default(),
            minimax_billing_mode: self
                .text_setting("minimaxBillingMode")
                .unwrap_or_else(|| ProviderLimitsSettings::default().minimax_billing_mode),
            volcengine_region: self
                .text_setting("volcengineRegion")
                .unwrap_or_else(|| ProviderLimitsSettings::default().volcengine_region),
            volcengine_agent_region: self
                .text_setting("volcengineAgentRegion")
                .unwrap_or_else(|| ProviderLimitsSettings::default().volcengine_agent_region),
            qoder_site: self
                .text_setting("qoderSite")
                .unwrap_or_else(|| ProviderLimitsSettings::default().qoder_site),
            alibaba_variant: self
                .text_setting("alibabaVariant")
                .unwrap_or_else(|| ProviderLimitsSettings::default().alibaba_variant),
        }
    }

    /// Replace only the non-secret provider knobs, preserving every other key.
    ///
    /// Unknown keys and explicit nulls are retained, matching every other native
    /// edit. Only these five keys are ever written; no credential field is
    /// touched.
    pub fn with_provider_limits_settings(&self, patch: &ProviderLimitsSettings) -> Result<Vec<u8>> {
        let mut fields = self.fields.clone();
        for (key, value) in patch.wire_fields() {
            fields.insert(key.to_owned(), Value::String(value.to_owned()));
        }
        serde_json::to_vec(&fields).context("could not encode native settings")
    }

    /// A trimmed, non-empty string field, or `None`.
    fn text_setting(&self, field: &str) -> Option<String> {
        self.fields
            .get(field)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_owned)
    }

    /// The folder auto-export writes to, when it is enabled.
    ///
    /// An absent or empty value means auto-export is off. The folder is a path,
    /// never a credential, so it lives in settings rather than the keyring — but
    /// it is never logged either, because a path can carry a person's name.
    pub fn export_folder(&self) -> Option<&str> {
        self.fields
            .get("exportFolder")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
    }

    /// The auto-export cadence in seconds, clamped to the documented range.
    ///
    /// `docs/export.md` offers 30 seconds to 60 minutes with a one-minute
    /// default. A stored value outside the range is clamped rather than rejected,
    /// so an edited settings file cannot make the app write every second.
    pub fn export_interval_seconds(&self) -> u64 {
        self.fields
            .get("exportIntervalSeconds")
            .and_then(Value::as_u64)
            .map(|seconds| {
                seconds.clamp(
                    crate::export::schedule::MIN_INTERVAL_SECONDS,
                    crate::export::schedule::MAX_INTERVAL_SECONDS,
                )
            })
            .unwrap_or(crate::export::schedule::DEFAULT_INTERVAL_SECONDS)
    }

    /// Replace only the native-owned editable fields. Every other imported
    /// value, including unknown objects and explicit nulls, is retained.
    pub fn with_native_edits(
        &self,
        enabled_clients: &[String],
        timezone: &str,
        selected_source_ids: &[String],
        close_to_tray: bool,
        export: &ExportEdits<'_>,
        appearance: &crate::settings::SettingsEdits,
    ) -> Result<Vec<u8>> {
        let mut fields = self.fields.clone();
        fields.insert(
            "clients".to_owned(),
            Value::String(enabled_clients.join(",")),
        );
        fields.insert("timezone".to_owned(), Value::String(timezone.to_owned()));
        fields.insert("closeToTray".to_owned(), Value::Bool(close_to_tray));
        fields.insert(
            "nativeSourceIds".to_owned(),
            Value::Array(
                selected_source_ids
                    .iter()
                    .cloned()
                    .map(Value::String)
                    .collect(),
            ),
        );
        // Auto-export is native-owned for the same reason the tray setting is:
        // it describes what this window does, not what the tool reports.
        fields.insert(
            "exportFolder".to_owned(),
            match export.folder {
                Some(folder) => Value::String(folder.to_owned()),
                None => Value::Null,
            },
        );
        fields.insert(
            "exportIntervalSeconds".to_owned(),
            Value::Number(crate::export::schedule::clamp_interval(export.interval_seconds).into()),
        );
        // Appearance, currency and language. Written as the same plain strings the
        // reference tool stores, so a settings file stays readable by both.
        fields.insert(
            crate::settings::THEME_FIELD.to_owned(),
            Value::String(appearance.theme.wire().to_owned()),
        );
        fields.insert(
            crate::settings::DENSITY_FIELD.to_owned(),
            Value::String(appearance.density.wire().to_owned()),
        );
        fields.insert(
            crate::settings::MOTION_FIELD.to_owned(),
            Value::String(appearance.motion.wire().to_owned()),
        );
        fields.insert(
            crate::settings::LANGUAGE_FIELD.to_owned(),
            Value::String(appearance.language.wire().to_owned()),
        );
        fields.insert(
            crate::settings::CURRENCY_FIELD.to_owned(),
            Value::String(appearance.currency.code().to_owned()),
        );
        // The remaining appearance scalars.
        fields.insert(
            crate::settings::UNIT_UNITS_FIELD.to_owned(),
            Value::String(appearance.units.wire().to_owned()),
        );
        fields.insert(
            crate::settings::CURRENCY_RATE_MODE_FIELD.to_owned(),
            Value::String(appearance.rate_mode.wire().to_owned()),
        );
        fields.insert(
            crate::settings::WINDOW_BEHAVIOR_FIELD.to_owned(),
            Value::String(appearance.window_behavior.wire().to_owned()),
        );
        fields.insert(
            crate::settings::TRAY_MODE_FIELD.to_owned(),
            Value::Bool(appearance.tray_mode),
        );
        fields.insert(
            crate::settings::TRAY_CONTENT_FIELD.to_owned(),
            Value::String(appearance.tray_content.wire().to_owned()),
        );
        fields.insert(
            crate::settings::BACKGROUND_OPACITY_FIELD.to_owned(),
            Value::Number(appearance.background_opacity.into()),
        );
        fields.insert(
            crate::settings::LIMITS_ENABLED_FIELD.to_owned(),
            Value::Bool(appearance.limits_enabled),
        );
        fields.insert(
            crate::settings::LIMITS_REFRESH_MODE_FIELD.to_owned(),
            Value::String(appearance.limits_refresh_mode.wire().to_owned()),
        );
        fields.insert(
            crate::settings::LIMITS_REFRESH_MS_FIELD.to_owned(),
            Value::Number(appearance.limits_refresh_ms.into()),
        );
        fields.insert(
            crate::settings::SHOW_LIMIT_USED_FIELD.to_owned(),
            Value::Bool(appearance.show_limit_used),
        );
        fields.insert(
            crate::settings::MASK_LIMIT_EMAILS_FIELD.to_owned(),
            Value::Bool(appearance.mask_limit_emails),
        );
        fields.insert(
            crate::settings::MODEL_ALIAS_GROUPING_FIELD.to_owned(),
            Value::String(appearance.alias_grouping.wire().to_owned()),
        );
        fields.insert(
            crate::settings::START_AT_LOGIN_FIELD.to_owned(),
            Value::Bool(appearance.start_at_login),
        );
        fields.insert(
            crate::settings::WINDOW_SHORTCUT_FIELD.to_owned(),
            match &appearance.window_shortcut {
                Some(shortcut) => Value::String(shortcut.to_string_chord()),
                None => Value::String(String::new()),
            },
        );
        serde_json::to_vec(&fields).context("could not encode native settings")
    }

    /// Replace the collection-shaped sections a save writes.
    ///
    /// Kept separate from [`Preferences::with_native_edits`] so the scalar save
    /// stays `Copy`. Like it, this clones the whole document first and replaces
    /// only named keys: an unknown key, and any unknown key *inside* a known
    /// object, survives because nothing here rebuilds the document from a schema.
    pub fn with_section_edits(&self, sections: &SectionEdits<'_>) -> Result<Vec<u8>> {
        let mut fields = self.fields.clone();

        let modules = sections
            .home_modules
            .iter()
            .map(|module| module.id())
            .collect::<Vec<_>>()
            .join(",");
        fields.insert(
            crate::settings::HOME_MODULE_ORDER_FIELD.to_owned(),
            Value::String(modules),
        );
        let hidden = sections
            .hidden_home_modules
            .iter()
            .map(|module| module.id())
            .collect::<Vec<_>>()
            .join(",");
        fields.insert(
            crate::settings::HIDDEN_HOME_MODULES_FIELD.to_owned(),
            Value::String(hidden),
        );

        // themeColors is an object this app only ever *adds valid hex* to. An
        // unknown key inside it stays, because the existing object is merged into
        // rather than replaced — a preset a newer version stores must not vanish
        // because this build does not know its name.
        let mut colors = match fields.remove(crate::settings::THEME_COLORS_FIELD) {
            Some(Value::Object(map)) => map,
            _ => serde_json::Map::new(),
        };
        for key in crate::settings::ThemeColors::KEYS {
            match sections.theme_colors.get(key) {
                Some(hex) => {
                    colors.insert(key.to_owned(), Value::String(hex.to_owned()));
                }
                None => {
                    colors.remove(key);
                }
            }
        }
        fields.insert(
            crate::settings::THEME_COLORS_FIELD.to_owned(),
            Value::Object(colors),
        );

        let mut rates = serde_json::Map::new();
        for (code, rate) in sections.currency_rates {
            if rate.is_finite() && *rate >= crate::settings::MIN_RATE_OVERRIDE {
                rates.insert(code.clone(), Value::from(*rate));
            }
        }
        fields.insert(
            crate::settings::CURRENCY_RATES_FIELD.to_owned(),
            Value::Object(rates),
        );

        let aliases = sections
            .model_aliases
            .iter()
            .map(|(alias, canonical)| (alias.clone(), Value::String(canonical.clone())))
            .collect::<serde_json::Map<_, _>>();
        fields.insert(
            crate::settings::MODEL_ALIASES_FIELD.to_owned(),
            Value::Object(aliases),
        );

        let pricing = sections
            .custom_pricing
            .iter()
            .map(custom_price_json)
            .collect::<Vec<_>>();
        fields.insert(
            crate::settings::CUSTOM_PRICING_FIELD.to_owned(),
            Value::Array(pricing),
        );

        let subscriptions = sections
            .subscriptions
            .iter()
            .map(subscription_json)
            .collect::<Vec<_>>();
        fields.insert(
            crate::settings::SUBSCRIPTIONS_FIELD.to_owned(),
            Value::Array(subscriptions),
        );

        serde_json::to_vec(&fields).context("could not encode native settings")
    }

    pub(crate) fn timezone(&self) -> Option<&str> {
        self.fields.get("timezone").and_then(Value::as_str)
    }

    pub(crate) fn native_source_ids(&self) -> Option<Vec<&str>> {
        self.fields
            .get("nativeSourceIds")?
            .as_array()
            .map(|values| values.iter().filter_map(Value::as_str).collect())
    }
}

/// The settings sections a save writes, besides appearance scalars.
///
/// A borrowed view for the same reason as [`ExportEdits`]: the save must not move
/// an owned collection out of the draft it is validating.
#[derive(Clone, Copy, Debug)]
pub struct SectionEdits<'a> {
    pub home_modules: &'a [crate::settings::HomeModule],
    pub hidden_home_modules: &'a [crate::settings::HomeModule],
    pub theme_colors: &'a crate::settings::ThemeColors,
    pub currency_rates: &'a [(String, f64)],
    pub model_aliases: &'a [(String, String)],
    pub custom_pricing: &'a [crate::settings::CustomPrice],
    pub subscriptions: &'a [crate::settings::Subscription],
}

impl<'a> SectionEdits<'a> {
    /// An empty section set, for a caller that only changes scalars.
    pub fn empty(theme_colors: &'a crate::settings::ThemeColors) -> Self {
        Self {
            home_modules: &[],
            hidden_home_modules: &[],
            theme_colors,
            currency_rates: &[],
            model_aliases: &[],
            custom_pricing: &[],
            subscriptions: &[],
        }
    }
}

/// The export fields a settings save writes.
///
/// A borrowed view so a save cannot accidentally move an owned path out of the
/// draft it was validating.
#[derive(Clone, Copy, Debug)]
pub struct ExportEdits<'a> {
    /// `None` turns auto-export off.
    pub folder: Option<&'a str>,
    pub interval_seconds: u64,
}

impl Default for ExportEdits<'_> {
    fn default() -> Self {
        Self {
            folder: None,
            interval_seconds: crate::export::schedule::DEFAULT_INTERVAL_SECONDS,
        }
    }
}

fn credential_value_present(value: &Value) -> bool {
    match value {
        Value::String(value) => !value.is_empty(),
        Value::Array(values) => !values.is_empty(),
        Value::Object(fields) => !fields.is_empty(),
        _ => false,
    }
}

impl fmt::Debug for Preferences {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("Preferences { values: [redacted] }")
    }
}

pub struct ImportInspection {
    preferences: Preferences,
    original_bytes: Vec<u8>,
}

impl ImportInspection {
    pub fn preferences(&self) -> &Preferences {
        &self.preferences
    }

    pub fn bytes_read(&self) -> usize {
        self.original_bytes.len()
    }

    pub fn original_bytes(&self) -> &[u8] {
        &self.original_bytes
    }
}

impl fmt::Debug for ImportInspection {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ImportInspection")
            .field("preferences", &self.preferences)
            .field("bytes_read", &self.original_bytes.len())
            .finish()
    }
}

/// Read only the explicitly selected file. Does not access credentials.json,
/// create a native store, change permissions or apply imported preferences.
pub fn inspect_settings(path: &Path) -> Result<ImportInspection> {
    let file = File::open(path).context("could not open selected settings file")?;
    let metadata = file
        .metadata()
        .context("could not inspect settings metadata")?;
    ensure!(metadata.is_file(), "selected settings source is not a file");
    ensure!(
        metadata.len() <= MAX_SETTINGS_BYTES as u64,
        "settings exceed 4 MiB limit"
    );
    // Enforce the bound on actual bytes too, in case the source grows after stat.
    let mut bytes = Vec::new();
    file.take(MAX_SETTINGS_BYTES as u64 + 1)
        .read_to_end(&mut bytes)
        .context("could not read selected settings file")?;
    ensure!(
        bytes.len() <= MAX_SETTINGS_BYTES,
        "settings exceed 4 MiB limit"
    );
    // Keep serde diagnostics (which can echo user-controlled values) private.
    let preferences = serde_json::from_slice(&bytes)
        .map_err(|_| anyhow::anyhow!("invalid settings object or clients selection"))?;
    Ok(ImportInspection {
        preferences,
        original_bytes: bytes,
    })
}

/// One custom-pricing entry, omitting unset fields exactly as the reference does.
///
/// `None` is omitted rather than written as `null`: a present `0` means "free" and
/// an absent key means "not set", and a `null` would blur the two.
fn custom_price_json(entry: &crate::settings::CustomPrice) -> Value {
    let mut object = serde_json::Map::new();
    object.insert("modelId".to_owned(), Value::String(entry.model_id.clone()));
    let mut put = |key: &str, value: Option<f64>| {
        if let Some(value) = value {
            object.insert(key.to_owned(), Value::from(value));
        }
    };
    put("inputPerM", entry.input_per_m);
    put("outputPerM", entry.output_per_m);
    put("cacheReadPerM", entry.cache_read_per_m);
    put("cacheWritePerM", entry.cache_write_per_m);
    put("cacheWrite1hPerM", entry.cache_write_1h_per_m);
    Value::Object(object)
}

/// One subscription record in the reference's stored shape.
fn subscription_json(subscription: &crate::settings::Subscription) -> Value {
    let top_ups = subscription
        .top_ups
        .iter()
        .map(|top_up| {
            serde_json::json!({
                "id": top_up.id,
                "date": top_up.date,
                "amountMinor": top_up.amount_minor,
            })
        })
        .collect::<Vec<_>>();
    serde_json::json!({
        "id": subscription.id,
        "provider": subscription.provider,
        "kind": subscription.kind.wire(),
        "planName": subscription.plan_name,
        "amountMinor": subscription.amount_minor,
        "currency": subscription.currency,
        "interval": subscription.interval.wire(),
        "intervalCount": subscription.interval_count,
        "startDate": subscription.start_date,
        "autoRenew": subscription.auto_renew,
        "note": subscription.note,
        "topUps": top_ups,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn provider_limits_settings_defaults_match_the_providers() {
        let settings = ProviderLimitsSettings::default();
        assert_eq!(settings.zai_api_region, "global");
        assert_eq!(settings.minimax_api_region, "");
        assert_eq!(settings.minimax_billing_mode, "token-plan");
        assert_eq!(settings.volcengine_region, "cn-beijing");
        assert_eq!(settings.volcengine_agent_region, "cn-beijing");
    }

    #[test]
    fn an_absent_provider_section_reads_as_the_defaults() {
        let preferences: Preferences = serde_json::from_str("{}").unwrap();
        assert_eq!(
            preferences.provider_limits_settings(),
            ProviderLimitsSettings::default()
        );
    }

    #[test]
    fn provider_settings_round_trip_and_preserve_every_other_key() {
        let preferences: Preferences = serde_json::from_str(
            r#"{"clients":"claude","future":{"enabled":true,"value":null},"pluginState":[1,2]}"#,
        )
        .unwrap();
        let patch = ProviderLimitsSettings {
            zai_api_region: "bigmodel-cn".to_owned(),
            minimax_api_region: "cn".to_owned(),
            minimax_billing_mode: "api".to_owned(),
            volcengine_region: "cn-shanghai".to_owned(),
            volcengine_agent_region: "cn-guangzhou".to_owned(),
            qoder_site: "cn".to_owned(),
            alibaba_variant: "intl".to_owned(),
        };
        let bytes = preferences.with_provider_limits_settings(&patch).unwrap();
        let value: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(value["zaiApiRegion"], "bigmodel-cn");
        assert_eq!(value["minimaxApiRegion"], "cn");
        assert_eq!(value["minimaxBillingMode"], "api");
        assert_eq!(value["volcengineRegion"], "cn-shanghai");
        assert_eq!(value["volcengineAgentRegion"], "cn-guangzhou");
        assert_eq!(value["qoderSite"], "cn");
        assert_eq!(value["alibabaVariant"], "intl");
        // The unrelated values survive untouched, including an explicit null.
        assert_eq!(
            value["future"],
            serde_json::json!({"enabled": true, "value": null})
        );
        assert_eq!(value["pluginState"], serde_json::json!([1, 2]));
        assert_eq!(value["clients"], "claude");

        let reparsed: Preferences = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(reparsed.provider_limits_settings(), patch);
    }

    #[test]
    fn a_to_probe_settings_call_carries_the_saved_values() {
        let settings = ProviderLimitsSettings {
            zai_api_region: "bigmodel-cn".to_owned(),
            ..ProviderLimitsSettings::default()
        };
        let probe = settings.to_probe_settings(1_794_744_000_000);
        assert_eq!(probe.zai_api_region, "bigmodel-cn");
        assert_eq!(probe.minimax_billing_mode, "token-plan");
        assert_eq!(probe.volcengine_region, "cn-beijing");
        assert_eq!(probe.now_ms, 1_794_744_000_000);
        assert!(!probe.is_live_probe);
    }
}
