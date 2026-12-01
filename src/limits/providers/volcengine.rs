//! Volcengine (Ark / Coding Plan / Agent Plan) quota provider.
//!
//! Ports `fetchVolcengineLimits` (`providers/volcengine/limits.js`): the signed
//! Coding Plan and Agent Plan OpenAPI calls, the unsigned Ark API probe, and the
//! HMAC-SHA256 request signing the two plan calls need. The `arkcli` discovery
//! lane is deliberately not ported — this build reads only the keyring and never
//! launches a CLI (spec §3) — and a configured key never falls back to another
//! account or credential source on failure.

use serde_json::Value;

use super::{
    CredentialLane, LimitProvider, ProbeContext, ProviderFixture, ProviderMeta, alias,
    clean_secret, credential_error_status, failure, hash_key, hmac_sha256, hmac_sha256_hex,
    number_or_null, sha256_hex, transport_status,
};
use crate::limits::provider::{LimitSource, LimitsProvider};
use crate::limits::status::LimitStatus;
use crate::limits::store::Attempt;
use crate::limits::transport::{HttpRequest, ProbeEndpoint, ProbeResponse};
use crate::limits::window::{Window, WindowKind};

const VOLCENGINE_CODING_PLAN_URL: &str =
    "https://open.volcengineapi.com/?Action=GetCodingPlanUsage&Version=2024-01-01";
const VOLCENGINE_AGENT_PLAN_URL: &str =
    "https://open.volcengineapi.com/?Action=GetAFPUsage&Version=2024-01-01";
const VOLCENGINE_ARK_URL: &str = "https://ark.cn-beijing.volces.com/api/coding/v3/chat/completions";

const VOLCENGINE_DEFAULT_REGION: &str = "cn-beijing";
const VOLCENGINE_SERVICE: &str = "ark";
const VOLCENGINE_SIGNED_HEADERS: &str = "content-type;host;x-content-sha256;x-date";
const VOLCENGINE_CONTENT_TYPE: &str = "application/x-www-form-urlencoded; charset=utf-8";

const SESSION_MINUTES: u64 = 5 * 60;
const DAILY_MINUTES: u64 = 24 * 60;
const WEEKLY_MINUTES: u64 = 7 * 24 * 60;
const MONTHLY_MINUTES: u64 = 30 * 24 * 60;

/// The Ark probe models, tried in order until one answers about the key.
const ARK_PROBE_MODELS: [&str; 3] = [
    "doubao-seed-2.0-code",
    "doubao-1.5-pro-32k",
    "doubao-lite-32k",
];

const FIXTURES: &[ProviderFixture] = &[
    ProviderFixture {
        name: "success",
        status: 200,
        body: r#"{"Result":{"Status":"ok","PlanName":"Coding Pro","QuotaUsage":[{"Level":"session","Percent":25,"ResetTimestamp":1794744000000},{"Level":"weekly","Percent":40},{"Level":"monthly","Percent":10}]}}"#,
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

#[derive(Clone, Copy, Debug, Default)]
pub struct VolcengineProvider;

pub static VOLCENGINE: VolcengineProvider = VolcengineProvider;

/// The primary identity a probe resolves from the stored fields.
#[derive(Clone, PartialEq)]
pub(crate) enum VolcCredentials {
    /// A plain Ark API key: unsigned, Bearer-authenticated.
    Ark { api_key: String, region: String },
    /// An `AKLT…` key pair: signs the OpenAPI plan requests.
    Signed {
        access_key_id: String,
        secret_access_key: String,
        api_key: Option<String>,
        region: String,
    },
}

impl std::fmt::Debug for VolcCredentials {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Ark { region, .. } => formatter
                .debug_struct("VolcCredentials::Ark")
                .field("api_key", &"[redacted]")
                .field("region", region)
                .finish(),
            Self::Signed { region, .. } => formatter
                .debug_struct("VolcCredentials::Signed")
                .field("access_key_id", &"[redacted]")
                .field("secret_access_key", &"[redacted]")
                .field("api_key", &"[redacted]")
                .field("region", region)
                .finish(),
        }
    }
}

/// The Agent Plan credential resolution.
#[derive(Clone, PartialEq)]
pub(crate) enum AgentCredentials {
    /// No override and no signed primary key: no Agent Plan row is attempted.
    None,
    /// The override fields hold something that cannot sign the OpenAPI request.
    Unusable { region: String },
    /// A usable signing pair; `explicit` says whether the person supplied it.
    Signed {
        access_key_id: String,
        secret_access_key: String,
        region: String,
        explicit: bool,
    },
}

impl std::fmt::Debug for AgentCredentials {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::None => formatter.write_str("AgentCredentials::None"),
            Self::Unusable { region } => formatter
                .debug_struct("AgentCredentials::Unusable")
                .field("region", region)
                .finish(),
            Self::Signed {
                region, explicit, ..
            } => formatter
                .debug_struct("AgentCredentials::Signed")
                .field("access_key_id", &"[redacted]")
                .field("secret_access_key", &"[redacted]")
                .field("region", region)
                .field("explicit", explicit)
                .finish(),
        }
    }
}

fn is_volcengine_access_key_id(value: &str) -> bool {
    value.trim().to_lowercase().starts_with("aklt")
}

/// `volcengineCredentials`: the stored fields, resolved to one mode.
pub(crate) fn volcengine_credentials(
    access_key_id: &str,
    secret_access_key: &str,
    api_key: &str,
    region: &str,
) -> Option<VolcCredentials> {
    let region = clean_secret(region);
    let region = if region.is_empty() {
        VOLCENGINE_DEFAULT_REGION.to_owned()
    } else {
        region.to_lowercase()
    };
    let access_key_id = clean_secret(access_key_id);
    let secret_access_key = clean_secret(secret_access_key);
    let api_key = clean_secret(api_key);
    if !access_key_id.is_empty() && !is_volcengine_access_key_id(&access_key_id) {
        return Some(VolcCredentials::Ark {
            api_key: access_key_id,
            region,
        });
    }
    if !access_key_id.is_empty() && !secret_access_key.is_empty() {
        return Some(VolcCredentials::Signed {
            access_key_id,
            secret_access_key,
            api_key: (!api_key.is_empty()).then_some(api_key),
            region,
        });
    }
    if !api_key.is_empty() {
        return Some(VolcCredentials::Ark { api_key, region });
    }
    None
}

/// `volcengineAgentCredentials`: the optional Agent Plan override.
///
/// An inherited pair (no override) shares the Coding Plan key and region; an
/// explicit override that cannot sign is refused rather than silently reporting
/// a different account's plan.
pub(crate) fn volcengine_agent_credentials(
    agent_access_key_id: &str,
    agent_secret_access_key: &str,
    agent_region: &str,
    primary: &VolcCredentials,
) -> AgentCredentials {
    let access_key_id = clean_secret(agent_access_key_id);
    let secret_access_key = clean_secret(agent_secret_access_key);
    let region = clean_secret(agent_region);
    let region = if region.is_empty() {
        VOLCENGINE_DEFAULT_REGION.to_owned()
    } else {
        region.to_lowercase()
    };
    if !access_key_id.is_empty()
        && is_volcengine_access_key_id(&access_key_id)
        && !secret_access_key.is_empty()
    {
        return AgentCredentials::Signed {
            access_key_id,
            secret_access_key,
            region,
            explicit: true,
        };
    }
    if !access_key_id.is_empty() || !secret_access_key.is_empty() {
        return AgentCredentials::Unusable { region };
    }
    match primary {
        VolcCredentials::Signed {
            access_key_id,
            secret_access_key,
            region,
            ..
        } => AgentCredentials::Signed {
            access_key_id: access_key_id.clone(),
            secret_access_key: secret_access_key.clone(),
            region: region.clone(),
            explicit: false,
        },
        VolcCredentials::Ark { .. } => AgentCredentials::None,
    }
}

