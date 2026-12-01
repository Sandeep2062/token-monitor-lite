//! OpenDesign quota provider.
//!
//! Ports `fetchOpendesignLimits` (`providers/opendesign/limits.js`): a pasted
//! `open-design.ai` session cookie reads the current workspace, then its
//! coding-plan usage — a session and a weekly window of subscription credits.
//!
//! **Origin.** All requests go to `amr-api.open-design.ai`. The session is
//! opaque, so the whole pasted header is forwarded exactly as given, but only
//! ever to that one host.

use serde_json::Value;

use super::{
    CredentialLane, LimitProvider, ProbeContext, ProviderFixture, ProviderMeta, cookie_pairs,
    hash_key, instant_from_value, number_or_null, secret_text, status_for_http, transport_status,
};
use crate::limits::provider::{LimitSource, LimitsProvider};
use crate::limits::status::LimitStatus;
use crate::limits::store::Attempt;
use crate::limits::transport::{HttpRequest, ProbeEndpoint};
use crate::limits::window::{Window, WindowKind};

const API: &str = "https://amr-api.open-design.ai/api/v1/workspaces/";
const API_HOST: &str = "amr-api.open-design.ai";

const ENDPOINT: ProbeEndpoint = ProbeEndpoint {
    provider: "opendesign",
    url: "https://amr-api.open-design.ai/api/v1/workspaces/current",
    credential: "providers/opendesign/cookie",
};

