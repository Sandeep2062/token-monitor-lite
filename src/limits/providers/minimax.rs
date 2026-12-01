//! MiniMax quota provider.
//!
//! Ports `fetchMinimaxApiLimits` (`providers/minimax/limits.js`) for the API-key
//! lane: the Token Plan coding quota, its legacy endpoint, and the pay-as-you-go
//! cash balance with the optional spend rollups. The MiniMax Code OAuth lane is
//! deliberately not ported — this build reads only the keyring and never the
//! `mcode` credential files (spec §3) — and a configured key never falls back to
//! another account or to a local CLI on failure.

use serde_json::Value;

use super::{
    CredentialLane, LimitProvider, ProbeContext, ProviderFixture, ProviderMeta,
    ProviderProbeSettings, clean_secret, credential_error_status, failure, hash_key,
    number_or_null, status_for_http,
};
use crate::limits::provider::{LimitSource, LimitsProvider, ProviderBalance};
use crate::limits::status::LimitStatus;
use crate::limits::store::Attempt;
use crate::limits::transport::{HttpRequest, ProbeEndpoint};
use crate::limits::window::{Window, WindowKind, WindowMetric};

/// The international origin.
const MINIMAX_ORIGIN_EN: &str = "https://api.minimax.io";
/// The China origin.
const MINIMAX_ORIGIN_CN: &str = "https://api.minimaxi.com";

const MINIMAX_BALANCE_PATH: &str = "/account/query_balance";
const MINIMAX_AMOUNT_PATH: &str = "/account/amount";
const MINIMAX_TOKEN_PLAN_PATH: &str = "/v1/token_plan/remains";
const MINIMAX_LEGACY_PATH: &str = "/v1/api/openplatform/coding_plan/remains";

/// The fixed query the cash-spend endpoint needs; periods add a date range.
const MINIMAX_SPEND_PARAMS: &str = "page=1&limit=10&aggregate=true";

const MINIMAX_WINDOW_MINUTES_5H: u64 = 5 * 60;
const MINIMAX_WINDOW_MINUTES_WEEKLY: u64 = 7 * 24 * 60;

/// The statuses the account list must skip, matching `normalizeNamedProfileName`
/// with `reservedNames: ['environment']`.
const MINIMAX_RESERVED_PROFILE_NAMES: [&str; 4] =
    ["environment", "__proto__", "prototype", "constructor"];

/// The Token Plan endpoint, used by the trait's single-request default.
pub(crate) const MINIMAX_TOKEN_PLAN_ENDPOINT: ProbeEndpoint = ProbeEndpoint {
    provider: "minimax",
    url: "https://api.minimax.io/v1/token_plan/remains",
    credential: "providers/minimax/apiKey",
};

const FIXTURES: &[ProviderFixture] = &[
    ProviderFixture {
        name: "success",
        status: 200,
        body: r#"{"base_resp":{"status_code":0},"data":{"model_remains":[{"model_name":"general","current_interval_remaining_percent":"75","current_interval_status":1,"end_time":1794744000000,"current_weekly_remaining_percent":40,"current_weekly_status":1,"weekly_end_time":1795348800000}]}}"#,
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
pub struct MinimaxProvider;

pub static MINIMAX: MinimaxProvider = MinimaxProvider;

/// One configured account: a profile name (`"default"` for the legacy key), the
/// key itself, and the normalized billing mode and region selection.
#[derive(Clone, PartialEq)]
pub(crate) struct MinimaxAccount {
    pub name: String,
    pub api_key: String,
    pub billing_mode: &'static str,
    pub api_region: String,
}

impl std::fmt::Debug for MinimaxAccount {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("MinimaxAccount")
            .field("name", &self.name)
            .field("api_key", &"[redacted]")
            .field("billing_mode", &self.billing_mode)
            .field("api_region", &self.api_region)
            .finish()
    }
}

/// `minimaxRegion`: the caller's region selection, normalized.
///
/// The reference accepts the two canonical values, their common spellings and
/// the origin hostnames; anything else is `auto` and asks for a region probe.
pub(crate) fn minimax_region(raw: &str) -> &'static str {
    let value = raw.trim().to_lowercase();
    match value.as_str() {
        "cn" | "minimaxi.com" | "api.minimaxi.com" => "cn",
        "intl" | "en" | "global" | "international" | "minimax.io" | "api.minimax.io" => "intl",
        _ => "auto",
    }
}

/// `normalizeMinimaxBillingMode`: `api` is the pay-as-you-go wallet, everything
/// else is the Token Plan.
pub(crate) fn minimax_billing_mode(raw: &str) -> &'static str {
    if raw.trim().to_lowercase() == "api" {
        "api"
    } else {
        "token-plan"
    }
}

/// `normalizeMinimaxRegionSetting`: a blank setting stays blank so the runtime
/// can still treat the choice as implicit.
fn normalize_minimax_region_setting(value: &str) -> String {
    if value.trim().is_empty() {
        return String::new();
    }
    minimax_region(value).to_owned()
}

/// `minimaxRegionOrder`: the regions a probe tries, in order.
///
/// A remembered region is only consulted for `auto`; it is the spelling the
/// caller pinned, so a stored `cn` is tried before `en` rather than after.
pub(crate) fn minimax_region_order(configured: &str, remembered: &str) -> Vec<&'static str> {
    match minimax_region(configured) {
        "cn" => vec!["cn"],
        "intl" => vec!["en"],
        _ => {
            let remembered = remembered.trim().to_lowercase();
            if remembered == "cn" {
                vec!["cn", "en"]
            } else {
                vec!["en", "cn"]
            }
        }
    }
}

/// The origin for a normalized region.
fn minimax_origin(region: &str) -> &'static str {
    if region == "cn" {
        MINIMAX_ORIGIN_CN
    } else {
        MINIMAX_ORIGIN_EN
    }
}

/// The wallet currency follows the region: CNY on the China host, USD elsewhere.
fn minimax_balance_currency(region: &str) -> &'static str {
    if region == "cn" { "CNY" } else { "USD" }
}

/// `normalizeNamedProfileName`, restricted to the separators the reference's
/// Unicode class allows. The built-in reserved names and `environment` are
/// refused, so a profile can never claim the environment sentinel.
pub(crate) fn minimax_profile_name(value: &str) -> String {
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
    if MINIMAX_RESERVED_PROFILE_NAMES.contains(&reserved.as_str()) {
        return String::new();
    }
    collapsed
}