/// One failed request, keeping the HTTP status so the Agent lane can tell
/// "this key sees no plan" from a transient outage.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct VolcError {
    status: LimitStatus,
    http: Option<u16>,
}

fn status_for_volc(status: u16) -> LimitStatus {
    match status {
        401 | 403 => LimitStatus::Unauthorized,
        429 => LimitStatus::SourceRateLimited,
        _ => LimitStatus::Unavailable,
    }
}

/// `displayPlanText`: strip the tier prefix, normalize separators, title-case,
/// and upper-case the `AI` token.
pub(crate) fn volcengine_plan_text(value: &str) -> String {
    let raw = value.trim();
    if raw.is_empty() {
        return String::new();
    }
    let stripped = raw
        .get(.."PLAN_TIER_".len())
        .filter(|head| head.eq_ignore_ascii_case("PLAN_TIER_"))
        .map(|_| &raw["PLAN_TIER_".len()..])
        .unwrap_or(raw);
    stripped
        .split(['_', '-'])
        .flat_map(str::split_whitespace)
        .filter(|word| !word.is_empty())
        .map(|word| {
            if word.eq_ignore_ascii_case("ai") {
                "AI".to_owned()
            } else {
                let mut characters = word.chars();
                match characters.next() {
                    Some(first) => first.to_uppercase().collect::<String>() + characters.as_str(),
                    None => String::new(),
                }
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// `epochToIso`: positive epoch seconds or milliseconds.
fn epoch_to_iso(value: Option<&Value>) -> Option<String> {
    let raw = number_or_null(value?)?;
    if raw <= 0.0 {
        return None;
    }
    let millis = if raw < 20_000_000_000.0 {
        raw * 1000.0
    } else {
        raw
    };
    chrono::DateTime::from_timestamp_millis(millis as i64)
        .map(|instant| instant.to_rfc3339_opts(chrono::SecondsFormat::Millis, true))
}

fn clamp_percent(value: f64) -> f64 {
    value.clamp(0.0, 100.0)
}

/// `quotaWindow`: one `QuotaUsage` entry, mapped by its `Level`.
fn coding_quota_window(quota: &Value) -> Option<Window> {
    let level = alias(quota, &["Level", "level"])
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_lowercase();
    let used_percent = clamp_percent(number_or_null(alias(quota, &["Percent", "percent"])?)?);
    let resets_at = epoch_to_iso(alias(
        quota,
        &["ResetTimestamp", "resetTimestamp", "reset_time"],
    ));
    let (kind, label, minutes) = match level.as_str() {
        "session" | "5-hour" | "five_hour" | "5h" => {
            (WindowKind::Session, "5-hour", SESSION_MINUTES)
        }
        "weekly" | "week" => (WindowKind::Weekly, "Weekly", WEEKLY_MINUTES),
        "monthly" | "month" => (WindowKind::Billing, "Monthly", MONTHLY_MINUTES),
        _ => return None,
    };
    let mut window = Window::new(kind);
    window.label = Some(label.to_owned());
    window.used_percent = Some(used_percent);
    window.resets_at = resets_at;
    window.window_minutes = Some(minutes);
    window.show_meter = true;
    Some(window.normalize())
}

/// The plan label a Coding Plan result carries.
fn coding_plan_label(result: &Value) -> String {
    for field in [
        "PlanName",
        "planName",
        "PlanTier",
        "planTier",
        "ProductName",
        "productName",
        "PackageName",
        "packageName",
    ] {
        let label = volcengine_plan_text(result.get(field).and_then(Value::as_str).unwrap_or(""));
        if !label.is_empty() {
            return label;
        }
    }
    String::new()
}

/// The plan label an Agent Plan result carries.
fn agent_plan_label(result: &Value) -> String {
    for field in [
        "PlanType",
        "planType",
        "PlanName",
        "planName",
        "ProductName",
        "productName",
    ] {
        let label = volcengine_plan_text(result.get(field).and_then(Value::as_str).unwrap_or(""));
        if !label.is_empty() {
            return label;
        }
    }
    String::new()
}

/// A shared empty value, so a missing envelope never borrows a temporary.
static NULL_VALUE: Value = Value::Null;

/// The result envelope both OpenAPI responses share.
fn result_of(body: &Value) -> &Value {
    body.get("Result")
        .or_else(|| body.get("result"))
        .filter(|value| value.is_object())
        .unwrap_or(&NULL_VALUE)
}

/// The windows and labels a Coding Plan body describes.
pub(crate) struct CodingPlanUsage {
    pub plan: String,
    pub updated_at: Option<String>,
    pub windows: Vec<Window>,
}

/// `parseVolcengineCodingPlanUsage`.
pub(crate) fn parse_coding_plan_usage(body: &Value) -> CodingPlanUsage {
    let result = result_of(body);
    let quotas = alias(result, &["QuotaUsage", "quotaUsage"])
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let windows = quotas
        .iter()
        .filter_map(coding_quota_window)
        .collect::<Vec<_>>();
    CodingPlanUsage {
        plan: coding_plan_label(result),
        updated_at: epoch_to_iso(alias(result, &["UpdateTimestamp", "updateTimestamp"])),
        windows,
    }
}

/// `parseVolcengineAgentPlanUsage`.
///
/// GetAFPUsage reports absolute quota (`Quota`/`Used`/`ResetTime`) instead of the
/// Coding Plan's percentages; a `Quota` of zero means this tier omits the window.
pub(crate) fn parse_agent_plan_usage(body: &Value) -> (String, Vec<Window>) {
    let result = result_of(body);
    let mut windows = Vec::new();
    for (field, kind, label, minutes) in [
        (
            "AFPFiveHour",
            WindowKind::Session,
            "5-hour",
            SESSION_MINUTES,
        ),
        ("AFPDaily", WindowKind::Daily, "Daily", DAILY_MINUTES),
        ("AFPWeekly", WindowKind::Weekly, "Weekly", WEEKLY_MINUTES),
        (
            "AFPMonthly",
            WindowKind::Billing,
            "Monthly",
            MONTHLY_MINUTES,
        ),
    ] {
        let lower = field.to_lowercase();
        let Some(window) =
            alias(result, &[field, lower.as_str()]).filter(|value| value.is_object())
        else {
            continue;
        };
        let Some(quota) = alias(window, &["Quota", "quota"]).and_then(number_or_null) else {
            continue;
        };
        if quota <= 0.0 {
            continue;
        }
        let used = alias(window, &["Used", "used"]).and_then(number_or_null);
        let used_percent = used.map(|used| clamp_percent(used / quota * 100.0));
        let mut mapped = Window::new(kind);
        mapped.label = Some(label.to_owned());
        mapped.used = used;
        mapped.limit = Some(quota);
        mapped.remaining = used.map(|used| (quota - used).max(0.0));
        mapped.used_percent = used_percent;
        mapped.resets_at =
            epoch_to_iso(alias(window, &["ResetTime", "resetTime", "ResetTimestamp"]));
        mapped.window_minutes = Some(minutes);
        mapped.show_meter = used_percent.is_some();
        windows.push(mapped.normalize());
    }
    (agent_plan_label(result), windows)
}

/// `resetHeaderToIso`: epoch, ISO, a `1h30m` duration, or bare seconds.
pub(crate) fn reset_header_to_iso(value: &str, now_ms: i64) -> Option<String> {
    let raw = value.trim();
    if raw.is_empty() {
        return None;
    }
    if let Ok(number) = raw.parse::<f64>()
        && number.is_finite()
        && number > 0.0
    {
        if let Some(instant) = epoch_to_iso(Some(&Value::from(number))) {
            return Some(instant);
        }
        return chrono::DateTime::from_timestamp_millis(now_ms + (number * 1000.0) as i64)
            .map(|instant| instant.to_rfc3339_opts(chrono::SecondsFormat::Millis, true));
    }
    if let Ok(instant) = chrono::DateTime::parse_from_rfc3339(raw) {
        return Some(
            instant
                .with_timezone(&chrono::Utc)
                .to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
        );
    }
    let seconds = duration_seconds(&raw.to_lowercase());
    if seconds > 0.0 {
        return chrono::DateTime::from_timestamp_millis(now_ms + (seconds * 1000.0) as i64)
            .map(|instant| instant.to_rfc3339_opts(chrono::SecondsFormat::Millis, true));
    }
    None
}

/// Sum the `1d2h30m15s` units a reset header may carry.
fn duration_seconds(raw: &str) -> f64 {
    let bytes = raw.as_bytes();
    let mut total = 0.0;
    let mut index = 0;
    while index < bytes.len() {
        let start = index;
        while index < bytes.len() && (bytes[index].is_ascii_digit() || bytes[index] == b'.') {
            index += 1;
        }
        if start == index {
            index += 1;
            continue;
        }
        let Ok(amount) = raw[start..index].parse::<f64>() else {
            continue;
        };
        let Some(unit) = bytes.get(index).copied() else {
            break;
        };
        index += 1;
        total += match unit {
            b'd' => amount * 86_400.0,
            b'h' => amount * 3_600.0,
            b'm' => amount * 60.0,
            b's' => amount,
            _ => 0.0,
        };
    }
    total
}

/// The windows an Ark response's rate-limit headers or body describe.
pub(crate) fn parse_ark_usage(
    remaining: Option<f64>,
    limit: Option<f64>,
    reset_header: &str,
    total_tokens: Option<f64>,
    now_ms: i64,
) -> Vec<Window> {
    let resets_at = reset_header_to_iso(reset_header, now_ms);
    if let (Some(remaining), Some(limit)) = (remaining, limit)
        && limit > 0.0
    {
        let remaining = remaining.max(0.0);
        let mut window = Window::new(WindowKind::Session);
        window.label = Some("Requests".to_owned());
        window.used = Some((limit - remaining).max(0.0));
        window.limit = Some(limit);
        window.remaining = Some(remaining);
        window.resets_at = resets_at;
        window.show_meter = true;
        return vec![window.normalize()];
    }
    if let Some(tokens) = total_tokens {
        let mut window = Window::new(WindowKind::Session);
        window.label = Some("Requests".to_owned());
        window.used = Some(tokens);
        window.resets_at = resets_at;
        window.show_meter = false;
        return vec![window.normalize()];
    }
    Vec::new()
}

/// `isAmbiguousVolcengineArkExhausted`: HTTP 200 with a full meter at zero.
fn ark_is_ambiguous_exhausted(
    status: u16,
    remaining: Option<f64>,
    limit: Option<f64>,
    show_meter: bool,
) -> bool {
    status == 200 && show_meter && limit.is_some_and(|limit| limit > 0.0) && remaining == Some(0.0)
}

/// One signed request, ready for the wire.
pub(crate) struct SignedVolcengineRequest {
    pub body: String,
    pub headers: Vec<(String, String)>,
}

/// Percent-encode per RFC 3986 (unreserved left alone).
fn percent_encode(value: &str) -> String {
    use std::fmt::Write as _;

    let mut out = String::with_capacity(value.len());
    for byte in value.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~') {
            out.push(byte as char);
        } else {
            let _ = write!(out, "%{byte:02X}");
        }
    }
    out
}

/// Percent-encode a path, keeping `/` as a separator (`encodeSlash = false`).
fn percent_encode_path(value: &str) -> String {
    value
        .split('/')
        .map(percent_encode)
        .collect::<Vec<_>>()
        .join("/")
}

/// Split a URL into its host, path and canonical (sorted) query string.
fn split_url(url: &str) -> (String, String, String) {
    let rest = url.split_once("://").map(|(_, rest)| rest).unwrap_or(url);
    let (authority, remaining) = match rest.find('/') {
        Some(index) => (&rest[..index], &rest[index..]),
        None => (rest, "/"),
    };
    let (path, query) = match remaining.split_once('?') {
        Some((path, query)) => (path, query),
        None => (remaining, ""),
    };
    let mut pairs: Vec<(String, String)> = query
        .split('&')
        .filter(|pair| !pair.is_empty())
        .map(|pair| {
            let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
            (percent_encode(key), percent_encode(value))
        })
        .collect();
    pairs.sort();
    let canonical = pairs
        .into_iter()
        .map(|(key, value)| format!("{key}={value}"))
        .collect::<Vec<_>>()
        .join("&");
    let path = if path.is_empty() { "/" } else { path };
    (authority.to_owned(), percent_encode_path(path), canonical)
}

/// `signVolcengineRequest`: the canonical request and its HMAC-SHA256 signature.
///
/// `host` stays in the canonical request and in `SignedHeaders` but is never sent
/// as a wire header: the transport derives it from the URL, and sending it again
/// is redundant at best and rejected outright at worst.
pub(crate) fn sign_volcengine_request(
    url: &str,
    access_key_id: &str,
    secret_access_key: &str,
    region: &str,
    timestamp: &chrono::DateTime<chrono::Utc>,
) -> SignedVolcengineRequest {
    let payload = "";
    let payload_hash = sha256_hex(payload.as_bytes());
    let timestamp_text = format!("{}Z", timestamp.format("%Y%m%dT%H%M%S"));
    let date_stamp = timestamp.format("%Y%m%d").to_string();
    let (host, path, canonical_query) = split_url(url);
    let canonical_request = [
        "POST".to_owned(),
        path,
        canonical_query,
        format!("content-type:{VOLCENGINE_CONTENT_TYPE}"),
        format!("host:{host}"),
        format!("x-content-sha256:{payload_hash}"),
        format!("x-date:{timestamp_text}"),
        String::new(),
        VOLCENGINE_SIGNED_HEADERS.to_owned(),
        payload_hash.clone(),
    ]
    .join("\n");
    let credential_scope = format!("{date_stamp}/{region}/{VOLCENGINE_SERVICE}/request");
    let string_to_sign = [
        "HMAC-SHA256".to_owned(),
        timestamp_text.clone(),
        credential_scope.clone(),
        sha256_hex(canonical_request.as_bytes()),
    ]
    .join("\n");
    let date_key = hmac_sha256(secret_access_key.as_bytes(), date_stamp.as_bytes());
    let region_key = hmac_sha256(&date_key, region.as_bytes());
    let service_key = hmac_sha256(&region_key, VOLCENGINE_SERVICE.as_bytes());
    let signing_key = hmac_sha256(&service_key, b"request");
    let signature = hmac_sha256_hex(&signing_key, string_to_sign.as_bytes());
    SignedVolcengineRequest {
        body: payload.to_owned(),
        headers: vec![
            ("Accept".to_owned(), "application/json".to_owned()),
            (
                "Content-Type".to_owned(),
                VOLCENGINE_CONTENT_TYPE.to_owned(),
            ),
            ("X-Date".to_owned(), timestamp_text),
            ("X-Content-Sha256".to_owned(), payload_hash),
            (
                "Authorization".to_owned(),
                format!(
                    "HMAC-SHA256 Credential={access_key_id}/{credential_scope}, \
                     SignedHeaders={VOLCENGINE_SIGNED_HEADERS}, Signature={signature}"
                ),
            ),
        ],
    }
}

impl LimitProvider for VolcengineProvider {
    fn id(&self) -> &'static str {
        "volcengine"
    }

    fn credential_lane(&self) -> CredentialLane {
        CredentialLane::fixed("api", LimitSource::Api, "providers/volcengine/accessKeyId")
    }

    fn credential_ids(&self) -> Vec<String> {
        [
            "providers/volcengine/accessKeyId",
            "providers/volcengine/secretAccessKey",
            "providers/volcengine/apiKey",
            "providers/volcengine/agentAccessKeyId",
            "providers/volcengine/agentSecretAccessKey",
        ]
        .into_iter()
        .map(crate::credentials::stable_credential_id)
        .collect()
    }

    fn endpoint(&self) -> ProbeEndpoint {
        ProbeEndpoint {
            provider: "volcengine",
            url: VOLCENGINE_CODING_PLAN_URL,
            credential: "providers/volcengine/accessKeyId",
        }
    }

    fn normalize(&self, payload: &Value, meta: &ProviderMeta) -> Option<Attempt> {
        let usage = parse_coding_plan_usage(payload);
        if usage.windows.is_empty() {
            return None;
        }
        let mut row = LimitsProvider::new("volcengine", LimitStatus::Ok, LimitSource::Api);
        row.account_label = usage.plan;
        row.windows = usage.windows;
        Some(Attempt::new(meta.apply(row)))
    }

    fn fixtures(&self) -> &'static [ProviderFixture] {
        FIXTURES
    }

    fn probe_accounts(&self, ctx: &ProbeContext<'_>) -> Vec<Attempt> {
        if ctx.is_cancelled() {
            return vec![failure(
                "volcengine",
                LimitStatus::Unavailable,
                LimitSource::Api,
                ctx.meta,
            )];
        }
        let ids = self.credential_ids();
        let mut fields: Option<[String; 5]> = None;
        let read = ctx
            .credentials
            .with_secrets(&ids, &mut |secrets: &[Option<&[u8]>]| {
                let mut values = [
                    String::new(),
                    String::new(),
                    String::new(),
                    String::new(),
                    String::new(),
                ];
                for (slot, secret) in values.iter_mut().zip(secrets.iter().copied()) {
                    *slot = secret
                        .and_then(|secret| std::str::from_utf8(secret).ok())
                        .unwrap_or("")
                        .to_owned();
                }
                fields = Some(values);
            });
        if let Err(error) = read {
            return vec![failure(
                "volcengine",
                credential_error_status(error),
                LimitSource::Api,
                ctx.meta,
            )];
        }
        let [
            access_key_id,
            secret_access_key,
            api_key,
            agent_access_key_id,
            agent_secret_access_key,
        ] = fields.unwrap_or_default();
        let region = {
            let configured = clean_secret(&ctx.settings.volcengine_region);
            if configured.is_empty() {
                VOLCENGINE_DEFAULT_REGION.to_owned()
            } else {
                configured.to_lowercase()
            }
        };
        let Some(credentials) =
            volcengine_credentials(&access_key_id, &secret_access_key, &api_key, &region)
        else {
            // An incomplete or non-AKLT key is `notConfigured`, never a CLI
            // fallback: a configured key never borrows another identity.
            return vec![failure(
                "volcengine",
                LimitStatus::NotConfigured,
                LimitSource::Api,
                ctx.meta,
            )];
        };
        match &credentials {
            VolcCredentials::Ark { api_key, region } => {
                vec![probe_ark(ctx, api_key, region)]
            }
            VolcCredentials::Signed {
                access_key_id,
                secret_access_key,
                api_key,
                region,
            } => probe_signed(
                ctx,
                access_key_id,
                secret_access_key,
                api_key.as_deref(),
                region,
                &agent_access_key_id,
                &agent_secret_access_key,
                &ctx.settings.volcengine_agent_region,
            ),
        }
    }
}

