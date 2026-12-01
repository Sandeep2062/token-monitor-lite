//! OpenRouter limits provider.
//!
//! Ports `fetchOpenRouterProfiles` / `fetchOpenRouterAccount`
//! (`providers/openrouter/limits.js`) for the credential-store lane: every
//! enabled named profile, then the single fixed key, de-duplicated by key
//! fingerprint. Each account is probed independently, so one configured key's
//! failure never falls back to, or replaces, another's row.
//!
//! The environment lane is deliberately not ported: a credential comes from the
//! keyring or not at all (spec §3).

use serde_json::Value;

use super::{
    CredentialLane, LimitProvider, ProbeContext, ProviderFixture, ProviderMeta, clean_secret,
    credential_error_status, failure, hash_key, number_or_null, status_for_http, transport_status,
};
use crate::limits::provider::{LimitSource, LimitsProvider, ProviderBalance};
use crate::limits::status::LimitStatus;
use crate::limits::store::Attempt;
use crate::limits::transport::{HttpRequest, ProbeEndpoint};
use crate::limits::window::{Window, WindowKind, WindowMetric};

const OPENROUTER_KEY_URL: &str = "https://openrouter.ai/api/v1/key";
const OPENROUTER_CREDITS_URL: &str = "https://openrouter.ai/api/v1/credits";
const OPENROUTER_REFERER: &str = "https://github.com/Javis603/token-monitor";
const OPENROUTER_TITLE: &str = "Token Monitor";

/// Reserved profile names the account list must skip.
const RESERVED_PROFILE_NAMES: [&str; 4] =
    ["environment", "default (env)", "__proto__", "prototype"];

const OPENROUTER_KEY_ENDPOINT: ProbeEndpoint = ProbeEndpoint {
    provider: "openrouter",
    url: OPENROUTER_KEY_URL,
    credential: "providers/openrouter/apiKey",
};

const FIXTURES: &[ProviderFixture] = &[
    ProviderFixture {
        name: "success",
        status: 200,
        body: r#"{"data":{"limit":20,"limit_reset":"monthly","limit_remaining":12.5,"usage":7.5,"usage_monthly":7.5,"is_free_tier":false}}"#,
    },
    ProviderFixture {
        name: "unauthorized",
        status: 401,
        body: "{}",
    },
    ProviderFixture {
        name: "rate-limited",
        status: 429,
        body: "{}",
    },
    ProviderFixture {
        name: "malformed",
        status: 200,
        body: "not json",
    },
];

#[derive(Clone, Copy, Debug, Default)]
pub struct OpenRouterProvider;

pub static OPENROUTER: OpenRouterProvider = OpenRouterProvider;

/// One configured account: a display name (empty for the fixed key) and a key.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct OpenRouterAccount {
    pub name: String,
    pub key: String,
}

/// `normalizeNamedProfileName`: accept a plain human name, refuse everything that
/// could be an address, a URL or a reserved sentinel.
///
/// The reference matches a Unicode property class. This build has no regex
/// crate, so letters and digits are accepted via `is_alphanumeric` with the
/// separators the class allows; the effect for real profile names is the same.
pub(crate) fn openrouter_profile_name(value: &str) -> String {
    let raw = value.trim();
    if raw.is_empty() || raw.chars().count() > 256 || raw.contains('@') {
        return String::new();
    }
    let lower = raw.to_lowercase();
    if lower.starts_with("http://") || lower.starts_with("https://") {
        return String::new();
    }
    let collapsed = raw.split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed.is_empty()
        || collapsed.chars().count() > 64
        || !collapsed.chars().all(|character| {
            character.is_alphanumeric() || matches!(character, ' ' | '.' | '_' | '-')
        })
    {
        return String::new();
    }
    let reserved = collapsed.to_lowercase();
    if RESERVED_PROFILE_NAMES.contains(&reserved.as_str()) {
        return String::new();
    }
    collapsed
}

