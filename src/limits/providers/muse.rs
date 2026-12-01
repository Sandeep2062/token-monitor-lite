//! Muse quota provider.
//!
//! Ports the **web** half of `fetchMuseLimits` (`providers/muse/webLimits.js`):
//! a pasted `muse.ai` cookie reads the subscription's weekly usage from a
//! Next.js server action.
//!
//! **Deliberately reduced.** The reference first tries a `muse usage --json` CLI
//! (a subprocess probe, spec §2.1.5) and, for the web lane, scans the site's
//! JavaScript chunks to discover a build-hashed server-action id before it can
//! POST. Both are liabilities: an argv this application has no business running,
//! and an id that changes on every deploy. This lane therefore does not
//! discover the action id. A saved cookie whose action id is not supplied reports
//! `unsupported`; there is nothing honest to read without it.
//!
//! That leaves a lane that validates a cookie and says, plainly, that the quota
//! needs a piece this build will not scrape.

use serde_json::Value;

use super::{
    CredentialLane, LimitProvider, ProbeContext, ProviderFixture, ProviderMeta, clean_secret,
    hash_key, number_or_null, secret_text, transport_status,
};
use crate::limits::provider::{LimitSource, LimitsProvider};
use crate::limits::status::LimitStatus;
use crate::limits::store::Attempt;
use crate::limits::transport::{HttpRequest, ProbeEndpoint};
use crate::limits::window::{Window, WindowKind, WindowMetric};

const ORIGIN: &str = "https://muse.ai";
const HOST: &str = "muse.ai";

const ENDPOINT: ProbeEndpoint = ProbeEndpoint {
    provider: "muse",
    url: "https://muse.ai/",
    credential: "providers/muse/webCookie",
};

const FIXTURES: &[ProviderFixture] = &[
    ProviderFixture {
        name: "success",
        status: 200,
        body: "1:[{\"success\":true,\"subscription\":{\"usage\":{\"percentUsed\":42,\"resetsAt\":1794744000},\"topupBalance\":2500000,\"topupTotal\":5000000,\"tier\":{\"name\":\"Pro\"}}}]",
    },
    ProviderFixture {
        name: "unauthorized",
        status: 401,
        body: "{}",
    },
    ProviderFixture {
        name: "malformed",
        status: 200,
        body: "",
    },
];

/// `normalizeMuseWebCookieHeader`: every pair valid, or nothing.
pub fn muse_web_cookie(value: &str) -> String {
    let raw = clean_secret(value);
    let raw = raw
        .strip_prefix("Cookie:")
        .or_else(|| raw.strip_prefix("cookie:"))
        .map(str::trim)
        .unwrap_or(raw.as_str());
    let pairs = super::cookie_pairs(raw);
    super::cookie_header(&pairs)
}

/// The first `subscription` on a `success: true` row, searching array elements.
fn find_subscription(row: &Value) -> Option<Value> {
    if row.get("success").and_then(Value::as_bool) == Some(true)
        && let Some(subscription) = row.get("subscription")
    {
        return Some(subscription.clone());
    }
    row.as_array()
        .and_then(|items| items.iter().find_map(find_subscription))
}

