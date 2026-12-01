//! Third-party API quota provider.
//!
//! Ports the **New API** and **Sub2API** adapters of `fetchThirdPartyLimits`
//! (`providers/thirdparty/limits.js`): a JSON profile map names one or more
//! self-hosted API gateways, each with its own base URL and credentials.
//!
//! **Deliberately reduced.** The reference has four adapters. `newapi-token`
//! reads a token's quota, `newapi-account` reads an account balance, and
//! `sub2api` reads a Sub2API deployment's balance. The fourth — `custom` — lets
//! a profile point at an arbitrary URL with an arbitrary JSON path, which is a
//! general-purpose HTTP client wearing a provider's name; it is **not** ported,
//! because "fetch whatever URL a string says and read a dotted path" is exactly
//! the surface an origin restriction exists to prevent. A `custom` profile
//! reports `unsupported`.
//!
//! It also does not refresh. A Sub2API access token is single-use on refresh and
//! the reference only rotates it behind a durable compare-and-swap the caller
//! owns; without that, a rejected token is simply `unauthorized`.
//!
//! **Origin.** A profile's base URL is user-supplied, so it is validated to be a
//! bare `https://` origin with no credentials, query or fragment, and every
//! request for that profile is pinned to exactly that host.

use serde_json::Value;

use super::{
    CredentialLane, LimitProvider, ProbeContext, ProviderFixture, ProviderMeta, clean_secret,
    hash_key, number_or_null, secret_text, transport_status,
};
use crate::limits::provider::{LimitSource, LimitsProvider};
use crate::limits::status::LimitStatus;
use crate::limits::store::Attempt;
use crate::limits::transport::{HttpRequest, ProbeEndpoint};
use crate::limits::window::{Window, WindowKind, WindowMetric};

/// Default `quota_per_unit` when a New API status read omits it.
const DEFAULT_QUOTA_PER_UNIT: f64 = 500_000.0;

const ENDPOINT: ProbeEndpoint = ProbeEndpoint {
    provider: "thirdparty",
    // The base URL is per-profile, so the endpoint names a placeholder the
    // registry can hold; the real URL is built per account below.
    url: "https://token-monitor.invalid/api/status",
    credential: "providers/thirdparty/profiles",
};

const FIXTURES: &[ProviderFixture] = &[
    ProviderFixture {
        name: "success",
        status: 200,
        body: r#"{"code":true,"data":{"quota":3500000,"used_quota":1500000,"request_count":42,"group":"default"}}"#,
    },
    ProviderFixture {
        name: "status",
        status: 200,
        body: r#"{"success":true,"data":{"quota_per_unit":500000,"enable_data_export":true}}"#,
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

/// One adapter a profile can name.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Adapter {
    NewApiAccount,
    NewApiToken,
    Sub2Api,
    /// Named, but not run: an arbitrary-URL adapter.
    Custom,
}

impl Adapter {
    fn parse(value: &str) -> Option<Self> {
        Some(match value {
            "newapi-account" => Self::NewApiAccount,
            "newapi-token" => Self::NewApiToken,
            "sub2api" => Self::Sub2Api,
            "custom" => Self::Custom,
            _ => return None,
        })
    }

    fn label(self) -> &'static str {
        match self {
            Self::NewApiAccount => "Account",
            Self::NewApiToken => "API key",
            Self::Sub2Api => "Account",
            Self::Custom => "Custom",
        }
    }
}

/// One configured account.
#[derive(Clone, Debug)]
struct Account {
    name: String,
    adapter: Adapter,
    /// A bare `https://host` origin, with no `/v1` suffix.
    base_url: String,
    host: String,
    api_key: String,
    access_token: String,
}

/// `normalizeThirdPartyBaseUrl`: a bare https origin.
///
/// A URL with userinfo, a query, or a fragment is refused, and a trailing `/v1`
/// is stripped (the adapters append their own `/api/...`).
pub fn normalize_base_url(value: &str, strip_terminal_v1: bool) -> Option<String> {
    let raw = clean_secret(value);
    let rest = raw.strip_prefix("https://")?;
    // Userinfo, query and fragment are never part of a base URL.
    if rest.contains('@') || rest.contains('?') || rest.contains('#') {
        return None;
    }
    let (authority, path) = match rest.split_once('/') {
        Some((authority, path)) => (authority, format!("/{path}")),
        None => (rest, "/".to_owned()),
    };
    // Only a host (optionally with a port) is allowed here.
    let authority = authority.trim();
    if authority.is_empty() {
        return None;
    }
    let mut path = path.trim_end_matches('/').to_owned();
    if strip_terminal_v1 && path.to_ascii_lowercase().ends_with("/v1") {
        path.truncate(path.len() - 3);
    }
    if path == "/" {
        Some(format!("https://{authority}"))
    } else {
        Some(format!("https://{authority}{path}"))
    }
}

