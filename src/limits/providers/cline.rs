//! Cline / ClinePass quota provider.
//!
//! Ports `fetchClineLimits` (`providers/cline/limits.js`): the ClinePass usage
//! windows at `/api/v1/users/me/plan/usage-limits`, the account credit at
//! `/api/v1/users/{id}/balance`, and the month's dollar spend at
//! `/api/v1/users/{id}/usages/daily`.
//!
//! **Cline-owned credentials are read-only and are never refreshed.** Cline
//! rotates its own access and refresh token on every credential change and
//! writes the result back into its `settings/providers.json`; a probe that
//! exchanged the refresh token would leave Cline holding one the server has
//! retired. So a stored sign-in is used exactly as it stands, a rejected token is
//! reported as `unauthorized`, and nothing here writes a credential.
//!
//! Only the configured key is a keyring lane (spec §2.1.3: no credential file
//! reading), so the `providers.json` discovery lane is deliberately not ported.
//! A rejected configured key is `unauthorized` and never switches to another
//! account, because there is no other account to switch to.
//!
//! The free-tier allowance (`cline-free/*`) has no read surface at all — its cap
//! appears only in the body of a 429 — so the windows here are the subscription's.

use serde_json::Value;

use super::{
    CredentialLane, LimitProvider, ProbeContext, ProviderFixture, ProviderMeta, hash_key,
    number_or_null, percent_round3, secret_text, status_for_http, transport_status,
};
use crate::limits::provider::{LimitSource, LimitsProvider};
use crate::limits::status::LimitStatus;
use crate::limits::store::Attempt;
use crate::limits::transport::{HttpRequest, ProbeEndpoint, ProbeResponse};
use crate::limits::window::{Window, WindowKind, WindowMetric};

const API_BASE: &str = "https://api.cline.bot";
const USAGE_LIMITS_PATH: &str = "/api/v1/users/me/plan/usage-limits";
const USERS_ME_PATH: &str = "/api/v1/users/me";

/// Cline keeps credits in micro-credits: its own dashboard divides by 1e6.
const CREDIT_SCALE: f64 = 1_000_000.0;

/// The usage report's `costUsd` is hundred-millionths of a dollar. One ledger row
/// carries `creditsUsed` 23649 and `costUsd` 2364975 for the same charge, so a
/// micro-credit is a micro-dollar and 1e8 units make a dollar.
const SPEND_SCALE: f64 = 100_000_000.0;

const CLINE_ENDPOINT: ProbeEndpoint = ProbeEndpoint {
    provider: "cline",
    url: "https://api.cline.bot/api/v1/users/me/plan/usage-limits",
    credential: "providers/cline/apiKey",
};

