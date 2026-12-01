//! OpenCode quota provider.
//!
//! Ports the credential resolution and status ladder of `fetchOpenCodeLimits`
//! (`providers/opencode/limits.js`, `goApi.js`, `web.js`).
//!
//! Two lanes exist upstream and only one is a keyring lane here:
//!
//! * **API** — `https://opencode.ai/zen/go/v1/usage` with the Go subscription
//!   key OpenCode writes into its own `auth.json`. That is a credential **file**
//!   (spec §2.1.3), so this build reads the key from
//!   `providers/opencode/apiKey` instead and never touches `auth.json`.
//! * **Web** — an `opencode.ai` session cookie, which the reference scrapes
//!   through TanStack server-function ids and a workspace-id resolution walk.
//!   Those ids are build hashes that change when the site redeploys, and the
//!   probe needs three round trips before it reads a single percentage. A
//!   keyring-lane port that hard-coded them would be a liability, so the **Web**
//!   lane is deliberately out of scope and documented as such.
//!
//! The **local** Go estimate (a ledger read from OpenCode's SQLite store) is
//! opt-in upstream and reads a local store rather than a credential; it is also
//! not ported.
//!
//! What remains is the official usage API, which is the authoritative source
//! the reference itself prefers: `rolling` (session), `weekly` and an optional
//! `monthly`. Both the session and weekly windows are required; a payload
//! missing either is an upstream shape change, so the row reports nothing
//! rather than half a card.

use serde_json::Value;

use super::{
    CredentialLane, LimitProvider, ProbeContext, ProviderFixture, ProviderMeta, hash_key,
    number_or_null, secret_text, status_for_http, transport_status,
};
use crate::limits::provider::{LimitSource, LimitsProvider};
use crate::limits::status::LimitStatus;
use crate::limits::store::Attempt;
use crate::limits::transport::{HttpRequest, ProbeEndpoint};
use crate::limits::window::Window;

const GO_USAGE_URL: &str = "https://opencode.ai/zen/go/v1/usage";

const OPENCODE_ENDPOINT: ProbeEndpoint = ProbeEndpoint {
    provider: "opencode",
    url: GO_USAGE_URL,
    credential: "providers/opencode/apiKey",
};

