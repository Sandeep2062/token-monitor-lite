//! Grok (xAI) quota provider.
//!
//! Ports the **web** half of `fetchGrokLimits` (`providers/grok/limits.js`):
//! `POST https://grok.com/grok_api_v2.GrokBuildBilling/GetGrokCreditsConfig` as
//! gRPC-web, carrying a bearer token from the keyring.
//!
//! What is deliberately not ported
//! -------------------------------
//! Upstream prefers a **CLI RPC** when the credential came from
//! `~/.grok/auth.json`: it spawns `grok agent stdio` and speaks JSON-RPC. That
//! credential file is out of scope (spec §2.1.3), and `shouldTryGrokRpc` in the
//! reference only takes that path for an `auth.json`-sourced credential, so a
//! keyring bearer token lands on the web lane exactly as it does here. The
//! `auth.json` read, the WSL home walk and the env proxy routing are likewise
//! not ported.
//!
//! Two payload shapes are read
//! ---------------------------
//! * [`parse_billing`] — the JSON `x.ai/billing` envelope. This is what
//!   [`LimitProvider::normalize`] maps, so the mapping layer stays testable from
//!   a recorded fixture.
//! * [`parse_grpc_web_billing`] — the protobuf `GetGrokCreditsConfig` response,
//!   which is what the live endpoint returns. It is scanned generically: the
//!   usage percentage is the first plausible `float` at field path `…1`, and the
//!   reset is the smallest future timestamp in the epoch-second range, with the
//!   documented `1.5.1` path preferred.
//!
//! Window kind comes from the billing cycle length, not from a name: 4–12 days
//! is `Weekly`, 20–45 days is `Monthly`, anything else is `Billing`.

use serde_json::Value;

use super::{
    CredentialLane, LimitProvider, ProbeContext, ProviderFixture, ProviderMeta, hash_key,
    number_or_null, percent_round3, secret_text, status_for_http, transport_status,
};
use crate::limits::provider::{LimitSource, LimitsProvider};
use crate::limits::status::LimitStatus;
use crate::limits::store::Attempt;
use crate::limits::transport::{HttpRequest, ProbeEndpoint};
use crate::limits::window::{Window, WindowKind};

const BILLING_URL: &str = "https://grok.com/grok_api_v2.GrokBuildBilling/GetGrokCreditsConfig";

const GROK_ENDPOINT: ProbeEndpoint = ProbeEndpoint {
    provider: "grok",
    url: BILLING_URL,
    credential: "providers/grok/bearerToken",
};

/// An empty gRPC-web request: one uncompressed, zero-length frame.
const GRPC_EMPTY_FRAME: [u8; 5] = [0, 0, 0, 0, 0];

