//! Devin quota provider.
//!
//! Ports `fetchDevinLimits` (`providers/devin/limits.js`): a personal bearer
//! token plus an organization reads that organization's billing quota, with the
//! subscription read only enriching the plan label.
//!
//! **Two credentials, both required.** The token alone cannot name an
//! organization, and the organization alone cannot authenticate. The
//! organization is a non-secret setting (`providers/devin/organization`), so it
//! is read from the same keyring entry list but never treated as a secret.
//!
//! **Origin.** Every request is pinned to `app.devin.ai`.

use serde_json::Value;

use super::{
    CredentialLane, LimitProvider, ProbeContext, ProviderFixture, ProviderMeta, clean_secret,
    hash_key, header_safe_secret, number_or_null, secret_text, status_for_http, transport_status,
};
use crate::limits::provider::{LimitSource, LimitsProvider};
use crate::limits::status::LimitStatus;
use crate::limits::store::Attempt;
use crate::limits::transport::{HttpRequest, ProbeEndpoint};
use crate::limits::window::{Window, WindowKind, WindowMetric};

const ORIGIN: &str = "https://app.devin.ai";
const HOST: &str = "app.devin.ai";

const ENDPOINT: ProbeEndpoint = ProbeEndpoint {
    provider: "devin",
    url: "https://app.devin.ai/api/org/{org}/billing/quota/usage",
    credential: "providers/devin/bearerToken",
};

