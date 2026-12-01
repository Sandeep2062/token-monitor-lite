//! Factory Droid quota provider.
//!
//! Ports `fetchFactoryLimits` (`providers/factory/limits.js`): an API key is
//! exchanged for the account identity at `/api/app/auth/me`, then the token
//! rate-limit billing at `/api/billing/limits`. When the account still answers
//! the older subscription-usage shape instead, that shape is read as the
//! fallback the reference keeps for its own working integration.
//!
//! Two credential lanes exist upstream — a configured `factoryApiKey` and the
//! key Droid itself writes into `~/.factory/.env`. Only the first is a keyring
//! lane here (spec §2.1.3: no credential file reading), so the `droid-env`
//! discovery is deliberately not ported. The `droid` client's usage reader is
//! unrelated and untouched; its catalog mapping to `factory` is preserved.
//!
//! Windows are `session` (5-hour), `weekly` and `billing` (monthly, duration-less
//! by the reference's own choice), plus an optional `Core` pool as
//! `additional` windows. A balance, when the account reports one, is an
//! uncapped `credits` window.

use serde_json::Value;

use super::{
    CredentialLane, LimitProvider, ProbeContext, ProviderFixture, ProviderMeta, hash_key,
    number_or_null, percent_round3, secret_text, status_for_http, transport_status,
};
use crate::limits::provider::{LimitSource, LimitsProvider, ProviderBalance};
use crate::limits::status::LimitStatus;
use crate::limits::store::Attempt;
use crate::limits::transport::{HttpRequest, ProbeEndpoint, ProbeResponse};
use crate::limits::window::Window;

const API_BASE: &str = "https://api.factory.ai";
const APP_BASE: &str = "https://app.factory.ai";
const AUTH_PATH: &str = "/api/app/auth/me";
const LIMITS_PATH: &str = "/api/billing/limits";
const LEGACY_USAGE_PATH: &str = "/api/organization/subscription/usage";

const FACTORY_ENDPOINT: ProbeEndpoint = ProbeEndpoint {
    provider: "factory",
    url: "https://api.factory.ai/api/billing/limits",
    credential: "providers/factory/apiKey",
};

const FIXTURES: &[ProviderFixture] = &[
    ProviderFixture {
        name: "success",
        status: 200,
        body: r#"{"usesTokenRateLimitsBilling":true,"limits":{"standard":{"fiveHour":{"usedPercent":12.5,"secondsRemaining":3600},"weekly":{"usedPercent":40,"windowEnd":"2026-11-20T00:00:00Z"},"monthly":{"usedPercent":7.25}}}}"#,
    },
    ProviderFixture {
        name: "unauthorized",
        status: 401,
        body: "{}",
    },
    ProviderFixture {
        name: "malformed",
        status: 200,
        body: "not json",
    },
];

#[derive(Clone, Copy, Debug, Default)]
pub struct FactoryProvider;

pub static FACTORY: FactoryProvider = FactoryProvider;

/// The 5-hour window the reference labels and bounds.
const SESSION_MINUTES: u64 = 300;
const WEEKLY_MINUTES: u64 = 10_080;

/// The largest allowance the reference will trust, in tokens.
///
/// Beyond this the field is a sentinel rather than a quota, so a ratio is used
/// instead of a division that would report a nonsense percentage.
const MAX_TRUSTED_ALLOWANCE: f64 = 1_000_000_000_000.0;

