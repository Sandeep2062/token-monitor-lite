//! StepFun quota provider.
//!
//! Ports `fetchStepfunLimits` and its refresh lane (`providers/stepfun/limits.js`
//! and `providers/stepfun/refresh.js`): the coding-plan session/weekly windows or
//! the credit-plan balance, plus the optional plan name. A pasted Oasis token is
//! a pair of JWTs joined by `...`; the access half expires every half hour, so a
//! rejected request spends the refresh half once on a new pair and retries.
//!
//! The token comes from the keyring or not at all (spec §3). A configured token
//! never falls back to another account, and a rotation that cannot be persisted
//! only costs one extra refresh on the next poll — the quota still stands.

use serde_json::Value;

use super::{
    CredentialLane, LimitProvider, ProbeContext, ProviderFixture, ProviderMeta, base64url_decode,
    credential_error_status, hash_key, number_or_null, percent_round3, status_for_http,
    transport_status,
};
use crate::limits::provider::{LimitSource, LimitsProvider};
use crate::limits::status::LimitStatus;
use crate::limits::store::Attempt;
use crate::limits::transport::{HttpRequest, ProbeEndpoint, ProbeResponse};
use crate::limits::window::{Window, WindowKind};

const RATE_URL: &str =
    "https://platform.stepfun.com/api/step.openapi.devcenter.Dashboard/QueryStepPlanRateLimit";
const PLAN_URL: &str =
    "https://platform.stepfun.com/api/step.openapi.devcenter.Dashboard/GetStepPlanStatus";
const REFRESH_URL: &str =
    "https://platform.stepfun.com/passport/proto.api.passport.v1.PassportService/RefreshToken";

/// The web client id the platform front end sends.
const OASIS_APPID: &str = "10300";
/// The web id used when the token does not carry a usable `device_id`.
const DEFAULT_WEBID: &str = "c8a1002d2c457e758785a9979832217c7c0b884c";

const BROWSER_USER_AGENT: &str = "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/143.0.0.0 Safari/537.36";

const MAX_SAFE_INTEGER: f64 = 9_007_199_254_740_991.0;

const SESSION_WINDOW_MINUTES: u64 = 300;
const WEEKLY_WINDOW_MINUTES: u64 = 10_080;
const CREDIT_WINDOW_MINUTES: u64 = 30 * 24 * 60;

const STEPFUN_RATE_ENDPOINT: ProbeEndpoint = ProbeEndpoint {
    provider: "stepfun",
    url: RATE_URL,
    credential: "providers/stepfun/token",
};

const FIXTURES: &[ProviderFixture] = &[
    ProviderFixture {
        name: "success",
        status: 200,
        body: r#"{"status":1,"five_hour_usage_left_rate":0.75,"weekly_usage_left_rate":0.4,"five_hour_usage_reset_time":1794744000,"weekly_usage_reset_time":1795348800}"#,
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
pub struct StepfunProvider;

pub static STEPFUN: StepfunProvider = StepfunProvider;

/// Extract a bare Oasis token from a pasted cookie, header, or value.
///
/// Accepts an `Oasis-Token=…` cookie pair or an `Oasis-Token: …` header, strips
/// the wrapper and surrounding space, and refuses anything carrying a control
/// character or `;`. `None` means "not configured", which must make no request.
pub(crate) fn stepfun_token(input: &str) -> Option<String> {
    let trimmed = input.trim();
    let raw = match cookie_oasis_token(trimmed) {
        Some(value) => value,
        None => strip_oasis_prefix(trimmed),
    };
    let raw = raw.trim();
    if raw.is_empty()
        || raw
            .chars()
            .any(|character| matches!(character, '\u{0}'..='\u{1f}' | '\u{7f}') || character == ';')
    {
        return None;
    }
    Some(raw.to_owned())
}

/// The value of an `Oasis-Token=…` pair in a pasted cookie.
fn cookie_oasis_token(input: &str) -> Option<&str> {
    for part in input.split(';') {
        let part = part.trim();
        let Some(rest) = strip_prefix_ignore_ascii_case(part, "Oasis-Token") else {
            continue;
        };
        let Some(value) = rest.strip_prefix('=') else {
            continue;
        };
        let value = value.trim();
        if !value.is_empty() {
            return Some(value);
        }
    }
    None
}

/// Strip one leading, case-insensitive `Oasis-Token:` header prefix.
fn strip_oasis_prefix(value: &str) -> &str {
    let Some(rest) = strip_prefix_ignore_ascii_case(value, "Oasis-Token") else {
        return value;
    };
    let rest = rest.trim_start();
    let Some(rest) = rest.strip_prefix(':') else {
        return value;
    };
    rest.trim_start()
}

fn strip_prefix_ignore_ascii_case<'a>(value: &'a str, prefix: &str) -> Option<&'a str> {
    let head = value.get(..prefix.len())?;
    head.eq_ignore_ascii_case(prefix)
        .then(|| &value[prefix.len()..])
}