/// The host of a normalised base URL.
fn host_of(base_url: &str) -> Option<String> {
    HttpRequest::host_of(&format!("{base_url}/"))
}

/// `responseData`: `code`/`success` false means no data, else `data`.
fn response_data(payload: &Value) -> Option<&Value> {
    if payload.get("code").and_then(Value::as_bool) == Some(false)
        || payload.get("success").and_then(Value::as_bool) == Some(false)
    {
        return None;
    }
    payload.get("data").filter(|data| data.is_object())
}

/// `quotaResult`: a balance window from a remaining/used/total triple.
fn quota_result(
    label: &str,
    remaining: Option<f64>,
    used: Option<f64>,
    total: Option<f64>,
    unlimited: bool,
    request_count: Option<f64>,
) -> Option<Window> {
    let clamp = |value: Option<f64>| value.map(|value| value.max(0.0));
    let remaining = clamp(remaining);
    let used = clamp(used);
    let total = clamp(total);
    let mut window = Window::new(WindowKind::Billing);
    window.metric = Some(WindowMetric::Credits);
    window.label = Some(label.to_owned());
    window.currency = Some("USD".to_owned());
    if unlimited {
        window.detail = Some("Unlimited".to_owned());
        window.show_meter = false;
        let _ = request_count;
        return Some(window);
    }
    let remaining = remaining?;
    if let Some(total) = total
        && total < remaining
    {
        return None;
    }
    let total = total.or_else(|| used.map(|used| remaining + used));
    let meter_used = used.or_else(|| total.map(|total| (total - remaining).max(0.0)));
    window.remaining = Some(remaining);
    if let Some(meter_used) = meter_used {
        window.used = Some(meter_used);
    }
    if let Some(total) = total {
        window.limit = Some(total);
        window.show_meter = true;
        if total > 0.0 {
            window.used_percent = Some(super::percent_round3(
                (meter_used.unwrap_or(0.0) / total) * 100.0,
            ));
        }
    }
    Some(window)
}

/// `newapiAccountQuota`: a New API account balance in dollars.
pub fn parse_newapi_account(data: &Value, unit: f64) -> Option<Window> {
    let raw_quota = number_or_null(&data["quota"]);
    let unlimited = data.get("unlimited_quota").and_then(Value::as_bool) == Some(true)
        || raw_quota == Some(-1.0);
    let quota = if unlimited {
        None
    } else {
        raw_quota.map(|quota| quota.max(0.0) / unit)
    };
    let used = number_or_null(&data["used_quota"]).map(|used| used.max(0.0) / unit);
    quota_result(
        "Balance",
        quota,
        used,
        None,
        unlimited,
        number_or_null(&data["request_count"]),
    )
}

/// `newapiTokenQuota`: a New API token's remaining quota in dollars.
pub fn parse_newapi_token(data: &Value, unit: f64) -> Option<Window> {
    let unlimited = data.get("unlimited_quota").and_then(Value::as_bool) == Some(true);
    quota_result(
        "Token quota",
        number_or_null(&data["total_available"]).map(|value| value.max(0.0) / unit),
        number_or_null(&data["total_used"]).map(|value| value.max(0.0) / unit),
        None,
        unlimited,
        None,
    )
}

/// `quotaPerUnit` from a New API status payload.
fn quota_per_unit(status: Option<&Value>) -> f64 {
    status
        .and_then(|status| {
            response_data(status).map(|data| number_or_null(&data["quota_per_unit"]))
        })
        .flatten()
        .filter(|unit| *unit > 0.0)
        .unwrap_or(DEFAULT_QUOTA_PER_UNIT)
}

/// `sub2apiAccountQuota`: a Sub2API account balance in dollars.
pub fn parse_sub2api_balance(data: &Value) -> Option<Window> {
    // Only a numeric id proves this is a Sub2API account payload.
    let id = number_or_null(&data["id"]).filter(|id| *id > 0.0 && id.fract() == 0.0)?;
    let _ = id;
    quota_result(
        "Balance",
        number_or_null(&data["balance"]),
        None,
        None,
        false,
        None,
    )
}

/// `normalizeThirdPartyProfile`: a validated account, or `None`.
fn normalize_profile(value: &Value) -> Option<(Adapter, String)> {
    if !value.is_object() {
        return None;
    }
    let adapter = Adapter::parse(value.get("adapter").and_then(Value::as_str)?.trim())?;
    let base_url = normalize_base_url(
        value.get("baseUrl").and_then(Value::as_str).unwrap_or(""),
        adapter != Adapter::Custom,
    )?;
    Some((adapter, base_url))
}

