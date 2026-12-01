//! Command Code quota provider.
//!
//! Ports `fetchCommandcodeLimits` (`providers/commandcode/limits.js`): a pasted
//! better-auth session cookie reads the billing credits (a 5-hour cap, a weekly
//! cap, and the monthly grant) plus the subscription that names the plan.
//!
//! **Which cookies leave.** Command Code namespaces its session under
//! `commandcode_prod_`. Only `session_token` (the identity) and `session_data`
//! (a short-lived cache) are forwarded; the rest of the namespace — `dont_remember`,
//! two-factor, analytics — is a credential the billing API has no business
//! receiving. better-auth's own default names are deliberately **not** accepted:
//! any site built on better-auth produces a header indistinguishable from a real
//! session, and a bare header carries nothing that says where it came from.
//!
//! **The monthly denominator is not on the wire.** `/credits` reports what is
//! *left* of the monthly grant, never the plan's allowance, so the allowance has
//! to come from a plan catalogue and be corroborated before it becomes a meter.
//! A plan whose published 5-hour and weekly caps do not exactly match the ones
//! the account reports is not trusted: the window then ships the remaining money
//! with no meter, rather than a percentage from a guessed total.

use serde_json::Value;

use super::{
    CredentialLane, LimitProvider, ProbeContext, ProviderFixture, ProviderMeta, clean_secret,
    cookie_pairs, hash_key, instant_from_value, number_or_null, secret_text, status_for_http,
    transport_status,
};
use crate::limits::provider::{LimitSource, LimitsProvider};
use crate::limits::status::LimitStatus;
use crate::limits::store::Attempt;
use crate::limits::transport::{HttpRequest, ProbeEndpoint};
use crate::limits::window::{Window, WindowKind, WindowMetric};

const CREDITS_URL: &str = "https://api.commandcode.ai/internal/billing/credits";
const SUBSCRIPTIONS_URL: &str = "https://api.commandcode.ai/internal/billing/subscriptions";
const API_HOST: &str = "api.commandcode.ai";

const SESSION_NAMES: &[&str] = &[
    "__secure-commandcode_prod_.session_token",
    "__host-commandcode_prod_.session_token",
    "commandcode_prod_.session_token",
];
const FORWARDED_NAMES: &[&str] = &[
    "__secure-commandcode_prod_.session_token",
    "__host-commandcode_prod_.session_token",
    "commandcode_prod_.session_token",
    "__secure-commandcode_prod_.session_data",
    "__host-commandcode_prod_.session_data",
    "commandcode_prod_.session_data",
];
const COOKIE_HOSTS: &[&str] = &["commandcode.ai", "www.commandcode.ai", "api.commandcode.ai"];

const ENDPOINT: ProbeEndpoint = ProbeEndpoint {
    provider: "commandcode",
    url: CREDITS_URL,
    credential: "providers/commandcode/cookie",
};

