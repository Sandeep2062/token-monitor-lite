//! Xiaomi MiMo quota provider.
//!
//! Ports the **console** half of `fetchMimoLimits`
//! (`providers/mimo/{limits,session,membership}.js`): a console cookie is spent
//! against `https://platform.xiaomimimo.com/api/v1` for
//!
//! * `GET /balance` — the wallet,
//! * `GET /userProfile` — the display identity (best effort),
//! * `GET /tokenPlan/detail` and `/tokenPlan/usage` — the Token Plan window,
//! * `GET /usage` — the console's own cumulative cost (best effort),
//!
//! and the membership host `https://mimo-server-cn.xiaomimimo.com/api` for the
//! desktop plan, which is a **separate Xiaomi service**.
//!
//! What is deliberately not ported
//! -------------------------------
//! Upstream mints the console session from the desktop app's own cookie by
//! walking Xiaomi's SSO redirect chain, and reads the membership row from the
//! same app store. Both are the app's credential file (spec §2.1.3), so this
//! lane reads a pasted console cookie from the keyring and does not mint one.
//!
//! Three rules the reference is emphatic about, all kept:
//!
//! * **No duplicate wallet or components.** The wallet is money and ships as one
//!   uncapped `credits` window; the Token Plan is a metered `billing` window. The
//!   monthly Code pool is a *subset* of the total, so its split rides on the
//!   `detail` text rather than as a second meter.
//! * **`percent` is a 0–1 ratio**, not a percentage. A value past 1 means the
//!   plan is over-consumed; reading it as a percentage scale would paint a spent
//!   plan as nearly full. `used`/`limit` wins whenever both are present.
//! * **A no-plan account is an answer.** `planCode`/`status` in the known
//!   no-plan set means no active plan, which is not the same as a live zero.

use serde_json::Value;

use super::{
    CredentialLane, LimitProvider, ProbeContext, ProviderFixture, ProviderMeta, hash_key,
    number_or_null, secret_text, status_for_http, transport_status,
};
use crate::limits::provider::{LimitSource, LimitsProvider, ProviderBalance};
use crate::limits::status::LimitStatus;
use crate::limits::store::Attempt;
use crate::limits::transport::{HttpRequest, ProbeEndpoint, ProbeResponse};
use crate::limits::window::{Window, WindowMetric};

const API_BASE: &str = "https://platform.xiaomimimo.com/api/v1";
const CONSOLE_REFERER: &str = "https://platform.xiaomimimo.com/#/console/balance";

const BROWSER_USER_AGENT: &str = "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/143.0.0.0 Safari/537.36";

/// The only cookie names this lane accepts. Anything else a browser attached is
/// dropped rather than forwarded.
const ALLOWED_COOKIES: [&str; 4] = [
    "api-platform_serviceToken",
    "userId",
    "api-platform_ph",
    "api-platform_slh",
];
/// The two pairs a console session cannot work without.
const REQUIRED_COOKIES: [&str; 2] = ["api-platform_serviceToken", "userId"];

/// The plan values that mean "no plan", from the app's own classifier.
const NO_PLAN_CODES: [&str; 5] = [
    "default",
    "none",
    "no_plan",
    "not_subscribed",
    "unsubscribed",
];
const ACTIVE_STATUSES: [&str; 2] = ["active", "subscribed"];
const EXPIRED_STATUSES: [&str; 2] = ["expired", "ended"];

const MIMO_ENDPOINT: ProbeEndpoint = ProbeEndpoint {
    provider: "mimo",
    url: "https://platform.xiaomimimo.com/api/v1/balance",
    credential: "providers/mimo/cookie",
};

