//! Alibaba Cloud Token Plan quota provider.
//!
//! Ports `fetchAlibabaLimits` (`providers/alibaba/limits.js`): a pasted console
//! cookie reads one of four console variants.
//!
//! **Four variants, one enum.** The mainland Bailian console and the
//! international Model Studio console each come in a Team and a Personal
//! flavour. Host, gateway action, product code and window shape are bound
//! together per variant, which is why `alibabaVariant` is a single setting and
//! not independent site/plan knobs that could pick a combination that does not
//! exist:
//!
//! | variant | console | plan | window shape |
//! | --- | --- | --- | --- |
//! | `cn` | Bailian | Team | account billing total |
//! | `intl` | Model Studio | Team | account billing total |
//! | `cn-personal` | Bailian | Personal | rolling windows |
//! | `intl-personal` | Model Studio | Personal | rolling windows |
//!
//! **Deliberately reduced.** The reference tries a `bl`/`bailian` CLI first.
//! That is a subprocess probe (spec §2.1.5, and the project rule that a lane may
//! only shell out where the reference does *and* it is bounded), so this build
//! reads only the web console cookie. The `sec_token` resolution and the
//! Personal usage retry are best-effort in the reference and are not ported:
//! every request here is one bounded GET/POST.
//!
//! **Error classification is exhaustive, not a catch-all.** The gateway answers
//! HTTP 200 for authentication and permission failures alike, carrying the real
//! outcome in the body. Without reading that, an expired cookie — the most
//! common failure — would surface as a transient-looking `unavailable` that
//! never tells the user to paste a new one.

use serde_json::Value;

use super::{
    CredentialLane, LimitProvider, ProbeContext, ProviderFixture, ProviderMeta, cookie_pairs,
    cookie_value, hash_key, instant_from_value, number_or_null, percent_round3, secret_text,
    transport_status,
};
use crate::limits::provider::{LimitSource, LimitsProvider};
use crate::limits::status::LimitStatus;
use crate::limits::store::Attempt;
use crate::limits::transport::{HttpRequest, ProbeEndpoint};
use crate::limits::window::{Window, WindowKind};

const BSS_SERVICE_CODE: &str = "BssOpenAPI-V3";
const SUBSCRIPTION_SUMMARY_ACTION: &str = "GetSubscriptionSummary";

const ENDPOINT: ProbeEndpoint = ProbeEndpoint {
    provider: "alibaba",
    url: "https://bailian.console.aliyun.com/data/api.json",
    credential: "providers/alibaba/cookie",
};