/// One window of a token-rate-limit pool, or `None` when it carries no reading.
///
/// `secondsRemaining` is converted against `now_ms`; `windowEnd` is used only
/// when it is an instant still in the future. A window whose end has passed with
/// no countdown is reported at 0% — the reference resets it rather than leaving
/// a spent window looking full.
fn pool_window(
    window: Option<&Value>,
    kind: crate::limits::window::WindowKind,
    label: &str,
    window_minutes: Option<u64>,
    now_ms: i64,
    additional: bool,
    limit_id: Option<&str>,
) -> Option<Window> {
    let window = window?;
    let used_percent = number_or_null(&window["usedPercent"])?;
    let seconds_remaining = number_or_null(&window["secondsRemaining"]);
    let window_end = window["windowEnd"].as_str().and_then(factory_instant);
    let reset_from_remaining =
        seconds_remaining
            .filter(|seconds| *seconds > 0.0)
            .and_then(|seconds| {
                let millis = (now_ms as f64) + (seconds * 1000.0);
                chrono::DateTime::from_timestamp_millis(millis as i64)
                    .map(|instant| instant.to_rfc3339_opts(chrono::SecondsFormat::Millis, true))
            });
    let resets_at = reset_from_remaining.clone().or_else(|| {
        window_end
            .as_deref()
            .filter(|end| {
                crate::limits::window::parse_instant_ms(end).is_some_and(|ms| ms > now_ms)
            })
            .map(str::to_owned)
    });
    let stale_expired = window_end.is_some()
        && reset_from_remaining.is_none()
        && seconds_remaining.is_none()
        && window_end
            .as_deref()
            .and_then(crate::limits::window::parse_instant_ms)
            .is_some_and(|ms| ms <= now_ms);

    let mut out = Window::new(kind);
    out.label = Some(label.to_owned());
    out.used_percent = Some(percent_round3(if stale_expired {
        0.0
    } else {
        used_percent
    }));
    out.window_minutes = window_minutes;
    out.resets_at = resets_at;
    out.additional = additional;
    out.limit_id = limit_id.map(str::to_owned);
    Some(out)
}

/// A Factory instant: RFC 3339, or a decimal epoch as the app also sends.
fn factory_instant(value: &str) -> Option<String> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Ok(instant) = chrono::DateTime::parse_from_rfc3339(trimmed) {
        return Some(
            instant
                .with_timezone(&chrono::Utc)
                .to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
        );
    }
    // A window end arrives as a numeric string in the app's own client.
    let trailing = trimmed.parse::<f64>().ok()?;
    if !trailing.is_finite() || trailing <= 0.0 {
        return None;
    }
    let millis = if trailing.abs() < 20_000_000_000.0 {
        trailing * 1000.0
    } else {
        trailing
    };
    chrono::DateTime::from_timestamp_millis(millis as i64)
        .map(|instant| instant.to_rfc3339_opts(chrono::SecondsFormat::Millis, true))
}

/// One billing pool: the canonical `standard` set and the optional `core` set.
fn append_pool(
    windows: &mut Vec<Window>,
    pool: Option<&Value>,
    prefix: Option<&str>,
    additional: bool,
    now_ms: i64,
) {
    let Some(pool) = pool.filter(|pool| pool.is_object()) else {
        return;
    };
    if additional {
        // An `additional` pool is only published when it actually reports
        // something; an empty object beside a healthy `standard` set is noise.
        let reports = ["fiveHour", "weekly", "monthly"].iter().any(|field| {
            let entry = &pool[*field];
            number_or_null(&entry["usedPercent"]).is_some_and(|percent| percent > 0.0)
                || !entry["windowEnd"].is_null()
                || !entry["secondsRemaining"].is_null()
        });
        if !reports {
            return;
        }
    }
    let name = |suffix: &str| match prefix {
        Some(prefix) => format!("{prefix} {suffix}"),
        None => suffix.to_owned(),
    };
    let limit = |suffix: &str| match prefix {
        Some(prefix) => format!("factory-{}-{suffix}", prefix.to_ascii_lowercase()),
        None => format!("factory-{suffix}"),
    };
    for (field, kind, label, minutes, suffix) in [
        (
            "fiveHour",
            crate::limits::window::WindowKind::Session,
            name("5-hour"),
            Some(SESSION_MINUTES),
            "5h",
        ),
        (
            "weekly",
            crate::limits::window::WindowKind::Weekly,
            name("Weekly"),
            Some(WEEKLY_MINUTES),
            "weekly",
        ),
        (
            "monthly",
            crate::limits::window::WindowKind::Billing,
            name("Monthly"),
            None,
            "monthly",
        ),
    ] {
        if let Some(window) = pool_window(
            Some(&pool[field]),
            kind,
            &label,
            minutes,
            now_ms,
            additional,
            Some(&limit(suffix)),
        ) {
            windows.push(window);
        }
    }
}

