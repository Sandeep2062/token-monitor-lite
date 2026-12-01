//! Kimi quota provider.
//!
//! Ports `fetchKimiLimits` (`providers/kimi/limits.js`): the Code API at
//! `https://api.kimi.com/coding/v1/usages` is the primary lane, and the optional
//! Web lane reads the same account's usage through `www.kimi.com`'s gateway.
//! They are independent credential fields — a Code API key and a Web access
//! token — and a row combines them by kind: the Code API's windows win, and the
//! Web lane only fills a cadence the API did not answer.
//!
//! Window mapping
//! --------------
//! `limit_5h` (a `used_ratio` pool) is the 5-hour session; the top-level
//! `usage` detail — `FEATURE_CODING`, the number the console shows — is the
//! weekly quota; `limits[]` backfills whichever cadence the detail did not
//! cover. `limit_month_total` becomes the monthly `billing` window with a
//! `Kimi n% · Code m%` breakdown. Every `*Ratio` field is a 0..=1 **fraction**,
//! and a value past 1 means the quota is over-consumed — it is not read as a
//! 0-100 scale, because that would paint a spent window as nearly full.
//! `used_ratio` stays unclamped where two ratios are compared and is clamped
//! only for the meter.
//!
//! Identity
//! --------
//! The configured **primary** credential decides the account identity, not
//! whichever lane answered, so a transient Code-API failure cannot create a
//! second row when the Web lane succeeds.

use serde_json::Value;

use super::{
    CredentialLane, LimitProvider, ProbeContext, ProviderFixture, ProviderMeta,
    credential_error_status, hash_key, number_or_null, percent_round3, secret_text,
    status_for_http, transport_status,
};
use crate::limits::provider::{LimitSource, LimitsProvider};
use crate::limits::status::LimitStatus;
use crate::limits::store::Attempt;
use crate::limits::transport::{HttpRequest, ProbeEndpoint, ProbeResponse};
use crate::limits::window::{Window, WindowKind};

const CODE_USAGE_URL: &str = "https://api.kimi.com/coding/v1/usages";
const WEB_USAGE_URL: &str =
    "https://www.kimi.com/apiv2/kimi.gateway.billing.v1.BillingService/GetUsages";

const SESSION_MINUTES: u64 = 5 * 60;
const WEEKLY_MINUTES: u64 = 7 * 24 * 60;
/// A `limits[]` entry no longer than six hours is the rolling session.
const SESSION_MAX_MINUTES: f64 = 6.0 * 60.0;

const KIMI_ENDPOINT: ProbeEndpoint = ProbeEndpoint {
    provider: "kimi",
    url: CODE_USAGE_URL,
    credential: "providers/kimi/apiKey",
};

const FIXTURES: &[ProviderFixture] = &[
    ProviderFixture {
        name: "success",
        status: 200,
        body: r#"{"usage":{"name":"Weekly","used":30,"limit":100,"resetTime":"2026-11-20T00:00:00Z"},"limits":[{"detail":{"used":40,"limit":100},"window":{"duration":300,"timeUnit":"TIME_UNIT_MINUTE"},"resetTime":"2026-11-15T17:00:00Z"}]}"#,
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
pub struct KimiProvider;

pub static KIMI: KimiProvider = KimiProvider;

/// A bearer token from a pasted header, cookie pair, or bare value.
///
/// The reference accepts an `Authorization:` prefix, a `Bearer ` prefix, an
/// `access_token=…` storage entry, or a `kimi-auth=…` cookie pair. Anything
/// carrying another cookie pair or a `curl` command is refused rather than
/// guessed at, so a pasted browser header cannot become a partially-formed
/// token.
pub(crate) fn web_token(input: &str) -> Option<String> {
    let mut raw = input.trim();
    if raw.is_empty() {
        return None;
    }
    // One leading `Authorization:` or `Bearer ` wrapper.
    for prefix in ["authorization", "bearer"] {
        if let Some(rest) = strip_prefix_ignore_case(raw, prefix) {
            let rest = rest.trim_start();
            let rest = if prefix == "authorization" {
                rest.strip_prefix(':').map(str::trim_start).unwrap_or(rest)
            } else {
                rest
            };
            raw = rest.trim();
        }
    }
    if raw.is_empty() {
        return None;
    }
    // `access_token=…` (a storage document) is the whole value.
    if let Some(rest) = strip_prefix_ignore_case(raw, "access_token")
        && let Some(value) = rest.strip_prefix('=')
    {
        let value = value.trim().trim_matches([';', ' ', '\'', '"']);
        return sanitize(value);
    }
    // A cookie string names the token in its `kimi-auth` pair.
    if raw.contains(';') || raw.to_ascii_lowercase().starts_with("cookie:") {
        for part in raw.split(';') {
            let part = part.trim().trim_start_matches("Cookie:").trim();
            if let Some(value) = strip_prefix_ignore_case(part, "kimi-auth")
                && let Some(value) = value.strip_prefix('=')
            {
                return sanitize(value.trim().trim_matches(['"', '\'']));
            }
        }
        return None;
    }
    if raw.to_ascii_lowercase().starts_with("curl ") {
        return None;
    }
    sanitize(raw)
}

fn strip_prefix_ignore_case<'a>(value: &'a str, prefix: &str) -> Option<&'a str> {
    let head = value.get(..prefix.len())?;
    head.eq_ignore_ascii_case(prefix)
        .then(|| &value[prefix.len()..])
}