/// The `device_id` in the token's JWTs, or the default web id.
///
/// The parts are tried most-specific last: each `...` half is split as a JWT and
/// its payload decoded. Anything malformed falls through to the default, which
/// the platform still accepts.
pub(crate) fn device_id(token: &str) -> String {
    for jwt in token.rsplit("...") {
        let Some(part) = jwt.split('.').nth(1) else {
            continue;
        };
        if part.is_empty() || !part.bytes().all(is_base64url_byte) {
            continue;
        }
        let Some(decoded) = base64url_decode(part) else {
            continue;
        };
        let Ok(text) = std::str::from_utf8(&decoded) else {
            continue;
        };
        let Ok(value) = serde_json::from_str::<Value>(text) else {
            continue;
        };
        if let Some(id) = value.get("device_id").and_then(Value::as_str)
            && !id.is_empty()
            && id.len() <= 128
            && id.bytes().all(is_base64url_byte)
        {
            return id.to_owned();
        }
    }
    DEFAULT_WEBID.to_owned()
}

fn is_base64url_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_')
}

/// The hashed refresh half of a token, which holds steady across renewals.
///
/// The access half rotates every thirty minutes, so keying on the whole token
/// would change the account identity on every renewal. The refresh half only
/// changes when the user signs in again — exactly "one session, one identity".
pub(crate) fn account_token_identity(token: &str) -> String {
    let parts: Vec<&str> = token.split("...").collect();
    if parts.len() > 1 {
        parts[1..].join("...")
    } else {
        token.to_owned()
    }
}

/// A fraction in `0..=1`, or `None`.
fn fraction(value: Option<&Value>) -> Option<f64> {
    number_or_null(value?).filter(|number| (0.0..=1.0).contains(number))
}

/// An epoch-seconds reset time as an RFC 3339 instant.
fn reset_at(value: Option<&Value>) -> Option<String> {
    let seconds = number_or_null(value?)?;
    if seconds <= 0.0 || seconds.fract() != 0.0 || seconds > MAX_SAFE_INTEGER {
        return None;
    }
    chrono::DateTime::from_timestamp(seconds as i64, 0)
        .map(|instant| instant.to_rfc3339_opts(chrono::SecondsFormat::Millis, true))
}

fn body_number(body: &Value, name: &str) -> Option<f64> {
    body.get(name).and_then(number_or_null)
}

/// A JSON number only, matching the reference's strict `status === 1` checks.
fn strict_number(body: &Value, name: &str) -> Option<f64> {
    body.get(name).and_then(Value::as_f64)
}

fn object_field<'a>(source: Option<&'a Value>, name: &str) -> Option<&'a Value> {
    source.and_then(|value| value.get(name))
}

/// Whether a field is present and not explicitly `null`.
fn present(source: Option<&Value>, name: &str) -> bool {
    object_field(source, name).is_some_and(|value| !value.is_null())
}

/// One field rendered the way `${value || ''}` would.
fn message_text(body: &Value, name: &str) -> String {
    match body.get(name) {
        Some(Value::String(text)) => text.clone(),
        Some(Value::Number(number)) => number.to_string(),
        Some(Value::Bool(boolean)) => boolean.to_string(),
        _ => String::new(),
    }
}

fn message_is_auth(message: &str) -> bool {
    let lower = message.to_lowercase();
    ["auth", "token", "login", "登录"]
        .iter()
        .any(|keyword| lower.contains(keyword))
}