/// The Coding + Agent Plan + optional Ark fallback flow for a signed key.
#[allow(clippy::too_many_arguments)]
fn probe_signed(
    ctx: &ProbeContext<'_>,
    access_key_id: &str,
    secret_access_key: &str,
    api_key: Option<&str>,
    region: &str,
    agent_access_key_id: &str,
    agent_secret_access_key: &str,
    agent_region: &str,
) -> Vec<Attempt> {
    let primary = VolcCredentials::Signed {
        access_key_id: access_key_id.to_owned(),
        secret_access_key: secret_access_key.to_owned(),
        api_key: api_key.map(str::to_owned),
        region: region.to_owned(),
    };
    let agent = volcengine_agent_credentials(
        agent_access_key_id,
        agent_secret_access_key,
        agent_region,
        &primary,
    );

    let coding = fetch_coding_plan(ctx, access_key_id, secret_access_key, region);

    let agent_row = match &agent {
        AgentCredentials::Unusable { region } => Some(agent_failure_row(
            ctx,
            "",
            region,
            LimitStatus::Unauthorized,
        )),
        AgentCredentials::Signed {
            access_key_id: agent_key,
            secret_access_key: agent_secret,
            region: agent_region,
            explicit,
        } => match fetch_agent_plan(ctx, agent_key, agent_secret, agent_region) {
            Ok(Some(row)) => Some(row),
            Ok(None) => None,
            Err(error) => {
                // A Coding-only account answers 401/403/404 for a plan it does
                // not have; that must stay silent. Anything else keeps the row.
                let silent = !*explicit && matches!(error.http, Some(401 | 403 | 404));
                if silent {
                    None
                } else {
                    Some(agent_failure_row(
                        ctx,
                        agent_key,
                        agent_region,
                        error.status,
                    ))
                }
            }
        },
        AgentCredentials::None => None,
    };

    let coding_row = coding
        .as_ref()
        .ok()
        .filter(|row| !row.windows.is_empty())
        .cloned();

    if let Some(coding_row) = coding_row {
        let mut rows = vec![Attempt::new(ctx.meta.apply(coding_row))];
        if let Some(agent_row) = agent_row {
            rows.push(Attempt::new(ctx.meta.apply(agent_row)));
        }
        return rows;
    }

    if let Some(agent_row) = agent_row {
        if let Some(api_key) = api_key
            && coding.is_err()
            && let Ok(ark) = probe_ark_row(ctx, api_key, region)
        {
            return vec![
                Attempt::new(ctx.meta.apply(ark)),
                Attempt::new(ctx.meta.apply(agent_row)),
            ];
        }
        return vec![Attempt::new(ctx.meta.apply(agent_row))];
    }

    match coding {
        Err(error) => {
            if let Some(api_key) = api_key {
                match probe_ark_row(ctx, api_key, region) {
                    Ok(ark) => vec![Attempt::new(ctx.meta.apply(ark))],
                    Err(status) => vec![failure("volcengine", status, LimitSource::Api, ctx.meta)],
                }
            } else {
                vec![failure(
                    "volcengine",
                    error.status,
                    LimitSource::Api,
                    ctx.meta,
                )]
            }
        }
        Ok(row) => vec![Attempt::new(ctx.meta.apply(row))],
    }
}

