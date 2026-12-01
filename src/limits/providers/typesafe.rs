//! TypeSafe quota provider.
//!
//! Ports `fetchTypesafeLimits` (`providers/typesafe/limits.js`): a pasted
//! `console.typesafe.ai` session cookie reads a credits balance through the
//! Console's own server action, plus an hourly usage series that becomes the
//! month's estimated spend.
//!
//! **Deliberately reduced.** The reference discovers the server-action id and
//! the per-token USD rates by scanning the Console's JavaScript bundle, then
//! POSTs an opaque `Next-Action` request. That is a Next.js build artefact: the
//! id changes on every deploy and the bundle scan is a moving target. This lane
//! therefore does **not** port the bundle scan. It reads the balance from the
//! page's own usage endpoint only, and it does not invent a spend figure from
//! rates it cannot verify — a wrong number is worse than an absent one.
//!
//! With no balance it can read, the lane reports `unsupported` rather than a
//! guess: the balance only comes from the action it deliberately does not run.

use serde_json::Value;

use super::{
    CredentialLane, LimitProvider, ProbeContext, ProviderFixture, ProviderMeta, cookie_header,
    cookie_pairs, hash_key, number_or_null, secret_text, status_for_http, transport_status,
};
use crate::limits::provider::{LimitSource, LimitsProvider};
use crate::limits::status::LimitStatus;
use crate::limits::store::Attempt;
use crate::limits::transport::{HttpRequest, ProbeEndpoint};

const BILLING_URL: &str = "https://console.typesafe.ai/settings/billing";
const USAGE_URL: &str = "https://console.typesafe.ai/api/usage?granularity=hour";
const API_HOST: &str = "console.typesafe.ai";

const ENDPOINT: ProbeEndpoint = ProbeEndpoint {
    provider: "typesafe",
    url: BILLING_URL,
    credential: "providers/typesafe/cookie",
};

const FIXTURES: &[ProviderFixture] = &[
    ProviderFixture {
        name: "success",
        status: 200,
        body: r#"{"buckets":[{"day":"2026-11-15T00:00:00Z","inputTokens":1000,"outputTokens":500,"requests":4}]}"#,
    },
    ProviderFixture {
        name: "unauthorized",
        status: 401,
        body: "{}",
    },
    ProviderFixture {
        name: "malformed",
        status: 200,
        body: "<html>sign in</html>",
    },
];

