//! Z.ai / GLM quota provider.
//!
//! Ports `fetchZaiLimits` (`providers/zai/limits.js`) for the console-key lane:
//! the subscription quota, the cash balance and the plan label. The ZCode
//! discovery lane is deliberately not ported — this build reads only the keyring
//! and never `~/.zcode` files (spec §3), and a configured key never falls back
//! to another account or credential source on failure.

use serde_json::Value;

use super::{
    CredentialLane, LimitProvider, ProbeContext, ProviderFixture, ProviderMeta, alias,
    credential_error_status, failure, hash_key, number_or_null, status_for_http, to_iso_timestamp,
    transport_status,
};
use crate::limits::provider::{LimitSource, LimitsProvider, ProviderBalance};
use crate::limits::status::LimitStatus;
use crate::limits::store::Attempt;
use crate::limits::transport::{HttpRequest, ProbeEndpoint, ProbeResponse};
use crate::limits::window::{Window, WindowKind, WindowMetric};

/// The Z.ai global origin.
const ZAI_ORIGIN_GLOBAL: &str = "https://api.z.ai";
/// The BigModel China origin.
const ZAI_ORIGIN_BIGMODEL_CN: &str = "https://open.bigmodel.cn";
const ZAI_QUOTA_PATH: &str = "/api/monitor/usage/quota/limit";
const ZAI_SUBSCRIPTION_PATH: &str = "/api/biz/subscription/list";
const ZAI_BALANCE_PATH: &str = "/api/biz/account/query-customer-account-report";

/// The personal-plan quota endpoint, used by the trait's single-request default.
pub(crate) const ZAI_QUOTA_ENDPOINT: ProbeEndpoint = ProbeEndpoint {
    provider: "zai",
    url: "https://api.z.ai/api/monitor/usage/quota/limit",
    credential: "providers/zai/apiKey",
};

const FIXTURES: &[ProviderFixture] = &[
    ProviderFixture {
        name: "success",
        status: 200,
        body: r#"{"code":200,"data":{"planName":"glm_coding_plan","limits":[{"type":"TOKENS_LIMIT","unit":5,"number":300,"usage":1000000,"remaining":250000,"nextResetTime":"2026-11-15T17:00:00Z"},{"type":"TOKENS_LIMIT","unit":6,"number":1,"usage":10000000,"remaining":7500000,"nextResetTime":"2026-11-20T00:00:00Z"},{"type":"TIME_LIMIT","unit":5,"number":1,"usage":100,"remaining":40}]}}"#,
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
pub struct ZaiProvider;

pub static ZAI: ZaiProvider = ZaiProvider;

/// The region a raw setting names.
///
/// The reference accepts the two canonical values plus their common spellings
/// and the origin hostnames; anything else is the global region.
pub(crate) fn zai_region(raw: &str) -> &'static str {
    let value = raw.trim().to_lowercase();
    if matches!(value.as_str(), "bigmodel-cn" | "bigmodel" | "cn" | "china")
        || value.contains("open.bigmodel.cn")
        || value.contains("bigmodel.cn")
    {
        "bigmodel-cn"
    } else {
        "global"
    }
}

/// The origin for a normalized region.
fn zai_origin(region: &str) -> &'static str {
    if region == "bigmodel-cn" {
        ZAI_ORIGIN_BIGMODEL_CN
    } else {
        ZAI_ORIGIN_GLOBAL
    }
}

/// The cash balance currency follows the region: CNY on BigModel, USD on z.ai.
fn zai_balance_currency(region: &str) -> &'static str {
    if region == "bigmodel-cn" {
        "CNY"
    } else {
        "USD"
    }
}

/// Parse a response body and classify its business envelope.
///
/// ZCode's gateways answer HTTP 200 with a business code in the body; an expired
/// or revoked credential arrives as `401`/`403`, which is an auth failure rather
/// than a transport one. Any other body code (a key without a subscription
/// answers `500`) stays on the existing contract: it yields no windows but is not
/// an error, so a fulfilled finance report still keeps the row usable.
///
/// Shared with the team provider: the same BigModel gateways answer with the same
/// envelopes, so the classification cannot drift between them.
pub(crate) fn read_zai_body(response: &ProbeResponse) -> Result<Value, LimitStatus> {
    let body: Value = serde_json::from_str(&response.body).map_err(|_| LimitStatus::Unavailable)?;
    match body.get("code").and_then(Value::as_i64) {
        Some(401) | Some(403) => Err(LimitStatus::Unauthorized),
        _ => Ok(body),
    }
}

