//! Claude quota provider.
//!
//! Ports `mapClaudeUsageToProvider` (`providers/claude/limits.js`). Only the
//! OAuth lane is implemented: the web-cookie and CLI lanes are deliberately out
//! of scope (spec §2.1.5), so no other credential lane is declared.

use serde_json::Value;

use super::{
    CredentialLane, LimitProvider, ProviderFixture, ProviderMeta, alias, normalise_instant, number,
    percent_from, text,
};
use crate::limits::provider::{LimitSource, LimitsProvider};
use crate::limits::status::LimitStatus;
use crate::limits::store::Attempt;
use crate::limits::transport::{CLAUDE_USAGE, ProbeEndpoint};
use crate::limits::window::{Window, WindowKind};

#[derive(Clone, Copy, Debug, Default)]
pub struct ClaudeProvider;

pub static CLAUDE: ClaudeProvider = ClaudeProvider;

const FIXTURES: &[ProviderFixture] = &[
    ProviderFixture {
        name: "success",
        status: 200,
        body: r#"{"five_hour":{"utilization":42.5,"resets_at":"2026-11-15T17:00:00Z"},"seven_day":{"utilization":12.0,"resets_at":"2026-11-20T00:00:00Z"}}"#,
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

impl LimitProvider for ClaudeProvider {
    fn id(&self) -> &'static str {
        "claude"
    }

    fn credential_lane(&self) -> CredentialLane {
        CredentialLane::oauth("oauth")
    }

    fn endpoint(&self) -> ProbeEndpoint {
        CLAUDE_USAGE
    }

    fn normalize(&self, payload: &Value, meta: &ProviderMeta) -> Option<Attempt> {
        from_usage(payload, meta)
    }

    fn fixtures(&self) -> &'static [ProviderFixture] {
        FIXTURES
    }
}

/// Claude's usage window: `{ utilization | percent, resets_at }`.
fn window(kind: WindowKind, value: &Value) -> Option<Window> {
    let used = number(value, &["used"]);
    let limit = number(value, &["limit"]);
    let used_percent = percent_from(value, used, limit)?;
    let resets_at =
        text(value, &["resets_at", "resetsAt"]).and_then(|instant| normalise_instant(&instant));
    let mut window = Window::new(kind);
    window.used = used;
    window.limit = limit;
    window.used_percent = Some(used_percent);
    window.resets_at = resets_at;
    Some(window.normalize())
}

/// Claude: `five_hour`/`fiveHour` is the session window, `seven_day`/`sevenDay`
/// the weekly one.
///
/// The reference also surfaces a promo "Fable only" `weekly_scoped` entry and a
/// credits window. Both are deliberately not ported: the promo is time-limited
/// and self-removing, and credits are money rather than quota, reported by
/// `spend`/`extra_usage` in two spellings. Spec §2.1.3 records why.
pub(super) fn from_usage(usage: &Value, meta: &ProviderMeta) -> Option<Attempt> {
    let session = alias(usage, &["five_hour", "fiveHour"])
        .and_then(|value| window(WindowKind::Session, value));
    let weekly = alias(usage, &["seven_day", "sevenDay"])
        .and_then(|value| window(WindowKind::Weekly, value));
    let windows: Vec<Window> = session.into_iter().chain(weekly).collect();
    if windows.is_empty() {
        return None;
    }
    let mut row = LimitsProvider::new("claude", LimitStatus::Ok, LimitSource::Oauth);
    row.windows = windows;
    Some(Attempt::new(meta.apply(row)))
}