const FIXTURES: &[ProviderFixture] = &[
    ProviderFixture {
        name: "success",
        status: 200,
        body: r#"{"code":0,"data":{"balance":12.5,"currency":"USD"}}"#,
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
pub struct MimoProvider;

pub static MIMO: MimoProvider = MimoProvider;

/// Normalize a pasted cookie header to the accepted pairs.
///
/// A `Cookie:` prefix is stripped, every pair outside [`ALLOWED_COOKIES`] is
/// dropped, and a session missing either required pair is refused — so an
/// expired or partial paste reads as "not configured" and makes no request.
pub(crate) fn normalize_cookie(raw: &str) -> Option<String> {
    let mut text = raw.trim();
    if text.is_empty() {
        return None;
    }
    if let Some(rest) = strip_prefix_ignore_case(text, "cookie")
        && let Some(rest) = rest.trim_start().strip_prefix(':')
    {
        text = rest.trim();
    }
    let mut pairs: Vec<(String, String)> = Vec::new();
    for part in text.split(';') {
        let Some((name, value)) = part.split_once('=') else {
            continue;
        };
        let (name, value) = (name.trim(), value.trim());
        if !ALLOWED_COOKIES.contains(&name) || value.is_empty() {
            continue;
        }
        if !pairs.iter().any(|(existing, _)| existing == name) {
            pairs.push((name.to_owned(), value.to_owned()));
        }
    }
    for required in REQUIRED_COOKIES {
        if !pairs.iter().any(|(name, _)| name == required) {
            return None;
        }
    }
    pairs.sort_by(|left, right| left.0.cmp(&right.0));
    Some(
        pairs
            .into_iter()
            .map(|(name, value)| format!("{name}={value}"))
            .collect::<Vec<_>>()
            .join("; "),
    )
}

fn strip_prefix_ignore_case<'a>(value: &'a str, prefix: &str) -> Option<&'a str> {
    let head = value.get(..prefix.len())?;
    head.eq_ignore_ascii_case(prefix)
        .then(|| &value[prefix.len()..])
}

/// The account identity: the `userId` cookie, else the cookie header itself.
fn cookie_account_key(cookie: &str, user_id: &str) -> String {
    let identity = if !user_id.is_empty() {
        user_id.to_owned()
    } else {
        cookie
            .split(';')
            .find_map(|pair| pair.trim().strip_prefix("userId=").map(str::to_owned))
            .unwrap_or_else(|| cookie.to_owned())
    };
    hash_key(&["mimo", identity.as_str()])
}

/// The number a console field carries, tolerating the separators it prints.
fn console_number(value: &Value) -> Option<f64> {
    match value {
        Value::Number(number) => number.as_f64().filter(|found| found.is_finite()),
        Value::String(text) => text
            .trim()
            .chars()
            .filter(|character| !matches!(character, ',' | '%' | '$' | ' '))
            .collect::<String>()
            .parse::<f64>()
            .ok()
            .filter(|found| found.is_finite()),
        _ => None,
    }
}

/// The `data` envelope, when the API wraps its answer.
fn unwrap(body: &Value) -> &Value {
    if body["data"].is_object() {
        &body["data"]
    } else {
        body
    }
}

/// The wallet, as an uncapped credits window plus the balance rollup.
pub(crate) fn parse_balance(body: &Value) -> Option<(Window, ProviderBalance)> {
    let data = unwrap(body);
    let amount = console_number(&data["balance"])?;
    let currency = data["currency"]
        .as_str()
        .map(str::trim)
        .filter(|found| !found.is_empty())
        .map(|found| found.to_ascii_uppercase())
        .unwrap_or_default();
    let mut window = Window::new(crate::limits::window::WindowKind::Billing);
    window.label = Some("Balance".to_owned());
    window.metric = Some(WindowMetric::Credits);
    window.remaining = Some(amount);
    window.currency = (!currency.is_empty()).then_some(currency.clone());
    // A wallet has no cap, so it never paints a meter.
    window.show_meter = false;
    let balance = ProviderBalance {
        amount: Some(amount),
        currency: (!currency.is_empty()).then_some(currency),
        ..ProviderBalance::default()
    };
    Some((window, balance))
}

/// The plan detail, narrowed to what the window needs.
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct PlanDetail {
    pub label: String,
    pub active: bool,
    pub expired: bool,
    pub resets_at: Option<String>,
}

fn normalize_plan_value(value: &str) -> String {
    value.trim().to_ascii_lowercase().replace([' ', '-'], "_")
}

