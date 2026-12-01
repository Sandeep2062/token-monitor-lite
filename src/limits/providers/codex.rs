//! Codex quota provider.
//!
//! Ports the Codex rate-limit normalization (`providers/codex/limits.js`). The
//! app-server RPC lane is deliberately out of scope (spec §2.1.5), so the OAuth
//! lane is the only credential lane declared.

use serde_json::Value;

use super::{
    CredentialLane, LimitProvider, ProviderFixture, ProviderMeta, alias, normalise_instant, number,
    percent_from, text,
};
use crate::limits::provider::{LimitSource, LimitsProvider};
use crate::limits::status::LimitStatus;
use crate::limits::store::Attempt;
use crate::limits::transport::{CODEX_USAGE, ProbeEndpoint};
use crate::limits::window::{Window, WindowKind};

#[derive(Clone, Copy, Debug, Default)]
pub struct CodexProvider;

pub static CODEX: CodexProvider = CodexProvider;

const FIXTURES: &[ProviderFixture] = &[
    ProviderFixture {
        name: "success",
        status: 200,
        body: r#"{"planType":"plus","primary":{"usedPercent":31.0,"resetsAt":"2026-11-15T15:00:00Z"},"secondary":{"usedPercent":8.0,"resetsAt":"2026-11-20T00:00:00Z"}}"#,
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

impl LimitProvider for CodexProvider {
    fn id(&self) -> &'static str {
        "codex"
    }

    fn credential_lane(&self) -> CredentialLane {
        CredentialLane::oauth("oauth")
    }

    fn endpoint(&self) -> ProbeEndpoint {
        CODEX_USAGE
    }

    fn normalize(&self, payload: &Value, meta: &ProviderMeta) -> Option<Attempt> {
        from_rate_limits(payload, meta)
    }

    fn fixtures(&self) -> &'static [ProviderFixture] {
        FIXTURES
    }
}

/// Codex decides a window's cadence from its declared duration, then falls back
/// to the slot name: `secondary` is weekly, anything else is a session.
fn window_kind(slot: &str, window: &Value) -> WindowKind {
    let minutes = number(window, &["windowDurationMins", "window_duration_mins"]).or_else(|| {
        number(window, &["limitWindowSeconds", "limit_window_seconds"])
            .map(|seconds| seconds / 60.0)
    });
    match minutes {
        Some(minutes) if minutes == 30.0 * 24.0 * 60.0 => WindowKind::Billing,
        Some(minutes) if minutes >= 7.0 * 24.0 * 60.0 => WindowKind::Weekly,
        Some(minutes) if minutes >= 24.0 * 60.0 => WindowKind::Daily,
        Some(minutes) if minutes == 5.0 * 60.0 => WindowKind::Session,
        _ if slot.eq_ignore_ascii_case("secondary") => WindowKind::Weekly,
        _ => WindowKind::Session,
    }
}

fn window(slot: &str, value: &Value) -> Option<Window> {
    let kind = window_kind(slot, value);
    let used = number(value, &["used"]);
    let limit = number(value, &["limit"]);
    let used_percent = percent_from(value, used, limit)?;
    let resets_at = text(value, &["resetsAt", "resets_at", "resetAt", "reset_at"])
        .and_then(|instant| normalise_instant(&instant));
    let minutes = number(value, &["windowDurationMins", "window_duration_mins"]).or_else(|| {
        number(value, &["limitWindowSeconds", "limit_window_seconds"]).map(|seconds| seconds / 60.0)
    });
    let mut window = Window::new(kind);
    window.used = used;
    window.limit = limit;
    window.used_percent = Some(used_percent);
    window.resets_at = resets_at;
    window.window_minutes = minutes
        .filter(|value| *value >= 0.0)
        .map(|value| value as u64);
    Some(window.normalize())
}

/// Codex: `primary`/`primaryWindow`/`primary_window` and the `secondary` pair.
///
/// The `rateLimitsByLimitId` side channel and the `wham` wrapper are not ported:
/// they only add extra named buckets beside a canonical quota, and the CLI lane
/// that produces them is deliberately out of scope (spec §2.1.4).
pub(super) fn from_rate_limits(payload: &Value, meta: &ProviderMeta) -> Option<Attempt> {
    let primary = alias(payload, &["primary", "primaryWindow", "primary_window"])
        .and_then(|value| window("primary", value));
    let secondary = alias(
        payload,
        &["secondary", "secondaryWindow", "secondary_window"],
    )
    .and_then(|value| window("secondary", value));
    let windows: Vec<Window> = primary.into_iter().chain(secondary).collect();
    if windows.is_empty() {
        return None;
    }
    let mut row = LimitsProvider::new("codex", LimitStatus::Ok, LimitSource::Oauth);
    row.windows = windows;
    let plan = text(payload, &["planType", "plan_type"]);
    let mut meta = meta.clone();
    if meta.plan_label.is_empty()
        && let Some(plan) = plan
    {
        meta.plan_label = plan;
    }
    Some(Attempt::new(meta.apply(row)))
}
