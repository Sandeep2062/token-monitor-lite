//! Qoder quota provider.
//!
//! Ports `fetchQoderLimits` (`providers/qoder/limits.js`): a pasted session
//! cookie reads the personal credit allowance, the organization-shared pool
//! (best effort) and the plan label.
//!
//! **Two sites, one provider.** `qoder.com` and `qoder.com.cn` are separate
//! services with separate quota pools, chosen by the `qoderSite` setting. A
//! cookie belongs to one of them and cannot authenticate the other, so the
//! origin is fixed per site and the identity is namespaced by it: the same user
//! id on each site is a different account.
//!
//! **Origin.** Every request is pinned to the selected site's host.

use serde_json::Value;

use super::{
    CredentialLane, LimitProvider, ProbeContext, ProviderFixture, ProviderMeta, clean_secret,
    hash_key, instant_from_value, number_or_null, percent_round3, secret_text, status_for_http,
    transport_status,
};
use crate::limits::provider::{LimitSource, LimitsProvider};
use crate::limits::status::LimitStatus;
use crate::limits::store::Attempt;
use crate::limits::transport::{HttpRequest, ProbeEndpoint};
use crate::limits::window::{Window, WindowKind};

const GLOBAL_ORIGIN: &str = "https://qoder.com";
const CN_ORIGIN: &str = "https://qoder.com.cn";
const GLOBAL_HOST: &str = "qoder.com";
const CN_HOST: &str = "qoder.com.cn";

const ENDPOINT: ProbeEndpoint = ProbeEndpoint {
    provider: "qoder",
    url: "https://qoder.com/api/v2/me/usages/big_model_credits",
    credential: "providers/qoder/cookie",
};

const FIXTURES: &[ProviderFixture] = &[
    ProviderFixture {
        name: "success",
        status: 200,
        body: r#"{"data":{"userId":"u_1","totalQuota":{"quotaSummary":{"usedValue":120,"limitValue":1000,"unit":"credits"}},"sharedQuota":{"quotaSummary":{"usedValue":10,"limitValue":500}},"nextResetAt":"2026-12-01T00:00:00Z"}}"#,
    },
    ProviderFixture {
        name: "shared",
        status: 200,
        body: r#"{"data":{"sharedQuota":{"quotaSummary":{"usedValue":25,"limitValue":500}}}}"#,
    },
    ProviderFixture {
        name: "plan",
        status: 200,
        body: r#"{"data":{"plan_tier":"PLAN_TIER_PRO","nextRefreshDate":"2026-12-01T00:00:00Z"}}"#,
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

/// Which console the cookie belongs to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum QoderSite {
    Global,
    Cn,
}

impl QoderSite {
    /// `qoderSite`: anything naming the CN host is CN; everything else is global.
    pub fn from_setting(value: &str) -> Self {
        let lowered = value.trim().to_ascii_lowercase();
        if lowered == "cn" || lowered == "china" || lowered.contains("qoder.com.cn") {
            Self::Cn
        } else {
            Self::Global
        }
    }

    pub fn origin(self) -> &'static str {
        match self {
            Self::Global => GLOBAL_ORIGIN,
            Self::Cn => CN_ORIGIN,
        }
    }

    pub fn host(self) -> &'static str {
        match self {
            Self::Global => GLOBAL_HOST,
            Self::Cn => CN_HOST,
        }
    }

    pub fn region(self) -> &'static str {
        match self {
            Self::Global => "global",
            Self::Cn => "cn",
        }
    }
}

/// `qoderCookie`: only the surrounding quotes are stripped.
pub fn qoder_cookie(value: &str) -> String {
    clean_secret(value)
}