fn sanitize(value: &str) -> Option<String> {
    let trimmed = value.trim();
    if trimmed.is_empty()
        || trimmed
            .chars()
            .any(|character| matches!(character, '\u{0}'..='\u{1f}' | '\u{7f}') || character == ';')
    {
        return None;
    }
    Some(trimmed.to_owned())
}

/// A `duration`/`timeUnit` pair in minutes.
///
/// The API uses protobuf enum spellings like `TIME_UNIT_MINUTE`, so the unit is
/// matched by substring rather than by prefix.
fn window_minutes(duration: Option<f64>, unit: &str) -> Option<u64> {
    let amount = duration.filter(|amount| *amount > 0.0)?;
    let unit = unit.trim().to_ascii_uppercase();
    let minutes = if unit.contains("MIN") {
        amount
    } else if unit.contains("HOUR") {
        amount * 60.0
    } else if unit.contains("DAY") {
        amount * 24.0 * 60.0
    } else if unit.contains("WEEK") {
        amount * 7.0 * 24.0 * 60.0
    } else if unit.contains("MONTH") {
        amount * 30.0 * 24.0 * 60.0
    } else {
        return None;
    };
    Some(minutes.round() as u64)
}

/// A cadence from a window length: six hours or less is the session.
fn classify_minutes(minutes: Option<u64>) -> WindowKind {
    match minutes {
        Some(minutes) if minutes as f64 <= SESSION_MAX_MINUTES => WindowKind::Session,
        _ => WindowKind::Weekly,
    }
}

fn kind_label(kind: WindowKind) -> &'static str {
    if kind == WindowKind::Session {
        "5-hour"
    } else {
        "Weekly"
    }
}

/// The dial keys a detail block may spell its counters with.
const DETAIL_USED: [&str; 8] = [
    "used",
    "usedValue",
    "used_value",
    "usedAmount",
    "used_amount",
    "currentValue",
    "current_value",
    "consumed",
];
const DETAIL_LIMIT: [&str; 9] = [
    "limit",
    "limitValue",
    "limit_value",
    "total",
    "totalValue",
    "total_value",
    "quota",
    "quotaValue",
    "max",
];
const DETAIL_REMAINING: [&str; 3] = ["remaining", "remainingValue", "remaining_value"];
const DETAIL_PERCENT: [&str; 6] = [
    "percent",
    "percentage",
    "usedPercent",
    "used_percent",
    "usagePercentage",
    "usage_percentage",
];

/// The first of `keys` present as a number.
fn pick_number(value: &Value, keys: &[&str]) -> Option<f64> {
    keys.iter().find_map(|key| number_or_null(&value[*key]))
}

/// The first of `keys` present as a non-empty string.
fn pick_text(value: &Value, keys: &[&str]) -> String {
    keys.iter()
        .filter_map(|key| value[*key].as_str())
        .map(str::trim)
        .find(|found| !found.is_empty())
        .unwrap_or("")
        .to_owned()
}

/// The first of `keys` present and not null.
fn pick_raw<'a>(value: &'a Value, keys: &[&str]) -> Option<&'a Value> {
    keys.iter()
        .map(|key| &value[*key])
        .find(|found| !found.is_null() && !found.as_str().is_some_and(|text| text.is_empty()))
}