const FIXTURES: &[ProviderFixture] = &[
    ProviderFixture {
        name: "success",
        status: 200,
        body: r#"{"config":{"creditUsagePercent":42.5,"currentPeriod":{"start":"2026-11-01T00:00:00Z","end":"2026-12-01T00:00:00Z"}}}"#,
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
pub struct GrokProvider;

pub static GROK: GrokProvider = GrokProvider;

/// A window kind from a billing-cycle length in minutes.
fn billing_label(minutes: Option<u64>) -> &'static str {
    let Some(minutes) = minutes.filter(|minutes| *minutes > 0) else {
        return "Monthly";
    };
    let days = minutes / (24 * 60);
    if (4..=12).contains(&days) {
        "Weekly"
    } else if (20..=45).contains(&days) {
        "Monthly"
    } else {
        "Billing"
    }
}

/// A window from a `(used, limit)` pair; `None` when either is unusable.
fn build_window(
    label: &str,
    used: Option<f64>,
    limit: Option<f64>,
    resets_at: Option<String>,
    minutes: Option<u64>,
) -> Option<Window> {
    let (used, limit) = (used?, limit?);
    if !used.is_finite() || !limit.is_finite() || limit <= 0.0 {
        return None;
    }
    let mut window = Window::new(WindowKind::Billing);
    window.label = Some(label.to_owned());
    window.used_percent = Some(percent_round3((used / limit) * 100.0));
    window.resets_at = resets_at;
    window.window_minutes = minutes;
    window.show_meter = true;
    Some(window)
}

/// The minutes between two instants.
fn cycle_minutes(start: Option<&Value>, end: Option<&Value>) -> Option<u64> {
    let start = start
        .and_then(Value::as_str)
        .and_then(crate::limits::window::parse_instant_ms)?;
    let end = end
        .and_then(Value::as_str)
        .and_then(crate::limits::window::parse_instant_ms)?;
    (end > start).then(|| ((end - start) / 60_000).max(0) as u64)
}

/// The JSON `x.ai/billing` shape.
///
/// The newer credits-config fields win when present; `monthlyLimit`/`used` stay
/// supported for the CLI's current response compatibility.
pub(crate) fn parse_billing(body: &Value) -> Option<Vec<Window>> {
    let root = if body.get("config").is_some() {
        &body["config"]
    } else {
        body
    };
    if !root.is_object() {
        return None;
    }
    let period = if root["currentPeriod"].is_object() {
        &root["currentPeriod"]
    } else {
        &root["current_period"]
    };
    let period_start = period
        .get("start")
        .or_else(|| period.get("billingPeriodStart"));
    let period_end = period.get("end").or_else(|| period.get("billingPeriodEnd"));
    let minutes = cycle_minutes(period_start, period_end);
    let resets_at = period_end
        .and_then(Value::as_str)
        .and_then(super::normalise_instant);

    if let Some(percent) = number_or_null(&root["creditUsagePercent"])
        .or_else(|| number_or_null(&root["credit_usage_percent"]))
    {
        let forced = ["type", "period_type", "periodType"]
            .iter()
            .find_map(|key| period[*key].as_str())
            .map(str::to_ascii_uppercase)
            .unwrap_or_default();
        let label = if forced.contains("WEEK") {
            "Weekly"
        } else if forced.contains("MONTH") {
            "Monthly"
        } else {
            billing_label(minutes)
        };
        // The percent is already 0-100 usage, so it is modelled against 100.
        return build_window(label, Some(percent), Some(100.0), resets_at, minutes)
            .map(|window| vec![window]);
    }

    let used = number_or_null(&root["used"])
        .or_else(|| number_or_null(&root["totalUsed"]))
        .or_else(|| number_or_null(&root["usage"]["totalUsed"]))
        .or_else(|| number_or_null(&root["usage"]["includedUsed"]));
    let limit = number_or_null(&root["monthlyLimit"]);
    build_window(billing_label(minutes), used, limit, resets_at, minutes).map(|window| vec![window])
}

/// One varint, and where it ended.
fn read_varint(bytes: &[u8], start: usize) -> Option<(u64, usize)> {
    let mut value: u128 = 0;
    let mut shift = 0_u32;
    let mut offset = start;
    while offset < bytes.len() && shift <= 63 {
        let byte = bytes[offset];
        value |= u128::from(byte & 0x7f) << shift;
        offset += 1;
        if byte & 0x80 == 0 {
            return Some((u64::try_from(value).ok()?, offset));
        }
        shift += 7;
    }
    None
}

/// A field the protobuf scan found.
#[derive(Clone, Debug)]
struct Field {
    path: Vec<u32>,
    /// The `fixed32` float value, or the varint value widened.
    value: f64,
    order: usize,
    fixed32: bool,
}

/// `scanGrokProto`: every varint and `fixed32` field, with its path.
///
/// A malformed frame stops the scan and keeps what it read, matching the
/// reference's tolerant walk.
fn scan_proto(bytes: &[u8], depth: usize, path: &[u32], out: &mut Vec<Field>) {
    if bytes.is_empty() || depth > 8 {
        return;
    }
    let mut offset = 0;
    while offset < bytes.len() {
        let Some((key, next)) = read_varint(bytes, offset) else {
            return;
        };
        offset = next;
        let field = (key / 8) as u32;
        let wire = key % 8;
        if field == 0 {
            return;
        }
        let mut next_path = path.to_vec();
        next_path.push(field);
        match wire {
            0 => {
                let Some((value, next)) = read_varint(bytes, offset) else {
                    return;
                };
                out.push(Field {
                    path: next_path,
                    value: value as f64,
                    order: out.len(),
                    fixed32: false,
                });
                offset = next;
            }
            1 => {
                if offset + 8 > bytes.len() {
                    return;
                }
                offset += 8;
            }
            2 => {
                let Some((length, next)) = read_varint(bytes, offset) else {
                    return;
                };
                offset = next;
                let end = offset.saturating_add(length as usize);
                if end > bytes.len() {
                    return;
                }
                if length > 0 {
                    scan_proto(&bytes[offset..end], depth + 1, &next_path, out);
                }
                offset = end;
            }
            5 => {
                if offset + 4 > bytes.len() {
                    return;
                }
                let value = f32::from_le_bytes([
                    bytes[offset],
                    bytes[offset + 1],
                    bytes[offset + 2],
                    bytes[offset + 3],
                ]) as f64;
                out.push(Field {
                    path: next_path,
                    value,
                    order: out.len(),
                    fixed32: true,
                });
                offset += 4;
            }
            _ => return,
        }
    }
}

/// The gRPC-web data frames (those without the trailer flag).
fn grpc_data_frames(bytes: &[u8]) -> Vec<&[u8]> {
    let mut frames = Vec::new();
    let mut offset = 0;
    while offset + 5 <= bytes.len() {
        let flags = bytes[offset];
        let length = u32::from_be_bytes([
            bytes[offset + 1],
            bytes[offset + 2],
            bytes[offset + 3],
            bytes[offset + 4],
        ]) as usize;
        let start = offset + 5;
        let end = start.saturating_add(length);
        if end > bytes.len() {
            return Vec::new();
        }
        if flags & 0x80 == 0 {
            frames.push(&bytes[start..end]);
        }
        offset = end;
    }
    frames
}

/// The trailers' `grpc-status` and `grpc-message`, when the body carries them.
fn grpc_trailers(
    body: &[u8],
    headers: &std::collections::BTreeMap<String, String>,
) -> (String, String) {
    let mut status = headers.get("grpc-status").cloned().unwrap_or_default();
    let mut message = headers.get("grpc-message").cloned().unwrap_or_default();
    let mut offset = 0;
    while offset + 5 <= body.len() {
        let flags = body[offset];
        let length = u32::from_be_bytes([
            body[offset + 1],
            body[offset + 2],
            body[offset + 3],
            body[offset + 4],
        ]) as usize;
        let start = offset + 5;
        let end = start.saturating_add(length);
        if end > body.len() {
            break;
        }
        if flags & 0x80 != 0 {
            let text = String::from_utf8_lossy(&body[start..end]);
            for line in text.split(['\r', '\n']) {
                let Some((name, value)) = line.split_once(':') else {
                    continue;
                };
                match name.trim().to_ascii_lowercase().as_str() {
                    "grpc-status" => status = value.trim().to_owned(),
                    "grpc-message" => message = value.trim().to_owned(),
                    _ => {}
                }
            }
        }
        offset = end;
    }
    (status, message)
}

/// Whether a gRPC status means the credential was rejected.
fn grpc_status_failure(status: &str, message: &str) -> Option<LimitStatus> {
    if status.is_empty() || status == "0" {
        return None;
    }
    let Ok(code) = status.parse::<i64>() else {
        return Some(LimitStatus::Unavailable);
    };
    let lower = percent_decode_lossy(message).to_ascii_lowercase();
    let authentication = code == 16
        || (code == 7
            && (lower.contains("bad-credentials")
                || lower.contains("unauthenticated")
                || (lower.contains("oauth2") && lower.contains("could not be validated"))
                || (lower.contains("access token")
                    && (lower.contains("invalid")
                        || lower.contains("expired")
                        || lower.contains("could not be validated")))));
    Some(if authentication {
        LimitStatus::Unauthorized
    } else {
        LimitStatus::Unavailable
    })
}

fn percent_decode_lossy(value: &str) -> String {
    let bytes = value.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%'
            && let Some(hex) = value.get(index + 1..index + 3)
            && let Ok(byte) = u8::from_str_radix(hex, 16)
        {
            out.push(byte);
            index += 3;
            continue;
        }
        out.push(bytes[index]);
        index += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Whether the body is a bare protobuf message rather than framed.
fn looks_like_proto(bytes: &[u8]) -> bool {
    let Some(first) = bytes.first() else {
        return false;
    };
    let field = first >> 3;
    let wire = first & 0x07;
    field > 0 && matches!(wire, 0 | 1 | 2 | 5)
}

/// `parseGrokGrpcWebBilling`: the credits-config response as one window.
pub(crate) fn parse_grpc_web_billing(body: &[u8], now_ms: i64) -> Option<Vec<Window>> {
    let mut payloads = grpc_data_frames(body);
    if payloads.is_empty() && looks_like_proto(body) {
        payloads.push(body);
    }
    if payloads.is_empty() {
        return None;
    }
    let mut fields = Vec::new();
    for payload in payloads {
        scan_proto(payload, 0, &[], &mut fields);
    }

    // The usage percentage: the first plausible float whose last path element
    // is 1, shortest path first, then in wire order.
    let percent = fields
        .iter()
        .filter(|field| field.fixed32 && field.path.last() == Some(&1))
        .filter(|field| field.value.is_finite() && (0.0..=100.0).contains(&field.value))
        .min_by(|left, right| {
            left.path
                .len()
                .cmp(&right.path.len())
                .then(left.order.cmp(&right.order))
        })
        .map(|field| field.value);

    // Timestamps: a plausible epoch second. The reset is the earliest one still
    // in the future, preferring the documented `1.5.1` path.
    let timestamps = fields
        .iter()
        .filter(|field| !field.fixed32)
        .filter(|field| (1_700_000_000.0..=2_100_000_000.0).contains(&field.value))
        .map(|field| (field.path.clone(), field.value as i64 * 1000))
        .collect::<Vec<_>>();
    let preferred_start = timestamps
        .iter()
        .filter(|(path, _)| *path == [1, 4, 1])
        .map(|(_, ms)| *ms)
        .max();
    let preferred_reset = timestamps
        .iter()
        .filter(|(path, ms)| *path == [1, 5, 1] && *ms > now_ms)
        .map(|(_, ms)| *ms)
        .min()
        .or_else(|| {
            timestamps
                .iter()
                .filter(|(_, ms)| *ms > now_ms)
                .map(|(_, ms)| *ms)
                .min()
        });

    // A payload with a period but no float at all is a genuinely untouched
    // account: the reference reads that as 0%, not as unparseable.
    let has_period = fields.iter().any(|field| {
        let path = field.path.as_slice();
        (path.first() == Some(&1) && path.get(1) == Some(&6))
            || *path == [1, 8, 1] && matches!(field.value as i64, 1 | 2)
    });
    let percent = match percent {
        Some(percent) => percent,
        None if preferred_reset.is_some() && has_period && !fields.iter().any(|f| f.fixed32) => 0.0,
        None => return None,
    };

    let resets_at = preferred_reset.and_then(|ms| {
        chrono::DateTime::from_timestamp_millis(ms)
            .map(|instant| instant.to_rfc3339_opts(chrono::SecondsFormat::Millis, true))
    });
    let minutes = match (preferred_start, preferred_reset) {
        (Some(start), Some(end)) if end > start => Some(((end - start) / 60_000).max(0) as u64),
        _ => preferred_reset.map(|end| ((end - now_ms).max(0) / 60_000) as u64),
    };
    build_window(
        billing_label(minutes),
        Some(percent),
        Some(100.0),
        resets_at,
        minutes,
    )
    .map(|window| vec![window])
}

/// The account identity: the OIDC `iss`/`sub` pair when the token is a JWT,
/// else a digest of the token itself.
///
/// xAI OIDC tokens rotate, but their issuer/subject pair identifies the same
/// account. Email is display metadata and is not a safe substitute.
fn account_key(token: &str) -> String {
    let parts = token.split('.').collect::<Vec<_>>();
    if parts.len() == 3
        && parts.iter().all(|part| {
            !part.is_empty()
                && part
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
        })
        && let Some(claims) = super::base64url_decode(parts[1])
        && let Ok(claims) = serde_json::from_slice::<Value>(&claims)
        && claims["iss"].as_str() == Some("https://auth.x.ai")
        && let Some(sub) = claims["sub"]
            .as_str()
            .map(str::trim)
            .filter(|sub| !sub.is_empty())
    {
        return hash_key(&["grok", "oidc", "https://auth.x.ai", sub]);
    }
    hash_key(&["grok", token])
}

/// The email an OIDC token carries, when it carries one.
fn token_email(token: &str) -> String {
    let parts = token.split('.').collect::<Vec<_>>();
    if parts.len() != 3 {
        return String::new();
    }
    super::base64url_decode(parts[1])
        .and_then(|claims| serde_json::from_slice::<Value>(&claims).ok())
        .and_then(|claims| {
            claims["email"]
                .as_str()
                .map(str::trim)
                .filter(|email| !email.is_empty())
                .map(str::to_owned)
        })
        .unwrap_or_default()
}

/// The one billing request.
fn grok_row(ctx: &ProbeContext<'_>, token: &str) -> Attempt {
    // The identity is decided before the request, so a rejection lands on the
    // same row a success would have used.
    let mut row = LimitsProvider::new("grok", LimitStatus::Unavailable, LimitSource::Web);
    row.account_key = account_key(token);
    row.account_email = token_email(token);
    row.account_label = "SuperGrok".to_owned();
    row.updated_at = Some(ctx.updated_at_iso());

    let request = HttpRequest::post_bytes("grok", BILLING_URL, GRPC_EMPTY_FRAME.to_vec())
        .with_header("authorization", format!("Bearer {token}"))
        .with_header("x-xai-token-auth", "xai-grok-cli")
        .with_header("accept", "*/*")
        .with_header("content-type", "application/grpc-web+proto")
        .with_header("user-agent", "Grok Build")
        .with_header("origin", "https://grok.com")
        .with_header("referer", "https://grok.com/?_s=usage")
        .with_header("x-grpc-web", "1")
        .with_header("x-user-agent", "connect-es/2.1.1");
    let response = match ctx.transport.request(&request, ctx.deadline.deadline()) {
        Ok(response) => response,
        Err(failure) => {
            row.status = transport_status(failure);
            return Attempt::new(ctx.meta.apply(row));
        }
    };
    if response.status == 401 || response.status == 403 {
        row.status = LimitStatus::Unauthorized;
        return Attempt::new(ctx.meta.apply(row));
    }
    if !response.is_success() {
        row.status = status_for_http(response.status);
        return Attempt::new(ctx.meta.apply(row));
    }
    let (status, message) = grpc_trailers(&response.body_bytes, &response.headers);
    if let Some(failure) = grpc_status_failure(&status, &message) {
        row.status = failure;
        return Attempt::new(ctx.meta.apply(row));
    }
    match parse_grpc_web_billing(&response.body_bytes, ctx.effective_now_ms()) {
        Some(windows) => {
            row.status = LimitStatus::Ok;
            row.windows = windows;
        }
        None => row.status = LimitStatus::Unavailable,
    }
    Attempt::new(ctx.meta.apply(row))
}

impl LimitProvider for GrokProvider {
    fn id(&self) -> &'static str {
        "grok"
    }

    fn credential_lane(&self) -> CredentialLane {
        CredentialLane::fixed("web", LimitSource::Web, "providers/grok/bearerToken")
    }

    fn endpoint(&self) -> ProbeEndpoint {
        GROK_ENDPOINT
    }

    fn normalize(&self, payload: &Value, meta: &ProviderMeta) -> Option<Attempt> {
        let windows = parse_billing(payload)?;
        if windows.is_empty() {
            return None;
        }
        let mut row = LimitsProvider::new("grok", LimitStatus::Ok, LimitSource::Web);
        row.windows = windows;
        row.account_label = "SuperGrok".to_owned();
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
            grok_row(ctx, &token)
        });
        vec![attempt]
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::limits::providers::testkit::Harness;

    const TOKEN: &str = "grok-bearer-token";

    fn harness(responses: Vec<(u16, String)>) -> Harness {
        Harness::new(&[("providers/grok/bearerToken", TOKEN)], responses)
    }

    #[test]
    fn the_json_billing_shape_maps_one_monthly_window() {
        let windows = parse_billing(&serde_json::from_str(
            r#"{"config":{"creditUsagePercent":42.5,"currentPeriod":{"start":"2026-11-01T00:00:00Z","end":"2026-12-01T00:00:00Z"}}}"#,
        )
        .expect("json"))
        .expect("windows");
        assert_eq!(windows.len(), 1);
        assert_eq!(windows[0].label.as_deref(), Some("Monthly"));
        assert_eq!(windows[0].used_percent, Some(42.5));
        assert_eq!(windows[0].window_minutes, Some(43_200));
        // `normalise_instant` keeps the wire spelling it accepted.
        assert_eq!(
            windows[0].resets_at.as_deref(),
            Some("2026-12-01T00:00:00Z")
        );
    }

    #[test]
    fn a_weekly_period_is_labelled_weekly() {
        let windows = parse_billing(&serde_json::from_str(
            r#"{"creditUsagePercent":10,"currentPeriod":{"start":"2026-11-10T00:00:00Z","end":"2026-11-17T00:00:00Z"}}"#,
        )
        .expect("json"))
        .expect("windows");
        assert_eq!(windows[0].label.as_deref(), Some("Weekly"));
        assert_eq!(windows[0].window_minutes, Some(10_080));
    }

    #[test]
    fn the_monthly_limit_shape_is_the_fallback() {
        let windows = parse_billing(&serde_json::from_str(
            r#"{"monthlyLimit":1000,"usage":{"totalUsed":250},"billingCycle":{"billingPeriodStart":"2026-11-01T00:00:00Z","billingPeriodEnd":"2026-12-01T00:00:00Z"}}"#,
        )
        .expect("json"))
        .expect("windows");
        assert_eq!(windows[0].used_percent, Some(25.0));
    }

    #[test]
    fn a_body_with_no_quota_is_not_a_window() {
        assert!(parse_billing(&serde_json::from_str(r#"{"config":{}}"#).expect("json")).is_none());
        assert!(parse_billing(&serde_json::from_str(r#"{}"#).expect("json")).is_none());
    }

    #[test]
    fn the_billing_cycle_length_names_the_window() {
        assert_eq!(billing_label(Some(10_080)), "Weekly");
        assert_eq!(billing_label(Some(43_200)), "Monthly");
        assert_eq!(billing_label(Some(1_440)), "Billing");
        // No period at all is monthly, the reference's default.
        assert_eq!(billing_label(None), "Monthly");
    }

    /// One gRPC-web frame: a `float` at `1.1`, then the two period timestamps.
    fn proto_frame(percent: f32, start_seconds: u32, end_seconds: u32) -> Vec<u8> {
        let mut message = Vec::new();
        // field 1, wire 2 (length-delimited): nested message
        let mut nested = Vec::new();
        // field 1, wire 5 (fixed32)
        nested.push((1 << 3) | 5);
        nested.extend_from_slice(&percent.to_le_bytes());
        // field 4, wire 2: period submessage { field 1, wire 0: start }
        let mut period = Vec::new();
        period.push(1 << 3);
        period.extend_from_slice(&varint(start_seconds as u64));
        nested.push((4 << 3) | 2);
        nested.extend_from_slice(&varint(period.len() as u64));
        nested.extend_from_slice(&period);
        // field 5, wire 2: reset submessage { field 1, wire 0: end }
        let mut reset = Vec::new();
        reset.push(1 << 3);
        reset.extend_from_slice(&varint(end_seconds as u64));
        nested.push((5 << 3) | 2);
        nested.extend_from_slice(&varint(reset.len() as u64));
        nested.extend_from_slice(&reset);
        message.push((1 << 3) | 2);
        message.extend_from_slice(&varint(nested.len() as u64));
        message.extend_from_slice(&nested);
        // One uncompressed frame around it.
        let mut frame = vec![0u8];
        frame.extend_from_slice(&(message.len() as u32).to_be_bytes());
        frame.extend_from_slice(&message);
        frame
    }

    fn varint(mut value: u64) -> Vec<u8> {
        let mut out = Vec::new();
        loop {
            let byte = (value & 0x7f) as u8;
            value >>= 7;
            if value == 0 {
                out.push(byte);
                return out;
            }
            out.push(byte | 0x80);
        }
    }

    #[test]
    fn the_grpc_web_frame_maps_the_percentage_and_reset() {
        // 2026-11-01T00:00:00Z and 2026-12-01T00:00:00Z.
        let frame = proto_frame(42.5, 1_793_491_200, 1_796_083_200);
        let now = 1_794_744_000_000_i64;
        let windows = parse_grpc_web_billing(&frame, now).expect("windows");
        assert_eq!(windows.len(), 1);
        assert_eq!(windows[0].used_percent, Some(42.5));
        assert_eq!(windows[0].window_minutes, Some(43_200));
        assert_eq!(windows[0].label.as_deref(), Some("Monthly"));
        assert_eq!(
            windows[0].resets_at.as_deref(),
            Some("2026-12-01T00:00:00.000Z")
        );
    }

    #[test]
    fn a_bare_protobuf_message_is_read_without_a_frame() {
        let framed = proto_frame(10.0, 1_793_491_200, 1_796_083_200);
        // Strip the five-byte frame header.
        let bare = &framed[5..];
        assert!(parse_grpc_web_billing(bare, 1_794_744_000_000).is_some());
    }

    #[test]
    fn an_unparseable_body_is_not_a_window() {
        assert!(parse_grpc_web_billing(b"not a protobuf", 0).is_none());
        assert!(parse_grpc_web_billing(&[], 0).is_none());
    }

    #[test]
    fn a_rejected_grpc_status_is_unauthorized() {
        assert_eq!(
            grpc_status_failure("16", ""),
            Some(LimitStatus::Unauthorized)
        );
        assert_eq!(
            grpc_status_failure("7", "bad-credentials"),
            Some(LimitStatus::Unauthorized)
        );
        assert_eq!(
            grpc_status_failure("7", "access token expired"),
            Some(LimitStatus::Unauthorized)
        );
        assert_eq!(
            grpc_status_failure("13", "boom"),
            Some(LimitStatus::Unavailable)
        );
        assert_eq!(grpc_status_failure("0", ""), None);
    }

    #[test]
    fn the_trailers_are_read_from_a_body_frame() {
        let mut body = vec![0x80u8];
        let trailer = "grpc-status: 16\r\ngrpc-message: nope\r\n";
        body.extend_from_slice(&(trailer.len() as u32).to_be_bytes());
        body.extend_from_slice(trailer.as_bytes());
        let (status, message) = grpc_trailers(&body, &std::collections::BTreeMap::new());
        assert_eq!(status, "16");
        assert_eq!(message, "nope");
    }

    #[test]
    fn a_jwt_identity_uses_the_issuer_and_subject() {
        // {"iss":"https://auth.x.ai","sub":"user-1","email":"a@example.com"}
        let payload = "eyJpc3MiOiJodHRwczovL2F1dGgueC5haSIsInN1YiI6InVzZXItMSIsImVtYWlsIjoiYUBleGFtcGxlLmNvbSJ9";
        let token = format!("header.{payload}.sig");
        assert_eq!(
            account_key(&token),
            hash_key(&["grok", "oidc", "https://auth.x.ai", "user-1"])
        );
        assert_eq!(token_email(&token), "a@example.com");
        // A rotating token for the same subject keeps its identity.
        assert_eq!(
            account_key(&token),
            account_key(&format!("other.{payload}.sig2"))
        );
    }

    #[test]
    fn an_opaque_token_is_hashed_whole() {
        assert_eq!(account_key("opaque"), hash_key(&["grok", "opaque"]));
        assert_eq!(token_email("opaque"), "");
    }

    #[test]
    fn a_successful_frame_is_ok() {
        let frame = proto_frame(15.0, 1_793_491_200, 1_796_083_200);
        let mut harness = harness(vec![]);
        harness.transport =
            crate::limits::transport::RecordedTransport::with_bytes(vec![(200, frame)]);
        let attempts = GROK.probe_accounts(&harness.context());
        let row = &attempts[0].provider;
        assert_eq!(row.status, LimitStatus::Ok);
        assert_eq!(row.source, LimitSource::Web);
        assert_eq!(row.windows.len(), 1);
        assert_eq!(row.account_label, "SuperGrok");
    }

    #[test]
    fn a_rejected_bearer_token_is_unauthorized_with_the_identity_kept() {
        let context = harness(vec![(401, "{}".to_owned())]);
        let attempts = GROK.probe_accounts(&context.context());
        let row = &attempts[0].provider;
        assert_eq!(row.status, LimitStatus::Unauthorized);
        assert_eq!(row.account_key, account_key(TOKEN));
    }

    #[test]
    fn a_missing_token_makes_no_request() {
        let context = Harness::new(&[], vec![(200, "{}".to_owned())]);
        let attempts = GROK.probe_accounts(&context.context());
        assert_eq!(attempts[0].provider.status, LimitStatus::NotConfigured);
        assert!(context.transport.recorded_requests().is_empty());
    }

    #[test]
    fn no_row_or_debug_output_carries_the_token() {
        let context = harness(vec![(401, "{}".to_owned())]);
        let attempts = GROK.probe_accounts(&context.context());
        assert!(
            !serde_json::to_string(&attempts[0].provider)
                .expect("json")
                .contains(TOKEN)
        );
        assert!(!format!("{:?}", attempts[0]).contains(TOKEN));
    }

    #[test]
    fn the_lane_and_endpoint_agree() {
        assert_eq!(GROK.endpoint().provider, "grok");
        assert_eq!(
            GROK.credential_lane().credential_id("grok"),
            GROK.endpoint().credential_id()
        );
    }
}