/// One aliased field as a finite number, accepting numeric strings.
fn field_number(value: &Value, names: &[&str]) -> Option<f64> {
    alias(value, names).and_then(number_or_null)
}

/// One aliased field rendered as text the way `String(value || '')` would.
fn field_text(value: &Value, names: &[&str]) -> String {
    alias(value, names)
        .map(|found| match found {
            Value::String(text) => text.clone(),
            Value::Number(number) => number.to_string(),
            Value::Bool(boolean) => boolean.to_string(),
            _ => String::new(),
        })
        .map(|text| text.trim().to_owned())
        .unwrap_or_default()
}

fn clamp_percent(value: Option<f64>) -> Option<f64> {
    value.map(|parsed| parsed.clamp(0.0, 100.0))
}

/// `zaiWindowMinutes`: unit 5 is minutes, 3 hours, 1 days and 6 weeks.
fn zai_window_minutes(unit: Option<f64>, count: Option<f64>) -> Option<u64> {
    let unit = unit?;
    let count = count?;
    if !unit.is_finite() || !count.is_finite() || count <= 0.0 {
        return None;
    }
    let minutes = if unit == 5.0 {
        count
    } else if unit == 3.0 {
        count * 60.0
    } else if unit == 1.0 {
        count * 24.0 * 60.0
    } else if unit == 6.0 {
        count * 7.0 * 24.0 * 60.0
    } else {
        return None;
    };
    Some(minutes.round() as u64)
}

/// `zaiUsedPercent`: prefer the counter pair, then an explicit percentage.
fn zai_used_percent(limit: &Value) -> Option<f64> {
    let total = field_number(limit, &["usage"]);
    let remaining = field_number(limit, &["remaining"]);
    let current = field_number(limit, &["currentValue", "current_value"]);
    if let Some(total) = total
        && total > 0.0
    {
        let used_raw = match remaining {
            Some(remaining) => {
                let from_remaining = total - remaining;
                Some(match current {
                    Some(current) => from_remaining.max(current),
                    None => from_remaining,
                })
            }
            None => current,
        };
        if let Some(used_raw) = used_raw {
            let used = used_raw.clamp(0.0, total);
            return Some((used / total * 100.0).clamp(0.0, 100.0));
        }
    }
    clamp_percent(field_number(
        limit,
        &["percentage", "usedPercent", "used_percent"],
    ))
}

/// Title-case a plan label the way `displayPlanText` does.
///
/// The reference uses regexes; the same result is reached by normalizing the
/// separators, then mapping whole words (`GLM`, `Z.ai`) and upper-casing the
/// first letter of every segment.
pub(crate) fn display_plan_text(value: &str) -> String {
    let raw = value.trim();
    if raw.is_empty() {
        return String::new();
    }
    let mut normalized = String::with_capacity(raw.len());
    let mut pending_space = false;
    for character in raw.chars() {
        let character = if character == '-' || character == '_' {
            ' '
        } else {
            character
        };
        if character.is_whitespace() {
            pending_space = !normalized.is_empty();
        } else {
            if pending_space {
                normalized.push(' ');
                pending_space = false;
            }
            normalized.push(character);
        }
    }
    normalized
        .split(' ')
        .filter(|word| !word.is_empty())
        .map(display_plan_word)
        .collect::<Vec<_>>()
        .join(" ")
}

fn display_plan_word(word: &str) -> String {
    if word.eq_ignore_ascii_case("glm") {
        return "GLM".to_owned();
    }
    if word.eq_ignore_ascii_case("zai") || word.eq_ignore_ascii_case("z.ai") {
        return "Z.ai".to_owned();
    }
    let mut out = String::with_capacity(word.len());
    let mut previous_is_word = false;
    for character in word.chars() {
        let is_word = character.is_alphanumeric();
        if is_word && !previous_is_word {
            out.extend(character.to_uppercase());
        } else {
            out.push(character);
        }
        previous_is_word = is_word;
    }
    out.replace("Z.Ai", "Z.ai")
}

/// The first text among `fields`, optionally display-formatted.
fn first_text_field(source: &Value, fields: &[&str], display: bool) -> String {
    if !source.is_object() {
        return String::new();
    }
    for field in fields {
        let text = field_text(source, &[*field]);
        if !text.is_empty() {
            return if display {
                display_plan_text(&text)
            } else {
                text
            };
        }
    }
    String::new()
}