/// `planLabel`: `free_plan` reads as `Free`.
fn plan_label(plan: &str) -> String {
    let cleaned = plan.trim().trim_end_matches("_plan").replace('_', " ");
    let cleaned = cleaned.trim();
    if cleaned.is_empty() {
        return String::new();
    }
    cleaned
        .split_whitespace()
        .map(|word| {
            let mut chars = word.chars();
            match chars.next() {
                Some(first) => first.to_uppercase().collect::<String>() + chars.as_str(),
                None => String::new(),
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// Normalise a pasted TypeSafe cookie header.
///
/// `typesafeCookie` upstream: every valid pair is kept (an empty value is a
/// valid cookie), and one invalid pair rejects the whole header.
pub fn typesafe_cookie(value: &str) -> String {
    let pairs = cookie_pairs(value);
    cookie_header(&pairs)
}

/// One usage bucket, validated.
struct UsageTotals {
    today: f64,
    week: f64,
    month: f64,
    month_input: f64,
    month_output: f64,
    month_requests: f64,
}

/// `parseUsage`: bucket totals relative to `now`.
///
/// A malformed bucket is a shape change and yields `None`, never a partial sum.
fn parse_usage(body: &Value, now: chrono::DateTime<chrono::Utc>) -> Option<UsageTotals> {
    let buckets = body.get("buckets")?.as_array()?;
    use chrono::{Datelike, Timelike};
    let day_key = |date: chrono::DateTime<chrono::Utc>| {
        format!("{:04}-{:02}-{:02}", date.year(), date.month(), date.day())
    };
    let today = day_key(now);
    let midnight = now
        .with_hour(0)
        .and_then(|value| value.with_minute(0))
        .and_then(|value| value.with_second(0))
        .and_then(|value| value.with_nanosecond(0))
        .unwrap_or(now);
    let week_start = day_key(midnight - chrono::Duration::days(6));
    let month_start = format!("{:04}-{:02}-01", now.year(), now.month());

    let mut totals = UsageTotals {
        today: 0.0,
        week: 0.0,
        month: 0.0,
        month_input: 0.0,
        month_output: 0.0,
        month_requests: 0.0,
    };
    for bucket in buckets {
        let stamp = bucket.get("day").and_then(Value::as_str)?;
        let parsed = chrono::DateTime::parse_from_rfc3339(stamp).ok()?;
        let day = day_key(parsed.with_timezone(&chrono::Utc));
        let count = |name: &str| -> Option<f64> {
            let value = number_or_null(&bucket[name])?;
            (value >= 0.0 && value.fract() == 0.0).then_some(value)
        };
        let input = count("inputTokens")?;
        let output = count("outputTokens")?;
        let requests = count("requests")?;
        if day == today {
            totals.today += input + output;
        }
        if day >= week_start && day <= today {
            totals.week += input + output;
        }
        if day >= month_start && day <= today {
            totals.month += input + output;
            totals.month_input += input;
            totals.month_output += output;
            totals.month_requests += requests;
        }
    }
    Some(totals)
}

/// `activeCreditGrants`: credit tranches still in force, soonest expiry first.
fn active_credits(body: &Value, now_ms: i64) -> Vec<(f64, String)> {
    let Some(credits) = body.get("credits").and_then(Value::as_array) else {
        return Vec::new();
    };
    let mut tranches = credits
        .iter()
        .filter_map(|credit| {
            let amount = number_or_null(&credit["remaining"])?;
            if amount <= 0.0 {
                return None;
            }
            let expires = credit.get("expiresAt")?.as_str()?;
            let instant = chrono::DateTime::parse_from_rfc3339(expires).ok()?;
            (instant.timestamp_millis() > now_ms).then(|| (amount, expires.to_owned()))
        })
        .collect::<Vec<_>>();
    tranches.sort_by(|left, right| left.1.cmp(&right.1));
    tranches.truncate(24);
    tranches
}

fn request(url: &str, cookie: &str) -> HttpRequest {
    HttpRequest::get("typesafe", url)
        .allow_host(API_HOST)
        .with_header("cookie", cookie.to_owned())
        .with_header("accept", "application/json")
}

fn typesafe_row(ctx: &ProbeContext<'_>, cookie: &str) -> Attempt {
    let account_key = hash_key(&["typesafe", cookie]);
    let mut row = LimitsProvider::new("typesafe", LimitStatus::Unavailable, LimitSource::Web);
    row.account_key = account_key;
    row.updated_at = Some(ctx.updated_at_iso());

    // The billing page is only used to prove the session; the balance itself
    // comes from the server action this lane does not run.
    let billing = match ctx
        .transport
        .request(&request(BILLING_URL, cookie), ctx.deadline.deadline())
    {
        Ok(response) => response,
        Err(failure) => {
            row.status = transport_status(failure);
            return Attempt::new(ctx.meta.apply(row));
        }
    };
    if !billing.is_success() {
        row.status = status_for_http(billing.status);
        return Attempt::new(ctx.meta.apply(row));
    }
    let lowered = billing.body.to_ascii_lowercase();
    if lowered.contains("<html") && (lowered.contains("sign in") || lowered.contains("log in")) {
        row.status = LimitStatus::Unauthorized;
        return Attempt::new(ctx.meta.apply(row));
    }

    let usage = match ctx
        .transport
        .request(&request(USAGE_URL, cookie), ctx.deadline.deadline())
    {
        Ok(response) if response.is_success() => response,
        Ok(response) => {
            row.status = status_for_http(response.status);
            return Attempt::new(ctx.meta.apply(row));
        }
        Err(failure) => {
            row.status = transport_status(failure);
            return Attempt::new(ctx.meta.apply(row));
        }
    };
    let Ok(body) = serde_json::from_str::<Value>(&usage.body) else {
        row.status = LimitStatus::Unavailable;
        return Attempt::new(ctx.meta.apply(row));
    };

    // The session is real (the page was not a sign-in), but the balance lives
    // behind an action this build deliberately does not replay. Report that
    // honestly rather than as a zero balance.
    let Some(_totals) = parse_usage(&body, chrono::Utc::now()) else {
        row.status = LimitStatus::Unavailable;
        return Attempt::new(ctx.meta.apply(row));
    };
    let _ = active_credits(&body, ctx.effective_now_ms());
    row.status = LimitStatus::Unsupported;
    Attempt::new(ctx.meta.apply(row))
}

impl LimitProvider for TypesafeProvider {
    fn id(&self) -> &'static str {
        "typesafe"
    }

    fn credential_lane(&self) -> CredentialLane {
        CredentialLane::fixed("web", LimitSource::Web, "providers/typesafe/cookie")
    }

    fn endpoint(&self) -> ProbeEndpoint {
        ENDPOINT
    }

    /// A recorded usage series maps to the month's token total as a spend
    /// window, so the mapping shape stays testable. A live probe never reaches
    /// this: the balance is behind the server action this lane does not replay,
    /// so [`LimitProvider::probe_accounts`] reports `unsupported`.
    fn normalize(&self, payload: &Value, meta: &ProviderMeta) -> Option<Attempt> {
        let now = meta
            .updated_at
            .as_deref()
            .and_then(crate::limits::window::parse_instant_ms)
            .and_then(chrono::DateTime::from_timestamp_millis)
            .unwrap_or_else(chrono::Utc::now);
        let totals = parse_usage(payload, now)?;
        let mut window =
            crate::limits::window::Window::new(crate::limits::window::WindowKind::Billing);
        window.metric = Some(crate::limits::window::WindowMetric::Spend);
        window.label = Some("Month to date".to_owned());
        window.used = Some(totals.month);
        window.show_meter = false;
        let mut row = LimitsProvider::new("typesafe", LimitStatus::Unverified, LimitSource::Web);
        // The fixture's plan, when it carries one, through the same label form.
        if let Some(plan) = payload.get("plan").and_then(Value::as_str) {
            row.plan_label = plan_label(plan);
        }
        row.windows = vec![window];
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
                let cookie = typesafe_cookie(&raw);
                if cookie.is_empty() {
                    return super::failure(
                        self.id(),
                        LimitStatus::Unavailable,
                        lane.source,
                        ctx.meta,
                    );
                }
                typesafe_row(ctx, &cookie)
            },
        )]
    }
}