/// `usedPercentFromDetail`: whichever of the three shapes the detail carries.
fn used_percent_from_detail(detail: &Value) -> Option<f64> {
    if !detail.is_object() {
        return None;
    }
    let used = pick_number(detail, &DETAIL_USED);
    let limit = pick_number(detail, &DETAIL_LIMIT);
    if let (Some(used), Some(limit)) = (used, limit)
        && limit > 0.0
    {
        return Some(percent_round3((used / limit) * 100.0));
    }
    if let (Some(limit), Some(remaining)) = (limit, pick_number(detail, &DETAIL_REMAINING))
        && limit > 0.0
    {
        return Some(percent_round3(((limit - remaining) / limit) * 100.0));
    }
    pick_number(detail, &DETAIL_PERCENT).map(percent_round3)
}

/// The `detail` block of one `limits[]` entry.
fn entry_detail(entry: &Value) -> &Value {
    for key in ["detail", "usage", "quota"] {
        if entry[key].is_object() {
            return &entry[key];
        }
    }
    entry
}

/// The `window` block of one `limits[]` entry.
fn entry_window(entry: &Value) -> &Value {
    for key in ["window", "period", "rateLimit", "rate_limit", "timeWindow"] {
        if entry[key].is_object() {
            return &entry[key];
        }
    }
    entry
}

/// `limitEntries`: the `limits[]` array as (percent, minutes, reset).
fn limit_entries(body: &Value) -> Vec<(f64, Option<u64>, Option<String>)> {
    let array = ["limits", "limitInfos", "rateLimits", "windows"]
        .iter()
        .find_map(|key| body[*key].as_array());
    let Some(array) = array else {
        return Vec::new();
    };
    array
        .iter()
        .filter_map(|entry| {
            let detail = entry_detail(entry);
            let percent = used_percent_from_detail(detail)?;
            let window = entry_window(entry);
            let duration = pick_number(
                window,
                &["duration", "windowDuration", "size", "value", "length"],
            );
            let unit = pick_text(window, &["timeUnit", "time_unit", "unit", "windowUnit"]);
            let reset = pick_raw(detail, &["resetTime", "reset_time", "resetAt", "reset_at"])
                .or_else(|| pick_raw(window, &["resetTime", "reset_time", "resetAt", "reset_at"]))
                // The CLI also writes the reset on the entry itself.
                .or_else(|| pick_raw(entry, &["resetTime", "reset_time", "resetAt", "reset_at"]))
                .and_then(|value| value.as_str())
                .and_then(super::normalise_instant);
            Some((percent, window_minutes(duration, &unit), reset))
        })
        .collect()
}

/// A `*Ratio` field as a percentage, unclamped, so two can be compared.
fn raw_ratio_percent(value: &Value) -> Option<f64> {
    let ratio = number_or_null(value).filter(|ratio| *ratio >= 0.0)?;
    Some(ratio * 100.0)
}

fn clamp_percent(value: f64) -> f64 {
    value.clamp(0.0, 100.0)
}

fn ratio_label(value: f64) -> String {
    let rounded = (value * 100.0).round() / 100.0;
    format!("{rounded}")
}