/// `planText`: an enum-tier string as a display label.
fn plan_text(value: &str) -> String {
    let raw = value.trim();
    if raw.is_empty() {
        return String::new();
    }
    let normalised = raw
        .strip_prefix("ORGANIZATION_PLAN_TIER_")
        .or_else(|| raw.strip_prefix("PLAN_TIER_"))
        .unwrap_or_else(|| raw.strip_prefix("PLAN_TIER_").unwrap_or(raw))
        .replace(['_', '-'], " ")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_ascii_lowercase();
    let known = match normalised.as_str() {
        "free" | "community" | "communityedition" | "community edition" => {
            Some("Community Edition")
        }
        "protrial" | "pro trial" => Some("Pro Trial"),
        "pro" => Some("Pro"),
        "proplus" | "pro plus" | "pro+" => Some("Pro+"),
        "ultra" => Some("Ultra"),
        "team" | "teams" => Some("Teams"),
        "enterprise" => Some("Enterprise"),
        _ => None,
    };
    if let Some(label) = known {
        return label.to_owned();
    }
    // An unrecognised value still reads as words, never a raw enum.
    raw.replace(['_', '-'], " ")
        .split_whitespace()
        .map(|word| {
            let mut chars = word.chars();
            match chars.next() {
                Some(first) => first.to_uppercase().collect::<String>() + chars.as_str(),
                None => String::new(),
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
        .replace("Pro Plus", "Pro+")
}

const PLAN_FIELDS: [&str; 8] = [
    "plan_tier",
    "planTier",
    "plan",
    "tier",
    "name",
    "product_name",
    "productName",
    "subscription_type",
];

fn first_plan_label(source: &Value) -> String {
    for field in PLAN_FIELDS {
        if let Some(label) = source.get(field).and_then(Value::as_str).map(plan_text)
            && !label.is_empty()
        {
            return label;
        }
    }
    String::new()
}

/// `parseQoderPlanLabel`: the first plan-bearing place in the payload.
pub fn parse_plan_label(body: &Value) -> String {
    let direct = first_plan_label(body);
    if !direct.is_empty() {
        return direct;
    }
    let data = &body["data"];
    if data.is_object() {
        let label = first_plan_label(data);
        if !label.is_empty() {
            return label;
        }
        for nested in ["subscription", "current", "currentPlan", "current_plan"] {
            let label = first_plan_label(&data[nested]);
            if !label.is_empty() {
                return label;
            }
        }
    }
    for nested in ["subscription", "current", "currentPlan", "current_plan"] {
        let label = first_plan_label(&body[nested]);
        if !label.is_empty() {
            return label;
        }
    }
    String::new()
}

/// A quota summary: used, total, remaining, percent.
struct Summary {
    used: f64,
    total: f64,
    remaining: f64,
    percent: f64,
}

fn read<'a>(value: &'a Value, camel: &str, snake: &str) -> Option<&'a Value> {
    value.get(camel).or_else(|| value.get(snake))
}

fn parse_summary(summary: &Value) -> Option<Summary> {
    if !summary.is_object() {
        return None;
    }
    let used = number_or_null(read(summary, "usedValue", "used_value")?)?;
    let total = number_or_null(read(summary, "limitValue", "limit_value")?)?;
    if used < 0.0 || total < 0.0 {
        return None;
    }
    // `remainingValue` and `usagePercentage` are optional: the reference derives
    // both when absent, so neither may void the whole summary.
    let remaining = read(summary, "remainingValue", "remaining_value")
        .and_then(number_or_null)
        .unwrap_or((total - used).max(0.0))
        .max(0.0);
    let explicit = read(summary, "usagePercentage", "usage_percentage").and_then(number_or_null);
    let percent = match explicit {
        Some(value) => value,
        None if total > 0.0 => used / total * 100.0,
        None => 100.0,
    }
    .clamp(0.0, 100.0);
    Some(Summary {
        used,
        total,
        remaining,
        percent,
    })
}

fn summary_of(container: &Value) -> Option<Summary> {
    parse_summary(read(container, "quotaSummary", "quota_summary")?)
}

fn credit_window(label: &str, summary: &Summary, resets_at: Option<String>) -> Window {
    let percent = if summary.total > 0.0 {
        (summary.used / summary.total * 100.0).clamp(0.0, 100.0)
    } else {
        summary.percent
    };
    let mut window = Window::new(WindowKind::Billing);
    window.label = Some(label.to_owned());
    window.used = Some(summary.used);
    window.limit = Some(summary.total);
    window.remaining = Some(summary.remaining);
    window.used_percent = Some(percent_round3(percent));
    window.resets_at = resets_at;
    window.show_meter = true;
    window
}

fn reset_at(payload: &Value) -> Option<String> {
    let value = read(payload, "nextResetAt", "next_reset_at")?;
    if value.as_f64().is_some_and(|value| value <= 0.0) {
        return None;
    }
    instant_from_value(value)
}

/// `parseQoderUsage`: personal credits plus, when present, the shared pool.
///
/// A missing `totalQuota.quotaSummary` is a shape change and yields `None`.
pub fn parse_usage(
    body: &Value,
    shared: Option<&Value>,
    plan_resets_at: Option<String>,
) -> Option<Vec<Window>> {
    let payload = if body["data"].is_object() {
        &body["data"]
    } else {
        body
    };
    let personal = summary_of(read(payload, "totalQuota", "total_quota")?)?;
    // The shared pool is best effort: absent when the account has no team, and
    // its absence must not discard a personal allowance that just succeeded.
    let shared_summary = shared.and_then(|shared_body| {
        let payload = if shared_body["data"].is_object() {
            &shared_body["data"]
        } else {
            shared_body
        };
        summary_of(read(payload, "sharedQuota", "shared_quota")?)
    });
    let mut windows = Vec::new();
    if personal.total > 0.0 {
        windows.push(credit_window("Credits", &personal, reset_at(payload)));
    }
    if let Some(shared) = shared_summary.filter(|shared| shared.total > 0.0) {
        // The shared pool resets on the plan cycle, not the personal one.
        windows.push(credit_window("Team credits", &shared, plan_resets_at));
    }
    Some(windows)
}

/// `qoderPayloadUserId`: the id in the usage payload.
fn payload_user_id(body: &Value) -> String {
    let payload = if body["data"].is_object() {
        &body["data"]
    } else {
        body
    };
    read(payload, "userId", "user_id")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_owned()
}

/// The `qoderuid` cookie's value, percent-decoded.
fn cookie_user_id(cookie: &str) -> String {
    for part in cookie.split(';') {
        let Some((name, value)) = part.split_once('=') else {
            continue;
        };
        if name.trim() != "qoderuid" {
            continue;
        }
        let value = value.trim();
        return percent_decode(value).unwrap_or_else(|| value.to_owned());
    }
    String::new()
}

/// Decode `%XX` escapes, or `None` when the input is not valid percent-encoding.
fn percent_decode(value: &str) -> Option<String> {
    let bytes = value.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' {
            let hex = value.get(index + 1..index + 3)?;
            let byte = u8::from_str_radix(hex, 16).ok()?;
            out.push(byte);
            index += 3;
        } else {
            out.push(bytes[index]);
            index += 1;
        }
    }
    String::from_utf8(out).ok()
}