/// `parseMuseWebSubscription`: the weekly usage and top-up from a Flight stream.
///
/// Re-exported so a recorded payload can still be mapped by a test, even though
/// the probe does not fetch one.
pub fn parse_web_subscription(text: &str) -> Option<(String, Vec<Window>)> {
    let mut subscription = None;
    for line in text.lines() {
        let Some((_, rest)) = line.split_once(':') else {
            continue;
        };
        let Ok(row) = serde_json::from_str::<Value>(rest.trim()) else {
            continue;
        };
        // A Flight row's value is sometimes the object and sometimes an array of
        // them, depending on the chunk boundary it fell on.
        let Some(found) = find_subscription(&row) else {
            continue;
        };
        subscription = Some(found);
    }
    let subscription = subscription?;
    let percent =
        number_or_null(&subscription["usage"]["percentUsed"]).filter(|percent| *percent >= 0.0)?;
    let resets = number_or_null(&subscription["usage"]["resetsAt"])?;
    if resets <= 0.0 {
        return None;
    }
    let resets_at = chrono::DateTime::from_timestamp(resets as i64, 0)
        .map(|instant| instant.to_rfc3339_opts(chrono::SecondsFormat::Millis, true))?;
    let mut windows = Vec::new();
    let mut weekly = Window::new(WindowKind::Weekly);
    weekly.label = Some("Weekly".to_owned());
    weekly.used_percent = Some(percent.clamp(0.0, 100.0));
    weekly.window_minutes = Some(10_080);
    weekly.resets_at = Some(resets_at);
    windows.push(weekly);
    // Top-ups are micro-dollars, not raw token counts or part of the weekly quota.
    let (topup_balance, topup_total) = (
        number_or_null(&subscription["topupBalance"]),
        number_or_null(&subscription["topupTotal"]),
    );
    if let (Some(balance), Some(total)) = (topup_balance, topup_total)
        && balance >= 0.0
        && total > 0.0
    {
        let mut topup = Window::new(WindowKind::Billing);
        topup.metric = Some(WindowMetric::Credits);
        topup.label = Some("Additional balance".to_owned());
        topup.remaining = Some(balance / 1_000_000.0);
        topup.currency = Some("USD".to_owned());
        topup.show_meter = false;
        windows.push(topup);
    }
    let plan = subscription
        .get("tier")
        .and_then(|tier| tier.get("name"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    Some((plan, windows))
}

fn request(cookie: &str) -> HttpRequest {
    HttpRequest::get("muse", ORIGIN)
        .allow_host(HOST)
        .with_header("cookie", cookie.to_owned())
        .with_header("accept", "text/html")
}

fn muse_row(ctx: &ProbeContext<'_>, cookie: &str) -> Attempt {
    let mut row = LimitsProvider::new("muse", LimitStatus::Unavailable, LimitSource::Web);
    // No portable account identity is present in this lane, so the cookie's
    // digest is the only key, and it never exposes the cookie.
    row.account_key = hash_key(&["muse", cookie]);
    row.account_label = "Muse (Meta)".to_owned();
    row.updated_at = Some(ctx.updated_at_iso());

    let response = match ctx
        .transport
        .request(&request(cookie), ctx.deadline.deadline())
    {
        Ok(response) => response,
        Err(failure) => {
            row.status = transport_status(failure);
            return Attempt::new(ctx.meta.apply(row));
        }
    };
    if response.status == 401 || response.status == 403 {
        row.status = LimitStatus::Unauthorized;
        return Attempt::new(ctx.meta.apply(row));
    }
    if !response.is_success() {
        row.status = LimitStatus::Unavailable;
        return Attempt::new(ctx.meta.apply(row));
    }
    // The page proves nothing about quota: the numbers live behind a
    // build-hashed server action this lane will not scrape.
    row.status = LimitStatus::Unsupported;
    Attempt::new(ctx.meta.apply(row))
}

impl LimitProvider for MuseProvider {
    fn id(&self) -> &'static str {
        "muse"
    }

    fn credential_lane(&self) -> CredentialLane {
        CredentialLane::fixed("web", LimitSource::Web, "providers/muse/webCookie")
    }

    fn endpoint(&self) -> ProbeEndpoint {
        ENDPOINT
    }

    /// The page is HTML, so a live payload maps to nothing; the Flight mapping
    /// lives in [`parse_web_subscription`] for fixtures.
    /// Maps a recorded Flight payload. The live probe never fetches one (the
    /// server-action id is not scraped), so this exists to keep the mapping
    /// shape testable; a live page payload maps to nothing.
    fn normalize(&self, payload: &Value, meta: &ProviderMeta) -> Option<Attempt> {
        let text = payload.as_str().unwrap_or("");
        let mut row = LimitsProvider::new("muse", LimitStatus::Unverified, LimitSource::Web);
        row.account_label = "Muse (Meta)".to_owned();
        // A string payload is the Flight stream; an object is the unwrapped
        // subscription, re-framed as one line so the same parser reads it.
        let parsed = if payload.is_string() {
            parse_web_subscription(text)
        } else if let Some(found) = payload.as_object() {
            let synthetic = format!("0:{}", Value::Object(found.clone()));
            parse_web_subscription(&synthetic)
        } else {
            None
        }?;
        row.plan_label = parsed.0;
        row.windows = parsed.1;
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
                let cookie = muse_web_cookie(&raw);
                if cookie.is_empty() {
                    return super::failure(
                        self.id(),
                        LimitStatus::Unavailable,
                        lane.source,
                        ctx.meta,
                    );
                }
                muse_row(ctx, &cookie)
            },
        )]
    }
}

