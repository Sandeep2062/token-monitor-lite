//! DeepSeek limits provider.
//!
//! Ports `fetchDeepSeekLimits` (`providers/deepseek/limits.js`): the API-key
//! wallet balance, and the optional console tool spend a signed-in web token
//! records. DeepSeek exposes no rate-limit windows, so the balance is the only
//! quota and it ships as an uncapped credits window.
//!
//! The local spend history the reference derives from repeated observations is
//! deliberately not ported: it writes a plaintext file under the shared data
//! directory, which this build does not do (spec §3).

use serde_json::Value;

use super::{
    CredentialLane, LimitProvider, ProbeContext, ProviderFixture, ProviderMeta,
    credential_error_status, failure, hash_key, status_for_http, transport_status,
};
use crate::limits::provider::{LimitSource, LimitsProvider, ProviderBalance};
use crate::limits::status::LimitStatus;
use crate::limits::store::Attempt;
use crate::limits::transport::{HttpRequest, ProbeEndpoint};
use crate::limits::window::{Window, WindowKind, WindowMetric};

const DEEPSEEK_BALANCE_URL: &str = "https://api.deepseek.com/user/balance";
/// Private console endpoint: needs a signed-in session token.
const DEEPSEEK_CONSOLE_COST_URL: &str =
    "https://platform.deepseek.com/api/v0/usage/by_api_key/cost";

const DEEPSEEK_BALANCE_ENDPOINT: ProbeEndpoint = ProbeEndpoint {
    provider: "deepseek",
    url: DEEPSEEK_BALANCE_URL,
    credential: "providers/deepseek/apiKey",
};

const FIXTURES: &[ProviderFixture] = &[
    ProviderFixture {
        name: "success",
        status: 200,
        body: r#"{"is_available":true,"balance_infos":[{"currency":"USD","total_balance":"12.50","granted_balance":"0.00","topped_up_balance":"12.50"}]}"#,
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
pub struct DeepSeekProvider;

pub static DEEPSEEK: DeepSeekProvider = DeepSeekProvider;

/// One usable row of `balance_infos`.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct BalanceRow {
    pub currency: String,
    pub amount: f64,
}

/// Strip one layer of quoting and surrounding space, then reject anything that
/// is not a plain token.
///
/// Accepts a bare or pasted `Authorization: Bearer …` value and returns the
/// token alone; a value carrying a control character, `;` or whitespace is not a
/// token and reads as absent.
pub(crate) fn normalize_deepseek_web_token(value: &str) -> String {
    let cleaned = super::clean_secret(value);
    let mut token = cleaned.as_str();
    if let Some(rest) = strip_prefix_ignore_case(token, "authorization") {
        token = rest.trim_start().strip_prefix(':').unwrap_or(rest).trim();
    }
    if let Some(rest) = strip_prefix_ignore_case(token, "bearer") {
        token = rest.trim_start();
    }
    let token = token.trim();
    if token
        .chars()
        .any(|character| character.is_control() || character == ';' || character.is_whitespace())
    {
        return String::new();
    }
    token.to_owned()
}

fn strip_prefix_ignore_case<'a>(value: &'a str, prefix: &str) -> Option<&'a str> {
    let head = value.get(..prefix.len())?;
    if head.eq_ignore_ascii_case(prefix) {
        Some(&value[prefix.len()..])
    } else {
        None
    }
}