/// The deduplicated account list: enabled profiles in order, then the fixed key
/// when it is not a duplicate.
pub(crate) fn configured_accounts(
    profiles: Option<&Value>,
    fixed_key: &str,
) -> Vec<OpenRouterAccount> {
    let mut accounts: Vec<OpenRouterAccount> = Vec::new();
    let mut seen: Vec<String> = Vec::new();
    if let Some(profiles) = profiles.and_then(Value::as_object) {
        for (raw_name, profile) in profiles {
            let name = openrouter_profile_name(raw_name);
            let key = profile
                .get("apiKey")
                .and_then(Value::as_str)
                .map(clean_secret)
                .unwrap_or_default();
            let enabled = profile.get("enabled") != Some(&Value::Bool(false));
            if !enabled || name.is_empty() || key.is_empty() {
                continue;
            }
            let fingerprint = hash_key(&["openrouter", &key]);
            if seen.contains(&fingerprint) {
                continue;
            }
            seen.push(fingerprint);
            accounts.push(OpenRouterAccount { name, key });
        }
    }
    let fixed = clean_secret(fixed_key);
    if !fixed.is_empty() {
        let fingerprint = hash_key(&["openrouter", &fixed]);
        if !seen.contains(&fingerprint) {
            accounts.push(OpenRouterAccount {
                name: String::new(),
                key: fixed,
            });
        }
    }
    accounts
}

/// `finiteNumber` at a named field: a number, or a non-empty numeric string.
fn finite_at(source: &Value, name: &str) -> Option<f64> {
    source.get(name).and_then(number_or_null)
}

/// The `/key` limit window.
///
/// `/key` reports `usage` as the key's all-time spend; a limit that resets counts
/// only the current period, so the matching period field is measured instead.
/// `limit_remaining` is OpenRouter's own accounting against the limit and wins
/// over a derived spend whenever both are present.
pub(crate) fn key_limit_window(data: &Value) -> Option<Window> {
    let limit = finite_at(data, "limit")?;
    if limit <= 0.0 {
        return None;
    }
    let reset = data
        .get("limit_reset")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_lowercase();
    let usage_field = match reset.as_str() {
        "daily" => "usage_daily",
        "weekly" => "usage_weekly",
        "monthly" => "usage_monthly",
        _ => "usage",
    };
    let provided_used = finite_at(data, usage_field);
    let include_byok = data.get("include_byok_in_limit") == Some(&Value::Bool(true));
    let provided_byok_used = if include_byok {
        finite_at(data, &format!("byok_{usage_field}"))
    } else {
        Some(0.0)
    };
    let provided_remaining = finite_at(data, "limit_remaining");
    // Without OpenRouter's remaining value, both counters are needed when BYOK
    // counts toward the cap; a missing counter does not mean zero spend.
    if provided_remaining.is_none() && (provided_used.is_none() || provided_byok_used.is_none()) {
        return None;
    }
    let (used, remaining) = match provided_remaining {
        None => {
            let used =
                provided_used.unwrap_or(0.0).max(0.0) + provided_byok_used.unwrap_or(0.0).max(0.0);
            (used, (limit - used).max(0.0))
        }
        Some(remaining) => ((limit - remaining).max(0.0), remaining.max(0.0)),
    };
    let (kind, label) = match reset.as_str() {
        "daily" => (WindowKind::Session, "Daily limit"),
        "weekly" => (WindowKind::Weekly, "Weekly limit"),
        "monthly" => (WindowKind::Billing, "Monthly limit"),
        _ => (WindowKind::Billing, "API key limit"),
    };
    let mut window = Window::new(kind);
    window.label = Some(label.to_owned());
    window.used = Some(used);
    window.limit = Some(limit);
    window.remaining = Some(remaining);
    window.show_meter = true;
    Some(window.normalize())
}