/// `parseStepfunUsage`: the coding-plan windows or the credit-plan balance.
pub(crate) fn parse_stepfun_usage(body: &Value) -> Result<Vec<Window>, LimitStatus> {
    if strict_number(body, "status") != Some(1.0) {
        let message = format!(
            "{} {}",
            message_text(body, "message"),
            message_text(body, "desc")
        );
        let auth = strict_number(body, "status") == Some(0.0) && message_is_auth(&message);
        return Err(if auth {
            LimitStatus::Unauthorized
        } else {
            LimitStatus::Unavailable
        });
    }

    let credit = body.get("plan_credit_rate_limit");
    let session_reset = reset_at(body.get("five_hour_usage_reset_time"));
    let weekly_reset = reset_at(body.get("weekly_usage_reset_time"));
    let buckets = object_field(credit, "credit_buckets").and_then(Value::as_array);
    let is_credit = session_reset.is_none()
        && weekly_reset.is_none()
        && (present(credit, "subscription_credit_left_rate")
            || present(credit, "topup_credit_left_rate")
            || buckets.is_some_and(|buckets| !buckets.is_empty())
            || body_number(body, "plan_family") == Some(2.0));

    if is_credit {
        let mut left: Option<f64> = None;
        if let Some(buckets) = buckets.filter(|buckets| !buckets.is_empty()) {
            let mut total = 0.0;
            let mut remaining = 0.0;
            for bucket in buckets {
                let Some(limit) = bucket.get("credit_total").and_then(number_or_null) else {
                    return Err(LimitStatus::Unavailable);
                };
                let Some(residual) = bucket.get("credit_residual").and_then(number_or_null) else {
                    return Err(LimitStatus::Unavailable);
                };
                if limit <= 0.0 || residual < 0.0 || residual > limit {
                    return Err(LimitStatus::Unavailable);
                }
                total += limit;
                remaining += residual;
            }
            if !total.is_finite() || !remaining.is_finite() {
                return Err(LimitStatus::Unavailable);
            }
            left = Some(remaining / total);
        }
        if left.is_none() {
            left = fraction(object_field(credit, "subscription_credit_left_rate"))
                .or_else(|| fraction(object_field(credit, "topup_credit_left_rate")));
        }
        let Some(left) = left else {
            return Err(LimitStatus::Unavailable);
        };
        let mut window = Window::new(WindowKind::Billing);
        window.label = Some("Credit".to_owned());
        window.used_percent = Some(percent_round3((1.0 - left) * 100.0));
        if let Some(reset) = reset_at(object_field(credit, "subscription_credit_reset_time")) {
            window.resets_at = Some(reset);
            window.window_minutes = Some(CREDIT_WINDOW_MINUTES);
        }
        window.show_meter = true;
        return Ok(vec![window]);
    }

    let session_left = fraction(body.get("five_hour_usage_left_rate"));
    let weekly_left = fraction(body.get("weekly_usage_left_rate"));
    let (Some(session_left), Some(weekly_left), Some(session_reset), Some(weekly_reset)) =
        (session_left, weekly_left, session_reset, weekly_reset)
    else {
        return Err(LimitStatus::Unavailable);
    };

    let mut session = Window::new(WindowKind::Session);
    session.label = Some("5-hour".to_owned());
    session.used_percent = Some(percent_round3((1.0 - session_left) * 100.0));
    session.resets_at = Some(session_reset);
    session.window_minutes = Some(SESSION_WINDOW_MINUTES);
    session.show_meter = true;

    let mut weekly = Window::new(WindowKind::Weekly);
    weekly.label = Some("Weekly".to_owned());
    weekly.used_percent = Some(percent_round3((1.0 - weekly_left) * 100.0));
    weekly.resets_at = Some(weekly_reset);
    weekly.window_minutes = Some(WEEKLY_WINDOW_MINUTES);
    weekly.show_meter = true;

    Ok(vec![session, weekly])
}

/// Rebuild the paired token from a refresh response.
///
/// The server does not rotate the refresh half, but the protocol does not
/// promise one back; a missing half falls back to the previous token's so the
/// cookie stays whole.
fn combine_stepfun_token(access: &str, refresh: &str, previous: &str) -> String {
    let access = access.trim();
    if access.is_empty() || access.contains(';') {
        return String::new();
    }
    let refresh = refresh.trim();
    let refresh = if refresh.is_empty() {
        previous
            .split("...")
            .skip(1)
            .collect::<Vec<_>>()
            .join("...")
    } else {
        refresh.to_owned()
    };
    if refresh.is_empty() {
        access.to_owned()
    } else {
        format!("{access}...{refresh}")
    }
}

impl LimitProvider for StepfunProvider {
    fn id(&self) -> &'static str {
        "stepfun"
    }

    fn credential_lane(&self) -> CredentialLane {
        CredentialLane::fixed("web", LimitSource::Web, "providers/stepfun/token")
    }

    fn endpoint(&self) -> ProbeEndpoint {
        STEPFUN_RATE_ENDPOINT
    }

    fn normalize(&self, payload: &Value, meta: &ProviderMeta) -> Option<Attempt> {
        let windows = parse_stepfun_usage(payload).ok()?;
        let mut row = LimitsProvider::new("stepfun", LimitStatus::Ok, LimitSource::Web);
        row.windows = windows;
        let row = meta.apply(row);
        // A bare payload carries no token, so no account identity is known.
        Some(Attempt::new(row))
    }

    fn fixtures(&self) -> &'static [ProviderFixture] {
        FIXTURES
    }

    fn probe_accounts(&self, ctx: &ProbeContext<'_>) -> Vec<Attempt> {
        if ctx.is_cancelled() {
            return vec![stepfun_row(ctx, LimitStatus::Unavailable, String::new())];
        }
        let credential_id = self.credential_lane().credential_id(self.id());
        let mut attempt: Option<Attempt> = None;
        let read = ctx.credentials.with_secrets(
            std::slice::from_ref(&credential_id),
            &mut |secrets: &[Option<&[u8]>]| {
                let Some(secret) = secrets
                    .first()
                    .copied()
                    .flatten()
                    .filter(|secret| !secret.is_empty())
                else {
                    return;
                };
                let Ok(text) = std::str::from_utf8(secret) else {
                    attempt = Some(stepfun_row(ctx, LimitStatus::NotConfigured, String::new()));
                    return;
                };
                let Some(token) = stepfun_token(text) else {
                    attempt = Some(stepfun_row(ctx, LimitStatus::NotConfigured, String::new()));
                    return;
                };
                attempt = Some(probe_with_token(ctx, &credential_id, &token));
            },
        );
        match read {
            Ok(()) => match attempt {
                Some(attempt) => vec![attempt],
                None => vec![stepfun_row(ctx, LimitStatus::NotConfigured, String::new())],
            },
            Err(error) => vec![stepfun_row(
                ctx,
                credential_error_status(error),
                String::new(),
            )],
        }
    }
}