/// `parseKimiUsage`: the Code API's windows.
pub(crate) fn parse_usage(payload: &Value) -> Vec<Window> {
    let body = if payload["data"].is_object() {
        &payload["data"]
    } else {
        payload
    };
    let mut windows = Vec::new();
    let mut seen: Vec<WindowKind> = Vec::new();

    // The top-level `usage` detail is the authoritative weekly quota on both
    // endpoints, so it goes first; `limits[]` only backfills what it lacks.
    let usage = &body["usage"];
    if usage.is_object()
        && let Some(percent) = used_percent_from_detail(usage)
    {
        let name = pick_text(usage, &["name", "label", "title"]);
        // The detail's own name only ever distinguishes an hourly cadence from
        // the weekly one, and weekly is the default.
        let hourly = name.to_ascii_lowercase().contains("hour") || name.contains('时');
        let kind = if hourly {
            WindowKind::Session
        } else {
            WindowKind::Weekly
        };
        let reset = pick_raw(usage, &["reset_at", "resetAt", "resetTime", "reset_time"])
            .and_then(Value::as_str)
            .and_then(super::normalise_instant);
        let mut window = Window::new(kind);
        window.label = Some(if name.is_empty() {
            kind_label(kind).to_owned()
        } else {
            name
        });
        window.used_percent = Some(clamp_percent(percent));
        window.window_minutes = (kind == WindowKind::Weekly).then_some(WEEKLY_MINUTES);
        window.resets_at = reset;
        window.show_meter = true;
        windows.push(window);
        seen.push(kind);
    }

    let entries = limit_entries(body);
    let classified = if entries.len() == 2 {
        classify_pair(&entries)
    } else {
        entries
            .iter()
            .map(|(percent, minutes, reset)| {
                (
                    *percent,
                    classify_minutes(*minutes),
                    *minutes,
                    reset.clone(),
                )
            })
            .collect()
    };
    for (percent, kind, minutes, reset) in classified {
        if seen.contains(&kind) {
            continue;
        }
        seen.push(kind);
        let mut window = Window::new(kind);
        window.label = Some(kind_label(kind).to_owned());
        window.used_percent = Some(clamp_percent(percent));
        window.window_minutes = minutes;
        window.resets_at = reset;
        window.show_meter = true;
        windows.push(window);
    }

    // The named ratio pools, first the 5-hour one.
    let pools = &body["usages"];
    if !seen.contains(&WindowKind::Session)
        && let Some(percent) = raw_ratio_percent(&pools["limit_5h"]["used_ratio"])
            .or_else(|| raw_ratio_percent(&pools["limit_5h"]["usedRatio"]))
    {
        seen.push(WindowKind::Session);
        let mut window = Window::new(WindowKind::Session);
        window.label = Some("5-hour".to_owned());
        window.used_percent = Some(percent_round3(clamp_percent(percent)));
        window.window_minutes = Some(SESSION_MINUTES);
        window.resets_at = pick_raw(&pools["limit_5h"], &["reset_time", "resetTime"])
            .and_then(Value::as_str)
            .and_then(super::normalise_instant);
        window.show_meter = true;
        windows.push(window);
    }

    if !seen.contains(&WindowKind::Billing)
        && let Some(total_percent) = raw_ratio_percent(&pools["limit_month_total"]["used_ratio"])
            .or_else(|| raw_ratio_percent(&pools["limit_month_total"]["usedRatio"]))
    {
        let code_percent = raw_ratio_percent(&pools["limit_month_code"]["used_ratio"])
            .or_else(|| raw_ratio_percent(&pools["limit_month_code"]["usedRatio"]));
        // The breakdown is plain text, so an over-consumed pool reads honestly
        // rather than being clamped to a spend the account never made.
        let detail = code_percent
            .map(|code| {
                let code = code.min(total_percent);
                format!(
                    "Kimi {}% · Code {}%",
                    ratio_label((total_percent - code).max(0.0)),
                    ratio_label(code)
                )
            })
            .unwrap_or_default();
        let mut window = Window::new(WindowKind::Billing);
        window.label = Some("Monthly".to_owned());
        window.used_percent = Some(percent_round3(clamp_percent(total_percent)));
        window.resets_at = pick_raw(&pools["limit_month_total"], &["reset_time", "resetTime"])
            .and_then(Value::as_str)
            .and_then(super::normalise_instant);
        window.detail = (!detail.is_empty()).then_some(detail);
        window.show_meter = true;
        windows.push(window);
    }

    windows
}

/// A response that flattened exactly two windows into `limits[]`.
///
/// The canonical response does not need this: it has one session entry and
/// carries the weekly quota in `usage`. A compatible proxy that reports both
/// keeps both even when a unit spelling cannot be parsed.
fn classify_pair(
    entries: &[(f64, Option<u64>, Option<String>)],
) -> Vec<(f64, WindowKind, Option<u64>, Option<String>)> {
    let (a, b) = (&entries[0], &entries[1]);
    if let (Some(a_minutes), Some(b_minutes)) = (a.1, b.1)
        && classify_minutes(Some(a_minutes)) != classify_minutes(Some(b_minutes))
    {
        // The two cadences are reported session first, whatever the order the
        // array arrived in.
        let a_kind = classify_minutes(Some(a_minutes));
        let b_kind = classify_minutes(Some(b_minutes));
        let (session, session_kind, weekly, weekly_kind) = if a_kind == WindowKind::Session {
            (a, a_kind, b, b_kind)
        } else {
            (b, b_kind, a, a_kind)
        };
        return vec![
            (session.0, session_kind, session.1, session.2.clone()),
            (weekly.0, weekly_kind, weekly.1, weekly.2.clone()),
        ];
    }
    // The shorter window is the session; an unknown length sorts second.
    let session_first = match (a.1, b.1) {
        (Some(a_minutes), Some(b_minutes)) => a_minutes <= b_minutes,
        (Some(_), None) => true,
        (None, Some(_)) => false,
        (None, None) => true,
    };
    let (session, weekly) = if session_first { (a, b) } else { (b, a) };
    vec![
        (session.0, WindowKind::Session, session.1, session.2.clone()),
        (weekly.0, WindowKind::Weekly, weekly.1, weekly.2.clone()),
    ]
}

