//! Zed quota provider.
//!
//! Ports `fetchZedLimits` (`providers/zed/limits.js`): a pasted
//! `dashboard.zed.dev` session cookie reads the cloud billing usage, with the
//! subscription read only enriching the plan label and reset.
//!
//! **Origin.** Requests go to `cloud.zed.dev` only. Zed's dashboard lives on
//! `dashboard.zed.dev`, but the cookie is sent to the API host, so the lane
//! allowlists exactly that one host and nothing else — a header copied from any
//! other site still has to name `zed.session` to be forwarded at all, and is
//! still only ever sent to `cloud.zed.dev`.
//!
//! **Status.** This lane is documented by the reference but never corroborated
//! against a live account, so a successful read reports `unverified` rather than
//! `ok`: it carries real quota, and says so in the status.

use serde_json::Value;

use super::{
    CookiePair, CredentialLane, LimitProvider, ProbeContext, ProviderFixture, ProviderMeta,
    cookie_header, cookie_pairs, cookie_value, filter_cookie_header, hash_key, instant_from_value,
    number_or_null, secret_text, status_for_http, transport_status,
};
use crate::limits::provider::{LimitSource, LimitsProvider};
use crate::limits::status::LimitStatus;
use crate::limits::store::Attempt;
use crate::limits::transport::{HttpRequest, ProbeEndpoint};
use crate::limits::window::{Window, WindowKind};

const USAGE_URL: &str = "https://cloud.zed.dev/frontend/billing/usage";
const SUBSCRIPTION_URL: &str = "https://cloud.zed.dev/frontend/billing/subscriptions/current";
const API_HOST: &str = "cloud.zed.dev";

/// The namespaced session cookie. Requiring it prevents a header copied from
/// any other site from ever being sent to `cloud.zed.dev`; the Cloudflare
/// helpers ride along only when present.
const SESSION_COOKIE: &str = "zed.session";
const FORWARDED: &[&str] = &[SESSION_COOKIE, "c15t", "__cf_bm", "cf_clearance"];

const ENDPOINT: ProbeEndpoint = ProbeEndpoint {
    provider: "zed",
    url: USAGE_URL,
    credential: "providers/zed/cookie",
};