/// `selectFundedRow`: the largest funded row, USD breaking a tie, else USD, else
/// the first usable row.
pub(crate) fn select_funded_row(rows: &Value) -> Option<BalanceRow> {
    let mut parsed: Vec<BalanceRow> = Vec::new();
    for row in rows.as_array().into_iter().flatten() {
        let Some(amount) = row.get("total_balance").and_then(super::number_or_null) else {
            continue;
        };
        if row
            .get("topped_up_balance")
            .and_then(super::number_or_null)
            .is_none()
        {
            continue;
        }
        let currency = row
            .get("currency")
            .and_then(Value::as_str)
            .map(|currency| currency.trim().to_uppercase())
            .unwrap_or_default();
        if currency.is_empty() {
            continue;
        }
        parsed.push(BalanceRow { currency, amount });
    }
    if parsed.is_empty() {
        return None;
    }
    let mut funded: Vec<BalanceRow> = parsed
        .iter()
        .filter(|row| row.amount > 0.0)
        .cloned()
        .collect();
    funded.sort_by(|left, right| {
        right
            .amount
            .partial_cmp(&left.amount)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| usd_rank(left).cmp(&usd_rank(right)))
    });
    if let Some(first) = funded.into_iter().next() {
        return Some(first);
    }
    parsed
        .iter()
        .find(|row| row.currency == "USD")
        .cloned()
        .or_else(|| parsed.first().cloned())
}

fn usd_rank(row: &BalanceRow) -> u8 {
    if row.currency == "USD" { 0 } else { 1 }
}

impl LimitProvider for DeepSeekProvider {
    fn id(&self) -> &'static str {
        "deepseek"
    }

    fn credential_lane(&self) -> CredentialLane {
        CredentialLane::fixed("api", LimitSource::Api, "providers/deepseek/apiKey")
    }

    fn credential_ids(&self) -> Vec<String> {
        ["providers/deepseek/apiKey", "providers/deepseek/webToken"]
            .into_iter()
            .map(crate::credentials::stable_credential_id)
            .collect()
    }

    fn endpoint(&self) -> ProbeEndpoint {
        DEEPSEEK_BALANCE_ENDPOINT
    }

    fn normalize(&self, payload: &Value, meta: &ProviderMeta) -> Option<Attempt> {
        let row = select_funded_row(payload.get("balance_infos")?)?;
        Some(Attempt::new(balance_row(
            LimitStatus::Ok,
            String::new(),
            row,
            ProviderBalance::default(),
            meta,
        )))
    }

    fn fixtures(&self) -> &'static [ProviderFixture] {
        FIXTURES
    }

    fn probe_accounts(&self, ctx: &ProbeContext<'_>) -> Vec<Attempt> {
        let ids = self.credential_ids();
        let mut rows: Vec<Attempt> = Vec::new();
        let read = ctx
            .credentials
            .with_secrets(&ids, &mut |secrets: &[Option<&[u8]>]| {
                let Some(key) = secrets.first().copied().flatten().filter(|s| !s.is_empty()) else {
                    return;
                };
                let Ok(key) = std::str::from_utf8(key) else {
                    rows.push(failure(
                        "deepseek",
                        LimitStatus::Unavailable,
                        LimitSource::Api,
                        ctx.meta,
                    ));
                    return;
                };
                let web_token = secrets
                    .get(1)
                    .copied()
                    .flatten()
                    .and_then(|secret| std::str::from_utf8(secret).ok())
                    .map(normalize_deepseek_web_token)
                    .unwrap_or_default();
                rows.push(probe_with_key(ctx, key, &web_token));
            });
        match read {
            Ok(()) if rows.is_empty() => vec![failure(
                "deepseek",
                LimitStatus::NotConfigured,
                LimitSource::Api,
                ctx.meta,
            )],
            Ok(()) => rows,
            Err(error) => vec![failure(
                "deepseek",
                credential_error_status(error),
                LimitSource::Api,
                ctx.meta,
            )],
        }
    }
}

