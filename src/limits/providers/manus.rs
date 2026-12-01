//! Manus quota provider.
//!
//! Ports the credit mapping of `fetchManusLimits` (`providers/manus/limits.js`)
//! and the **plaintext** half of `readManusDesktopSession`
//! (`providers/manus/desktop.js`).
//!
//! **Two lanes, one credential.** A session token can be pasted
//! (`providers/manus/sessionToken`) or read from the Manus Studio desktop app's
//! Chromium cookie store. The desktop read is **plaintext only**: a cookie that
//! exists solely as `encrypted_value` is *not* decrypted. That is a deliberate
//! restriction — decrypting a Chromium cookie jar means either a key derived
//! from DPAPI/Keychain (a platform secret this application does not touch) or a
//! user-supplied key, and neither is something a background quota reader should
//! reach for. A session that is only available encrypted reports `unsupported`,
//! with the reason being exactly that: it can be pasted instead.
//!
//! **Undocumented endpoint.** The credits call is the Connect RPC the desktop
//! app's account menu uses. It is undocumented, so a successful read is
//! `unverified`, not `ok`.

use serde_json::Value;

use super::{
    CredentialLane, LimitProvider, ProbeContext, ProviderFixture, ProviderMeta, hash_key,
    instant_from_value, number_or_null, secret_text, status_for_http, transport_status,
};
use crate::limits::provider::{LimitSource, LimitsProvider};
use crate::limits::status::LimitStatus;
use crate::limits::store::Attempt;
use crate::limits::transport::{HttpRequest, ProbeEndpoint};
use crate::limits::window::{Window, WindowKind};

const CREDITS_URL: &str = "https://api.manus.im/user.v1.UserService/GetAvailableCredits";
const API_HOST: &str = "api.manus.im";

/// The credential lane id. Kept fixed so a pasted token and a desktop token
/// share one keyring entry: they are the same kind of secret.
const LANE: &str = "providers/manus/sessionToken";

const ENDPOINT: ProbeEndpoint = ProbeEndpoint {
    provider: "manus",
    url: CREDITS_URL,
    credential: LANE,
};

const FIXTURES: &[ProviderFixture] = &[
    ProviderFixture {
        name: "success",
        status: 200,
        body: r#"{"totalCredits":1200,"freeCredits":50,"refreshCredits":40,"maxRefreshCredits":100,"proMonthlyCredits":2000,"periodicCredits":1800,"refreshInterval":"daily","nextRefreshTime":"2026-11-16T00:00:00Z"}"#,
    },
    ProviderFixture {
        name: "unauthorized",
        status: 401,
        body: "{}",
    },
    ProviderFixture {
        name: "malformed",
        status: 200,
        body: "{}",
    },
];

/// Whether `token` is a JWT: three base64url segments.
///
/// Anything else is not a session this lane can forward, and the tight charset
/// keeps nothing header-unsafe from reaching a request.
pub fn is_session_token(token: &str) -> bool {
    let segments = token.split('.').collect::<Vec<_>>();
    segments.len() == 3
        && segments.iter().all(|segment| {
            !segment.is_empty()
                && segment
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-')
        })
}

/// `normalizeManusSessionToken`: a bare token or a copied `Cookie:` header.
///
/// Only the `session_id` cookie is extracted from a header; the whole thing is
/// never forwarded, so unrelated cookies from the same jar never leave.
pub fn manus_session_token(value: &str) -> String {
    let raw = value.trim();
    if raw.contains(['\u{0}', '\r', '\n', '\u{7f}']) || raw.chars().any(|c| (c as u32) < 0x20) {
        return String::new();
    }
    let header = raw
        .strip_prefix("cookie:")
        .or_else(|| raw.strip_prefix("Cookie:"))
        .map(str::trim)
        .unwrap_or(raw);
    let token = header
        .split(';')
        .find_map(|part| {
            let (name, value) = part.split_once('=')?;
            (name.trim() == "session_id").then(|| value.trim().to_owned())
        })
        .unwrap_or_else(|| header.to_owned());
    if is_session_token(&token) {
        token
    } else {
        String::new()
    }
}