/// The `/credits` window: purchased credits against total usage.
pub(crate) fn credits_window(data: &Value) -> Option<Window> {
    let total_credits = finite_at(data, "total_credits")?;
    let total_usage = finite_at(data, "total_usage")?;
    if total_credits < 0.0 || total_usage < 0.0 {
        return None;
    }
    let used_percent = if total_credits > 0.0 {
        (total_usage / total_credits * 100.0).clamp(0.0, 100.0)
    } else {
        100.0
    };
    let mut window = Window::new(WindowKind::Billing);
    window.metric = Some(WindowMetric::Credits);
    window.label = Some("Credits".to_owned());
    window.used = Some(total_usage.max(0.0));
    window.limit = Some(total_credits);
    window.remaining = Some((total_credits - total_usage).max(0.0));
    window.used_percent = Some(used_percent);
    window.show_meter = true;
    Some(window.normalize())
}

/// The plan a `/key` payload names.
pub(crate) fn plan_label(data: &Value) -> String {
    if data.get("is_management_key") == Some(&Value::Bool(true)) {
        return "Management".to_owned();
    }
    match data.get("is_free_tier") {
        Some(Value::Bool(true)) => "Free".to_owned(),
        Some(Value::Bool(false)) => "Pay-as-you-go".to_owned(),
        _ => String::new(),
    }
}

/// The spend rollups a `/key` payload carries.
fn spend_amounts(data: &Value) -> ProviderBalance {
    let amount = |name: &str| finite_at(data, name).map(|value| value.max(0.0));
    ProviderBalance {
        today_spend: amount("usage_daily"),
        week_spend: amount("usage_weekly"),
        month_spend: amount("usage_monthly"),
        all_time_spend: amount("usage"),
        ..ProviderBalance::default()
    }
}

impl LimitProvider for OpenRouterProvider {
    fn id(&self) -> &'static str {
        "openrouter"
    }

    fn credential_lane(&self) -> CredentialLane {
        CredentialLane::fixed("api", LimitSource::Api, "providers/openrouter/apiKey")
    }

    fn credential_ids(&self) -> Vec<String> {
        [
            "providers/openrouter/apiKey",
            "providers/openrouter/profiles",
        ]
        .into_iter()
        .map(crate::credentials::stable_credential_id)
        .collect()
    }

    fn endpoint(&self) -> ProbeEndpoint {
        OPENROUTER_KEY_ENDPOINT
    }

    fn normalize(&self, payload: &Value, meta: &ProviderMeta) -> Option<Attempt> {
        let data = payload.get("data")?;
        let windows: Vec<Window> = key_limit_window(data)
            .into_iter()
            .chain(credits_window(data))
            .collect();
        if windows.is_empty() {
            return None;
        }
        let mut row = LimitsProvider::new("openrouter", LimitStatus::Ok, LimitSource::Api);
        row.plan_label = plan_label(data);
        row.windows = windows;
        Some(Attempt::new(meta.apply(row)))
    }

    fn fixtures(&self) -> &'static [ProviderFixture] {
        FIXTURES
    }

    fn probe_accounts(&self, ctx: &ProbeContext<'_>) -> Vec<Attempt> {
        if ctx.is_cancelled() {
            return vec![failure(
                "openrouter",
                LimitStatus::Unavailable,
                LimitSource::Api,
                ctx.meta,
            )];
        }
        let ids = self.credential_ids();
        let mut accounts: Option<Vec<OpenRouterAccount>> = None;
        let read = ctx
            .credentials
            .with_secrets(&ids, &mut |secrets: &[Option<&[u8]>]| {
                let fixed_key = secrets
                    .first()
                    .copied()
                    .flatten()
                    .and_then(|secret| std::str::from_utf8(secret).ok())
                    .unwrap_or("");
                let profiles: Option<Value> = secrets
                    .get(1)
                    .copied()
                    .flatten()
                    .and_then(|secret| std::str::from_utf8(secret).ok())
                    .and_then(|text| serde_json::from_str(text).ok());
                accounts = Some(configured_accounts(profiles.as_ref(), fixed_key));
            });
        match read {
            Ok(()) => {}
            Err(error) => {
                return vec![failure(
                    "openrouter",
                    credential_error_status(error),
                    LimitSource::Api,
                    ctx.meta,
                )];
            }
        }
        let accounts = accounts.unwrap_or_default();
        if accounts.is_empty() {
            return vec![failure(
                "openrouter",
                LimitStatus::NotConfigured,
                LimitSource::Api,
                ctx.meta,
            )];
        }
        accounts
            .iter()
            .map(|account| probe_account(ctx, account))
            .collect()
    }
}