/// The identity and its alias: the site-namespaced user id wins, the cookie
/// hash is kept only as an alias for rows recorded before the id was used.
fn identity(
    body: &Value,
    shared: Option<&Value>,
    cookie: &str,
    site: QoderSite,
) -> (String, Vec<String>) {
    let cookie_key = hash_key(&["qoder", cookie]);
    let user_id = payload_user_id(body);
    let user_id = if user_id.is_empty() {
        shared.map(payload_user_id).unwrap_or_default()
    } else {
        user_id
    };
    let user_id = if user_id.is_empty() {
        cookie_user_id(cookie)
    } else {
        user_id
    };
    if user_id.is_empty() {
        return (cookie_key, Vec::new());
    }
    let account_key = hash_key(&["qoder", site.region(), &format!("user:{user_id}")]);
    let mut aliases = Vec::new();
    if account_key != cookie_key {
        aliases.push(cookie_key);
    }
    (account_key, aliases)
}

fn request(url: &str, cookie: &str, site: QoderSite) -> HttpRequest {
    HttpRequest::get("qoder", url)
        .allow_host(site.host())
        .with_header("cookie", cookie.to_owned())
        .with_header("accept", "application/json, text/plain, */*")
        .with_header("accept-language", "en-US,en;q=0.9")
        .with_header("origin", site.origin())
        .with_header("referer", format!("{}/account/usage", site.origin()))
        .with_header("x-requested-with", "XMLHttpRequest")
        .with_header("bx-v", "2.5.35")
}

