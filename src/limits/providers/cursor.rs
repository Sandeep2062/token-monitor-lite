//! Cursor quota provider.
//!
//! Ports `fetchCursorLimits` (`providers/cursor/limits.js`) and the request
//! plan in `providers/cursor/probe.js`. One configured session cookie probes
//! `cursor.com`'s dashboard:
//!
//! 1. `GET /api/usage-summary` — the authoritative billing numbers, and the
//!    only request whose failure fails the row.
//! 2. `GET /api/auth/me` — the account email and user id. Best effort: an
//!    unusable answer leaves the identity to the cookie hash.
//! 3. `GET /api/usage?user=<sub>` — the legacy request-count quota, read only
//!    when the account id is known.
//! 4. `GET /api/dashboard/get-sand-usage-status` and
//!    `GET /api/dashboard/get-plan-info` — the plan shape. Best effort.
//! 5. For a unified (`isMerged`) plan only: `GET /api/dashboard/get-user-prepaid-billing`
//!    and the Connect RPC `GetCurrentPeriodUsage`.
//!
//! The plan shape decides which windows exist. A **unified** plan (the X
//! Subscription) has one included pool shared with Grok, so its prepaid balance
//! and the separate Grok Bot allowance are the only extra windows. A **legacy**
//! plan reports whichever of three shapes its summary carries: request counts,
//! two model pools, or one overall dollar pool. A **failed** plan lookup is
//! `unknown`, which is not proto3's omitted `false`: an unknown plan still
//! publishes the windows it did read, and its untrusted seat labels are
//! invalidated in last-good retention.
//!
//! Only one account exists here: the reference's managed desktop accounts are
//! the app's own sign-in store, which is a credential file (spec §2.1.3).

use serde_json::Value;

use super::{
    CredentialLane, LimitProvider, ProbeContext, ProviderFixture, ProviderMeta, hash_key,
    number_or_null, percent_round3, secret_text,
};
use crate::limits::provider::{LimitSource, LimitsProvider};
use crate::limits::status::LimitStatus;
use crate::limits::store::Attempt;
use crate::limits::transport::{HttpRequest, ProbeEndpoint, ProbeResponse, TransportFailure};
use crate::limits::window::{Window, WindowKind, WindowMetric};

const SUMMARY_URL: &str = "https://cursor.com/api/usage-summary";
const AUTH_ME_URL: &str = "https://cursor.com/api/auth/me";
const REQUEST_USAGE_URL: &str = "https://cursor.com/api/usage";
const SAND_URL: &str = "https://cursor.com/api/dashboard/get-sand-usage-status";
const PLAN_INFO_URL: &str = "https://cursor.com/api/dashboard/get-plan-info";
const PREPAID_URL: &str = "https://cursor.com/api/dashboard/get-user-prepaid-billing";
const PERIOD_USAGE_URL: &str =
    "https://api2.cursor.sh/aiserver.v1.DashboardService/GetCurrentPeriodUsage";

const CURSOR_ENDPOINT: ProbeEndpoint = ProbeEndpoint {
    provider: "cursor",
    url: SUMMARY_URL,
    credential: "providers/cursor/cookie",
};

const BROWSER_USER_AGENT: &str = "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/143.0.0.0 Safari/537.36";