/// Follows ZCode's `pickCurrentSubscriptionFromList` ordering: current-period
/// VALID, then current-period, then VALID, then a first-row fallback.
fn first_subscription(subscription_body: Option<&Value>) -> Option<&Value> {
    let rows = subscription_body?.get("data")?.as_array()?;
    let rows = rows
        .iter()
        .filter(|row| row.is_object())
        .collect::<Vec<_>>();
    if rows.is_empty() {
        return None;
    }
    let current_and_valid = rows.iter().find(|row| {
        row.get("inCurrentPeriod") == Some(&Value::Bool(true))
            && row.get("status").and_then(Value::as_str) == Some("VALID")
    });
    let current = rows
        .iter()
        .find(|row| row.get("inCurrentPeriod") == Some(&Value::Bool(true)));
    let valid = rows
        .iter()
        .find(|row| row.get("status").and_then(Value::as_str) == Some("VALID"));
    current_and_valid
        .or(current)
        .or(valid)
        .or(rows.first())
        .copied()
}

fn plan_from_responses(quota_body: &Value, subscription_body: Option<&Value>) -> String {
    if let Some(subscription) = first_subscription(subscription_body) {
        let plan = first_text_field(
            subscription,
            &[
                "product_name",
                "productName",
                "plan_name",
                "planName",
                "package_name",
                "packageName",
                "plan",
                "plan_type",
                "planType",
                "level",
            ],
            true,
        );
        if !plan.is_empty() {
            return plan;
        }
    }
    let quota_data = quota_body.get("data").unwrap_or(&Value::Null);
    first_text_field(
        quota_data,
        &[
            "planName",
            "plan_name",
            "packageName",
            "package_name",
            "plan",
            "plan_type",
            "planType",
            "level",
        ],
        true,
    )
}

fn subscription_reset_at(subscription_body: Option<&Value>) -> Option<String> {
    let subscription = first_subscription(subscription_body)?;
    alias(subscription, &["next_renew_time", "nextRenewTime"]).and_then(to_iso_timestamp)
}

fn zai_window(
    limit: &Value,
    kind: WindowKind,
    label: &str,
    fallback_reset_at: Option<String>,
    include_window_minutes: bool,
    reset_description: Option<&str>,
) -> Option<Window> {
    let used_percent = zai_used_percent(limit)?;
    let mut window = Window::new(kind);
    window.label = Some(label.to_owned());
    window.used_percent = Some(used_percent);
    window.show_meter = true;
    if include_window_minutes {
        window.window_minutes = zai_window_minutes(
            field_number(limit, &["unit"]),
            field_number(limit, &["number"]),
        );
    }
    window.resets_at =
        alias(limit, &["nextResetTime", "next_reset_time"]).and_then(to_iso_timestamp);
    if window.resets_at.is_none() {
        window.resets_at = fallback_reset_at;
    }
    window.reset_description = reset_description.map(str::to_owned);
    Some(window.normalize())
}

fn is_zai_session_token_limit(limit: &Value) -> bool {
    zai_window_minutes(
        field_number(limit, &["unit"]),
        field_number(limit, &["number"]),
    )
    .is_some_and(|minutes| minutes <= 6 * 60)
}

fn window_minutes_key(limit: &Value) -> u64 {
    zai_window_minutes(
        field_number(limit, &["unit"]),
        field_number(limit, &["number"]),
    )
    .unwrap_or(u64::MAX)
}

/// The windows and plan label a quota response describes.
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct ZaiUsage {
    pub plan: String,
    pub windows: Vec<Window>,
}