/// A signed POST to an OpenAPI action.
fn signed_post(
    ctx: &ProbeContext<'_>,
    url: &str,
    access_key_id: &str,
    secret_access_key: &str,
    region: &str,
) -> Result<ProbeResponse, VolcError> {
    let Some(timestamp) =
        chrono::DateTime::<chrono::Utc>::from_timestamp_millis(ctx.settings.now_ms)
    else {
        return Err(VolcError {
            status: LimitStatus::Unavailable,
            http: None,
        });
    };
    let signed = sign_volcengine_request(url, access_key_id, secret_access_key, region, &timestamp);
    let mut request = HttpRequest::post("volcengine", url, signed.body);
    for (name, value) in signed.headers {
        request = request.with_header(name, value);
    }
    match ctx.transport.request(&request, ctx.deadline.deadline()) {
        Ok(response) => Ok(response),
        Err(failure) => Err(VolcError {
            status: match transport_status(failure) {
                // The reference reports a plan timeout as `unavailable`.
                LimitStatus::Timeout => LimitStatus::Unavailable,
                other => other,
            },
            http: None,
        }),
    }
}

/// Fetch and map the Coding Plan.
fn fetch_coding_plan(
    ctx: &ProbeContext<'_>,
    access_key_id: &str,
    secret_access_key: &str,
    region: &str,
) -> Result<LimitsProvider, VolcError> {
    let response = signed_post(
        ctx,
        VOLCENGINE_CODING_PLAN_URL,
        access_key_id,
        secret_access_key,
        region,
    )?;
    if !response.is_success() {
        return Err(VolcError {
            status: status_for_volc(response.status),
            http: Some(response.status),
        });
    }
    let body: Value = serde_json::from_str(&response.body).unwrap_or(Value::Null);
    let usage = parse_coding_plan_usage(&body);
    let mut row = LimitsProvider::new(
        "volcengine",
        if usage.windows.is_empty() {
            LimitStatus::Unavailable
        } else {
            LimitStatus::Ok
        },
        LimitSource::Api,
    );
    row.account_key = hash_key(&["volcengine", access_key_id, region]);
    row.account_label = if usage.plan.is_empty() {
        "Coding Plan".to_owned()
    } else {
        usage.plan
    };
    row.region = region.to_owned();
    row.updated_at = Some(usage.updated_at.unwrap_or_else(|| ctx.updated_at_iso()));
    row.windows = usage.windows;
    Ok(row)
}

