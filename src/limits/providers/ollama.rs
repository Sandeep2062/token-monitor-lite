//! Ollama Cloud quota provider.
//!
//! Ports the JSON half of `fetchOllamaLimits` (`providers/ollama/limits.js`).
//!
//! Two credential kinds, one provider: an API key (`providers/ollama/apiKey`)
//! reads `/api/balance`, and a web session cookie reads the settings page's
//! HTML meters. The API key wins when both exist, exactly as the reference does.
//!
//! **Deliberately reduced.** The HTML lane is a scrape of `ollama.com/settings`
//! with a redirect walk and a per-target regex, and the `/api/me` identity call
//! is an undocumented endpoint with its own caching. Neither is ported: a
//! cookie lane that scrapes a marketing page is a liability that breaks on every
//! redesign. The cookie is still accepted as a credential, and a cookie-only
//! account reports `unsupported` — the API key lane covers the same quota with a
//! stable contract.
//!
//! Only `apiKey` is probed here; the supported origin is `ollama.com`.

use serde_json::Value;

use super::{
    CredentialLane, LimitProvider, ProbeContext, ProviderFixture, ProviderMeta, clean_secret,
    hash_key, number_or_null, percent_round3, secret_text, status_for_http, transport_status,
};
use crate::limits::provider::{LimitSource, LimitsProvider};
use crate::limits::status::LimitStatus;
use crate::limits::store::Attempt;
use crate::limits::transport::{HttpRequest, ProbeEndpoint};
use crate::limits::window::{Window, WindowKind, WindowMetric};

const BALANCE_URL: &str = "https://ollama.com/api/balance";
const API_HOST: &str = "ollama.com";
const SESSION_WINDOW_MINUTES: u64 = 5 * 60;
const WEEKLY_WINDOW_MINUTES: u64 = 7 * 24 * 60;

const ENDPOINT: ProbeEndpoint = ProbeEndpoint {
    provider: "ollama",
    url: BALANCE_URL,
    credential: "providers/ollama/apiKey",
};