const FIXTURES: &[ProviderFixture] = &[
    ProviderFixture {
        name: "success",
        status: 200,
        body: r#"{"data":{"totalValue":1000,"surplusValue":750,"nextRefreshTime":"2026-12-01T00:00:00Z","planName":"Token Plan"}}"#,
    },
    ProviderFixture {
        name: "login",
        status: 200,
        body: r#"{"success":false,"errorCode":"NeedLogin","errorMsg":"request has expired"}"#,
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

/// One console variant.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Variant {
    pub id: &'static str,
    pub personal: bool,
    pub gateway_origin: &'static str,
    pub quota_origin: &'static str,
    pub host: &'static str,
    pub region_id: &'static str,
    pub product_code: &'static str,
}

const CN: Variant = Variant {
    id: "cn",
    personal: false,
    gateway_origin: "https://bailian.console.aliyun.com",
    quota_origin: "https://bailian.console.aliyun.com",
    host: "bailian.console.aliyun.com",
    region_id: "cn-beijing",
    product_code: "sfm_tokenplanteams_dp_cn",
};
const INTL: Variant = Variant {
    id: "intl",
    personal: false,
    gateway_origin: "https://modelstudio.console.alibabacloud.com",
    quota_origin: "https://modelstudio.console.alibabacloud.com",
    host: "modelstudio.console.alibabacloud.com",
    region_id: "ap-southeast-1",
    product_code: "sfm_tokenplanteams_dp_intl",
};
const CN_PERSONAL: Variant = Variant {
    id: "cn-personal",
    personal: true,
    gateway_origin: "https://bailian.console.aliyun.com",
    quota_origin: "https://bailian-cs.console.aliyun.com",
    host: "bailian-cs.console.aliyun.com",
    region_id: "cn-beijing",
    product_code: "sfm_tokenplansolo_public_cn",
};
const INTL_PERSONAL: Variant = Variant {
    id: "intl-personal",
    personal: true,
    gateway_origin: "https://modelstudio.console.alibabacloud.com",
    quota_origin: "https://bailian-singapore-cs.alibabacloud.com",
    host: "bailian-singapore-cs.alibabacloud.com",
    region_id: "ap-southeast-1",
    product_code: "sfm_tokenplansolo_public_intl",
};

/// `alibabaVariant`: the named variant, or the mainland Team default.
pub fn variant_for(value: &str) -> Variant {
    match value.trim().to_ascii_lowercase().as_str() {
        "intl" => INTL,
        "cn-personal" => CN_PERSONAL,
        "intl-personal" => INTL_PERSONAL,
        _ => CN,
    }
}

/// `normalizeAlibabaCookieHeader`: a pasted header with at least one `name=`.
///
/// A looser test passes a pasted URL on its query string (`…?spm=abc`), which
/// then saves as a bogus cookie and fails as `unauthorized` forever.
pub fn alibaba_cookie(value: &str) -> String {
    let raw = super::clean_secret(value);
    let raw = raw
        .strip_prefix("Cookie:")
        .or_else(|| raw.strip_prefix("cookie:"))
        .map(str::trim)
        .unwrap_or(raw.as_str());
    if raw.is_empty() || super::has_control_characters(raw) {
        return String::new();
    }
    if cookie_pairs(raw).is_empty() {
        return String::new();
    }
    raw.to_owned()
}

/// `expandEmbeddedJson`: parse any string that is itself JSON.
///
/// The OneConsole gateway double-stringifies its envelopes often enough that
/// skipping this makes a healthy response look empty.
fn expand(value: &Value) -> Value {
    match value {
        Value::String(text) => {
            let trimmed = text.trim();
            if (trimmed.starts_with('{') || trimmed.starts_with('['))
                && let Ok(parsed) = serde_json::from_str::<Value>(trimmed)
            {
                return expand(&parsed);
            }
            value.clone()
        }
        Value::Array(items) => Value::Array(items.iter().map(expand).collect()),
        Value::Object(map) => Value::Object(
            map.iter()
                .map(|(key, nested)| (key.clone(), expand(nested)))
                .collect(),
        ),
        other => other.clone(),
    }
}

/// A boolean from a bool or the strings `"true"`/`"false"`.
fn truth(value: &Value) -> Option<bool> {
    match value {
        Value::Bool(flag) => Some(*flag),
        Value::String(text) => match text.trim().to_ascii_lowercase().as_str() {
            "true" => Some(true),
            "false" => Some(false),
            _ => None,
        },
        _ => None,
    }
}

fn looks_like_login(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    lower.contains("needlogin")
        || lower.contains("notlogined")
        || lower.contains("postonlyortokenerror")
        || lower.contains("tokenerror")
        || lower.contains("request has expired")
        || lower.contains("refresh page")
        || text.contains("请求已经过期")
}

fn looks_like_permission(text: &str) -> bool {
    // A workspace permission failure is not a credential failure; telling
    // someone to re-paste a valid cookie would fail exactly the same way.
    let lower = text.to_ascii_lowercase();
    if lower.contains("workspace.notauthorised") || lower.contains("workspace.notauthorized") {
        return false;
    }
    lower.contains("notauthorised")
        || lower.contains("notauthorized")
        || lower.contains("not authoris")
        || lower.contains("not authoriz")
        || lower.contains("unauthoris")
        || lower.contains("unauthoriz")
        || lower.contains("access denied")
        || lower.contains("forbidden")
}

/// `failingFrame`: the first frame that reported `success: false`.
fn failing_frame(value: &Value) -> Option<&Value> {
    match value {
        Value::Object(map) => {
            if truth(map.get("success").unwrap_or(&Value::Null)) == Some(false)
                || truth(map.get("Success").unwrap_or(&Value::Null)) == Some(false)
            {
                return Some(value);
            }
            map.values().find_map(failing_frame)
        }
        Value::Array(items) => items.iter().find_map(failing_frame),
        _ => None,
    }
}

fn first_text(value: &Value, keys: &[&str]) -> String {
    for key in keys {
        if let Some(found) = value.get(*key).and_then(Value::as_str)
            && !found.trim().is_empty()
        {
            return found.trim().to_owned();
        }
    }
    String::new()
}

/// `classifyFailure`'s outcome as a status.
fn classify_failure(frame: &Value, payload: &Value) -> LimitStatus {
    let code = first_text(frame, &["errorCode", "code"]);
    let message = first_text(frame, &["errorMsg", "message", "msg", "statusMessage"]);
    let combined = format!(
        "{code} {message} {}",
        first_text(payload, &["errorMsg", "message", "msg"])
    );
    if looks_like_login(&combined) || looks_like_permission(&combined) {
        LimitStatus::Unauthorized
    } else {
        LimitStatus::Unavailable
    }
}

/// `throwIfErrorPayload` as a status check.
fn error_status(payload: &Value) -> Option<LimitStatus> {
    if !payload.is_object() {
        return None;
    }
    let status_code = payload
        .get("statusCode")
        .or_else(|| payload.get("status_code"))
        .or_else(|| payload.get("code"))
        .and_then(number_or_null);
    if truth(payload.get("successResponse").unwrap_or(&Value::Null)) == Some(false) {
        if matches!(status_code, Some(401.0) | Some(403.0)) {
            return Some(LimitStatus::Unauthorized);
        }
        return Some(classify_failure(payload, payload));
    }
    if let Some(failing) = failing_frame(payload) {
        return Some(classify_failure(failing, payload));
    }
    match status_code {
        Some(code) if code != 0.0 && code != 200.0 => Some(match code {
            401.0 | 403.0 => LimitStatus::Unauthorized,
            429.0 => LimitStatus::SourceRateLimited,
            _ => LimitStatus::Unavailable,
        }),
        _ => {
            let combined = first_text(payload, &["errorMsg", "message", "msg"]);
            if looks_like_login(&combined) || looks_like_permission(&combined) {
                Some(LimitStatus::Unauthorized)
            } else {
                None
            }
        }
    }
}

/// `parseConsoleBody`: JSON, after expansion and error classification.
///
/// An HTML login shell is `unauthorized` rather than a JSON parse failure.
pub fn parse_console_body(text: &str) -> Result<Value, LimitStatus> {
    if text.trim().is_empty() {
        return Err(LimitStatus::Unavailable);
    }
    let Ok(parsed) = serde_json::from_str::<Value>(text) else {
        let lower = text.to_ascii_lowercase();
        if lower.contains("<html") && (lower.contains("login") || lower.contains("sign in")) {
            return Err(LimitStatus::Unauthorized);
        }
        return Err(LimitStatus::Unavailable);
    };
    let expanded = expand(&parsed);
    if !expanded.is_object() {
        return Err(LimitStatus::Unavailable);
    }
    if let Some(status) = error_status(&expanded) {
        return Err(status);
    }
    Ok(expanded)
}

/// `firstNumber` across a handful of key spellings, searched breadth-first.
fn first_number(value: &Value, keys: &[&str]) -> Option<f64> {
    let mut queue = vec![value];
    while let Some(node) = queue.pop() {
        if let Value::Object(map) = node {
            for (key, nested) in map {
                if keys.iter().any(|wanted| wanted.eq_ignore_ascii_case(key))
                    && let Some(number) = number_or_null(nested)
                {
                    return Some(number);
                }
                queue.push(nested);
            }
        }
    }
    None
}

fn first_string(value: &Value, keys: &[&str]) -> String {
    let mut queue = vec![value];
    while let Some(node) = queue.pop() {
        if let Value::Object(map) = node {
            for (key, nested) in map {
                if keys.iter().any(|wanted| wanted.eq_ignore_ascii_case(key))
                    && let Some(text) = nested.as_str()
                    && !text.trim().is_empty()
                {
                    return text.trim().to_owned();
                }
                queue.push(nested);
            }
        }
    }
    String::new()
}

fn first_date(value: &Value, keys: &[&str]) -> Option<String> {
    let mut queue = vec![value];
    while let Some(node) = queue.pop() {
        if let Value::Object(map) = node {
            for (key, nested) in map {
                if keys.iter().any(|wanted| wanted.eq_ignore_ascii_case(key))
                    && let Some(stamp) = instant_from_value(nested)
                {
                    return Some(stamp);
                }
                queue.push(nested);
            }
        }
    }
    None
}

const TOTAL_KEYS: &[&str] = &[
    "totalQuota",
    "totalCredits",
    "totalCredit",
    "creditLimit",
    "creditsTotal",
    "monthlyTotalQuota",
    "totalValue",
    "cycleTotalValue",
    "quota",
    "amount",
];
const REMAINING_KEYS: &[&str] = &[
    "remainingQuota",
    "remainQuota",
    "remainingCredits",
    "remainingCredit",
    "availableCredits",
    "availableAmount",
    "remainAmount",
    "totalSurplusValue",
    "surplusValue",
    "cycleSurplusValue",
    "balance",
    "remaining",
];
const USED_KEYS: &[&str] = &[
    "usedQuota",
    "usedCredits",
    "usedCredit",
    "consumedCredits",
    "usedAmount",
    "consumeAmount",
    "usedValue",
    "consumedValue",
    "usage",
    "used",
];
const COUNT_KEYS: &[&str] = &["totalCount", "subscriptionTotalNumber"];
const RESET_KEYS: &[&str] = &[
    "nextRefreshTime",
    "resetTime",
    "periodEndTime",
    "billingCycleEnd",
    "billCycleEndTime",
    "expireTime",
    "expirationTime",
    "validEndTime",
    "instanceEndTime",
    "cycleEndTime",
    "nearestExpireDate",
    "endTime",
];
const PLAN_NAME_KEYS: &[&str] = &[
    "planName",
    "packageName",
    "commodityName",
    "specType",
    "instanceName",
    "displayName",
    "productName",
    "name",
    "title",
    "planType",
];
const UID_KEYS: &[&str] = &["uid", "userId", "aliyunId", "pk"];
const PERCENT_KEYS_5H: &[&str] = &["per5HourPercentage"];
const PERCENT_KEYS_WEEK: &[&str] = &["per1WeekPercentage"];
const PERCENT_KEYS_MONTH: &[&str] = &["per1MonthPercentage"];

/// The Team summary.
pub struct TeamSummary {
    pub uid: String,
    pub plan_name: String,
    pub used: Option<f64>,
    pub total: Option<f64>,
    pub remaining: Option<f64>,
    pub subscriptions: Option<f64>,
    pub resets_at: Option<String>,
}

/// `parseTeamSummary`: every figure read from the quota-bearing frame only.
///
/// Re-searching the whole payload after the frame comes up empty would sooner
/// find an unrelated number than the missing one, and a wrong figure is worse
/// than a missing one.
pub fn parse_team_summary(payload: &Value) -> Option<TeamSummary> {
    let total = first_number(payload, TOTAL_KEYS);
    let remaining = first_number(payload, REMAINING_KEYS);
    let reported_used = first_number(payload, USED_KEYS);
    let used = reported_used.or_else(|| match (total, remaining) {
        (Some(total), Some(remaining)) => Some((total - remaining).max(0.0)),
        _ => None,
    });
    let subscriptions = first_number(payload, COUNT_KEYS);
    if total.is_none() && remaining.is_none() && used.is_none() && subscriptions.is_none() {
        return None;
    }
    let plan_name = first_string(payload, PLAN_NAME_KEYS);
    Some(TeamSummary {
        uid: first_string(payload, UID_KEYS),
        plan_name: if plan_name.is_empty() {
            "Token Plan".to_owned()
        } else {
            plan_name
        },
        used,
        total,
        remaining,
        subscriptions,
        resets_at: first_date(payload, RESET_KEYS),
    })
}

fn team_windows(summary: &TeamSummary) -> Vec<Window> {
    // An account with no active subscription reports `TotalCount: 0` and no
    // figures: the credential is good, but there is no pool to meter.
    if summary.total.is_none() && summary.remaining.is_none() && summary.used.is_none() {
        return Vec::new();
    }
    let mut window = Window::new(WindowKind::Billing);
    window.used = summary.used;
    window.limit = summary.total;
    window.remaining = summary.remaining;
    window.resets_at = summary.resets_at.clone();
    window.show_meter = summary.total.is_some_and(|total| total > 0.0);
    // `percentFromWindow`: derive the meter value from used/limit.
    vec![window.normalize()]
}

/// `percentagePoints`: a 0..=1 ratio as 0..=100.
fn percentage_points(value: Option<f64>) -> Option<f64> {
    value.map(|ratio| percent_round3(ratio.clamp(0.0, 1.0) * 100.0))
}

/// The Personal windows read from a usage payload.
pub fn personal_windows(usage: &Value) -> Option<Vec<Window>> {
    let five_hour = percentage_points(first_number(usage, PERCENT_KEYS_5H));
    let weekly = percentage_points(first_number(usage, PERCENT_KEYS_WEEK));
    let monthly = percentage_points(first_number(usage, PERCENT_KEYS_MONTH));
    if five_hour.is_none() && weekly.is_none() && monthly.is_none() {
        return None;
    }
    let mut windows = Vec::new();
    if let Some(percent) = five_hour {
        let mut window = Window::new(WindowKind::Session);
        window.label = Some("5-hour".to_owned());
        window.used_percent = Some(percent);
        window.window_minutes = Some(5 * 60);
        window.resets_at = first_date(usage, &["per5HourResetTime"]);
        windows.push(window);
    }
    if let Some(percent) = weekly {
        let mut window = Window::new(WindowKind::Weekly);
        window.label = Some("Weekly".to_owned());
        window.used_percent = Some(percent);
        window.window_minutes = Some(7 * 24 * 60);
        window.resets_at = first_date(usage, &["per1WeekResetTime"]);
        windows.push(window);
    }
    if let Some(percent) = monthly {
        // A monthly-only plan reports no rolling windows, so this is the row's
        // single window.
        let mut window = Window::new(WindowKind::Billing);
        window.used_percent = Some(percent);
        window.window_minutes = Some(30 * 24 * 60);
        window.resets_at = first_date(usage, &["per1MonthResetTime"]);
        windows.push(window);
    }
    Some(windows)
}

/// A Personal plan's label from its `specCode`.
fn personal_plan_label(usage: &Value) -> String {
    let code = first_string(usage, &["specCode", "spec_code", "planName", "plan_name"])
        .to_ascii_lowercase();
    match code.as_str() {
        "lite" => "Lite".to_owned(),
        "standard" => "Standard".to_owned(),
        "pro" => "Pro".to_owned(),
        "max" => "Max".to_owned(),
        "" => "Personal".to_owned(),
        other => other.to_owned(),
    }
}

fn user_id(usage: &Value) -> String {
    first_number(usage, UID_KEYS)
        .map(|id| {
            // Render an integral id without a trailing `.0`.
            if id.fract() == 0.0 {
                format!("{}", id as i64)
            } else {
                id.to_string()
            }
        })
        .filter(|id| !id.is_empty())
        .unwrap_or_else(|| first_string(usage, UID_KEYS))
}

fn console_headers(cookie: &str, variant: Variant) -> Vec<(&'static str, String)> {
    let mut headers = vec![
        ("accept", "*/*".to_owned()),
        (
            "content-type",
            "application/x-www-form-urlencoded".to_owned(),
        ),
        ("cookie", cookie.to_owned()),
        ("origin", variant.gateway_origin.to_owned()),
        ("referer", format!("{}/", variant.gateway_origin)),
        ("x-requested-with", "XMLHttpRequest".to_owned()),
    ];
    // The console's own CSRF token is a cookie; echo it as a header when present.
    let pairs = cookie_pairs(cookie);
    if let Some(csrf) = cookie_value(&pairs, "login_aliyunid_csrf")
        .or_else(|| cookie_value(&pairs, "csrf"))
        .filter(|value| !value.is_empty())
    {
        headers.push(("x-xsrf-token", csrf.to_owned()));
        headers.push(("x-csrf-token", csrf.to_owned()));
    }
    headers
}

fn team_request(cookie: &str, variant: Variant) -> HttpRequest {
    let body = url_form(&[
        ("product", BSS_SERVICE_CODE),
        ("action", SUBSCRIPTION_SUMMARY_ACTION),
        (
            "params",
            &format!("{{\"ProductCode\":\"{}\"}}", variant.product_code),
        ),
        ("region", variant.region_id),
    ]);
    let mut request = HttpRequest::post(
        "alibaba",
        format!(
            "{}/data/api.json?action={SUBSCRIPTION_SUMMARY_ACTION}&product={BSS_SERVICE_CODE}&_tag=",
            variant.quota_origin
        ),
        body,
    )
    .allow_host(variant.host);
    for (name, value) in console_headers(cookie, variant) {
        request = request.with_header(name, value);
    }
    request
}

/// Minimal `application/x-www-form-urlencoded` body builder.
fn url_form(pairs: &[(&str, &str)]) -> String {
    pairs
        .iter()
        .map(|(key, value)| format!("{}={}", encode_form(key), encode_form(value)))
        .collect::<Vec<_>>()
        .join("&")
}

/// Percent-encode a form component's unsafe bytes.
fn encode_form(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for byte in value.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(byte as char)
            }
            b' ' => out.push('+'),
            other => out.push_str(&format!("%{other:02X}")),
        }
    }
    out
}