/// Fetch and map the Agent Plan, or `None` when the plan reports no quota.
fn fetch_agent_plan(
    ctx: &ProbeContext<'_>,
    access_key_id: &str,
    secret_access_key: &str,
    region: &str,
) -> Result<Option<LimitsProvider>, VolcError> {
    let response = signed_post(
        ctx,
        VOLCENGINE_AGENT_PLAN_URL,
        access_key_id,
        secret_access_key,
        region,
    )?;
    if !response.is_success() {
        return Err(VolcError {
            status: status_for_volc(response.status),
            http: Some(response.status),
        });
    }
    let body: Value = serde_json::from_str(&response.body).unwrap_or(Value::Null);
    let (plan, windows) = parse_agent_plan_usage(&body);
    if windows.is_empty() {
        return Ok(None);
    }
    let mut row = LimitsProvider::new("volcengine", LimitStatus::Ok, LimitSource::Api);
    row.account_key = hash_key(&["volcengine", access_key_id, region, "agent-plan"]);
    row.account_label = if plan.is_empty() {
        "Agent Plan".to_owned()
    } else {
        format!("Agent Plan {plan}")
    };
    row.region = region.to_owned();
    row.updated_at = Some(ctx.updated_at_iso());
    row.windows = windows;
    Ok(Some(row))
}

/// A failure row on the Agent Plan's own identity.
fn agent_failure_row(
    ctx: &ProbeContext<'_>,
    access_key_id: &str,
    region: &str,
    status: LimitStatus,
) -> LimitsProvider {
    let mut row = LimitsProvider::new("volcengine", status, LimitSource::Api);
    row.account_key = hash_key(&["volcengine", access_key_id, region, "agent-plan"]);
    row.account_label = "Agent Plan".to_owned();
    row.region = region.to_owned();
    row.updated_at = Some(ctx.updated_at_iso());
    row
}

/// One Ark probe result.
struct ArkProbe {
    status: u16,
    remaining: Option<f64>,
    limit: Option<f64>,
    reset_header: String,
    total_tokens: Option<f64>,
}

/// Send one Ark chat-completions probe for `model`.
fn ark_probe_model(
    ctx: &ProbeContext<'_>,
    api_key: &str,
    model: &str,
) -> Result<ArkProbe, VolcError> {
    let body = serde_json::json!({
        "model": model,
        "max_tokens": 1,
        "messages": [{"role": "user", "content": "hi"}],
    });
    let request = HttpRequest::post("volcengine", VOLCENGINE_ARK_URL, body.to_string())
        .with_header("Accept", "application/json")
        .with_header("Authorization", format!("Bearer {api_key}"))
        .with_header("Content-Type", "application/json");
    let response = ctx
        .transport
        .request(&request, ctx.deadline.deadline())
        .map_err(|failure| VolcError {
            status: match transport_status(failure) {
                LimitStatus::Timeout => LimitStatus::Unavailable,
                other => other,
            },
            http: None,
        })?;
    let parsed: Value = serde_json::from_str(&response.body).unwrap_or(Value::Null);
    let total_tokens = parsed
        .get("usage")
        .and_then(|usage| alias(usage, &["total_tokens", "totalTokens"]))
        .and_then(number_or_null);
    Ok(ArkProbe {
        status: response.status,
        remaining: response
            .header("x-ratelimit-remaining-requests")
            .and_then(|value| number_or_null(&Value::String(value.to_owned()))),
        limit: response
            .header("x-ratelimit-limit-requests")
            .and_then(|value| number_or_null(&Value::String(value.to_owned()))),
        reset_header: response
            .header("x-ratelimit-reset-requests")
            .unwrap_or("")
            .to_owned(),
        total_tokens,
    })
}

/// Build the Ark row from a probe's windows.
fn ark_row(
    ctx: &ProbeContext<'_>,
    api_key: &str,
    region: &str,
    windows: Vec<Window>,
) -> LimitsProvider {
    let mut row = LimitsProvider::new(
        "volcengine",
        if windows.is_empty() {
            LimitStatus::Unavailable
        } else {
            LimitStatus::Ok
        },
        LimitSource::Api,
    );
    row.account_key = hash_key(&["volcengine", api_key, region]);
    row.account_label = "Ark API".to_owned();
    row.region = region.to_owned();
    row.updated_at = Some(ctx.updated_at_iso());
    row.windows = windows;
    row
}

/// The windows an [`ArkProbe`] maps to.
fn ark_windows(ctx: &ProbeContext<'_>, probe: &ArkProbe) -> Vec<Window> {
    parse_ark_usage(
        probe.remaining,
        probe.limit,
        &probe.reset_header,
        probe.total_tokens,
        ctx.settings.now_ms,
    )
}