const FIXTURES: &[ProviderFixture] = &[
    ProviderFixture {
        name: "success",
        status: 200,
        body: r#"{"workspaceId":"ws_abc","eligible":true,"tier":"pro","windows":[{"durationSeconds":18000,"usedCredits":10,"limitCredits":100},{"durationSeconds":604800,"usedCredits":40,"limitCredits":200}]}"#,
    },
    ProviderFixture {
        name: "workspace",
        status: 200,
        body: r#"{"workspaceId":"ws_abc","workspaceName":"Team","personalMembershipTier":"pro"}"#,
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

/// Normalise a pasted OpenDesign cookie header.
///
/// `normalizeOpendesignCookieHeader` upstream: the session is opaque, so a
/// complete, valid header is accepted rather than a guessed token name. A
/// header with any invalid pair, or a control character, is refused whole.
pub fn opendesign_cookie(value: &str) -> String {
    super::cookie_header(&cookie_pairs(value))
}

/// One credits window from the usage payload.
fn credits_window(raw: &Value, seconds: u64, kind: WindowKind, label: &str) -> Option<Window> {
    let used = number_or_null(&raw["usedCredits"]).filter(|value| *value >= 0.0)?;
    let limit = number_or_null(&raw["limitCredits"]).filter(|value| *value > 0.0)?;
    let percent = used / limit * 100.0;
    if !percent.is_finite() {
        return None;
    }
    let mut window = Window::new(kind);
    window.label = Some(label.to_owned());
    window.used = Some(used);
    window.limit = Some(limit);
    window.remaining = Some((limit - used).max(0.0));
    window.used_percent = Some(percent);
    window.window_minutes = Some(seconds / 60);
    window.resets_at = raw
        .get("resetsAt")
        .and_then(instant_from_value)
        .filter(|stamp| stamp.starts_with("20"));
    window.show_meter = true;
    Some(window)
}

/// `parseOpendesignUsage`: the session and weekly windows.
///
/// A duplicate duration, a missing eligibility flag, or a mismatched workspace
/// id is a shape change, not a partial account, so it yields `None`.
pub fn parse_opendesign_usage(usage: &Value, workspace_id: &str) -> Option<Vec<Window>> {
    if usage.get("workspaceId").and_then(Value::as_str) != Some(workspace_id)
        || usage.get("eligible").and_then(Value::as_bool) != Some(true)
    {
        return None;
    }
    let windows = usage.get("windows")?.as_array()?;
    let mut out = Vec::new();
    for (seconds, kind, label) in [
        (18_000_u64, WindowKind::Session, "Session"),
        (604_800_u64, WindowKind::Weekly, "Weekly"),
    ] {
        let matches = windows
            .iter()
            .filter(|window| window.get("durationSeconds").and_then(Value::as_u64) == Some(seconds))
            .collect::<Vec<_>>();
        if matches.is_empty() {
            continue;
        }
        if matches.len() != 1 {
            return None;
        }
        out.push(credits_window(matches[0], seconds, kind, label)?);
    }
    if out.is_empty() { None } else { Some(out) }
}

/// The plan label from the usage tier, falling back to the membership tier.
fn plan_label(usage: &Value, workspace: &Value) -> String {
    for source in [usage, workspace] {
        if let Some(tier) = source
            .get("tier")
            .or_else(|| source.get("personalMembershipTier"))
            .and_then(Value::as_str)
            && !tier.trim().is_empty()
        {
            let mut chars = tier.trim().chars();
            return match chars.next() {
                Some(first) => first.to_uppercase().collect::<String>() + chars.as_str(),
                None => String::new(),
            };
        }
    }
    String::new()
}

fn get(path: &str, cookie: &str, workspace: Option<&str>) -> HttpRequest {
    let mut request = HttpRequest::get("opendesign", format!("{API}{path}"))
        .allow_host(API_HOST)
        .with_header("accept", "application/json")
        .with_header("cookie", cookie.to_owned());
    if let Some(id) = workspace {
        request = request.with_header("x-vela-workspace-id", id.to_owned());
    }
    request
}

fn opendesign_row(ctx: &ProbeContext<'_>, cookie: &str) -> Attempt {
    let mut row = LimitsProvider::new("opendesign", LimitStatus::Unavailable, LimitSource::Web);
    row.updated_at = Some(ctx.updated_at_iso());

    let workspace = match ctx
        .transport
        .request(&get("current", cookie, None), ctx.deadline.deadline())
    {
        Ok(response) => response,
        Err(failure) => {
            row.status = transport_status(failure);
            return Attempt::new(ctx.meta.apply(row));
        }
    };
    if !workspace.is_success() {
        row.status = status_for_http(workspace.status);
        return Attempt::new(ctx.meta.apply(row));
    }
    let Ok(workspace_body) = serde_json::from_str::<Value>(&workspace.body) else {
        return Attempt::new(ctx.meta.apply(row));
    };
    let Some(id) = workspace_body
        .get("workspaceId")
        .and_then(Value::as_str)
        .filter(|id| {
            !id.is_empty()
                && id.len() <= 128
                && id
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-')
        })
    else {
        return Attempt::new(ctx.meta.apply(row));
    };
    let id = id.to_owned();
    // The workspace id is a stable identity, so a later failure keeps the row.
    row.account_key = hash_key(&["opendesign", id.as_str()]);
    row.account_name = workspace_body
        .get("workspaceName")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();

    let usage = match ctx.transport.request(
        &get(
            &format!("{id}/billing/coding-plan-usage"),
            cookie,
            Some(&id),
        ),
        ctx.deadline.deadline(),
    ) {
        Ok(response) => response,
        Err(failure) => {
            row.status = transport_status(failure);
            return Attempt::new(ctx.meta.apply(row));
        }
    };
    if !usage.is_success() {
        // A denied billing permission does not prove the session expired.
        row.status = if usage.status == 429 {
            LimitStatus::SourceRateLimited
        } else {
            LimitStatus::Unavailable
        };
        return Attempt::new(ctx.meta.apply(row));
    }
    let Ok(usage_body) = serde_json::from_str::<Value>(&usage.body) else {
        return Attempt::new(ctx.meta.apply(row));
    };
    let Some(windows) = parse_opendesign_usage(&usage_body, &id) else {
        return Attempt::new(ctx.meta.apply(row));
    };
    row.plan_label = plan_label(&usage_body, &workspace_body);
    row.windows = windows;
    row.status = LimitStatus::Unverified;
    Attempt::new(ctx.meta.apply(row))
}

impl LimitProvider for OpendesignProvider {
    fn id(&self) -> &'static str {
        "opendesign"
    }

    fn credential_lane(&self) -> CredentialLane {
        CredentialLane::fixed("web", LimitSource::Web, "providers/opendesign/cookie")
    }

    fn endpoint(&self) -> ProbeEndpoint {
        ENDPOINT
    }

    fn normalize(&self, payload: &Value, meta: &ProviderMeta) -> Option<Attempt> {
        // A bare payload cannot name its workspace, so the mapper only proves
        // the shape; a real row always comes from the two-step probe.
        let id = payload.get("workspaceId").and_then(Value::as_str)?;
        let windows = parse_opendesign_usage(payload, id)?;
        let mut row = LimitsProvider::new("opendesign", LimitStatus::Unverified, LimitSource::Web);
        row.account_key = hash_key(&["opendesign", id]);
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
                let cookie = opendesign_cookie(&raw);
                if cookie.is_empty() {
                    return super::failure(
                        self.id(),
                        LimitStatus::Unavailable,
                        lane.source,
                        ctx.meta,
                    );
                }
                opendesign_row(ctx, &cookie)
            },
        )]
    }
}

#[derive(Clone, Copy, Debug, Default)]
pub struct OpendesignProvider;