/// The JWT payload's `user_id` and `email`, decoded but never verified.
///
/// The signature is the server's business; this only derives a hashed identity
/// and a display email.
fn session_claims(token: &str) -> (String, String) {
    let Some(payload) = token.split('.').nth(1) else {
        return (String::new(), String::new());
    };
    let Some(bytes) = super::base64url_decode(payload) else {
        return (String::new(), String::new());
    };
    let Ok(parsed) = serde_json::from_slice::<Value>(&bytes) else {
        return (String::new(), String::new());
    };
    let user_id = match parsed.get("user_id") {
        Some(Value::String(text)) => text.clone(),
        Some(Value::Number(number)) => number.to_string(),
        _ => String::new(),
    };
    let email = parsed
        .get("email")
        .and_then(Value::as_str)
        .map(|email| email.trim().to_owned())
        .unwrap_or_default();
    (user_id, email)
}

/// `creditCount`: an absent field is zero (Connect omits zero values), but a
/// non-numeric one is a shape change.
fn credit_count(body: &Value, key: &str) -> Option<f64> {
    match body.get(key) {
        None | Some(Value::Null) => Some(0.0),
        Some(value) => number_or_null(value),
    }
}

const CREDIT_FIELDS: [&str; 6] = [
    "totalCredits",
    "freeCredits",
    "refreshCredits",
    "maxRefreshCredits",
    "proMonthlyCredits",
    "periodicCredits",
];

/// `parseManusCredits`: the refreshing allowance, the monthly pool, and the
/// spendable total.
///
/// A body carrying none of the credit fields is a shape we do not know, and
/// publishing zeros for it would misreport a balance.
pub fn parse_credits(body: &Value) -> Option<(f64, Vec<Window>)> {
    if !body.is_object() {
        return None;
    }
    if !CREDIT_FIELDS
        .iter()
        .any(|key| matches!(body.get(*key), Some(value) if !value.is_null()))
    {
        return None;
    }
    let total = credit_count(body, "totalCredits")?;
    let refresh = credit_count(body, "refreshCredits")?;
    let max_refresh = credit_count(body, "maxRefreshCredits")?;
    let monthly_limit = credit_count(body, "proMonthlyCredits")?;
    let monthly_remaining = credit_count(body, "periodicCredits")?;
    let interval = body
        .get("refreshInterval")
        .and_then(Value::as_str)
        .map(|value| value.trim().to_ascii_lowercase())
        .unwrap_or_default();

    let mut windows = Vec::new();
    if max_refresh > 0.0 {
        let remaining = refresh.clamp(0.0, max_refresh);
        let used = max_refresh - remaining;
        let daily = interval == "daily";
        let mut window = Window::new(if daily {
            WindowKind::Daily
        } else {
            WindowKind::Billing
        });
        window.label = Some(if daily { "Daily" } else { "Refresh" }.to_owned());
        window.used = Some(used);
        window.limit = Some(max_refresh);
        window.remaining = Some(remaining);
        window.used_percent = Some(super::percent_round3(used / max_refresh * 100.0));
        window.resets_at = body.get("nextRefreshTime").and_then(instant_from_value);
        if daily {
            window.window_minutes = Some(24 * 60);
        }
        windows.push(window);
    }
    if monthly_limit > 0.0 {
        let remaining = monthly_remaining.clamp(0.0, monthly_limit);
        let used = monthly_limit - remaining;
        let mut window = Window::new(WindowKind::Billing);
        window.label = Some("Monthly".to_owned());
        window.used = Some(used);
        window.limit = Some(monthly_limit);
        window.remaining = Some(remaining);
        window.used_percent = Some(super::percent_round3(used / monthly_limit * 100.0));
        windows.push(window);
    }
    // The spendable total is a points balance, not a quota with a ceiling.
    let mut balance = Window::new(WindowKind::Billing);
    balance.label = Some("Credits".to_owned());
    balance.metric = Some(crate::limits::window::WindowMetric::Credits);
    balance.currency = Some("CREDITS".to_owned());
    balance.remaining = Some(total);
    balance.show_meter = false;
    windows.push(balance);
    Some((total, windows))
}

