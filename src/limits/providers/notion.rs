//! Notion AI quota provider.
//!
//! **Fixture-only. This lane makes no live request, ever.**
//!
//! The reference (`providers/notion/limits.js`) reads a workspace's AI credit
//! allowance from `app.notion.com`'s private `/api/v3/` endpoints. Those
//! endpoints sit behind Notion's authenticated web session, are undocumented,
//! and are the kind of surface a background quota poller should not hammer with
//! a user's cookies. This build therefore ports the **mapping** — the part that
//! turns a recorded payload into windows — and pins the probe to `unsupported`
//! so it never dispatches, while the same mapping keeps the shape honest and
//! testable against fixtures.
//!
//! That is deliberate, not a gap: the task for this lane is "fixture-only; no
//! live requests at all", and the honest way to implement that is a lane whose
//! probe cannot reach the network at all.

use serde_json::Value;

use super::{
    CredentialLane, LimitProvider, ProbeContext, ProviderFixture, ProviderMeta, hash_key,
    instant_from_value, number_or_null,
};
use crate::limits::provider::{LimitSource, LimitsProvider};
use crate::limits::status::LimitStatus;
use crate::limits::store::Attempt;
use crate::limits::transport::ProbeEndpoint;
use crate::limits::window::{Window, WindowKind};

const ALLOWANCE_URL: &str = "https://app.notion.com/api/v3/getCreditRateLimitStatus";

/// The endpoint exists so the registry can name one, but the probe below never
/// dispatches to it.
const ENDPOINT: ProbeEndpoint = ProbeEndpoint {
    provider: "notion",
    url: ALLOWANCE_URL,
    credential: "providers/notion/cookie",
};

const FIXTURES: &[ProviderFixture] = &[
    ProviderFixture {
        name: "success",
        status: 200,
        body: r#"{"status":"within_limit","window":{"creditType":"basic_ai_credits","scope":"per_user","used":10,"limit":100,"window":"6h"},"billingPeriodWindow":{"creditType":"basic_ai_credits","scope":"per_user","used":40,"limit":200,"cadence":"billing_period"}}"#,
    },
    ProviderFixture {
        name: "unauthorized",
        status: 401,
        body: "{}",
    },
    ProviderFixture {
        name: "not_applicable",
        status: 200,
        body: r#"{"status":"not_applicable"}"#,
    },
];

/// `canonicalUuid`: the 8-4-4-4-12 form, or empty.
fn canonical_uuid(value: &str) -> String {
    if value
        .chars()
        .any(|character| (character as u32) < 0x20 || character == '\u{7f}')
    {
        return String::new();
    }
    let raw = value.trim().to_ascii_lowercase();
    let is_hex = |text: &str| text.bytes().all(|byte| byte.is_ascii_hexdigit());
    if raw.len() == 36
        && raw.split('-').map(str::len).eq([8, 4, 4, 4, 12])
        && raw.split('-').all(is_hex)
    {
        return raw;
    }
    if raw.len() == 32 && is_hex(&raw) {
        return format!(
            "{}-{}-{}-{}-{}",
            &raw[0..8],
            &raw[8..12],
            &raw[12..16],
            &raw[16..20],
            &raw[20..]
        );
    }
    String::new()
}

/// `normalizeNotionWorkspaceId`: the canonical form, or empty.
pub fn notion_workspace_id(value: &str) -> String {
    canonical_uuid(value)
}

/// `parseNotionSpaces`: the account identity and plan from the workspace tree.
///
/// Identity requires corroborating table keys and record ids; a supplied
/// email or name is never an identity signal.
pub fn parse_spaces(body: &Value, workspace_id: &str) -> Option<(String, String)> {
    let workspace_id = canonical_uuid(workspace_id);
    if !body.is_object() || workspace_id.is_empty() {
        return None;
    }
    let keys = body.as_object()?.keys().collect::<Vec<_>>();
    if keys.len() != 1 {
        return None;
    }
    let user_id = canonical_uuid(keys[0]);
    let container = body.get(keys[0])?;
    if user_id.is_empty()
        || !container.get("notion_user").is_some_and(Value::is_object)
        || !container.get("space").is_some_and(Value::is_object)
    {
        return None;
    }
    let users = container["notion_user"]
        .as_object()?
        .iter()
        .filter(|(key, _)| canonical_uuid(key) == user_id)
        .collect::<Vec<_>>();
    if users.len() != 1 || record_id(users[0].1) != Some(user_id.as_str()) {
        return None;
    }
    let selected = container["space"]
        .as_object()?
        .iter()
        .filter(|(key, _)| canonical_uuid(key) == workspace_id)
        .collect::<Vec<_>>();
    if selected.len() != 1 {
        return None;
    }
    let workspace = record_value(selected[0].1)?;
    if canonical_uuid(workspace.get("id").and_then(Value::as_str).unwrap_or("")) != workspace_id {
        return None;
    }
    let tier = workspace
        .get("subscription_tier")
        .and_then(Value::as_str)
        .map(|tier| tier.to_ascii_lowercase())
        .unwrap_or_default();
    let plan = match tier.as_str() {
        "business" => "Business",
        "enterprise" => "Enterprise",
        _ => "",
    };
    Some((
        hash_key(&["notion", &format!("{user_id}{workspace_id}")]),
        plan.to_owned(),
    ))
}