/// The row a successful read produces.
fn balance_row(
    status: LimitStatus,
    account_key: String,
    row: BalanceRow,
    balance: ProviderBalance,
    meta: &ProviderMeta,
) -> LimitsProvider {
    let mut window = Window::new(WindowKind::Billing);
    window.metric = Some(WindowMetric::Credits);
    window.label = Some("Balance".to_owned());
    window.remaining = Some(row.amount);
    window.currency = Some(row.currency.clone());
    window.show_meter = false;

    let mut provider = LimitsProvider::new("deepseek", status, LimitSource::Api);
    provider.account_key = account_key;
    provider.account_label = "Pay-as-you-go".to_owned();
    provider.windows = vec![window.normalize()];
    provider.balance = Some(ProviderBalance {
        amount: Some(row.amount),
        currency: Some(row.currency),
        ..balance
    });
    meta.apply(provider)
}

fn probe_with_key(ctx: &ProbeContext<'_>, key: &str, web_token: &str) -> Attempt {
    // The key names the account before any request, so a failed read stays on
    // that account instead of becoming a keyless provider row.
    let account_key = hash_key(&["deepseek", key]);
    let mut row = LimitsProvider::new("deepseek", LimitStatus::Unavailable, LimitSource::Api);
    row.account_key = account_key.clone();
    row.account_label = "Pay-as-you-go".to_owned();
    row.updated_at = Some(ctx.updated_at_iso());
    if ctx.is_cancelled() {
        return Attempt::new(ctx.meta.apply(row));
    }

    let request = HttpRequest::get("deepseek", DEEPSEEK_BALANCE_URL)
        .with_header("authorization", format!("Bearer {key}"))
        .with_header("accept", "application/json");
    let outcome = match ctx.transport.request(&request, ctx.deadline.deadline()) {
        Ok(response) if response.is_success() => serde_json::from_str::<Value>(&response.body)
            .ok()
            .and_then(|payload| select_funded_row(payload.get("balance_infos")?))
            .ok_or(LimitStatus::Unavailable),
        Ok(response) => Err(status_for_http(response.status)),
        Err(failure) => Err(transport_status(failure)),
    };

    match outcome {
        Ok(balance) => {
            let tool_spends = console_tool_spends(ctx, web_token, &balance.currency);
            let mut provider =
                balance_row(LimitStatus::Ok, account_key, balance, tool_spends, ctx.meta);
            provider.updated_at = Some(ctx.updated_at_iso());
            Attempt::new(provider)
        }
        Err(status) => {
            row.status = status;
            Attempt::new(ctx.meta.apply(row))
        }
    }
}

/// Optional console tool spends.
///
/// Runs only with a normalized web token, outside a live probe (a save-time
/// check must not read a not-yet-stored session), and while the probe is not
/// cancelled. Any failure is silently ignored: the balance already stands on its
/// own.
fn console_tool_spends(ctx: &ProbeContext<'_>, web_token: &str, currency: &str) -> ProviderBalance {
    if web_token.is_empty() || ctx.settings.is_live_probe || ctx.is_cancelled() {
        return ProviderBalance::default();
    }
    let Some(window) = console_window(ctx.settings.now_ms) else {
        return ProviderBalance::default();
    };
    let url = format!(
        "{DEEPSEEK_CONSOLE_COST_URL}?start={}&end={}&tz={}",
        window.start, window.end, window.tz
    );
    let request = HttpRequest::get("deepseek", url)
        .with_header("authorization", format!("Bearer {web_token}"))
        .with_header("accept", "application/json");
    let Ok(response) = ctx.transport.request(&request, ctx.deadline.deadline()) else {
        return ProviderBalance::default();
    };
    if !response.is_success() {
        return ProviderBalance::default();
    }
    let Ok(body) = serde_json::from_str::<Value>(&response.body) else {
        return ProviderBalance::default();
    };
    tool_spends_from_body(&body, currency)
}

/// The console's current-month window, in epoch seconds.
///
/// The reference derives this from the customer's local month and sends one
/// fixed offset for both boundaries. A probe here has no timezone to consult, so
/// the window is the UTC month with a zero offset: the console already rounds a
/// month boundary, and an hours-wide difference cannot attribute spend to the
/// wrong currency.
struct ConsoleWindow {
    start: i64,
    end: i64,
    tz: i64,
}