const FIXTURES: &[ProviderFixture] = &[
    ProviderFixture {
        name: "success",
        status: 200,
        body: r#"{"plan":"token_based_pro","current_usage":{"token_spend":{"spend_in_cents":1250,"limit_in_cents":5000,"updated_at":"2026-11-15T10:00:00Z"},"edit_predictions":{"used":10,"limit":100}}}"#,
    },
    ProviderFixture {
        name: "subscription",
        status: 200,
        body: r#"{"subscription":{"name":"token_based_pro","period":{"end_at":"2026-12-01T00:00:00Z"}}}"#,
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

/// Normalise a pasted Zed cookie header, keeping only the forwarded names.
///
/// `zedCookie` upstream: an empty result is "not a Zed session".
pub fn zed_cookie(value: &str) -> String {
    cookie_header(&filter_cookie_header(value, FORWARDED, &[SESSION_COOKIE]))
}

/// `formatPlanLabel`: `token_based_pro` reads as `Token Based Pro`.
fn plan_label(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let cleaned = trimmed
        .strip_prefix("token_based_")
        .unwrap_or(trimmed)
        .replace(['_', '-'], " ");
    let collapsed = cleaned.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut out = String::new();
    let mut capitalise = true;
    for character in collapsed.chars().take(32) {
        if capitalise {
            out.extend(character.to_uppercase());
            capitalise = false;
        } else {
            out.push(character);
        }
        if character == ' ' {
            capitalise = true;
        }
    }
    out
}

/// A non-negative finite number, or `None`.
fn non_negative(value: &Value) -> Option<f64> {
    number_or_null(value).filter(|found| *found >= 0.0)
}

fn instant(value: &Value) -> Option<String> {
    instant_from_value(value)
}

/// `parseSubscription`: the plan label and the period end.
fn subscription_label(body: &Value) -> (String, Option<String>) {
    let Some(subscription) = body.get("subscription").filter(|value| value.is_object()) else {
        return (String::new(), None);
    };
    let label = subscription
        .get("name")
        .and_then(Value::as_str)
        .map(plan_label)
        .unwrap_or_default();
    let resets = subscription
        .get("period")
        .and_then(|period| period.get("end_at"))
        .and_then(instant);
    (label, resets)
}

/// `parseEditPredictionsWindow`: an unlimited allowance, a metered one, or none.
fn edit_predictions_window(usage: &Value) -> Option<Window> {
    let input = usage.get("edit_predictions")?;
    if !input.is_object() || !input.as_object()?.contains_key("limit") {
        return None;
    }
    let mut window = Window::new(WindowKind::Billing);
    window.limit_id = Some("zed.edit-predictions".to_owned());
    window.label = Some("Edit Predictions".to_owned());
    window.reset_description = Some(String::new());
    if input.get("limit").is_some_and(Value::is_null) {
        // A null limit is the reference's "unlimited", an answer rather than an
        // absent meter.
        window.detail = Some("Unlimited".to_owned());
        window.show_meter = false;
        return Some(window);
    }
    let used = non_negative(&input["used"])?;
    let limit = non_negative(&input["limit"])?;
    if limit <= 0.0 {
        return None;
    }
    let remaining = non_negative(&input["remaining"]).unwrap_or((limit - used).max(0.0));
    window.used = Some(used);
    window.limit = Some(limit);
    window.remaining = Some(remaining);
    window.used_percent = Some(((used / limit) * 100.0).min(100.0));
    window.show_meter = true;
    Some(window)
}

/// `parseZedBillingUsage`: the token-spend and edit-prediction windows.
///
/// Returns `None` when the payload is not a billing response or carries no
/// usable window: a shape change must not become a zero bar.
pub fn parse_zed_usage(
    body: &Value,
    subscription: Option<&Value>,
) -> Option<(String, Vec<Window>)> {
    let usage = body
        .get("current_usage")
        .filter(|value| value.is_object())?;
    let (sub_label, resets_at) = subscription.map(subscription_label).unwrap_or_default();
    let plan = if sub_label.is_empty() {
        body.get("plan").and_then(Value::as_str).map(plan_label)
    } else {
        Some(sub_label)
    }
    .unwrap_or_default();

    let mut windows = Vec::new();
    if let Some(token_spend) = usage.get("token_spend").filter(|value| value.is_object()) {
        let spend_cents = non_negative(&usage["token_spend_in_cents"])
            .or_else(|| non_negative(&token_spend["spend_in_cents"]));
        let limit_cents = non_negative(&token_spend["limit_in_cents"]);
        if let (Some(spend_cents), Some(limit_cents)) = (spend_cents, limit_cents)
            && limit_cents > 0.0
        {
            let used = spend_cents / 100.0;
            let limit = limit_cents / 100.0;
            let mut window = Window::new(WindowKind::Billing);
            window.limit_id = Some("zed.token-spend".to_owned());
            window.label = Some("Token Spend".to_owned());
            window.used = Some(used);
            window.limit = Some(limit);
            window.remaining = Some((limit - used).max(0.0));
            window.used_percent = Some(((spend_cents / limit_cents) * 100.0).min(100.0));
            window.currency = Some("USD".to_owned());
            window.resets_at = resets_at.clone();
            window.show_meter = true;
            windows.push(window);
        }
    }
    if let Some(window) = edit_predictions_window(usage) {
        windows.push(window);
    }
    if windows.is_empty() {
        return None;
    }
    Some((plan, windows))
}

/// The account seed: the session cookie's value, else the whole header.
fn account_seed(cookie: &str) -> String {
    let pairs: Vec<CookiePair> = cookie_pairs(cookie);
    cookie_value(&pairs, SESSION_COOKIE)
        .map(str::to_owned)
        .unwrap_or_else(|| cookie.to_owned())
}

fn request(url: &str, provider: &'static str, cookie: &str) -> HttpRequest {
    // The list is the one API host this lane talks to. `permits` then refuses
    // anything else before dispatch.
    HttpRequest::get(provider, url)
        .allow_host(API_HOST)
        .with_header("cookie", cookie.to_owned())
        .with_header("accept", "application/json, text/plain, */*")
        .with_header("accept-language", "en-US,en;q=0.9")
}

fn zed_row(ctx: &ProbeContext<'_>, cookie: &str) -> Attempt {
    let account_key = hash_key(&["zed", account_seed(cookie).as_str()]);
    let mut row = LimitsProvider::new("zed", LimitStatus::Unavailable, LimitSource::Web);
    row.account_key = account_key;
    row.updated_at = Some(ctx.updated_at_iso());

    let usage = match ctx
        .transport
        .request(&request(USAGE_URL, "zed", cookie), ctx.deadline.deadline())
    {
        Ok(response) => response,
        Err(failure) => {
            row.status = transport_status(failure);
            return Attempt::new(ctx.meta.apply(row));
        }
    };
    if !usage.is_success() {
        row.status = status_for_http(usage.status);
        return Attempt::new(ctx.meta.apply(row));
    }
    // The subscription only enriches the label and the reset, so its failure is
    // not the lane's failure.
    let subscription = ctx
        .transport
        .request(
            &request(SUBSCRIPTION_URL, "zed", cookie),
            ctx.deadline.deadline(),
        )
        .ok()
        .filter(|response| response.is_success())
        .and_then(|response| serde_json::from_str::<Value>(&response.body).ok());

    let Ok(body) = serde_json::from_str::<Value>(&usage.body) else {
        return Attempt::new(ctx.meta.apply(row));
    };
    let Some((plan, windows)) = parse_zed_usage(&body, subscription.as_ref()) else {
        return Attempt::new(ctx.meta.apply(row));
    };
    row.plan_label = plan;
    row.windows = windows;
    // A reading from a lane nobody has corroborated against a live account is
    // shown, and marked, rather than presented as confirmed.
    row.status = LimitStatus::Unverified;
    Attempt::new(ctx.meta.apply(row))
}

impl LimitProvider for ZedProvider {
    fn id(&self) -> &'static str {
        "zed"
    }

    fn credential_lane(&self) -> CredentialLane {
        CredentialLane::fixed("web", LimitSource::Web, "providers/zed/cookie")
    }

    fn endpoint(&self) -> ProbeEndpoint {
        ENDPOINT
    }

    fn normalize(&self, payload: &Value, meta: &ProviderMeta) -> Option<Attempt> {
        let (plan, windows) = parse_zed_usage(payload, None)?;
        let mut row = LimitsProvider::new("zed", LimitStatus::Unverified, LimitSource::Web);
        row.plan_label = plan;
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
                let cookie = zed_cookie(&raw);
                if cookie.is_empty() {
                    // A header without `zed.session` is not a Zed session.
                    return super::failure(
                        self.id(),
                        LimitStatus::Unavailable,
                        lane.source,
                        ctx.meta,
                    );
                }
                zed_row(ctx, &cookie)
            },
        )]
    }
}