/// `configuredMinimaxAccounts`: the deduplicated account list.
///
/// Profiles come first, in stored order, and a disabled profile still records
/// its key so the legacy key cannot claim the same account. The fixed
/// `minimaxApiKey` then becomes `"default"` when no profile already holds it.
pub(crate) fn configured_minimax_accounts(
    profiles: Option<&Value>,
    legacy_key: &str,
    settings: &ProviderProbeSettings,
) -> Vec<MinimaxAccount> {
    let mut accounts: Vec<MinimaxAccount> = Vec::new();
    let mut seen: Vec<String> = Vec::new();
    if let Some(profiles) = profiles.and_then(Value::as_object) {
        for (raw_name, profile) in profiles {
            let name = minimax_profile_name(raw_name);
            let api_key = profile
                .get("apiKey")
                .and_then(Value::as_str)
                .map(clean_secret)
                .unwrap_or_default();
            if name.is_empty() || api_key.is_empty() {
                continue;
            }
            let fingerprint = hash_key(&["minimax", api_key.as_str()]);
            if seen.contains(&fingerprint) {
                continue;
            }
            // A disabled entry still takes the key: it precedes the fallback.
            seen.push(fingerprint);
            if profile.get("enabled") == Some(&Value::Bool(false)) {
                continue;
            }
            accounts.push(MinimaxAccount {
                name,
                api_key,
                billing_mode: minimax_billing_mode(
                    profile
                        .get("billingMode")
                        .and_then(Value::as_str)
                        .unwrap_or(""),
                ),
                api_region: normalize_minimax_region_setting(
                    profile
                        .get("apiRegion")
                        .and_then(Value::as_str)
                        .unwrap_or(""),
                ),
            });
        }
    }
    let legacy = clean_secret(legacy_key);
    if !legacy.is_empty() {
        let fingerprint = hash_key(&["minimax", legacy.as_str()]);
        if !seen.contains(&fingerprint) {
            accounts.push(MinimaxAccount {
                name: "default".to_owned(),
                api_key: legacy,
                billing_mode: minimax_billing_mode(&settings.minimax_billing_mode),
                api_region: normalize_minimax_region_setting(&settings.minimax_api_region),
            });
        }
    }
    accounts
}

/// The business status inside a `base_resp` envelope.
fn base_resp_status(body: &Value) -> Option<f64> {
    body.get("base_resp")
        .and_then(|base| base.get("status_code"))
        .and_then(number_or_null)
}

/// Whether a business message names an auth problem.
///
/// Mirrors `/\b(log\s*in|cookie|token|auth|key|expired|invalid)\b/` without a
/// regex crate: the keyword must sit on a word boundary, so `keyboard` is not
/// `key`.
fn minimax_message_is_auth(message: &str) -> bool {
    let lower = message.to_lowercase();
    for keyword in [
        "login", "log in", "log-in", "cookie", "token", "auth", "key", "expired", "invalid",
    ] {
        if contains_word(&lower, keyword) {
            return true;
        }
    }
    false
}

fn contains_word(haystack: &str, needle: &str) -> bool {
    let mut start = 0;
    while let Some(offset) = haystack[start..].find(needle) {
        let begin = start + offset;
        let end = begin + needle.len();
        let before_ok = haystack[..begin]
            .chars()
            .next_back()
            .is_none_or(|character| !character.is_alphanumeric());
        let after_ok = haystack[end..]
            .chars()
            .next()
            .is_none_or(|character| !character.is_alphanumeric());
        if before_ok && after_ok {
            return true;
        }
        start = begin + needle.chars().next().map(char::len_utf8).unwrap_or(1);
    }
    false
}

/// `readMinimaxRows`: the nested `data.model_remains` shape wins over a
/// top-level one.
fn read_minimax_rows(body: &Value) -> Option<&Vec<Value>> {
    if let Some(rows) = body
        .get("data")
        .filter(|data| data.is_object())
        .and_then(|data| data.get("model_remains"))
        .and_then(Value::as_array)
    {
        return Some(rows);
    }
    body.get("model_remains").and_then(Value::as_array)
}

/// `millisToIso8601`: epoch milliseconds, or seconds when the value is small.
fn millis_to_iso(value: Option<&Value>) -> Option<String> {
    let raw = number_or_null(value?)?;
    let normalized = if raw.abs() < 1_000_000_000_000.0 {
        raw * 1000.0
    } else {
        raw
    };
    chrono::DateTime::from_timestamp_millis(normalized as i64)
        .map(|instant| instant.to_rfc3339_opts(chrono::SecondsFormat::Millis, true))
}

/// `parseMinimaxTiers`: the Token Plan's general bucket, as windows.
///
/// `current_interval_*` is the five-hour session and `current_weekly_*` the
/// weekly bucket. A status of 3 with a full meter is the API-key placeholder for
/// "no quota reading yet", not a 100% remaining window.
pub(crate) fn parse_minimax_tiers(body: &Value) -> Vec<Window> {
    let Some(rows) = read_minimax_rows(body) else {
        return Vec::new();
    };
    let Some(item) = rows
        .iter()
        .find(|row| row.get("model_name").and_then(Value::as_str) == Some("general"))
    else {
        return Vec::new();
    };
    let mut windows = Vec::new();
    for (prefix, kind, label, reset_field, window_minutes) in [
        (
            "current_interval",
            WindowKind::Session,
            "5h",
            "end_time",
            MINIMAX_WINDOW_MINUTES_5H,
        ),
        (
            "current_weekly",
            WindowKind::Weekly,
            "Weekly",
            "weekly_end_time",
            MINIMAX_WINDOW_MINUTES_WEEKLY,
        ),
    ] {
        let remaining_field = format!("{prefix}_remaining_percent");
        let Some(remaining) = item.get(remaining_field.as_str()).and_then(number_or_null) else {
            continue;
        };
        let status_field = format!("{prefix}_status");
        let status = item.get(status_field.as_str()).and_then(number_or_null);
        if status == Some(3.0) && remaining >= 100.0 {
            continue;
        }
        let mut window = Window::new(kind);
        window.label = Some(label.to_owned());
        window.used_percent = Some((100.0 - remaining).clamp(0.0, 100.0));
        window.resets_at = millis_to_iso(item.get(reset_field));
        window.window_minutes = Some(window_minutes);
        window.show_meter = true;
        windows.push(window.normalize());
    }
    windows
}

/// `parseMinimaxBalance`: the spendable wallet balance.
///
/// `available_amount` is the spendable balance, and a missing or malformed amount
/// must not become a healthy zero-balance account.
pub(crate) fn parse_minimax_balance(body: &Value, region: &str) -> Option<Window> {
    let amount = number_or_null(body.get("available_amount")?)?;
    let mut window = Window::new(WindowKind::Billing);
    window.metric = Some(WindowMetric::Credits);
    window.label = Some("Balance".to_owned());
    window.remaining = Some(amount);
    window.currency = Some(minimax_balance_currency(region).to_owned());
    window.show_meter = false;
    Some(window.normalize())
}

/// `percent`: a percentage, accepting a trailing `%` on a numeric string.
fn code_percent(value: Option<&Value>) -> Option<f64> {
    let value = value?;
    match value {
        Value::String(text) => number_or_null(&Value::String(
            text.trim().trim_end_matches('%').trim().to_owned(),
        )),
        other => number_or_null(other),
    }
}