/// `parseZaiUsage`.
///
/// GLM coding-plan windows can arrive as `CREDIT_LIMIT` as well as the legacy
/// `TOKENS_LIMIT`; both share the same unit/number encoding, so they are sorted
/// together as token windows. The MCP `TIME_LIMIT` is a monthly bucket whose
/// window is encoded as a misleading one-minute marker, so it drops
/// `window_minutes`, reports `Monthly`, and falls back to the subscription renew
/// time when the body has none.
pub(crate) fn parse_zai_usage(quota_body: &Value, subscription_body: Option<&Value>) -> ZaiUsage {
    let plan = plan_from_responses(quota_body, subscription_body);
    let reset_at = subscription_reset_at(subscription_body);
    let limits = quota_body
        .get("data")
        .and_then(|data| data.get("limits"))
        .and_then(Value::as_array);

    let mut token_limits: Vec<&Value> = Vec::new();
    let mut time_limit: Option<&Value> = None;
    for limit in limits.into_iter().flatten() {
        if !limit.is_object() {
            continue;
        }
        let kind = field_text(limit, &["type", "limit_type"]).to_uppercase();
        match kind.as_str() {
            "TOKENS_LIMIT" | "CREDIT_LIMIT" if zai_used_percent(limit).is_some() => {
                token_limits.push(limit);
            }
            "TIME_LIMIT" if zai_used_percent(limit).is_some() => time_limit = Some(limit),
            _ => {}
        }
    }

    token_limits.sort_by_key(|limit| window_minutes_key(limit));
    let only = token_limits.first().copied();
    let session_token = if token_limits.len() >= 2 || only.is_some_and(is_zai_session_token_limit) {
        only
    } else {
        None
    };
    let weekly_token = if token_limits.len() >= 2 {
        token_limits.last().copied()
    } else if session_token.is_some() {
        None
    } else {
        only
    };

    let mut windows = Vec::new();
    if let Some(limit) = session_token
        && let Some(window) = zai_window(limit, WindowKind::Session, "5-hour", None, true, None)
    {
        windows.push(window);
    }
    if let Some(limit) = weekly_token
        && let Some(window) = zai_window(limit, WindowKind::Weekly, "Weekly", None, true, None)
    {
        windows.push(window);
    }
    if let Some(limit) = time_limit
        && let Some(mut window) = zai_window(
            limit,
            WindowKind::Billing,
            "MCP",
            reset_at,
            false,
            Some("Monthly"),
        )
    {
        if let Some(remaining) = field_number(limit, &["remaining"]) {
            window.remaining = Some(remaining);
        }
        windows.push(window);
    }

    ZaiUsage { plan, windows }
}

/// The cash balance window from the console finance report.
///
/// The report's amount is a high-precision decimal string (`"0E-9"`), and its
/// currency is not in the body: it follows the region. A balance has no cap, so
/// no meter is drawn.
pub(crate) fn zai_cash_balance_window(payload: &Value, region: &str) -> Option<Window> {
    let remaining = payload
        .get("data")
        .and_then(|data| data.get("availableBalance"))
        .and_then(number_or_null)?;
    let mut window = Window::new(WindowKind::Billing);
    window.metric = Some(WindowMetric::Credits);
    window.label = Some("Balance".to_owned());
    window.remaining = Some(remaining.max(0.0));
    window.currency = Some(zai_balance_currency(region).to_owned());
    window.show_meter = false;
    Some(window.normalize())
}

impl LimitProvider for ZaiProvider {
    fn id(&self) -> &'static str {
        "zai"
    }

    fn credential_lane(&self) -> CredentialLane {
        CredentialLane::fixed("api", LimitSource::Api, "providers/zai/apiKey")
    }

    fn endpoint(&self) -> ProbeEndpoint {
        ZAI_QUOTA_ENDPOINT
    }

    fn normalize(&self, payload: &Value, meta: &ProviderMeta) -> Option<Attempt> {
        let usage = parse_zai_usage(payload, None);
        if usage.windows.is_empty() {
            return None;
        }
        let mut row = LimitsProvider::new("zai", LimitStatus::Ok, LimitSource::Api);
        row.account_label = usage.plan;
        row.windows = usage.windows;
        Some(Attempt::new(meta.apply(row)))
    }

    fn fixtures(&self) -> &'static [ProviderFixture] {
        FIXTURES
    }

    fn probe_accounts(&self, ctx: &ProbeContext<'_>) -> Vec<Attempt> {
        if ctx.is_cancelled() {
            return vec![failure(
                "zai",
                LimitStatus::Unavailable,
                LimitSource::Api,
                ctx.meta,
            )];
        }
        let credential_id = self.credential_lane().credential_id(self.id());
        let mut rows: Vec<Attempt> = Vec::new();
        let read = ctx
            .credentials
            .with_secrets(&[credential_id], &mut |secrets: &[Option<&[u8]>]| {
                let key = secrets.first().and_then(|secret| *secret);
                let Some(key) = key.filter(|key| !key.is_empty()) else {
                    return;
                };
                match std::str::from_utf8(key) {
                    Ok(key) => rows.push(probe_with_key(ctx, key)),
                    Err(_) => rows.push(failure(
                        "zai",
                        LimitStatus::Unavailable,
                        LimitSource::Api,
                        ctx.meta,
                    )),
                }
            });
        match read {
            Ok(()) if rows.is_empty() => vec![failure(
                "zai",
                LimitStatus::NotConfigured,
                LimitSource::Api,
                ctx.meta,
            )],
            Ok(()) => rows,
            Err(error) => vec![failure(
                "zai",
                credential_error_status(error),
                LimitSource::Api,
                ctx.meta,
            )],
        }
    }
}

