//! WorkBuddy quota provider.
//!
//! Ports `fetchWorkbuddyLimits` (`providers/workbuddy/limits.js`): the personal
//! billing meter at `https://copilot.tencent.com/v2/billing/meter/get-user-resource`
//! or the enterprise meter at `/v2/billing/meter/get-enterprise-user-usage`,
//! chosen by whether an enterprise id is configured. The `www.workbuddy.ai`
//! origin is the international realm's host.
//!
//! **An encryption failure is not a sign-out**
//! -------------------------------------------
//! The reference reads WorkBuddy's app session from the desktop app, and the app
//! can seal that credential with a key Token Monitor does not hold. When that
//! happens the reference reports the row `notConfigured` with an
//! `appSessionEncrypted` action — deliberately *not* `unauthorized* — because
//! signing in again cannot fix a credential the app itself encrypted, and
//! telling the user to sign in would send them to a page that changes nothing.
//!
//! This lane has no app-session lane (the desktop store is the app's own file,
//! spec §2.1.3), so the outcome it must never produce is a false sign-out. A
//! missing token is `notConfigured`; only a genuine 401/403 from the billing API
//! is `unauthorized`.
//!
//! Identity
//! --------
//! `enterprise:<id>:<user>` then `user:<id>` then `account:<id>` then the token.
//! The realm prefixes an international identity so a CN and an AI account with
//! the same numeric id stay apart. A realm that contradicts the configured
//! domain is refused before dispatch, and no domain ever selects a billing host.
//!
//! Windows
//! -------
//! One `billing` `credits` window labelled "Credits". A personal account sums
//! only the packages that are currently spendable (`Status == 0`); a package
//! that cannot be read makes the aggregate unusable rather than partially true.
//! An enterprise account with `limitNum: -1` is unlimited: no meter, and
//! `detail = "unlimited"`.

use serde_json::Value;

use super::{
    CredentialLane, LimitProvider, ProbeContext, ProviderFixture, ProviderMeta, hash_key,
    number_or_null, status_for_http, transport_status,
};
use crate::limits::provider::{LimitSource, LimitsProvider, ProviderBalance};
use crate::limits::status::LimitStatus;
use crate::limits::store::Attempt;
use crate::limits::transport::{HttpRequest, ProbeEndpoint, ProbeResponse};
use crate::limits::window::{Window, WindowMetric};

const CN_ENDPOINT: &str = "https://copilot.tencent.com";
const AI_ENDPOINT: &str = "https://www.workbuddy.ai";
const PERSONAL_PATH: &str = "/v2/billing/meter/get-user-resource";
const ENTERPRISE_PATH: &str = "/v2/billing/meter/get-enterprise-user-usage";
const PRODUCT_CODE: &str = "p_tcaca";

/// The personal meter is asked for the next ~101 years of package expiries.
const PERSONAL_RANGE_MS: i64 = 101 * 365 * 24 * 60 * 60 * 1000;

const WORKBUDDY_ENDPOINT: ProbeEndpoint = ProbeEndpoint {
    provider: "workbuddy",
    url: "https://copilot.tencent.com/v2/billing/meter/get-user-resource",
    credential: "providers/workbuddy/accessToken",
};

const FIXTURES: &[ProviderFixture] = &[
    ProviderFixture {
        name: "success",
        status: 200,
        body: r#"{"code":0,"data":{"Accounts":[{"AccountId":"acct-1","Status":0,"CycleCapacitySizePrecise":1000,"CycleCapacityRemainPrecise":750,"CycleCapacityUsedPrecise":250}]}}"#,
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
pub struct WorkbuddyProvider;

pub static WORKBUDDY: WorkbuddyProvider = WorkbuddyProvider;

/// The realm a credential belongs to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Realm {
    Cn,
    Ai,
}

impl Realm {
    fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "" | "cn" => Some(Self::Cn),
            "ai" => Some(Self::Ai),
            _ => None,
        }
    }

    fn prefix(self) -> &'static str {
        match self {
            Self::Cn => "",
            Self::Ai => "ai:",
        }
    }

    fn endpoint(self) -> &'static str {
        match self {
            Self::Cn => CN_ENDPOINT,
            Self::Ai => AI_ENDPOINT,
        }
    }
}