const FIXTURES: &[ProviderFixture] = &[
    ProviderFixture {
        name: "success",
        status: 200,
        body: r#"{"billingCycleEnd":"2026-12-01T00:00:00Z","membershipType":"pro","individualUsage":{"overall":{"used":1500,"limit":20000,"remaining":18500},"onDemand":{"used":0,"limit":5000,"remaining":5000}}}"#,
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
pub struct CursorProvider;

pub static CURSOR: CursorProvider = CursorProvider;

/// The plan shapes, in the reference's own terms.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PlanShape {
    Unified,
    Legacy,
    /// A failed lookup is not proto3's omitted `false` flag.
    Unknown,
}

/// The labels a `Legacy` plan may publish; an `Unknown` plan's are untrusted.
const LEGACY_LABELS: [&str; 4] = ["Requests", "Cursor Models", "Other Models", "Overall"];

/// A trimmed string field, or `""`.
fn text(value: &Value, name: &str) -> String {
    value[name].as_str().unwrap_or("").trim().to_owned()
}

/// Whether a summary field holds any finite number, as the reference decides.
fn has_number(value: &Value, names: &[&str]) -> bool {
    value.is_object()
        && names
            .iter()
            .any(|name| number_or_null(&value[*name]).is_some())
}

fn finite(value: &Value, name: &str) -> Option<f64> {
    number_or_null(&value[name]).filter(|found| found.is_finite())
}

fn percent_from_used_limit(used: Option<f64>, limit: Option<f64>) -> Option<f64> {
    match (used, limit) {
        (Some(used), Some(limit)) if limit > 0.0 && used.is_finite() && limit.is_finite() => {
            Some(percent_round3((used / limit) * 100.0))
        }
        _ => None,
    }
}

/// Cursor reports money in cents; a whole cent is the smallest real unit.
fn cents_to_usd(value: f64) -> f64 {
    (value.round() / 100.0 * 1000.0).round() / 1000.0
}

/// The billing-cycle instant, used as the reset for every window Cursor reports.
fn reset_iso(summary: &Value) -> Option<String> {
    let raw = summary["billingCycleEnd"].as_str().map(str::to_owned)?;
    super::normalise_instant(&raw)
}

/// A membership label: `pro+`/`pro_plus`/`unified_ultra` are spelled the way
/// Cursor's own settings spells them.
fn membership_label(raw: &str) -> String {
    let trimmed = raw.trim().to_ascii_lowercase();
    if trimmed.is_empty() {
        return String::new();
    }
    match trimmed.as_str() {
        "pro+" | "pro_plus" => return "Pro+".to_owned(),
        "unified_ultra" => return "Ultra".to_owned(),
        _ => {}
    }
    trimmed
        .split(['_', '-'])
        .filter(|word| !word.is_empty())
        .map(|word| {
            let mut characters = word.chars();
            match characters.next() {
                Some(first) => first.to_uppercase().collect::<String>() + characters.as_str(),
                None => String::new(),
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// `parsePlanInfo`: only the fields the plan decision needs.
struct PlanInfo {
    merged: bool,
    plan_name: String,
    included_period: Option<String>,
    included_resets_at: Option<String>,
    billing_cycle_end: Option<String>,
}

fn parse_plan_info(body: &Value) -> PlanInfo {
    let info = &body["planInfo"];
    let period = match info["includedUsagePeriod"].as_str() {
        Some("INCLUDED_USAGE_PERIOD_WEEKLY") => Some("weekly".to_owned()),
        Some("INCLUDED_USAGE_PERIOD_MONTHLY") => Some("monthly".to_owned()),
        _ => None,
    };
    PlanInfo {
        merged: body["isMerged"].as_bool() == Some(true),
        plan_name: info["planName"].as_str().unwrap_or("").trim().to_owned(),
        included_period: period,
        included_resets_at: epoch_instant(&info["includedUsageResetsAt"]),
        billing_cycle_end: epoch_instant(&info["billingCycleEnd"]),
    }
}

/// A proto3 int64 field, which arrives as a decimal string, as an instant.
fn epoch_instant(value: &Value) -> Option<String> {
    let millis = match value {
        Value::Number(number) => number.as_f64().filter(|found| found.is_finite())?,
        Value::String(text) => {
            let trimmed = text.trim();
            if trimmed.is_empty()
                || !trimmed
                    .trim_start_matches('-')
                    .chars()
                    .all(|c| c.is_ascii_digit())
            {
                return None;
            }
            trimmed.parse::<f64>().ok()?
        }
        _ => return None,
    };
    if millis <= 0.0 {
        return None;
    }
    chrono::DateTime::from_timestamp_millis(millis as i64)
        .map(|instant| instant.to_rfc3339_opts(chrono::SecondsFormat::Millis, true))
}

/// `parseGrokBotUsage`: the sand status's shared pool.
struct GrokBot {
    used_percent: Option<f64>,
    resets_at: Option<String>,
    window_minutes: Option<u64>,
    has_non_zero_included_limit: bool,
    is_unified: bool,
}

fn parse_grok_bot(body: &Value) -> GrokBot {
    let period_start = body["currentPeriodStart"]
        .as_str()
        .and_then(super::normalise_instant);
    let resets_at = body["nextResetTimestampUtc"]
        .as_str()
        .and_then(super::normalise_instant);
    let window_minutes = match (
        period_start
            .as_deref()
            .and_then(crate::limits::window::parse_instant_ms),
        resets_at
            .as_deref()
            .and_then(crate::limits::window::parse_instant_ms),
    ) {
        (Some(start), Some(end)) if end > start => Some(((end - start) / 60_000).max(0) as u64),
        _ => None,
    };
    GrokBot {
        used_percent: finite(body, "usagePercent").map(percent_round3),
        resets_at,
        window_minutes,
        has_non_zero_included_limit: body["hasNonZeroIncludedLimit"].as_bool() == Some(true),
        is_unified: body["isUnified"].as_bool() == Some(true),
    }
}

/// The usage summary, narrowed to what the windows are built from.
struct Summary {
    plan_percent: Option<f64>,
    auto_percent: Option<f64>,
    api_percent: Option<f64>,
    plan_used_usd: f64,
    plan_limit_usd: f64,
    plan_remaining_usd: Option<f64>,
    on_demand_used_usd: f64,
    on_demand_limit_usd: Option<f64>,
    on_demand_remaining_usd: Option<f64>,
    team_on_demand_used_usd: f64,
    team_on_demand_limit_usd: Option<f64>,
    team_on_demand_remaining_usd: Option<f64>,
    team_pooled_used_usd: Option<f64>,
    team_pooled_limit_usd: Option<f64>,
    team_pooled_remaining_usd: Option<f64>,
    team_pooled_percent: Option<f64>,
    has_team_pooled_usage: bool,
    has_overall_usage: bool,
    membership_type: String,
    requests_used: Option<f64>,
    requests_limit: Option<f64>,
}

/// `parseUsageSummary`, including the fallbacks that fill an empty `plan` block
/// from the legacy overall/team pools.
fn parse_summary(summary: &Value, request_usage: Option<&Value>, unified: bool) -> Summary {
    let individual = &summary["individualUsage"];
    let plan = &individual["plan"];
    let on_demand = &individual["onDemand"];
    let overall = &individual["overall"];
    let team = &summary["teamUsage"];
    let team_on_demand = &team["onDemand"];
    let team_pooled = &team["pooled"];

    let plan_used_raw = number_or_null(&plan["used"]).unwrap_or(0.0);
    let plan_limit_raw = number_or_null(&plan["limit"]).unwrap_or(0.0);
    let overall_used = number_or_null(&overall["used"]);
    let overall_limit = number_or_null(&overall["limit"]);
    let overall_remaining = number_or_null(&overall["remaining"]);
    let team_pooled_used = number_or_null(&team_pooled["used"]);
    let team_pooled_limit = number_or_null(&team_pooled["limit"]);
    let team_pooled_remaining = number_or_null(&team_pooled["remaining"]);

    let mut plan_percent = finite(plan, "totalPercentUsed").map(percent_round3);
    if plan_percent.is_none() {
        if plan_limit_raw > 0.0 {
            plan_percent =
                percent_from_used_limit(number_or_null(&plan["used"]), Some(plan_limit_raw));
        } else if !unified && team_pooled_limit.is_some_and(|limit| limit > 0.0) {
            // Legacy aggregate pools do not establish a unified seat's included usage.
        } else if !unified && overall_limit.is_some_and(|limit| limit > 0.0) {
            plan_percent = percent_from_used_limit(overall_used, overall_limit);
        } else if !unified && team_pooled_limit.is_some_and(|limit| limit > 0.0) {
            plan_percent = percent_from_used_limit(team_pooled_used, team_pooled_limit);
        }
    }

    let mut resolved_used = plan_used_raw;
    let mut resolved_limit = plan_limit_raw;
    let mut resolved_remaining = if plan.get("remaining").is_some() {
        number_or_null(&plan["remaining"])
    } else {
        None
    };
    if resolved_limit <= 0.0 && resolved_used <= 0.0 {
        if let (Some(used), Some(limit)) = (overall_used, overall_limit) {
            resolved_used = used;
            resolved_limit = limit;
            resolved_remaining = overall_remaining;
        } else if let (Some(used), Some(limit)) = (team_pooled_used, team_pooled_limit) {
            resolved_used = used;
            resolved_limit = limit;
            resolved_remaining = team_pooled_remaining;
        }
    }

    let (requests_used, requests_limit) = match request_usage {
        Some(usage) => {
            let gpt4 = if usage["gpt-4"].is_object() {
                &usage["gpt-4"]
            } else {
                &usage["gpt4"]
            };
            (
                number_or_null(&gpt4["numRequestsTotal"])
                    .or_else(|| number_or_null(&gpt4["numRequests"])),
                number_or_null(&gpt4["maxRequestUsage"]),
            )
        }
        None => (None, None),
    };

    Summary {
        plan_percent,
        auto_percent: finite(plan, "autoPercentUsed").map(percent_round3),
        api_percent: finite(plan, "apiPercentUsed").map(percent_round3),
        plan_used_usd: cents_to_usd(resolved_used),
        plan_limit_usd: cents_to_usd(resolved_limit),
        plan_remaining_usd: resolved_remaining.map(cents_to_usd),
        on_demand_used_usd: cents_to_usd(number_or_null(&on_demand["used"]).unwrap_or(0.0)),
        on_demand_limit_usd: number_or_null(&on_demand["limit"]).map(cents_to_usd),
        on_demand_remaining_usd: number_or_null(&on_demand["remaining"]).map(cents_to_usd),
        team_on_demand_used_usd: number_or_null(&team_on_demand["used"])
            .map(cents_to_usd)
            .unwrap_or(0.0),
        team_on_demand_limit_usd: number_or_null(&team_on_demand["limit"]).map(cents_to_usd),
        team_on_demand_remaining_usd: number_or_null(&team_on_demand["remaining"])
            .map(cents_to_usd),
        team_pooled_used_usd: team_pooled_used.map(cents_to_usd),
        team_pooled_limit_usd: team_pooled_limit.map(cents_to_usd),
        team_pooled_remaining_usd: team_pooled_remaining.map(cents_to_usd),
        team_pooled_percent: percent_from_used_limit(team_pooled_used, team_pooled_limit),
        has_team_pooled_usage: has_number(team_pooled, &["used", "limit", "remaining"]),
        has_overall_usage: has_number(overall, &["used", "limit", "remaining"]),
        membership_type: text(summary, "membershipType"),
        requests_used,
        requests_limit,
    }
}

/// One billing window with Cursor's own label and reset.
fn billing_window(
    summary: &Summary,
    label: &str,
    resets_at: Option<&str>,
    used_percent: Option<f64>,
) -> Window {
    let mut window = Window::new(WindowKind::Billing);
    window.label = Some(label.to_owned());
    window.used_percent = used_percent;
    window.resets_at = resets_at.map(str::to_owned);
    window.reset_description = if summary.membership_type.is_empty() {
        None
    } else {
        Some(format!("Cursor {}", summary.membership_type))
    };
    window
}

/// The windows a summary, its plan shape and its optional extras produce.
fn build_windows(
    summary: &Summary,
    shape: PlanShape,
    plan: Option<&PlanInfo>,
    grok_bot: Option<&GrokBot>,
    prepaid_usd: Option<f64>,
    period_percent: Option<f64>,
    resets_at: Option<&str>,
) -> Vec<Window> {
    let mut windows = Vec::new();
    let unified = shape == PlanShape::Unified;
    let legacy = shape == PlanShape::Legacy;

    if unified {
        // The unified pool defaults to weekly; only an explicit monthly period
        // may use the billing reset, and a missing weekly reset stays unknown.
        if let Some(percent) = summary.plan_percent {
            let weekly = plan
                .and_then(|plan| plan.included_period.as_deref())
                .map(|period| period != "monthly")
                .unwrap_or(true);
            // An explicitly monthly plan reports its included percent from the
            // Connect RPC; the summary's monthly bucket cannot establish a
            // weekly seat allowance. `period_percent` is that read.
            let percent = if weekly {
                percent
            } else {
                period_percent.unwrap_or(percent)
            };
            let mut window = Window::new(if weekly {
                WindowKind::Weekly
            } else {
                WindowKind::Billing
            });
            window.label = Some("Included usage".to_owned());
            window.used_percent = Some(percent);
            window.resets_at = if weekly {
                plan.and_then(|plan| plan.included_resets_at.clone())
            } else {
                plan.and_then(|plan| plan.billing_cycle_end.clone())
                    .or_else(|| resets_at.map(str::to_owned))
            };
            window.window_minutes = weekly.then_some(7 * 24 * 60);
            window.reset_description = Some(String::new());
            window.show_meter = true;
            windows.push(window);
        }
    } else if legacy {
        let has_request_usage = summary
            .requests_used
            .zip(summary.requests_limit)
            .is_some_and(|(_, limit)| limit > 0.0);
        if has_request_usage {
            let used = summary.requests_used.unwrap_or(0.0);
            let limit = summary.requests_limit.unwrap_or(0.0);
            let mut window = billing_window(
                summary,
                "Requests",
                resets_at,
                percent_from_used_limit(Some(used), Some(limit)),
            );
            window.used = Some(used);
            window.limit = Some(limit);
            window.remaining = Some((limit - used).max(0.0));
            windows.push(window);
        } else if summary.auto_percent.is_some() || summary.api_percent.is_some() {
            if let Some(percent) = summary.auto_percent {
                windows.push(billing_window(
                    summary,
                    "Cursor Models",
                    resets_at,
                    Some(percent),
                ));
            }
            if let Some(percent) = summary.api_percent {
                windows.push(billing_window(
                    summary,
                    "Other Models",
                    resets_at,
                    Some(percent),
                ));
            }
        } else if summary.has_overall_usage
            && let Some(percent) = summary.plan_percent
        {
            let mut window = billing_window(summary, "Overall", resets_at, Some(percent));
            window.used = Some(summary.plan_used_usd);
            window.limit = Some(summary.plan_limit_usd);
            window.remaining = summary.plan_remaining_usd;
            windows.push(window);
        }
    }

    // The Grok Bot allowance is a separate pool on a legacy plan. On a unified
    // plan it is the same pool, so counting it again would double the meter.
    if !unified
        && let Some(grok_bot) = grok_bot.filter(|bot| bot.has_non_zero_included_limit)
        && let Some(percent) = grok_bot.used_percent
    {
        let mut window = Window::new(WindowKind::Weekly);
        window.label = Some("Grok Bot".to_owned());
        window.used_percent = Some(percent);
        window.resets_at = grok_bot.resets_at.clone();
        window.window_minutes = grok_bot.window_minutes;
        window.reset_description = Some(String::new());
        window.show_meter = true;
        windows.push(window);
    }

    if summary.has_team_pooled_usage
        || summary.team_pooled_limit_usd.is_some()
        || summary.team_pooled_used_usd.is_some_and(|used| used > 0.0)
    {
        let remaining = summary.team_pooled_remaining_usd.or_else(|| {
            summary
                .team_pooled_limit_usd
                .map(|limit| (limit - summary.team_pooled_used_usd.unwrap_or(0.0)).max(0.0))
        });
        let mut window =
            billing_window(summary, "Team pool", resets_at, summary.team_pooled_percent);
        window.used = summary.team_pooled_used_usd;
        window.limit = summary.team_pooled_limit_usd;
        window.remaining = remaining;
        window.reset_description = Some("Shared team usage pool.".to_owned());
        windows.push(window);
    }

    if unified && let Some(available) = prepaid_usd.filter(|available| *available > 0.0) {
        let mut window = Window::new(WindowKind::Billing);
        window.label = Some("Prepaid balance".to_owned());
        window.metric = Some(WindowMetric::Credits);
        window.currency = Some("USD".to_owned());
        window.remaining = Some(available);
        window.reset_description = Some(String::new());
        window.show_meter = false;
        windows.push(window);
    }

    if !unified && let Some(window) = on_demand_window(summary, resets_at) {
        windows.push(window);
    }

    windows
}

/// `cursorOnDemandWindow`: the personal pool wins over the team's.
fn on_demand_window(summary: &Summary, resets_at: Option<&str>) -> Option<Window> {
    let personal_used = summary.on_demand_used_usd;
    let personal_limit = summary.on_demand_limit_usd;
    let team_used = summary.team_on_demand_used_usd;
    let team_limit = summary.team_on_demand_limit_usd;

    let (used, limit, remaining) = if personal_limit.is_some_and(|limit| limit > 0.0) {
        (
            personal_used,
            personal_limit,
            summary.on_demand_remaining_usd,
        )
    } else if team_limit.is_some_and(|limit| limit > 0.0) {
        (team_used, team_limit, summary.team_on_demand_remaining_usd)
    } else if personal_used > 0.0 {
        (personal_used, None, None)
    } else if team_used > 0.0 {
        (team_used, None, None)
    } else {
        return None;
    };

    let remaining = match (limit, remaining) {
        (Some(limit), None) => Some((limit - used).max(0.0)),
        (_, remaining) => remaining,
    };
    let mut window = Window::new(WindowKind::Billing);
    window.label = Some("On-demand spend".to_owned());
    window.metric = Some(WindowMetric::Spend);
    window.currency = Some("USD".to_owned());
    window.used_percent = percent_from_used_limit(Some(used), limit);
    window.used = Some(used);
    window.limit = limit;
    window.remaining = remaining;
    window.resets_at = resets_at.map(str::to_owned);
    window.reset_description = Some(String::new());
    window.show_meter = false;
    Some(window)
}

/// One dashboard request, JSON body.
fn cursor_get(ctx: &ProbeContext<'_>, url: &str, cookie: &str) -> Result<Value, TransportFailure> {
    cursor_request(ctx, url, cookie, "GET", None, None)
}

/// One dashboard request. `bearer` switches from the cookie to a bearer token.
fn cursor_request(
    ctx: &ProbeContext<'_>,
    url: &str,
    cookie: &str,
    method: &str,
    body: Option<&str>,
    bearer: Option<&str>,
) -> Result<Value, TransportFailure> {
    let mut request = match method {
        "POST" => HttpRequest::post("cursor", url, body.unwrap_or("")),
        _ => HttpRequest::get("cursor", url),
    };
    request = request
        .with_header("accept", "*/*")
        .with_header("accept-language", "en-US,en;q=0.9")
        .with_header("referer", "https://cursor.com/dashboard")
        .with_header("user-agent", BROWSER_USER_AGENT);
    request = match bearer {
        Some(token) => request.with_header("authorization", format!("Bearer {token}")),
        None => request.with_header("cookie", format!("WorkosCursorSessionToken={cookie}")),
    };
    if method == "POST" {
        request = request
            .with_header("content-type", "application/json")
            .with_header("origin", "https://cursor.com");
    }
    let response: ProbeResponse = ctx.transport.request(&request, ctx.deadline.deadline())?;
    if !response.is_success() {
        // The reference distinguishes only "rejected" from "unavailable", and a
        // rejected credential is what the caller reports.
        return Err(if response.status == 401 || response.status == 403 {
            TransportFailure::Cancelled
        } else {
            TransportFailure::Unreachable
        });
    }
    serde_json::from_str(&response.body).map_err(|_| TransportFailure::Unreachable)
}

/// A dashboard POST that answers an empty body.
fn cursor_post(ctx: &ProbeContext<'_>, url: &str, cookie: &str) -> Result<Value, TransportFailure> {
    cursor_request(ctx, url, cookie, "POST", Some("{}"), None)
}

/// Whether a bearer token can be recovered from the session cookie.
///
/// The stored value is `user::token`; only the JWT half authenticates the
/// Connect RPC.
fn session_access_token(cookie: &str) -> Option<String> {
    let decoded = percent_decode(cookie)?;
    let (_, access) = decoded.split_once("::")?;
    let access = access.trim();
    (access.split('.').count() == 3).then(|| access.to_owned())
}

/// Decode `%XX` escapes; anything malformed makes the value unusable.
fn percent_decode(value: &str) -> Option<String> {
    let bytes = value.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' {
            let hex = value.get(index + 1..index + 3)?;
            let byte = u8::from_str_radix(hex, 16).ok()?;
            out.push(byte);
            index += 3;
        } else {
            out.push(bytes[index]);
            index += 1;
        }
    }
    String::from_utf8(out).ok()
}

/// The cursor probe: one summary, then the best-effort extras.
fn cursor_row(ctx: &ProbeContext<'_>, cookie: &str) -> Attempt {
    let account_key = hash_key(&["cursor", cookie]);
    let mut row = LimitsProvider::new("cursor", LimitStatus::Unavailable, LimitSource::Web);
    row.account_key = account_key;
    row.updated_at = Some(ctx.updated_at_iso());

    let summary_body = match cursor_get(ctx, SUMMARY_URL, cookie) {
        Ok(body) => body,
        Err(TransportFailure::Cancelled) => {
            row.status = LimitStatus::Unauthorized;
            return Attempt::new(ctx.meta.apply(row));
        }
        Err(_) => {
            row.status = LimitStatus::Unavailable;
            return Attempt::new(ctx.meta.apply(row));
        }
    };

    // Identity and the legacy request quota. Both are best effort.
    let mut account_email = String::new();
    let mut account_id = String::new();
    let mut request_usage: Option<Value> = None;
    if !ctx.is_cancelled()
        && let Ok(me) = cursor_get(ctx, AUTH_ME_URL, cookie)
    {
        account_email = text(&me, "email");
        account_id = text(&me, "sub");
    }
    if !account_id.is_empty() && !ctx.is_cancelled() {
        let url = format!(
            "{REQUEST_USAGE_URL}?user={}",
            encode_query_value(&account_id)
        );
        if let Ok(usage) = cursor_get(ctx, &url, cookie) {
            request_usage = Some(usage);
        }
    }

    // The plan shape. A failed lookup is `unknown`, not `legacy`.
    let plan_body = if ctx.is_cancelled() {
        None
    } else {
        cursor_post(ctx, PLAN_INFO_URL, cookie).ok()
    };
    let sand_body = if ctx.is_cancelled() {
        None
    } else {
        cursor_post(ctx, SAND_URL, cookie).ok()
    };
    let plan = plan_body.as_ref().map(parse_plan_info);
    let grok_bot = sand_body.as_ref().map(parse_grok_bot);
    let shape = match &plan {
        Some(plan) if plan.merged => PlanShape::Unified,
        Some(_) => PlanShape::Legacy,
        None => match &grok_bot {
            Some(bot) if bot.is_unified => PlanShape::Unified,
            Some(_) => PlanShape::Legacy,
            None => PlanShape::Unknown,
        },
    };
    let unified = shape == PlanShape::Unified;

    let mut summary = parse_summary(&summary_body, request_usage.as_ref(), unified);
    if unified {
        let sand_percent = grok_bot
            .as_ref()
            .filter(|bot| bot.is_unified)
            .and_then(|bot| bot.used_percent);
        let summary_fallback = plan
            .as_ref()
            .filter(|plan| plan.included_period.as_deref() == Some("monthly"))
            .and(summary.plan_percent);
        summary.plan_percent = summary_fallback.or(sand_percent).or(summary.plan_percent);
    }

    // The two unified-only reads: the prepaid balance and the Connect-RPC
    // current-period percentage.
    let mut prepaid_usd = None;
    let mut period_percent = None;
    if unified {
        if !ctx.is_cancelled()
            && let Ok(body) = cursor_post(ctx, PREPAID_URL, cookie)
        {
            // A missing field means zero, but an explicit null is the API
            // saying it has no figure, which stays unknown.
            let cents = match body.get("availableCents") {
                None => Some(0.0),
                Some(Value::Null) => None,
                Some(other) => number_or_null(other),
            };
            if let Some(cents) = cents {
                prepaid_usd = Some((cents.max(0.0) / 100.0 * 1000.0).round() / 1000.0);
            }
        }
        if !ctx.is_cancelled()
            && let Some(access) = session_access_token(cookie)
            && let Ok(body) = cursor_request(
                ctx,
                PERIOD_USAGE_URL,
                cookie,
                "POST",
                Some("{}"),
                Some(&access),
            )
        {
            period_percent = finite(&body["planUsage"], "totalPercentUsed")
                .map(|percent| percent.clamp(0.0, 100.0));
        }
    }

    let resets_at = reset_iso(&summary_body);
    let windows = build_windows(
        &summary,
        shape,
        plan.as_ref(),
        grok_bot.as_ref(),
        prepaid_usd,
        period_percent,
        resets_at.as_deref(),
    );

    row.account_email = account_email;
    row.account_label = if summary.membership_type.is_empty() {
        String::new()
    } else {
        membership_label(&summary.membership_type)
    };
    row.plan_label = plan
        .as_ref()
        .map(|plan| plan.plan_name.clone())
        .filter(|name| !name.is_empty())
        .or_else(|| {
            let label = membership_label(&summary.membership_type);
            (!label.is_empty()).then_some(label)
        })
        .unwrap_or_default();
    row.status = if shape == PlanShape::Unknown && windows.is_empty() {
        LimitStatus::Unavailable
    } else {
        LimitStatus::Ok
    };
    row.windows = windows;
    // The untrusted legacy labels an `unknown` plan must not keep showing.
    let invalidated = if shape == PlanShape::Unknown {
        LEGACY_LABELS
            .iter()
            .map(|label| (*label).to_owned())
            .collect()
    } else {
        Vec::new()
    };
    let attempt = Attempt::new(ctx.meta.apply(row));
    if invalidated.is_empty() {
        attempt
    } else {
        attempt.invalidating(invalidated)
    }
}

impl LimitProvider for CursorProvider {
    fn id(&self) -> &'static str {
        "cursor"
    }

    fn credential_lane(&self) -> CredentialLane {
        CredentialLane::fixed("web", LimitSource::Web, "providers/cursor/cookie")
    }

    fn endpoint(&self) -> ProbeEndpoint {
        CURSOR_ENDPOINT
    }

    fn normalize(&self, payload: &Value, meta: &ProviderMeta) -> Option<Attempt> {
        let summary = parse_summary(payload, None, false);
        let resets_at = reset_iso(payload);
        // A fixture carries no plan info, so the summary's own shape decides.
        let shape = if summary.auto_percent.is_some()
            || summary.api_percent.is_some()
            || summary.has_overall_usage
            || summary.requests_limit.is_some()
        {
            PlanShape::Legacy
        } else {
            PlanShape::Unknown
        };
        let windows = build_windows(
            &summary,
            shape,
            None,
            None,
            None,
            None,
            resets_at.as_deref(),
        );
        if windows.is_empty() {
            return None;
        }
        let mut row = LimitsProvider::new("cursor", LimitStatus::Ok, LimitSource::Web);
        row.windows = windows;
        row.account_label = membership_label(&summary.membership_type);
        Some(Attempt::new(meta.apply(row)))
    }

    fn fixtures(&self) -> &'static [ProviderFixture] {
        FIXTURES
    }

    fn probe_accounts(&self, ctx: &ProbeContext<'_>) -> Vec<Attempt> {
        let lane = self.credential_lane();
        let ids = vec![lane.credential_id(self.id())];
        let attempt = super::probe_with_credentials(ctx, self.id(), lane, &ids, |secrets| {
            let Some(cookie) = secret_text(secrets.first().copied().flatten()) else {
                return super::failure(
                    self.id(),
                    LimitStatus::NotConfigured,
                    lane.source,
                    ctx.meta,
                );
            };
            cursor_row(ctx, &cookie)
        });
        vec![attempt]
    }
}

/// Percent-encode one query value.
fn encode_query_value(value: &str) -> String {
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::limits::providers::testkit::Harness;

    const COOKIE: &str = "user-1::eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiJ1c2VyLTEifQ.c2ln";

    fn harness(responses: Vec<(u16, String)>) -> Harness {
        Harness::new(&[("providers/cursor/cookie", COOKIE)], responses)
    }

    fn summary(body: &str) -> Value {
        serde_json::from_str(body).expect("json")
    }

    #[test]
    fn a_legacy_overall_pool_becomes_one_window() {
        // The `Overall` branch is gated on an `overall` block in the reference,
        // not merely on a percentage inside `plan`.
        let body = summary(
            r#"{"billingCycleEnd":"2026-12-01T00:00:00Z","individualUsage":{"overall":{"used":1500,"limit":20000,"remaining":18500}}}"#,
        );
        let parsed = parse_summary(&body, None, false);
        let windows = build_windows(
            &parsed,
            PlanShape::Legacy,
            None,
            None,
            None,
            None,
            reset_iso(&body).as_deref(),
        );
        assert_eq!(windows.len(), 1);
        assert_eq!(windows[0].label.as_deref(), Some("Overall"));
        assert_eq!(windows[0].used_percent, Some(7.5));
        assert_eq!(windows[0].used, Some(15.0));
        assert_eq!(windows[0].limit, Some(200.0));
        assert_eq!(
            windows[0].resets_at.as_deref(),
            Some("2026-12-01T00:00:00Z")
        );
    }

    #[test]
    fn a_legacy_request_quota_wins_over_the_model_pools() {
        let body =
            summary(r#"{"individualUsage":{"plan":{"autoPercentUsed":10,"apiPercentUsed":20}}}"#);
        let parsed = parse_summary(
            &body,
            Some(&summary(
                r#"{"gpt-4":{"numRequestsTotal":250,"maxRequestUsage":500}}"#,
            )),
            false,
        );
        let windows = build_windows(&parsed, PlanShape::Legacy, None, None, None, None, None);
        assert_eq!(windows.len(), 1);
        assert_eq!(windows[0].label.as_deref(), Some("Requests"));
        assert_eq!(windows[0].used_percent, Some(50.0));
        assert_eq!(windows[0].used, Some(250.0));
        assert_eq!(windows[0].limit, Some(500.0));
        assert_eq!(windows[0].remaining, Some(250.0));
    }

    #[test]
    fn the_two_model_pools_are_separate_windows() {
        let body =
            summary(r#"{"individualUsage":{"plan":{"autoPercentUsed":10,"apiPercentUsed":20}}}"#);
        let parsed = parse_summary(&body, None, false);
        let windows = build_windows(&parsed, PlanShape::Legacy, None, None, None, None, None);
        assert_eq!(windows.len(), 2);
        assert_eq!(windows[0].label.as_deref(), Some("Cursor Models"));
        assert_eq!(windows[1].label.as_deref(), Some("Other Models"));
    }

    #[test]
    fn a_unified_plan_uses_the_weekly_included_pool() {
        let body = summary(r#"{"individualUsage":{"plan":{"totalPercentUsed":42.5}}}"#);
        let parsed = parse_summary(&body, None, true);
        let plan_body = summary(
            r#"{"isMerged":true,"planInfo":{"planName":"Pro+","includedUsagePeriod":"INCLUDED_USAGE_PERIOD_WEEKLY","includedUsageResetsAt":"1795200000000"}}"#,
        );
        let plan = parse_plan_info(&plan_body);
        let windows = build_windows(
            &parsed,
            PlanShape::Unified,
            Some(&plan),
            None,
            None,
            None,
            None,
        );
        assert_eq!(windows.len(), 1);
        assert_eq!(windows[0].kind, WindowKind::Weekly);
        assert_eq!(windows[0].label.as_deref(), Some("Included usage"));
        assert_eq!(windows[0].used_percent, Some(42.5));
        assert_eq!(windows[0].window_minutes, Some(10_080));
        assert_eq!(
            windows[0].resets_at.as_deref(),
            Some("2026-11-20T18:40:00.000Z")
        );
    }

    #[test]
    fn a_unified_plan_does_not_double_count_the_grok_pool() {
        let body = summary(r#"{"individualUsage":{"plan":{"totalPercentUsed":10}}}"#);
        let parsed = parse_summary(&body, None, true);
        let bot = parse_grok_bot(&summary(
            r#"{"usagePercent":40,"hasNonZeroIncludedLimit":true,"isUnified":true}"#,
        ));
        let windows = build_windows(
            &parsed,
            PlanShape::Unified,
            None,
            Some(&bot),
            None,
            None,
            None,
        );
        assert!(
            !windows
                .iter()
                .any(|window| window.label.as_deref() == Some("Grok Bot")),
            "a unified plan shares the pool with Grok"
        );
    }

    #[test]
    fn a_legacy_plan_publishes_the_grok_pool_separately() {
        let body = summary(r#"{"individualUsage":{"plan":{"totalPercentUsed":10}}}"#);
        let parsed = parse_summary(&body, None, false);
        let bot = parse_grok_bot(&summary(
            r#"{"usagePercent":40,"hasNonZeroIncludedLimit":true,"isUnified":false}"#,
        ));
        let windows = build_windows(
            &parsed,
            PlanShape::Legacy,
            None,
            Some(&bot),
            None,
            None,
            None,
        );
        let grok = windows
            .iter()
            .find(|window| window.label.as_deref() == Some("Grok Bot"))
            .expect("grok window");
        assert_eq!(grok.used_percent, Some(40.0));
    }

    #[test]
    fn a_zero_included_limit_grok_pool_is_not_published() {
        let body = summary(r#"{"individualUsage":{"plan":{"totalPercentUsed":10}}}"#);
        let parsed = parse_summary(&body, None, false);
        let bot = parse_grok_bot(&summary(r#"{"usagePercent":0,"isUnified":false}"#));
        let windows = build_windows(
            &parsed,
            PlanShape::Legacy,
            None,
            Some(&bot),
            None,
            None,
            None,
        );
        assert!(
            !windows
                .iter()
                .any(|window| window.label.as_deref() == Some("Grok Bot"))
        );
    }

    #[test]
    fn a_unified_plan_publishes_the_prepaid_balance_uncapped() {
        let body = summary(r#"{"individualUsage":{"plan":{"totalPercentUsed":1}}}"#);
        let parsed = parse_summary(&body, None, true);
        let windows = build_windows(
            &parsed,
            PlanShape::Unified,
            None,
            None,
            Some(12.5),
            None,
            None,
        );
        let prepaid = windows
            .iter()
            .find(|window| window.label.as_deref() == Some("Prepaid balance"))
            .expect("prepaid");
        assert_eq!(prepaid.metric, Some(WindowMetric::Credits));
        assert_eq!(prepaid.remaining, Some(12.5));
        assert!(!prepaid.show_meter);
    }

    #[test]
    fn a_zero_prepaid_balance_is_not_published() {
        let body = summary(r#"{"individualUsage":{"plan":{"totalPercentUsed":1}}}"#);
        let parsed = parse_summary(&body, None, true);
        let windows = build_windows(
            &parsed,
            PlanShape::Unified,
            None,
            None,
            Some(0.0),
            None,
            None,
        );
        assert!(
            !windows
                .iter()
                .any(|window| window.label.as_deref() == Some("Prepaid balance"))
        );
    }

    #[test]
    fn on_demand_spend_is_a_meterless_window() {
        let body = summary(
            r#"{"individualUsage":{"plan":{"totalPercentUsed":1},"onDemand":{"used":500,"limit":5000,"remaining":4500}}}"#,
        );
        let parsed = parse_summary(&body, None, false);
        let window = on_demand_window(&parsed, None).expect("on-demand");
        assert_eq!(window.metric, Some(WindowMetric::Spend));
        assert_eq!(window.used, Some(5.0));
        assert_eq!(window.limit, Some(50.0));
        assert_eq!(window.used_percent, Some(10.0));
        assert!(!window.show_meter);
    }

    #[test]
    fn no_on_demand_usage_publishes_no_window() {
        let body = summary(r#"{"individualUsage":{"plan":{"totalPercentUsed":1}}}"#);
        let parsed = parse_summary(&body, None, false);
        assert!(on_demand_window(&parsed, None).is_none());
    }

    #[test]
    fn the_membership_spellings_match_cursor_settings() {
        assert_eq!(membership_label("pro"), "Pro");
        assert_eq!(membership_label("pro_plus"), "Pro+");
        assert_eq!(membership_label("PRO+"), "Pro+");
        assert_eq!(membership_label("unified_ultra"), "Ultra");
        assert_eq!(membership_label(""), "");
    }

    #[test]
    fn the_team_pool_is_grandfathered_as_its_own_window() {
        let body = summary(
            r#"{"individualUsage":{"plan":{"totalPercentUsed":1}},"teamUsage":{"pooled":{"used":1000,"limit":5000}}}"#,
        );
        let parsed = parse_summary(&body, None, false);
        let windows = build_windows(&parsed, PlanShape::Legacy, None, None, None, None, None);
        let team = windows
            .iter()
            .find(|window| window.label.as_deref() == Some("Team pool"))
            .expect("team pool");
        assert_eq!(team.used, Some(10.0));
        assert_eq!(team.limit, Some(50.0));
        assert_eq!(team.used_percent, Some(20.0));
    }

    #[test]
    fn a_rejected_cookie_is_unauthorized() {
        let context = harness(vec![(401, "{}".to_owned())]);
        let attempts = CURSOR.probe_accounts(&context.context());
        let row = &attempts[0].provider;
        assert_eq!(row.status, LimitStatus::Unauthorized);
        assert_eq!(row.account_key, hash_key(&["cursor", COOKIE]));
        // A rejected credential ends the scan; nothing else is asked.
        assert_eq!(context.transport.recorded_requests().len(), 1);
    }

    #[test]
    fn a_missing_cookie_makes_no_request() {
        let context = Harness::new(&[], vec![(200, "{}".to_owned())]);
        let attempts = CURSOR.probe_accounts(&context.context());
        assert_eq!(attempts[0].provider.status, LimitStatus::NotConfigured);
        assert!(context.transport.recorded_requests().is_empty());
    }

    #[test]
    fn a_cancelled_probe_makes_no_request() {
        let context = harness(vec![(200, "{}".to_owned())]);
        context
            .cancel
            .store(true, std::sync::atomic::Ordering::SeqCst);
        let attempts = CURSOR.probe_accounts(&context.context());
        assert_eq!(attempts[0].provider.status, LimitStatus::Unavailable);
        assert!(context.transport.recorded_requests().is_empty());
    }

    #[test]
    fn an_unknown_plan_invalidates_the_untrusted_legacy_labels() {
        // The summary answers; the plan and sand lookups do not.
        let context = harness(vec![
            (
                200,
                r#"{"membershipType":"pro","individualUsage":{"overall":{"used":100,"limit":1000}}}"#
                    .to_owned(),
            ),
            (200, r#"{"email":"a@example.com","sub":"user-1"}"#.to_owned()),
            (200, r#"{"gpt-4":{"numRequestsTotal":1,"maxRequestUsage":10}}"#.to_owned()),
            (500, "{}".to_owned()),
            (500, "{}".to_owned()),
        ]);
        let attempts = CURSOR.probe_accounts(&context.context());
        let attempt = &attempts[0];
        // An `unknown` plan publishes no legacy window at all, so the row is
        // unavailable while its untrusted labels are retired from last-good.
        assert_eq!(attempt.provider.status, LimitStatus::Unavailable);
        assert!(attempt.provider.windows.is_empty());
        // `Attempt::invalidating` sorts, so the comparison is by set.
        let mut expected = vec![
            "Requests".to_owned(),
            "Cursor Models".to_owned(),
            "Other Models".to_owned(),
            "Overall".to_owned(),
        ];
        expected.sort();
        assert_eq!(attempt.invalidated_labels, expected);
    }

    #[test]
    fn a_known_plan_invalidates_nothing() {
        let context = harness(vec![
            (
                200,
                r#"{"individualUsage":{"plan":{"totalPercentUsed":5}}}"#.to_owned(),
            ),
            (200, "{}".to_owned()),
            (200, r#"{"isMerged":false}"#.to_owned()),
            (200, r#"{"isUnified":false}"#.to_owned()),
        ]);
        let attempts = CURSOR.probe_accounts(&context.context());
        assert!(attempts[0].invalidated_labels.is_empty());
    }

    #[test]
    fn the_session_access_token_is_the_jwt_half() {
        assert_eq!(
            session_access_token(COOKIE).as_deref(),
            Some("eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiJ1c2VyLTEifQ.c2ln")
        );
        assert_eq!(session_access_token("no-separator"), None);
        // Percent-encoded cookies decode before splitting.
        let encoded = COOKIE.replace(':', "%3A");
        assert_eq!(session_access_token(&encoded), session_access_token(COOKIE));
    }

    #[test]
    fn no_row_or_debug_output_carries_the_cookie() {
        let context = harness(vec![
            (
                200,
                r#"{"individualUsage":{"plan":{"totalPercentUsed":5}}}"#.to_owned(),
            ),
            (200, "{}".to_owned()),
            (200, r#"{"isMerged":false}"#.to_owned()),
            (200, r#"{"isUnified":false}"#.to_owned()),
        ]);
        let attempts = CURSOR.probe_accounts(&context.context());
        let rendered = serde_json::to_string(&attempts[0].provider).expect("json");
        assert!(!rendered.contains(COOKIE), "row leaked the cookie");
        assert!(!format!("{:?}", attempts[0]).contains(COOKIE));
    }

    #[test]
    fn the_lane_and_endpoint_agree() {
        assert_eq!(CURSOR.endpoint().provider, "cursor");
        assert_eq!(
            CURSOR.credential_lane().credential_id("cursor"),
            CURSOR.endpoint().credential_id()
        );
        assert_eq!(CURSOR.credential_lane().source, LimitSource::Web);
    }
}