/// One authenticated request, read as JSON.
fn fetch_json(ctx: &ProbeContext<'_>, url: &str, key: &str) -> Result<Value, LimitStatus> {
    let request = HttpRequest::get("openrouter", url)
        .with_header("authorization", format!("Bearer {key}"))
        .with_header("accept", "application/json")
        .with_header("HTTP-Referer", OPENROUTER_REFERER)
        .with_header("X-OpenRouter-Title", OPENROUTER_TITLE);
    match ctx.transport.request(&request, ctx.deadline.deadline()) {
        Ok(response) if response.is_success() => {
            serde_json::from_str(&response.body).map_err(|_| LimitStatus::Unavailable)
        }
        Ok(response) => Err(status_for_http(response.status)),
        Err(failure) => Err(transport_status(failure)),
    }
}

/// Probe one account: `/key` and `/credits`, partial success preserved.
fn probe_account(ctx: &ProbeContext<'_>, account: &OpenRouterAccount) -> Attempt {
    let account_key = hash_key(&["openrouter", &account.key]);
    let mut row = LimitsProvider::new("openrouter", LimitStatus::Unavailable, LimitSource::Api);
    row.account_key = account_key;
    row.account_name = account.name.clone();
    row.account_label = account.name.clone();
    row.updated_at = Some(ctx.updated_at_iso());
    if ctx.is_cancelled() {
        return Attempt::new(ctx.meta.apply(row));
    }

    let key_result = fetch_json(ctx, OPENROUTER_KEY_URL, &account.key);
    let credits_result = fetch_json(ctx, OPENROUTER_CREDITS_URL, &account.key);

    // Both lanes failed: the account is as unusable as its worse refusal says.
    if let (Err(key_status), Err(credits_status)) = (&key_result, &credits_result) {
        row.status = if *key_status == LimitStatus::Unauthorized
            && *credits_status == LimitStatus::Unauthorized
        {
            LimitStatus::Unauthorized
        } else if *key_status == LimitStatus::SourceRateLimited
            || *credits_status == LimitStatus::SourceRateLimited
        {
            LimitStatus::SourceRateLimited
        } else {
            LimitStatus::Unavailable
        };
        return Attempt::new(ctx.meta.apply(row));
    }

    let key_data = key_result.as_ref().ok().and_then(|body| body.get("data"));
    let credits_data = credits_result
        .as_ref()
        .ok()
        .and_then(|body| body.get("data"));
    let mut windows: Vec<Window> = Vec::new();
    if let Some(data) = key_data
        && let Some(window) = key_limit_window(data)
    {
        windows.push(window);
    }
    if let Some(data) = credits_data
        && let Some(window) = credits_window(data)
    {
        windows.push(window);
    }

    let balance = match credits_data {
        Some(data) => {
            let total_credits = finite_at(data, "total_credits");
            let total_usage = finite_at(data, "total_usage");
            let amount = match (total_credits, total_usage) {
                (Some(credits), Some(usage)) => Some((credits - usage).max(0.0)),
                _ => None,
            };
            Some(ProviderBalance {
                amount,
                currency: Some("USD".to_owned()),
                ..key_data.map(spend_amounts).unwrap_or_default()
            })
        }
        None => key_data.map(spend_amounts),
    };

    row.status = LimitStatus::Ok;
    row.plan_label = key_data.map(plan_label).unwrap_or_default();
    row.windows = windows;
    row.balance = balance;
    Attempt::new(ctx.meta.apply(row))
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::Ordering;

    use serde_json::json;

    use super::*;
    use crate::limits::providers::testkit::Harness;

    const KEY: &str = "or-canary-key-0a1b2c";
    const PROFILE_KEY: &str = "or-profile-key-9f8e7d";
    const KEY_BODY: &str = r#"{"data":{"limit":20,"limit_reset":"monthly","limit_remaining":12.5,"usage":7.5,"usage_monthly":7.5,"is_free_tier":false}}"#;
    const CREDITS_BODY: &str = r#"{"data":{"total_credits":50,"total_usage":7.5}}"#;

    fn profiles(value: Value) -> String {
        value.to_string()
    }

    fn harness(entries: Vec<(&'static str, String)>, responses: Vec<(u16, String)>) -> Harness {
        let pairs: Vec<(&str, &str)> = entries
            .iter()
            .map(|(id, value)| (*id, value.as_str()))
            .collect();
        Harness::owned(pairs, responses)
    }

    fn urls(harness: &Harness) -> Vec<String> {
        harness
            .transport
            .recorded_requests()
            .into_iter()
            .map(|(_, url)| url)
            .collect()
    }

    #[test]
    fn a_profiled_account_maps_the_key_and_credit_windows() {
        let profile = profiles(json!({"Team": {"apiKey": PROFILE_KEY, "enabled": true}}));
        let harness = harness(
            vec![("providers/openrouter/profiles", profile)],
            vec![(200, KEY_BODY.to_owned()), (200, CREDITS_BODY.to_owned())],
        );
        let attempts = OPENROUTER.probe_accounts(&harness.context());
        assert_eq!(attempts.len(), 1);
        let row = &attempts[0].provider;
        assert_eq!(row.status, LimitStatus::Ok);
        assert_eq!(row.account_name, "Team");
        assert_eq!(row.account_label, "Team");
        assert_eq!(row.account_key, hash_key(&["openrouter", PROFILE_KEY]));
        assert_eq!(row.plan_label, "Pay-as-you-go");
        assert_eq!(row.windows.len(), 2);

        let limit = &row.windows[0];
        assert_eq!(limit.kind, WindowKind::Billing);
        assert_eq!(limit.label.as_deref(), Some("Monthly limit"));
        assert_eq!(limit.used, Some(7.5));
        assert_eq!(limit.limit, Some(20.0));
        assert_eq!(limit.remaining, Some(12.5));

        let credits = &row.windows[1];
        assert_eq!(credits.metric, Some(WindowMetric::Credits));
        assert_eq!(credits.used, Some(7.5));
        assert_eq!(credits.limit, Some(50.0));
        assert_eq!(credits.remaining, Some(42.5));
        assert_eq!(credits.used_percent, Some(15.0));

        let balance = row.balance.as_ref().expect("balance");
        assert_eq!(balance.amount, Some(42.5));
        assert_eq!(balance.currency.as_deref(), Some("USD"));
        assert_eq!(balance.all_time_spend, Some(7.5));
        assert_eq!(balance.month_spend, Some(7.5));
    }

    #[test]
    fn profiles_and_the_fixed_key_deduplicate_by_fingerprint() {
        let profile = profiles(json!({"Mine": {"apiKey": KEY, "enabled": true}}));
        let harness = harness(
            vec![
                ("providers/openrouter/apiKey", KEY.to_owned()),
                ("providers/openrouter/profiles", profile),
            ],
            vec![(200, KEY_BODY.to_owned()), (200, CREDITS_BODY.to_owned())],
        );
        let attempts = OPENROUTER.probe_accounts(&harness.context());
        // The profile and the fixed key are the same key: one account.
        assert_eq!(attempts.len(), 1);
        assert_eq!(attempts[0].provider.account_name, "Mine");
        assert_eq!(urls(&harness).len(), 2);
    }

    #[test]
    fn a_disabled_profile_and_a_reserved_name_are_skipped() {
        let profile = profiles(json!({
            "Off": {"apiKey": "or-off-key", "enabled": false},
            "environment": {"apiKey": "or-env-key", "enabled": true},
            "default (env)": {"apiKey": "or-env2-key", "enabled": true},
        }));
        let harness = harness(
            vec![("providers/openrouter/profiles", profile)],
            vec![(200, KEY_BODY.to_owned()), (200, CREDITS_BODY.to_owned())],
        );
        let attempts = OPENROUTER.probe_accounts(&harness.context());
        assert_eq!(attempts[0].provider.status, LimitStatus::NotConfigured);
        assert!(urls(&harness).is_empty());
    }

    #[test]
    fn a_failed_account_never_falls_back_to_another() {
        let profile = profiles(json!({
            "First": {"apiKey": PROFILE_KEY, "enabled": true},
        }));
        let harness = harness(
            vec![
                ("providers/openrouter/apiKey", KEY.to_owned()),
                ("providers/openrouter/profiles", profile),
            ],
            vec![
                // First account: both lanes rejected.
                (401, "{}".to_owned()),
                (401, "{}".to_owned()),
                // Second account: healthy.
                (200, KEY_BODY.to_owned()),
                (200, CREDITS_BODY.to_owned()),
            ],
        );
        let attempts = OPENROUTER.probe_accounts(&harness.context());
        assert_eq!(attempts.len(), 2);
        let first = &attempts[0].provider;
        assert_eq!(first.account_name, "First");
        assert_eq!(first.status, LimitStatus::Unauthorized);
        assert!(first.windows.is_empty());
        let second = &attempts[1].provider;
        assert_eq!(second.status, LimitStatus::Ok);
        assert_eq!(second.account_key, hash_key(&["openrouter", KEY]));
    }

    #[test]
    fn a_partial_success_is_ok() {
        let harness = harness(
            vec![("providers/openrouter/apiKey", KEY.to_owned())],
            vec![(403, "{}".to_owned()), (200, CREDITS_BODY.to_owned())],
        );
        let attempts = OPENROUTER.probe_accounts(&harness.context());
        let row = &attempts[0].provider;
        assert_eq!(row.status, LimitStatus::Ok);
        assert_eq!(row.windows.len(), 1);
        assert_eq!(row.windows[0].metric, Some(WindowMetric::Credits));
        assert!(
            row.balance.is_some(),
            "the credits lane still reports a balance"
        );
    }

    #[test]
    fn both_lanes_rate_limited_is_source_rate_limited() {
        let harness = harness(
            vec![("providers/openrouter/apiKey", KEY.to_owned())],
            vec![(429, "{}".to_owned()), (429, "{}".to_owned())],
        );
        let attempts = OPENROUTER.probe_accounts(&harness.context());
        assert_eq!(attempts[0].provider.status, LimitStatus::SourceRateLimited);
    }

    #[test]
    fn include_byok_adds_the_byok_counter() {
        let data = json!({
            "limit": 10,
            "limit_reset": "monthly",
            "usage_monthly": 4,
            "include_byok_in_limit": true,
            "byok_usage_monthly": 3
        });
        let window = key_limit_window(&data).expect("window");
        assert_eq!(window.used, Some(7.0));
        assert_eq!(window.remaining, Some(3.0));
        assert_eq!(window.used_percent, Some(70.0));
    }

    #[test]
    fn limit_remaining_wins_over_the_derived_spend() {
        let data = json!({
            "limit": 10,
            "limit_reset": "monthly",
            "usage_monthly": 4,
            "include_byok_in_limit": true,
            "byok_usage_monthly": 3,
            "limit_remaining": 8
        });
        let window = key_limit_window(&data).expect("window");
        assert_eq!(window.used, Some(2.0));
        assert_eq!(window.remaining, Some(8.0));
    }

    #[test]
    fn a_limit_without_counters_is_not_invented() {
        let data = json!({"limit": 10, "limit_reset": "monthly"});
        assert!(key_limit_window(&data).is_none());
        // Zero or negative is no limit at all.
        assert!(key_limit_window(&json!({"limit": 0})).is_none());
    }

    #[test]
    fn the_plan_labels_follow_the_key_flags() {
        assert_eq!(
            plan_label(&json!({"is_management_key": true})),
            "Management"
        );
        assert_eq!(plan_label(&json!({"is_free_tier": true})), "Free");
        assert_eq!(plan_label(&json!({"is_free_tier": false})), "Pay-as-you-go");
        assert_eq!(plan_label(&json!({})), "");
    }

    #[test]
    fn a_free_key_maps_the_free_plan_label() {
        let harness = harness(
            vec![("providers/openrouter/apiKey", KEY.to_owned())],
            vec![
                (
                    200,
                    r#"{"data":{"is_free_tier":true,"limit":0}}"#.to_owned(),
                ),
                (200, CREDITS_BODY.to_owned()),
            ],
        );
        let attempts = OPENROUTER.probe_accounts(&harness.context());
        assert_eq!(attempts[0].provider.plan_label, "Free");
    }

    #[test]
    fn no_configured_account_makes_no_request() {
        let harness = harness(vec![], vec![(200, KEY_BODY.to_owned())]);
        let attempts = OPENROUTER.probe_accounts(&harness.context());
        assert_eq!(attempts[0].provider.status, LimitStatus::NotConfigured);
        assert!(urls(&harness).is_empty());
    }

    #[test]
    fn a_cancelled_probe_makes_no_request() {
        let harness = harness(
            vec![("providers/openrouter/apiKey", KEY.to_owned())],
            vec![(200, KEY_BODY.to_owned())],
        );
        harness.cancel.store(true, Ordering::SeqCst);
        let attempts = OPENROUTER.probe_accounts(&harness.context());
        assert_eq!(attempts[0].provider.status, LimitStatus::Unavailable);
        assert!(urls(&harness).is_empty());
    }

    #[test]
    fn no_row_or_debug_output_carries_a_key() {
        let profile = profiles(json!({"Team": {"apiKey": PROFILE_KEY, "enabled": true}}));
        let harness = harness(
            vec![
                ("providers/openrouter/apiKey", KEY.to_owned()),
                ("providers/openrouter/profiles", profile),
            ],
            vec![
                (200, KEY_BODY.to_owned()),
                (200, CREDITS_BODY.to_owned()),
                (200, KEY_BODY.to_owned()),
                (200, CREDITS_BODY.to_owned()),
            ],
        );
        let attempts = OPENROUTER.probe_accounts(&harness.context());
        for attempt in &attempts {
            let json = serde_json::to_string(&attempt.provider).expect("json");
            let debug = format!("{attempt:?}");
            for secret in [KEY, PROFILE_KEY] {
                assert!(!json.contains(secret), "row leaked {secret}");
                assert!(!debug.contains(secret), "debug leaked {secret}");
            }
            assert!(!json.contains("Bearer"));
        }
    }

    #[test]
    fn the_profile_name_normalizer_refuses_addresses_and_urls() {
        assert_eq!(openrouter_profile_name("  Team  "), "Team");
        assert_eq!(openrouter_profile_name("Work.Main_1-x"), "Work.Main_1-x");
        assert_eq!(openrouter_profile_name("user@example.com"), "");
        assert_eq!(openrouter_profile_name("https://example.com"), "");
        assert_eq!(openrouter_profile_name("environment"), "");
        assert_eq!(openrouter_profile_name("Default (Env)"), "");
        assert_eq!(openrouter_profile_name("bad$name"), "");
        assert_eq!(openrouter_profile_name(""), "");
    }
}