/// The current token-rate-limit billing shape, or `None` when the account does
/// not use it.
pub(crate) fn parse_token_rate_limits(
    body: &Value,
    now_ms: i64,
) -> Option<(Vec<Window>, Option<ProviderBalance>)> {
    if body["usesTokenRateLimitsBilling"].as_bool() != Some(true) {
        return None;
    }
    let limits = body.get("limits")?;
    let standard = limits.get("standard")?;
    if !standard.is_object() {
        return None;
    }
    let mut windows = Vec::new();
    append_pool(&mut windows, Some(standard), None, false, now_ms);
    append_pool(&mut windows, limits.get("core"), Some("Core"), true, now_ms);

    let balance = number_or_null(&body["extraUsageBalanceCents"]).map(|cents| ProviderBalance {
        amount: Some((cents.max(0.0) / 100.0 * 1000.0).round() / 1000.0),
        currency: Some("USD".to_owned()),
        ..ProviderBalance::default()
    });
    Some((windows, balance))
}

/// The older subscription shape, read the way the reference's fallback does.
///
/// `ratio` is trusted when it is a plausible fraction, unless it is exactly 0
/// while a reliable allowance says usage happened. Otherwise the pair
/// `userTokens`/`totalAllowance` decides, and a bare ratio is read as a
/// percentage only when no allowance is usable.
fn legacy_percent(bucket: &Value) -> Option<f64> {
    let used = number_or_null(&bucket["userTokens"]);
    let allowance = number_or_null(&bucket["totalAllowance"]);
    let ratio = number_or_null(&bucket["usedRatio"]);
    let allowance_reliable =
        allowance.is_some_and(|limit| limit > 0.0 && limit <= MAX_TRUSTED_ALLOWANCE);
    if let Some(ratio) = ratio
        && (-0.001..=1.001).contains(&ratio)
        && !(ratio == 0.0 && used.is_some_and(|used| used > 0.0) && allowance_reliable)
    {
        return Some(percent_round3(ratio * 100.0));
    }
    if allowance_reliable && let (Some(used), Some(limit)) = (used, allowance) {
        return Some(percent_round3((used / limit) * 100.0));
    }
    if !allowance_reliable
        && let Some(ratio) = ratio
        && (-0.1..=100.1).contains(&ratio)
    {
        return Some(percent_round3(ratio));
    }
    None
}

pub(crate) fn parse_legacy_usage(body: &Value) -> Vec<Window> {
    let Some(usage) = body.get("usage").filter(|usage| usage.is_object()) else {
        return Vec::new();
    };
    let resets_at = usage["endDate"].as_str().and_then(factory_instant);
    let mut windows = Vec::new();
    for (field, label, limit_id) in [
        ("standard", "Standard", "factory-standard"),
        ("premium", "Premium", "factory-premium"),
    ] {
        let bucket = &usage[field];
        let Some(used_percent) = legacy_percent(bucket).filter(|percent| percent.is_finite())
        else {
            continue;
        };
        let mut window = Window::new(crate::limits::window::WindowKind::Billing);
        window.label = Some(label.to_owned());
        window.limit_id = Some(limit_id.to_owned());
        window.used_percent = Some(used_percent);
        if let Some(used) = number_or_null(&bucket["userTokens"]).filter(|used| used.is_finite()) {
            window.used = Some(used.max(0.0));
        }
        if let Some(limit) = number_or_null(&bucket["totalAllowance"])
            .filter(|limit| *limit > 0.0 && *limit <= MAX_TRUSTED_ALLOWANCE)
        {
            window.limit = Some(limit);
        }
        window.resets_at = resets_at.clone();
        windows.push(window);
    }
    windows
}

/// The identity and plan an account's own profile reports.
fn identity(auth: &Value, api_key: &str, fallback_user_id: &str) -> ProviderMeta {
    let profile = &auth["userProfile"];
    let organization = &auth["organization"];
    let user_id = profile["id"]
        .as_str()
        .or_else(|| profile["workosUser"]["id"].as_str())
        .unwrap_or(fallback_user_id)
        .trim()
        .to_owned();
    let email = profile["email"]
        .as_str()
        .or_else(|| profile["workosUser"]["email"].as_str())
        .unwrap_or("")
        .trim()
        .to_owned();
    let name = organization["name"]
        .as_str()
        .or_else(|| organization["fullName"].as_str())
        .unwrap_or("")
        .trim()
        .to_owned();
    let plan = organization["subscription"]["orbSubscription"]["plan"]["name"]
        .as_str()
        .unwrap_or("");
    let tier = organization["subscription"]["factoryTier"]
        .as_str()
        .unwrap_or("");
    let plan_label = plan_label(plan, tier);
    ProviderMeta {
        account_key: hash_key(&[
            "factory",
            if user_id.is_empty() {
                api_key
            } else {
                &user_id
            },
        ]),
        account_label: plan_label.clone(),
        account_name: name,
        account_email: email,
        plan_label,
        source: Some(LimitSource::Api),
        updated_at: None,
    }
}