const FIXTURES: &[ProviderFixture] = &[
    ProviderFixture {
        name: "success",
        status: 200,
        body: r#"{"included":{"session":{"remaining_percent":85,"resets_at":"2026-11-15T17:00:00Z"},"weekly":{"remaining_percent":60,"resets_at":"2026-11-20T00:00:00Z"}},"purchased":{"balance_usd":12.5}}"#,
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

/// `ollamaApiKey`: cleaned, no control characters.
pub fn ollama_api_key(value: &str) -> String {
    clean_secret(value)
}

/// `usagePercentFromRemaining`: `remaining_percent` is what is left.
fn used_from_remaining(value: &Value) -> Option<f64> {
    let remaining = number_or_null(value)?;
    if !remaining.is_finite() {
        return None;
    }
    Some(percent_round3(100.0 - remaining.clamp(0.0, 100.0)))
}

fn instant(value: Option<&Value>) -> Option<String> {
    value.and_then(super::instant_from_value)
}

/// `finiteNumber`: a number or a plain decimal string, never a boolean/array.
fn finite(value: &Value) -> Option<f64> {
    match value {
        Value::Number(number) => number.as_f64().filter(|found| found.is_finite()),
        Value::String(text) if !text.trim().is_empty() => text
            .trim()
            .parse::<f64>()
            .ok()
            .filter(|found| found.is_finite()),
        _ => None,
    }
}

/// `parseOllamaBalance`: the legacy rolling windows and the new pricing's
/// included-credits window, plus the purchased balance.
pub fn parse_balance(body: &Value) -> Option<Vec<Window>> {
    let mut windows = Vec::new();
    if let Some(included) = body.get("included").filter(|value| value.is_object()) {
        let session = included.get("session").filter(|value| value.is_object());
        let weekly = included.get("weekly").filter(|value| value.is_object());
        if session.is_some() || weekly.is_some() {
            if let Some(session) = session
                && let Some(used) = used_from_remaining(&session["remaining_percent"])
            {
                let mut window = Window::new(WindowKind::Session);
                window.used_percent = Some(used);
                window.resets_at = instant(session.get("resets_at"));
                window.window_minutes = Some(SESSION_WINDOW_MINUTES);
                windows.push(window);
            }
            if let Some(weekly) = weekly
                && let Some(used) = used_from_remaining(&weekly["remaining_percent"])
            {
                let mut window = Window::new(WindowKind::Weekly);
                window.used_percent = Some(used);
                window.resets_at = instant(weekly.get("resets_at"));
                window.window_minutes = Some(WEEKLY_WINDOW_MINUTES);
                windows.push(window);
            }
        } else {
            // The new pricing: a dollar allowance with a remaining balance.
            let allowance = finite(&included["allowance_usd"]);
            let balance = finite(&included["balance_usd"]);
            if let (Some(allowance), Some(balance)) = (allowance, balance)
                && allowance > 0.0
            {
                let remaining = balance.max(0.0);
                let used = (allowance - remaining).clamp(0.0, allowance);
                let mut window = Window::new(WindowKind::Billing);
                window.metric = Some(WindowMetric::Credits);
                window.label = Some("Included credits".to_owned());
                window.used = Some(used);
                window.limit = Some(allowance);
                window.remaining = Some(remaining);
                window.currency = Some("USD".to_owned());
                window.resets_at = included
                    .get("period")
                    .and_then(|period| period.get("until"))
                    .and_then(super::instant_from_value);
                windows.push(window);
            }
        }
    }
    if let Some(balance) = finite(&body["purchased"]["balance_usd"]) {
        let mut window = Window::new(WindowKind::Billing);
        window.metric = Some(WindowMetric::Credits);
        window.label = Some("Credit balance".to_owned());
        window.remaining = Some(balance);
        window.currency = Some("USD".to_owned());
        window.show_meter = false;
        windows.push(window);
    }
    if windows.is_empty() {
        None
    } else {
        Some(windows)
    }
}

fn ollama_row(ctx: &ProbeContext<'_>, api_key: &str) -> Attempt {
    let mut row = LimitsProvider::new("ollama", LimitStatus::Unavailable, LimitSource::Api);
    row.account_key = hash_key(&["ollama", &format!("api-key:{api_key}")]);
    row.updated_at = Some(ctx.updated_at_iso());

    let request = HttpRequest::get("ollama", BALANCE_URL)
        .allow_host(API_HOST)
        .with_header("authorization", format!("Bearer {api_key}"))
        .with_header("accept", "application/json");
    let response = match ctx.transport.request(&request, ctx.deadline.deadline()) {
        Ok(response) => response,
        Err(failure) => {
            row.status = transport_status(failure);
            return Attempt::new(ctx.meta.apply(row));
        }
    };
    if !response.is_success() {
        row.status = status_for_http(response.status);
        return Attempt::new(ctx.meta.apply(row));
    }
    let Ok(body) = serde_json::from_str::<Value>(&response.body) else {
        return Attempt::new(ctx.meta.apply(row));
    };
    let Some(windows) = parse_balance(&body) else {
        return Attempt::new(ctx.meta.apply(row));
    };
    row.windows = windows;
    row.status = LimitStatus::Unverified;
    Attempt::new(ctx.meta.apply(row))
}

impl LimitProvider for OllamaProvider {
    fn id(&self) -> &'static str {
        "ollama"
    }

    fn credential_lane(&self) -> CredentialLane {
        CredentialLane::fixed("api", LimitSource::Api, "providers/ollama/apiKey")
    }

    fn endpoint(&self) -> ProbeEndpoint {
        ENDPOINT
    }

    fn normalize(&self, payload: &Value, meta: &ProviderMeta) -> Option<Attempt> {
        let windows = parse_balance(payload)?;
        let mut row = LimitsProvider::new("ollama", LimitStatus::Unverified, LimitSource::Api);
        row.windows = windows;
        Some(Attempt::new(meta.apply(row)))
    }

    fn fixtures(&self) -> &'static [ProviderFixture] {
        FIXTURES
    }

    fn credential_ids(&self) -> Vec<String> {
        // The cookie lane is accepted as a configured credential so a
        // cookie-only account is enabled and reports why it is unsupported,
        // rather than looking unconfigured.
        vec![
            self.credential_lane().credential_id(self.id()),
            crate::credentials::stable_credential_id("providers/ollama/cookie"),
        ]
    }

    fn probe_accounts(&self, ctx: &ProbeContext<'_>) -> Vec<Attempt> {
        let lane = self.credential_lane();
        let cookie_id = crate::credentials::stable_credential_id("providers/ollama/cookie");
        let ids = vec![lane.credential_id(self.id()), cookie_id];
        vec![super::probe_with_credentials(
            ctx,
            self.id(),
            lane,
            &ids,
            |secrets| {
                if let Some(api_key) = secret_text(secrets.first().copied().flatten()) {
                    let api_key = ollama_api_key(&api_key);
                    if !api_key.is_empty() {
                        return ollama_row(ctx, &api_key);
                    }
                }
                // No API key: the cookie lane is accepted but not supported in
                // this build, and says so rather than guessing from HTML.
                if secret_text(secrets.get(1).copied().flatten()).is_some() {
                    return super::failure(
                        self.id(),
                        LimitStatus::Unsupported,
                        LimitSource::Web,
                        ctx.meta,
                    );
                }
                super::failure(self.id(), LimitStatus::NotConfigured, lane.source, ctx.meta)
            },
        )]
    }
}

#[derive(Clone, Copy, Debug, Default)]
pub struct OllamaProvider;