/// A record's id, unwrapping up to two `value` envelopes.
fn record_value(record: &Value) -> Option<&Value> {
    let mut value = record;
    for _ in 0..2 {
        let Some(next) = value.get("value").filter(|_| value.is_object()) else {
            break;
        };
        value = next;
    }
    value.is_object().then_some(value)
}

fn record_id(record: &Value) -> Option<&str> {
    let value = record_value(record)?;
    value.get("id").and_then(Value::as_str)
}

/// `parseAllowanceWindow`: one rolling or billing window.
fn allowance_window(
    raw: &Value,
    rolling: bool,
    resets_in_seconds: Option<f64>,
    now_ms: i64,
) -> Option<Window> {
    if raw.is_null() {
        return None;
    }
    if raw.get("creditType").and_then(Value::as_str) != Some("basic_ai_credits")
        || raw.get("scope").and_then(Value::as_str) != Some("per_user")
    {
        return None;
    }
    let used = number_or_null(&raw["used"])?;
    let limit = number_or_null(&raw["limit"])?;
    if used < 0.0 || limit <= 0.0 {
        return None;
    }
    if rolling {
        if raw.get("window").and_then(Value::as_str) != Some("6h") {
            return None;
        }
    } else if raw.get("cadence").and_then(Value::as_str) != Some("billing_period") {
        return None;
    }
    let mut window = Window::new(if rolling {
        WindowKind::Session
    } else {
        WindowKind::Billing
    });
    window.label = Some(if rolling { "Rolling" } else { "Monthly" }.to_owned());
    window.used = Some(used);
    window.limit = Some(limit);
    window.remaining = Some((limit - used).max(0.0));
    window.used_percent = Some(super::percent_round3(used / limit * 100.0));
    window.show_meter = true;
    if rolling {
        window.window_minutes = Some(360);
        if let Some(seconds) = resets_in_seconds {
            window.resets_at =
                chrono::DateTime::from_timestamp_millis(now_ms + (seconds * 1000.0) as i64)
                    .map(|instant| instant.to_rfc3339_opts(chrono::SecondsFormat::Millis, true));
        }
    } else {
        window.reset_description = Some("Monthly".to_owned());
        if let Some(end) = raw.get("periodEndMs").and_then(instant_from_value) {
            window.resets_at = Some(end);
        }
    }
    Some(window)
}

/// `parseNotionAllowance`: the rolling and billing windows.
///
/// `not_applicable` and any unknown status are schema changes, not a throttle.
pub fn parse_allowance(body: &Value, now_ms: i64) -> Option<Vec<Window>> {
    if !body.is_object() {
        return None;
    }
    if body.get("status").and_then(Value::as_str) == Some("not_applicable") {
        return None;
    }
    if body.get("status").and_then(Value::as_str) != Some("within_limit") {
        return None;
    }
    let resets = body
        .get("resetsInSeconds")
        .and_then(number_or_null)
        .filter(|seconds| *seconds >= 0.0);
    let mut windows = Vec::new();
    if let Some(window) = allowance_window(&body["window"], true, resets, now_ms) {
        windows.push(window);
    }
    if let Some(window) = allowance_window(&body["billingPeriodWindow"], false, None, now_ms) {
        windows.push(window);
    }
    if windows.is_empty() {
        None
    } else {
        Some(windows)
    }
}

fn meta_clock(meta: &ProviderMeta) -> i64 {
    meta.updated_at
        .as_deref()
        .and_then(crate::limits::window::parse_instant_ms)
        .unwrap_or(0)
}