/// The Web gateway's `FEATURE_CODING` entry, read by the same mapper.
pub(crate) fn parse_web_usage(payload: &Value) -> Vec<Window> {
    let body = if payload["data"].is_object() {
        &payload["data"]
    } else {
        payload
    };
    let Some(usages) = body["usages"].as_array() else {
        return Vec::new();
    };
    let Some(coding) = usages
        .iter()
        .find(|entry| entry["scope"].as_str() == Some("FEATURE_CODING"))
    else {
        return Vec::new();
    };
    parse_usage(&serde_json::json!({
        "usage": coding["detail"],
        "limits": coding["limits"],
    }))
}

/// The first window of each cadence wins, in canonical order.
fn merge_windows(groups: &[Vec<Window>]) -> Vec<Window> {
    let mut by_kind: Vec<(WindowKind, Window)> = Vec::new();
    for windows in groups {
        for window in windows {
            if !by_kind.iter().any(|(kind, _)| *kind == window.kind) {
                by_kind.push((window.kind, window.clone()));
            }
        }
    }
    [WindowKind::Session, WindowKind::Weekly, WindowKind::Billing]
        .into_iter()
        .filter_map(|kind| {
            by_kind
                .iter()
                .find(|(candidate, _)| *candidate == kind)
                .map(|(_, window)| window.clone())
        })
        .collect()
}

/// One JSON request, POST when a body is supplied.
fn kimi_request(
    ctx: &ProbeContext<'_>,
    url: &str,
    headers: &[(&str, String)],
    body: Option<&str>,
) -> Result<Value, LimitStatus> {
    let mut request = match body {
        Some(body) => HttpRequest::post("kimi", url, body),
        None => HttpRequest::get("kimi", url),
    };
    for (name, value) in headers {
        request = request.with_header(*name, value.clone());
    }
    let response: ProbeResponse = ctx
        .transport
        .request(&request, ctx.deadline.deadline())
        .map_err(transport_status)?;
    if !response.is_success() {
        return Err(status_for_http(response.status));
    }
    serde_json::from_str(&response.body).map_err(|_| LimitStatus::Unavailable)
}

/// The status a group of failed lanes reports: the most actionable one.
fn failure_status(statuses: &[LimitStatus]) -> LimitStatus {
    if statuses.contains(&LimitStatus::Unauthorized) {
        LimitStatus::Unauthorized
    } else if statuses.contains(&LimitStatus::SourceRateLimited) {
        LimitStatus::SourceRateLimited
    } else {
        LimitStatus::Unavailable
    }
}