/// `parseMinimaxCodePlan`: the MiniMax Code quota endpoint.
///
/// Code reports used/total percentages rather than the API-key lane's
/// remaining percentages, and its status 3 means "unlimited" rather than the
/// API-key placeholder. The video bucket is a separate pool reported in counts.
#[allow(dead_code)]
pub(crate) fn parse_minimax_code_plan(body: &Value) -> Vec<Window> {
    let Some(rows) = read_minimax_rows(body) else {
        return Vec::new();
    };
    let is_video = |row: &Value| {
        row.get("model_name")
            .and_then(Value::as_str)
            .is_some_and(|name| name.to_lowercase().contains("video"))
    };
    let general = rows
        .iter()
        .find(|row| row.get("model_name").and_then(Value::as_str) == Some("general"))
        .or_else(|| rows.iter().find(|row| !is_video(row)))
        .or_else(|| rows.first());
    let mut windows = Vec::new();
    if let Some(general) = general {
        for (prefix, kind, label, reset_field, window_minutes) in [
            (
                "current_interval",
                WindowKind::Session,
                "5h",
                "end_time",
                MINIMAX_WINDOW_MINUTES_5H,
            ),
            (
                "current_weekly",
                WindowKind::Weekly,
                "Weekly",
                "weekly_end_time",
                MINIMAX_WINDOW_MINUTES_WEEKLY,
            ),
        ] {
            let status_field = format!("{prefix}_status");
            let used_field = format!("{prefix}_used_percent");
            let total_field = format!("{prefix}_total_percent");
            let unlimited = code_percent(general.get(status_field.as_str())) == Some(3.0);
            let used = code_percent(general.get(used_field.as_str()));
            let reported_total = code_percent(general.get(total_field.as_str()));
            let total = reported_total.unwrap_or(0.0);
            let total = if total > 0.0 { total } else { 100.0 };
            if !unlimited && used.is_none() {
                continue;
            }
            let mut window = Window::new(kind);
            window.label = Some(label.to_owned());
            window.resets_at = millis_to_iso(general.get(reset_field));
            window.window_minutes = Some(window_minutes);
            if unlimited {
                window.detail = Some("unlimited".to_owned());
                window.show_meter = false;
            } else {
                window.used_percent = used.map(|used| used / total * 100.0);
                window.show_meter = true;
            }
            windows.push(window.normalize());
        }
    }
    let video = rows.iter().find(|row| {
        is_video(row)
            && code_percent(row.get("current_interval_total_count"))
                .is_some_and(|total| total > 0.0)
    });
    if let Some(video) = video {
        let unlimited = code_percent(video.get("current_interval_status")) == Some(3.0);
        let used = code_percent(video.get("current_interval_used_count"));
        let limit = code_percent(video.get("current_interval_total_count"));
        if unlimited || used.is_some() {
            let mut window = Window::new(WindowKind::Weekly);
            window.label = Some("Video".to_owned());
            window.resets_at = millis_to_iso(video.get("end_time"));
            if unlimited {
                window.detail = Some("unlimited".to_owned());
                window.show_meter = false;
            } else {
                window.used = used;
                window.limit = limit;
                window.remaining = match (limit, used) {
                    (Some(limit), Some(used)) => Some((limit - used).max(0.0)),
                    _ => None,
                };
                window.show_meter = true;
            }
            windows.push(window.normalize());
        }
    }
    windows
}

/// The MiniMax Code credit balance, as a `CREDITS`-unit billing window.
///
/// The Code lane is not wired yet, but the shape is what its fixture tests
/// exercise: the unit is `CREDITS`, not a currency.
#[allow(dead_code)]
pub(crate) fn minimax_code_credits_window(credits: f64) -> Window {
    let mut window = Window::new(WindowKind::Billing);
    window.metric = Some(WindowMetric::Credits);
    window.label = Some("Credits".to_owned());
    window.remaining = Some(credits);
    window.currency = Some("CREDITS".to_owned());
    window.show_meter = false;
    window.normalize()
}

/// What a single attempt asks of one region.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum MinimaxAttemptKind {
    Balance,
    TokenPlan,
    Legacy,
}

struct MinimaxAttempt {
    region: &'static str,
    url: String,
    kind: MinimaxAttemptKind,
}

/// `minimaxAttemptSpecs`: every URL to try, in order.
fn minimax_attempts(billing_mode: &str, regions: &[&'static str]) -> Vec<MinimaxAttempt> {
    let mut attempts = Vec::new();
    for region in regions.iter().copied() {
        let origin = minimax_origin(region);
        if billing_mode == "api" {
            attempts.push(MinimaxAttempt {
                region,
                url: format!("{origin}{MINIMAX_BALANCE_PATH}"),
                kind: MinimaxAttemptKind::Balance,
            });
        } else {
            attempts.push(MinimaxAttempt {
                region,
                url: format!("{origin}{MINIMAX_TOKEN_PLAN_PATH}"),
                kind: MinimaxAttemptKind::TokenPlan,
            });
            attempts.push(MinimaxAttempt {
                region,
                url: format!("{origin}{MINIMAX_LEGACY_PATH}"),
                kind: MinimaxAttemptKind::Legacy,
            });
        }
    }
    attempts
}

/// One failed attempt, carrying whether it was a transport failure.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct MinimaxError {
    status: LimitStatus,
    transport: bool,
    http: Option<u16>,
    /// A response that arrived but could not be read, and so is not a cue to
    /// retry another endpoint or region.
    terminal: bool,
}

impl MinimaxError {
    /// An answer that carried no usable quota, without an HTTP status.
    fn no_windows() -> Self {
        Self {
            status: LimitStatus::Unavailable,
            transport: false,
            http: None,
            terminal: false,
        }
    }

    /// A body that is not JSON at all: the host answered, so nothing else helps.
    fn unreadable() -> Self {
        Self {
            status: LimitStatus::Unavailable,
            transport: false,
            http: None,
            terminal: true,
        }
    }
}