fn qoder_row(ctx: &ProbeContext<'_>, cookie: &str, site: QoderSite) -> Attempt {
    let mut row = LimitsProvider::new("qoder", LimitStatus::Unavailable, LimitSource::Web);
    row.region = site.region().to_owned();
    row.updated_at = Some(ctx.updated_at_iso());

    let usage_url = format!("{}/api/v2/me/usages/big_model_credits", site.origin());
    let usage = match ctx
        .transport
        .request(&request(&usage_url, cookie, site), ctx.deadline.deadline())
    {
        Ok(response) => response,
        Err(failure) => {
            row.status = transport_status(failure);
            return Attempt::new(ctx.meta.apply(row));
        }
    };
    if !usage.is_success() {
        row.status = status_for_http(usage.status);
        return Attempt::new(ctx.meta.apply(row));
    }
    let Ok(body) = serde_json::from_str::<Value>(&usage.body) else {
        return Attempt::new(ctx.meta.apply(row));
    };

    // The shared pool is optional: a personal account has none, and a rejection
    // there must not discard the personal allowance.
    let shared = ctx
        .transport
        .request(
            &request(
                &format!(
                    "{}/api/v1/me/organization-shared-usages/big_model_credits",
                    site.origin()
                ),
                cookie,
                site,
            ),
            ctx.deadline.deadline(),
        )
        .ok()
        .filter(|response| {
            response.is_success() || response.status == 403 || response.status == 404
        })
        .filter(|response| response.is_success())
        .and_then(|response| serde_json::from_str::<Value>(&response.body).ok());
    let shared_status_ok = shared.is_some();

    // The plan enriches the label and the team reset; its failure is not the
    // lane's failure.
    let plan = ctx
        .transport
        .request(
            &request(
                &format!("{}/api/v1/me/userplan", site.origin()),
                cookie,
                site,
            ),
            ctx.deadline.deadline(),
        )
        .ok()
        .filter(|response| response.is_success())
        .and_then(|response| serde_json::from_str::<Value>(&response.body).ok());
    let plan_label = plan.as_ref().map(parse_plan_label).unwrap_or_default();
    let plan_reset = plan.as_ref().and_then(|body| {
        let payload = if body["data"].is_object() {
            &body["data"]
        } else {
            body
        };
        instant_from_value(read(payload, "nextRefreshDate", "next_refresh_date")?)
    });

    let Some(windows) = parse_usage(
        &body,
        shared.as_ref().filter(|_| shared_status_ok),
        plan_reset,
    ) else {
        return Attempt::new(ctx.meta.apply(row));
    };
    let (account_key, aliases) = identity(&body, shared.as_ref(), cookie, site);
    row.account_key = account_key;
    let _ = aliases;
    row.account_label = plan_label;
    row.windows = windows;
    row.status = LimitStatus::Unverified;
    Attempt::new(ctx.meta.apply(row))
}