/// `configuredAccounts`: the enabled, deduplicated profiles.
fn configured_accounts(profiles: Option<&Value>) -> Vec<Account> {
    let Some(profiles) = profiles.and_then(Value::as_object) else {
        return Vec::new();
    };
    let mut accounts = Vec::new();
    let mut seen = std::collections::BTreeSet::new();
    for (name, profile) in profiles {
        if profile.get("enabled").and_then(Value::as_bool) == Some(false) {
            continue;
        }
        let Some((adapter, base_url)) = normalize_profile(profile) else {
            continue;
        };
        let Some(host) = host_of(&base_url) else {
            continue;
        };
        let text = |key: &str| {
            profile
                .get(key)
                .and_then(Value::as_str)
                .map(clean_secret)
                .unwrap_or_default()
        };
        let account = Account {
            name: name.trim().to_owned(),
            adapter,
            base_url: base_url.clone(),
            host,
            api_key: text("apiKey"),
            access_token: text("accessToken"),
        };
        // A profile must carry the credential its adapter reads.
        let credential = match adapter {
            Adapter::NewApiAccount => &account.access_token,
            Adapter::NewApiToken => &account.api_key,
            Adapter::Sub2Api => &account.access_token,
            Adapter::Custom => &account.api_key,
        };
        if account.name.is_empty() || credential.is_empty() {
            continue;
        }
        let fingerprint = format!(
            "{}\u{0}{}\u{0}{}\u{0}{}",
            adapter.label(),
            base_url.as_str(),
            account.api_key,
            account.access_token
        );
        if seen.insert(fingerprint) {
            accounts.push(account);
        }
    }
    accounts
}

fn get(account: &Account, path: &str, bearer: &str, extra: &[(&str, &str)]) -> HttpRequest {
    let mut request = HttpRequest::get("thirdparty", format!("{}{path}", account.base_url))
        .allow_host(account.host.clone())
        .with_header("accept", "application/json")
        .with_header("authorization", format!("Bearer {bearer}"));
    for (name, value) in extra {
        request = request.with_header(*name, *value);
    }
    request
}