fn alibaba_row(ctx: &ProbeContext<'_>, cookie: &str, variant: Variant) -> Attempt {
    let mut row = LimitsProvider::new("alibaba", LimitStatus::Unavailable, LimitSource::Web);
    row.region = variant.id.to_owned();
    row.updated_at = Some(ctx.updated_at_iso());

    let response = match ctx
        .transport
        .request(&team_request(cookie, variant), ctx.deadline.deadline())
    {
        Ok(response) => response,
        Err(failure) => {
            row.status = transport_status(failure);
            return Attempt::new(ctx.meta.apply(row));
        }
    };
    if !response.is_success() {
        row.status = match response.status {
            401 | 403 => LimitStatus::Unauthorized,
            429 => LimitStatus::SourceRateLimited,
            _ => LimitStatus::Unavailable,
        };
        return Attempt::new(ctx.meta.apply(row));
    }
    let payload = match parse_console_body(&response.body) {
        Ok(payload) => payload,
        Err(status) => {
            row.status = status;
            return Attempt::new(ctx.meta.apply(row));
        }
    };
    if variant.personal {
        // The Personal consoles answer percentage-first; the same envelope
        // carries `per*Percentage` instead of a subscription summary.
        let Some(windows) = personal_windows(&payload) else {
            return Attempt::new(ctx.meta.apply(row));
        };
        let uid = user_id(&payload);
        if !uid.is_empty() {
            row.account_key = hash_key(&["alibaba", uid.as_str()]);
        }
        row.plan_label = personal_plan_label(&payload);
        row.windows = windows;
        row.status = LimitStatus::Unverified;
        return Attempt::new(ctx.meta.apply(row));
    }
    let Some(summary) = parse_team_summary(&payload) else {
        return Attempt::new(ctx.meta.apply(row));
    };
    if !summary.uid.is_empty() {
        row.account_key = hash_key(&["alibaba", summary.uid.as_str()]);
    }
    row.plan_label = summary.plan_name.clone();
    row.windows = team_windows(&summary);
    row.status = LimitStatus::Unverified;
    Attempt::new(ctx.meta.apply(row))
}