impl LimitProvider for QoderProvider {
    fn id(&self) -> &'static str {
        "qoder"
    }

    fn credential_lane(&self) -> CredentialLane {
        CredentialLane::fixed("web", LimitSource::Web, "providers/qoder/cookie")
    }

    fn endpoint(&self) -> ProbeEndpoint {
        ENDPOINT
    }

    fn normalize(&self, payload: &Value, meta: &ProviderMeta) -> Option<Attempt> {
        let windows = parse_usage(payload, None, None)?;
        let mut row = LimitsProvider::new("qoder", LimitStatus::Unverified, LimitSource::Web);
        row.windows = windows;
        Some(Attempt::new(meta.apply(row)))
    }

    fn fixtures(&self) -> &'static [ProviderFixture] {
        FIXTURES
    }

    fn probe_accounts(&self, ctx: &ProbeContext<'_>) -> Vec<Attempt> {
        let lane = self.credential_lane();
        let ids = vec![lane.credential_id(self.id())];
        let site = QoderSite::from_setting(&ctx.settings.qoder_site);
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
                let cookie = qoder_cookie(&raw);
                if cookie.is_empty() {
                    return super::failure(
                        self.id(),
                        LimitStatus::NotConfigured,
                        lane.source,
                        ctx.meta,
                    );
                }
                qoder_row(ctx, &cookie, site)
            },
        )]
    }
}

#[derive(Clone, Copy, Debug, Default)]
pub struct QoderProvider;