const FIXTURES: &[ProviderFixture] = &[
    ProviderFixture {
        name: "success",
        status: 200,
        body: r#"{"usage":{"rolling":{"percent":25,"resetsAt":"2026-11-15T17:00:00Z"},"weekly":{"percent":60,"resetsAt":"2026-11-20T00:00:00Z"},"monthly":{"percent":10}}}"#,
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
pub struct OpenCodeProvider;

pub static OPENCODE: OpenCodeProvider = OpenCodeProvider;

/// `[payload key, window kind, windowMinutes]`.
///
/// The rolling window's length is server-configured and absent from the
/// response, so 300 minutes stays an assumption here exactly as it already is in
/// the reference.
const WINDOW_MAP: [(&str, crate::limits::window::WindowKind, u64); 3] = [
    ("rolling", crate::limits::window::WindowKind::Session, 300),
    ("weekly", crate::limits::window::WindowKind::Weekly, 10_080),
    (
        "monthly",
        crate::limits::window::WindowKind::Billing,
        43_200,
    ),
];

/// One window's percentage, or `None` when the entry reports nothing.
///
/// The reference already sends 100 beside `rate-limited`; the status fallback
/// covers a payload that drops the number but keeps the status.
fn window_percent(entry: &Value) -> Option<f64> {
    if !entry.is_object() {
        return None;
    }
    match number_or_null(&entry["percent"]) {
        Some(percent) => Some(percent.clamp(0.0, 100.0)),
        None => (entry["status"].as_str() == Some("rate-limited")).then_some(100.0),
    }
}

/// `parseGoUsage`: the Go account's windows.
///
/// The dollar limits behind these percentages live in a server-side secret and
/// are absent from the response, so `used`/`limit` stay unknown rather than
/// being back-derived from published plan constants — that would invent
/// precision the API never gave us.
pub(crate) fn parse_go_usage(payload: &Value) -> Vec<Window> {
    let Some(usage) = payload.get("usage").filter(|usage| usage.is_object()) else {
        return Vec::new();
    };
    let mut windows = Vec::new();
    for (key, kind, minutes) in WINDOW_MAP {
        let Some(percent) = window_percent(&usage[key]) else {
            continue;
        };
        let mut window = Window::new(kind);
        window.used_percent = Some((percent * 1000.0).round() / 1000.0);
        window.used = None;
        window.limit = None;
        window.resets_at = usage[key]["resetsAt"]
            .as_str()
            .and_then(super::normalise_instant);
        window.window_minutes = Some(minutes);
        windows.push(window);
    }
    // Every Go account has both of these; a payload missing either is a shape
    // change, not a partial account.
    let kinds = windows.iter().map(|window| window.kind).collect::<Vec<_>>();
    if !kinds.contains(&crate::limits::window::WindowKind::Session)
        || !kinds.contains(&crate::limits::window::WindowKind::Weekly)
    {
        return Vec::new();
    }
    windows
}

/// The whole probe.
///
/// A `403` carrying `EntitlementError` is the reference's authoritative "no Go
/// subscription" answer: the key is valid and the account simply has no plan, so
/// the row is `notConfigured` rather than a failure. Any other 403 — a proxy, a
/// WAF, an edge policy — knows nothing about the plan and stays a failure.
fn opencode_row(ctx: &ProbeContext<'_>, token: &str) -> Attempt {
    // The key itself is the identity: upstream provisions exactly one default
    // key per (workspace, user), so two devices on the same account normally
    // hold the same key and collapse into one row.
    let account_key = hash_key(&[
        "opencode",
        format!("go-api:{}", super::sha256_hex(token.as_bytes())).as_str(),
    ]);
    let mut row = LimitsProvider::new("opencode", LimitStatus::Unavailable, LimitSource::Api);
    row.account_key = account_key;
    row.updated_at = Some(ctx.updated_at_iso());
    row.account_label = "Go".to_owned();

    let request = HttpRequest::get("opencode", GO_USAGE_URL)
        .with_header("authorization", format!("Bearer {token}"))
        .with_header("accept", "application/json");
    let response = match ctx.transport.request(&request, ctx.deadline.deadline()) {
        Ok(response) => response,
        Err(failure) => {
            row.status = transport_status(failure);
            return Attempt::new(ctx.meta.apply(row));
        }
    };
    if response.status == 403 {
        if serde_json::from_str::<Value>(&response.body)
            .ok()
            .and_then(|body| body["error"]["type"].as_str().map(str::to_owned))
            .as_deref()
            == Some("EntitlementError")
        {
            row.status = LimitStatus::NotConfigured;
            return Attempt::new(ctx.meta.apply(row));
        }
        row.status = LimitStatus::Unavailable;
        return Attempt::new(ctx.meta.apply(row));
    }
    if !response.is_success() {
        row.status = status_for_http(response.status);
        return Attempt::new(ctx.meta.apply(row));
    }
    let Ok(payload) = serde_json::from_str::<Value>(&response.body) else {
        return Attempt::new(ctx.meta.apply(row));
    };
    let windows = parse_go_usage(&payload);
    if windows.is_empty() {
        return Attempt::new(ctx.meta.apply(row));
    }
    row.status = LimitStatus::Ok;
    row.windows = windows;
    Attempt::new(ctx.meta.apply(row))
}

impl LimitProvider for OpenCodeProvider {
    fn id(&self) -> &'static str {
        "opencode"
    }

    fn credential_lane(&self) -> CredentialLane {
        CredentialLane::fixed("api", LimitSource::Api, "providers/opencode/apiKey")
    }

    fn endpoint(&self) -> ProbeEndpoint {
        OPENCODE_ENDPOINT
    }

    fn normalize(&self, payload: &Value, meta: &ProviderMeta) -> Option<Attempt> {
        let windows = parse_go_usage(payload);
        if windows.is_empty() {
            return None;
        }
        let mut row = LimitsProvider::new("opencode", LimitStatus::Ok, LimitSource::Api);
        row.windows = windows;
        row.account_label = "Go".to_owned();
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
            opencode_row(ctx, &token)
        });
        vec![attempt]
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::limits::providers::testkit::Harness;
    use crate::limits::window::WindowKind;

    const KEY: &str = "sk-opencode-go-key";

    fn harness(responses: Vec<(u16, String)>) -> Harness {
        Harness::new(&[("providers/opencode/apiKey", KEY)], responses)
    }

    const USAGE: &str = r#"{"usage":{"rolling":{"percent":25,"resetsAt":"2026-11-15T17:00:00Z"},"weekly":{"percent":60,"resetsAt":"2026-11-20T00:00:00Z"},"monthly":{"percent":10}}}"#;

    #[test]
    fn the_go_api_maps_session_weekly_and_monthly() {
        let windows = parse_go_usage(&serde_json::from_str(USAGE).expect("json"));
        assert_eq!(windows.len(), 3);
        assert_eq!(windows[0].kind, WindowKind::Session);
        assert_eq!(windows[0].used_percent, Some(25.0));
        assert_eq!(windows[0].window_minutes, Some(300));
        assert_eq!(
            windows[0].resets_at.as_deref(),
            Some("2026-11-15T17:00:00Z")
        );
        assert_eq!(windows[1].kind, WindowKind::Weekly);
        assert_eq!(windows[1].window_minutes, Some(10_080));
        assert_eq!(windows[2].kind, WindowKind::Billing);
        assert_eq!(windows[2].window_minutes, Some(43_200));
    }

    #[test]
    fn the_dollar_limits_stay_unknown_rather_than_back_derived() {
        let windows = parse_go_usage(&serde_json::from_str(USAGE).expect("json"));
        for window in &windows {
            assert_eq!(window.used, None);
            assert_eq!(window.limit, None);
        }
    }

    #[test]
    fn a_missing_session_or_weekly_window_reports_nothing() {
        let only_weekly: Value =
            serde_json::from_str(r#"{"usage":{"weekly":{"percent":10}}}"#).expect("json");
        assert!(parse_go_usage(&only_weekly).is_empty());
        let only_rolling: Value =
            serde_json::from_str(r#"{"usage":{"rolling":{"percent":10}}}"#).expect("json");
        assert!(parse_go_usage(&only_rolling).is_empty());
        assert!(parse_go_usage(&serde_json::from_str("{}").expect("json")).is_empty());
    }

    #[test]
    fn a_rate_limited_status_without_a_percentage_reads_full() {
        let windows = parse_go_usage(
            &serde_json::from_str(
                r#"{"usage":{"rolling":{"status":"rate-limited"},"weekly":{"percent":5}}}"#,
            )
            .expect("json"),
        );
        assert_eq!(windows[0].used_percent, Some(100.0));
    }

    #[test]
    fn the_api_window_is_ok_and_labelled_go() {
        let context = harness(vec![(200, USAGE.to_owned())]);
        let attempts = OPENCODE.probe_accounts(&context.context());
        let row = &attempts[0].provider;
        assert_eq!(row.status, LimitStatus::Ok);
        assert_eq!(row.source, LimitSource::Api);
        assert_eq!(row.account_label, "Go");
        assert_eq!(row.windows.len(), 3);
    }

    #[test]
    fn an_entitlement_error_is_not_configured_rather_than_a_failure() {
        let context = harness(vec![(
            403,
            r#"{"error":{"type":"EntitlementError","message":"no go subscription"}}"#.to_owned(),
        )]);
        let attempts = OPENCODE.probe_accounts(&context.context());
        assert_eq!(attempts[0].provider.status, LimitStatus::NotConfigured);
    }

    #[test]
    fn a_plain_403_stays_a_failure() {
        let context = harness(vec![(403, r#"{"error":{"type":"forbidden"}}"#.to_owned())]);
        let attempts = OPENCODE.probe_accounts(&context.context());
        assert_eq!(attempts[0].provider.status, LimitStatus::Unavailable);
    }

    #[test]
    fn a_rejected_key_is_unauthorized() {
        let context = harness(vec![(401, "{}".to_owned())]);
        let attempts = OPENCODE.probe_accounts(&context.context());
        assert_eq!(attempts[0].provider.status, LimitStatus::Unauthorized);
        assert_eq!(
            attempts[0].provider.account_key,
            hash_key(&[
                "opencode",
                format!("go-api:{}", super::super::sha256_hex(KEY.as_bytes())).as_str()
            ])
        );
    }

    #[test]
    fn a_429_is_rate_limited() {
        let context = harness(vec![(429, "{}".to_owned())]);
        let attempts = OPENCODE.probe_accounts(&context.context());
        assert_eq!(attempts[0].provider.status, LimitStatus::SourceRateLimited);
    }

    #[test]
    fn a_missing_key_makes_no_request() {
        let context = Harness::new(&[], vec![(200, USAGE.to_owned())]);
        let attempts = OPENCODE.probe_accounts(&context.context());
        assert_eq!(attempts[0].provider.status, LimitStatus::NotConfigured);
        assert!(context.transport.recorded_requests().is_empty());
    }

    #[test]
    fn the_identity_does_not_hash_the_plain_key() {
        // The identity is a digest of the key, never the key itself.
        let context = harness(vec![(200, USAGE.to_owned())]);
        let attempts = OPENCODE.probe_accounts(&context.context());
        let key = &attempts[0].provider.account_key;
        assert!(key.starts_with("sha256:"));
        assert!(!key.contains(KEY));
    }

    #[test]
    fn no_row_or_debug_output_carries_the_key() {
        let context = harness(vec![(200, USAGE.to_owned())]);
        let attempts = OPENCODE.probe_accounts(&context.context());
        assert!(
            !serde_json::to_string(&attempts[0].provider)
                .expect("json")
                .contains(KEY)
        );
        assert!(!format!("{:?}", attempts[0]).contains(KEY));
    }

    #[test]
    fn the_lane_and_endpoint_agree() {
        assert_eq!(OPENCODE.endpoint().provider, "opencode");
        assert_eq!(
            OPENCODE.credential_lane().credential_id("opencode"),
            OPENCODE.endpoint().credential_id()
        );
    }
}