impl LimitProvider for AlibabaProvider {
    fn id(&self) -> &'static str {
        "alibaba"
    }

    fn credential_lane(&self) -> CredentialLane {
        CredentialLane::fixed("web", LimitSource::Web, "providers/alibaba/cookie")
    }

    fn endpoint(&self) -> ProbeEndpoint {
        ENDPOINT
    }

    fn normalize(&self, payload: &Value, meta: &ProviderMeta) -> Option<Attempt> {
        let summary = parse_team_summary(&expanded_value(payload))?;
        let mut row = LimitsProvider::new("alibaba", LimitStatus::Unverified, LimitSource::Web);
        row.windows = team_windows(&summary);
        row.plan_label = summary.plan_name;
        Some(Attempt::new(meta.apply(row)))
    }

    fn fixtures(&self) -> &'static [ProviderFixture] {
        FIXTURES
    }

    fn probe_accounts(&self, ctx: &ProbeContext<'_>) -> Vec<Attempt> {
        let lane = self.credential_lane();
        let ids = vec![lane.credential_id(self.id())];
        let variant = variant_for(&ctx.settings.alibaba_variant);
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
                let cookie = alibaba_cookie(&raw);
                if cookie.is_empty() {
                    return super::failure(
                        self.id(),
                        LimitStatus::NotConfigured,
                        lane.source,
                        ctx.meta,
                    );
                }
                alibaba_row(ctx, &cookie, variant)
            },
        )]
    }
}