/// Send one authenticated GET and read its body.
fn fetch_json(ctx: &ProbeContext<'_>, url: &str, key: &str) -> Result<Value, LimitStatus> {
    let request = HttpRequest::get("zai", url)
        .with_header("authorization", format!("Bearer {key}"))
        .with_header("accept", "application/json");
    match ctx.transport.request(&request, ctx.deadline.deadline()) {
        Ok(response) if response.is_success() => read_zai_body(&response),
        Ok(response) => Err(status_for_http(response.status)),
        Err(failure) => Err(transport_status(failure)),
    }
}

/// A row that carries the identity that is already known.
fn row_for(
    ctx: &ProbeContext<'_>,
    status: LimitStatus,
    account_key: &str,
    region: &str,
) -> LimitsProvider {
    let mut row = LimitsProvider::new("zai", status, LimitSource::Api);
    row.account_key = account_key.to_owned();
    row.region = region.to_owned();
    row.updated_at = Some(ctx.updated_at_iso());
    ctx.meta.apply(row)
}

/// Probe one console key: quota, cash balance, and the subscription enrichment.
fn probe_with_key(ctx: &ProbeContext<'_>, key: &str) -> Attempt {
    let region = zai_region(&ctx.settings.zai_api_region);
    let account_key = hash_key(&["zai", key]);
    if ctx.is_cancelled() {
        return Attempt::new(row_for(ctx, LimitStatus::Unavailable, &account_key, region));
    }
    let origin = zai_origin(region);
    let quota = fetch_json(ctx, &format!("{origin}{ZAI_QUOTA_PATH}"), key);
    let balance = fetch_json(ctx, &format!("{origin}{ZAI_BALANCE_PATH}"), key);

    let mut windows: Vec<Window> = Vec::new();
    let mut plan = String::new();
    if let Ok(payload) = &quota {
        let mut usage = parse_zai_usage(payload, None);
        // Subscription only enriches usable quota; a revoked key or a no-plan
        // answer must not start another request (and another deadline).
        if !usage.windows.is_empty()
            && !ctx.is_cancelled()
            && let Ok(subscription) =
                fetch_json(ctx, &format!("{origin}{ZAI_SUBSCRIPTION_PATH}"), key)
        {
            usage = parse_zai_usage(payload, Some(&subscription));
        }
        plan = usage.plan;
        windows = usage.windows;
    }
    let balance_window = balance
        .as_ref()
        .ok()
        .and_then(|payload| zai_cash_balance_window(payload, region));
    let status = match &quota {
        Err(status) => *status,
        Ok(_) if windows.is_empty() && balance_window.is_none() => LimitStatus::Unavailable,
        Ok(_) => LimitStatus::Ok,
    };

    let mut row = LimitsProvider::new("zai", status, LimitSource::Api);
    row.account_key = account_key;
    row.account_label = plan;
    row.region = region.to_owned();
    row.updated_at = Some(ctx.updated_at_iso());
    row.windows = windows;
    if let Some(window) = balance_window {
        row.balance = Some(ProviderBalance {
            amount: window.remaining,
            currency: window.currency.clone(),
            ..ProviderBalance::default()
        });
        row.windows.push(window);
    }
    Attempt::new(ctx.meta.apply(row))
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::Ordering;

    use super::*;
    use crate::limits::providers::testkit::Harness;

    const QUOTA: &str = r#"{"code":200,"data":{"planName":"glm_coding_plan","limits":[{"type":"TOKENS_LIMIT","unit":5,"number":300,"usage":1000000,"remaining":250000,"nextResetTime":"2026-11-15T17:00:00Z"},{"type":"TOKENS_LIMIT","unit":6,"number":1,"usage":10000000,"remaining":7500000,"nextResetTime":"2026-11-20T00:00:00Z"},{"type":"TIME_LIMIT","unit":5,"number":1,"usage":100,"remaining":40}]}}"#;
    const BALANCE: &str = r#"{"code":200,"data":{"availableBalance":"12.50"}}"#;
    const SUBSCRIPTION: &str = r#"{"code":200,"data":[{"inCurrentPeriod":true,"status":"VALID","product_name":"glm_coding_max","next_renew_time":"2026-12-01T00:00:00Z"}]}"#;
    const KEY: &str = "zai-canary-key-0a1b2c";

    fn harness(responses: Vec<(u16, String)>) -> Harness {
        Harness::new(&[("providers/zai/apiKey", KEY)], responses)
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
    fn a_coding_plan_maps_session_weekly_mcp_and_balance_windows() {
        let harness = harness(vec![
            (200, QUOTA.to_owned()),
            (200, BALANCE.to_owned()),
            (200, SUBSCRIPTION.to_owned()),
        ]);
        let attempts = ZAI.probe_accounts(&harness.context());
        assert_eq!(attempts.len(), 1);
        let row = &attempts[0].provider;
        assert_eq!(row.status, LimitStatus::Ok);
        assert_eq!(row.source, LimitSource::Api);
        assert_eq!(row.region, "global");
        assert_eq!(row.account_label, "GLM Coding Max");
        assert_eq!(row.windows.len(), 4);

        let session = &row.windows[0];
        assert_eq!(session.kind, WindowKind::Session);
        assert_eq!(session.label.as_deref(), Some("5-hour"));
        assert_eq!(session.used_percent, Some(75.0));
        assert_eq!(session.window_minutes, Some(300));
        assert_eq!(
            session.resets_at.as_deref(),
            Some("2026-11-15T17:00:00.000Z")
        );

        let weekly = &row.windows[1];
        assert_eq!(weekly.kind, WindowKind::Weekly);
        assert_eq!(weekly.used_percent, Some(25.0));
        assert_eq!(weekly.window_minutes, Some(10080));

        let mcp = &row.windows[2];
        assert_eq!(mcp.kind, WindowKind::Billing);
        assert_eq!(mcp.label.as_deref(), Some("MCP"));
        assert_eq!(mcp.used_percent, Some(60.0));
        assert_eq!(mcp.remaining, Some(40.0));
        assert_eq!(mcp.reset_description.as_deref(), Some("Monthly"));
        assert_eq!(mcp.window_minutes, None);
        // The renewal time comes from the subscription, not the quota body.
        assert_eq!(mcp.resets_at.as_deref(), Some("2026-12-01T00:00:00.000Z"));

        let balance = &row.windows[3];
        assert_eq!(balance.kind, WindowKind::Billing);
        assert_eq!(balance.metric, Some(WindowMetric::Credits));
        assert_eq!(balance.label.as_deref(), Some("Balance"));
        assert_eq!(balance.remaining, Some(12.5));
        assert_eq!(balance.currency.as_deref(), Some("USD"));
        assert!(!balance.show_meter);

        let reported = row.balance.as_ref().expect("balance");
        assert_eq!(reported.amount, Some(12.5));
        assert_eq!(reported.currency.as_deref(), Some("USD"));
    }

    #[test]
    fn a_business_401_inside_http_200_is_unauthorized_but_keeps_the_balance() {
        let harness = harness(vec![
            (200, r#"{"code":401,"message":"token expired"}"#.to_owned()),
            (200, BALANCE.to_owned()),
        ]);
        let attempts = ZAI.probe_accounts(&harness.context());
        let row = &attempts[0].provider;
        assert_eq!(row.status, LimitStatus::Unauthorized);
        assert_eq!(row.windows.len(), 1);
        assert_eq!(row.windows[0].label.as_deref(), Some("Balance"));
    }

    #[test]
    fn a_quota_failure_propagates_while_preserving_the_balance_window() {
        let harness = harness(vec![(500, "{}".to_owned()), (200, BALANCE.to_owned())]);
        let attempts = ZAI.probe_accounts(&harness.context());
        let row = &attempts[0].provider;
        assert_eq!(row.status, LimitStatus::Unavailable);
        assert_eq!(row.windows.len(), 1);
        assert_eq!(row.windows[0].label.as_deref(), Some("Balance"));
        assert!(row.balance.is_some());
    }

    #[test]
    fn a_business_500_with_a_fulfilled_balance_is_ok() {
        // A key with no subscription answers HTTP 200 with code 500 in the body.
        // That is a state, not a transport failure: the fulfilled finance report
        // still makes the row usable.
        let harness = harness(vec![
            (
                200,
                r#"{"code":500,"message":"no subscription"}"#.to_owned(),
            ),
            (200, BALANCE.to_owned()),
        ]);
        let attempts = ZAI.probe_accounts(&harness.context());
        let row = &attempts[0].provider;
        assert_eq!(row.status, LimitStatus::Ok);
        assert_eq!(row.windows.len(), 1);
        assert_eq!(row.windows[0].label.as_deref(), Some("Balance"));
        assert_eq!(row.windows[0].remaining, Some(12.5));
    }

    #[test]
    fn a_failed_subscription_enrichment_keeps_the_usable_quota() {
        let harness = harness(vec![
            (200, QUOTA.to_owned()),
            (200, BALANCE.to_owned()),
            (500, "{}".to_owned()),
        ]);
        let attempts = ZAI.probe_accounts(&harness.context());
        let row = &attempts[0].provider;
        assert_eq!(row.status, LimitStatus::Ok);
        assert_eq!(row.windows.len(), 4);
        // Fallback to the quota body's own plan name.
        assert_eq!(row.account_label, "GLM Coding Plan");
        // No subscription renew time, so the MCP window has no reset.
        assert_eq!(row.windows[2].resets_at, None);
    }

    #[test]
    fn the_region_selects_the_origin_and_the_balance_currency() {
        let mut harness = harness(vec![(200, QUOTA.to_owned()), (200, BALANCE.to_owned())]);
        harness.settings.zai_api_region = "bigmodel-cn".to_owned();
        let attempts = ZAI.probe_accounts(&harness.context());
        let row = &attempts[0].provider;
        assert_eq!(row.region, "bigmodel-cn");
        assert_eq!(row.windows[3].currency.as_deref(), Some("CNY"));
        for url in urls(&harness) {
            assert!(
                url.starts_with("https://open.bigmodel.cn/"),
                "request went to {url}"
            );
        }
    }

    #[test]
    fn the_region_recognises_the_documented_spellings() {
        for raw in [
            "bigmodel-cn",
            "bigmodel",
            "cn",
            "china",
            "open.bigmodel.cn",
            "https://bigmodel.cn",
            " BIGMODEL ",
        ] {
            assert_eq!(zai_region(raw), "bigmodel-cn", "{raw}");
        }
        for raw in ["", "global", "z.ai", "https://api.z.ai"] {
            assert_eq!(zai_region(raw), "global", "{raw}");
        }
    }

    #[test]
    fn a_missing_key_makes_no_request() {
        let harness = Harness::new(&[], vec![(200, QUOTA.to_owned())]);
        let attempts = ZAI.probe_accounts(&harness.context());
        assert_eq!(attempts.len(), 1);
        assert_eq!(attempts[0].provider.status, LimitStatus::NotConfigured);
        assert!(urls(&harness).is_empty(), "a keyless probe made a request");
    }

    #[test]
    fn a_cancelled_probe_makes_no_request() {
        let harness = harness(vec![(200, QUOTA.to_owned())]);
        harness.cancel.store(true, Ordering::SeqCst);
        let attempts = ZAI.probe_accounts(&harness.context());
        assert_eq!(attempts[0].provider.status, LimitStatus::Unavailable);
        assert!(urls(&harness).is_empty());
    }

    #[test]
    fn no_row_or_debug_output_carries_the_key() {
        let harness = harness(vec![
            (200, QUOTA.to_owned()),
            (200, BALANCE.to_owned()),
            (200, SUBSCRIPTION.to_owned()),
        ]);
        let attempts = ZAI.probe_accounts(&harness.context());
        let json = serde_json::to_string(&attempts[0].provider).expect("json");
        let debug = format!("{:?}", attempts[0]);
        assert!(!json.contains(KEY), "row leaked the key");
        assert!(!debug.contains(KEY), "debug leaked the key");
        assert!(!json.contains("Bearer"), "row leaked an auth header");
    }

    #[test]
    fn the_account_key_is_a_fingerprint_of_the_key() {
        let harness = harness(vec![(200, QUOTA.to_owned()), (200, BALANCE.to_owned())]);
        let attempts = ZAI.probe_accounts(&harness.context());
        assert_eq!(attempts[0].provider.account_key, hash_key(&["zai", KEY]));
        assert!(!attempts[0].provider.account_key.contains(KEY));
    }
}