const FIXTURES: &[ProviderFixture] = &[
    ProviderFixture {
        name: "success",
        status: 200,
        body: r#"{"credits":{"monthlyCredits":6.5,"purchasedCredits":4,"windowLimits":{"fiveHour":{"used":1,"cap":3,"resetAt":"2026-11-15T17:00:00Z"},"weekly":{"used":2,"cap":6,"resetAt":"2026-11-20T00:00:00Z"}}}}"#,
    },
    ProviderFixture {
        name: "subscription",
        status: 200,
        body: r#"{"success":true,"data":{"planId":"individual-go","userId":"u_1","status":"active","currentPeriodStart":"2026-11-01T00:00:00Z","currentPeriodEnd":"2026-12-01T00:00:00Z"}}"#,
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

/// One plan's published allowance and caps.
struct Plan {
    label: &'static str,
    monthly_credits_usd: f64,
    five_hour_cap_usd: f64,
    weekly_cap_usd: f64,
}

/// The published plans, from `commandcode.ai/docs/plans/*` as recorded upstream.
///
/// This is the one number the wire does not send, so it can go stale silently;
/// [`trusted_monthly_allowance`] is what stops it becoming a meter uncorroborated.
const PLANS: &[(&str, Plan)] = &[
    (
        "individual-go",
        Plan {
            label: "Go",
            monthly_credits_usd: 10.0,
            five_hour_cap_usd: 3.0,
            weekly_cap_usd: 6.0,
        },
    ),
    (
        "individual-goat",
        Plan {
            label: "GOAT",
            monthly_credits_usd: 70.0,
            five_hour_cap_usd: 14.0,
            weekly_cap_usd: 35.0,
        },
    ),
    (
        "individual-pro",
        Plan {
            label: "Pro",
            monthly_credits_usd: 80.0,
            five_hour_cap_usd: 16.0,
            weekly_cap_usd: 40.0,
        },
    ),
    (
        "individual-max",
        Plan {
            label: "Max 10x",
            monthly_credits_usd: 150.0,
            five_hour_cap_usd: 45.0,
            weekly_cap_usd: 90.0,
        },
    ),
    (
        "individual-ultra",
        Plan {
            label: "Max 20x",
            monthly_credits_usd: 300.0,
            five_hour_cap_usd: 90.0,
            weekly_cap_usd: 180.0,
        },
    ),
];

fn plan_for(id: &str) -> Option<&'static Plan> {
    let id = id.trim().to_ascii_lowercase();
    PLANS
        .iter()
        .find(|(key, _)| *key == id)
        .map(|(_, plan)| plan)
}

/// `normalizeCommandcodeCookieHeader`: keep only the forwarded names, and only
/// when a session token is among them.
///
/// A cURL capture is accepted: it already carries the header the browser sent.
pub fn commandcode_cookie(value: &str) -> String {
    let raw = clean_secret(value);
    let header = if raw.trim_start().to_ascii_lowercase().starts_with("curl") {
        cookie_from_curl(&raw)
    } else {
        raw
    };
    let pairs = cookie_pairs(&header);
    if !pairs.iter().any(|pair| {
        SESSION_NAMES
            .iter()
            .any(|name| name.eq_ignore_ascii_case(&pair.name))
    }) {
        return String::new();
    }
    let kept = pairs
        .into_iter()
        .filter(|pair| {
            FORWARDED_NAMES
                .iter()
                .any(|name| name.eq_ignore_ascii_case(&pair.name))
        })
        .collect::<Vec<_>>();
    super::cookie_header(&kept)
}

/// `cookieHeaderFromCurl`: the `Cookie` header from a DevTools cURL capture.
///
/// Only a capture whose request URL is one of Command Code's hosts is accepted;
/// without that, a cURL copied from any other site would have its cookies
/// forwarded here.
fn cookie_from_curl(raw: &str) -> String {
    let Some(url_host) = curl_request_host(raw) else {
        return String::new();
    };
    if !COOKIE_HOSTS.iter().any(|host| *host == url_host) {
        return String::new();
    }
    // Header values arrive single-quoted, double-quoted or bare. A `-b`/`--cookie`
    // flag is a cookie header directly; `-H 'cookie: …'` carries it with a label.
    let tokens = shell_tokens(raw);
    let mut index = 0;
    while index < tokens.len() {
        let token = &tokens[index];
        let value = if token == "-b" || token == "--cookie" {
            tokens.get(index + 1).cloned()
        } else if let Some(rest) = token
            .strip_prefix("--cookie=")
            .or_else(|| token.strip_prefix("-b="))
        {
            Some(rest.to_owned())
        } else if token.eq_ignore_ascii_case("-H") || token == "--header" {
            tokens.get(index + 1).cloned()
        } else {
            token.strip_prefix("--header=").map(str::to_owned)
        };
        if let Some(value) = value {
            if token == "-b" || token == "--cookie" {
                return value.trim().to_owned();
            }
            if let Some((name, rest)) = value.split_once(':')
                && name.trim().eq_ignore_ascii_case("cookie")
            {
                let header = rest.trim();
                if !header.is_empty() {
                    return header.to_owned();
                }
            }
        }
        index += 1;
    }
    String::new()
}

/// The host of the first token that starts with a scheme.
fn curl_request_host(raw: &str) -> Option<String> {
    shell_tokens(raw).into_iter().find_map(|token| {
        let rest = token
            .strip_prefix("https://")
            .or_else(|| token.strip_prefix("http://"))?;
        let host = rest.split(['/', '?', '#']).next()?.to_ascii_lowercase();
        Some(host)
    })
}

/// Split a cURL command line into shell words, honouring single and double
/// quotes. A backslash inside double quotes escapes the next character; inside
/// single quotes it is literal.
fn shell_tokens(raw: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut current = String::new();
    let mut chars = raw.chars().peekable();
    let mut in_single = false;
    let mut in_double = false;
    while let Some(character) = chars.next() {
        match character {
            '\'' if !in_double => in_single = !in_single,
            '"' if !in_single => in_double = !in_double,
            '\\' if in_double => {
                if let Some(next) = chars.next() {
                    current.push(next);
                }
            }
            character if character.is_whitespace() && !in_single && !in_double => {
                if !current.is_empty() {
                    tokens.push(std::mem::take(&mut current));
                }
            }
            other => current.push(other),
        }
    }
    if !current.is_empty() {
        tokens.push(current);
    }
    tokens
}

/// `rollingWindow`: a used/cap window, or `None` when there is no cap.
fn rolling_window(
    kind: WindowKind,
    label: &str,
    raw: Option<&Value>,
    minutes: u64,
) -> Option<Window> {
    let raw = raw.filter(|value| value.is_object())?;
    let limit = number_or_null(raw.get("cap").or_else(|| raw.get("limit"))?)?;
    if limit <= 0.0 {
        return None;
    }
    let used = number_or_null(raw.get("used").unwrap_or(&Value::Null))
        .unwrap_or(0.0)
        .max(0.0);
    let mut window = Window::new(kind);
    window.label = Some(label.to_owned());
    window.used = Some(used);
    window.limit = Some(limit);
    window.remaining = Some((limit - used).max(0.0));
    window.used_percent = Some(super::percent_round3(used / limit * 100.0));
    window.resets_at = raw
        .get("resetAt")
        .or_else(|| raw.get("reset_at"))
        .and_then(instant_from_value);
    window.window_minutes = Some(minutes);
    window.show_meter = true;
    Some(window)
}

/// `parseCommandcodeCredits`: the rolling caps and the monthly grant.
pub fn parse_credits(body: &Value) -> Option<(f64, f64, Option<Window>, Option<Window>)> {
    let credits = body.get("credits").filter(|value| value.is_object())?;
    let monthly_remaining = number_or_null(
        credits
            .get("monthlyCredits")
            .or_else(|| credits.get("monthly_credits"))?,
    )?;
    let window_limits = credits
        .get("windowLimits")
        .or_else(|| credits.get("window_limits"))
        .or_else(|| body.get("windowLimits"))
        .or_else(|| body.get("window_limits"));
    let five_hour = window_limits
        .and_then(|limits| limits.get("fiveHour").or_else(|| limits.get("five_hour")))
        .and_then(|raw| rolling_window(WindowKind::Session, "5-hour", Some(raw), 5 * 60));
    let weekly = window_limits
        .and_then(|limits| limits.get("weekly"))
        .and_then(|raw| rolling_window(WindowKind::Weekly, "Weekly", Some(raw), 7 * 24 * 60));
    let purchased = number_or_null(
        credits
            .get("purchasedCredits")
            .or_else(|| credits.get("purchased_credits"))
            .unwrap_or(&Value::Null),
    )
    .unwrap_or(0.0)
    .max(0.0);
    Some((monthly_remaining, purchased, five_hour, weekly))
}

/// The subscription: plan id, account id and the billing period.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Subscription {
    plan_id: String,
    account_id: String,
    period_start: Option<String>,
    period_end: Option<String>,
}