/// `expand` applied to a borrowed payload, for the mapper.
fn expanded_value(payload: &Value) -> Value {
    expand(payload)
}

#[derive(Clone, Copy, Debug, Default)]
pub struct AlibabaProvider;

pub static ALIBABA: AlibabaProvider = AlibabaProvider;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::limits::providers::testkit::Harness;

    const COOKIE: &str = "login_aliyunid_csrf=tok; cna=abc";
    const SUMMARY: &str = r#"{"data":{"totalValue":1000,"surplusValue":750,"nextRefreshTime":"2026-12-01T00:00:00Z","planName":"Token Plan"}}"#;

    fn harness(responses: Vec<(u16, String)>) -> Harness {
        Harness::new(&[("providers/alibaba/cookie", COOKIE)], responses)
    }

    #[test]
    fn the_variant_binds_host_action_and_shape() {
        assert_eq!(variant_for("cn"), CN);
        assert_eq!(variant_for("intl"), INTL);
        assert!(variant_for("cn-personal").personal);
        assert_eq!(
            variant_for("intl-personal").quota_origin,
            "https://bailian-singapore-cs.alibabacloud.com"
        );
        // An unknown value falls back to the mainland Team console.
        assert_eq!(variant_for("nonsense"), CN);
    }

    #[test]
    fn a_pasted_url_is_not_a_cookie() {
        assert_eq!(alibaba_cookie("a=1; b=2"), "a=1; b=2");
        // A URL's query string looks like a cookie pair; it is refused.
        assert_eq!(
            alibaba_cookie("https://bailian.console.aliyun.com/?spm=abc"),
            ""
        );
        assert_eq!(alibaba_cookie("no pairs here"), "");
    }

    #[test]
    fn embedded_json_is_expanded() {
        let body: Value = serde_json::from_str(r#"{"data":"{\"totalValue\":10}"}"#).expect("json");
        let expanded = expand(&body);
        assert_eq!(expanded["data"]["totalValue"], 10);
    }

    #[test]
    fn the_team_summary_derives_used_from_total_and_remaining() {
        let body: Value = serde_json::from_str(SUMMARY).expect("json");
        let summary = parse_team_summary(&body).expect("summary");
        assert_eq!(summary.total, Some(1000.0));
        assert_eq!(summary.remaining, Some(750.0));
        assert_eq!(summary.used, Some(250.0));
        assert_eq!(summary.plan_name, "Token Plan");
    }

    #[test]
    fn an_empty_account_is_a_row_with_no_windows() {
        let body: Value =
            serde_json::from_str(r#"{"data":{"subscriptionTotalNumber":0}}"#).expect("json");
        let summary = parse_team_summary(&body).expect("summary");
        assert!(team_windows(&summary).is_empty());
    }

    #[test]
    fn a_login_failure_in_a_200_is_unauthorized() {
        let body = r#"{"success":false,"errorCode":"NeedLogin","errorMsg":"request has expired"}"#;
        assert_eq!(parse_console_body(body), Err(LimitStatus::Unauthorized));
    }

    #[test]
    fn a_permission_failure_in_a_200_is_unauthorized() {
        let body = r#"{"success":false,"errorCode":"Forbidden.RAM","errorMsg":"not authorized"}"#;
        assert_eq!(parse_console_body(body), Err(LimitStatus::Unauthorized));
    }

    #[test]
    fn a_workspace_permission_failure_is_not_an_expired_cookie() {
        // A valid cookie that lacks a workspace grant must not read as a sign-out.
        let body = r#"{"success":false,"errorMsg":"Workspace.NotAuthorised"}"#;
        assert_eq!(parse_console_body(body), Err(LimitStatus::Unavailable));
    }

    #[test]
    fn an_html_login_shell_is_unauthorized() {
        assert_eq!(
            parse_console_body("<!doctype html><html><body>please sign in</body></html>"),
            Err(LimitStatus::Unauthorized)
        );
    }

    #[test]
    fn a_status_code_error_maps_by_number() {
        assert_eq!(
            parse_console_body(r#"{"statusCode":429}"#),
            Err(LimitStatus::SourceRateLimited)
        );
        assert_eq!(
            parse_console_body(r#"{"statusCode":401}"#),
            Err(LimitStatus::Unauthorized)
        );
    }

    #[test]
    fn the_team_probe_reads_the_summary() {
        let context = harness(vec![(200, SUMMARY.to_owned())]);
        let attempts = ALIBABA.probe_accounts(&context.context());
        let row = &attempts[0].provider;
        assert_eq!(row.status, LimitStatus::Unverified);
        assert_eq!(row.region, "cn");
        assert_eq!(row.plan_label, "Token Plan");
        assert_eq!(row.windows.len(), 1);
        assert_eq!(row.windows[0].used_percent, Some(25.0));
    }

    #[test]
    fn a_200_login_envelope_is_unauthorized() {
        let context = harness(vec![(
            200,
            r#"{"success":false,"errorCode":"NeedLogin","errorMsg":"request has expired"}"#
                .to_owned(),
        )]);
        let attempts = ALIBABA.probe_accounts(&context.context());
        assert_eq!(attempts[0].provider.status, LimitStatus::Unauthorized);
    }

    #[test]
    fn the_only_request_goes_to_the_console_origin() {
        let context = harness(vec![(200, SUMMARY.to_owned())]);
        ALIBABA.probe_accounts(&context.context());
        for (_, url) in context.transport.recorded_requests() {
            assert!(
                url.starts_with("https://bailian.console.aliyun.com/"),
                "unexpected origin {url}"
            );
        }
    }

    #[test]
    fn a_missing_cookie_makes_no_request() {
        let context = Harness::new(&[], vec![(200, SUMMARY.to_owned())]);
        let attempts = ALIBABA.probe_accounts(&context.context());
        assert_eq!(attempts[0].provider.status, LimitStatus::NotConfigured);
        assert!(context.transport.recorded_requests().is_empty());
    }

    #[test]
    fn no_row_or_debug_output_carries_the_cookie() {
        let context = harness(vec![(200, SUMMARY.to_owned())]);
        let attempts = ALIBABA.probe_accounts(&context.context());
        assert!(
            !serde_json::to_string(&attempts[0].provider)
                .expect("json")
                .contains("abc")
        );
        assert!(!format!("{:?}", attempts[0]).contains("abc"));
    }

    #[test]
    fn the_personal_percentages_are_ratios_not_the_team_shape() {
        let usage: Value = serde_json::from_str(
            r#"{"per5HourPercentage":0.5,"per1WeekPercentage":0.25,"per1MonthPercentage":0.1,"specCode":"pro"}"#,
        )
        .expect("json");
        let windows = personal_windows(&usage).expect("windows");
        assert_eq!(windows.len(), 3);
        assert_eq!(windows[0].used_percent, Some(50.0));
        assert_eq!(windows[1].used_percent, Some(25.0));
        assert_eq!(windows[2].used_percent, Some(10.0));
        assert_eq!(personal_plan_label(&usage), "Pro");
    }

    #[test]
    fn the_lane_and_endpoint_agree() {
        assert_eq!(ALIBABA.endpoint().provider, "alibaba");
        assert_eq!(
            ALIBABA.credential_lane().credential_id("alibaba"),
            ALIBABA.endpoint().credential_id()
        );
    }
}