/// A domain that contradicts its realm is refused before dispatch.
fn domain_matches_realm(domain: &str, realm: Realm) -> bool {
    let value = domain.trim().to_ascii_lowercase();
    if value.is_empty() {
        return true;
    }
    let ai = value == "www.workbuddy.ai" || value == "workbuddy.ai";
    let international = ai
        || value.ends_with(".workbuddy.ai")
        || value == "codebuddy.ai"
        || value.ends_with(".codebuddy.ai");
    match realm {
        Realm::Ai => ai,
        Realm::Cn => !international,
    }
}

/// The account identity, most specific first.
fn account_key(token: &str, user_id: &str, enterprise_id: &str, realm: Realm) -> String {
    let prefix = realm.prefix();
    if !enterprise_id.is_empty() && !user_id.is_empty() {
        return hash_key(&[
            "workbuddy",
            format!("{prefix}enterprise:{enterprise_id}:{user_id}").as_str(),
        ]);
    }
    if !user_id.is_empty() {
        return hash_key(&["workbuddy", format!("{prefix}user:{user_id}").as_str()]);
    }
    hash_key(&[
        "workbuddy",
        if token.is_empty() {
            format!("{prefix}local-app")
        } else {
            format!("{prefix}token:{token}")
        }
        .as_str(),
    ])
}

/// The first of several spellings present and not empty.
fn pick<'a>(source: &'a Value, keys: &[&str]) -> Option<&'a Value> {
    keys.iter()
        .map(|key| &source[*key])
        .find(|value| !value.is_null() && !value.as_str().is_some_and(|text| text.is_empty()))
}

/// One package's totals.
struct Package {
    total: f64,
    remaining: f64,
    used: f64,
}

/// The personal meter's spendable aggregate.
///
/// Only `Status == 0` packages are spendable; the official client asks for
/// `Status: [0, 3]` for its wider UI, but the historical rows are not part of
/// the current balance. A package that must count and cannot be read makes the
/// whole aggregate unusable — an omitted active package would make a
/// plausible-looking balance wrong.
pub(crate) fn parse_personal(body: &Value) -> Result<Vec<Window>, ()> {
    let accounts = [
        &body["data"]["Accounts"],
        &body["data"]["data"]["Accounts"],
        &body["Accounts"],
        &body["data"]["Response"]["Data"]["Accounts"],
        &body["Response"]["Data"]["Accounts"],
    ]
    .into_iter()
    .find_map(Value::as_array)
    .ok_or(())?;

    let mut used = 0.0;
    let mut limit = 0.0;
    let mut remaining = 0.0;
    let mut valid = 0_usize;
    let mut candidates = 0_usize;

    for resource in accounts {
        if !resource.is_object() {
            candidates += 1;
            continue;
        }
        if let Some(status) =
            number_or_null(pick(resource, &["Status", "status"]).unwrap_or(&Value::Null))
            && status != 0.0
        {
            continue;
        }
        candidates += 1;
        let total = number_or_null(
            pick(
                resource,
                &["CycleCapacitySizePrecise", "cycleCapacitySizePrecise"],
            )
            .unwrap_or(&Value::Null),
        );
        let left = number_or_null(
            pick(
                resource,
                &["CycleCapacityRemainPrecise", "cycleCapacityRemainPrecise"],
            )
            .unwrap_or(&Value::Null),
        );
        let (Some(total), Some(left)) = (total, left) else {
            continue;
        };
        if total < 0.0 || left < 0.0 {
            continue;
        }
        let safe_remaining = left.min(total);
        let reported = number_or_null(
            pick(
                resource,
                &["CycleCapacityUsedPrecise", "cycleCapacityUsedPrecise"],
            )
            .unwrap_or(&Value::Null),
        );
        let safe_used = match reported {
            Some(used) => used.clamp(0.0, total),
            None => (total - safe_remaining).max(0.0),
        };
        let package = Package {
            total,
            remaining: safe_remaining,
            used: safe_used,
        };
        limit += package.total;
        remaining += package.remaining;
        used += package.used;
        valid += 1;
    }

    if candidates > valid {
        return Err(());
    }
    if valid == 0 {
        return Ok(Vec::new());
    }
    let used_percent = (limit > 0.0).then(|| ((used / limit) * 100.0 * 1000.0).round() / 1000.0);
    let mut window = Window::new(crate::limits::window::WindowKind::Billing);
    window.label = Some("Credits".to_owned());
    window.metric = Some(WindowMetric::Credits);
    window.currency = Some("CREDITS".to_owned());
    window.used = Some(used);
    window.limit = Some(limit);
    window.remaining = Some(remaining);
    window.used_percent = used_percent;
    // Each package expires on its own, so the aggregate has no single reset.
    window.resets_at = None;
    window.show_meter = used_percent.is_some();
    Ok(vec![window])
}