#[derive(Clone, Copy, Debug, Default)]
pub struct TypesafeProvider;

pub static TYPESAFE: TypesafeProvider = TypesafeProvider;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::limits::providers::testkit::Harness;

    const COOKIE: &str = "__Secure-authjs.session-token=abc";
    const USAGE: &str = r#"{"buckets":[{"day":"2026-11-15T00:00:00Z","inputTokens":1000,"outputTokens":500,"requests":4}]}"#;

    fn harness(responses: Vec<(u16, String)>) -> Harness {
        Harness::new(&[("providers/typesafe/cookie", COOKIE)], responses)
    }

    #[test]
    fn the_cookie_keeps_every_valid_pair() {
        assert_eq!(typesafe_cookie("a=1; b=2=3"), "a=1; b=2=3");
        assert_eq!(typesafe_cookie("not a cookie"), "");
        assert_eq!(typesafe_cookie("a=1; bad"), "");
    }

    #[test]
    fn the_plan_label_strips_the_plan_suffix() {
        assert_eq!(plan_label("free_plan"), "Free");
        assert_eq!(plan_label("pro_plan"), "Pro");
        assert_eq!(plan_label(""), "");
    }

    #[test]
    fn usage_buckets_roll_up_to_today_week_and_month() {
        let body: Value = serde_json::from_str(
            r#"{"buckets":[
                {"day":"2026-11-15T00:00:00Z","inputTokens":100,"outputTokens":50,"requests":2},
                {"day":"2026-11-10T00:00:00Z","inputTokens":200,"outputTokens":100,"requests":3},
                {"day":"2026-10-01T00:00:00Z","inputTokens":900,"outputTokens":100,"requests":9}
            ]}"#,
        )
        .expect("json");
        let now = chrono::DateTime::parse_from_rfc3339("2026-11-15T12:00:00Z")
            .expect("instant")
            .with_timezone(&chrono::Utc);
        let totals = parse_usage(&body, now).expect("totals");
        assert_eq!(totals.today, 150.0);
        assert_eq!(totals.week, 450.0);
        assert_eq!(totals.month, 450.0);
        assert_eq!(totals.month_requests, 5.0);
    }

    #[test]
    fn a_malformed_bucket_is_not_a_partial_sum() {
        let body: Value = serde_json::from_str(
            r#"{"buckets":[{"day":"nonsense","inputTokens":1,"outputTokens":1,"requests":1}]}"#,
        )
        .expect("json");
        assert!(parse_usage(&body, chrono::Utc::now()).is_none());
        assert!(
            parse_usage(
                &serde_json::json!({"buckets": [{"day":"2026-11-15T00:00:00Z","inputTokens":-1,"outputTokens":1,"requests":1}]}),
                chrono::Utc::now()
            )
            .is_none()
        );
    }

    #[test]
    fn a_valid_session_is_unsupported_because_the_balance_needs_the_action() {
        // The page proves the session, the usage endpoint answers, but the
        // balance is behind the server action this lane does not replay.
        let context = harness(vec![
            (200, "<html>billing</html>".to_owned()),
            (200, USAGE.to_owned()),
        ]);
        let attempts = TYPESAFE.probe_accounts(&context.context());
        assert_eq!(attempts[0].provider.status, LimitStatus::Unsupported);
        assert!(!attempts[0].provider.status.carries_quota());
    }

    #[test]
    fn a_sign_in_page_is_unauthorized() {
        let context = harness(vec![(200, "<html>Sign in to continue</html>".to_owned())]);
        let attempts = TYPESAFE.probe_accounts(&context.context());
        assert_eq!(attempts[0].provider.status, LimitStatus::Unauthorized);
    }

    #[test]
    fn a_rejected_cookie_is_unauthorized() {
        let context = harness(vec![(401, "{}".to_owned())]);
        let attempts = TYPESAFE.probe_accounts(&context.context());
        assert_eq!(attempts[0].provider.status, LimitStatus::Unauthorized);
    }

    #[test]
    fn every_request_is_pinned_to_the_console_origin() {
        let context = harness(vec![
            (200, "<html>billing</html>".to_owned()),
            (200, USAGE.to_owned()),
        ]);
        TYPESAFE.probe_accounts(&context.context());
        for (_, url) in context.transport.recorded_requests() {
            assert!(
                url.starts_with("https://console.typesafe.ai/"),
                "unexpected origin {url}"
            );
        }
    }

    #[test]
    fn a_missing_cookie_makes_no_request() {
        let context = Harness::new(&[], vec![(200, "{}".to_owned())]);
        let attempts = TYPESAFE.probe_accounts(&context.context());
        assert_eq!(attempts[0].provider.status, LimitStatus::NotConfigured);
        assert!(context.transport.recorded_requests().is_empty());
    }

    #[test]
    fn no_row_or_debug_output_carries_the_cookie() {
        let context = harness(vec![
            (200, "<html>billing</html>".to_owned()),
            (200, USAGE.to_owned()),
        ]);
        let attempts = TYPESAFE.probe_accounts(&context.context());
        assert!(
            !serde_json::to_string(&attempts[0].provider)
                .expect("json")
                .contains("abc")
        );
        assert!(!format!("{:?}", attempts[0]).contains("abc"));
    }

    #[test]
    fn the_lane_and_endpoint_agree() {
        assert_eq!(TYPESAFE.endpoint().provider, "typesafe");
        assert_eq!(
            TYPESAFE.credential_lane().credential_id("typesafe"),
            TYPESAFE.endpoint().credential_id()
        );
    }
}