/// `fetchVolcengineArkLimits`: walk the probe models, confirm an ambiguous zero.
fn probe_ark_row(
    ctx: &ProbeContext<'_>,
    api_key: &str,
    region: &str,
) -> Result<LimitsProvider, LimitStatus> {
    let mut last_status = LimitStatus::Unavailable;
    for model in ARK_PROBE_MODELS {
        if ctx.is_cancelled() {
            return Err(LimitStatus::Unavailable);
        }
        let probe = match ark_probe_model(ctx, api_key, model) {
            Ok(probe) => probe,
            Err(error) => return Err(error.status),
        };
        if probe.status == 403 || probe.status == 404 {
            last_status = LimitStatus::Unavailable;
            continue;
        }
        if probe.status != 200 && probe.status != 429 {
            return Err(match probe.status {
                401 => LimitStatus::Unauthorized,
                429 => LimitStatus::SourceRateLimited,
                _ => LimitStatus::Unavailable,
            });
        }
        let usage = ark_windows(ctx, &probe);
        let mut windows = usage;
        if ark_is_ambiguous_exhausted(
            probe.status,
            probe.remaining,
            probe.limit,
            windows.first().is_some_and(|window| window.show_meter),
        ) {
            let confirmation = match ark_probe_model(ctx, api_key, model) {
                Ok(confirmation) => confirmation,
                Err(_) => return Ok(ark_row(ctx, api_key, region, windows)),
            };
            let confirmed = ark_windows(ctx, &confirmation);
            windows = if confirmation.status == 429 {
                if confirmed.is_empty() {
                    windows
                } else {
                    confirmed
                }
            } else if ark_is_ambiguous_exhausted(
                confirmation.status,
                confirmation.remaining,
                confirmation.limit,
                confirmed.first().is_some_and(|window| window.show_meter),
            ) {
                Vec::new()
            } else {
                confirmed
            };
        }
        return Ok(ark_row(ctx, api_key, region, windows));
    }
    Err(last_status)
}