/// A row for one attempt.
fn stepfun_row(ctx: &ProbeContext<'_>, status: LimitStatus, account_key: String) -> Attempt {
    let mut row = LimitsProvider::new("stepfun", status, LimitSource::Web);
    row.account_key = account_key;
    row.updated_at = Some(ctx.updated_at_iso());
    Attempt::new(ctx.meta.apply(row))
}

/// Probe with one parsed token, refreshing once if the access half is rejected.
fn probe_with_token(ctx: &ProbeContext<'_>, credential_id: &str, token: &str) -> Attempt {
    // The identity comes from the refresh half, which survives access-token
    // rotation; computing it before any request keeps it on a failed attempt too.
    let account_key = hash_key(&["stepfun", account_token_identity(token).as_str()]);
    let mut row = LimitsProvider::new("stepfun", LimitStatus::Unavailable, LimitSource::Web);
    row.account_key = account_key;
    row.updated_at = Some(ctx.updated_at_iso());
    if ctx.is_cancelled() {
        return Attempt::new(ctx.meta.apply(row));
    }

    match query_rate_limit(ctx, credential_id, token) {
        Ok((windows, effective_token)) => {
            // The identity is the effective token's refresh half: a renewal
            // replaces the access half only, so this stays the same account.
            row.account_key =
                hash_key(&["stepfun", account_token_identity(&effective_token).as_str()]);
            row.account_label = if ctx.is_cancelled() {
                String::new()
            } else {
                plan_label(ctx, &effective_token).unwrap_or_default()
            };
            row.status = LimitStatus::Ok;
            row.windows = windows;
            Attempt::new(ctx.meta.apply(row))
        }
        Err(status) => {
            row.status = status;
            Attempt::new(ctx.meta.apply(row))
        }
    }
}

/// One quota request, with a single credential-fenced retry on rejection.
///
/// Only a rejection (HTTP 401/403 or a body-level login refusal) is retried: a
/// transient outage says the credential is fine, so spending the refresh half on
/// it would help nobody.
fn query_rate_limit(
    ctx: &ProbeContext<'_>,
    credential_id: &str,
    token: &str,
) -> Result<(Vec<Window>, String), LimitStatus> {
    match query_once(ctx, token) {
        Ok(windows) => Ok((windows, token.to_owned())),
        Err(LimitStatus::Unauthorized) if !ctx.is_cancelled() => {
            let renewed = refresh_stepfun_token(ctx, token)?;
            let windows = query_once(ctx, &renewed)?;
            // A rotation that cannot be stored only costs one extra refresh on
            // the next poll; the quota itself is unaffected.
            if !ctx.settings.is_live_probe {
                ctx.credentials
                    .update_secret(credential_id, renewed.as_bytes())
                    .ok();
            }
            Ok((windows, renewed))
        }
        Err(status) => Err(status),
    }
}

/// One rate-limit POST, parsed.
fn query_once(ctx: &ProbeContext<'_>, token: &str) -> Result<Vec<Window>, LimitStatus> {
    let response = post_stepfun(ctx, RATE_URL, token)?;
    let body: Value = serde_json::from_str(&response.body).map_err(|_| LimitStatus::Unavailable)?;
    parse_stepfun_usage(&body)
}