const FIXTURES: &[ProviderFixture] = &[
    ProviderFixture {
        name: "success",
        status: 200,
        body: r#"{"has_quota_allocation":true,"daily_percentage":25,"daily_reset_at":"2026-11-16T00:00:00Z","weekly_percentage":40,"weekly_reset_at":"2026-11-20T00:00:00Z","overage_balance_cents":5000}"#,
    },
    ProviderFixture {
        name: "plan",
        status: 200,
        body: r#"{"plan_name":"team"}"#,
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

/// `devinBearerToken`: the token with any `Authorization:`/`Bearer ` label off.
pub fn devin_bearer_token(value: &str) -> String {
    let cleaned = header_safe_secret(value);
    let without_prefix = cleaned
        .strip_prefix("authorization:")
        .or_else(|| cleaned.strip_prefix("Authorization:"))
        .map(str::trim)
        .unwrap_or(&cleaned);
    let without_bearer = without_prefix
        .strip_prefix("bearer ")
        .or_else(|| without_prefix.strip_prefix("Bearer "))
        .map(str::trim)
        .unwrap_or(without_prefix);
    without_bearer.to_owned()
}

/// `normalizeDevinOrganization`: an org slug or id, in `org/<slug>` or
/// `organizations/<id>` form.
pub fn devin_organization(value: &str) -> String {
    let mut raw = clean_secret(value);
    if raw.is_empty() {
        return String::new();
    }
    // A pasted dashboard URL names the org in its path; anything else would be
    // a slug. Only a `devin.ai` host is treated as a URL, so a bare slug that
    // happens to contain a `/` is not mangled.
    if let Some(rest) = raw
        .strip_prefix("https://")
        .or_else(|| raw.strip_prefix("http://"))
    {
        let (host, path) = rest.split_once('/').unwrap_or((rest, ""));
        let host = host.split(':').next().unwrap_or(host).to_ascii_lowercase();
        if host == "devin.ai" || host.ends_with(".devin.ai") {
            let parts = path
                .split('/')
                .filter(|part| !part.is_empty())
                .collect::<Vec<_>>();
            raw = if parts.len() >= 2 && matches!(parts[0], "org" | "organizations") {
                format!("{}/{}", parts[0], parts[1])
            } else {
                path.to_owned()
            };
        }
    }
    let raw = raw.trim_matches('/');
    if raw.starts_with("org/") || raw.starts_with("organizations/") {
        return raw.to_owned();
    }
    if internal_organization_id(raw) {
        return format!("organizations/{raw}");
    }
    format!("org/{raw}")
}

/// Whether `value` is an internal org id (`org-…`/`org_…`).
fn internal_organization_id(value: &str) -> bool {
    let raw = value
        .trim()
        .strip_prefix("organizations/")
        .unwrap_or(value.trim());
    raw.strip_prefix("org")
        .and_then(|rest| rest.strip_prefix(['-', '_']))
        .is_some_and(|rest| {
            !rest.is_empty() && rest.bytes().all(|byte| byte.is_ascii_alphanumeric())
        })
}

/// The quota URL path for an organization.
fn quota_path(organization: &str) -> Option<String> {
    let normalized = devin_organization(organization);
    if normalized.is_empty() {
        return None;
    }
    Some(format!("{normalized}/billing/quota/usage"))
}

/// `parseDevinUsage`: the daily and weekly windows plus the overage balance.
pub fn parse_usage(body: &Value) -> Option<(Option<f64>, Option<f64>, Option<f64>)> {
    if !body.is_object() {
        return None;
    }
    let percent = |value: &Value| number_or_null(value).map(|value| value.clamp(0.0, 100.0));
    let daily = body.get("daily_percentage").and_then(percent);
    let weekly = body.get("weekly_percentage").and_then(percent);
    let balance = number_or_null(&body["overage_balance_cents"])
        .or_else(|| number_or_null(&body["overage_balance"]).map(|value| value * 100.0))
        .map(|cents| cents / 100.0);
    if daily.is_none() && weekly.is_none() && balance.is_none() {
        return None;
    }
    Some((daily, weekly, balance))
}

/// The plan slug as a label, from a subscription payload.
fn plan_label(body: &Value) -> String {
    for key in ["plan_name", "planName", "slug", "plan_slug", "name"] {
        if let Some(raw) = body.get(key).and_then(Value::as_str) {
            let cleaned = raw.trim().replace(['_', '-'], " ");
            if !cleaned.is_empty() {
                return cleaned
                    .split_whitespace()
                    .map(|word| {
                        let mut chars = word.chars();
                        match chars.next() {
                            Some(first) => {
                                first.to_uppercase().collect::<String>() + chars.as_str()
                            }
                            None => String::new(),
                        }
                    })
                    .collect::<Vec<_>>()
                    .join(" ");
            }
        }
    }
    String::new()
}

fn get(path: &str, token: &str) -> HttpRequest {
    HttpRequest::get("devin", format!("{ORIGIN}/api/{path}"))
        .allow_host(HOST)
        .with_header("authorization", format!("Bearer {token}"))
        .with_header("accept", "application/json")
        .with_header("accept-language", "en-US,en;q=0.9")
}

fn devin_row(ctx: &ProbeContext<'_>, token: &str, organization: &str) -> Attempt {
    let mut row = LimitsProvider::new("devin", LimitStatus::Unavailable, LimitSource::Web);
    // The token and the org together identify the account; the token alone can
    // span organizations.
    row.account_key = hash_key(&["devin", token, organization]);
    row.account_name = devin_organization(organization)
        .trim_start_matches("organizations/")
        .trim_start_matches("org/")
        .to_owned();
    row.updated_at = Some(ctx.updated_at_iso());

    let Some(path) = quota_path(organization) else {
        return Attempt::new(ctx.meta.apply(row));
    };
    let response = match ctx
        .transport
        .request(&get(&path, token), ctx.deadline.deadline())
    {
        Ok(response) => response,
        Err(failure) => {
            row.status = transport_status(failure);
            return Attempt::new(ctx.meta.apply(row));
        }
    };
    if !response.is_success() {
        // A 403 whose body says no organizations are bound to the user is a
        // configuration state, not a rejected credential.
        row.status = if response.status == 403 && response.body.contains("No organizations found") {
            LimitStatus::NotConfigured
        } else {
            status_for_http(response.status)
        };
        return Attempt::new(ctx.meta.apply(row));
    }
    let Ok(body) = serde_json::from_str::<Value>(&response.body) else {
        return Attempt::new(ctx.meta.apply(row));
    };
    let Some((daily, weekly, balance)) = parse_usage(&body) else {
        return Attempt::new(ctx.meta.apply(row));
    };
    let plan = ctx
        .transport
        .request(
            &get(&format!("{path}/subscription"), token),
            ctx.deadline.deadline(),
        )
        .ok()
        .filter(|response| response.is_success())
        .and_then(|response| serde_json::from_str::<Value>(&response.body).ok())
        .map(|body| plan_label(&body))
        .unwrap_or_default();
    row.plan_label = plan;

    let mut windows = Vec::new();
    if let Some(percent) = daily {
        let mut window = Window::new(WindowKind::Daily);
        window.label = Some("Daily".to_owned());
        window.used_percent = Some(percent);
        window.window_minutes = Some(24 * 60);
        window.resets_at = body
            .get("daily_reset_at")
            .and_then(super::instant_from_value);
        window.show_meter = true;
        windows.push(window);
    }
    if let Some(percent) = weekly {
        let mut window = Window::new(WindowKind::Weekly);
        window.label = Some("Weekly".to_owned());
        window.used_percent = Some(percent);
        window.window_minutes = Some(7 * 24 * 60);
        window.resets_at = body
            .get("weekly_reset_at")
            .and_then(super::instant_from_value);
        window.show_meter = true;
        windows.push(window);
    }
    if let Some(balance) = balance {
        let mut window = Window::new(WindowKind::Billing);
        window.metric = Some(WindowMetric::Credits);
        window.label = Some("Extra usage balance".to_owned());
        window.remaining = Some(balance);
        window.currency = Some("USD".to_owned());
        window.show_meter = false;
        windows.push(window);
        row.balance = Some(crate::limits::provider::ProviderBalance {
            amount: Some(balance),
            currency: Some("USD".to_owned()),
            ..Default::default()
        });
    }
    row.windows = windows;
    row.status = LimitStatus::Unverified;
    Attempt::new(ctx.meta.apply(row))
}

impl LimitProvider for DevinProvider {
    fn id(&self) -> &'static str {
        "devin"
    }

    fn credential_lane(&self) -> CredentialLane {
        CredentialLane::fixed("web", LimitSource::Web, "providers/devin/bearerToken")
    }

    fn endpoint(&self) -> ProbeEndpoint {
        ENDPOINT
    }

    fn normalize(&self, payload: &Value, meta: &ProviderMeta) -> Option<Attempt> {
        let (daily, weekly, balance) = parse_usage(payload)?;
        let mut row = LimitsProvider::new("devin", LimitStatus::Unverified, LimitSource::Web);
        let mut windows = Vec::new();
        if let Some(percent) = daily {
            let mut window = Window::new(WindowKind::Daily);
            window.used_percent = Some(percent);
            window.window_minutes = Some(24 * 60);
            windows.push(window);
        }
        if let Some(percent) = weekly {
            let mut window = Window::new(WindowKind::Weekly);
            window.used_percent = Some(percent);
            window.window_minutes = Some(7 * 24 * 60);
            windows.push(window);
        }
        if let Some(balance) = balance {
            let mut window = Window::new(WindowKind::Billing);
            window.metric = Some(WindowMetric::Credits);
            window.remaining = Some(balance);
            window.currency = Some("USD".to_owned());
            window.show_meter = false;
            windows.push(window);
        }
        row.windows = windows;
        Some(Attempt::new(meta.apply(row)))
    }

    fn fixtures(&self) -> &'static [ProviderFixture] {
        FIXTURES
    }

    fn credential_ids(&self) -> Vec<String> {
        vec![
            self.credential_lane().credential_id(self.id()),
            crate::credentials::stable_credential_id("providers/devin/organization"),
        ]
    }

    fn probe_accounts(&self, ctx: &ProbeContext<'_>) -> Vec<Attempt> {
        let lane = self.credential_lane();
        let ids = vec![
            lane.credential_id(self.id()),
            crate::credentials::stable_credential_id("providers/devin/organization"),
        ];
        vec![super::probe_with_credentials(
            ctx,
            self.id(),
            lane,
            &ids,
            |secrets| {
                let Some(raw_token) = secret_text(secrets.first().copied().flatten()) else {
                    return super::failure(
                        self.id(),
                        LimitStatus::NotConfigured,
                        lane.source,
                        ctx.meta,
                    );
                };
                let token = devin_bearer_token(&raw_token);
                // The organization is a non-secret setting kept beside the
                // token; without it the lane cannot name an org.
                let Some(raw_org) = secret_text(secrets.get(1).copied().flatten()) else {
                    return super::failure(
                        self.id(),
                        LimitStatus::NotConfigured,
                        lane.source,
                        ctx.meta,
                    );
                };
                let organization = devin_organization(&raw_org);
                if token.is_empty() || organization.is_empty() {
                    return super::failure(
                        self.id(),
                        LimitStatus::NotConfigured,
                        lane.source,
                        ctx.meta,
                    );
                }
                devin_row(ctx, &token, &organization)
            },
        )]
    }
}