impl LimitProvider for NotionProvider {
    fn id(&self) -> &'static str {
        "notion"
    }

    fn credential_lane(&self) -> CredentialLane {
        CredentialLane::fixed("web", LimitSource::Web, "providers/notion/cookie")
    }

    fn endpoint(&self) -> ProbeEndpoint {
        ENDPOINT
    }

    /// A fixture payload maps to windows for the tests; a live probe refuses.
    fn normalize(&self, payload: &Value, meta: &ProviderMeta) -> Option<Attempt> {
        let windows = parse_allowance(payload, meta_clock(meta))?;
        let mut row = LimitsProvider::new("notion", LimitStatus::Unverified, LimitSource::Web);
        row.windows = windows;
        Some(Attempt::new(meta.apply(row)))
    }

    fn fixtures(&self) -> &'static [ProviderFixture] {
        FIXTURES
    }

    /// **No request is ever made.** The lane reports `unsupported` without
    /// touching the transport, which is the whole point of a fixture-only lane.
    fn probe_accounts(&self, ctx: &ProbeContext<'_>) -> Vec<Attempt> {
        let lane = self.credential_lane();
        vec![super::failure(
            self.id(),
            LimitStatus::Unsupported,
            lane.source,
            ctx.meta,
        )]
    }
}

#[derive(Clone, Copy, Debug, Default)]
pub struct NotionProvider;

pub static NOTION: NotionProvider = NotionProvider;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::limits::providers::testkit::Harness;

    const ALLOWANCE: &str = r#"{"status":"within_limit","window":{"creditType":"basic_ai_credits","scope":"per_user","used":10,"limit":100,"window":"6h"},"billingPeriodWindow":{"creditType":"basic_ai_credits","scope":"per_user","used":40,"limit":200,"cadence":"billing_period"}}"#;

    #[test]
    fn a_workspace_id_normalises_to_the_canonical_uuid() {
        assert_eq!(
            notion_workspace_id("0123456789abcdef0123456789abcdef"),
            "01234567-89ab-cdef-0123-456789abcdef"
        );
        assert_eq!(
            notion_workspace_id("01234567-89ab-cdef-0123-456789abcdef"),
            "01234567-89ab-cdef-0123-456789abcdef"
        );
        assert_eq!(notion_workspace_id("nope"), "");
        assert_eq!(
            notion_workspace_id("01234567-89ab-cdef-0123-456789abcde\u{1f}"),
            ""
        );
    }

    #[test]
    fn the_two_windows_map_with_their_cadences() {
        let body: Value = serde_json::from_str(ALLOWANCE).expect("json");
        let windows = parse_allowance(&body, 1_700_000_000_000).expect("windows");
        assert_eq!(windows.len(), 2);
        assert_eq!(windows[0].kind, WindowKind::Session);
        assert_eq!(windows[0].used_percent, Some(10.0));
        assert_eq!(windows[0].window_minutes, Some(360));
        assert_eq!(windows[1].kind, WindowKind::Billing);
        assert_eq!(windows[1].used_percent, Some(20.0));
    }

    #[test]
    fn not_applicable_and_unknown_statuses_are_shape_changes() {
        assert!(parse_allowance(&serde_json::json!({"status": "not_applicable"}), 0).is_none());
        assert!(parse_allowance(&serde_json::json!({"status": "over_limit"}), 0).is_none());
        assert!(parse_allowance(&serde_json::json!({}), 0).is_none());
    }

    #[test]
    fn a_mismatched_cadence_is_refused() {
        // A rolling window with the billing cadence is a schema change.
        let body: Value = serde_json::from_str(
            r#"{"status":"within_limit","window":{"creditType":"basic_ai_credits","scope":"per_user","used":1,"limit":10,"cadence":"billing_period"}}"#,
        )
        .expect("json");
        assert!(parse_allowance(&body, 0).is_none());
    }

    #[test]
    fn the_probe_makes_no_request_at_all() {
        let context = Harness::new(
            &[("providers/notion/cookie", "token_v2=x")],
            vec![(200, ALLOWANCE.to_owned())],
        );
        let attempts = NOTION.probe_accounts(&context.context());
        assert_eq!(attempts[0].provider.status, LimitStatus::Unsupported);
        assert!(
            context.transport.recorded_requests().is_empty(),
            "the fixture-only lane must not dispatch"
        );
    }

    #[test]
    fn the_probe_makes_no_request_even_without_a_cookie() {
        let context = Harness::new(&[], vec![(200, ALLOWANCE.to_owned())]);
        let attempts = NOTION.probe_accounts(&context.context());
        assert_eq!(attempts[0].provider.status, LimitStatus::Unsupported);
        assert!(context.transport.recorded_requests().is_empty());
    }

    #[test]
    fn the_mapper_still_maps_a_fixture() {
        let body: Value = serde_json::from_str(ALLOWANCE).expect("json");
        let attempt = NOTION
            .normalize(&body, &ProviderMeta::default())
            .expect("attempt");
        assert_eq!(attempt.provider.windows.len(), 2);
    }

    #[test]
    fn the_lane_and_endpoint_agree() {
        assert_eq!(NOTION.endpoint().provider, "notion");
        assert_eq!(
            NOTION.credential_lane().credential_id("notion"),
            NOTION.endpoint().credential_id()
        );
    }
}