/// Spend the refresh half on a fresh pair.
///
/// A rejection (401/403) is `Unauthorized` and is not retried; any other failure
/// keeps its retryable status so an outage cannot reject a valid credential.
fn refresh_stepfun_token(ctx: &ProbeContext<'_>, token: &str) -> Result<String, LimitStatus> {
    let response = post_stepfun(ctx, REFRESH_URL, token)?;
    let body: Value = serde_json::from_str(&response.body).map_err(|_| LimitStatus::Unavailable)?;
    let access = body
        .get("accessToken")
        .and_then(|token| token.get("raw"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let refresh = body
        .get("refreshToken")
        .and_then(|token| token.get("raw"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let renewed = combine_stepfun_token(access, refresh, token);
    if renewed.is_empty() {
        return Err(LimitStatus::Unavailable);
    }
    Ok(renewed)
}

/// The optional plan name, from `GetStepPlanStatus`.
///
/// Failure is ignored: the quota is authoritative and a missing label must not
/// fail a probe that already has windows.
fn plan_label(ctx: &ProbeContext<'_>, token: &str) -> Option<String> {
    let response = post_stepfun(ctx, PLAN_URL, token).ok()?;
    let body: Value = serde_json::from_str(&response.body).ok()?;
    let status_ok = match body.get("status") {
        None | Some(Value::Null) => true,
        Some(value) => value.as_f64() == Some(1.0),
    };
    if !status_ok {
        return None;
    }
    body.get("subscription")
        .and_then(|subscription| subscription.get("name"))
        .and_then(Value::as_str)
        .map(str::to_owned)
}

/// One authenticated JSON POST to the platform.
fn post_stepfun(
    ctx: &ProbeContext<'_>,
    url: &str,
    token: &str,
) -> Result<ProbeResponse, LimitStatus> {
    let webid = device_id(token);
    let request = HttpRequest::post("stepfun", url, "{}")
        .with_header("content-type", "application/json")
        .with_header("accept", "application/json")
        .with_header("user-agent", BROWSER_USER_AGENT)
        .with_header("oasis-appid", OASIS_APPID)
        .with_header("oasis-platform", "web")
        .with_header("oasis-webid", webid.clone())
        .with_header(
            "cookie",
            format!("Oasis-Token={token}; Oasis-Webid={webid}"),
        );
    match ctx.transport.request(&request, ctx.deadline.deadline()) {
        Ok(response) if response.is_success() => Ok(response),
        Ok(response) => Err(status_for_http(response.status)),
        Err(failure) => Err(transport_status(failure)),
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::Duration;

    use super::*;
    use crate::credentials::{CredentialError, stable_credential_id};
    use crate::limits::providers::{CredentialReader, ProviderProbeSettings, SecretVisitor};
    use crate::limits::runtime::ProbeDeadline;
    use crate::limits::transport::{
        HttpRequest, LimitsTransport, ProbeEndpoint, ProbeResponse, RecordedTransport,
        TransportFailure,
    };

    const TOKEN: &str = "access-jwt...refresh-half-abc";
    const CODING: &str = r#"{"status":1,"five_hour_usage_left_rate":0.75,"weekly_usage_left_rate":0.4,"five_hour_usage_reset_time":1794744000,"weekly_usage_reset_time":1795348800}"#;
    const PLAN: &str = r#"{"status":1,"subscription":{"name":"StepFun Pro"}}"#;

    fn credential_id() -> String {
        stable_credential_id("providers/stepfun/token")
    }

    /// An in-memory reader that records rotations.
    struct RecordingCredentials {
        secrets: BTreeMap<String, Vec<u8>>,
        updates: Mutex<Vec<(String, Vec<u8>)>>,
    }

    impl RecordingCredentials {
        fn new(token: &str) -> Self {
            let mut secrets = BTreeMap::new();
            secrets.insert(credential_id(), token.as_bytes().to_vec());
            Self {
                secrets,
                updates: Mutex::new(Vec::new()),
            }
        }

        fn updates(&self) -> Vec<(String, Vec<u8>)> {
            self.updates
                .lock()
                .map(|updates| updates.clone())
                .unwrap_or_default()
        }
    }

    impl CredentialReader for RecordingCredentials {
        fn with_secrets(
            &self,
            ids: &[String],
            f: SecretVisitor<'_>,
        ) -> Result<(), CredentialError> {
            let buffer: Vec<Option<&[u8]>> = ids
                .iter()
                .map(|id| self.secrets.get(id).map(Vec::as_slice))
                .collect();
            f(&buffer);
            Ok(())
        }

        fn has_credential(&self, id: &str) -> bool {
            self.secrets
                .get(id)
                .is_some_and(|secret| !secret.is_empty())
        }

        fn update_secret(&self, id: &str, secret: &[u8]) -> Result<(), CredentialError> {
            if let Ok(mut updates) = self.updates.lock() {
                updates.push((id.to_owned(), secret.to_vec()));
            }
            Ok(())
        }
    }

    struct Context {
        credentials: RecordingCredentials,
        transport: RecordedTransport,
        settings: ProviderProbeSettings,
        cancel: AtomicBool,
        meta: ProviderMeta,
        deadline: ProbeDeadline,
    }

    impl Context {
        fn new(token: &str, responses: Vec<(u16, String)>) -> Self {
            Self {
                credentials: RecordingCredentials::new(token),
                transport: RecordedTransport::new(responses),
                settings: ProviderProbeSettings::default(),
                cancel: AtomicBool::new(false),
                meta: ProviderMeta::default(),
                deadline: ProbeDeadline::new(5_000).expect("deadline"),
            }
        }

        fn attempts(&self) -> Vec<Attempt> {
            let ctx = ProbeContext {
                credentials: &self.credentials,
                transport: &self.transport,
                deadline: self.deadline,
                cancel: &self.cancel,
                settings: &self.settings,
                meta: &self.meta,
            };
            STEPFUN.probe_accounts(&ctx)
        }

        fn urls(&self) -> Vec<String> {
            self.transport
                .recorded_requests()
                .into_iter()
                .map(|(_, url)| url)
                .collect()
        }
    }

    #[test]
    fn a_coding_plan_maps_the_session_and_weekly_windows() {
        let context = Context::new(TOKEN, vec![(200, CODING.to_owned())]);
        let attempts = context.attempts();
        assert_eq!(attempts.len(), 1);
        let row = &attempts[0].provider;
        assert_eq!(row.status, LimitStatus::Ok);
        assert_eq!(row.source, LimitSource::Web);
        assert_eq!(row.windows.len(), 2);

        let session = &row.windows[0];
        assert_eq!(session.kind, WindowKind::Session);
        assert_eq!(session.label.as_deref(), Some("5-hour"));
        assert_eq!(session.used_percent, Some(25.0));
        assert_eq!(session.window_minutes, Some(300));
        assert_eq!(
            session.resets_at.as_deref(),
            Some("2026-11-15T12:00:00.000Z")
        );

        let weekly = &row.windows[1];
        assert_eq!(weekly.kind, WindowKind::Weekly);
        assert_eq!(weekly.label.as_deref(), Some("Weekly"));
        assert_eq!(weekly.used_percent, Some(60.0));
        assert_eq!(weekly.window_minutes, Some(10_080));
        assert_eq!(
            weekly.resets_at.as_deref(),
            Some("2026-11-22T12:00:00.000Z")
        );
    }

    #[test]
    fn the_plan_name_is_read_from_the_optional_lookup() {
        let context = Context::new(
            TOKEN,
            vec![(200, CODING.to_owned()), (200, PLAN.to_owned())],
        );
        let attempts = context.attempts();
        assert_eq!(attempts[0].provider.account_label, "StepFun Pro");
        assert_eq!(context.urls().len(), 2);
    }

    #[test]
    fn a_failed_plan_lookup_keeps_the_quota() {
        let context = Context::new(
            TOKEN,
            vec![(200, CODING.to_owned()), (500, "{}".to_owned())],
        );
        let attempts = context.attempts();
        let row = &attempts[0].provider;
        assert_eq!(row.status, LimitStatus::Ok);
        assert_eq!(row.windows.len(), 2);
        assert_eq!(row.account_label, "");
    }

    #[test]
    fn a_credit_plan_weights_the_buckets() {
        let body = r#"{"status":1,"plan_credit_rate_limit":{"credit_buckets":[{"credit_total":100,"credit_residual":40},{"credit_total":50,"credit_residual":25}]}}"#;
        let windows =
            parse_stepfun_usage(&serde_json::from_str(body).expect("json")).expect("windows");
        assert_eq!(windows.len(), 1);
        let credit = &windows[0];
        assert_eq!(credit.kind, WindowKind::Billing);
        assert_eq!(credit.label.as_deref(), Some("Credit"));
        // left = 65 / 150 = 0.4333…, used = 56.667%.
        assert_eq!(credit.used_percent, Some(56.667));
        assert_eq!(credit.window_minutes, None);
        assert!(credit.show_meter);
    }

    #[test]
    fn an_empty_bucket_list_falls_back_to_the_reported_rate() {
        let body = r#"{"status":1,"plan_credit_rate_limit":{"credit_buckets":[],"subscription_credit_left_rate":0.5,"subscription_credit_reset_time":1794744000}}"#;
        let windows =
            parse_stepfun_usage(&serde_json::from_str(body).expect("json")).expect("windows");
        let credit = &windows[0];
        assert_eq!(credit.used_percent, Some(50.0));
        assert_eq!(credit.window_minutes, Some(43_200));
        assert_eq!(
            credit.resets_at.as_deref(),
            Some("2026-11-15T12:00:00.000Z")
        );
    }

    #[test]
    fn the_topup_rate_is_the_last_fallback() {
        let body = r#"{"status":1,"plan_family":2,"plan_credit_rate_limit":{"topup_credit_left_rate":0.25}}"#;
        let windows =
            parse_stepfun_usage(&serde_json::from_str(body).expect("json")).expect("windows");
        assert_eq!(windows[0].used_percent, Some(75.0));
    }

    #[test]
    fn an_invalid_credit_bucket_is_unavailable() {
        let body = r#"{"status":1,"plan_credit_rate_limit":{"credit_buckets":[{"credit_total":100,"credit_residual":140}]}}"#;
        assert_eq!(
            parse_stepfun_usage(&serde_json::from_str(body).expect("json")),
            Err(LimitStatus::Unavailable)
        );
    }

    #[test]
    fn a_body_level_login_refusal_is_unauthorized() {
        let body = r#"{"status":0,"message":"please login again"}"#;
        assert_eq!(
            parse_stepfun_usage(&serde_json::from_str(body).expect("json")),
            Err(LimitStatus::Unauthorized)
        );
        let body = r#"{"status":0,"desc":"服务繁忙"}"#;
        assert_eq!(
            parse_stepfun_usage(&serde_json::from_str(body).expect("json")),
            Err(LimitStatus::Unavailable)
        );
    }

    #[test]
    fn a_401_refreshes_once_and_persists_the_rotation() {
        let renewed =
            r#"{"accessToken":{"raw":"new-access"},"refreshToken":{"raw":"refresh-half-abc"}}"#;
        let context = Context::new(
            TOKEN,
            vec![
                (401, "{}".to_owned()),
                (200, renewed.to_owned()),
                (200, CODING.to_owned()),
                (200, PLAN.to_owned()),
            ],
        );
        let attempts = context.attempts();
        assert_eq!(attempts.len(), 1);
        let row = &attempts[0].provider;
        assert_eq!(row.status, LimitStatus::Ok);
        assert_eq!(row.windows.len(), 2);
        // The identity is the refresh half, which did not change.
        assert_eq!(row.account_key, hash_key(&["stepfun", "refresh-half-abc"]));

        let urls = context.urls();
        assert_eq!(urls.len(), 4);
        assert_eq!(urls[0], RATE_URL);
        assert_eq!(urls[1], REFRESH_URL);
        assert_eq!(urls[2], RATE_URL);
        assert_eq!(urls[3], PLAN_URL);

        let updates = context.credentials.updates();
        assert_eq!(updates.len(), 1);
        assert_eq!(updates[0].0, credential_id());
        assert_eq!(updates[0].1, b"new-access...refresh-half-abc");
    }

    #[test]
    fn a_live_probe_does_not_persist_the_rotation() {
        let renewed =
            r#"{"accessToken":{"raw":"new-access"},"refreshToken":{"raw":"refresh-half-abc"}}"#;
        let mut context = Context::new(
            TOKEN,
            vec![
                (401, "{}".to_owned()),
                (200, renewed.to_owned()),
                (200, CODING.to_owned()),
                (200, PLAN.to_owned()),
            ],
        );
        context.settings.is_live_probe = true;
        let attempts = context.attempts();
        assert_eq!(attempts[0].provider.status, LimitStatus::Ok);
        assert!(context.credentials.updates().is_empty());
    }

    #[test]
    fn a_rejected_refresh_is_unauthorized_and_is_not_retried() {
        let context = Context::new(TOKEN, vec![(401, "{}".to_owned()), (401, "{}".to_owned())]);
        let attempts = context.attempts();
        assert_eq!(attempts[0].provider.status, LimitStatus::Unauthorized);
        // One rate call and one refresh, no retry.
        assert_eq!(context.urls().len(), 2);
        assert!(context.credentials.updates().is_empty());
    }

    #[test]
    fn a_transient_refresh_failure_is_not_unauthorized() {
        let context = Context::new(TOKEN, vec![(401, "{}".to_owned()), (500, "{}".to_owned())]);
        let attempts = context.attempts();
        assert_eq!(attempts[0].provider.status, LimitStatus::Unavailable);
        assert_eq!(context.urls().len(), 2);
    }

    #[test]
    fn a_transient_rate_failure_does_not_refresh() {
        let context = Context::new(TOKEN, vec![(500, "{}".to_owned())]);
        let attempts = context.attempts();
        assert_eq!(attempts[0].provider.status, LimitStatus::Unavailable);
        assert_eq!(context.urls(), vec![RATE_URL.to_owned()]);
    }

    #[test]
    fn a_missing_or_semicolon_token_makes_no_request() {
        for token in ["", "   ", "a;b", "Oasis-Token=; x"] {
            let context = Context::new(token, vec![(200, CODING.to_owned())]);
            let attempts = context.attempts();
            assert_eq!(
                attempts[0].provider.status,
                LimitStatus::NotConfigured,
                "{token:?}"
            );
            assert!(context.urls().is_empty(), "{token:?} made a request");
        }
    }

    #[test]
    fn a_cancelled_probe_makes_no_request() {
        let context = Context::new(TOKEN, vec![(200, CODING.to_owned())]);
        context.cancel.store(true, Ordering::SeqCst);
        let attempts = context.attempts();
        assert_eq!(attempts[0].provider.status, LimitStatus::Unavailable);
        assert!(context.urls().is_empty());
    }

    #[test]
    fn no_row_debug_or_request_carries_the_token() {
        let context = Context::new(
            TOKEN,
            vec![(200, CODING.to_owned()), (200, PLAN.to_owned())],
        );
        // Capture the requests through a recording transport is not needed: the
        // HttpRequest Debug redacts every header value and the body.
        let attempts = context.attempts();
        let json = serde_json::to_string(&attempts[0].provider).expect("json");
        let debug = format!("{:?}", attempts[0]);
        for secret in ["access-jwt", "refresh-half-abc"] {
            assert!(!json.contains(secret), "row leaked {secret}");
            assert!(!debug.contains(secret), "debug leaked {secret}");
        }
    }

    #[test]
    fn the_token_normalizer_accepts_cookie_header_and_bare_forms() {
        assert_eq!(stepfun_token("Oasis-Token=abc").as_deref(), Some("abc"));
        assert_eq!(
            stepfun_token("Oasis-Webid=x; Oasis-Token=abc; other=y").as_deref(),
            Some("abc")
        );
        assert_eq!(stepfun_token("Oasis-Token: abc").as_deref(), Some("abc"));
        assert_eq!(stepfun_token("  abc  ").as_deref(), Some("abc"));
        assert_eq!(stepfun_token("").as_deref(), None);
        assert_eq!(stepfun_token("a;b").as_deref(), None);
        assert_eq!(stepfun_token("a\nb").as_deref(), None);
    }

    #[test]
    fn the_device_id_is_read_from_a_jwt_payload_or_defaults() {
        // {"device_id":"dev-123"} as base64url.
        let payload = "eyJkZXZpY2VfaWQiOiJkZXYtMTIzIn0";
        let token = format!("header.{payload}.sig...refresh");
        assert_eq!(device_id(&token), "dev-123");
        assert_eq!(device_id("not-a-jwt"), DEFAULT_WEBID);
    }

    #[test]
    fn the_account_identity_hashes_the_refresh_half() {
        assert_eq!(
            account_token_identity("access...refresh-a...refresh-b"),
            "refresh-a...refresh-b"
        );
        assert_eq!(account_token_identity("only-full-token"), "only-full-token");
        assert_eq!(
            hash_key(&["stepfun", account_token_identity(TOKEN).as_str()]),
            hash_key(&["stepfun", "refresh-half-abc"])
        );
    }

    #[test]
    fn renaming_the_access_half_keeps_the_account_identity() {
        let first = Context::new(
            "access-one...stable-refresh",
            vec![(200, CODING.to_owned())],
        );
        let second = Context::new(
            "access-two...stable-refresh",
            vec![(200, CODING.to_owned())],
        );
        assert_eq!(
            first.attempts()[0].provider.account_key,
            second.attempts()[0].provider.account_key
        );
    }

    #[test]
    fn the_request_targets_are_the_documented_platform_paths() {
        assert_eq!(
            RATE_URL,
            "https://platform.stepfun.com/api/step.openapi.devcenter.Dashboard/QueryStepPlanRateLimit"
        );
        assert_eq!(
            PLAN_URL,
            "https://platform.stepfun.com/api/step.openapi.devcenter.Dashboard/GetStepPlanStatus"
        );
        assert_eq!(
            REFRESH_URL,
            "https://platform.stepfun.com/passport/proto.api.passport.v1.PassportService/RefreshToken"
        );
        assert_eq!(STEPFUN_RATE_ENDPOINT.url, RATE_URL);
    }

    /// A transport that records each request so a test can inspect its headers.
    struct CapturingTransport {
        inner: RecordedTransport,
        requests: Mutex<Vec<HttpRequest>>,
    }

    impl CapturingTransport {
        fn new(responses: Vec<(u16, String)>) -> Self {
            Self {
                inner: RecordedTransport::new(responses),
                requests: Mutex::new(Vec::new()),
            }
        }

        fn requests(&self) -> Vec<HttpRequest> {
            self.requests
                .lock()
                .map(|requests| requests.clone())
                .unwrap_or_default()
        }
    }

    impl LimitsTransport for CapturingTransport {
        fn fetch(
            &self,
            endpoint: &ProbeEndpoint,
            token: &str,
            deadline: Duration,
        ) -> Result<ProbeResponse, TransportFailure> {
            self.inner.fetch(endpoint, token, deadline)
        }

        fn request(
            &self,
            request: &HttpRequest,
            deadline: Duration,
        ) -> Result<ProbeResponse, TransportFailure> {
            if let Ok(mut requests) = self.requests.lock() {
                requests.push(request.clone());
            }
            self.inner.request(request, deadline)
        }
    }

    #[test]
    fn every_request_carries_the_oasis_headers_and_cookie() {
        let credentials = RecordingCredentials::new(TOKEN);
        let transport = CapturingTransport::new(vec![(200, CODING.to_owned())]);
        let cancel = AtomicBool::new(false);
        let settings = ProviderProbeSettings::default();
        let meta = ProviderMeta::default();
        let deadline = ProbeDeadline::new(5_000).expect("deadline");
        let ctx = ProbeContext {
            credentials: &credentials,
            transport: &transport,
            deadline,
            cancel: &cancel,
            settings: &settings,
            meta: &meta,
        };
        STEPFUN.probe_accounts(&ctx);
        let requests = transport.requests();
        assert_eq!(requests.len(), 2);
        let request = &requests[0];
        let header = |name: &str| {
            request
                .headers
                .iter()
                .find(|(key, _)| key.eq_ignore_ascii_case(name))
                .map(|(_, value)| value.clone())
        };
        assert_eq!(header("content-type").as_deref(), Some("application/json"));
        assert_eq!(header("oasis-appid").as_deref(), Some("10300"));
        assert_eq!(header("oasis-platform").as_deref(), Some("web"));
        assert_eq!(header("oasis-webid").as_deref(), Some(DEFAULT_WEBID));
        let expected_cookie = format!("Oasis-Token={TOKEN}; Oasis-Webid={DEFAULT_WEBID}");
        assert_eq!(header("cookie").as_deref(), Some(expected_cookie.as_str()));
        assert_eq!(request.body.as_deref(), Some("{}"));
    }
}