#[derive(Clone, Copy, Debug, Default)]
pub struct DevinProvider;

pub static DEVIN: DevinProvider = DevinProvider;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::limits::providers::testkit::Harness;

    const TOKEN: &str = "devin-token";
    const ORG: &str = "acme";
    const USAGE: &str = r#"{"has_quota_allocation":true,"daily_percentage":25,"daily_reset_at":"2026-11-16T00:00:00Z","weekly_percentage":40,"weekly_reset_at":"2026-11-20T00:00:00Z","overage_balance_cents":5000}"#;

    fn harness(responses: Vec<(u16, String)>) -> Harness {
        Harness::new(
            &[
                ("providers/devin/bearerToken", TOKEN),
                ("providers/devin/organization", ORG),
            ],
            responses,
        )
    }

    #[test]
    fn the_token_drops_its_label() {
        assert_eq!(devin_bearer_token("Bearer abc"), "abc");
        assert_eq!(devin_bearer_token("Authorization: Bearer abc"), "abc");
        assert_eq!(devin_bearer_token("  abc  "), "abc");
        // A line break is injection, not a token.
        assert_eq!(devin_bearer_token("abc\r\nX: 1"), "");
    }

    #[test]
    fn an_organization_normalises_to_a_path_form() {
        assert_eq!(devin_organization("acme"), "org/acme");
        assert_eq!(devin_organization("org/acme"), "org/acme");
        assert_eq!(
            devin_organization("organizations/org-abc"),
            "organizations/org-abc"
        );
        assert_eq!(devin_organization("org-abc"), "organizations/org-abc");
        assert_eq!(
            devin_organization("https://app.devin.ai/org/acme/settings"),
            "org/acme"
        );
        assert_eq!(devin_organization(""), "");
    }

    #[test]
    fn the_usage_maps_daily_weekly_and_a_dollar_balance() {
        let body: Value = serde_json::from_str(USAGE).expect("json");
        let (daily, weekly, balance) = parse_usage(&body).expect("usage");
        assert_eq!(daily, Some(25.0));
        assert_eq!(weekly, Some(40.0));
        assert_eq!(balance, Some(50.0));
    }

    #[test]
    fn an_empty_usage_is_not_a_zero_reading() {
        assert!(parse_usage(&serde_json::json!({"has_quota_allocation":true})).is_none());
    }

    #[test]
    fn the_probe_reads_the_org_quota_then_the_plan() {
        let context = harness(vec![
            (200, USAGE.to_owned()),
            (200, r#"{"plan_name":"team"}"#.to_owned()),
        ]);
        let attempts = DEVIN.probe_accounts(&context.context());
        let row = &attempts[0].provider;
        assert_eq!(row.status, LimitStatus::Unverified);
        assert_eq!(row.plan_label, "Team");
        assert_eq!(row.windows.len(), 3);
        let requests = context.transport.recorded_requests();
        assert!(requests[0].1.contains("org/acme/billing/quota/usage"));
    }

    #[test]
    fn a_missing_organization_is_not_configured_and_makes_no_request() {
        let context = Harness::new(
            &[("providers/devin/bearerToken", TOKEN)],
            vec![(200, USAGE.to_owned())],
        );
        let attempts = DEVIN.probe_accounts(&context.context());
        assert_eq!(attempts[0].provider.status, LimitStatus::NotConfigured);
        assert!(context.transport.recorded_requests().is_empty());
    }

    #[test]
    fn a_no_organizations_answer_is_not_configured_not_unauthorized() {
        let context = harness(vec![(
            403,
            r#"{"detail":"No organizations found for auth1 user"}"#.to_owned(),
        )]);
        let attempts = DEVIN.probe_accounts(&context.context());
        assert_eq!(attempts[0].provider.status, LimitStatus::NotConfigured);
    }

    #[test]
    fn a_rejected_token_is_unauthorized() {
        let context = harness(vec![(401, "{}".to_owned())]);
        let attempts = DEVIN.probe_accounts(&context.context());
        assert_eq!(attempts[0].provider.status, LimitStatus::Unauthorized);
    }

    #[test]
    fn every_request_is_pinned_to_the_app_origin() {
        let context = harness(vec![
            (200, USAGE.to_owned()),
            (200, r#"{"plan_name":"team"}"#.to_owned()),
        ]);
        DEVIN.probe_accounts(&context.context());
        for (_, url) in context.transport.recorded_requests() {
            assert!(
                url.starts_with("https://app.devin.ai/"),
                "unexpected origin {url}"
            );
        }
    }

    #[test]
    fn no_row_or_debug_output_carries_the_token() {
        let context = harness(vec![(200, USAGE.to_owned()), (200, "{}".to_owned())]);
        let attempts = DEVIN.probe_accounts(&context.context());
        assert!(
            !serde_json::to_string(&attempts[0].provider)
                .expect("json")
                .contains(TOKEN)
        );
        assert!(!format!("{:?}", attempts[0]).contains(TOKEN));
    }

    #[test]
    fn the_lane_and_endpoint_agree() {
        assert_eq!(DEVIN.endpoint().provider, "devin");
        assert_eq!(
            DEVIN.credential_lane().credential_id("devin"),
            DEVIN.endpoint().credential_id()
        );
    }
}