/// One authenticated GET, and the body's business envelope classified.
fn fetch_minimax(ctx: &ProbeContext<'_>, url: &str, key: &str) -> Result<Value, MinimaxError> {
    let request = HttpRequest::get("minimax", url)
        .with_header("authorization", format!("Bearer {key}"))
        .with_header("accept", "application/json");
    let response = match ctx.transport.request(&request, ctx.deadline.deadline()) {
        Ok(response) => response,
        Err(_) => {
            return Err(MinimaxError {
                status: LimitStatus::Unavailable,
                transport: true,
                http: None,
                terminal: false,
            });
        }
    };
    let parsed: Result<Value, _> = serde_json::from_str(&response.body);
    if !response.is_success() {
        // The API host rejects a foreign-region key as HTTP 400 + business 1004.
        let business_code = parsed.as_ref().ok().and_then(base_resp_status);
        let status = if response.status == 400 && business_code == Some(1004.0) {
            LimitStatus::Unauthorized
        } else {
            status_for_http(response.status)
        };
        return Err(MinimaxError {
            status,
            transport: false,
            http: Some(response.status),
            terminal: false,
        });
    }
    // A body that is not JSON is still an answer, so it is not a transport
    // failure and must not trigger endpoint or regional recovery.
    let body = parsed.map_err(|_| MinimaxError::unreadable())?;
    if !body.is_object() {
        return Err(MinimaxError::unreadable());
    }
    if let Some(code) = base_resp_status(&body)
        && code != 0.0
    {
        let message = body
            .get("base_resp")
            .and_then(|base| base.get("status_msg"))
            .and_then(Value::as_str)
            .unwrap_or("");
        let auth = code == 1004.0 || minimax_message_is_auth(message);
        return Err(MinimaxError {
            status: if auth {
                LimitStatus::Unauthorized
            } else {
                LimitStatus::Unavailable
            },
            transport: false,
            http: None,
            terminal: false,
        });
    }
    Ok(body)
}

/// `shouldTryLegacyMinimaxEndpoint`.
fn should_try_legacy_endpoint(error: &MinimaxError) -> bool {
    if error.terminal {
        return false;
    }
    if error.status == LimitStatus::Unauthorized {
        return true;
    }
    if matches!(error.http, Some(404 | 405)) {
        return true;
    }
    if error.http.is_some() {
        return false;
    }
    if error.status == LimitStatus::SourceRateLimited {
        return false;
    }
    error.status == LimitStatus::Unavailable
}

/// `shouldTryNextMinimaxRegion`: only a rejected key suggests the other region.
fn should_try_next_region(error: &MinimaxError) -> bool {
    !error.terminal && error.status == LimitStatus::Unauthorized
}

/// `shouldTryNextMinimaxRegion` plus the transport hop.
///
/// A transport failure skips straight to the next region: retrying the same
/// host's other path would only repeat the same unreachable connection.
fn next_minimax_index(
    attempts: &[MinimaxAttempt],
    index: usize,
    error: &MinimaxError,
) -> Option<usize> {
    let attempt = attempts.get(index)?;
    if error.transport {
        return attempts
            .iter()
            .enumerate()
            .skip(index + 1)
            .find(|(_, candidate)| candidate.region != attempt.region)
            .map(|(position, _)| position);
    }
    let next = attempts.get(index + 1);
    if attempt.kind == MinimaxAttemptKind::TokenPlan
        && next.is_some_and(|next| next.region == attempt.region)
        && should_try_legacy_endpoint(error)
    {
        return Some(index + 1);
    }
    if next.is_some_and(|next| next.region != attempt.region) && should_try_next_region(error) {
        return Some(index + 1);
    }
    None
}

/// One `/account/amount` reading, or `None` when the period is unknown.
fn minimax_amount(ctx: &ProbeContext<'_>, url: &str, key: &str) -> Option<f64> {
    let request = HttpRequest::get("minimax", url)
        .with_header("authorization", format!("Bearer {key}"))
        .with_header("accept", "application/json");
    let response = ctx
        .transport
        .request(&request, ctx.deadline.deadline())
        .ok()?;
    if !response.is_success() {
        return None;
    }
    let body: Value = serde_json::from_str(&response.body).ok()?;
    if base_resp_status(&body) != Some(0.0) {
        return None;
    }
    number_or_null(body.get("consume_cash_sum")?)
}

/// `minimaxCashSpend`: the cash totals behind the wallet balance.
///
/// Every period is a separate bill query; a cancelled or failed period is an
/// unknown figure and must never fail the balance already parsed.
fn minimax_cash_spend(ctx: &ProbeContext<'_>, region: &str, key: &str) -> ProviderBalance {
    use chrono::Datelike;

    let Some(now) = chrono::DateTime::<chrono::Utc>::from_timestamp_millis(ctx.settings.now_ms)
    else {
        return ProviderBalance::default();
    };
    let today = now.date_naive();
    let week_start = today - chrono::TimeDelta::days(6);
    let month_start = today.with_day(1).unwrap_or(today);
    let origin = minimax_origin(region);
    let day = |date: chrono::NaiveDate| date.format("%Y-%m-%d").to_string();
    let today_text = day(today);
    let periods: [(&str, Option<(String, String)>); 4] = [
        ("today", Some((today_text.clone(), today_text.clone()))),
        ("week", Some((day(week_start), today_text.clone()))),
        ("month", Some((day(month_start), today_text.clone()))),
        ("all", None),
    ];
    let mut fetched: Vec<(String, Option<f64>)> = Vec::new();
    let mut results: Vec<(&str, Option<f64>)> = Vec::new();
    for (name, range) in periods {
        if ctx.is_cancelled() {
            break;
        }
        let url = match &range {
            Some((start, end)) => format!(
                "{origin}{MINIMAX_AMOUNT_PATH}?{MINIMAX_SPEND_PARAMS}&start_date={start}&end_date={end}"
            ),
            None => format!("{origin}{MINIMAX_AMOUNT_PATH}?{MINIMAX_SPEND_PARAMS}"),
        };
        // The month and today ranges coincide on the first of a month; one bill
        // is enough for both periods.
        let known = fetched
            .iter()
            .find(|entry| entry.0 == url)
            .map(|entry| entry.1);
        let amount = match known {
            Some(amount) => amount,
            None => {
                let amount = minimax_amount(ctx, &url, key);
                fetched.push((url, amount));
                amount
            }
        };
        results.push((name, amount));
    }
    let spend = |name: &str| {
        results
            .iter()
            .find(|(known, _)| *known == name)
            .and_then(|(_, amount)| *amount)
    };
    ProviderBalance {
        today_spend: spend("today"),
        week_spend: spend("week"),
        month_spend: spend("month"),
        all_time_spend: spend("all"),
        ..ProviderBalance::default()
    }
}