/// `unwrapEnterpriseUsage`: whichever envelope carries the object.
fn unwrap_enterprise(body: &Value) -> Option<&Value> {
    [&body["data"]["data"], &body["data"], &body["Data"], body]
        .into_iter()
        .find(|value| value.is_object())
}

/// The enterprise meter: one credits window, or an unlimited one.
pub(crate) fn parse_enterprise(body: &Value) -> Result<Vec<Window>, ()> {
    let usage = unwrap_enterprise(body).ok_or(())?;
    let limit =
        number_or_null(pick(usage, &["limitNum", "limit_num"]).unwrap_or(&Value::Null)).ok_or(())?;
    if limit < 0.0 && limit != -1.0 {
        return Err(());
    }
    let used = number_or_null(pick(usage, &["credit", "used", "usedNum"]).unwrap_or(&Value::Null))
        .ok_or(())?;
    if used < 0.0 {
        return Err(());
    }
    let resets_at = pick(usage, &["cycleResetTime", "cycle_reset_time"])
        .and_then(Value::as_str)
        .and_then(workbuddy_instant);

    let mut window = Window::new(crate::limits::window::WindowKind::Billing);
    window.label = Some("Credits".to_owned());
    window.metric = Some(WindowMetric::Credits);
    window.currency = Some("CREDITS".to_owned());
    window.used = Some(used);
    window.resets_at = resets_at;
    if limit == -1.0 {
        window.detail = Some("unlimited".to_owned());
        window.show_meter = false;
    } else {
        let safe_limit = limit.max(0.0);
        window.limit = Some(safe_limit);
        window.remaining = Some((safe_limit - used).max(0.0));
        window.used_percent =
            (safe_limit > 0.0).then(|| ((used / safe_limit) * 100.0 * 1000.0).round() / 1000.0);
        window.show_meter = safe_limit > 0.0;
    }
    Ok(vec![window])
}

/// A WorkBuddy instant: an epoch-millisecond number, a numeric string, or a
/// date. Its numeric timestamps are milliseconds, unlike the seconds a few
/// other providers use.
fn workbuddy_instant(value: &str) -> Option<String> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return None;
    }
    if trimmed.chars().all(|character| character.is_ascii_digit()) {
        let millis = trimmed.parse::<i64>().ok()?;
        return chrono::DateTime::from_timestamp_millis(millis)
            .map(|instant| instant.to_rfc3339_opts(chrono::SecondsFormat::Millis, true));
    }
    super::date_or_instant(trimmed)
}

/// The `PageEndTimeRangeBegin`/`End` strings: local `YYYY-MM-DD HH:MM:SS`.
fn request_time(now_ms: i64) -> String {
    use chrono::{Datelike as _, Timelike as _};
    let now = chrono::DateTime::from_timestamp_millis(now_ms)
        .unwrap_or_else(|| chrono::DateTime::from_timestamp_millis(0).expect("epoch"));
    format!(
        "{:04}-{:02}-{:02} {:02}:{:02}:{:02}",
        now.year(),
        now.month(),
        now.day(),
        now.hour(),
        now.minute(),
        now.second()
    )
}