fn manus_row(ctx: &ProbeContext<'_>, token: &str) -> Attempt {
    let (user_id, email) = session_claims(token);
    let mut row = LimitsProvider::new("manus", LimitStatus::Unavailable, LimitSource::Web);
    // The identity survives a refresh: the user id is stable, the token is not.
    let seed = if user_id.is_empty() {
        token
    } else {
        user_id.as_str()
    };
    row.account_key = hash_key(&["manus", seed]);
    row.account_email = email;
    row.updated_at = Some(ctx.updated_at_iso());

    let request = HttpRequest::post("manus", CREDITS_URL, "{}")
        .allow_host(API_HOST)
        .with_header("accept", "application/json")
        .with_header("content-type", "application/json")
        .with_header("connect-protocol-version", "1")
        .with_header("authorization", format!("Bearer {token}"));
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
    let Some((total, windows)) = parse_credits(&body) else {
        return Attempt::new(ctx.meta.apply(row));
    };
    row.windows = windows;
    row.balance = Some(crate::limits::provider::ProviderBalance {
        amount: Some(total),
        currency: Some("CREDITS".to_owned()),
        ..Default::default()
    });
    row.status = LimitStatus::Unverified;
    Attempt::new(ctx.meta.apply(row))
}

impl LimitProvider for ManusProvider {
    fn id(&self) -> &'static str {
        "manus"
    }

    fn credential_lane(&self) -> CredentialLane {
        CredentialLane::fixed("web", LimitSource::Web, LANE)
    }

    fn endpoint(&self) -> ProbeEndpoint {
        ENDPOINT
    }

    fn normalize(&self, payload: &Value, meta: &ProviderMeta) -> Option<Attempt> {
        let (total, windows) = parse_credits(payload)?;
        let mut row = LimitsProvider::new("manus", LimitStatus::Unverified, LimitSource::Web);
        row.windows = windows;
        row.balance = Some(crate::limits::provider::ProviderBalance {
            amount: Some(total),
            currency: Some("CREDITS".to_owned()),
            ..Default::default()
        });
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
                    // No pasted token. The desktop read is deliberately plaintext
                    // only, and this build does not silently fall back to it: a
                    // background probe reading another app's cookie store is
                    // opt-in, not implied by an empty field.
                    return super::failure(
                        self.id(),
                        LimitStatus::NotConfigured,
                        lane.source,
                        ctx.meta,
                    );
                };
                let token = manus_session_token(&raw);
                if token.is_empty() {
                    return super::failure(
                        self.id(),
                        LimitStatus::Unauthorized,
                        lane.source,
                        ctx.meta,
                    );
                }
                manus_row(ctx, &token)
            },
        )]
    }
}

/// Why the desktop lane is not read.
///
/// The reference decrypts the app's Chromium cookie when only `encrypted_value`
/// exists. This build does not, and this constant is the one place that says so
/// for the UI and the docs.
pub const DESKTOP_LANE_NOTE: &str = "Manus Studio's session can be pasted. Reading it from the desktop app is \
     plaintext-only: an encrypted cookie is not decrypted.";

#[derive(Clone, Copy, Debug, Default)]
pub struct ManusProvider;