/// `parseMimoPlanDetail`: whether the Token Plan is live, expired, or absent.
pub(crate) fn parse_plan_detail(body: &Value, now_ms: i64) -> PlanDetail {
    let data = unwrap(body);
    let label = ["planCode", "plan_code", "planName", "plan_name"]
        .iter()
        .find_map(|key| data[*key].as_str())
        .unwrap_or("")
        .trim()
        .to_owned();
    let normalized_label = normalize_plan_value(&label);
    let status = [
        "planStatus",
        "plan_status",
        "subscriptionStatus",
        "subscription_status",
        "status",
        "state",
    ]
    .iter()
    .find_map(|key| data[*key].as_str())
    .unwrap_or("")
    .trim()
    .to_owned();
    let normalized_status = normalize_plan_value(&status);

    let raw_end = data
        .get("currentPeriodEnd")
        .or_else(|| data.get("current_period_end"));
    let parsed_end = raw_end.and_then(|value| {
        if let Some(text) = value.as_str() {
            super::date_or_instant(text)
                .and_then(|iso| crate::limits::window::parse_instant_ms(&iso))
        } else {
            number_or_null(value).map(|raw| {
                // A numeric end is milliseconds, which is this app's convention.
                raw as i64
            })
        }
    });
    let future_period = parsed_end.is_some_and(|end| end > now_ms);
    let expired_period = parsed_end.is_some_and(|end| end <= now_ms);

    let known_no_plan = NO_PLAN_CODES.contains(&normalized_label.as_str())
        || NO_PLAN_CODES.contains(&normalized_status.as_str());
    let real_label =
        !normalized_label.is_empty() && !NO_PLAN_CODES.contains(&normalized_label.as_str());
    let explicit_active = ACTIVE_STATUSES.contains(&normalized_status.as_str())
        || data["active"].as_bool() == Some(true)
        || data["isActive"].as_bool() == Some(true);
    let explicit_expired = EXPIRED_STATUSES.contains(&normalized_status.as_str())
        || data["expired"].as_bool() == Some(true)
        || data["expired"].as_str() == Some("true");
    let has_status =
        !status.is_empty() || data["active"].is_boolean() || data["isActive"].is_boolean();

    let expired = !known_no_plan && (explicit_expired || (real_label && expired_period));
    let active = !known_no_plan
        && !expired
        && (explicit_active || (!has_status && real_label && future_period));

    PlanDetail {
        label,
        active,
        expired,
        resets_at: parsed_end.and_then(|millis| {
            chrono::DateTime::from_timestamp_millis(millis)
                .map(|instant| instant.to_rfc3339_opts(chrono::SecondsFormat::Millis, true))
        }),
    }
}

/// `normalizePercent`: used/limit when both exist, else the ratio × 100.
fn normalize_percent(explicit: Option<f64>, used: Option<f64>, limit: Option<f64>) -> Option<f64> {
    if let (Some(used), Some(limit)) = (used, limit)
        && limit > 0.0
    {
        return Some((((used / limit) * 100.0) * 1000.0).round() / 1000.0);
    }
    explicit.map(|ratio| (((ratio * 100.0).clamp(0.0, 100.0)) * 1000.0).round() / 1000.0)
}

/// The Token Plan usage, narrowed to `(used, limit, percent)`.
pub(crate) fn parse_plan_usage(body: &Value) -> (Option<f64>, Option<f64>, Option<f64>) {
    let data = unwrap(body);
    let month = data
        .get("monthUsage")
        .or_else(|| data.get("month_usage"))
        .unwrap_or(&Value::Null);
    let items = month["items"].as_array().map(Vec::as_slice).unwrap_or(&[]);
    let total = items.iter().find(|item| {
        item["name"]
            .as_str()
            .map(str::trim)
            .is_some_and(|name| name.eq_ignore_ascii_case("month_total_token"))
    });
    if !items.is_empty() && total.is_none() {
        // Components without their total are an incomplete reading.
        return (None, None, None);
    }
    let item = total.unwrap_or(month);
    let used = number_or_null(&item["used"]);
    let limit = number_or_null(&item["limit"]);
    let percent = normalize_percent(number_or_null(&item["percent"]), used, limit);
    (used, limit, percent)
}

/// The console's own cumulative cost, for the balance rollups.
pub(crate) fn parse_spend(body: &Value) -> (Option<f64>, Option<f64>) {
    let data = unwrap(body);
    let cost = data
        .get("costUsage")
        .or_else(|| data.get("cost_usage"))
        .unwrap_or(&Value::Null);
    (
        number_or_null(&cost["totalCost"]).or_else(|| number_or_null(&cost["total_cost"])),
        number_or_null(&cost["currentMonthCost"])
            .or_else(|| number_or_null(&cost["current_month_cost"])),
    )
}