/// The probe with one or both credentials.
fn kimi_row(ctx: &ProbeContext<'_>, api_key: Option<&str>, web_token: Option<&str>) -> Attempt {
    // The configured primary credential decides the identity, so a failed Code
    // read cannot create a second row when the Web lane answers.
    let secret = api_key.or(web_token).unwrap_or("");
    let mut row = LimitsProvider::new("kimi", LimitStatus::Unavailable, LimitSource::Api);
    row.account_key = hash_key(&["kimi", secret]);
    row.updated_at = Some(ctx.updated_at_iso());

    let mut errors: Vec<LimitStatus> = Vec::new();
    let mut code_windows = Vec::new();
    let mut web_windows = Vec::new();

    if let Some(key) = api_key {
        let headers = [
            ("authorization", format!("Bearer {key}")),
            ("accept", "application/json".to_owned()),
        ];
        match kimi_request(ctx, CODE_USAGE_URL, &headers, None) {
            Ok(body) => code_windows = parse_usage(&body),
            Err(status) => errors.push(status),
        }
    }

    let answered = code_windows
        .iter()
        .map(|window| window.kind)
        .collect::<Vec<_>>();
    let missing = [WindowKind::Session, WindowKind::Weekly, WindowKind::Billing]
        .into_iter()
        .any(|kind| !answered.contains(&kind));
    if let Some(token) = web_token
        && (api_key.is_none() || missing)
        && !ctx.is_cancelled()
    {
        let headers = [
            ("authorization", format!("Bearer {token}")),
            ("cookie", format!("kimi-auth={token}")),
            ("content-type", "application/json".to_owned()),
            ("accept", "application/json".to_owned()),
            ("origin", "https://www.kimi.com".to_owned()),
            ("referer", "https://www.kimi.com/code/console".to_owned()),
            ("connect-protocol-version", "1".to_owned()),
            ("x-language", "en-US".to_owned()),
            ("x-msh-platform", "web".to_owned()),
        ];
        match kimi_request(
            ctx,
            WEB_USAGE_URL,
            &headers,
            Some(r#"{"scope":["FEATURE_CODING"]}"#),
        ) {
            Ok(body) => web_windows = parse_web_usage(&body),
            Err(status) => errors.push(status),
        }
    }

    let windows = merge_windows(&[code_windows, web_windows]);
    row.source = if windows.is_empty() {
        LimitSource::Api
    } else if answered.is_empty() {
        LimitSource::Web
    } else {
        LimitSource::Api
    };
    row.status = if windows.is_empty() {
        failure_status(&errors)
    } else {
        LimitStatus::Ok
    };
    row.windows = windows;
    Attempt::new(ctx.meta.apply(row))
}

impl LimitProvider for KimiProvider {
    fn id(&self) -> &'static str {
        "kimi"
    }

    fn credential_lane(&self) -> CredentialLane {
        CredentialLane::fixed("api", LimitSource::Api, "providers/kimi/apiKey")
    }

    fn endpoint(&self) -> ProbeEndpoint {
        KIMI_ENDPOINT
    }

    fn credential_ids(&self) -> Vec<String> {
        vec![
            self.credential_lane().credential_id(self.id()),
            crate::credentials::stable_credential_id("providers/kimi/webAccessToken"),
        ]
    }

    fn normalize(&self, payload: &Value, meta: &ProviderMeta) -> Option<Attempt> {
        let windows = parse_usage(payload);
        if windows.is_empty() {
            return None;
        }
        let mut row = LimitsProvider::new("kimi", LimitStatus::Ok, LimitSource::Api);
        row.windows = windows;
        Some(Attempt::new(meta.apply(row)))
    }

    fn fixtures(&self) -> &'static [ProviderFixture] {
        FIXTURES
    }

    fn probe_accounts(&self, ctx: &ProbeContext<'_>) -> Vec<Attempt> {
        let lane = self.credential_lane();
        let ids = self.credential_ids();
        if ctx.is_cancelled() {
            return vec![super::failure(
                self.id(),
                LimitStatus::Unavailable,
                lane.source,
                ctx.meta,
            )];
        }
        let mut attempt: Option<Attempt> = None;
        let read = ctx
            .credentials
            .with_secrets(&ids, &mut |secrets: &[Option<&[u8]>]| {
                let api_key = secret_text(secrets.first().copied().flatten());
                let web = secrets
                    .get(1)
                    .copied()
                    .flatten()
                    .and_then(|bytes| std::str::from_utf8(bytes).ok())
                    .and_then(web_token);
                if api_key.is_none() && web.is_none() {
                    return;
                }
                attempt = Some(kimi_row(ctx, api_key.as_deref(), web.as_deref()));
            });
        let attempt = match read {
            Err(error) => super::failure(
                self.id(),
                credential_error_status(error),
                lane.source,
                ctx.meta,
            ),
            Ok(()) => attempt.unwrap_or_else(|| {
                super::failure(self.id(), LimitStatus::NotConfigured, lane.source, ctx.meta)
            }),
        };
        vec![attempt]
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::limits::providers::testkit::Harness;

    const KEY: &str = "sk-kimi-key";
    const WEB: &str = "eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiJ1c2VyLTEifQ.c2ln";

    fn harness(responses: Vec<(u16, String)>) -> Harness {
        Harness::new(&[("providers/kimi/apiKey", KEY)], responses)
    }

    const CODE: &str = r#"{"usage":{"name":"Weekly","used":30,"limit":100,"resetTime":"2026-11-20T00:00:00Z"},"limits":[{"detail":{"used":40,"limit":100},"window":{"duration":300,"timeUnit":"TIME_UNIT_MINUTE"},"resetTime":"2026-11-15T17:00:00Z"}]}"#;

    #[test]
    fn the_code_api_maps_the_weekly_detail_and_the_session_limit() {
        let windows = parse_usage(&serde_json::from_str(CODE).expect("json"));
        assert_eq!(windows.len(), 2);
        assert_eq!(windows[0].kind, WindowKind::Weekly);
        assert_eq!(windows[0].used_percent, Some(30.0));
        assert_eq!(windows[0].window_minutes, Some(10_080));
        assert_eq!(windows[1].kind, WindowKind::Session);
        assert_eq!(windows[1].used_percent, Some(40.0));
        assert_eq!(windows[1].window_minutes, Some(300));
        assert_eq!(
            windows[1].resets_at.as_deref(),
            Some("2026-11-15T17:00:00Z")
        );
    }

    #[test]
    fn the_usage_detail_outranks_a_competing_weekly_limit() {
        let body: Value = serde_json::from_str(
            r#"{"usage":{"name":"Weekly","used":10,"limit":100},"limits":[{"detail":{"used":90,"limit":100},"window":{"duration":7,"timeUnit":"TIME_UNIT_DAY"}}]}"#,
        )
        .expect("json");
        let windows = parse_usage(&body);
        assert_eq!(windows.len(), 1);
        assert_eq!(windows[0].used_percent, Some(10.0));
    }

    #[test]
    fn the_ratio_pools_fill_the_session_and_monthly_cadences() {
        let body: Value = serde_json::from_str(
            r#"{"usages":{"limit_5h":{"used_ratio":0.25,"reset_time":"2026-11-15T17:00:00Z"},"limit_month_total":{"used_ratio":0.5,"reset_time":"2026-12-01T00:00:00Z"},"limit_month_code":{"used_ratio":0.3}}}"#,
        )
        .expect("json");
        let windows = parse_usage(&body);
        assert_eq!(windows.len(), 2);
        assert_eq!(windows[0].kind, WindowKind::Session);
        assert_eq!(windows[0].used_percent, Some(25.0));
        assert_eq!(windows[0].window_minutes, Some(300));
        let monthly = &windows[1];
        assert_eq!(monthly.kind, WindowKind::Billing);
        assert_eq!(monthly.used_percent, Some(50.0));
        assert_eq!(monthly.detail.as_deref(), Some("Kimi 20% · Code 30%"));
    }

    #[test]
    fn an_over_consumed_ratio_is_not_read_as_a_percentage() {
        // 1.005 is 100.5% used, not 1% used: inferring the scale from the value
        // would paint a spent window as nearly full.
        let body: Value =
            serde_json::from_str(r#"{"usages":{"limit_5h":{"used_ratio":1.005}}}"#).expect("json");
        let windows = parse_usage(&body);
        assert_eq!(windows[0].used_percent, Some(100.0));
    }

    #[test]
    fn the_breakdown_reports_an_over_consumed_pool_honestly() {
        let body: Value = serde_json::from_str(
            r#"{"usages":{"limit_month_total":{"used_ratio":1.2},"limit_month_code":{"used_ratio":1.5}}}"#,
        )
        .expect("json");
        let windows = parse_usage(&body);
        // The meter saturates, the text does not.
        assert_eq!(windows[0].used_percent, Some(100.0));
        assert_eq!(windows[0].detail.as_deref(), Some("Kimi 0% · Code 120%"));
    }

    #[test]
    fn a_two_entry_limits_array_is_split_by_duration() {
        let body: Value = serde_json::from_str(
            r#"{"limits":[{"detail":{"percent":10},"window":{"duration":10080,"timeUnit":"TIME_UNIT_MINUTE"}},{"detail":{"percent":20},"window":{"duration":300,"timeUnit":"TIME_UNIT_MINUTE"}}]}"#,
        )
        .expect("json");
        let windows = parse_usage(&body);
        assert_eq!(windows.len(), 2);
        assert_eq!(windows[0].kind, WindowKind::Session);
        assert_eq!(windows[0].used_percent, Some(20.0));
        assert_eq!(windows[1].kind, WindowKind::Weekly);
        assert_eq!(windows[1].used_percent, Some(10.0));
    }

    #[test]
    fn the_web_gateway_reads_the_coding_scope() {
        let body: Value = serde_json::from_str(
            r#"{"data":{"usages":[{"scope":"FEATURE_OTHER","detail":{"used":99,"limit":100}},{"scope":"FEATURE_CODING","detail":{"used":40,"limit":100},"limits":[{"detail":{"percent":5},"window":{"duration":300,"timeUnit":"TIME_UNIT_MINUTE"}}]}]}}"#,
        )
        .expect("json");
        let windows = parse_web_usage(&body);
        assert_eq!(windows.len(), 2);
        assert_eq!(windows[0].used_percent, Some(40.0));
    }

    #[test]
    fn the_web_gateway_without_the_coding_scope_reads_nothing() {
        let body: Value =
            serde_json::from_str(r#"{"data":{"usages":[{"scope":"OTHER"}]}}"#).expect("json");
        assert!(parse_web_usage(&body).is_empty());
    }

    #[test]
    fn the_web_token_normalizer_accepts_the_documented_forms() {
        assert_eq!(web_token(WEB).as_deref(), Some(WEB));
        assert_eq!(web_token(&format!("Bearer {WEB}")).as_deref(), Some(WEB));
        assert_eq!(
            web_token(&format!("Authorization: Bearer {WEB}")).as_deref(),
            Some(WEB)
        );
        assert_eq!(
            web_token(&format!("kimi-auth={WEB}; other=1")).as_deref(),
            Some(WEB)
        );
        assert_eq!(web_token("curl https://x").as_deref(), None);
        assert_eq!(web_token("a;b"), None);
        assert_eq!(web_token("   ").as_deref(), None);
    }

    #[test]
    fn a_code_only_probe_uses_the_api_lane() {
        let context = harness(vec![(200, CODE.to_owned())]);
        let attempts = KIMI.probe_accounts(&context.context());
        let row = &attempts[0].provider;
        assert_eq!(row.status, LimitStatus::Ok);
        assert_eq!(row.source, LimitSource::Api);
        assert_eq!(row.windows.len(), 2);
        assert_eq!(context.transport.recorded_requests().len(), 1);
    }

    #[test]
    fn a_web_token_fills_only_a_cadence_the_api_lacks() {
        let context = Harness::new(
            &[
                ("providers/kimi/apiKey", KEY),
                ("providers/kimi/webAccessToken", WEB),
            ],
            vec![
                (
                    200,
                    r#"{"usage":{"name":"Weekly","used":30,"limit":100},"limits":[{"detail":{"percent":40},"window":{"duration":300,"timeUnit":"TIME_UNIT_MINUTE"}}]}"#.to_owned(),
                ),
                (
                    200,
                    r#"{"data":{"usages":[{"scope":"FEATURE_CODING","detail":{"used":90,"limit":100}}]}}"#.to_owned(),
                ),
            ],
        );
        let attempts = KIMI.probe_accounts(&context.context());
        let row = &attempts[0].provider;
        // The Code API answered both cadences, so nothing the Web lane reports
        // replaces them: only a cadence the API lacks can be filled.
        assert_eq!(row.windows.len(), 2);
        assert!(
            row.windows
                .iter()
                .all(|window| window.used_percent != Some(90.0))
        );
        assert_eq!(row.windows[0].used_percent, Some(40.0));
        assert_eq!(row.windows[1].used_percent, Some(30.0));
    }

    #[test]
    fn the_identity_is_the_configured_key_not_the_answering_lane() {
        let context = Harness::new(
            &[
                ("providers/kimi/apiKey", KEY),
                ("providers/kimi/webAccessToken", WEB),
            ],
            vec![
                (401, "{}".to_owned()),
                (
                    200,
                    r#"{"data":{"usages":[{"scope":"FEATURE_CODING","detail":{"used":10,"limit":100}}]}}"#.to_owned(),
                ),
            ],
        );
        let attempts = KIMI.probe_accounts(&context.context());
        let row = &attempts[0].provider;
        assert_eq!(row.status, LimitStatus::Ok);
        assert_eq!(row.account_key, hash_key(&["kimi", KEY]));
        assert_eq!(row.source, LimitSource::Web);
    }

    #[test]
    fn a_missing_credential_makes_no_request() {
        let context = Harness::new(&[], vec![(200, CODE.to_owned())]);
        let attempts = KIMI.probe_accounts(&context.context());
        assert_eq!(attempts[0].provider.status, LimitStatus::NotConfigured);
        assert!(context.transport.recorded_requests().is_empty());
    }

    #[test]
    fn a_rejected_key_with_no_web_credential_is_unauthorized() {
        let context = harness(vec![(401, "{}".to_owned())]);
        let attempts = KIMI.probe_accounts(&context.context());
        assert_eq!(attempts[0].provider.status, LimitStatus::Unauthorized);
    }

    #[test]
    fn no_row_or_debug_output_carries_a_credential() {
        let context = harness(vec![(200, CODE.to_owned())]);
        let attempts = KIMI.probe_accounts(&context.context());
        assert!(
            !serde_json::to_string(&attempts[0].provider)
                .expect("json")
                .contains(KEY)
        );
        assert!(!format!("{:?}", attempts[0]).contains(KEY));
    }

    #[test]
    fn the_lane_and_endpoint_agree() {
        assert_eq!(KIMI.endpoint().provider, "kimi");
        assert_eq!(
            KIMI.credential_lane().credential_id("kimi"),
            KIMI.endpoint().credential_id()
        );
    }
}