/// The configured settings a probe reads from the credential map.
///
/// The token, user id, enterprise id, realm and domain all live in the keyring
/// beside each other, so one read gets the whole credential document.
struct Settings {
    token: String,
    user_id: String,
    enterprise_id: String,
    realm: Realm,
    domain: String,
}

/// Read one optional setting from the credential map.
fn setting(secrets: &[Option<&[u8]>], index: usize) -> String {
    secrets
        .get(index)
        .copied()
        .flatten()
        .and_then(|bytes| std::str::from_utf8(bytes).ok())
        .map(str::trim)
        .unwrap_or("")
        .to_owned()
}

/// One billing POST.
fn billing(
    ctx: &ProbeContext<'_>,
    url: &str,
    settings: &Settings,
    body: String,
) -> Result<Value, LimitStatus> {
    let mut request = HttpRequest::post("workbuddy", url, body)
        .with_header("accept", "application/json")
        .with_header("content-type", "application/json");
    if !settings.token.is_empty() {
        request = request.with_header("authorization", format!("Bearer {}", settings.token));
    }
    if !settings.user_id.is_empty() {
        request = request.with_header("x-user-id", settings.user_id.clone());
    }
    if !settings.enterprise_id.is_empty() {
        request = request
            .with_header("x-enterprise-id", settings.enterprise_id.clone())
            .with_header("x-tenant-id", settings.enterprise_id.clone());
    }
    if !settings.domain.is_empty() {
        request = request.with_header("x-domain", settings.domain.clone());
    }
    let response: ProbeResponse = ctx
        .transport
        .request(&request, ctx.deadline.deadline())
        .map_err(transport_status)?;
    if !response.is_success() {
        return Err(status_for_http(response.status));
    }
    let payload: Value =
        serde_json::from_str(&response.body).map_err(|_| LimitStatus::Unavailable)?;
    // A business code inside a 200 is this API's own refusal.
    if let Some(code) = number_or_null(&payload["code"])
        && code != 0.0
        && code != 200.0
    {
        return Err(match code as i64 {
            401 | 403 => LimitStatus::Unauthorized,
            429 => LimitStatus::SourceRateLimited,
            500..=599 | 408 => LimitStatus::Unavailable,
            _ => LimitStatus::Error,
        });
    }
    Ok(payload)
}

/// The probe with one credential document.
fn workbuddy_row(ctx: &ProbeContext<'_>, settings: Settings) -> Attempt {
    let key = account_key(
        &settings.token,
        &settings.user_id,
        &settings.enterprise_id,
        settings.realm,
    );
    let mut row = LimitsProvider::new("workbuddy", LimitStatus::Unavailable, LimitSource::Api);
    row.account_key = key;
    row.updated_at = Some(ctx.updated_at_iso());
    row.account_label = if settings.enterprise_id.is_empty() {
        "Personal".to_owned()
    } else {
        "Enterprise".to_owned()
    };

    // A missing token is `notConfigured`, never `unauthorized`: nothing was
    // rejected, and the app-owned-session case upstream (which this lane does
    // not read) is exactly the one where a sign-out would be the wrong answer.
    if settings.token.is_empty() {
        row.status = LimitStatus::NotConfigured;
        return Attempt::new(ctx.meta.apply(row));
    }
    if settings.realm == Realm::Cn && !domain_matches_realm(&settings.domain, settings.realm)
        || settings.realm == Realm::Ai && !domain_matches_realm(&settings.domain, settings.realm)
    {
        // A credential whose domain names the other realm is refused before
        // dispatch, which is the reference's own guard.
        row.status = LimitStatus::Unavailable;
        return Attempt::new(ctx.meta.apply(row));
    }

    let endpoint = settings.realm.endpoint();
    let url = format!(
        "{endpoint}{}",
        if settings.enterprise_id.is_empty() {
            PERSONAL_PATH
        } else {
            ENTERPRISE_PATH
        }
    );
    let now_ms = ctx.effective_now_ms();
    let body = if settings.enterprise_id.is_empty() {
        serde_json::json!({
            "PageNumber": 1,
            "PageSize": 100,
            "ProductCode": PRODUCT_CODE,
            "Status": [0, 3],
            "PackageEndTimeRangeBegin": request_time(now_ms),
            "PackageEndTimeRangeEnd": request_time(now_ms + PERSONAL_RANGE_MS),
        })
        .to_string()
    } else {
        "{}".to_owned()
    };

    let payload = match billing(ctx, &url, &settings, body) {
        Ok(payload) => payload,
        Err(status) => {
            row.status = status;
            return Attempt::new(ctx.meta.apply(row));
        }
    };
    let parsed = if settings.enterprise_id.is_empty() {
        parse_personal(&payload)
    } else {
        parse_enterprise(&payload)
    };
    match parsed {
        Ok(windows) => {
            if windows.is_empty() {
                row.status = LimitStatus::Unavailable;
            } else {
                row.status = LimitStatus::Ok;
                if let Some(window) = windows.first() {
                    row.balance = window.remaining.map(|remaining| ProviderBalance {
                        amount: Some(remaining),
                        currency: Some("CREDITS".to_owned()),
                        ..ProviderBalance::default()
                    });
                }
                row.windows = windows;
            }
        }
        // A shape that cannot be read is not a sign-out.
        Err(()) => row.status = LimitStatus::Unavailable,
    }
    Attempt::new(ctx.meta.apply(row))
}