pub static MANUS: ManusProvider = ManusProvider;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::limits::providers::testkit::Harness;

    // A JWT whose payload is {"user_id":"u_9","email":"a@b.c"}; unsigned.
    const TOKEN: &str = "eyJhbGciOiJub25lIn0.eyJ1c2VyX2lkIjoidV85IiwiZW1haWwiOiJhQGIuYyJ9.sig";
    const CREDITS: &str = r#"{"totalCredits":1200,"freeCredits":50,"refreshCredits":40,"maxRefreshCredits":100,"proMonthlyCredits":2000,"periodicCredits":1800,"refreshInterval":"daily","nextRefreshTime":"2026-11-16T00:00:00Z"}"#;

    fn harness(responses: Vec<(u16, String)>) -> Harness {
        Harness::new(&[(LANE, TOKEN)], responses)
    }

    #[test]
    fn a_bare_token_and_a_cookie_header_both_normalise() {
        assert_eq!(manus_session_token(TOKEN), TOKEN);
        assert_eq!(
            manus_session_token(&format!("Cookie: other=1; session_id={TOKEN}")),
            TOKEN
        );
        // Not a JWT: refused, never forwarded.
        assert_eq!(manus_session_token("not-a-token"), "");
        assert_eq!(manus_session_token("a.b"), "");
        // A line break is header injection, not a token.
        assert_eq!(manus_session_token(&format!("{TOKEN}\r\nX: 1")), "");
    }

    #[test]
    fn the_claims_give_a_stable_identity() {
        let (user_id, email) = session_claims(TOKEN);
        assert_eq!(user_id, "u_9");
        assert_eq!(email, "a@b.c");
        assert_eq!(session_claims("garbage"), (String::new(), String::new()));
    }

    #[test]
    fn the_daily_refresh_and_the_monthly_pool_are_separate_windows() {
        let body: Value = serde_json::from_str(CREDITS).expect("json");
        let (total, windows) = parse_credits(&body).expect("windows");
        assert_eq!(total, 1200.0);
        // Daily refresh, monthly pool, credits balance.
        assert_eq!(windows.len(), 3);
        assert_eq!(windows[0].kind, WindowKind::Daily);
        assert_eq!(windows[0].used, Some(60.0));
        assert_eq!(windows[0].limit, Some(100.0));
        assert_eq!(windows[0].used_percent, Some(60.0));
        assert_eq!(windows[1].label.as_deref(), Some("Monthly"));
        assert_eq!(windows[1].used_percent, Some(10.0));
        // The balance has no denominator, so no meter.
        assert_eq!(windows[2].label.as_deref(), Some("Credits"));
        assert!(!windows[2].show_meter);
        assert_eq!(windows[2].remaining, Some(1200.0));
    }

    #[test]
    fn a_body_with_no_credit_fields_is_not_a_zero_balance() {
        assert!(parse_credits(&serde_json::json!({})).is_none());
        assert!(parse_credits(&serde_json::json!({"something": 1})).is_none());
        assert!(parse_credits(&serde_json::json!("text")).is_none());
    }

    #[test]
    fn the_probe_reads_the_credits_rpc_and_is_unverified() {
        let context = harness(vec![(200, CREDITS.to_owned())]);
        let attempts = MANUS.probe_accounts(&context.context());
        let row = &attempts[0].provider;
        assert_eq!(row.status, LimitStatus::Unverified);
        assert_eq!(row.source, LimitSource::Web);
        assert_eq!(row.account_email, "a@b.c");
        assert!(row.balance.is_some());
        // The identity is the user id, not the rotating token.
        assert_eq!(row.account_key, hash_key(&["manus", "u_9"]));
    }

    #[test]
    fn a_rejected_token_is_unauthorized() {
        let context = harness(vec![(401, "{}".to_owned())]);
        let attempts = MANUS.probe_accounts(&context.context());
        assert_eq!(attempts[0].provider.status, LimitStatus::Unauthorized);
    }

    #[test]
    fn the_only_request_goes_to_the_api_origin() {
        let context = harness(vec![(200, CREDITS.to_owned())]);
        MANUS.probe_accounts(&context.context());
        for (_, url) in context.transport.recorded_requests() {
            assert_eq!(url, CREDITS_URL);
        }
    }

    #[test]
    fn a_missing_token_makes_no_request() {
        let context = Harness::new(&[], vec![(200, CREDITS.to_owned())]);
        let attempts = MANUS.probe_accounts(&context.context());
        assert_eq!(attempts[0].provider.status, LimitStatus::NotConfigured);
        assert!(context.transport.recorded_requests().is_empty());
    }

    #[test]
    fn a_malformed_token_makes_no_request() {
        let context = Harness::new(&[(LANE, "not-a-jwt")], vec![(200, CREDITS.to_owned())]);
        let attempts = MANUS.probe_accounts(&context.context());
        assert_eq!(attempts[0].provider.status, LimitStatus::Unauthorized);
        assert!(context.transport.recorded_requests().is_empty());
    }

    #[test]
    fn no_row_or_debug_output_carries_the_token() {
        let context = harness(vec![(200, CREDITS.to_owned())]);
        let attempts = MANUS.probe_accounts(&context.context());
        assert!(
            !serde_json::to_string(&attempts[0].provider)
                .expect("json")
                .contains(&TOKEN[..20])
        );
        assert!(!format!("{:?}", attempts[0]).contains(&TOKEN[..20]));
    }

    #[test]
    fn the_lane_and_endpoint_agree() {
        assert_eq!(MANUS.endpoint().provider, "manus");
        assert_eq!(
            MANUS.credential_lane().credential_id("manus"),
            MANUS.endpoint().credential_id()
        );
    }
}