pub static QODER: QoderProvider = QoderProvider;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::limits::providers::testkit::Harness;

    const COOKIE: &str = "qoderuid=u_1; _ga=drop";
    const USAGE: &str = r#"{"data":{"userId":"u_1","totalQuota":{"quotaSummary":{"usedValue":120,"limitValue":1000,"unit":"credits"}},"sharedQuota":{"quotaSummary":{"usedValue":10,"limitValue":500}},"nextResetAt":"2026-12-01T00:00:00Z"}}"#;
    const SHARED: &str =
        r#"{"data":{"sharedQuota":{"quotaSummary":{"usedValue":25,"limitValue":500}}}}"#;
    const PLAN: &str =
        r#"{"data":{"plan_tier":"PLAN_TIER_PRO","nextRefreshDate":"2026-12-01T00:00:00Z"}}"#;

    fn harness(responses: Vec<(u16, String)>) -> Harness {
        Harness::new(&[("providers/qoder/cookie", COOKIE)], responses)
    }

    #[test]
    fn the_site_selects_the_origin_and_the_region() {
        assert_eq!(QoderSite::from_setting("cn"), QoderSite::Cn);
        assert_eq!(QoderSite::from_setting("qoder.com.cn"), QoderSite::Cn);
        assert_eq!(QoderSite::from_setting("global"), QoderSite::Global);
        assert_eq!(QoderSite::from_setting(""), QoderSite::Global);
        assert_eq!(QoderSite::Cn.origin(), "https://qoder.com.cn");
        assert_eq!(QoderSite::Cn.host(), "qoder.com.cn");
        assert_eq!(QoderSite::Global.region(), "global");
    }

    #[test]
    fn the_plan_label_reads_as_words() {
        assert_eq!(plan_text("PLAN_TIER_PRO"), "Pro");
        assert_eq!(plan_text("PLAN_TIER_PRO_PLUS"), "Pro+");
        assert_eq!(plan_text("ORGANIZATION_PLAN_TIER_ENTERPRISE"), "Enterprise");
        assert_eq!(plan_text("weird_tier"), "Weird Tier");
        assert_eq!(plan_text(""), "");
    }

    #[test]
    fn the_personal_and_shared_pools_become_two_windows() {
        let body: Value = serde_json::from_str(USAGE).expect("json");
        let shared: Value = serde_json::from_str(SHARED).expect("json");
        let windows = parse_usage(&body, Some(&shared), None).expect("windows");
        assert_eq!(windows.len(), 2);
        assert_eq!(windows[0].label.as_deref(), Some("Credits"));
        assert_eq!(windows[0].used_percent, Some(12.0));
        assert_eq!(windows[1].label.as_deref(), Some("Team credits"));
        assert_eq!(windows[1].used_percent, Some(5.0));
    }

    #[test]
    fn a_zero_limit_pool_is_not_drawn_as_a_100_percent_meter() {
        let body: Value = serde_json::from_str(
            r#"{"data":{"totalQuota":{"quotaSummary":{"usedValue":0,"limitValue":0}}}}"#,
        )
        .expect("json");
        let windows = parse_usage(&body, None, None).expect("windows");
        assert!(windows.is_empty());
    }

    #[test]
    fn a_missing_personal_summary_reports_nothing() {
        let body: Value = serde_json::from_str(r#"{"data":{}}"#).expect("json");
        assert!(parse_usage(&body, None, None).is_none());
    }

    #[test]
    fn the_identity_is_site_namespaced_and_hash_only() {
        let body: Value = serde_json::from_str(USAGE).expect("json");
        let (global, aliases) = identity(&body, None, COOKIE, QoderSite::Global);
        let (cn, _) = identity(&body, None, COOKIE, QoderSite::Cn);
        assert_ne!(global, cn, "the same id on two sites is two accounts");
        assert!(global.starts_with("sha256:"));
        assert!(!global.contains("u_1"));
        // The cookie hash is kept as an alias for older rows.
        assert_eq!(aliases.len(), 1);
        assert!(aliases[0].starts_with("sha256:"));
    }

    #[test]
    fn the_probe_reads_all_three_endpoints() {
        let context = harness(vec![
            (200, USAGE.to_owned()),
            (200, SHARED.to_owned()),
            (200, PLAN.to_owned()),
        ]);
        let attempts = QODER.probe_accounts(&context.context());
        let row = &attempts[0].provider;
        assert_eq!(row.status, LimitStatus::Unverified);
        assert_eq!(row.account_label, "Pro");
        assert_eq!(row.region, "global");
        assert_eq!(row.windows.len(), 2);
        assert_eq!(context.transport.recorded_requests().len(), 3);
    }

    #[test]
    fn a_shared_pool_failure_keeps_the_personal_allowance() {
        let context = harness(vec![
            (200, USAGE.to_owned()),
            (403, "{}".to_owned()),
            (200, PLAN.to_owned()),
        ]);
        let attempts = QODER.probe_accounts(&context.context());
        assert_eq!(attempts[0].provider.status, LimitStatus::Unverified);
        assert_eq!(attempts[0].provider.windows.len(), 1);
    }

    #[test]
    fn a_rejected_cookie_is_unauthorized() {
        let context = harness(vec![(401, "{}".to_owned())]);
        let attempts = QODER.probe_accounts(&context.context());
        assert_eq!(attempts[0].provider.status, LimitStatus::Unauthorized);
    }

    #[test]
    fn every_request_is_pinned_to_the_selected_site() {
        let context = harness(vec![
            (200, USAGE.to_owned()),
            (200, SHARED.to_owned()),
            (200, PLAN.to_owned()),
        ]);
        QODER.probe_accounts(&context.context());
        for (_, url) in context.transport.recorded_requests() {
            assert!(
                url.starts_with("https://qoder.com/"),
                "unexpected origin {url}"
            );
        }
    }

    #[test]
    fn a_missing_cookie_makes_no_request() {
        let context = Harness::new(&[], vec![(200, USAGE.to_owned())]);
        let attempts = QODER.probe_accounts(&context.context());
        assert_eq!(attempts[0].provider.status, LimitStatus::NotConfigured);
        assert!(context.transport.recorded_requests().is_empty());
    }

    #[test]
    fn no_row_or_debug_output_carries_the_cookie() {
        let context = harness(vec![
            (200, USAGE.to_owned()),
            (200, SHARED.to_owned()),
            (200, PLAN.to_owned()),
        ]);
        let attempts = QODER.probe_accounts(&context.context());
        assert!(
            !serde_json::to_string(&attempts[0].provider)
                .expect("json")
                .contains("qoderuid")
        );
        assert!(!format!("{:?}", attempts[0]).contains("qoderuid"));
    }

    #[test]
    fn the_lane_and_endpoint_agree() {
        assert_eq!(QODER.endpoint().provider, "qoder");
        assert_eq!(
            QODER.credential_lane().credential_id("qoder"),
            QODER.endpoint().credential_id()
        );
    }
}