pub static OPENDESIGN: OpendesignProvider = OpendesignProvider;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::limits::providers::testkit::Harness;

    const COOKIE: &str = "vela_session=abc";
    const WORKSPACE: &str =
        r#"{"workspaceId":"ws_abc","workspaceName":"Team","personalMembershipTier":"pro"}"#;
    const USAGE: &str = r#"{"workspaceId":"ws_abc","eligible":true,"tier":"pro","windows":[{"durationSeconds":18000,"usedCredits":10,"limitCredits":100},{"durationSeconds":604800,"usedCredits":40,"limitCredits":200}]}"#;

    fn harness(responses: Vec<(u16, String)>) -> Harness {
        Harness::new(&[("providers/opendesign/cookie", COOKIE)], responses)
    }

    #[test]
    fn the_cookie_is_opaque_but_validated() {
        assert_eq!(opendesign_cookie("a=1; b=2"), "a=1; b=2");
        assert_eq!(opendesign_cookie("a=1; bad"), "");
        assert_eq!(opendesign_cookie("a=\u{1}"), "");
    }

    #[test]
    fn the_two_windows_map_with_their_durations() {
        let body: Value = serde_json::from_str(USAGE).expect("json");
        let windows = parse_opendesign_usage(&body, "ws_abc").expect("windows");
        assert_eq!(windows.len(), 2);
        assert_eq!(windows[0].kind, WindowKind::Session);
        assert_eq!(windows[0].used_percent, Some(10.0));
        assert_eq!(windows[0].window_minutes, Some(300));
        assert_eq!(windows[1].kind, WindowKind::Weekly);
        assert_eq!(windows[1].used_percent, Some(20.0));
        assert_eq!(windows[1].window_minutes, Some(10_080));
    }

    #[test]
    fn a_mismatched_workspace_or_ineligible_account_reports_nothing() {
        let body: Value = serde_json::from_str(USAGE).expect("json");
        assert!(parse_opendesign_usage(&body, "ws_other").is_none());
        let ineligible: Value =
            serde_json::from_str(r#"{"workspaceId":"ws_abc","eligible":false,"windows":[]}"#)
                .expect("json");
        assert!(parse_opendesign_usage(&ineligible, "ws_abc").is_none());
    }

    #[test]
    fn a_duplicate_window_duration_is_a_shape_change() {
        let body: Value = serde_json::from_str(
            r#"{"workspaceId":"ws_abc","eligible":true,"windows":[{"durationSeconds":18000,"usedCredits":1,"limitCredits":2},{"durationSeconds":18000,"usedCredits":3,"limitCredits":4}]}"#,
        )
        .expect("json");
        assert!(parse_opendesign_usage(&body, "ws_abc").is_none());
    }

    #[test]
    fn the_two_step_probe_reads_the_workspace_then_its_usage() {
        let context = harness(vec![(200, WORKSPACE.to_owned()), (200, USAGE.to_owned())]);
        let attempts = OPENDESIGN.probe_accounts(&context.context());
        let row = &attempts[0].provider;
        assert_eq!(row.status, LimitStatus::Unverified);
        assert_eq!(row.account_name, "Team");
        assert_eq!(row.plan_label, "Pro");
        assert_eq!(row.windows.len(), 2);
        let requests = context.transport.recorded_requests();
        assert_eq!(requests.len(), 2);
        assert!(requests[1].1.contains("ws_abc/billing/coding-plan-usage"));
    }

    #[test]
    fn a_denied_billing_permission_is_not_a_sign_out() {
        let context = harness(vec![(200, WORKSPACE.to_owned()), (403, "{}".to_owned())]);
        let attempts = OPENDESIGN.probe_accounts(&context.context());
        assert_eq!(attempts[0].provider.status, LimitStatus::Unavailable);
        // The identity was established before the failure, so the row keeps it.
        assert!(attempts[0].provider.account_key.starts_with("sha256:"));
    }

    #[test]
    fn a_rejected_session_is_unauthorized() {
        let context = harness(vec![(401, "{}".to_owned())]);
        let attempts = OPENDESIGN.probe_accounts(&context.context());
        assert_eq!(attempts[0].provider.status, LimitStatus::Unauthorized);
    }

    #[test]
    fn every_request_is_pinned_to_the_api_origin() {
        let context = harness(vec![(200, WORKSPACE.to_owned()), (200, USAGE.to_owned())]);
        OPENDESIGN.probe_accounts(&context.context());
        for (_, url) in context.transport.recorded_requests() {
            assert!(
                url.starts_with("https://amr-api.open-design.ai/"),
                "unexpected origin {url}"
            );
        }
    }

    #[test]
    fn a_missing_cookie_makes_no_request() {
        let context = Harness::new(&[], vec![(200, WORKSPACE.to_owned())]);
        let attempts = OPENDESIGN.probe_accounts(&context.context());
        assert_eq!(attempts[0].provider.status, LimitStatus::NotConfigured);
        assert!(context.transport.recorded_requests().is_empty());
    }

    #[test]
    fn no_row_or_debug_output_carries_the_cookie() {
        let context = harness(vec![(200, WORKSPACE.to_owned()), (200, USAGE.to_owned())]);
        let attempts = OPENDESIGN.probe_accounts(&context.context());
        assert!(
            !serde_json::to_string(&attempts[0].provider)
                .expect("json")
                .contains("vela_session")
        );
        assert!(!format!("{:?}", attempts[0]).contains("vela_session"));
    }

    #[test]
    fn the_lane_and_endpoint_agree() {
        assert_eq!(OPENDESIGN.endpoint().provider, "opendesign");
        assert_eq!(
            OPENDESIGN.credential_lane().credential_id("opendesign"),
            OPENDESIGN.endpoint().credential_id()
        );
    }
}