pub static OLLAMA: OllamaProvider = OllamaProvider;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::limits::providers::testkit::Harness;

    const KEY: &str = "ollama-key";
    const BALANCE: &str = r#"{"included":{"session":{"remaining_percent":85,"resets_at":"2026-11-15T17:00:00Z"},"weekly":{"remaining_percent":60,"resets_at":"2026-11-20T00:00:00Z"}},"purchased":{"balance_usd":12.5}}"#;

    fn harness(responses: Vec<(u16, String)>) -> Harness {
        Harness::new(&[("providers/ollama/apiKey", KEY)], responses)
    }

    #[test]
    fn remaining_percent_becomes_the_complement() {
        let body: Value = serde_json::from_str(BALANCE).expect("json");
        let windows = parse_balance(&body).expect("windows");
        assert_eq!(windows[0].kind, WindowKind::Session);
        assert_eq!(windows[0].used_percent, Some(15.0));
        assert_eq!(windows[1].kind, WindowKind::Weekly);
        assert_eq!(windows[1].used_percent, Some(40.0));
        // The purchased balance rides as a credits window with no meter.
        assert_eq!(windows[2].label.as_deref(), Some("Credit balance"));
        assert!(!windows[2].show_meter);
        assert_eq!(windows[2].remaining, Some(12.5));
    }

    #[test]
    fn the_new_pricing_reports_included_credits() {
        let body: Value = serde_json::from_str(
            r#"{"included":{"allowance_usd":20,"balance_usd":15,"period":{"until":"2026-12-01T00:00:00Z"}}}"#,
        )
        .expect("json");
        let windows = parse_balance(&body).expect("windows");
        assert_eq!(windows.len(), 1);
        assert_eq!(windows[0].used, Some(5.0));
        assert_eq!(windows[0].limit, Some(20.0));
        assert_eq!(windows[0].currency.as_deref(), Some("USD"));
        assert_eq!(
            windows[0].resets_at.as_deref(),
            Some("2026-12-01T00:00:00.000Z")
        );
    }

    #[test]
    fn an_empty_balance_is_not_a_zero() {
        assert!(parse_balance(&serde_json::json!({})).is_none());
        assert!(parse_balance(&serde_json::json!({"included": {}})).is_none());
    }

    #[test]
    fn the_api_key_lane_reads_the_balance() {
        let context = harness(vec![(200, BALANCE.to_owned())]);
        let attempts = OLLAMA.probe_accounts(&context.context());
        let row = &attempts[0].provider;
        assert_eq!(row.status, LimitStatus::Unverified);
        assert_eq!(row.source, LimitSource::Api);
        assert_eq!(row.windows.len(), 3);
    }

    #[test]
    fn the_api_key_wins_over_a_cookie() {
        let context = Harness::new(
            &[
                ("providers/ollama/apiKey", KEY),
                ("providers/ollama/cookie", "session=x"),
            ],
            vec![(200, BALANCE.to_owned())],
        );
        let attempts = OLLAMA.probe_accounts(&context.context());
        assert_eq!(attempts[0].provider.status, LimitStatus::Unverified);
        assert_eq!(attempts[0].provider.source, LimitSource::Api);
    }

    #[test]
    fn a_cookie_only_account_is_unsupported_and_makes_no_request() {
        let context = Harness::new(
            &[("providers/ollama/cookie", "session=x")],
            vec![(200, "<html/>".to_owned())],
        );
        let attempts = OLLAMA.probe_accounts(&context.context());
        assert_eq!(attempts[0].provider.status, LimitStatus::Unsupported);
        assert!(context.transport.recorded_requests().is_empty());
    }

    #[test]
    fn a_rejected_key_is_unauthorized() {
        let context = harness(vec![(401, "{}".to_owned())]);
        let attempts = OLLAMA.probe_accounts(&context.context());
        assert_eq!(attempts[0].provider.status, LimitStatus::Unauthorized);
    }

    #[test]
    fn the_only_request_goes_to_the_api_origin() {
        let context = harness(vec![(200, BALANCE.to_owned())]);
        OLLAMA.probe_accounts(&context.context());
        for (_, url) in context.transport.recorded_requests() {
            assert_eq!(url, BALANCE_URL);
        }
    }

    #[test]
    fn no_credential_makes_no_request() {
        let context = Harness::new(&[], vec![(200, BALANCE.to_owned())]);
        let attempts = OLLAMA.probe_accounts(&context.context());
        assert_eq!(attempts[0].provider.status, LimitStatus::NotConfigured);
        assert!(context.transport.recorded_requests().is_empty());
    }

    #[test]
    fn no_row_or_debug_output_carries_the_key() {
        let context = harness(vec![(200, BALANCE.to_owned())]);
        let attempts = OLLAMA.probe_accounts(&context.context());
        assert!(
            !serde_json::to_string(&attempts[0].provider)
                .expect("json")
                .contains(KEY)
        );
        assert!(!format!("{:?}", attempts[0]).contains(KEY));
    }

    #[test]
    fn the_lane_and_endpoint_agree() {
        assert_eq!(OLLAMA.endpoint().provider, "ollama");
        assert_eq!(
            OLLAMA.credential_lane().credential_id("ollama"),
            OLLAMA.endpoint().credential_id()
        );
    }
}