const FIXTURES: &[ProviderFixture] = &[
    ProviderFixture {
        name: "success",
        status: 200,
        body: r#"{"success":true,"data":{"limits":[{"type":"five_hour","percentUsed":35.5,"resetsAt":"2026-11-15T17:00:00Z"},{"type":"weekly","percentUsed":12,"resetsAt":"2026-11-20T00:00:00Z"},{"type":"monthly","percentUsed":4.25}]}}"#,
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
pub struct ClineProvider;

pub static CLINE: ClineProvider = ClineProvider;

/// Cline's window type, mapped onto the shared cadence vocabulary.
///
/// Its `five_hour` is the rolling window Claude Code calls `session`, and its
/// `monthly` is a billing cycle.
fn window_kind(kind: &str) -> Option<WindowKind> {
    Some(match kind {
        "five_hour" => WindowKind::Session,
        "weekly" => WindowKind::Weekly,
        "monthly" => WindowKind::Billing,
        _ => return None,
    })
}

fn window_minutes(kind: WindowKind) -> Option<u64> {
    match kind {
        WindowKind::Session => Some(300),
        WindowKind::Weekly => Some(10_080),
        // A billing window is a catch-all kind, so it is labelled rather than
        // given a duration, exactly as the reference leaves it.
        _ => None,
    }
}

/// The order windows are reported in, so a reordered response still renders the
/// same way on every refresh.
const WINDOW_ORDER: [&str; 3] = ["five_hour", "weekly", "monthly"];

/// `parseClineLimits`: the plan windows, or `None` when the response breaks its
/// own shape.
///
/// `None` is a contract change, not an empty account: a payload that fails
/// `success` or drops `data.limits` is reported as `unavailable` rather than
/// rendered as "no usage". An individual window's absent percentage is skipped
/// — this crate never turns an absent percentage into a fabricated 0 — while a
/// *present but non-numeric* percentage voids the whole reading.
pub(crate) fn parse_usage_limits(payload: &Value) -> Option<Vec<Window>> {
    if payload["success"].as_bool() != Some(true) {
        return None;
    }
    let limits = payload["data"]["limits"].as_array()?;
    let mut windows: Vec<(String, Window)> = Vec::new();
    for raw in limits {
        if !raw.is_object() {
            return None;
        }
        let Some(kind_name) = raw.get("type").and_then(Value::as_str) else {
            // An absent or null type is skipped; a present non-string is a
            // broken contract.
            if raw.get("type").is_none_or(Value::is_null) {
                continue;
            }
            return None;
        };
        let kind_name = kind_name.trim().to_ascii_lowercase();
        let Some(kind) = window_kind(&kind_name) else {
            continue;
        };

        let raw_percent = raw.get("percentUsed").or_else(|| raw.get("percent_used"));
        let percent = raw_percent.and_then(number_or_null);
        let percent_absent = raw_percent.is_none_or(|value| {
            value.is_null() || value.as_str().is_some_and(|text| text.trim().is_empty())
        });
        let Some(percent) = percent else {
            if percent_absent {
                continue;
            }
            return None;
        };

        let raw_reset = raw.get("resetsAt").or_else(|| raw.get("resets_at"));
        let reset_absent = raw_reset.is_none_or(|value| {
            value.is_null() || value.as_str().is_some_and(|text| text.trim().is_empty())
        });
        let resets_at = raw_reset
            .filter(|value| !value.is_null())
            .and_then(|value| match value {
                Value::String(text) => super::normalise_instant(text),
                _ => None,
            });
        if resets_at.is_none() && !reset_absent {
            return None;
        }

        let mut window = Window::new(kind);
        if kind == WindowKind::Billing {
            window.label = Some("Monthly".to_owned());
        }
        window.used_percent = Some(percent_round3(percent));
        window.resets_at = resets_at;
        window.window_minutes = window_minutes(kind);
        // A repeated type replaces the earlier one rather than rendering twice:
        // only the last entry is the account's current reading.
        let key = kind_name.clone();
        windows.retain(|(existing, _)| *existing != key);
        windows.push((key, window));
    }
    // Report in Cline's own order regardless of the response's ordering.
    windows.sort_by_key(|(name, _)| {
        WINDOW_ORDER
            .iter()
            .position(|known| known == name)
            .unwrap_or(WINDOW_ORDER.len())
    });
    Some(windows.into_iter().map(|(_, window)| window).collect())
}

/// The account credit as a credits window, or `None` when it cannot be read.
///
/// A balance has no denominator, so it carries no meter.
pub(crate) fn balance_window(payload: &Value) -> Option<Window> {
    if payload["success"].as_bool() != Some(true) {
        return None;
    }
    let amount = number_or_null(&payload["data"]["balance"])?;
    if !amount.is_finite() || amount < 0.0 {
        return None;
    }
    let mut window = Window::new(WindowKind::Billing);
    window.metric = Some(WindowMetric::Credits);
    window.label = Some("Credits".to_owned());
    window.currency = Some("CREDITS".to_owned());
    window.remaining = Some((amount / CREDIT_SCALE * 1000.0).round() / 1000.0);
    window.show_meter = false;
    Some(window)
}

/// Whether a usage row is the free tier, which records a would-be price nobody
/// paid.
fn is_free_tier_row(item: &Value) -> bool {
    ["aiModelName", "aiModelTypeName"].iter().any(|field| {
        let value = item
            .get(*field)
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_ascii_lowercase();
        value == "cline-free" || value.starts_with("cline-free/")
    })
}

/// The month's spend in dollars, as an uncapped `spend` window.
///
/// Only rows that cost something are counted, and the free tier is excluded:
/// counting it would report money nobody spent. A month with nothing recorded
/// returns `None`, so a fresh account shows no empty line.
pub(crate) fn spend_window(payload: &Value) -> Option<Window> {
    if payload["success"].as_bool() != Some(true) {
        return None;
    }
    let items = payload["data"]["items"].as_array()?;
    let mut used = 0.0;
    for item in items {
        if is_free_tier_row(item) {
            continue;
        }
        if let Some(cost) = number_or_null(&item["costUsd"]).filter(|cost| *cost > 0.0) {
            used += cost;
        }
    }
    if used <= 0.0 {
        return None;
    }
    let mut window = Window::new(WindowKind::Billing);
    window.metric = Some(WindowMetric::Spend);
    window.label = Some("Usage credits".to_owned());
    window.used = Some((used / SPEND_SCALE * 1000.0).round() / 1000.0);
    window.currency = Some("USD".to_owned());
    window.show_meter = false;
    Some(window)
}

/// A failed Cline request: the shared status plus the HTTP status when one
/// arrived.
///
/// The shared vocabulary collapses 404 and 5xx into `unavailable`, which loses
/// the only thing the plan lane needs: a planless account answers 404, and that
/// is a state rather than a failure.
#[derive(Clone, Copy, Debug)]
struct ClineFailure {
    status: LimitStatus,
    http: Option<u16>,
}

impl ClineFailure {
    fn transport(failure: crate::limits::transport::TransportFailure) -> Self {
        Self {
            status: transport_status(failure),
            http: None,
        }
    }
}

/// One authenticated JSON GET against Cline's API.
fn cline_get(ctx: &ProbeContext<'_>, url: &str, token: &str) -> Result<Value, ClineFailure> {
    let request = HttpRequest::get("cline", url)
        .with_header("authorization", format!("Bearer {token}"))
        .with_header("accept", "application/json");
    let response: ProbeResponse = ctx
        .transport
        .request(&request, ctx.deadline.deadline())
        .map_err(ClineFailure::transport)?;
    if !response.is_success() {
        return Err(ClineFailure {
            status: status_for_http(response.status),
            http: Some(response.status),
        });
    }
    serde_json::from_str(&response.body).map_err(|_| ClineFailure {
        status: LimitStatus::Unavailable,
        http: Some(response.status),
    })
}

/// A status from a failed lane, keeping the most informative one.
fn merge_status(current: Option<LimitStatus>, next: LimitStatus) -> Option<LimitStatus> {
    match current {
        None => Some(next),
        Some(LimitStatus::Unauthorized) => Some(LimitStatus::Unauthorized),
        Some(_) if next == LimitStatus::Unauthorized => Some(LimitStatus::Unauthorized),
        Some(existing) => Some(existing),
    }
}

/// The account id the nested reads are keyed by: the stored sign-in carries it,
/// while a key-only install learns it from `/users/me` — one extra request.
fn account_profile(ctx: &ProbeContext<'_>, token: &str) -> (String, String) {
    match cline_get(ctx, &format!("{API_BASE}{USERS_ME_PATH}"), token) {
        Ok(body) => (
            body["data"]["id"].as_str().unwrap_or("").trim().to_owned(),
            body["data"]["email"]
                .as_str()
                .unwrap_or("")
                .trim()
                .to_owned(),
        ),
        Err(_) => (String::new(), String::new()),
    }
}

/// Percent-encode one path segment.
fn path_encode(value: &str) -> String {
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

/// The current local month as `YYYY-MM-01`, and today as `YYYY-MM-DD`.
fn spend_range(now_ms: i64) -> (String, String) {
    use chrono::Datelike as _;
    let instant = chrono::DateTime::from_timestamp_millis(now_ms)
        .unwrap_or_else(|| chrono::DateTime::from_timestamp_millis(0).expect("epoch"));
    let day = instant.date_naive();
    (
        format!("{:04}-{:02}-01", day.year(), day.month()),
        format!("{:04}-{:02}-{:02}", day.year(), day.month(), day.day()),
    )
}

/// The whole probe: plan windows, then the credit and spend lanes.
///
/// The lanes are independent — a failed plan read keeps its status without
/// costing the credit line — except for the credential itself: every request
/// carries the same token, so a rejection ends the scan instead of asking two
/// more endpoints for the same 401.
fn cline_row(ctx: &ProbeContext<'_>, token: &str) -> Attempt {
    // The key is the identity. It is stamped before any request, so a 401 lands
    // on the same row the successful probes used.
    let account_key = hash_key(&["cline", token]);
    let mut row = LimitsProvider::new("cline", LimitStatus::Unavailable, LimitSource::Api);
    row.account_key = account_key;
    row.updated_at = Some(ctx.updated_at_iso());

    // `None` means the lane answered; `Some` is the status its failure earned.
    let mut plan_status: Option<LimitStatus> = None;
    let mut windows = Vec::new();
    match cline_get(ctx, &format!("{API_BASE}{USAGE_LIMITS_PATH}"), token) {
        Ok(body) => match parse_usage_limits(&body) {
            Some(parsed) => windows = parsed,
            None => plan_status = Some(LimitStatus::Unavailable),
        },
        Err(failure) => {
            plan_status = Some(failure.status);
            if failure.status == LimitStatus::Unauthorized {
                row.status = LimitStatus::Unauthorized;
                return Attempt::new(ctx.meta.apply(row));
            }
            // The planless 404 is a state, not a failure: no plan history is an
            // answer, and the credit read is what decides the row. Only the
            // status code can tell it apart, because the shared vocabulary
            // collapses 404 and 5xx into `unavailable`.
            if failure.http == Some(404) {
                plan_status = None;
            }
        }
    }
    if ctx.is_cancelled() {
        row.status = LimitStatus::Unavailable;
        return Attempt::new(ctx.meta.apply(row));
    }

    let (account_id, email) = account_profile(ctx, token);
    let now_ms = ctx.effective_now_ms();
    if !account_id.is_empty() {
        let id = path_encode(&account_id);
        if !ctx.is_cancelled() {
            match cline_get(ctx, &format!("{API_BASE}/api/v1/users/{id}/balance"), token) {
                Ok(body) => {
                    if let Some(window) = balance_window(&body) {
                        windows.push(window);
                    }
                }
                Err(failure) => plan_status = merge_status(plan_status, failure.status),
            }
        }
        if !ctx.is_cancelled() {
            let (month, day) = spend_range(now_ms);
            let url = format!(
                "{API_BASE}/api/v1/users/{id}/usages/daily?startDate={month}&endDate={day}"
            );
            // The spend line is enrichment: a failure does not decide the row.
            if let Ok(body) = cline_get(ctx, &url, token)
                && let Some(window) = spend_window(&body)
            {
                windows.push(window);
            }
        }
    }

    if !email.is_empty() {
        row.account_email = email.to_ascii_lowercase();
    }
    let has_reading = !windows.is_empty();
    row.windows = windows;
    row.status = match plan_status {
        Some(status) if !has_reading => status,
        _ if has_reading => LimitStatus::Ok,
        _ => LimitStatus::Unavailable,
    };
    Attempt::new(ctx.meta.apply(row))
}

impl LimitProvider for ClineProvider {
    fn id(&self) -> &'static str {
        "cline"
    }

    fn credential_lane(&self) -> CredentialLane {
        CredentialLane::fixed("api", LimitSource::Api, "providers/cline/apiKey")
    }

    fn endpoint(&self) -> ProbeEndpoint {
        CLINE_ENDPOINT
    }

    fn normalize(&self, payload: &Value, meta: &ProviderMeta) -> Option<Attempt> {
        let windows = parse_usage_limits(payload)?;
        if windows.is_empty() {
            return None;
        }
        let mut row = LimitsProvider::new("cline", LimitStatus::Ok, LimitSource::Api);
        row.windows = windows;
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
            // Read and used as it stands. No refresh, no write: Cline owns this
            // credential and rotates it itself.
            cline_row(ctx, &token)
        });
        vec![attempt]
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::limits::providers::testkit::Harness;

    const KEY: &str = "cline-api-key";

    fn harness(responses: Vec<(u16, String)>) -> Harness {
        Harness::new(&[("providers/cline/apiKey", KEY)], responses)
    }

    const PLAN: &str = r#"{"success":true,"data":{"limits":[{"type":"five_hour","percentUsed":35.5,"resetsAt":"2026-11-15T17:00:00Z"},{"type":"weekly","percentUsed":12}]}}"#;

    #[test]
    fn a_plan_maps_session_weekly_and_monthly() {
        let parsed =
            parse_usage_limits(&serde_json::from_str(PLAN).expect("json")).expect("windows");
        assert_eq!(parsed.len(), 2);
        assert_eq!(parsed[0].kind, WindowKind::Session);
        assert_eq!(parsed[0].used_percent, Some(35.5));
        assert_eq!(parsed[0].window_minutes, Some(300));
        // `normalise_instant` keeps the wire spelling of an instant it accepts.
        assert_eq!(parsed[0].resets_at.as_deref(), Some("2026-11-15T17:00:00Z"));
        assert_eq!(parsed[1].kind, WindowKind::Weekly);
        assert_eq!(parsed[1].window_minutes, Some(10_080));
    }

    #[test]
    fn a_monthly_window_is_labelled_and_duration_less() {
        let body: Value = serde_json::from_str(
            r#"{"success":true,"data":{"limits":[{"type":"monthly","percentUsed":4.25}]}}"#,
        )
        .expect("json");
        let windows = parse_usage_limits(&body).expect("windows");
        assert_eq!(windows[0].kind, WindowKind::Billing);
        assert_eq!(windows[0].label.as_deref(), Some("Monthly"));
        assert_eq!(windows[0].window_minutes, None);
    }

    #[test]
    fn the_reported_order_is_always_the_same() {
        let body: Value = serde_json::from_str(
            r#"{"success":true,"data":{"limits":[{"type":"monthly","percentUsed":1},{"type":"five_hour","percentUsed":2},{"type":"weekly","percentUsed":3}]}}"#,
        )
        .expect("json");
        let kinds = parse_usage_limits(&body)
            .expect("windows")
            .into_iter()
            .map(|window| window.kind)
            .collect::<Vec<_>>();
        assert_eq!(
            kinds,
            vec![WindowKind::Session, WindowKind::Weekly, WindowKind::Billing]
        );
    }

    #[test]
    fn a_repeated_window_replaces_the_earlier_one() {
        let body: Value = serde_json::from_str(
            r#"{"success":true,"data":{"limits":[{"type":"five_hour","percentUsed":10},{"type":"five_hour","percentUsed":80}]}}"#,
        )
        .expect("json");
        let windows = parse_usage_limits(&body).expect("windows");
        assert_eq!(windows.len(), 1);
        assert_eq!(windows[0].used_percent, Some(80.0));
    }

    #[test]
    fn an_absent_percentage_is_skipped_not_invented_as_zero() {
        let body: Value = serde_json::from_str(
            r#"{"success":true,"data":{"limits":[{"type":"five_hour"},{"type":"weekly","percentUsed":10}]}}"#,
        )
        .expect("json");
        let windows = parse_usage_limits(&body).expect("windows");
        assert_eq!(windows.len(), 1);
        assert_eq!(windows[0].kind, WindowKind::Weekly);
    }

    #[test]
    fn a_present_non_numeric_percentage_voids_the_reading() {
        let body: Value = serde_json::from_str(
            r#"{"success":true,"data":{"limits":[{"type":"five_hour","percentUsed":"a lot"}]}}"#,
        )
        .expect("json");
        assert!(parse_usage_limits(&body).is_none());
    }

    #[test]
    fn a_failed_envelope_is_not_an_empty_account() {
        assert!(
            parse_usage_limits(&serde_json::from_str(r#"{"success":false}"#).expect("json"))
                .is_none()
        );
        assert!(
            parse_usage_limits(
                &serde_json::from_str(r#"{"success":true,"data":{}}"#).expect("json")
            )
            .is_none()
        );
    }

    #[test]
    fn an_unknown_window_type_is_skipped_rather_than_failing_the_read() {
        let body: Value = serde_json::from_str(
            r#"{"success":true,"data":{"limits":[{"type":"yearly","percentUsed":1},{"type":"weekly","percentUsed":10}]}}"#,
        )
        .expect("json");
        let windows = parse_usage_limits(&body).expect("windows");
        assert_eq!(windows.len(), 1);
    }

    #[test]
    fn the_balance_is_micro_credits_with_no_meter() {
        let window = balance_window(
            &serde_json::from_str(r#"{"success":true,"data":{"balance":500000}}"#).expect("json"),
        )
        .expect("window");
        assert_eq!(window.metric, Some(WindowMetric::Credits));
        assert_eq!(window.remaining, Some(0.5));
        assert_eq!(window.currency.as_deref(), Some("CREDITS"));
        assert!(!window.show_meter);
        assert_eq!(window.label.as_deref(), Some("Credits"));
    }

    #[test]
    fn a_negative_balance_is_refused() {
        assert!(
            balance_window(
                &serde_json::from_str(r#"{"success":true,"data":{"balance":-1}}"#).expect("json")
            )
            .is_none()
        );
    }

    #[test]
    fn the_month_spend_is_scaled_and_the_free_tier_excluded() {
        let body: Value = serde_json::from_str(
            r#"{"success":true,"data":{"items":[{"costUsd":2364975,"aiModelName":"claude-x"},{"costUsd":2179200,"aiModelName":"cline-free/kimi-k3"},{"costUsd":0}]}}"#,
        )
        .expect("json");
        let window = spend_window(&body).expect("window");
        assert_eq!(window.metric, Some(WindowMetric::Spend));
        assert_eq!(window.used, Some(0.024));
        assert_eq!(window.currency.as_deref(), Some("USD"));
        assert!(!window.show_meter);
    }

    #[test]
    fn the_free_tier_type_name_also_excludes_a_row() {
        let body: Value = serde_json::from_str(
            r#"{"success":true,"data":{"items":[{"costUsd":5000000,"aiModelTypeName":"cline-free"}]}}"#,
        )
        .expect("json");
        assert!(spend_window(&body).is_none());
    }

    #[test]
    fn a_month_with_no_spend_has_no_line() {
        assert!(
            spend_window(
                &serde_json::from_str(r#"{"success":true,"data":{"items":[]}}"#).expect("json")
            )
            .is_none()
        );
    }

    #[test]
    fn a_rejected_key_is_unauthorized_and_never_refreshed() {
        // The plan read is the only request: a rejected credential ends the scan
        // rather than asking two more endpoints for the same 401.
        let context = harness(vec![(401, "{}".to_owned())]);
        let attempts = CLINE.probe_accounts(&context.context());
        let row = &attempts[0].provider;
        assert_eq!(row.status, LimitStatus::Unauthorized);
        assert!(row.windows.is_empty());
        assert_eq!(row.account_key, hash_key(&["cline", KEY]));
        assert_eq!(context.transport.recorded_requests().len(), 1);
    }

    #[test]
    fn a_planless_account_still_reports_its_credit() {
        // `/users/me` names the id, the plan answers 404, the balance answers.
        let context = harness(vec![
            (404, "{}".to_owned()),
            (200, r#"{"data":{"id":"user-1"}}"#.to_owned()),
            (
                200,
                r#"{"success":true,"data":{"balance":2500000}}"#.to_owned(),
            ),
            (200, r#"{"success":true,"data":{"items":[]}}"#.to_owned()),
        ]);
        let attempts = CLINE.probe_accounts(&context.context());
        let row = &attempts[0].provider;
        assert_eq!(row.status, LimitStatus::Ok);
        assert_eq!(row.windows.len(), 1);
        assert_eq!(row.windows[0].metric, Some(WindowMetric::Credits));
    }

    #[test]
    fn a_failed_plan_read_keeps_the_credit_line_readable() {
        let context = harness(vec![
            (500, "{}".to_owned()),
            (200, r#"{"data":{"id":"user-1"}}"#.to_owned()),
            (
                200,
                r#"{"success":true,"data":{"balance":1000000}}"#.to_owned(),
            ),
            (200, r#"{"success":true,"data":{"items":[]}}"#.to_owned()),
        ]);
        let attempts = CLINE.probe_accounts(&context.context());
        let row = &attempts[0].provider;
        // A reading arrived, so the row is usable; the failed lane's status is
        // not published over it.
        assert_eq!(row.status, LimitStatus::Ok);
        assert_eq!(row.windows.len(), 1);
    }

    #[test]
    fn a_missing_key_makes_no_request() {
        let context = Harness::new(&[], vec![(200, PLAN.to_owned())]);
        let attempts = CLINE.probe_accounts(&context.context());
        assert_eq!(attempts[0].provider.status, LimitStatus::NotConfigured);
        assert!(context.transport.recorded_requests().is_empty());
    }

    #[test]
    fn a_cancelled_probe_makes_no_request() {
        let context = harness(vec![(200, PLAN.to_owned())]);
        context
            .cancel
            .store(true, std::sync::atomic::Ordering::SeqCst);
        let attempts = CLINE.probe_accounts(&context.context());
        assert_eq!(attempts[0].provider.status, LimitStatus::Unavailable);
        assert!(context.transport.recorded_requests().is_empty());
    }

    #[test]
    fn no_row_or_debug_output_carries_the_key() {
        let context = harness(vec![
            (200, PLAN.to_owned()),
            (200, r#"{"data":{"id":"user-1"}}"#.to_owned()),
            (
                200,
                r#"{"success":true,"data":{"balance":1000}}"#.to_owned(),
            ),
            (200, r#"{"success":true,"data":{"items":[]}}"#.to_owned()),
        ]);
        let attempts = CLINE.probe_accounts(&context.context());
        let rendered = serde_json::to_string(&attempts[0].provider).expect("json");
        assert!(!rendered.contains(KEY), "row leaked the key");
        assert!(
            !format!("{:?}", attempts[0]).contains(KEY),
            "debug leaked the key"
        );
    }

    #[test]
    fn the_lane_and_endpoint_agree() {
        assert_eq!(CLINE.endpoint().provider, "cline");
        assert_eq!(
            CLINE.credential_lane().credential_id("cline"),
            CLINE.endpoint().credential_id()
        );
    }

    #[test]
    fn the_spend_range_is_the_local_month() {
        // 2026-11-15T12:00:00Z
        let (month, day) = spend_range(1_794_744_000_000);
        assert_eq!(month, "2026-11-01");
        assert_eq!(day, "2026-11-15");
    }
}