/// The plan label: the subscription plan name, else the tier, titled.
fn plan_label(plan: &str, tier: &str) -> String {
    let raw = [plan, tier]
        .into_iter()
        .map(str::trim)
        .find(|value| !value.is_empty())
        .unwrap_or("");
    if raw.is_empty() || raw.contains('@') {
        return String::new();
    }
    let cleaned = raw
        .replace(['_', '-'], " ")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase();
    if cleaned.is_empty() {
        return String::new();
    }
    cleaned
        .split(' ')
        .take(3)
        .map(|word| {
            if ["ai", "api", "gpt"].contains(&word) {
                word.to_uppercase()
            } else {
                let mut characters = word.chars();
                match characters.next() {
                    Some(first) => first.to_uppercase().collect::<String>() + characters.as_str(),
                    None => String::new(),
                }
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// One authenticated JSON GET against Factory.
fn factory_get(ctx: &ProbeContext<'_>, url: &str, token: &str) -> Result<Value, LimitStatus> {
    let request = HttpRequest::get("factory", url)
        .with_header("authorization", format!("Bearer {token}"))
        .with_header("accept", "application/json")
        .with_header("content-type", "application/json")
        .with_header("origin", APP_BASE)
        .with_header("referer", format!("{APP_BASE}/"))
        .with_header("x-factory-client", "web-app");
    let response: ProbeResponse = ctx
        .transport
        .request(&request, ctx.deadline.deadline())
        .map_err(transport_status)?;
    if !response.is_success() {
        return Err(status_for_http(response.status));
    }
    serde_json::from_str(&response.body).map_err(|_| LimitStatus::Unavailable)
}

/// One row, from whichever billing shape the account answered.
fn factory_row(ctx: &ProbeContext<'_>, token: &str) -> Attempt {
    let account_key = hash_key(&["factory", token]);
    let mut last_error: Option<LimitStatus> = None;
    let mut rate_limited: Option<LimitStatus> = None;
    let mut unauthorized: Option<LimitStatus> = None;

    // The app host is tried after the API host because the reference does the
    // same: a Droid install authenticated against the web origin still answers.
    for base in [API_BASE, APP_BASE] {
        if ctx.is_cancelled() {
            break;
        }
        let auth = match factory_get(ctx, &format!("{base}{AUTH_PATH}"), token) {
            Ok(auth) => auth,
            Err(status) => {
                if status == LimitStatus::SourceRateLimited || status == LimitStatus::RateLimited {
                    rate_limited.get_or_insert(status);
                } else if status == LimitStatus::Unauthorized {
                    unauthorized.get_or_insert(status);
                }
                last_error = Some(status);
                continue;
            }
        };

        // The limits read is enrichment: a failure keeps the status it earned
        // and still lets the legacy ladder answer.
        let limits_body = factory_get(ctx, &format!("{API_BASE}{LIMITS_PATH}"), token);
        let limits_body = match limits_body {
            Ok(body) => Some(body),
            Err(status) => {
                if status == LimitStatus::SourceRateLimited || status == LimitStatus::RateLimited {
                    rate_limited.get_or_insert(status);
                } else if status == LimitStatus::Unauthorized {
                    unauthorized.get_or_insert(status);
                }
                last_error = Some(status);
                None
            }
        };

        let now_ms = ctx.effective_now_ms();
        let mut usage = limits_body
            .as_ref()
            .and_then(|body| parse_token_rate_limits(body, now_ms));
        if usage.is_none() {
            let user_id = auth["userProfile"]["id"]
                .as_str()
                .or_else(|| auth["userProfile"]["workosUser"]["id"].as_str())
                .unwrap_or("")
                .trim()
                .to_owned();
            let url = if user_id.is_empty() {
                format!("{base}{LEGACY_USAGE_PATH}?useCache=true")
            } else {
                format!(
                    "{base}{LEGACY_USAGE_PATH}?useCache=true&userId={}",
                    urlencode(&user_id)
                )
            };
            match factory_get(ctx, &url, token) {
                Ok(body) => {
                    let legacy_user = body["userId"].as_str().unwrap_or("").trim().to_owned();
                    usage = Some((parse_legacy_usage(&body), None));
                    let meta = identity(&auth, token, &legacy_user);
                    return finish_row(ctx, meta, usage.expect("assigned"), &account_key);
                }
                Err(status) => {
                    if status == LimitStatus::SourceRateLimited
                        || status == LimitStatus::RateLimited
                    {
                        rate_limited.get_or_insert(status);
                    } else if status == LimitStatus::Unauthorized {
                        unauthorized.get_or_insert(status);
                    }
                    last_error = Some(status);
                    continue;
                }
            }
        }

        if let Some((windows, balance)) = usage {
            if windows.is_empty()
                && balance.is_none()
                && let Some(status) = rate_limited
            {
                last_error = Some(status);
                continue;
            }
            let meta = identity(&auth, token, "");
            return finish_row(ctx, meta, (windows, balance), &account_key);
        }
    }

    let status = rate_limited
        .or(unauthorized)
        .or(last_error)
        .unwrap_or(LimitStatus::Unavailable);
    let mut row = LimitsProvider::new("factory", status, LimitSource::Api);
    row.account_key = account_key;
    row.updated_at = Some(ctx.updated_at_iso());
    Attempt::new(ctx.meta.apply(row))
}

/// Build the successful row from a mapped pool set.
fn finish_row(
    ctx: &ProbeContext<'_>,
    meta: ProviderMeta,
    (windows, balance): (Vec<Window>, Option<ProviderBalance>),
    fallback_key: &str,
) -> Attempt {
    let mut row = LimitsProvider::new("factory", LimitStatus::Ok, LimitSource::Api);
    row.account_key = meta.account_key.clone();
    row.account_label = meta.account_label.clone();
    row.account_name = meta.account_name.clone();
    row.account_email = meta.account_email.clone();
    row.plan_label = meta.plan_label.clone();
    if windows.is_empty() && balance.is_none() {
        row.status = LimitStatus::Unavailable;
    }
    if row.account_key.is_empty() {
        row.account_key = fallback_key.to_owned();
    }
    row.updated_at = Some(ctx.updated_at_iso());
    row.windows = windows;
    row.balance = balance;
    Attempt::new(ctx.meta.apply(row))
}

/// Percent-encode the one query value the legacy route takes.
fn urlencode(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for byte in value.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(byte as char)
            }
            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }
    out
}

impl LimitProvider for FactoryProvider {
    fn id(&self) -> &'static str {
        "factory"
    }

    fn credential_lane(&self) -> CredentialLane {
        CredentialLane::fixed("api", LimitSource::Api, "providers/factory/apiKey")
    }

    fn endpoint(&self) -> ProbeEndpoint {
        FACTORY_ENDPOINT
    }

    fn normalize(&self, payload: &Value, meta: &ProviderMeta) -> Option<Attempt> {
        let now_ms = meta
            .updated_at
            .as_deref()
            .and_then(crate::limits::window::parse_instant_ms)
            .unwrap_or(0);
        let (windows, balance) = match parse_token_rate_limits(payload, now_ms) {
            Some(parsed) => parsed,
            None => (parse_legacy_usage(payload), None),
        };
        if windows.is_empty() && balance.is_none() {
            return None;
        }
        let mut row = LimitsProvider::new("factory", LimitStatus::Ok, LimitSource::Api);
        row.windows = windows;
        row.balance = balance;
        Some(Attempt::new(meta.apply(row)))
    }

    fn fixtures(&self) -> &'static [ProviderFixture] {
        FIXTURES
    }

    fn probe_accounts(&self, ctx: &ProbeContext<'_>) -> Vec<Attempt> {
        let lane = self.credential_lane();
        let ids = vec![lane.credential_id(self.id())];
        let attempt = super::probe_with_credentials(ctx, self.id(), lane, &ids, |secrets| {
            let Some(token) = secret_text(secrets.first().copied().flatten()) else {
                return super::failure(
                    self.id(),
                    LimitStatus::NotConfigured,
                    lane.source,
                    ctx.meta,
                );
            };
            factory_row(ctx, &token)
        });
        vec![attempt]
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::limits::providers::testkit::Harness;
    use crate::limits::window::WindowKind;

    const TOKEN: &str = "fk-test-key";

    fn harness(responses: Vec<(u16, String)>) -> Harness {
        Harness::new(&[("providers/factory/apiKey", TOKEN)], responses)
    }

    const AUTH_BODY: &str = r#"{"userProfile":{"id":"user-1","email":"a@example.com"},"organization":{"name":"Acme","subscription":{"orbSubscription":{"plan":{"name":"pro"}}}}}"#;

    #[test]
    fn a_token_rate_limited_account_maps_three_windows() {
        let context = harness(vec![
            (200, AUTH_BODY.to_owned()),
            (
                200,
                r#"{"usesTokenRateLimitsBilling":true,"limits":{"standard":{"fiveHour":{"usedPercent":12.5,"secondsRemaining":3600},"weekly":{"usedPercent":40},"monthly":{"usedPercent":7.25}}}}"#
                    .to_owned(),
            ),
        ]);
        let attempts = FACTORY.probe_accounts(&context.context());
        assert_eq!(attempts.len(), 1);
        let row = &attempts[0].provider;
        assert_eq!(row.status, LimitStatus::Ok);
        assert_eq!(row.windows.len(), 3);
        assert_eq!(row.windows[0].kind, WindowKind::Session);
        assert_eq!(row.windows[0].used_percent, Some(12.5));
        assert_eq!(row.windows[0].window_minutes, Some(300));
        assert!(row.windows[0].resets_at.is_some());
        assert_eq!(row.windows[1].kind, WindowKind::Weekly);
        assert_eq!(row.windows[2].kind, WindowKind::Billing);
        assert_eq!(row.plan_label, "Pro");
        assert_eq!(row.account_email, "a@example.com");
        assert_eq!(row.account_key, hash_key(&["factory", "user-1"]));
    }

    #[test]
    fn an_expired_window_reports_zero_rather_than_staying_full() {
        let now = 1_794_744_000_000_i64;
        let body: Value = serde_json::from_str(
            r#"{"usesTokenRateLimitsBilling":true,"limits":{"standard":{"fiveHour":{"usedPercent":80,"windowEnd":"2026-11-15T12:00:00.000Z"}}}}"#,
        )
        .expect("json");
        let (windows, _) = parse_token_rate_limits(&body, now).expect("parsed");
        assert_eq!(windows.len(), 1);
        assert_eq!(windows[0].used_percent, Some(0.0));
        assert_eq!(windows[0].resets_at, None);
    }

    #[test]
    fn a_future_window_end_is_the_reset() {
        let now = 1_794_744_000_000_i64;
        let body: Value = serde_json::from_str(
            r#"{"usesTokenRateLimitsBilling":true,"limits":{"standard":{"weekly":{"usedPercent":5,"windowEnd":"2026-11-20T00:00:00Z"}}}}"#,
        )
        .expect("json");
        let (windows, _) = parse_token_rate_limits(&body, now).expect("parsed");
        assert_eq!(
            windows[0].resets_at.as_deref(),
            Some("2026-11-20T00:00:00.000Z")
        );
    }

    #[test]
    fn a_core_pool_rides_as_additional_windows() {
        let body: Value = serde_json::from_str(
            r#"{"usesTokenRateLimitsBilling":true,"limits":{"standard":{"fiveHour":{"usedPercent":1}},"core":{"fiveHour":{"usedPercent":50},"weekly":{"usedPercent":60}}}}"#,
        )
        .expect("json");
        let (windows, _) = parse_token_rate_limits(&body, 0).expect("parsed");
        assert_eq!(windows.len(), 3);
        assert!(windows.iter().any(|window| window.additional));
        let core = windows
            .iter()
            .find(|window| window.label.as_deref() == Some("Core 5-hour"))
            .expect("core window");
        assert!(core.additional);
        assert_eq!(core.limit_id.as_deref(), Some("factory-core-5h"));
    }

    #[test]
    fn an_empty_core_pool_is_not_published() {
        let body: Value = serde_json::from_str(
            r#"{"usesTokenRateLimitsBilling":true,"limits":{"standard":{"fiveHour":{"usedPercent":1}},"core":{}}}"#,
        )
        .expect("json");
        let (windows, _) = parse_token_rate_limits(&body, 0).expect("parsed");
        assert_eq!(windows.len(), 1);
    }

    #[test]
    fn the_extra_usage_balance_becomes_usd() {
        let body: Value = serde_json::from_str(
            r#"{"usesTokenRateLimitsBilling":true,"limits":{"standard":{"fiveHour":{"usedPercent":1}}},"extraUsageBalanceCents":1234}"#,
        )
        .expect("json");
        let (_, balance) = parse_token_rate_limits(&body, 0).expect("parsed");
        let balance = balance.expect("balance");
        assert_eq!(balance.amount, Some(12.34));
        assert_eq!(balance.currency.as_deref(), Some("USD"));
    }

    #[test]
    fn the_legacy_shape_maps_standard_and_premium() {
        let windows = parse_legacy_usage(&serde_json::from_str(
            r#"{"usage":{"standard":{"userTokens":250,"totalAllowance":1000,"usedRatio":0.25},"premium":{"userTokens":10,"totalAllowance":100,"usedRatio":0.1},"endDate":"2026-12-01T00:00:00Z"}}"#,
        )
        .expect("json"));
        assert_eq!(windows.len(), 2);
        assert_eq!(windows[0].used_percent, Some(25.0));
        assert_eq!(windows[0].used, Some(250.0));
        assert_eq!(windows[0].limit, Some(1000.0));
        assert_eq!(windows[1].used_percent, Some(10.0));
        assert_eq!(
            windows[0].resets_at.as_deref(),
            Some("2026-12-01T00:00:00.000Z")
        );
    }

    #[test]
    fn a_zero_ratio_with_real_usage_falls_through_to_the_pair() {
        // The reference refuses a ratio of exactly 0 when a usable allowance says
        // usage happened; the `userTokens` pair is the honest answer.
        let windows = parse_legacy_usage(
            &serde_json::from_str(
                r#"{"usage":{"standard":{"userTokens":500,"totalAllowance":1000,"usedRatio":0}}}"#,
            )
            .expect("json"),
        );
        assert_eq!(windows[0].used_percent, Some(50.0));
    }

    #[test]
    fn an_untrustworthy_allowance_uses_the_ratio_as_a_percentage() {
        let windows = parse_legacy_usage(&serde_json::from_str(
            r#"{"usage":{"standard":{"userTokens":1,"totalAllowance":2000000000000,"usedRatio":42}}}"#,
        )
        .expect("json"));
        assert_eq!(windows[0].used_percent, Some(42.0));
        assert_eq!(windows[0].limit, None);
    }

    #[test]
    fn a_missing_credential_makes_no_request() {
        let context = Harness::new(&[], vec![(200, "{}".to_owned())]);
        let attempts = FACTORY.probe_accounts(&context.context());
        assert_eq!(attempts[0].provider.status, LimitStatus::NotConfigured);
        assert!(context.transport.recorded_requests().is_empty());
    }

    #[test]
    fn a_rejected_key_is_unauthorized_and_never_falls_back_to_another_account() {
        let context = harness(vec![(401, "{}".to_owned()), (401, "{}".to_owned())]);
        let attempts = FACTORY.probe_accounts(&context.context());
        let row = &attempts[0].provider;
        assert_eq!(row.status, LimitStatus::Unauthorized);
        assert!(row.windows.is_empty());
        // The key identifies the account even when the request was refused.
        assert_eq!(row.account_key, hash_key(&["factory", TOKEN]));
    }

    #[test]
    fn a_429_is_rate_limited_rather_than_unavailable() {
        let context = harness(vec![(429, "{}".to_owned()), (429, "{}".to_owned())]);
        let attempts = FACTORY.probe_accounts(&context.context());
        assert_eq!(attempts[0].provider.status, LimitStatus::SourceRateLimited);
    }

    #[test]
    fn the_endpoint_and_lane_agree() {
        assert_eq!(FACTORY.endpoint().provider, "factory");
        assert_eq!(
            FACTORY.credential_lane().credential_id("factory"),
            FACTORY.endpoint().credential_id()
        );
        assert_eq!(FACTORY.credential_lane().source, LimitSource::Api);
    }

    #[test]
    fn a_row_never_carries_the_key() {
        let context = harness(vec![
            (200, AUTH_BODY.to_owned()),
            (
                200,
                r#"{"usesTokenRateLimitsBilling":true,"limits":{"standard":{"fiveHour":{"usedPercent":1}}}}"#
                    .to_owned(),
            ),
        ]);
        let attempts = FACTORY.probe_accounts(&context.context());
        let rendered = serde_json::to_string(&attempts[0].provider).expect("json");
        let debug = format!("{:?}", attempts[0]);
        assert!(!rendered.contains(TOKEN), "row leaked the key");
        assert!(!debug.contains(TOKEN), "debug leaked the key");
    }
}