fn console_window(now_ms: i64) -> Option<ConsoleWindow> {
    use chrono::{Datelike, TimeZone, Utc};

    let instant = chrono::DateTime::<Utc>::from_timestamp_millis(now_ms)?;
    let (year, month) = (instant.year(), instant.month());
    let (next_year, next_month) = if month == 12 {
        (year + 1, 1)
    } else {
        (year, month + 1)
    };
    let start = Utc.with_ymd_and_hms(year, month, 1, 0, 0, 0).single()?;
    let end = Utc
        .with_ymd_and_hms(next_year, next_month, 1, 0, 0, 0)
        .single()?;
    Some(ConsoleWindow {
        start: start.timestamp(),
        end: end.timestamp(),
        tz: 0,
    })
}

/// Extract the search and fetch tool spend from the console cost body.
///
/// The console answers `{ code, data: { biz_code, biz_data: { data: rows } } }`.
/// A non-zero code on either level, or no rows for the balance's currency, is no
/// tool spend — the caller keeps the balance it already has.
fn tool_spends_from_body(body: &Value, currency: &str) -> ProviderBalance {
    if body.get("code").and_then(Value::as_i64) != Some(0) {
        return ProviderBalance::default();
    }
    let Some(envelope) = body.get("data") else {
        return ProviderBalance::default();
    };
    if envelope.get("biz_code").and_then(Value::as_i64) != Some(0) {
        return ProviderBalance::default();
    }
    let Some(biz) = envelope.get("biz_data") else {
        return ProviderBalance::default();
    };
    let Some(row) = biz
        .get("data")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .find(|row| {
            row.get("currency")
                .and_then(Value::as_str)
                .is_some_and(|value| value.eq_ignore_ascii_case(currency))
        })
    else {
        return ProviderBalance::default();
    };
    let mut entries: Vec<&Value> = Vec::new();
    for key in ["series", "function_series"] {
        if let Some(list) = row.get(key).and_then(Value::as_array) {
            entries.extend(list);
        }
    }
    let spend_for = |names: &[&str]| -> Option<f64> {
        let mut total = 0.0;
        let mut any = false;
        for entry in &entries {
            let model = entry.get("model").and_then(Value::as_str).unwrap_or("");
            if !names.contains(&model) {
                continue;
            }
            let buckets = entry.get("buckets").and_then(Value::as_array)?;
            for bucket in buckets {
                let cost = bucket.get("cost").and_then(super::number_or_null)?;
                total += cost;
                any = true;
            }
        }
        any.then_some(total)
    };
    ProviderBalance {
        search_spend: spend_for(&["server-tool-search", "tool-search"]),
        fetch_spend: spend_for(&["server-tool-fetch", "tool-fetch"]),
        ..ProviderBalance::default()
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::Ordering;

    use super::*;
    use crate::limits::providers::testkit::Harness;

    const KEY: &str = "deepseek-canary-key-0a1b2c";
    const WEB: &str = "deepseek-web-canary-9f8e7d";
    const BALANCE: &str = r#"{"is_available":true,"balance_infos":[{"currency":"USD","total_balance":"12.50","topped_up_balance":"12.50"}]}"#;
    const COSTS: &str = r#"{"code":0,"data":{"biz_code":0,"biz_data":{"data":[{"currency":"USD","series":[{"model":"server-tool-search","buckets":[{"cost":0.25},{"cost":0.125}]}],"function_series":[{"model":"server-tool-fetch","buckets":[{"cost":0.5}]}]}]}}}"#;

    fn credentials() -> Vec<(&'static str, &'static str)> {
        vec![
            ("providers/deepseek/apiKey", KEY),
            ("providers/deepseek/webToken", WEB),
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

    #[test]
    fn a_balance_maps_to_an_uncapped_credits_window() {
        let mut harness = Harness::new(&credentials(), vec![(200, BALANCE.to_owned())]);
        harness.settings.is_live_probe = true;
        let attempts = DEEPSEEK.probe_accounts(&harness.context());
        assert_eq!(attempts.len(), 1);
        let row = &attempts[0].provider;
        assert_eq!(row.status, LimitStatus::Ok);
        assert_eq!(row.source, LimitSource::Api);
        assert_eq!(row.account_label, "Pay-as-you-go");
        assert_eq!(row.account_key, hash_key(&["deepseek", KEY]));
        assert_eq!(row.windows.len(), 1);
        let window = &row.windows[0];
        assert_eq!(window.kind, WindowKind::Billing);
        assert_eq!(window.metric, Some(WindowMetric::Credits));
        assert_eq!(window.label.as_deref(), Some("Balance"));
        assert_eq!(window.remaining, Some(12.5));
        assert_eq!(window.currency.as_deref(), Some("USD"));
        assert!(!window.show_meter);
        let balance = row.balance.as_ref().expect("balance");
        assert_eq!(balance.amount, Some(12.5));
        assert_eq!(balance.currency.as_deref(), Some("USD"));
    }

    #[test]
    fn the_optional_console_tool_spends_are_read() {
        let harness = Harness::new(
            &credentials(),
            vec![(200, BALANCE.to_owned()), (200, COSTS.to_owned())],
        );
        let attempts = DEEPSEEK.probe_accounts(&harness.context());
        let row = &attempts[0].provider;
        assert_eq!(row.status, LimitStatus::Ok);
        let balance = row.balance.as_ref().expect("balance");
        assert_eq!(balance.search_spend, Some(0.375));
        assert_eq!(balance.fetch_spend, Some(0.5));
        assert_eq!(urls(&harness).len(), 2);
    }

    #[test]
    fn a_failed_console_read_still_keeps_the_balance() {
        let harness = Harness::new(
            &credentials(),
            vec![(200, BALANCE.to_owned()), (500, "{}".to_owned())],
        );
        let attempts = DEEPSEEK.probe_accounts(&harness.context());
        let row = &attempts[0].provider;
        assert_eq!(row.status, LimitStatus::Ok);
        let balance = row.balance.as_ref().expect("balance");
        assert_eq!(balance.amount, Some(12.5));
        assert_eq!(balance.search_spend, None);
        assert_eq!(balance.fetch_spend, None);
    }

    #[test]
    fn a_live_probe_skips_the_console_lane() {
        let mut harness = Harness::new(
            &credentials(),
            vec![(200, BALANCE.to_owned()), (200, COSTS.to_owned())],
        );
        harness.settings.is_live_probe = true;
        let attempts = DEEPSEEK.probe_accounts(&harness.context());
        assert_eq!(attempts[0].provider.status, LimitStatus::Ok);
        assert_eq!(urls(&harness).len(), 1);
    }

    #[test]
    fn a_funded_cny_row_beats_an_empty_usd_row() {
        let body = r#"{"balance_infos":[{"currency":"USD","total_balance":"0.00","topped_up_balance":"0.00"},{"currency":"CNY","total_balance":"88.00","topped_up_balance":"88.00"}]}"#;
        let harness = Harness::new(&credentials(), vec![(200, body.to_owned())]);
        let attempts = DEEPSEEK.probe_accounts(&harness.context());
        let window = &attempts[0].provider.windows[0];
        assert_eq!(window.currency.as_deref(), Some("CNY"));
        assert_eq!(window.remaining, Some(88.0));
    }

    #[test]
    fn usd_breaks_a_funded_tie() {
        let body = r#"{"balance_infos":[{"currency":"CNY","total_balance":"10.00","topped_up_balance":"10.00"},{"currency":"USD","total_balance":"10.00","topped_up_balance":"10.00"}]}"#;
        let harness = Harness::new(&credentials(), vec![(200, body.to_owned())]);
        let attempts = DEEPSEEK.probe_accounts(&harness.context());
        assert_eq!(
            attempts[0].provider.windows[0].currency.as_deref(),
            Some("USD")
        );
    }

    #[test]
    fn an_unfunded_wallet_prefers_the_usd_row() {
        let body = r#"{"balance_infos":[{"currency":"CNY","total_balance":"0.00","topped_up_balance":"0.00"},{"currency":"USD","total_balance":"0.00","topped_up_balance":"0.00"}]}"#;
        let harness = Harness::new(&credentials(), vec![(200, body.to_owned())]);
        let attempts = DEEPSEEK.probe_accounts(&harness.context());
        assert_eq!(
            attempts[0].provider.windows[0].currency.as_deref(),
            Some("USD")
        );
    }

    #[test]
    fn an_unusable_balance_body_is_unavailable() {
        let harness = Harness::new(
            &credentials(),
            vec![(200, r#"{"balance_infos":[]}"#.to_owned())],
        );
        let attempts = DEEPSEEK.probe_accounts(&harness.context());
        assert_eq!(attempts[0].provider.status, LimitStatus::Unavailable);
        assert!(attempts[0].provider.windows.is_empty());
    }

    #[test]
    fn a_missing_api_key_makes_no_request() {
        let harness = Harness::new(&[], vec![(200, BALANCE.to_owned())]);
        let attempts = DEEPSEEK.probe_accounts(&harness.context());
        assert_eq!(attempts[0].provider.status, LimitStatus::NotConfigured);
        assert!(urls(&harness).is_empty());
    }

    #[test]
    fn a_failed_probe_retains_the_account_key() {
        let harness = Harness::new(&credentials(), vec![(401, "{}".to_owned())]);
        let attempts = DEEPSEEK.probe_accounts(&harness.context());
        let row = &attempts[0].provider;
        assert_eq!(row.status, LimitStatus::Unauthorized);
        assert_eq!(row.account_key, hash_key(&["deepseek", KEY]));
        assert!(row.windows.is_empty());
    }

    #[test]
    fn a_cancelled_probe_makes_no_request() {
        let harness = Harness::new(&credentials(), vec![(200, BALANCE.to_owned())]);
        harness.cancel.store(true, Ordering::SeqCst);
        let attempts = DEEPSEEK.probe_accounts(&harness.context());
        assert_eq!(attempts[0].provider.status, LimitStatus::Unavailable);
        assert_eq!(
            attempts[0].provider.account_key,
            hash_key(&["deepseek", KEY])
        );
        assert!(urls(&harness).is_empty());
    }

    #[test]
    fn both_secrets_are_redacted_from_the_row_and_its_debug() {
        let harness = Harness::new(
            &credentials(),
            vec![(200, BALANCE.to_owned()), (200, COSTS.to_owned())],
        );
        let attempts = DEEPSEEK.probe_accounts(&harness.context());
        let json = serde_json::to_string(&attempts[0].provider).expect("json");
        let debug = format!("{:?}", attempts[0]);
        for secret in [KEY, WEB] {
            assert!(!json.contains(secret), "row leaked {secret}");
            assert!(!debug.contains(secret), "debug leaked {secret}");
        }
    }

    #[test]
    fn the_web_token_normalizes_a_pasted_authorization_header() {
        assert_eq!(
            normalize_deepseek_web_token("  Authorization: Bearer abc123  "),
            "abc123"
        );
        assert_eq!(normalize_deepseek_web_token("abc123"), "abc123");
        assert_eq!(normalize_deepseek_web_token("\"abc123\""), "abc123");
        // A value with a separator or an inner space is not a token.
        assert_eq!(normalize_deepseek_web_token("abc 123"), "");
        assert_eq!(normalize_deepseek_web_token("abc;def"), "");
        assert_eq!(normalize_deepseek_web_token(""), "");
    }
}