/// Probe one account and return its row.
fn account_row(ctx: &ProbeContext<'_>, account: &Account) -> Attempt {
    let mut row = LimitsProvider::new("thirdparty", LimitStatus::Unavailable, LimitSource::Api);
    row.account_name = account.name.clone();
    row.account_label = account.name.clone();
    row.account_key = hash_key(&[
        "thirdparty",
        account.adapter.label(),
        account.base_url.as_str(),
        if account.access_token.is_empty() {
            account.api_key.as_str()
        } else {
            account.access_token.as_str()
        },
    ]);
    row.updated_at = Some(ctx.updated_at_iso());
    row.plan_label = account.adapter.label().to_owned();

    if account.adapter == Adapter::Custom {
        // Not ported: an arbitrary URL with an arbitrary JSON path is a general
        // HTTP client, not a provider lane.
        row.status = LimitStatus::Unsupported;
        return Attempt::new(ctx.meta.apply(row));
    }

    // A New API status read gives the quota unit; its failure is not fatal
    // because the default unit covers forks that omit it.
    let unit = {
        let request = HttpRequest::get("thirdparty", format!("{}/api/status", account.base_url))
            .allow_host(account.host.clone())
            .with_header("accept", "application/json");
        ctx.transport
            .request(&request, ctx.deadline.deadline())
            .ok()
            .filter(|response| response.is_success())
            .and_then(|response| serde_json::from_str::<Value>(&response.body).ok())
            .as_ref()
            .pipe(quota_per_unit)
    };

    let request = match account.adapter {
        Adapter::NewApiAccount => get(account, "/api/user/self", &account.access_token, &[]),
        Adapter::NewApiToken => get(account, "/api/usage/token/", &account.api_key, &[]),
        Adapter::Sub2Api => get(account, "/api/v1/auth/me", &account.access_token, &[]),
        Adapter::Custom => unreachable!("handled above"),
    };
    let response = match ctx.transport.request(&request, ctx.deadline.deadline()) {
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
    let Ok(payload) = serde_json::from_str::<Value>(&response.body) else {
        return Attempt::new(ctx.meta.apply(row));
    };
    let window = match account.adapter {
        Adapter::NewApiAccount => {
            response_data(&payload).and_then(|data| parse_newapi_account(data, unit))
        }
        Adapter::NewApiToken => {
            response_data(&payload).and_then(|data| parse_newapi_token(data, unit))
        }
        Adapter::Sub2Api => {
            let code = number_or_null(&payload["code"]);
            if code != Some(0.0) {
                None
            } else {
                response_data(&payload).and_then(parse_sub2api_balance)
            }
        }
        Adapter::Custom => unreachable!("handled above"),
    };
    let Some(window) = window else {
        return Attempt::new(ctx.meta.apply(row));
    };
    row.windows = vec![window];
    row.status = LimitStatus::Unverified;
    Attempt::new(ctx.meta.apply(row))
}

/// `Option::pipe`, so a temporary chain reads top-down.
trait Pipe: Sized {
    fn pipe<T>(self, f: impl FnOnce(Self) -> T) -> T {
        f(self)
    }
}

impl<T> Pipe for T {}

impl LimitProvider for ThirdPartyProvider {
    fn id(&self) -> &'static str {
        "thirdparty"
    }

    fn credential_lane(&self) -> CredentialLane {
        CredentialLane::fixed("api", LimitSource::Api, "providers/thirdparty/profiles")
    }

    fn endpoint(&self) -> ProbeEndpoint {
        ENDPOINT
    }

    /// The base URL is per-profile, so the mapper receives an already-fetched
    /// payload and maps it as a New API account, the common case.
    fn normalize(&self, payload: &Value, meta: &ProviderMeta) -> Option<Attempt> {
        let data = response_data(payload)?;
        let window = parse_newapi_account(data, DEFAULT_QUOTA_PER_UNIT)?;
        let mut row = LimitsProvider::new("thirdparty", LimitStatus::Unverified, LimitSource::Api);
        row.windows = vec![window];
        Some(Attempt::new(meta.apply(row)))
    }

    fn fixtures(&self) -> &'static [ProviderFixture] {
        FIXTURES
    }

    fn probe_accounts(&self, ctx: &ProbeContext<'_>) -> Vec<Attempt> {
        let lane = self.credential_lane();
        let ids = vec![lane.credential_id(self.id())];
        let mut attempts = Vec::new();
        let read = ctx
            .credentials
            .with_secrets(&ids, &mut |secrets: &[Option<&[u8]>]| {
                let Some(raw) = secret_text(secrets.first().copied().flatten()) else {
                    return;
                };
                let Ok(profiles) = serde_json::from_str::<Value>(&raw) else {
                    return;
                };
                let accounts = configured_accounts(Some(&profiles));
                if accounts.is_empty() {
                    return;
                }
                for account in accounts {
                    attempts.push(account_row(ctx, &account));
                }
            });
        match read {
            Ok(()) if !attempts.is_empty() => attempts,
            Ok(()) => vec![super::failure(
                self.id(),
                LimitStatus::NotConfigured,
                lane.source,
                ctx.meta,
            )],
            Err(error) => vec![super::failure(
                self.id(),
                super::credential_error_status(error),
                lane.source,
                ctx.meta,
            )],
        }
    }
}

#[derive(Clone, Copy, Debug, Default)]
pub struct ThirdPartyProvider;