#[derive(Clone, Copy, Debug, Default)]
pub struct MuseProvider;

pub static MUSE: MuseProvider = MuseProvider;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::limits::providers::testkit::Harness;

    const COOKIE: &str = "muse_session=abc; _ga=drop";
    const FLIGHT: &str = "1:[{\"success\":true,\"subscription\":{\"usage\":{\"percentUsed\":42,\"resetsAt\":1794744000},\"topupBalance\":2500000,\"topupTotal\":5000000,\"tier\":{\"name\":\"Pro\"}}}]";

    fn harness(responses: Vec<(u16, String)>) -> Harness {
        Harness::new(&[("providers/muse/webCookie", COOKIE)], responses)
    }

    #[test]
    fn the_cookie_keeps_every_valid_pair() {
        assert_eq!(muse_web_cookie("a=1; b=2"), "a=1; b=2");
        assert_eq!(muse_web_cookie("a=1; bad"), "");
    }

    #[test]
    fn the_flight_stream_maps_a_weekly_window_and_a_topup() {
        let (plan, windows) = parse_web_subscription(FLIGHT).expect("parsed");
        assert_eq!(plan, "Pro");
        assert_eq!(windows.len(), 2);
        assert_eq!(windows[0].kind, WindowKind::Weekly);
        assert_eq!(windows[0].used_percent, Some(42.0));
        assert_eq!(
            windows[0].resets_at.as_deref(),
            Some("2026-11-15T12:00:00.000Z")
        );
        // Micro-dollars become dollars, and a top-up has no meter.
        assert_eq!(windows[1].remaining, Some(2.5));
        assert!(!windows[1].show_meter);
    }

    #[test]
    fn a_stream_without_a_subscription_row_reports_nothing() {
        assert!(parse_web_subscription("1:[{\"success\":false}]").is_none());
        assert!(parse_web_subscription("").is_none());
    }

    #[test]
    fn a_valid_cookie_is_unsupported_because_the_action_id_is_not_scraped() {
        let context = harness(vec![(200, "<html></html>".to_owned())]);
        let attempts = MUSE.probe_accounts(&context.context());
        assert_eq!(attempts[0].provider.status, LimitStatus::Unsupported);
    }

    #[test]
    fn a_rejected_cookie_is_unauthorized() {
        let context = harness(vec![(401, "{}".to_owned())]);
        let attempts = MUSE.probe_accounts(&context.context());
        assert_eq!(attempts[0].provider.status, LimitStatus::Unauthorized);
    }

    #[test]
    fn the_only_request_goes_to_the_muse_origin() {
        let context = harness(vec![(200, "<html></html>".to_owned())]);
        MUSE.probe_accounts(&context.context());
        for (_, url) in context.transport.recorded_requests() {
            assert_eq!(url, "https://muse.ai");
        }
    }

    #[test]
    fn a_missing_cookie_makes_no_request() {
        let context = Harness::new(&[], vec![(200, "<html></html>".to_owned())]);
        let attempts = MUSE.probe_accounts(&context.context());
        assert_eq!(attempts[0].provider.status, LimitStatus::NotConfigured);
        assert!(context.transport.recorded_requests().is_empty());
    }

    #[test]
    fn no_row_or_debug_output_carries_the_cookie() {
        let context = harness(vec![(200, "<html></html>".to_owned())]);
        let attempts = MUSE.probe_accounts(&context.context());
        assert!(
            !serde_json::to_string(&attempts[0].provider)
                .expect("json")
                .contains("abc")
        );
        assert!(!format!("{:?}", attempts[0]).contains("abc"));
    }

    #[test]
    fn the_lane_and_endpoint_agree() {
        assert_eq!(MUSE.endpoint().provider, "muse");
        assert_eq!(
            MUSE.credential_lane().credential_id("muse"),
            MUSE.endpoint().credential_id()
        );
    }
}