impl LimitProvider for MinimaxProvider {
    fn id(&self) -> &'static str {
        "minimax"
    }

    fn credential_lane(&self) -> CredentialLane {
        CredentialLane::fixed("api", LimitSource::Api, "providers/minimax/apiKey")
    }

    fn credential_ids(&self) -> Vec<String> {
        ["providers/minimax/apiKey", "providers/minimax/profiles"]
            .into_iter()
            .map(crate::credentials::stable_credential_id)
            .collect()
    }

    fn endpoint(&self) -> ProbeEndpoint {
        MINIMAX_TOKEN_PLAN_ENDPOINT
    }

    fn normalize(&self, payload: &Value, meta: &ProviderMeta) -> Option<Attempt> {
        let windows = parse_minimax_tiers(payload);
        if windows.is_empty() {
            return None;
        }
        let mut row = LimitsProvider::new("minimax", LimitStatus::Ok, LimitSource::Api);
        row.account_label = "Token Plan".to_owned();
        row.windows = windows;
        Some(Attempt::new(meta.apply(row)))
    }

    fn fixtures(&self) -> &'static [ProviderFixture] {
        FIXTURES
    }

    fn probe_accounts(&self, ctx: &ProbeContext<'_>) -> Vec<Attempt> {
        if ctx.is_cancelled() {
            return vec![failure(
                "minimax",
                LimitStatus::Unavailable,
                LimitSource::Api,
                ctx.meta,
            )];
        }
        let settings = ctx.settings;
        let mut accounts: Vec<MinimaxAccount> = Vec::new();
        let read =
            ctx.credentials
                .with_secrets(&self.credential_ids(), &mut |secrets: &[Option<
                    &[u8],
                >]| {
                    let legacy_key = secrets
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
                    accounts = configured_minimax_accounts(profiles.as_ref(), legacy_key, settings);
                });
        if let Err(error) = read {
            return vec![failure(
                "minimax",
                credential_error_status(error),
                LimitSource::Api,
                ctx.meta,
            )];
        }
        if accounts.is_empty() {
            return vec![failure(
                "minimax",
                LimitStatus::NotConfigured,
                LimitSource::Api,
                ctx.meta,
            )];
        }
        // Each account keeps its own identity: one key's failure never falls back
        // to another account's row.
        accounts
            .iter()
            .map(|account| probe_account(ctx, account))
            .collect()
    }
}