#[derive(Clone, Copy, Debug, Default)]
pub struct ZedProvider;

pub static ZED: ZedProvider = ZedProvider;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::limits::providers::testkit::Harness;

    const COOKIE: &str = "zed.session=abc123; _ga=drop; __cf_bm=keep";

    fn harness(responses: Vec<(u16, String)>) -> Harness {
        Harness::new(&[("providers/zed/cookie", COOKIE)], responses)
    }

    const USAGE: &str = r#"{"plan":"token_based_pro","current_usage":{"token_spend":{"spend_in_cents":1250,"limit_in_cents":5000,"updated_at":"2026-11-15T10:00:00Z"},"edit_predictions":{"used":10,"limit":100}}}"#;
    const SUB: &str = r#"{"subscription":{"name":"token_based_business","period":{"end_at":"2026-12-01T00:00:00Z"}}}"#;

    #[test]
    fn only_the_forwarded_cookies_survive() {
        assert_eq!(
            zed_cookie("zed.session=abc; _ga=drop; __cf_bm=keep"),
            "zed.session=abc; __cf_bm=keep"
        );
        // No namespaced session cookie: not a Zed session at all.
        assert_eq!(zed_cookie("_ga=drop; token=1"), "");
        assert_eq!(zed_cookie("Cookie: zed.session=abc"), "zed.session=abc");
    }

    #[test]
    fn the_plan_label_is_words_not_an_enum() {
        assert_eq!(plan_label("token_based_pro"), "Pro");
        assert_eq!(plan_label("pro_plus"), "Pro Plus");
        assert_eq!(plan_label(""), "");
    }

    #[test]
    fn token_spend_is_dollars_and_edit_predictions_is_metered() {
        let body: Value = serde_json::from_str(USAGE).expect("json");
        let (plan, windows) = parse_zed_usage(&body, None).expect("windows");
        assert_eq!(plan, "Pro");
        assert_eq!(windows.len(), 2);
        let spend = &windows[0];
        assert_eq!(spend.used, Some(12.5));
        assert_eq!(spend.limit, Some(50.0));
        assert_eq!(spend.used_percent, Some(25.0));
        assert_eq!(spend.currency.as_deref(), Some("USD"));
        assert_eq!(spend.label.as_deref(), Some("Token Spend"));
        let predictions = &windows[1];
        assert_eq!(predictions.used_percent, Some(10.0));
        assert!(predictions.show_meter);
    }

    #[test]
    fn an_unlimited_edit_prediction_allowance_is_an_answer_not_a_zero_bar() {
        let body: Value = serde_json::from_str(
            r#"{"current_usage":{"edit_predictions":{"limit":null,"used":10}}}"#,
        )
        .expect("json");
        let (_, windows) = parse_zed_usage(&body, None).expect("windows");
        assert_eq!(windows[0].detail.as_deref(), Some("Unlimited"));
        assert!(!windows[0].show_meter);
    }

    #[test]
    fn the_subscription_names_the_plan_and_the_reset() {
        let usage: Value = serde_json::from_str(USAGE).expect("json");
        let sub: Value = serde_json::from_str(SUB).expect("json");
        let (plan, windows) = parse_zed_usage(&usage, Some(&sub)).expect("windows");
        assert_eq!(plan, "Business");
        assert_eq!(
            windows[0].resets_at.as_deref(),
            Some("2026-12-01T00:00:00.000Z")
        );
    }

    #[test]
    fn a_usage_payload_without_windows_is_not_a_zero_bar() {
        assert!(parse_zed_usage(&serde_json::json!({}), None).is_none());
        assert!(parse_zed_usage(&serde_json::json!({"current_usage":{}}), None).is_none());
    }

    #[test]
    fn a_successful_read_is_unverified_not_ok() {
        let context = harness(vec![(200, USAGE.to_owned()), (200, SUB.to_owned())]);
        let attempts = ZED.probe_accounts(&context.context());
        let row = &attempts[0].provider;
        assert_eq!(row.status, LimitStatus::Unverified);
        assert_eq!(row.source, LimitSource::Web);
        assert_eq!(row.plan_label, "Business");
        assert!(row.status.carries_quota());
    }

    #[test]
    fn a_subscription_failure_leaves_the_usage_reading_intact() {
        let context = harness(vec![(200, USAGE.to_owned()), (500, "{}".to_owned())]);
        let attempts = ZED.probe_accounts(&context.context());
        assert_eq!(attempts[0].provider.status, LimitStatus::Unverified);
        assert_eq!(attempts[0].provider.plan_label, "Pro");
    }

    #[test]
    fn a_rejected_cookie_is_unauthorized() {
        let context = harness(vec![(401, "{}".to_owned())]);
        let attempts = ZED.probe_accounts(&context.context());
        assert_eq!(attempts[0].provider.status, LimitStatus::Unauthorized);
    }

    #[test]
    fn a_header_that_is_not_a_zed_session_makes_no_request() {
        let context = Harness::new(
            &[("providers/zed/cookie", "_ga=1; other=2")],
            vec![(200, USAGE.to_owned())],
        );
        let attempts = ZED.probe_accounts(&context.context());
        assert_eq!(attempts[0].provider.status, LimitStatus::Unavailable);
        assert!(context.transport.recorded_requests().is_empty());
    }

    #[test]
    fn a_missing_cookie_makes_no_request() {
        let context = Harness::new(&[], vec![(200, USAGE.to_owned())]);
        let attempts = ZED.probe_accounts(&context.context());
        assert_eq!(attempts[0].provider.status, LimitStatus::NotConfigured);
        assert!(context.transport.recorded_requests().is_empty());
    }

    #[test]
    fn every_request_is_pinned_to_the_api_origin() {
        let context = harness(vec![(200, USAGE.to_owned()), (200, SUB.to_owned())]);
        ZED.probe_accounts(&context.context());
        for (_, url) in context.transport.recorded_requests() {
            assert!(
                url.starts_with("https://cloud.zed.dev/"),
                "unexpected origin {url}"
            );
        }
    }

    #[test]
    fn the_identity_does_not_hash_the_plain_cookie() {
        let context = harness(vec![(200, USAGE.to_owned()), (200, SUB.to_owned())]);
        let attempts = ZED.probe_accounts(&context.context());
        let key = &attempts[0].provider.account_key;
        assert!(key.starts_with("sha256:"));
        assert!(!key.contains("abc123"));
        assert!(
            !serde_json::to_string(&attempts[0].provider)
                .expect("json")
                .contains("abc123")
        );
        assert!(!format!("{:?}", attempts[0]).contains("abc123"));
    }

    #[test]
    fn the_lane_and_endpoint_agree() {
        assert_eq!(ZED.endpoint().provider, "zed");
        assert_eq!(
            ZED.credential_lane().credential_id("zed"),
            ZED.endpoint().credential_id()
        );
    }
}