/// `parseCommandcodeSubscription`: only an explicit `{"success":true,"data":null}`
/// is the free tier. A failure envelope is transient and must not be read as
/// "no subscription", or a paying account loses its plan denominator on a hiccup.
pub fn parse_subscription(body: &Value) -> Option<Option<Subscription>> {
    if !body.is_object() {
        return None;
    }
    if body.get("success").and_then(Value::as_bool) != Some(true) {
        return None;
    }
    let data = body.get("data")?;
    if data.is_null() {
        return Some(None);
    }
    if !data.is_object() {
        return None;
    }
    let plan_id = data
        .get("planId")
        .or_else(|| data.get("plan_id"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_owned();
    if plan_id.is_empty() {
        return None;
    }
    let account_id = data
        .get("userId")
        .or_else(|| data.get("user_id"))
        .or_else(|| {
            data.get("metadata")
                .and_then(|metadata| metadata.get("commandCodeUserId"))
        })
        .or_else(|| data.get("id"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_owned();
    let instant = |key: &str, snake: &str| {
        data.get(key)
            .or_else(|| data.get(snake))
            .and_then(instant_from_value)
    };
    Some(Some(Subscription {
        plan_id,
        account_id,
        period_start: instant("currentPeriodStart", "current_period_start"),
        period_end: instant("currentPeriodEnd", "current_period_end"),
    }))
}

/// `trustedMonthlyAllowance`: the catalogue allowance, only when the wire
/// corroborates it.
///
/// The published 5-hour and weekly caps must be exactly the ones the account
/// reports, and the remaining grant must fit inside the allowance. Requiring the
/// caps to be present is what makes this fail closed: they are the only signal
/// that catches a catalogued grant that has since gone up, and a remaining
/// balance never contradicts a total that is too large.
fn trusted_monthly_allowance(
    plan: Option<&Plan>,
    monthly_remaining: f64,
    five_hour_cap: Option<f64>,
    weekly_cap: Option<f64>,
) -> Option<f64> {
    let plan = plan?;
    let allowance = plan.monthly_credits_usd;
    if allowance <= 0.0 || monthly_remaining > allowance {
        return None;
    }
    let (five_hour_cap, weekly_cap) = (five_hour_cap?, weekly_cap?);
    if five_hour_cap != plan.five_hour_cap_usd || weekly_cap != plan.weekly_cap_usd {
        return None;
    }
    Some(allowance)
}

/// The monthly grant and the top-up, as two separate credits windows.
fn billing_windows(
    monthly_remaining: f64,
    purchased: f64,
    limit: Option<f64>,
    period_end: Option<String>,
    period_start: Option<String>,
) -> Vec<Window> {
    let mut monthly = Window::new(WindowKind::Billing);
    monthly.metric = Some(WindowMetric::Credits);
    monthly.label = Some("Monthly".to_owned());
    monthly.remaining = Some(monthly_remaining);
    monthly.currency = Some("USD".to_owned());
    monthly.resets_at = period_end.clone();
    if let Some(limit) = limit {
        monthly.limit = Some(limit);
        monthly.used = Some((limit - monthly_remaining).clamp(0.0, limit));
        monthly.show_meter = true;
    } else {
        // Without a denominator an empty bar would read as an exhausted grant.
        monthly.show_meter = false;
    }
    if let (Some(start), Some(end)) = (period_start.as_deref(), period_end.as_deref())
        && let (Some(start), Some(end)) = (
            crate::limits::window::parse_instant_ms(start),
            crate::limits::window::parse_instant_ms(end),
        )
        && end > start
    {
        monthly.window_minutes = Some(((end - start) / 60_000) as u64);
    }
    let mut windows = vec![monthly];
    if purchased > 0.0 {
        let mut top_up = Window::new(WindowKind::Billing);
        top_up.metric = Some(WindowMetric::Credits);
        top_up.label = Some("Top-up".to_owned());
        top_up.remaining = Some(purchased);
        top_up.currency = Some("USD".to_owned());
        top_up.show_meter = false;
        windows.push(top_up);
    }
    windows
}

fn request(url: &str, cookie: &str) -> HttpRequest {
    HttpRequest::get("commandcode", url)
        .allow_host(API_HOST)
        .with_header("cookie", cookie.to_owned())
        .with_header("accept", "application/json, text/plain, */*")
        .with_header("accept-language", "en-US,en;q=0.9")
        .with_header("origin", "https://commandcode.ai")
        .with_header("referer", "https://commandcode.ai/")
}

fn commandcode_row(ctx: &ProbeContext<'_>, cookie: &str) -> Attempt {
    let mut row = LimitsProvider::new("commandcode", LimitStatus::Unavailable, LimitSource::Web);
    row.updated_at = Some(ctx.updated_at_iso());

    let credits = match ctx
        .transport
        .request(&request(CREDITS_URL, cookie), ctx.deadline.deadline())
    {
        Ok(response) => response,
        Err(failure) => {
            row.status = transport_status(failure);
            return Attempt::new(ctx.meta.apply(row));
        }
    };
    if !credits.is_success() {
        row.status = status_for_http(credits.status);
        return Attempt::new(ctx.meta.apply(row));
    }
    let Ok(credits_body) = serde_json::from_str::<Value>(&credits.body) else {
        return Attempt::new(ctx.meta.apply(row));
    };
    let Some((monthly_remaining, purchased, five_hour, weekly)) = parse_credits(&credits_body)
    else {
        return Attempt::new(ctx.meta.apply(row));
    };

    // The plan lookup only enriches the monthly window, so its failure is not
    // the lane's failure.
    let subscription = ctx
        .transport
        .request(&request(SUBSCRIPTIONS_URL, cookie), ctx.deadline.deadline())
        .ok()
        .filter(|response| response.is_success())
        .and_then(|response| serde_json::from_str::<Value>(&response.body).ok())
        .and_then(|body| parse_subscription(&body).flatten());
    let plan = subscription
        .as_ref()
        .and_then(|subscription| plan_for(&subscription.plan_id));
    let allowance = trusted_monthly_allowance(
        plan,
        monthly_remaining,
        five_hour.as_ref().and_then(|window| window.limit),
        weekly.as_ref().and_then(|window| window.limit),
    );

    // Identity: a stable account id survives a re-pasted cookie; the session
    // token is the fallback and at least the credential's identity half.
    let session_seed = cookie_pairs(cookie)
        .into_iter()
        .find(|pair| {
            SESSION_NAMES
                .iter()
                .any(|name| name.eq_ignore_ascii_case(&pair.name))
        })
        .map(|pair| pair.value)
        .unwrap_or_else(|| cookie.to_owned());
    let identity = subscription
        .as_ref()
        .map(|subscription| subscription.account_id.as_str())
        .filter(|id| !id.is_empty())
        .unwrap_or(session_seed.as_str());
    row.account_key = hash_key(&["commandcode", identity]);
    row.plan_label = plan.map(|plan| plan.label.to_owned()).unwrap_or_default();

    let mut windows = Vec::new();
    if let Some(window) = five_hour {
        windows.push(window);
    }
    if let Some(window) = weekly {
        windows.push(window);
    }
    let (period_start, period_end) = subscription
        .as_ref()
        .map(|subscription| {
            (
                subscription.period_start.clone(),
                subscription.period_end.clone(),
            )
        })
        .unwrap_or_default();
    windows.extend(billing_windows(
        monthly_remaining,
        purchased,
        allowance,
        period_end,
        period_start,
    ));
    row.windows = windows;
    row.status = LimitStatus::Unverified;
    Attempt::new(ctx.meta.apply(row))
}

impl LimitProvider for CommandcodeProvider {
    fn id(&self) -> &'static str {
        "commandcode"
    }

    fn credential_lane(&self) -> CredentialLane {
        CredentialLane::fixed("web", LimitSource::Web, "providers/commandcode/cookie")
    }

    fn endpoint(&self) -> ProbeEndpoint {
        ENDPOINT
    }

    fn normalize(&self, payload: &Value, meta: &ProviderMeta) -> Option<Attempt> {
        let (monthly_remaining, purchased, five_hour, weekly) = parse_credits(payload)?;
        let mut row = LimitsProvider::new("commandcode", LimitStatus::Unverified, LimitSource::Web);
        let mut windows = Vec::new();
        if let Some(window) = five_hour {
            windows.push(window);
        }
        if let Some(window) = weekly {
            windows.push(window);
        }
        windows.extend(billing_windows(
            monthly_remaining,
            purchased,
            None,
            None,
            None,
        ));
        row.windows = windows;
        Some(Attempt::new(meta.apply(row)))
    }

    fn fixtures(&self) -> &'static [ProviderFixture] {
        FIXTURES
    }

    fn probe_accounts(&self, ctx: &ProbeContext<'_>) -> Vec<Attempt> {
        let lane = self.credential_lane();
        let ids = vec![lane.credential_id(self.id())];
        vec![super::probe_with_credentials(
            ctx,
            self.id(),
            lane,
            &ids,
            |secrets| {
                let Some(raw) = secret_text(secrets.first().copied().flatten()) else {
                    return super::failure(
                        self.id(),
                        LimitStatus::NotConfigured,
                        lane.source,
                        ctx.meta,
                    );
                };
                let cookie = commandcode_cookie(&raw);
                if cookie.is_empty() {
                    // A header without the namespaced session token is not a
                    // Command Code session.
                    return super::failure(
                        self.id(),
                        LimitStatus::Unavailable,
                        lane.source,
                        ctx.meta,
                    );
                }
                commandcode_row(ctx, &cookie)
            },
        )]
    }
}

#[derive(Clone, Copy, Debug, Default)]
pub struct CommandcodeProvider;

pub static COMMANDCODE: CommandcodeProvider = CommandcodeProvider;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::limits::providers::testkit::Harness;

    const COOKIE: &str = "commandcode_prod_.session_token=canarycookie; commandcode_prod_.session_data=data; _ga=drop; \
         commandcode_prod_.dont_remember=drop";
    const CREDITS: &str = r#"{"credits":{"monthlyCredits":6.5,"purchasedCredits":4,"windowLimits":{"fiveHour":{"used":1,"cap":3,"resetAt":"2026-11-15T17:00:00Z"},"weekly":{"used":2,"cap":6,"resetAt":"2026-11-20T00:00:00Z"}}}}"#;
    const SUB: &str = r#"{"success":true,"data":{"planId":"individual-go","userId":"u_1","status":"active","currentPeriodStart":"2026-11-01T00:00:00Z","currentPeriodEnd":"2026-12-01T00:00:00Z"}}"#;

    fn harness(responses: Vec<(u16, String)>) -> Harness {
        Harness::new(&[("providers/commandcode/cookie", COOKIE)], responses)
    }

    #[test]
    fn only_the_forwarded_cookies_survive() {
        assert_eq!(
            commandcode_cookie(COOKIE),
            "commandcode_prod_.session_token=canarycookie; commandcode_prod_.session_data=data"
        );
        // better-auth's own default name is deliberately not accepted.
        assert_eq!(commandcode_cookie("better-auth.session_token=x"), "");
        // The session_data cookie alone is not a session.
        assert_eq!(
            commandcode_cookie("commandcode_prod_.session_data=data"),
            ""
        );
    }

    #[test]
    fn a_curl_capture_is_accepted_only_from_a_commandcode_host() {
        let capture = "curl 'https://commandcode.ai/settings/usage' -H 'cookie: commandcode_prod_.session_token=canarycookie; _ga=drop'";
        assert_eq!(
            commandcode_cookie(capture),
            "commandcode_prod_.session_token=canarycookie"
        );
        // A cURL copied from another site is refused whole.
        let wrong = "curl 'https://example.com/x' -H 'cookie: commandcode_prod_.session_token=canarycookie'";
        assert_eq!(commandcode_cookie(wrong), "");
    }

    #[test]
    fn the_rolling_caps_and_monthly_grant_map() {
        let body: Value = serde_json::from_str(CREDITS).expect("json");
        let (monthly, purchased, five_hour, weekly) = parse_credits(&body).expect("credits");
        assert_eq!(monthly, 6.5);
        assert_eq!(purchased, 4.0);
        let five_hour = five_hour.expect("five hour");
        assert_eq!(five_hour.kind, WindowKind::Session);
        assert_eq!(five_hour.used, Some(1.0));
        assert_eq!(five_hour.limit, Some(3.0));
        assert_eq!(weekly.expect("weekly").used_percent, Some(33.333));
    }

    #[test]
    fn a_missing_monthly_grant_reports_nothing() {
        assert!(parse_credits(&serde_json::json!({"credits": {}})).is_none());
        assert!(parse_credits(&serde_json::json!({})).is_none());
    }

    #[test]
    fn the_catalogue_allowance_is_trusted_only_when_the_caps_corroborate_it() {
        let plan = plan_for("individual-go").expect("plan");
        // Matching caps and a fitting balance: trusted.
        assert_eq!(
            trusted_monthly_allowance(Some(plan), 6.5, Some(3.0), Some(6.0)),
            Some(10.0)
        );
        // A balance larger than the catalogue grant: not trusted.
        assert_eq!(
            trusted_monthly_allowance(Some(plan), 99.0, Some(3.0), Some(6.0)),
            None
        );
        // A repriced cap: not trusted.
        assert_eq!(
            trusted_monthly_allowance(Some(plan), 6.5, Some(4.0), Some(6.0)),
            None
        );
        // Absent caps: fail closed, even though the balance fits.
        assert_eq!(trusted_monthly_allowance(Some(plan), 6.5, None, None), None);
    }

    #[test]
    fn only_an_explicit_success_null_is_the_free_tier() {
        assert!(matches!(
            parse_subscription(&serde_json::json!({"success": true, "data": null})),
            Some(None)
        ));
        // A failure envelope is transient, not "no subscription".
        assert!(parse_subscription(&serde_json::json!({"success": false, "data": null})).is_none());
        assert!(parse_subscription(&serde_json::json!({"success": true})).is_none());
        let plan = parse_subscription(&serde_json::from_str(SUB).expect("json"))
            .expect("parsed")
            .expect("subscription");
        assert_eq!(plan.plan_id, "individual-go");
        assert_eq!(plan.account_id, "u_1");
    }

    #[test]
    fn a_corroborated_plan_gives_the_monthly_meter_and_a_label() {
        let context = harness(vec![(200, CREDITS.to_owned()), (200, SUB.to_owned())]);
        let attempts = COMMANDCODE.probe_accounts(&context.context());
        let row = &attempts[0].provider;
        assert_eq!(row.status, LimitStatus::Unverified);
        assert_eq!(row.plan_label, "Go");
        // Five-hour, weekly, monthly, top-up.
        assert_eq!(row.windows.len(), 4);
        let monthly = row
            .windows
            .iter()
            .find(|window| window.label.as_deref() == Some("Monthly"))
            .expect("monthly");
        assert_eq!(monthly.limit, Some(10.0));
        assert_eq!(monthly.used, Some(3.5));
        assert!(monthly.show_meter);
        assert_eq!(monthly.window_minutes, Some(43_200));
        assert_eq!(row.account_key, hash_key(&["commandcode", "u_1"]));
    }

    #[test]
    fn an_untrusted_plan_ships_the_money_with_no_meter() {
        // Same credits, but the subscription read fails: no plan, so no
        // denominator and no guessed percentage.
        let context = harness(vec![(200, CREDITS.to_owned()), (500, "{}".to_owned())]);
        let attempts = COMMANDCODE.probe_accounts(&context.context());
        let row = &attempts[0].provider;
        let monthly = row
            .windows
            .iter()
            .find(|window| window.label.as_deref() == Some("Monthly"))
            .expect("monthly");
        assert_eq!(monthly.remaining, Some(6.5));
        assert_eq!(monthly.limit, None);
        assert!(!monthly.show_meter);
        assert!(row.plan_label.is_empty());
    }

    #[test]
    fn a_rejected_cookie_is_unauthorized() {
        let context = harness(vec![(401, "{}".to_owned())]);
        let attempts = COMMANDCODE.probe_accounts(&context.context());
        assert_eq!(attempts[0].provider.status, LimitStatus::Unauthorized);
    }

    #[test]
    fn a_header_without_a_session_makes_no_request() {
        let context = Harness::new(
            &[(
                "providers/commandcode/cookie",
                "better-auth.session_token=x",
            )],
            vec![(200, CREDITS.to_owned())],
        );
        let attempts = COMMANDCODE.probe_accounts(&context.context());
        assert_eq!(attempts[0].provider.status, LimitStatus::Unavailable);
        assert!(context.transport.recorded_requests().is_empty());
    }

    #[test]
    fn every_request_is_pinned_to_the_api_origin() {
        let context = harness(vec![(200, CREDITS.to_owned()), (200, SUB.to_owned())]);
        COMMANDCODE.probe_accounts(&context.context());
        for (_, url) in context.transport.recorded_requests() {
            assert!(
                url.starts_with("https://api.commandcode.ai/"),
                "unexpected origin {url}"
            );
        }
    }

    #[test]
    fn a_missing_cookie_makes_no_request() {
        let context = Harness::new(&[], vec![(200, CREDITS.to_owned())]);
        let attempts = COMMANDCODE.probe_accounts(&context.context());
        assert_eq!(attempts[0].provider.status, LimitStatus::NotConfigured);
        assert!(context.transport.recorded_requests().is_empty());
    }

    #[test]
    fn no_row_or_debug_output_carries_the_cookie() {
        let context = harness(vec![(200, CREDITS.to_owned()), (200, SUB.to_owned())]);
        let attempts = COMMANDCODE.probe_accounts(&context.context());
        assert!(
            !serde_json::to_string(&attempts[0].provider)
                .expect("json")
                .contains("canarycookie")
        );
        assert!(!format!("{:?}", attempts[0]).contains("canarycookie"));
    }

    #[test]
    fn the_lane_and_endpoint_agree() {
        assert_eq!(COMMANDCODE.endpoint().provider, "commandcode");
        assert_eq!(
            COMMANDCODE.credential_lane().credential_id("commandcode"),
            COMMANDCODE.endpoint().credential_id()
        );
    }
}