/// Probe one account: the wallet or the Token Plan, its legacy endpoint, and the
/// other region, in the reference's order.
fn probe_account(ctx: &ProbeContext<'_>, account: &MinimaxAccount) -> Attempt {
    let account_key = hash_key(&["minimax", account.api_key.as_str()]);
    let label = if account.billing_mode == "api" {
        "Pay-as-you-go"
    } else {
        "Token Plan"
    };
    let mut row = LimitsProvider::new("minimax", LimitStatus::Unavailable, LimitSource::Api);
    row.account_key = account_key;
    row.account_label = label.to_owned();
    row.updated_at = Some(ctx.updated_at_iso());
    if ctx.is_cancelled() {
        return Attempt::new(ctx.meta.apply(row));
    }

    // This build keeps no per-account region memory, so an `auto` selection
    // always tries the international origin first.
    let regions = minimax_region_order(&account.api_region, "");
    let attempts = minimax_attempts(account.billing_mode, &regions);
    let mut last_error: Option<MinimaxError> = None;
    let mut saw_transport_failure = false;
    let mut index = 0;
    while index < attempts.len() {
        // A cancelled runtime must not issue another request with stale config.
        if ctx.is_cancelled() {
            break;
        }
        let attempt = &attempts[index];
        let body = match fetch_minimax(ctx, &attempt.url, &account.api_key) {
            Ok(body) => Some(body),
            Err(error) => {
                saw_transport_failure |= error.transport;
                last_error = Some(error);
                None
            }
        };
        if let Some(body) = body {
            let windows = if attempt.kind == MinimaxAttemptKind::Balance {
                parse_minimax_balance(&body, attempt.region)
                    .into_iter()
                    .collect::<Vec<_>>()
            } else {
                parse_minimax_tiers(&body)
            };
            let legacy_follows = attempts
                .get(index + 1)
                .is_some_and(|next| next.region == attempt.region);
            if windows.is_empty() && attempt.kind == MinimaxAttemptKind::TokenPlan && legacy_follows
            {
                // An empty Token Plan body is the legacy endpoint's cue.
                last_error = Some(MinimaxError::no_windows());
            } else if !windows.is_empty() {
                let mut spend = ProviderBalance::default();
                if attempt.kind == MinimaxAttemptKind::Balance
                    && !ctx.settings.is_live_probe
                    && !ctx.is_cancelled()
                {
                    spend = minimax_cash_spend(ctx, attempt.region, &account.api_key);
                }
                row.status = LimitStatus::Ok;
                row.region = attempt.region.to_owned();
                row.windows = windows;
                if attempt.kind == MinimaxAttemptKind::Balance {
                    row.balance = Some(ProviderBalance {
                        amount: row.windows.first().and_then(|window| window.remaining),
                        currency: row
                            .windows
                            .first()
                            .and_then(|window| window.currency.clone()),
                        ..spend
                    });
                }
                return Attempt::new(ctx.meta.apply(row));
            } else {
                // A wallet answer with no amount, or a legacy answer with no
                // windows, has nothing left to try.
                row.region = attempt.region.to_owned();
                return Attempt::new(ctx.meta.apply(row));
            }
        }
        let error = last_error.unwrap_or_else(MinimaxError::no_windows);
        match next_minimax_index(&attempts, index, &error) {
            Some(next) => index = next,
            None => break,
        }
    }
    // A foreign-region rejection cannot invalidate a key whose own region was
    // unreachable: preserve the transient failure rather than claiming the key
    // was rejected.
    row.status = match &last_error {
        Some(error) if saw_transport_failure && error.status == LimitStatus::Unauthorized => {
            LimitStatus::Unavailable
        }
        Some(error) => error.status,
        None => LimitStatus::Unavailable,
    };
    Attempt::new(ctx.meta.apply(row))
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::Ordering;
    use std::time::Duration;

    use super::*;
    use crate::limits::providers::testkit::{Harness, StaticCredentials};
    use crate::limits::runtime::ProbeDeadline;
    use crate::limits::transport::{
        LimitsTransport, ProbeResponse, RecordedTransport, TransportFailure,
    };

    const KEY: &str = "minimax-canary-key-0a1b2c";
    const KEY_TWO: &str = "minimax-second-key-9f8e7d";
    const KEY_THREE: &str = "minimax-third-key-5c4d3e";

    const TIERS: &str = r#"{"base_resp":{"status_code":0},"data":{"model_remains":[{"model_name":"general","current_interval_remaining_percent":"75","current_interval_status":1,"current_weekly_remaining_percent":40,"current_weekly_status":1,"end_time":1794744000000,"weekly_end_time":1795348800000}]}}"#;
    const HUNDRED_FOUR: &str =
        r#"{"base_resp":{"status_code":1004,"status_msg":"invalid api key"}}"#;
    const AUTH_MESSAGE: &str =
        r#"{"base_resp":{"status_code":1001,"status_msg":"please log in again"}}"#;
    const BUSY: &str = r#"{"base_resp":{"status_code":1002,"status_msg":"system busy"}}"#;
    const BALANCE_USD: &str = r#"{"base_resp":{"status_code":0},"available_amount":12.5}"#;

    fn harness(responses: Vec<(u16, String)>) -> Harness {
        Harness::new(&[("providers/minimax/apiKey", KEY)], responses)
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
    fn a_token_plan_maps_the_session_and_weekly_windows() {
        let mut harness = harness(vec![(200, TIERS.to_owned())]);
        harness.settings.minimax_api_region = "intl".to_owned();
        let attempts = MINIMAX.probe_accounts(&harness.context());
        assert_eq!(attempts.len(), 1);
        let row = &attempts[0].provider;
        assert_eq!(row.status, LimitStatus::Ok);
        assert_eq!(row.source, LimitSource::Api);
        assert_eq!(row.region, "en");
        assert_eq!(row.account_label, "Token Plan");
        assert_eq!(row.account_key, hash_key(&["minimax", KEY]));
        assert_eq!(row.windows.len(), 2);

        let session = &row.windows[0];
        assert_eq!(session.kind, WindowKind::Session);
        assert_eq!(session.label.as_deref(), Some("5h"));
        assert_eq!(session.used_percent, Some(25.0));
        assert_eq!(session.window_minutes, Some(300));
        assert_eq!(
            session.resets_at.as_deref(),
            Some("2026-11-15T12:00:00.000Z")
        );

        let weekly = &row.windows[1];
        assert_eq!(weekly.kind, WindowKind::Weekly);
        assert_eq!(weekly.label.as_deref(), Some("Weekly"));
        assert_eq!(weekly.used_percent, Some(60.0));
        assert_eq!(weekly.window_minutes, Some(10080));
        assert_eq!(
            weekly.resets_at.as_deref(),
            Some("2026-11-22T12:00:00.000Z")
        );
    }

    #[test]
    fn a_status_three_full_meter_is_a_placeholder_not_a_window() {
        let body = r#"{"data":{"model_remains":[{"model_name":"general","current_interval_remaining_percent":100,"current_interval_status":3,"current_weekly_remaining_percent":50,"current_weekly_status":1}]}}"#;
        let windows = parse_minimax_tiers(&serde_json::from_str(body).expect("json"));
        assert_eq!(windows.len(), 1);
        assert_eq!(windows[0].kind, WindowKind::Weekly);
        assert_eq!(windows[0].used_percent, Some(50.0));
    }

    #[test]
    fn a_404_on_the_token_plan_falls_back_to_the_legacy_endpoint() {
        let mut harness = harness(vec![(404, "{}".to_owned()), (200, TIERS.to_owned())]);
        harness.settings.minimax_api_region = "intl".to_owned();
        let attempts = MINIMAX.probe_accounts(&harness.context());
        assert_eq!(attempts[0].provider.status, LimitStatus::Ok);
        assert_eq!(
            urls(&harness),
            vec![
                "https://api.minimax.io/v1/token_plan/remains".to_owned(),
                "https://api.minimax.io/v1/api/openplatform/coding_plan/remains".to_owned(),
            ]
        );
    }

    #[test]
    fn an_empty_token_plan_body_falls_back_to_the_legacy_endpoint() {
        let mut harness = harness(vec![
            (200, r#"{"data":{"model_remains":[]}}"#.to_owned()),
            (200, TIERS.to_owned()),
        ]);
        harness.settings.minimax_api_region = "intl".to_owned();
        let attempts = MINIMAX.probe_accounts(&harness.context());
        assert_eq!(attempts[0].provider.status, LimitStatus::Ok);
        assert_eq!(urls(&harness).len(), 2);
    }

    #[test]
    fn a_foreign_region_rejection_walks_to_the_china_origin() {
        let harness = harness(vec![
            (400, HUNDRED_FOUR.to_owned()),
            (400, HUNDRED_FOUR.to_owned()),
            (200, TIERS.to_owned()),
        ]);
        // The default region is `auto`: `en` first, then `cn`.
        let attempts = MINIMAX.probe_accounts(&harness.context());
        assert_eq!(attempts.len(), 1);
        let row = &attempts[0].provider;
        assert_eq!(row.status, LimitStatus::Ok);
        assert_eq!(row.region, "cn");
        let urls = urls(&harness);
        assert_eq!(urls.len(), 3);
        assert!(
            urls[0].starts_with("https://api.minimax.io/"),
            "{}",
            urls[0]
        );
        assert!(
            urls[2].starts_with("https://api.minimaxi.com/"),
            "{}",
            urls[2]
        );
    }

    #[test]
    fn a_business_auth_message_is_unauthorized() {
        let mut harness = harness(vec![
            (200, AUTH_MESSAGE.to_owned()),
            (200, AUTH_MESSAGE.to_owned()),
        ]);
        harness.settings.minimax_api_region = "intl".to_owned();
        let attempts = MINIMAX.probe_accounts(&harness.context());
        assert_eq!(attempts[0].provider.status, LimitStatus::Unauthorized);
        assert_eq!(
            attempts[0].provider.account_key,
            hash_key(&["minimax", KEY])
        );
        assert!(attempts[0].provider.windows.is_empty());
    }

    #[test]
    fn a_business_failure_that_is_not_an_auth_problem_is_unavailable() {
        let mut harness = harness(vec![(200, BUSY.to_owned()), (200, BUSY.to_owned())]);
        harness.settings.minimax_api_region = "intl".to_owned();
        let attempts = MINIMAX.probe_accounts(&harness.context());
        assert_eq!(attempts[0].provider.status, LimitStatus::Unavailable);
    }

    #[test]
    fn a_transport_failure_then_an_auth_rejection_is_unavailable() {
        // `en` is unreachable; the fallback region then rejects the key. The key's
        // own region was never reached, so the row must not read `unauthorized`.
        let credentials = StaticCredentials::new(&[("providers/minimax/apiKey", KEY)]);
        let transport = BlockedOrigin {
            blocked: "api.minimax.io",
            inner: RecordedTransport::new(vec![
                (200, HUNDRED_FOUR.to_owned()),
                (200, HUNDRED_FOUR.to_owned()),
            ]),
        };
        let cancel = std::sync::atomic::AtomicBool::new(false);
        let settings = ProviderProbeSettings {
            minimax_api_region: "auto".to_owned(),
            ..Default::default()
        };
        let meta = ProviderMeta::default();
        let deadline = ProbeDeadline::new(5_000).expect("deadline");
        let ctx = ProbeContext {
            credentials: &credentials,
            transport: &transport,
            deadline,
            cancel: &cancel,
            settings: &settings,
            meta: &meta,
        };
        let attempts = MINIMAX.probe_accounts(&ctx);
        assert_eq!(attempts.len(), 1);
        assert_eq!(attempts[0].provider.status, LimitStatus::Unavailable);
    }

    #[test]
    fn a_wallet_balance_maps_usd_and_the_partial_spend_rollups() {
        let mut harness = harness(vec![
            (200, BALANCE_USD.to_owned()),
            (
                200,
                r#"{"base_resp":{"status_code":0},"consume_cash_sum":1.5}"#.to_owned(),
            ),
            (500, "{}".to_owned()),
            (
                200,
                r#"{"base_resp":{"status_code":0},"consume_cash_sum":4.25}"#.to_owned(),
            ),
            (
                200,
                r#"{"base_resp":{"status_code":0},"consume_cash_sum":30}"#.to_owned(),
            ),
        ]);
        harness.settings.minimax_api_region = "intl".to_owned();
        harness.settings.minimax_billing_mode = "api".to_owned();
        harness.settings.now_ms = 1_794_744_000_000;
        let attempts = MINIMAX.probe_accounts(&harness.context());
        assert_eq!(attempts.len(), 1);
        let row = &attempts[0].provider;
        assert_eq!(row.status, LimitStatus::Ok);
        assert_eq!(row.account_label, "Pay-as-you-go");
        assert_eq!(row.region, "en");
        assert_eq!(row.windows.len(), 1);
        let window = &row.windows[0];
        assert_eq!(window.kind, WindowKind::Billing);
        assert_eq!(window.metric, Some(WindowMetric::Credits));
        assert_eq!(window.label.as_deref(), Some("Balance"));
        assert_eq!(window.remaining, Some(12.5));
        assert_eq!(window.currency.as_deref(), Some("USD"));
        assert!(!window.show_meter);

        let balance = row.balance.as_ref().expect("balance");
        assert_eq!(balance.amount, Some(12.5));
        assert_eq!(balance.currency.as_deref(), Some("USD"));
        assert_eq!(balance.today_spend, Some(1.5));
        // A failed period is unknown, not zero, and never fails the balance.
        assert_eq!(balance.week_spend, None);
        assert_eq!(balance.month_spend, Some(4.25));
        assert_eq!(balance.all_time_spend, Some(30.0));

        let urls = urls(&harness);
        assert_eq!(urls.len(), 5, "{urls:?}");
        assert!(urls[1].contains("start_date=2026-11-15&end_date=2026-11-15"));
        assert!(urls[2].contains("start_date=2026-11-09"));
        assert!(urls[3].contains("start_date=2026-11-01"));
        assert!(!urls[4].contains("start_date"));
    }

    #[test]
    fn a_china_wallet_reads_cny_from_the_china_origin() {
        let mut harness = harness(vec![(
            200,
            r#"{"base_resp":{"status_code":0},"available_amount":88}"#.to_owned(),
        )]);
        harness.settings.minimax_api_region = "cn".to_owned();
        harness.settings.minimax_billing_mode = "api".to_owned();
        harness.settings.is_live_probe = true;
        let attempts = MINIMAX.probe_accounts(&harness.context());
        let row = &attempts[0].provider;
        assert_eq!(row.status, LimitStatus::Ok);
        assert_eq!(row.region, "cn");
        assert_eq!(row.windows[0].currency.as_deref(), Some("CNY"));
        assert_eq!(row.windows[0].remaining, Some(88.0));
        // A live probe reads nothing else.
        assert_eq!(
            urls(&harness),
            vec!["https://api.minimaxi.com/account/query_balance".to_owned()]
        );
    }

    #[test]
    fn a_wallet_answer_without_an_amount_is_unavailable() {
        let mut harness = harness(vec![(200, r#"{"base_resp":{"status_code":0}}"#.to_owned())]);
        harness.settings.minimax_billing_mode = "api".to_owned();
        harness.settings.minimax_api_region = "intl".to_owned();
        let attempts = MINIMAX.probe_accounts(&harness.context());
        assert_eq!(attempts[0].provider.status, LimitStatus::Unavailable);
        assert!(attempts[0].provider.windows.is_empty());
    }

    #[test]
    fn the_code_plan_reports_unlimited_windows_and_the_video_bucket() {
        let body = serde_json::json!({
            "data": {"model_remains": [
                {
                    "model_name": "general",
                    "current_interval_status": 3,
                    "current_weekly_status": 3,
                    "end_time": 1_794_744_000_000_i64
                },
                {
                    "model_name": "video-01",
                    "current_interval_total_count": 100,
                    "current_interval_used_count": 40,
                    "current_interval_status": 1,
                    "end_time": 1_794_744_000_000_i64
                }
            ]}
        });
        let windows = parse_minimax_code_plan(&body);
        assert_eq!(windows.len(), 3);
        assert_eq!(windows[0].kind, WindowKind::Session);
        assert_eq!(windows[0].detail.as_deref(), Some("unlimited"));
        assert!(!windows[0].show_meter);
        assert_eq!(windows[0].used_percent, None);
        assert_eq!(windows[1].kind, WindowKind::Weekly);
        assert_eq!(windows[1].detail.as_deref(), Some("unlimited"));

        let video = &windows[2];
        assert_eq!(video.kind, WindowKind::Weekly);
        assert_eq!(video.label.as_deref(), Some("Video"));
        assert_eq!(video.used, Some(40.0));
        assert_eq!(video.limit, Some(100.0));
        assert_eq!(video.remaining, Some(60.0));
        assert_eq!(video.used_percent, Some(40.0));
    }

    #[test]
    fn the_code_plan_divides_used_by_the_reported_total() {
        let body = serde_json::json!({
            "model_remains": [{
                "model_name": "general",
                "current_interval_status": 1,
                "current_interval_used_percent": "50%",
                "current_interval_total_percent": 200
            }]
        });
        let windows = parse_minimax_code_plan(&body);
        assert_eq!(windows.len(), 1);
        assert_eq!(windows[0].used_percent, Some(25.0));
        assert!(windows[0].show_meter);
    }

    #[test]
    fn the_code_credit_balance_is_a_credits_unit_window() {
        let window = minimax_code_credits_window(1234.5);
        assert_eq!(window.kind, WindowKind::Billing);
        assert_eq!(window.metric, Some(WindowMetric::Credits));
        assert_eq!(window.label.as_deref(), Some("Credits"));
        assert_eq!(window.remaining, Some(1234.5));
        assert_eq!(window.currency.as_deref(), Some("CREDITS"));
        assert!(!window.show_meter);
    }

    #[test]
    fn multiple_profiles_probe_independently_and_never_share_a_row() {
        let profiles = serde_json::json!({
            "Alpha": {"apiKey": KEY_TWO, "enabled": true, "apiRegion": "intl"},
            "Beta": {"apiKey": KEY_THREE, "enabled": true, "apiRegion": "intl"},
        })
        .to_string();
        let mut harness = Harness::owned(
            vec![
                ("providers/minimax/apiKey", KEY),
                ("providers/minimax/profiles", profiles.as_str()),
            ],
            vec![
                // Alpha: its Token Plan and legacy endpoints both reject it.
                (401, "{}".to_owned()),
                (401, "{}".to_owned()),
                // Beta and the legacy key both report quota.
                (200, TIERS.to_owned()),
                (200, TIERS.to_owned()),
            ],
        );
        harness.settings.minimax_api_region = "intl".to_owned();
        let attempts = MINIMAX.probe_accounts(&harness.context());
        assert_eq!(attempts.len(), 3);

        let alpha = &attempts[0].provider;
        assert_eq!(alpha.account_label, "Token Plan");
        assert_eq!(alpha.account_key, hash_key(&["minimax", KEY_TWO]));
        assert_eq!(alpha.status, LimitStatus::Unauthorized);
        assert!(alpha.windows.is_empty(), "a rejected key fell back");

        assert_eq!(
            attempts[1].provider.account_key,
            hash_key(&["minimax", KEY_THREE])
        );
        assert_eq!(attempts[1].provider.status, LimitStatus::Ok);
        assert_eq!(
            attempts[2].provider.account_key,
            hash_key(&["minimax", KEY])
        );
        assert_eq!(attempts[2].provider.status, LimitStatus::Ok);
    }

    #[test]
    fn a_profile_holding_the_fixed_key_is_not_probed_twice() {
        let profiles = serde_json::json!({"Mine": {"apiKey": KEY, "enabled": true}}).to_string();
        let harness = Harness::owned(
            vec![
                ("providers/minimax/apiKey", KEY),
                ("providers/minimax/profiles", profiles.as_str()),
            ],
            vec![(200, TIERS.to_owned())],
        );
        let mut harness = harness;
        harness.settings.minimax_api_region = "intl".to_owned();
        let attempts = MINIMAX.probe_accounts(&harness.context());
        assert_eq!(attempts.len(), 1);
    }

    #[test]
    fn a_disabled_profile_keeps_its_key_from_the_fallback() {
        let profiles = serde_json::json!({"Off": {"apiKey": KEY, "enabled": false}}).to_string();
        let harness = Harness::owned(
            vec![
                ("providers/minimax/apiKey", KEY),
                ("providers/minimax/profiles", profiles.as_str()),
            ],
            vec![(200, TIERS.to_owned())],
        );
        let attempts = MINIMAX.probe_accounts(&harness.context());
        assert_eq!(attempts[0].provider.status, LimitStatus::NotConfigured);
        assert!(urls(&harness).is_empty());
    }

    #[test]
    fn a_keyless_probe_makes_no_request() {
        let harness = Harness::new(&[], vec![(200, TIERS.to_owned())]);
        let attempts = MINIMAX.probe_accounts(&harness.context());
        assert_eq!(attempts[0].provider.status, LimitStatus::NotConfigured);
        assert!(urls(&harness).is_empty());
    }

    #[test]
    fn a_cancelled_probe_makes_no_request() {
        let harness = harness(vec![(200, TIERS.to_owned())]);
        harness.cancel.store(true, Ordering::SeqCst);
        let attempts = MINIMAX.probe_accounts(&harness.context());
        assert_eq!(attempts[0].provider.status, LimitStatus::Unavailable);
        assert!(urls(&harness).is_empty());
    }

    #[test]
    fn no_row_debug_or_account_debug_carries_the_key() {
        let harness = harness(vec![(200, TIERS.to_owned())]);
        let attempts = MINIMAX.probe_accounts(&harness.context());
        let json = serde_json::to_string(&attempts[0].provider).expect("json");
        let debug = format!("{:?}", attempts[0]);
        let account_debug = format!(
            "{:?}",
            MinimaxAccount {
                name: "Mine".to_owned(),
                api_key: KEY.to_owned(),
                billing_mode: "token-plan",
                api_region: String::new(),
            }
        );
        assert!(!json.contains(KEY), "row leaked the key");
        assert!(!debug.contains(KEY), "debug leaked the key");
        assert!(!account_debug.contains(KEY), "account debug leaked the key");
        assert!(account_debug.contains("[redacted]"));
        assert!(!json.contains("Bearer"));
    }

    #[test]
    fn the_region_spellings_normalize() {
        for raw in ["cn", "minimaxi.com", "api.minimaxi.com", " CN "] {
            assert_eq!(minimax_region(raw), "cn", "{raw}");
        }
        for raw in [
            "intl",
            "en",
            "global",
            "international",
            "minimax.io",
            "api.minimax.io",
        ] {
            assert_eq!(minimax_region(raw), "intl", "{raw}");
        }
        for raw in ["", "auto", "somewhere"] {
            assert_eq!(minimax_region(raw), "auto", "{raw}");
        }
    }

    #[test]
    fn the_billing_mode_defaults_to_the_token_plan() {
        assert_eq!(minimax_billing_mode("api"), "api");
        assert_eq!(minimax_billing_mode(" API "), "api");
        for raw in ["", "token-plan", "wallet"] {
            assert_eq!(minimax_billing_mode(raw), "token-plan", "{raw}");
        }
    }

    #[test]
    fn the_region_order_honours_a_remembered_region() {
        assert_eq!(minimax_region_order("cn", ""), vec!["cn"]);
        assert_eq!(minimax_region_order("intl", ""), vec!["en"]);
        assert_eq!(minimax_region_order("auto", ""), vec!["en", "cn"]);
        assert_eq!(minimax_region_order("", "cn"), vec!["cn", "en"]);
        assert_eq!(minimax_region_order("", "en"), vec!["en", "cn"]);
    }

    #[test]
    fn the_profile_name_refuses_reserved_and_unnamed_entries() {
        assert_eq!(minimax_profile_name("Work"), "Work");
        assert_eq!(minimax_profile_name("  Work   One "), "Work One");
        for raw in [
            "",
            "environment",
            "ENVIRONMENT",
            "__proto__",
            "prototype",
            "a@b",
        ] {
            assert_eq!(minimax_profile_name(raw), "", "{raw}");
        }
    }

    #[test]
    fn the_two_stable_credential_ids_are_named() {
        assert_eq!(
            MINIMAX.credential_ids(),
            vec![
                crate::credentials::stable_credential_id("providers/minimax/apiKey"),
                crate::credentials::stable_credential_id("providers/minimax/profiles"),
            ]
        );
    }

    #[test]
    fn auth_messages_are_matched_on_word_boundaries() {
        assert!(minimax_message_is_auth("please log in"));
        assert!(minimax_message_is_auth("TOKEN EXPIRED"));
        assert!(minimax_message_is_auth("invalid api key"));
        assert!(!minimax_message_is_auth("keyboard layout"));
        assert!(!minimax_message_is_auth("system busy"));
    }

    /// A transport that fails every request to one origin.
    struct BlockedOrigin {
        blocked: &'static str,
        inner: RecordedTransport,
    }

    impl LimitsTransport for BlockedOrigin {
        fn fetch(
            &self,
            endpoint: &ProbeEndpoint,
            token: &str,
            deadline: Duration,
        ) -> Result<ProbeResponse, TransportFailure> {
            self.inner.fetch(endpoint, token, deadline)
        }

        fn request(
            &self,
            request: &HttpRequest,
            deadline: Duration,
        ) -> Result<ProbeResponse, TransportFailure> {
            if request.url.contains(self.blocked) {
                return Err(TransportFailure::Unreachable);
            }
            self.inner.request(request, deadline)
        }
    }
}