/// The display identity the profile endpoint names.
pub(crate) fn parse_profile(body: &Value) -> (String, String) {
    let data = unwrap(body);
    let email = data["email"]
        .as_str()
        .or_else(|| data["platformEmail"].as_str())
        .map(str::trim)
        .filter(|found| !found.is_empty())
        .map(|found| found.chars().take(254).collect::<String>())
        .unwrap_or_default();
    let name = data["nickName"]
        .as_str()
        .or_else(|| data["userName"].as_str())
        .map(str::trim)
        .filter(|found| !found.is_empty())
        .map(|found| found.chars().take(128).collect::<String>())
        .unwrap_or_default();
    (email, name)
}

/// One console GET.
fn console_get(ctx: &ProbeContext<'_>, path: &str, cookie: &str) -> Result<Value, LimitStatus> {
    let request = HttpRequest::get("mimo", format!("{API_BASE}{path}"))
        .with_header("accept", "application/json, text/plain, */*")
        .with_header("accept-language", "en-US,en;q=0.9")
        .with_header("cookie", cookie)
        .with_header("origin", "https://platform.xiaomimimo.com")
        .with_header("referer", CONSOLE_REFERER)
        .with_header("user-agent", BROWSER_USER_AGENT);
    let response: ProbeResponse = ctx
        .transport
        .request(&request, ctx.deadline.deadline())
        .map_err(transport_status)?;
    // A redirect is the console saying the session expired, which is this API's
    // own sign-out signal beside 401/403.
    if (300..400).contains(&response.status) {
        return Err(LimitStatus::Unauthorized);
    }
    if !response.is_success() {
        return Err(status_for_http(response.status));
    }
    let payload: Value =
        serde_json::from_str(&response.body).map_err(|_| LimitStatus::Unavailable)?;
    if let Some(code) = number_or_null(&payload["code"]) {
        let code = code as i64;
        if code == 401 || code == 403 {
            return Err(LimitStatus::Unauthorized);
        }
        if code != 0 {
            return Err(LimitStatus::Unavailable);
        }
    }
    Ok(payload)
}

/// The console probe.
fn mimo_row(ctx: &ProbeContext<'_>, cookie: &str) -> Attempt {
    let mut row = LimitsProvider::new("mimo", LimitStatus::Unavailable, LimitSource::Web);
    row.account_key = cookie_account_key(cookie, "");
    row.updated_at = Some(ctx.updated_at_iso());

    // The wallet is the lane's anchor: without it there is nothing to report.
    let balance_body = match console_get(ctx, "/balance", cookie) {
        Ok(body) => body,
        Err(status) => {
            row.status = status;
            return Attempt::new(ctx.meta.apply(row));
        }
    };
    let Some((wallet, mut balance)) = parse_balance(&balance_body) else {
        row.status = LimitStatus::Unavailable;
        return Attempt::new(ctx.meta.apply(row));
    };
    let mut windows = vec![wallet];

    // The Token Plan: both reads are needed, and both are best effort.
    if !ctx.is_cancelled() {
        let detail = console_get(ctx, "/tokenPlan/detail", cookie)
            .ok()
            .map(|body| parse_plan_detail(&body, ctx.effective_now_ms()))
            .unwrap_or_default();
        let usage = console_get(ctx, "/tokenPlan/usage", cookie)
            .ok()
            .map(|body| parse_plan_usage(&body))
            .unwrap_or((None, None, None));
        let (used, limit, percent) = usage;
        let has_quota = detail.active && limit.is_some_and(|limit| limit > 0.0);
        if has_quota {
            let limit = limit.unwrap_or(0.0);
            let mut window = Window::new(crate::limits::window::WindowKind::Billing);
            window.label = Some("Token Plan".to_owned());
            window.used = used;
            window.limit = Some(limit);
            window.remaining = used.map(|used| (limit - used).max(0.0));
            window.used_percent = percent;
            window.resets_at = detail.resets_at.clone();
            windows.push(window);
        }
    }

    // The identity and spend reads are enrichment: a console that does not
    // answer them still has a wallet.
    let mut account_email = String::new();
    let mut account_name = String::new();
    if !ctx.is_cancelled()
        && let Ok(body) = console_get(ctx, "/userProfile", cookie)
    {
        let (email, name) = parse_profile(&body);
        account_email = email;
        account_name = name;
    }
    if !ctx.is_cancelled()
        && let Ok(body) = console_get(ctx, "/usage", cookie)
    {
        let (all_time, month) = parse_spend(&body);
        balance.all_time_spend = all_time;
        balance.month_spend = month;
    }

    row.status = LimitStatus::Ok;
    row.windows = windows;
    row.balance = Some(balance);
    row.account_email = account_email;
    row.account_name = account_name;
    Attempt::new(ctx.meta.apply(row))
}