pub static THIRDPARTY: ThirdPartyProvider = ThirdPartyProvider;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::limits::providers::testkit::Harness;

    fn profiles(value: Value) -> String {
        value.to_string()
    }

    const NEWAPI: &str = r#"{"code":true,"data":{"quota":3500000,"used_quota":1500000,"request_count":42,"group":"default"}}"#;
    const STATUS: &str =
        r#"{"success":true,"data":{"quota_per_unit":500000,"enable_data_export":true}}"#;

    fn harness(profile: Value, responses: Vec<(u16, String)>) -> Harness {
        Harness::new(
            &[("providers/thirdparty/profiles", &profiles(profile))],
            responses,
        )
    }

    #[test]
    fn a_base_url_is_a_bare_https_origin() {
        assert_eq!(
            normalize_base_url("https://api.example.com/v1", true).as_deref(),
            Some("https://api.example.com")
        );
        assert_eq!(
            normalize_base_url("https://api.example.com/", true).as_deref(),
            Some("https://api.example.com")
        );
        // Userinfo, query and fragment are refused.
        assert_eq!(normalize_base_url("https://user@host/x", true), None);
        assert_eq!(normalize_base_url("https://host/x?y=1", true), None);
        assert_eq!(normalize_base_url("http://host", true), None);
    }

    #[test]
    fn the_adapters_map_their_balances() {
        let data: Value =
            serde_json::from_str(r#"{"quota":3500000,"used_quota":1500000,"request_count":42}"#)
                .expect("json");
        let window = parse_newapi_account(&data, 500_000.0).expect("window");
        assert_eq!(window.remaining, Some(7.0));
        assert_eq!(window.used, Some(3.0));
        // Remaining + used is the implied total, so the meter derives.
        assert_eq!(window.limit, Some(10.0));
        assert_eq!(window.used_percent, Some(30.0));

        let token: Value =
            serde_json::from_str(r#"{"total_available":2500000,"total_used":500000}"#)
                .expect("json");
        let window = parse_newapi_token(&token, 500_000.0).expect("window");
        assert_eq!(window.remaining, Some(5.0));
    }

    #[test]
    fn an_unlimited_account_has_no_meter() {
        let data: Value =
            serde_json::from_str(r#"{"quota":-1,"unlimited_quota":true}"#).expect("json");
        let window = parse_newapi_account(&data, 500_000.0).expect("window");
        assert_eq!(window.detail.as_deref(), Some("Unlimited"));
        assert!(!window.show_meter);
    }

    #[test]
    fn the_account_probe_reads_status_and_the_balance() {
        let profile = serde_json::json!({
            "Mine": {"adapter": "newapi-account", "baseUrl": "https://api.example.com", "accessToken": "tok", "enabled": true}
        });
        let context = harness(
            profile,
            vec![(200, STATUS.to_owned()), (200, NEWAPI.to_owned())],
        );
        let attempts = THIRDPARTY.probe_accounts(&context.context());
        assert_eq!(attempts.len(), 1);
        let row = &attempts[0].provider;
        assert_eq!(row.status, LimitStatus::Unverified);
        assert_eq!(row.account_name, "Mine");
        assert_eq!(row.windows.len(), 1);
        // Both requests went to the profile's own host.
        for (_, url) in context.transport.recorded_requests() {
            assert!(url.starts_with("https://api.example.com/"), "{url}");
        }
    }

    #[test]
    fn a_custom_adapter_is_unsupported_and_makes_no_request() {
        let profile = serde_json::json!({
            "Weird": {"adapter": "custom", "baseUrl": "https://api.example.com", "apiKey": "k", "enabled": true}
        });
        let context = harness(profile, vec![(200, "{}".to_owned())]);
        let attempts = THIRDPARTY.probe_accounts(&context.context());
        assert_eq!(attempts[0].provider.status, LimitStatus::Unsupported);
        assert!(context.transport.recorded_requests().is_empty());
    }

    #[test]
    fn a_disabled_or_credential_less_profile_is_skipped() {
        let profile = serde_json::json!({
            "Off": {"adapter": "newapi-account", "baseUrl": "https://a.example", "accessToken": "t", "enabled": false},
            "NoToken": {"adapter": "newapi-account", "baseUrl": "https://b.example", "enabled": true}
        });
        let context = harness(profile, vec![(200, NEWAPI.to_owned())]);
        let attempts = THIRDPARTY.probe_accounts(&context.context());
        assert_eq!(attempts[0].provider.status, LimitStatus::NotConfigured);
        assert!(context.transport.recorded_requests().is_empty());
    }

    #[test]
    fn a_rejected_token_is_unauthorized() {
        let profile = serde_json::json!({
            "Mine": {"adapter": "newapi-account", "baseUrl": "https://api.example.com", "accessToken": "tok", "enabled": true}
        });
        let context = harness(
            profile,
            vec![(200, STATUS.to_owned()), (401, "{}".to_owned())],
        );
        let attempts = THIRDPARTY.probe_accounts(&context.context());
        assert_eq!(attempts[0].provider.status, LimitStatus::Unauthorized);
    }

    #[test]
    fn no_profiles_makes_no_request() {
        let context = Harness::new(&[], vec![(200, "{}".to_owned())]);
        let attempts = THIRDPARTY.probe_accounts(&context.context());
        assert_eq!(attempts[0].provider.status, LimitStatus::NotConfigured);
        assert!(context.transport.recorded_requests().is_empty());
    }

    #[test]
    fn no_row_or_debug_output_carries_a_credential() {
        let profile = serde_json::json!({
            "Mine": {"adapter": "newapi-account", "baseUrl": "https://api.example.com", "accessToken": "secret-token", "enabled": true}
        });
        let context = harness(
            profile,
            vec![(200, STATUS.to_owned()), (200, NEWAPI.to_owned())],
        );
        let attempts = THIRDPARTY.probe_accounts(&context.context());
        assert!(
            !serde_json::to_string(&attempts[0].provider)
                .expect("json")
                .contains("secret-token")
        );
        assert!(!format!("{:?}", attempts[0]).contains("secret-token"));
    }
}