impl LimitProvider for WorkbuddyProvider {
    fn id(&self) -> &'static str {
        "workbuddy"
    }

    fn credential_lane(&self) -> CredentialLane {
        CredentialLane::fixed("api", LimitSource::Api, "providers/workbuddy/accessToken")
    }

    fn endpoint(&self) -> ProbeEndpoint {
        WORKBUDDY_ENDPOINT
    }

    fn credential_ids(&self) -> Vec<String> {
        vec![
            self.credential_lane().credential_id(self.id()),
            crate::credentials::stable_credential_id("providers/workbuddy/userId"),
            crate::credentials::stable_credential_id("providers/workbuddy/enterpriseId"),
            crate::credentials::stable_credential_id("providers/workbuddy/realm"),
            crate::credentials::stable_credential_id("providers/workbuddy/domain"),
        ]
    }

    fn normalize(&self, payload: &Value, meta: &ProviderMeta) -> Option<Attempt> {
        let windows = if payload.get("Accounts").is_some()
            || payload.get("data").is_some()
            || payload.get("Response").is_some()
        {
            parse_personal(payload).ok()?
        } else {
            parse_enterprise(payload).ok()?
        };
        if windows.is_empty() {
            return None;
        }
        let mut row = LimitsProvider::new("workbuddy", LimitStatus::Ok, LimitSource::Api);
        row.windows = windows;
        Some(Attempt::new(meta.apply(row)))
    }

    fn fixtures(&self) -> &'static [ProviderFixture] {
        FIXTURES
    }

    fn probe_accounts(&self, ctx: &ProbeContext<'_>) -> Vec<Attempt> {
        let lane = self.credential_lane();
        let ids = self.credential_ids();
        if ctx.is_cancelled() {
            return vec![super::failure(
                self.id(),
                LimitStatus::Unavailable,
                lane.source,
                ctx.meta,
            )];
        }
        let mut attempt: Option<Attempt> = None;
        let read = ctx
            .credentials
            .with_secrets(&ids, &mut |secrets: &[Option<&[u8]>]| {
                let token = setting(secrets, 0);
                let user_id = setting(secrets, 1);
                let enterprise_id = setting(secrets, 2);
                let realm_raw = setting(secrets, 3);
                let domain = setting(secrets, 4);
                if token.is_empty() && user_id.is_empty() && enterprise_id.is_empty() {
                    return;
                }
                let Some(realm) = Realm::parse(&realm_raw) else {
                    // An unknown realm is a configuration the lane cannot read.
                    return;
                };
                attempt = Some(workbuddy_row(
                    ctx,
                    Settings {
                        token,
                        user_id,
                        enterprise_id,
                        realm,
                        domain,
                    },
                ));
            });
        let attempt = match read {
            Err(error) => super::failure(
                self.id(),
                super::credential_error_status(error),
                lane.source,
                ctx.meta,
            ),
            Ok(()) => attempt.unwrap_or_else(|| {
                super::failure(self.id(), LimitStatus::NotConfigured, lane.source, ctx.meta)
            }),
        };
        vec![attempt]
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::limits::providers::testkit::Harness;

    fn harness(responses: Vec<(u16, String)>) -> Harness {
        Harness::new(
            &[("providers/workbuddy/accessToken", "wb-token")],
            responses,
        )
    }

    const PERSONAL: &str = r#"{"code":0,"data":{"Accounts":[{"AccountId":"acct-1","Status":0,"CycleCapacitySizePrecise":1000,"CycleCapacityRemainPrecise":750,"CycleCapacityUsedPrecise":250}]}}"#;

    #[test]
    fn a_personal_meter_sums_the_spendable_packages() {
        let windows =
            parse_personal(&serde_json::from_str(PERSONAL).expect("json")).expect("windows");
        assert_eq!(windows.len(), 1);
        let window = &windows[0];
        assert_eq!(window.label.as_deref(), Some("Credits"));
        assert_eq!(window.metric, Some(WindowMetric::Credits));
        assert_eq!(window.used, Some(250.0));
        assert_eq!(window.limit, Some(1000.0));
        assert_eq!(window.remaining, Some(750.0));
        assert_eq!(window.used_percent, Some(25.0));
        assert!(window.show_meter);
        // Each package expires on its own, so no single reset.
        assert_eq!(window.resets_at, None);
    }

    #[test]
    fn a_historical_package_is_not_spendable() {
        let body: Value = serde_json::from_str(
            r#"{"data":{"Accounts":[{"Status":0,"CycleCapacitySizePrecise":100,"CycleCapacityRemainPrecise":50},{"Status":3,"CycleCapacitySizePrecise":900,"CycleCapacityRemainPrecise":900},{"Status":1,"CycleCapacitySizePrecise":900,"CycleCapacityRemainPrecise":900}]}}"#,
        )
        .expect("json");
        let windows = parse_personal(&body).expect("windows");
        assert_eq!(windows[0].limit, Some(100.0));
    }

    #[test]
    fn an_unreadable_active_package_voids_the_aggregate() {
        // A plausible-looking partial balance is worse than no balance.
        let body: Value = serde_json::from_str(
            r#"{"data":{"Accounts":[{"Status":0,"CycleCapacitySizePrecise":100,"CycleCapacityRemainPrecise":50},{"Status":0,"CycleCapacitySizePrecise":null}]}}"#,
        )
        .expect("json");
        assert!(parse_personal(&body).is_err());
    }

    #[test]
    fn a_missing_accounts_array_is_a_shape_error() {
        assert!(parse_personal(&serde_json::json!({"code":0})).is_err());
    }

    #[test]
    fn the_used_value_falls_back_to_the_remainder() {
        let body: Value = serde_json::from_str(
            r#"{"data":{"Accounts":[{"Status":0,"CycleCapacitySizePrecise":100,"CycleCapacityRemainPrecise":40}]}}"#,
        )
        .expect("json");
        let windows = parse_personal(&body).expect("windows");
        assert_eq!(windows[0].used, Some(60.0));
    }

    #[test]
    fn an_enterprise_meter_is_one_credits_window() {
        let windows = parse_enterprise(
            &serde_json::from_str(
                r#"{"data":{"limitNum":500,"credit":125,"cycleResetTime":"1764547200000"}}"#,
            )
            .expect("json"),
        )
        .expect("windows");
        assert_eq!(windows.len(), 1);
        assert_eq!(windows[0].used, Some(125.0));
        assert_eq!(windows[0].limit, Some(500.0));
        assert_eq!(windows[0].remaining, Some(375.0));
        assert_eq!(windows[0].used_percent, Some(25.0));
        assert_eq!(
            windows[0].resets_at.as_deref(),
            Some("2025-12-01T00:00:00.000Z")
        );
    }

    #[test]
    fn an_unlimited_enterprise_meter_has_no_meter() {
        let windows = parse_enterprise(
            &serde_json::from_str(r#"{"data":{"limitNum":-1,"credit":900}}"#).expect("json"),
        )
        .expect("windows");
        assert_eq!(windows[0].detail.as_deref(), Some("unlimited"));
        assert!(!windows[0].show_meter);
        assert_eq!(windows[0].limit, None);
        assert_eq!(windows[0].remaining, None);
    }

    #[test]
    fn an_enterprise_meter_missing_its_limit_is_a_shape_error() {
        assert!(parse_enterprise(&serde_json::json!({"data":{"credit":1}})).is_err());
        assert!(parse_enterprise(&serde_json::json!({"data":{"limitNum":5}})).is_err());
        assert!(parse_enterprise(&serde_json::json!({"data":{"limitNum":-7,"credit":1}})).is_err());
    }

    #[test]
    fn the_identity_prefers_enterprise_then_user_then_token() {
        assert_eq!(
            account_key("t", "u", "e", Realm::Cn),
            hash_key(&["workbuddy", "enterprise:e:u"])
        );
        assert_eq!(
            account_key("t", "u", "", Realm::Cn),
            hash_key(&["workbuddy", "user:u"])
        );
        assert_eq!(
            account_key("t", "", "", Realm::Cn),
            hash_key(&["workbuddy", "token:t"])
        );
        // The realms never collide on a shared numeric id.
        assert_ne!(
            account_key("t", "u", "", Realm::Cn),
            account_key("t", "u", "", Realm::Ai)
        );
        assert_eq!(
            account_key("t", "u", "", Realm::Ai),
            hash_key(&["workbuddy", "ai:user:u"])
        );
    }

    #[test]
    fn a_contradictory_domain_is_refused_before_dispatch() {
        assert!(domain_matches_realm("", Realm::Cn));
        assert!(domain_matches_realm("www.workbuddy.ai", Realm::Ai));
        assert!(!domain_matches_realm("www.workbuddy.ai", Realm::Cn));
        assert!(domain_matches_realm("copilot.tencent.com", Realm::Cn));
        assert!(!domain_matches_realm("copilot.tencent.com", Realm::Ai));
        assert!(!domain_matches_realm("codebuddy.ai", Realm::Cn));
    }

    #[test]
    fn a_personal_probe_reads_the_cn_endpoint() {
        let context = harness(vec![(200, PERSONAL.to_owned())]);
        let attempts = WORKBUDDY.probe_accounts(&context.context());
        let row = &attempts[0].provider;
        assert_eq!(row.status, LimitStatus::Ok);
        assert_eq!(row.account_label, "Personal");
        assert_eq!(
            context.transport.recorded_requests()[0].1,
            "https://copilot.tencent.com/v2/billing/meter/get-user-resource"
        );
        assert_eq!(
            row.balance.as_ref().and_then(|balance| balance.amount),
            Some(750.0)
        );
    }

    #[test]
    fn an_enterprise_probe_reads_the_enterprise_path() {
        let context = Harness::new(
            &[
                ("providers/workbuddy/accessToken", "wb-token"),
                ("providers/workbuddy/userId", "u-1"),
                ("providers/workbuddy/enterpriseId", "e-1"),
            ],
            vec![(200, r#"{"data":{"limitNum":500,"credit":100}}"#.to_owned())],
        );
        let attempts = WORKBUDDY.probe_accounts(&context.context());
        let row = &attempts[0].provider;
        assert_eq!(row.status, LimitStatus::Ok);
        assert_eq!(row.account_label, "Enterprise");
        assert_eq!(
            context.transport.recorded_requests()[0].1,
            "https://copilot.tencent.com/v2/billing/meter/get-enterprise-user-usage"
        );
        assert_eq!(
            row.account_key,
            account_key("wb-token", "u-1", "e-1", Realm::Cn)
        );
    }

    #[test]
    fn the_ai_realm_reads_the_international_host() {
        let context = Harness::new(
            &[
                ("providers/workbuddy/accessToken", "wb-token"),
                ("providers/workbuddy/realm", "ai"),
                ("providers/workbuddy/domain", "www.workbuddy.ai"),
            ],
            vec![(200, PERSONAL.to_owned())],
        );
        let attempts = WORKBUDDY.probe_accounts(&context.context());
        assert_eq!(attempts[0].provider.status, LimitStatus::Ok);
        assert_eq!(
            context.transport.recorded_requests()[0].1,
            "https://www.workbuddy.ai/v2/billing/meter/get-user-resource"
        );
    }

    #[test]
    fn a_missing_token_is_not_configured_and_not_a_sign_out() {
        let context = Harness::new(&[], vec![(200, PERSONAL.to_owned())]);
        let attempts = WORKBUDDY.probe_accounts(&context.context());
        assert_eq!(attempts[0].provider.status, LimitStatus::NotConfigured);
        assert_ne!(attempts[0].provider.status, LimitStatus::Unauthorized);
        assert!(context.transport.recorded_requests().is_empty());
    }

    #[test]
    fn an_unreadable_payload_is_unavailable_not_a_sign_out() {
        // The encryption-failure rule, in this lane's terms: a response the
        // provider cannot read is never reported as a rejected credential.
        let context = harness(vec![(200, r#"{"code":0}"#.to_owned())]);
        let attempts = WORKBUDDY.probe_accounts(&context.context());
        let row = &attempts[0].provider;
        assert_eq!(row.status, LimitStatus::Unavailable);
        assert_ne!(row.status, LimitStatus::Unauthorized);
    }

    #[test]
    fn a_contradictory_realm_makes_no_request() {
        let context = Harness::new(
            &[
                ("providers/workbuddy/accessToken", "wb-token"),
                ("providers/workbuddy/domain", "www.workbuddy.ai"),
            ],
            vec![(200, PERSONAL.to_owned())],
        );
        let attempts = WORKBUDDY.probe_accounts(&context.context());
        assert_eq!(attempts[0].provider.status, LimitStatus::Unavailable);
        assert!(context.transport.recorded_requests().is_empty());
    }

    #[test]
    fn a_401_is_unauthorized() {
        let context = harness(vec![(401, "{}".to_owned())]);
        let attempts = WORKBUDDY.probe_accounts(&context.context());
        assert_eq!(attempts[0].provider.status, LimitStatus::Unauthorized);
    }

    #[test]
    fn a_business_401_inside_a_200_is_unauthorized() {
        let context = harness(vec![(200, r#"{"code":401}"#.to_owned())]);
        let attempts = WORKBUDDY.probe_accounts(&context.context());
        assert_eq!(attempts[0].provider.status, LimitStatus::Unauthorized);
    }

    #[test]
    fn a_business_500_inside_a_200_is_unavailable() {
        let context = harness(vec![(200, r#"{"code":500}"#.to_owned())]);
        let attempts = WORKBUDDY.probe_accounts(&context.context());
        assert_eq!(attempts[0].provider.status, LimitStatus::Unavailable);
    }

    #[test]
    fn no_row_or_debug_output_carries_the_token() {
        let context = harness(vec![(200, PERSONAL.to_owned())]);
        let attempts = WORKBUDDY.probe_accounts(&context.context());
        assert!(
            !serde_json::to_string(&attempts[0].provider)
                .expect("json")
                .contains("wb-token")
        );
        assert!(!format!("{:?}", attempts[0]).contains("wb-token"));
    }

    #[test]
    fn the_lane_and_endpoint_agree() {
        assert_eq!(WORKBUDDY.endpoint().provider, "workbuddy");
        assert_eq!(
            WORKBUDDY.credential_lane().credential_id("workbuddy"),
            WORKBUDDY.endpoint().credential_id()
        );
    }
}