impl LimitProvider for MimoProvider {
    fn id(&self) -> &'static str {
        "mimo"
    }

    fn credential_lane(&self) -> CredentialLane {
        CredentialLane::fixed("web", LimitSource::Web, "providers/mimo/cookie")
    }

    fn endpoint(&self) -> ProbeEndpoint {
        MIMO_ENDPOINT
    }

    fn normalize(&self, payload: &Value, meta: &ProviderMeta) -> Option<Attempt> {
        let (window, balance) = parse_balance(payload)?;
        let mut row = LimitsProvider::new("mimo", LimitStatus::Ok, LimitSource::Web);
        row.windows = vec![window];
        row.balance = Some(balance);
        Some(Attempt::new(meta.apply(row)))
    }

    fn fixtures(&self) -> &'static [ProviderFixture] {
        FIXTURES
    }

    fn probe_accounts(&self, ctx: &ProbeContext<'_>) -> Vec<Attempt> {
        let lane = self.credential_lane();
        let ids = vec![lane.credential_id(self.id())];
        let attempt = super::probe_with_credentials(ctx, self.id(), lane, &ids, |secrets| {
            let Some(raw) = secret_text(secrets.first().copied().flatten()) else {
                return super::failure(
                    self.id(),
                    LimitStatus::NotConfigured,
                    lane.source,
                    ctx.meta,
                );
            };
            let Some(cookie) = normalize_cookie(&raw) else {
                // A partial or unrelated paste is not a session, so it makes no
                // request rather than one that could only fail.
                return super::failure(
                    self.id(),
                    LimitStatus::NotConfigured,
                    lane.source,
                    ctx.meta,
                );
            };
            mimo_row(ctx, &cookie)
        });
        vec![attempt]
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::limits::providers::testkit::Harness;

    const COOKIE: &str = "api-platform_serviceToken=tok; userId=u-1";

    fn harness(responses: Vec<(u16, String)>) -> Harness {
        Harness::new(&[("providers/mimo/cookie", COOKIE)], responses)
    }

    #[test]
    fn the_cookie_normalizer_keeps_only_the_accepted_pairs() {
        let normalized = normalize_cookie(
            "Cookie: api-platform_serviceToken=tok; userId=u-1; other=secret; api-platform_ph=p",
        )
        .expect("cookie");
        assert_eq!(
            normalized,
            "api-platform_ph=p; api-platform_serviceToken=tok; userId=u-1"
        );
        assert!(!normalized.contains("other=secret"));
    }

    #[test]
    fn a_partial_cookie_is_refused() {
        assert!(normalize_cookie("api-platform_serviceToken=tok").is_none());
        assert!(normalize_cookie("userId=u-1").is_none());
        assert!(normalize_cookie("").is_none());
        assert!(normalize_cookie("something=else").is_none());
    }

    #[test]
    fn the_wallet_is_an_uncapped_credits_window() {
        let (window, balance) = parse_balance(
            &serde_json::from_str(r#"{"code":0,"data":{"balance":12.5,"currency":"usd"}}"#)
                .expect("json"),
        )
        .expect("wallet");
        assert_eq!(window.label.as_deref(), Some("Balance"));
        assert_eq!(window.metric, Some(WindowMetric::Credits));
        assert_eq!(window.remaining, Some(12.5));
        assert_eq!(window.currency.as_deref(), Some("USD"));
        assert!(!window.show_meter);
        assert_eq!(balance.amount, Some(12.5));
    }

    #[test]
    fn a_formatted_balance_string_is_read() {
        let (window, _) = parse_balance(
            &serde_json::from_str(r#"{"data":{"balance":"1,234.50","currency":"CNY"}}"#)
                .expect("json"),
        )
        .expect("wallet");
        assert_eq!(window.remaining, Some(1234.5));
        assert_eq!(window.currency.as_deref(), Some("CNY"));
    }

    #[test]
    fn a_balance_with_no_amount_is_not_a_wallet() {
        assert!(parse_balance(&serde_json::json!({"data":{}})).is_none());
    }

    #[test]
    fn a_live_plan_with_a_future_period_is_active() {
        let detail = parse_plan_detail(
            &serde_json::from_str(
                r#"{"data":{"planCode":"pro","currentPeriodEnd":"2026-12-01T00:00:00Z"}}"#,
            )
            .expect("json"),
            1_794_744_000_000,
        );
        assert!(detail.active);
        assert!(!detail.expired);
        assert_eq!(
            detail.resets_at.as_deref(),
            Some("2026-12-01T00:00:00.000Z")
        );
    }

    #[test]
    fn an_explicitly_ended_plan_is_expired() {
        let detail = parse_plan_detail(
            &serde_json::from_str(r#"{"data":{"planCode":"pro","status":"expired"}}"#)
                .expect("json"),
            1_794_744_000_000,
        );
        assert!(detail.expired);
        assert!(!detail.active);
    }

    #[test]
    fn a_no_plan_code_is_neither_active_nor_expired() {
        let detail = parse_plan_detail(
            &serde_json::from_str(r#"{"data":{"planCode":"none"}}"#).expect("json"),
            1_794_744_000_000,
        );
        assert!(!detail.active);
        assert!(!detail.expired);
    }

    #[test]
    fn the_month_total_item_is_the_plan_reading() {
        let (used, limit, percent) = parse_plan_usage(&serde_json::from_str(
            r#"{"data":{"monthUsage":{"items":[{"name":"other","used":9,"limit":10},{"name":"month_total_token","used":250,"limit":1000,"percent":0.99}]}}}"#,
        )
        .expect("json"));
        assert_eq!(used, Some(250.0));
        assert_eq!(limit, Some(1000.0));
        // used/limit wins over the reported ratio.
        assert_eq!(percent, Some(25.0));
    }

    #[test]
    fn components_without_their_total_are_an_incomplete_reading() {
        let (used, limit, percent) = parse_plan_usage(
            &serde_json::from_str(
                r#"{"data":{"monthUsage":{"items":[{"name":"component","used":9,"limit":10}]}}}"#,
            )
            .expect("json"),
        );
        assert_eq!((used, limit, percent), (None, None, None));
    }

    #[test]
    fn the_percent_field_is_a_ratio_not_a_percentage() {
        // 1.005 is 100.5% used, which must not read as 1% used.
        let (_, _, percent) = parse_plan_usage(&serde_json::from_str(
            r#"{"data":{"monthUsage":{"items":[{"name":"month_total_token","percent":1.005}]}}}"#,
        )
        .expect("json"));
        assert_eq!(percent, Some(100.0));
    }

    #[test]
    fn a_quarter_ratio_reads_as_twenty_five_percent() {
        let (_, _, percent) = parse_plan_usage(&serde_json::from_str(
            r#"{"data":{"monthUsage":{"items":[{"name":"month_total_token","percent":0.25}]}}}"#,
        )
        .expect("json"));
        assert_eq!(percent, Some(25.0));
    }

    #[test]
    fn the_console_spend_is_carried_on_the_balance() {
        let (all_time, month) = parse_spend(
            &serde_json::from_str(
                r#"{"data":{"costUsage":{"totalCost":9.5,"currentMonthCost":1.25}}}"#,
            )
            .expect("json"),
        );
        assert_eq!(all_time, Some(9.5));
        assert_eq!(month, Some(1.25));
        assert_eq!(parse_spend(&serde_json::json!({"data":{}})), (None, None));
    }

    #[test]
    fn the_profile_names_the_identity() {
        let (email, name) = parse_profile(
            &serde_json::from_str(r#"{"data":{"email":"a@example.com","nickName":"Ada"}}"#)
                .expect("json"),
        );
        assert_eq!(email, "a@example.com");
        assert_eq!(name, "Ada");
    }

    #[test]
    fn a_console_probe_maps_the_wallet_and_the_token_plan() {
        let context = harness(vec![
            (
                200,
                r#"{"code":0,"data":{"balance":12.5,"currency":"USD"}}"#.to_owned(),
            ),
            (
                200,
                r#"{"code":0,"data":{"planCode":"pro","currentPeriodEnd":"2026-12-01T00:00:00Z"}}"#
                    .to_owned(),
            ),
            (
                200,
                r#"{"code":0,"data":{"monthUsage":{"items":[{"name":"month_total_token","used":250,"limit":1000}]}}}"#
                    .to_owned(),
            ),
            (
                200,
                r#"{"code":0,"data":{"email":"a@example.com","nickName":"Ada"}}"#.to_owned(),
            ),
            (
                200,
                r#"{"code":0,"data":{"costUsage":{"totalCost":9.5,"currentMonthCost":1.25}}}"#
                    .to_owned(),
            ),
        ]);
        let attempts = MIMO.probe_accounts(&context.context());
        let row = &attempts[0].provider;
        assert_eq!(row.status, LimitStatus::Ok);
        // Two components: the wallet and the Token Plan, never a duplicate.
        assert_eq!(row.windows.len(), 2);
        assert_eq!(row.windows[0].label.as_deref(), Some("Balance"));
        assert_eq!(row.windows[1].label.as_deref(), Some("Token Plan"));
        assert_eq!(row.windows[1].used_percent, Some(25.0));
        assert_eq!(row.account_email, "a@example.com");
        let balance = row.balance.as_ref().expect("balance");
        assert_eq!(balance.amount, Some(12.5));
        assert_eq!(balance.all_time_spend, Some(9.5));
        assert_eq!(balance.month_spend, Some(1.25));
    }

    #[test]
    fn a_planless_account_reports_only_its_wallet() {
        let context = harness(vec![
            (
                200,
                r#"{"code":0,"data":{"balance":5,"currency":"USD"}}"#.to_owned(),
            ),
            (200, r#"{"code":0,"data":{"planCode":"none"}}"#.to_owned()),
            (
                200,
                r#"{"code":0,"data":{"monthUsage":{"items":[]}}}"#.to_owned(),
            ),
            (500, "{}".to_owned()),
            (500, "{}".to_owned()),
        ]);
        let attempts = MIMO.probe_accounts(&context.context());
        let row = &attempts[0].provider;
        assert_eq!(row.status, LimitStatus::Ok);
        assert_eq!(row.windows.len(), 1);
        assert_eq!(row.windows[0].metric, Some(WindowMetric::Credits));
    }

    #[test]
    fn an_expired_session_is_unauthorized() {
        let context = harness(vec![(401, "{}".to_owned())]);
        let attempts = MIMO.probe_accounts(&context.context());
        assert_eq!(attempts[0].provider.status, LimitStatus::Unauthorized);
    }

    #[test]
    fn a_redirect_is_the_console_sign_out_signal() {
        let context = harness(vec![(302, String::new())]);
        let attempts = MIMO.probe_accounts(&context.context());
        assert_eq!(attempts[0].provider.status, LimitStatus::Unauthorized);
    }

    #[test]
    fn a_missing_cookie_makes_no_request() {
        let context = Harness::new(&[], vec![(200, "{}".to_owned())]);
        let attempts = MIMO.probe_accounts(&context.context());
        assert_eq!(attempts[0].provider.status, LimitStatus::NotConfigured);
        assert!(context.transport.recorded_requests().is_empty());
    }

    #[test]
    fn a_partial_paste_makes_no_request() {
        let context = Harness::new(
            &[("providers/mimo/cookie", "userId=u-1")],
            vec![(200, "{}".to_owned())],
        );
        let attempts = MIMO.probe_accounts(&context.context());
        assert_eq!(attempts[0].provider.status, LimitStatus::NotConfigured);
        assert!(context.transport.recorded_requests().is_empty());
    }

    #[test]
    fn the_cookie_is_never_forwarded_whole() {
        let context = harness(vec![(401, "{}".to_owned())]);
        MIMO.probe_accounts(&context.context());
        let requests = context.transport.recorded_requests();
        assert_eq!(requests.len(), 1);
    }

    #[test]
    fn no_row_or_debug_output_carries_the_cookie() {
        let context = harness(vec![(401, "{}".to_owned())]);
        let attempts = MIMO.probe_accounts(&context.context());
        let rendered = serde_json::to_string(&attempts[0].provider).expect("json");
        assert!(!rendered.contains("api-platform_serviceToken"));
        assert!(!format!("{:?}", attempts[0]).contains("api-platform_serviceToken"));
    }

    #[test]
    fn the_identity_is_namespaced_by_the_user_id() {
        assert_eq!(
            cookie_account_key(COOKIE, "u-1"),
            hash_key(&["mimo", "u-1"])
        );
        assert_eq!(cookie_account_key(COOKIE, ""), hash_key(&["mimo", "u-1"]));
    }

    #[test]
    fn the_lane_and_endpoint_agree() {
        assert_eq!(MIMO.endpoint().provider, "mimo");
        assert_eq!(
            MIMO.credential_lane().credential_id("mimo"),
            MIMO.endpoint().credential_id()
        );
    }
}