/// The Ark lane for an Ark-mode credential.
fn probe_ark(ctx: &ProbeContext<'_>, api_key: &str, region: &str) -> Attempt {
    match probe_ark_row(ctx, api_key, region) {
        Ok(row) => Attempt::new(ctx.meta.apply(row)),
        Err(status) => failure("volcengine", status, LimitSource::Api, ctx.meta),
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::sync::atomic::Ordering;

    use super::*;
    use crate::limits::providers::testkit::Harness;
    use crate::limits::transport::RecordedTransport;

    const AK: &str = "AKLTcanaryAccessKey0a1b2c";
    const SK: &str = "volc-secret-canary-9f8e7d";
    const ARK: &str = "ark-canary-key-5c4d3e";
    const AGENT_AK: &str = "AKLTagentAccessKey7h8i9j";
    const AGENT_SK: &str = "volc-agent-secret-1k2l3m";

    const CODING: &str = r#"{"Result":{"Status":"ok","PlanName":"Coding Pro","QuotaUsage":[{"Level":"session","Percent":25,"ResetTimestamp":1794744000000},{"Level":"weekly","Percent":40},{"Level":"monthly","Percent":10}]}}"#;
    const AGENT: &str = r#"{"Result":{"PlanType":"agent_pro","AFPFiveHour":{"Quota":100,"Used":30,"ResetTime":1794744000000},"AFPDaily":{"Quota":0,"Used":1},"AFPWeekly":{"Quota":700,"Used":100},"AFPMonthly":{"Quota":3000,"Used":900}}}"#;

    fn signed_credentials() -> Vec<(&'static str, &'static str)> {
        vec![
            ("providers/volcengine/accessKeyId", AK),
            ("providers/volcengine/secretAccessKey", SK),
        ]
    }

    fn urls(harness: &Harness) -> Vec<String> {
        harness
            .transport
            .recorded_requests()
            .into_iter()
            .map(|(_, url)| url)
            .collect()
    }

    fn signed_harness(responses: Vec<(u16, String)>) -> Harness {
        Harness::new(&signed_credentials(), responses)
    }

    fn ark_harness(responses: Vec<(u16, String)>) -> Harness {
        Harness::new(&[("providers/volcengine/apiKey", ARK)], responses)
    }

    #[test]
    fn a_signed_coding_plan_maps_its_windows_with_the_signature() {
        let harness = signed_harness(vec![
            (200, CODING.to_owned()),
            // The inherited Agent Plan answers 404: silent for Coding-only accounts.
            (404, "{}".to_owned()),
        ]);
        let attempts = VOLCENGINE.probe_accounts(&harness.context());
        assert_eq!(attempts.len(), 1, "an inherited 404 must not add a row");
        let row = &attempts[0].provider;
        assert_eq!(row.status, LimitStatus::Ok);
        assert_eq!(row.source, LimitSource::Api);
        assert_eq!(row.region, "cn-beijing");
        assert_eq!(row.account_label, "Coding Pro");
        assert_eq!(row.account_key, hash_key(&["volcengine", AK, "cn-beijing"]));
        assert_eq!(row.windows.len(), 3);
        assert_eq!(row.windows[0].kind, WindowKind::Session);
        assert_eq!(row.windows[0].label.as_deref(), Some("5-hour"));
        assert_eq!(row.windows[0].used_percent, Some(25.0));
        assert_eq!(row.windows[0].window_minutes, Some(300));
        assert_eq!(
            row.windows[0].resets_at.as_deref(),
            Some("2026-11-15T12:00:00.000Z")
        );
        assert_eq!(row.windows[1].kind, WindowKind::Weekly);
        assert_eq!(row.windows[2].kind, WindowKind::Billing);
        assert_eq!(row.windows[2].label.as_deref(), Some("Monthly"));
        assert_eq!(row.windows[2].window_minutes, Some(43200));

        assert_eq!(
            urls(&harness),
            vec![
                VOLCENGINE_CODING_PLAN_URL.to_owned(),
                VOLCENGINE_AGENT_PLAN_URL.to_owned(),
            ]
        );
    }

    #[test]
    fn a_coding_and_agent_partial_success_reports_both_rows() {
        let harness = signed_harness(vec![(200, CODING.to_owned()), (200, AGENT.to_owned())]);
        let attempts = VOLCENGINE.probe_accounts(&harness.context());
        assert_eq!(attempts.len(), 2);
        assert_eq!(attempts[0].provider.status, LimitStatus::Ok);
        assert_eq!(
            attempts[0].provider.account_key,
            hash_key(&["volcengine", AK, "cn-beijing"])
        );

        let agent = &attempts[1].provider;
        assert_eq!(agent.status, LimitStatus::Ok);
        assert_eq!(agent.account_label, "Agent Plan Agent Pro");
        assert_eq!(
            agent.account_key,
            hash_key(&["volcengine", AK, "cn-beijing", "agent-plan"])
        );
        // The zero-quota daily window is omitted entirely.
        let labels = agent
            .windows
            .iter()
            .map(|window| window.label.clone().unwrap_or_default())
            .collect::<Vec<_>>();
        assert_eq!(labels, vec!["5-hour", "Weekly", "Monthly"]);
        assert_eq!(agent.windows[0].limit, Some(100.0));
        assert_eq!(agent.windows[0].used, Some(30.0));
        assert_eq!(agent.windows[0].remaining, Some(70.0));
        assert_eq!(agent.windows[0].used_percent, Some(30.0));
        assert_eq!(agent.windows[2].kind, WindowKind::Billing);
    }

    #[test]
    fn an_explicit_agent_key_keeps_its_failure_row() {
        let harness = Harness::new(
            &[
                ("providers/volcengine/accessKeyId", AK),
                ("providers/volcengine/secretAccessKey", SK),
                ("providers/volcengine/agentAccessKeyId", AGENT_AK),
                ("providers/volcengine/agentSecretAccessKey", AGENT_SK),
            ],
            vec![(200, CODING.to_owned()), (404, "{}".to_owned())],
        );
        let attempts = VOLCENGINE.probe_accounts(&harness.context());
        assert_eq!(attempts.len(), 2);
        assert_eq!(attempts[0].provider.status, LimitStatus::Ok);
        let agent = &attempts[1].provider;
        assert_eq!(agent.status, LimitStatus::Unavailable);
        assert_eq!(agent.account_label, "Agent Plan");
        assert_eq!(
            agent.account_key,
            hash_key(&["volcengine", AGENT_AK, "cn-beijing", "agent-plan"])
        );
        assert!(agent.windows.is_empty());
    }

    #[test]
    fn an_unusable_agent_override_reports_unauthorized() {
        let harness = Harness::new(
            &[
                ("providers/volcengine/accessKeyId", AK),
                ("providers/volcengine/secretAccessKey", SK),
                ("providers/volcengine/agentAccessKeyId", AGENT_AK),
                // No agent secret: the override cannot sign.
            ],
            vec![(200, CODING.to_owned())],
        );
        let attempts = VOLCENGINE.probe_accounts(&harness.context());
        assert_eq!(attempts.len(), 2);
        assert_eq!(attempts[0].provider.status, LimitStatus::Ok);
        let agent = &attempts[1].provider;
        assert_eq!(agent.status, LimitStatus::Unauthorized);
        assert_eq!(
            agent.account_key,
            hash_key(&["volcengine", "", "cn-beijing", "agent-plan"])
        );
        // Only the Coding Plan request was made.
        assert_eq!(urls(&harness).len(), 1);
    }

    #[test]
    fn an_incomplete_aklt_override_without_a_primary_pair_is_not_configured() {
        let harness = Harness::new(
            &[("providers/volcengine/accessKeyId", AK)],
            vec![(200, CODING.to_owned())],
        );
        let attempts = VOLCENGINE.probe_accounts(&harness.context());
        assert_eq!(attempts.len(), 1);
        assert_eq!(attempts[0].provider.status, LimitStatus::NotConfigured);
        assert!(urls(&harness).is_empty());
    }

    #[test]
    fn an_ark_key_in_the_access_key_field_is_ark_mode() {
        let harness = Harness::new(
            &[("providers/volcengine/accessKeyId", ARK)],
            vec![(200, "{}".to_owned())],
        );
        let attempts = VOLCENGINE.probe_accounts(&harness.context());
        // An empty probe body carries no window, but the identity and the lane
        // still prove the key was read as an Ark key.
        assert_eq!(attempts[0].provider.status, LimitStatus::Unavailable);
        assert_eq!(attempts[0].provider.account_label, "Ark API");
        assert_eq!(
            attempts[0].provider.account_key,
            hash_key(&["volcengine", ARK, "cn-beijing"])
        );
        assert_eq!(urls(&harness), vec![VOLCENGINE_ARK_URL.to_owned()]);
    }

    #[test]
    fn the_ark_headers_and_a_duration_reset_are_read() {
        let mut harness = ark_harness(vec![]);
        harness.settings.now_ms = 1_794_744_000_000;
        harness.transport = RecordedTransport::with_headers(vec![(
            200,
            BTreeMap::from([
                ("x-ratelimit-remaining-requests".to_owned(), "40".to_owned()),
                ("x-ratelimit-limit-requests".to_owned(), "100".to_owned()),
                ("x-ratelimit-reset-requests".to_owned(), "1h30m".to_owned()),
            ]),
            "{}".to_owned(),
        )]);
        let attempts = VOLCENGINE.probe_accounts(&harness.context());
        let row = &attempts[0].provider;
        assert_eq!(row.status, LimitStatus::Ok);
        assert_eq!(row.windows.len(), 1);
        let window = &row.windows[0];
        assert_eq!(window.kind, WindowKind::Session);
        assert_eq!(window.label.as_deref(), Some("Requests"));
        assert_eq!(window.limit, Some(100.0));
        assert_eq!(window.remaining, Some(40.0));
        assert_eq!(window.used, Some(60.0));
        assert_eq!(window.used_percent, Some(60.0));
        // 1h30m from the probe instant.
        assert_eq!(
            window.resets_at.as_deref(),
            Some("2026-11-15T13:30:00.000Z")
        );
    }

    #[test]
    fn an_ambiguous_ark_exhaustion_is_confirmed_before_it_is_reported() {
        // The confirmation says the key is fine: the empty reading was a fluke.
        let mut harness = ark_harness(vec![]);
        harness.transport = RecordedTransport::with_headers(vec![
            (
                200,
                BTreeMap::from([
                    ("x-ratelimit-remaining-requests".to_owned(), "0".to_owned()),
                    ("x-ratelimit-limit-requests".to_owned(), "100".to_owned()),
                ]),
                "{}".to_owned(),
            ),
            (
                200,
                BTreeMap::from([
                    ("x-ratelimit-remaining-requests".to_owned(), "80".to_owned()),
                    ("x-ratelimit-limit-requests".to_owned(), "100".to_owned()),
                ]),
                "{}".to_owned(),
            ),
        ]);
        let attempts = VOLCENGINE.probe_accounts(&harness.context());
        let window = &attempts[0].provider.windows[0];
        assert_eq!(window.remaining, Some(80.0));
        assert_eq!(harness.transport.recorded_requests().len(), 2);
    }

    #[test]
    fn a_double_ambiguous_exhaustion_reports_no_window() {
        let mut harness = ark_harness(vec![]);
        let headers = BTreeMap::from([
            ("x-ratelimit-remaining-requests".to_owned(), "0".to_owned()),
            ("x-ratelimit-limit-requests".to_owned(), "100".to_owned()),
        ]);
        harness.transport = RecordedTransport::with_headers(vec![
            (200, headers.clone(), "{}".to_owned()),
            (200, headers, "{}".to_owned()),
        ]);
        let attempts = VOLCENGINE.probe_accounts(&harness.context());
        assert_eq!(attempts[0].provider.status, LimitStatus::Unavailable);
        assert!(attempts[0].provider.windows.is_empty());
    }

    #[test]
    fn a_signed_failure_with_an_api_key_falls_back_to_ark() {
        let harness = Harness::new(
            &[
                ("providers/volcengine/accessKeyId", AK),
                ("providers/volcengine/secretAccessKey", SK),
                ("providers/volcengine/apiKey", ARK),
            ],
            vec![
                // The signed Coding Plan is rejected.
                (401, "{}".to_owned()),
                // The inherited Agent Plan answers 404, so it stays silent.
                (404, "{}".to_owned()),
                // Ark answers without a rate-limit header.
                (200, "{}".to_owned()),
            ],
        );
        let attempts = VOLCENGINE.probe_accounts(&harness.context());
        assert_eq!(attempts.len(), 1);
        assert_eq!(attempts[0].provider.account_label, "Ark API");
        assert_eq!(
            attempts[0].provider.account_key,
            hash_key(&["volcengine", ARK, "cn-beijing"])
        );
        assert_eq!(urls(&harness).len(), 3);
    }

    #[test]
    fn the_signed_request_signs_without_a_host_wire_header() {
        let timestamp = chrono::DateTime::parse_from_rfc3339("2026-11-15T12:00:00Z")
            .expect("instant")
            .with_timezone(&chrono::Utc);
        let signed =
            sign_volcengine_request(VOLCENGINE_CODING_PLAN_URL, AK, SK, "cn-beijing", &timestamp);
        let header = |name: &str| {
            signed
                .headers
                .iter()
                .find(|(key, _)| key == name)
                .map(|(_, value)| value.clone())
        };
        assert!(signed.body.is_empty());
        assert_eq!(header("X-Date").as_deref(), Some("20261115T120000Z"));
        // sha256 of the empty payload.
        assert_eq!(
            header("X-Content-Sha256").as_deref(),
            Some("e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855")
        );
        let authorization = header("Authorization").expect("authorization");
        assert!(
            authorization.starts_with(
                "HMAC-SHA256 Credential=AKLTcanaryAccessKey0a1b2c/20261115/cn-beijing/ark/request, SignedHeaders=content-type;host;x-content-sha256;x-date, Signature="
            ),
            "{authorization}"
        );
        let signature = authorization.rsplit("Signature=").next().unwrap_or("");
        assert_eq!(signature.len(), 64, "{signature}");
        assert!(
            signature
                .chars()
                .all(|character| character.is_ascii_hexdigit())
        );
        // The `host` never reaches the wire, even though it is signed.
        assert!(
            !signed
                .headers
                .iter()
                .any(|(name, _)| name.eq_ignore_ascii_case("host")),
            "{:?}",
            signed.headers
        );
        // Same input, same signature.
        let repeat =
            sign_volcengine_request(VOLCENGINE_CODING_PLAN_URL, AK, SK, "cn-beijing", &timestamp);
        assert_eq!(signed.headers, repeat.headers);
        // A different region changes the key derivation.
        let other = sign_volcengine_request(
            VOLCENGINE_CODING_PLAN_URL,
            AK,
            SK,
            "cn-shanghai",
            &timestamp,
        );
        assert_ne!(signed.headers, other.headers);
    }

    #[test]
    fn the_hmac_helper_matches_the_rfc4231_vector() {
        assert_eq!(
            crate::limits::providers::hmac_sha256_hex(
                b"key",
                b"The quick brown fox jumps over the lazy dog"
            ),
            "f7bc83f430538424b13298e6aa6fb143ef4d59a14946175997479dbc2d1a3cd8"
        );
    }

    #[test]
    fn no_credential_is_configured_without_a_key() {
        let harness = Harness::new(&[], vec![(200, CODING.to_owned())]);
        let attempts = VOLCENGINE.probe_accounts(&harness.context());
        assert_eq!(attempts[0].provider.status, LimitStatus::NotConfigured);
        assert!(urls(&harness).is_empty());
    }

    #[test]
    fn a_cancelled_probe_makes_no_request() {
        let harness = signed_harness(vec![(200, CODING.to_owned())]);
        harness.cancel.store(true, Ordering::SeqCst);
        let attempts = VOLCENGINE.probe_accounts(&harness.context());
        assert_eq!(attempts[0].provider.status, LimitStatus::Unavailable);
        assert!(urls(&harness).is_empty());
    }

    #[test]
    fn no_row_or_debug_output_carries_a_secret() {
        let harness = Harness::new(
            &[
                ("providers/volcengine/accessKeyId", AK),
                ("providers/volcengine/secretAccessKey", SK),
            ],
            vec![(200, CODING.to_owned()), (200, AGENT.to_owned())],
        );
        let attempts = VOLCENGINE.probe_accounts(&harness.context());
        let credentials = volcengine_credentials(AK, SK, ARK, "cn-beijing").expect("credentials");
        let debug = format!("{credentials:?}");
        for attempt in &attempts {
            let json = serde_json::to_string(&attempt.provider).expect("json");
            let row_debug = format!("{attempt:?}");
            for secret in [AK, SK, ARK] {
                assert!(!json.contains(secret), "row leaked {secret}");
                assert!(!row_debug.contains(secret), "debug leaked {secret}");
            }
            assert!(!json.contains("Signature"), "row leaked a signature");
            assert!(!json.contains("HMAC-SHA256"));
        }
        for secret in [AK, SK, ARK] {
            assert!(!debug.contains(secret), "credentials debug leaked {secret}");
        }
        assert!(debug.contains("[redacted]"));
    }

    #[test]
    fn the_five_credential_ids_are_named_in_order() {
        assert_eq!(
            VOLCENGINE.credential_ids(),
            vec![
                crate::credentials::stable_credential_id("providers/volcengine/accessKeyId"),
                crate::credentials::stable_credential_id("providers/volcengine/secretAccessKey"),
                crate::credentials::stable_credential_id("providers/volcengine/apiKey"),
                crate::credentials::stable_credential_id("providers/volcengine/agentAccessKeyId"),
                crate::credentials::stable_credential_id(
                    "providers/volcengine/agentSecretAccessKey"
                ),
            ]
        );
    }

    #[test]
    fn the_credential_precedence_follows_the_reference() {
        // A non-AKLT access key id is an Ark API key.
        match volcengine_credentials(ARK, SK, "", "") {
            Some(VolcCredentials::Ark { api_key, region }) => {
                assert_eq!(api_key, ARK);
                assert_eq!(region, "cn-beijing");
            }
            other => panic!("{other:?}"),
        }
        // An AKLT pair is signed.
        match volcengine_credentials(AK, SK, ARK, "cn-shanghai") {
            Some(VolcCredentials::Signed {
                api_key, region, ..
            }) => {
                assert_eq!(api_key.as_deref(), Some(ARK));
                assert_eq!(region, "cn-shanghai");
            }
            other => panic!("{other:?}"),
        }
        // An AKLT id without a secret falls through to a standalone Ark key.
        match volcengine_credentials(AK, "", ARK, "") {
            Some(VolcCredentials::Ark { api_key, .. }) => assert_eq!(api_key, ARK),
            other => panic!("{other:?}"),
        }
        assert!(volcengine_credentials(AK, "", "", "").is_none());
        assert!(volcengine_credentials("", "", "", "").is_none());
    }

    #[test]
    fn the_agent_override_precedence_matches_the_reference() {
        let signed = volcengine_credentials(AK, SK, "", "cn-beijing").expect("signed");
        // Explicit override.
        match volcengine_agent_credentials(AGENT_AK, AGENT_SK, "", &signed) {
            AgentCredentials::Signed { explicit, .. } => assert!(explicit),
            other => panic!("{other:?}"),
        }
        // Incomplete override is unusable.
        assert!(matches!(
            volcengine_agent_credentials(AGENT_AK, "", "", &signed),
            AgentCredentials::Unusable { .. }
        ));
        // Non-AKLT override is unusable.
        assert!(matches!(
            volcengine_agent_credentials(ARK, AGENT_SK, "", &signed),
            AgentCredentials::Unusable { .. }
        ));
        // No override inherits the primary region.
        match volcengine_agent_credentials("", "", "", &signed) {
            AgentCredentials::Signed {
                explicit, region, ..
            } => {
                assert!(!explicit);
                assert_eq!(region, "cn-beijing");
            }
            other => panic!("{other:?}"),
        }
        // An Ark-only primary has no inherited Agent Plan.
        let ark = volcengine_credentials(ARK, "", "", "").expect("ark");
        assert!(matches!(
            volcengine_agent_credentials("", "", "", &ark),
            AgentCredentials::None
        ));
    }

    #[test]
    fn the_reset_header_formats_are_all_read() {
        let now = 1_794_744_000_000;
        assert_eq!(
            reset_header_to_iso("1794744000", now).as_deref(),
            Some("2026-11-15T12:00:00.000Z")
        );
        assert_eq!(
            reset_header_to_iso("2026-11-15T12:00:00Z", now).as_deref(),
            Some("2026-11-15T12:00:00.000Z")
        );
        assert_eq!(
            reset_header_to_iso("30s", now).as_deref(),
            Some("2026-11-15T12:00:30.000Z")
        );
        assert_eq!(reset_header_to_iso("", now), None);
        assert_eq!(reset_header_to_iso("nonsense", now), None);
    }

    #[test]
    fn the_plan_labels_are_display_formatted() {
        // The tier prefix is stripped; separators become spaces; only the first
        // letter of each word is touched, as `displayPlanText` does.
        assert_eq!(volcengine_plan_text("PLAN_TIER_AGENT_PRO"), "AGENT PRO");
        assert_eq!(volcengine_plan_text("agent_pro"), "Agent Pro");
        assert_eq!(volcengine_plan_text("glm_ai_pro"), "Glm AI Pro");
        assert_eq!(volcengine_plan_text(""), "");
    }
}
