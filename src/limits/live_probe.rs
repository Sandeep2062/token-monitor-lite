//! The `--probe-live` developer command.
//!
//! Off by default twice over: `TOKEN_MONITOR_ALLOW_LIVE_PROBE` must be exactly
//! `"1"`, and the provider must be registered. Both are checked before the
//! keyring is opened or a transport is constructed, so a refusal costs nothing.
//!
//! The output is a redacted report. It never carries a bearer token, a
//! credential id, account identity, an HTTP header or a raw response body; see
//! [`RedactedProbeReport`]. No test here contacts a network or a keyring: the
//! probe is driven through an injected `RecordedTransport`.

use std::collections::BTreeMap;
use std::sync::Arc;

use serde::Serialize;
use thiserror::Error;

use super::collector::{CredentialTickets, LimitsCollector, ProbeTarget};
use super::providers::{LimitProvider, ProviderMeta, ProviderProbeSettings, ProviderRegistry};
use super::runtime::ProbeDeadline;
use super::status::LimitStatus;
use super::store::Attempt;
use super::transport::{HttpsTransport, LimitsTransport};
use crate::credentials::CredentialService;

/// The opt-in that makes a live probe possible.
pub const LIVE_PROBE_ENV: &str = "TOKEN_MONITOR_ALLOW_LIVE_PROBE";

/// Printed for the account field; the real identity stays in the keyring.
const REDACTED_ACCOUNT: &str = "[redacted]";

/// Whether live probing was explicitly allowed.
///
/// Only the exact value `"1"` enables it: an empty value, `"0"`, `"true"` and an
/// absent variable all refuse.
pub fn is_live_probe_enabled(env: &BTreeMap<String, String>) -> bool {
    env.get(LIVE_PROBE_ENV)
        .is_some_and(|value| value.as_str() == "1")
}

/// Why a live probe did not run.
///
/// Every message tells a developer what to change and none can carry a secret.
#[derive(Clone, Debug, Error, PartialEq, Eq)]
pub enum LiveProbeError {
    #[error(
        "live probing is disabled; set TOKEN_MONITOR_ALLOW_LIVE_PROBE=1 to enable --probe-live"
    )]
    EnvDisabled,
    #[error("unknown limits provider `{0}`")]
    UnknownProvider(String),
    #[error("credential storage is unavailable; --probe-live reads the keyring")]
    CredentialUnavailable,
}

/// A probe result with everything identifying scrubbed.
///
/// Serialized with its Rust field names on purpose: a developer greps the
/// output for `used_percent`, not for a wire spelling only this type uses.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct RedactedProbeReport {
    pub provider: String,
    pub credential_lane: String,
    pub status: String,
    pub source: String,
    pub updated_at: Option<String>,
    /// Always `"[redacted]"`; present so a reader sees the field exists.
    pub account: String,
    /// Scrubbed: dropped when it looks like an address or a key.
    pub plan_label: Option<String>,
    pub windows: Vec<RedactedWindowReport>,
}

/// One quota window with no label, currency or metric.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct RedactedWindowReport {
    pub kind: String,
    pub used_percent: Option<f64>,
    pub used: Option<f64>,
    pub limit: Option<f64>,
    pub resets_at: Option<String>,
    pub window_minutes: Option<u64>,
}

/// Redact an attempt against the provider it came from.
///
/// Everything identifying is dropped here: the account identity becomes a
/// placeholder, and a plan label that could identify a person or carry a key
/// prefix is removed.
pub fn redact_attempt(attempt: &Attempt, provider: &dyn LimitProvider) -> RedactedProbeReport {
    RedactedProbeReport {
        provider: provider.id().to_owned(),
        credential_lane: provider.credential_lane().id.to_owned(),
        status: attempt.provider.status.as_str().to_owned(),
        source: attempt.provider.source.as_str().to_owned(),
        updated_at: attempt.provider.updated_at.clone(),
        account: REDACTED_ACCOUNT.to_owned(),
        plan_label: scrub_plan_label(&attempt.provider.plan_label),
        windows: attempt
            .provider
            .windows
            .iter()
            .map(|window| RedactedWindowReport {
                kind: window.kind.as_str().to_owned(),
                used_percent: window.used_percent,
                used: window.used,
                limit: window.limit,
                resets_at: window.resets_at.clone(),
                window_minutes: window.window_minutes,
            })
            .collect(),
    }
}

/// A plan label is only worth showing when it cannot identify an account or
/// carry a key prefix.
fn scrub_plan_label(value: &str) -> Option<String> {
    let label = value.trim();
    if label.is_empty() || label.contains('@') || label.contains("sk-") {
        return None;
    }
    // Volcengine access keys begin `AKLT`; StepFun's session cookie is the
    // `Oasis-Token` pair. A label carrying either is a credential, not a plan.
    let lower = label.to_lowercase();
    if lower.contains("aklt") || lower.contains("oasis-token") {
        return None;
    }
    Some(label.to_owned())
}

/// Render the report for a terminal. Field names are stable so a developer can
/// grep the output.
pub fn render_text(report: &RedactedProbeReport) -> String {
    use std::fmt::Write as _;

    let mut text = String::new();
    let _ = writeln!(text, "provider: {}", report.provider);
    let _ = writeln!(text, "credential lane: {}", report.credential_lane);
    let _ = writeln!(text, "status: {}", report.status);
    let _ = writeln!(text, "source: {}", report.source);
    let _ = writeln!(
        text,
        "updated at: {}",
        report.updated_at.as_deref().unwrap_or("-")
    );
    let _ = writeln!(text, "account: {}", report.account);
    let _ = writeln!(
        text,
        "plan: {}",
        report.plan_label.as_deref().unwrap_or("-")
    );
    if report.windows.is_empty() {
        let _ = writeln!(text, "windows: none");
        return text;
    }
    let _ = writeln!(text, "windows:");
    for window in &report.windows {
        let _ = writeln!(
            text,
            "  - {}: used_percent={} used={} limit={} resets_at={} window_minutes={}",
            window.kind,
            dashed(window.used_percent),
            dashed(window.used),
            dashed(window.limit),
            dashed(window.resets_at.as_deref()),
            dashed(window.window_minutes),
        );
    }
    text
}

/// Render the report as JSON.
pub fn render_json(report: &RedactedProbeReport) -> serde_json::Result<String> {
    serde_json::to_string_pretty(report)
}

/// Render an optional value for the text report, `-` when absent.
fn dashed<T: std::fmt::Display>(value: Option<T>) -> String {
    value
        .map(|value| value.to_string())
        .unwrap_or_else(|| "-".to_owned())
}

/// Probe one provider with an injected transport.
///
/// The refusals come first: the environment flag, then the provider lookup, both
/// before a credential is read or a request could be made.
///
/// The parameter list is the contract's signature, so it stays explicit.
#[allow(clippy::too_many_arguments)]
pub fn run_live_probe_with<T: LimitsTransport>(
    provider_id: &str,
    env: &BTreeMap<String, String>,
    credentials: &CredentialService,
    transport: T,
    ticket_seed: u64,
    now_ms: i64,
    meta: &ProviderMeta,
) -> Result<RedactedProbeReport, LiveProbeError> {
    let provider = resolve_provider(provider_id, env)?;
    // `(*credentials).clone()` is the handle clone that shares the one worker;
    // `Arc` only satisfies the collector's ownership.
    let owned: Arc<CredentialService> = Arc::new((*credentials).clone());
    let collector = LimitsCollector::new(
        owned,
        Arc::new(transport),
        CredentialTickets::new(ticket_seed),
    );
    // A live probe reads one provider's accounts and reports the first row: it
    // is a developer diagnosing one credential, not a full refresh. It is
    // flagged so the provider avoids any extra write the flag must skip.
    let settings = ProviderProbeSettings {
        now_ms,
        is_live_probe: true,
        ..ProviderProbeSettings::default()
    };
    let cancel = std::sync::atomic::AtomicBool::new(false);
    let attempt = collector
        .probe_all(
            ProbeTarget { provider },
            ProbeDeadline::default_for(1),
            meta,
            &settings,
            &cancel,
        )
        .into_iter()
        .next()
        .unwrap_or_else(|| {
            super::providers::failure(
                provider.id(),
                LimitStatus::Unavailable,
                provider.credential_lane().source,
                meta,
            )
        });
    let mut report = redact_attempt(&attempt, provider);
    // A probe happened at `now_ms`, so an attempt without an instant is reported
    // as that one rather than as undated.
    if report.updated_at.is_none() {
        report.updated_at = instant_text(now_ms);
    }
    Ok(report)
}

/// Probe one provider for real, under the environment guard.
///
/// Both refusals happen before the keyring worker is started or a transport is
/// constructed, so a disabled flag or a typo in the provider name costs no IO.
pub fn run_live_probe(
    provider_id: &str,
    env: &BTreeMap<String, String>,
) -> Result<RedactedProbeReport, LiveProbeError> {
    // Resolve both refusals up front, so a disabled flag or an unknown provider
    // never starts the keyring worker or builds a transport.
    resolve_provider(provider_id, env)?;
    let credentials =
        CredentialService::start().map_err(|_| LiveProbeError::CredentialUnavailable)?;
    let outcome = run_live_probe_with(
        provider_id,
        env,
        &credentials,
        HttpsTransport,
        0,
        now_ms(),
        &ProviderMeta::default(),
    );
    let _ = credentials.shutdown();
    outcome
}

/// The two refusals, in the documented order: the environment flag first, then
/// the provider lookup. Shared so both entry points refuse identically.
fn resolve_provider(
    provider_id: &str,
    env: &BTreeMap<String, String>,
) -> Result<&'static dyn LimitProvider, LiveProbeError> {
    if !is_live_probe_enabled(env) {
        return Err(LiveProbeError::EnvDisabled);
    }
    ProviderRegistry::registry()
        .get(provider_id)
        .ok_or_else(|| LiveProbeError::UnknownProvider(provider_id.to_owned()))
}

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_millis() as i64)
        .unwrap_or(0)
}

fn instant_text(now_ms: i64) -> Option<String> {
    chrono::DateTime::from_timestamp_millis(now_ms)
        .map(|instant| instant.to_rfc3339_opts(chrono::SecondsFormat::Millis, true))
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    use super::*;
    use crate::credentials::{
        CredentialMaterial, CredentialService, TestCredentialStore, stable_credential_id,
    };
    use crate::limits::provider::LimitSource;
    use crate::limits::status::LimitStatus;
    use crate::limits::transport::{
        HttpRequest, ProbeEndpoint, ProbeResponse, RecordedTransport, TransportFailure,
    };

    const CANARY_TOKEN: &str = "canary-bearer-token-0a1b2c";
    const NOW_MS: i64 = 1_794_744_000_000;

    /// A transport that counts calls and always fails, so "no request" is
    /// provable without a recording.
    #[derive(Clone, Debug, Default)]
    struct CountingTransport {
        calls: Arc<AtomicUsize>,
    }

    impl CountingTransport {
        fn calls(&self) -> usize {
            self.calls.load(Ordering::SeqCst)
        }
    }

    impl LimitsTransport for CountingTransport {
        fn fetch(
            &self,
            _endpoint: &ProbeEndpoint,
            _token: &str,
            _deadline: Duration,
        ) -> Result<ProbeResponse, TransportFailure> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            Err(TransportFailure::Unreachable)
        }

        fn request(
            &self,
            _request: &HttpRequest,
            _deadline: Duration,
        ) -> Result<ProbeResponse, TransportFailure> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            Err(TransportFailure::Unreachable)
        }
    }

    fn env_flag(value: Option<&str>) -> BTreeMap<String, String> {
        let mut env = BTreeMap::new();
        if let Some(value) = value {
            env.insert(LIVE_PROBE_ENV.to_owned(), value.to_owned());
        }
        env
    }

    fn meta() -> ProviderMeta {
        ProviderMeta {
            account_key: "canary-account-key".to_owned(),
            account_label: "Canary Label".to_owned(),
            account_name: "Canary Person".to_owned(),
            account_email: "canary@example.com".to_owned(),
            plan_label: "plus".to_owned(),
            updated_at: Some("2026-11-15T12:00:00Z".to_owned()),
            source: None,
        }
    }

    fn seeded_service(store: &TestCredentialStore) -> CredentialService {
        let service = CredentialService::start_test(store.clone()).expect("service");
        service
            .set(
                1,
                &stable_credential_id("claude-oauth"),
                CredentialMaterial::from_secret_bytes(CANARY_TOKEN.as_bytes().to_vec())
                    .expect("material"),
            )
            .expect("seed");
        service
    }

    #[test]
    fn only_the_exact_value_one_enables_a_probe() {
        for value in [None, Some(""), Some("0"), Some("true"), Some("YES")] {
            assert!(!is_live_probe_enabled(&env_flag(value)), "{value:?}");
        }
        assert!(is_live_probe_enabled(&env_flag(Some("1"))));
    }

    #[test]
    fn a_refused_probe_reads_no_credential_and_makes_no_request() {
        for value in [None, Some(""), Some("0")] {
            let store = TestCredentialStore::default();
            let service = seeded_service(&store);
            let transport = CountingTransport::default();
            let error = run_live_probe_with(
                "claude",
                &env_flag(value),
                &service,
                transport.clone(),
                2,
                NOW_MS,
                &meta(),
            )
            .unwrap_err();
            assert_eq!(error, LiveProbeError::EnvDisabled);
            assert_eq!(store.reads(), 0, "a refused probe read a credential");
            assert_eq!(transport.calls(), 0, "a refused probe fetched");
        }
    }

    #[test]
    fn an_unknown_provider_is_refused_before_any_read() {
        let store = TestCredentialStore::default();
        let service = seeded_service(&store);
        let transport = CountingTransport::default();
        let error = run_live_probe_with(
            "gemini",
            &env_flag(Some("1")),
            &service,
            transport.clone(),
            2,
            NOW_MS,
            &meta(),
        )
        .unwrap_err();
        assert_eq!(error, LiveProbeError::UnknownProvider("gemini".to_owned()));
        assert_eq!(store.reads(), 0, "an unknown provider read a credential");
        assert_eq!(transport.calls(), 0, "an unknown provider fetched");
    }

    #[test]
    fn the_real_entry_point_refuses_before_it_could_open_a_keyring() {
        // Neither refusal starts the credential worker or builds a transport,
        // which is what makes this testable without a keyring or a network.
        for value in [None, Some(""), Some("0")] {
            assert_eq!(
                run_live_probe("claude", &env_flag(value)).unwrap_err(),
                LiveProbeError::EnvDisabled,
                "flag {value:?}"
            );
        }
        assert_eq!(
            run_live_probe("gemini", &env_flag(Some("1"))).unwrap_err(),
            LiveProbeError::UnknownProvider("gemini".to_owned())
        );
    }

    #[test]
    fn every_error_message_names_the_opt_in_or_the_cause_without_a_secret() {
        let disabled = LiveProbeError::EnvDisabled.to_string();
        assert!(disabled.contains(LIVE_PROBE_ENV), "{disabled}");
        assert!(disabled.contains("=1"), "{disabled}");
        let unknown = LiveProbeError::UnknownProvider("gemini".to_owned()).to_string();
        assert!(unknown.contains("gemini"), "{unknown}");
        assert!(unknown.contains("unknown limits provider"), "{unknown}");
        // A provider the build *does* register is never named as unknown.
        for known in ["claude", "codex", "zai", "stepfun"] {
            assert!(!unknown.contains(known), "{unknown} named {known}");
        }
        let unavailable = LiveProbeError::CredentialUnavailable.to_string();
        assert!(unavailable.contains("credential storage"), "{unavailable}");
        for message in [disabled, unknown, unavailable] {
            assert!(!message.contains(CANARY_TOKEN), "{message}");
        }
    }

    #[test]
    fn a_probe_renders_without_a_token_credential_id_or_pii() {
        let store = TestCredentialStore::default();
        let service = seeded_service(&store);
        let body = serde_json::json!({
            "five_hour": { "utilization": 42.0, "resets_at": "2026-11-15T17:00:00Z" },
            "seven_day": { "utilization": 8.0 },
            "account_email": "canary@example.com",
            "raw_body": "RAW-FIXTURE-TEXT"
        })
        .to_string();
        let transport = RecordedTransport::new(vec![(200, body)]);
        let report = run_live_probe_with(
            "claude",
            &env_flag(Some("1")),
            &service,
            transport,
            2,
            NOW_MS,
            &meta(),
        )
        .expect("probe");

        assert_eq!(report.provider, "claude");
        assert_eq!(report.credential_lane, "oauth");
        assert_eq!(report.status, "ok");
        assert_eq!(report.source, "oauth");
        assert_eq!(report.account, "[redacted]");
        assert_eq!(report.plan_label.as_deref(), Some("plus"));
        assert_eq!(report.windows.len(), 2);
        assert_eq!(report.windows[0].kind, "session");
        assert_eq!(report.windows[0].used_percent, Some(42.0));

        let credential_id = stable_credential_id("claude-oauth");
        let text = render_text(&report);
        let json = render_json(&report).expect("json");
        // The report names exactly the fields the contract allows, and no more.
        let value: serde_json::Value = serde_json::from_str(&json).expect("json object");
        for field in [
            "provider",
            "credential_lane",
            "status",
            "source",
            "updated_at",
            "account",
            "plan_label",
            "windows",
        ] {
            assert!(value.get(field).is_some(), "missing field {field}");
        }
        for field in [
            "used_percent",
            "used",
            "limit",
            "resets_at",
            "window_minutes",
            "kind",
        ] {
            assert!(
                value["windows"][0].get(field).is_some(),
                "missing window field {field}"
            );
        }
        for forbidden in [
            CANARY_TOKEN,
            credential_id.as_str(),
            "canary@example.com",
            "Canary Person",
            "canary-account-key",
            "Canary Label",
            "RAW-FIXTURE-TEXT",
            "raw_body",
            "authorization",
        ] {
            assert!(
                !text.contains(forbidden),
                "text leaked {forbidden}:\n{text}"
            );
            assert!(
                !json.contains(forbidden),
                "json leaked {forbidden}:\n{json}"
            );
        }
    }

    #[test]
    fn a_plan_label_with_an_address_or_key_prefix_is_dropped() {
        let provider = ProviderRegistry::registry().get("claude").expect("claude");
        for label in ["canary@example.com", "sk-live-plan", "", "   "] {
            let mut row = crate::limits::provider::LimitsProvider::new(
                "claude",
                LimitStatus::Ok,
                LimitSource::Oauth,
            );
            row.plan_label = label.to_owned();
            assert_eq!(
                redact_attempt(&Attempt::new(row), provider).plan_label,
                None,
                "label {label:?}"
            );
        }
        let mut row = crate::limits::provider::LimitsProvider::new(
            "claude",
            LimitStatus::Ok,
            LimitSource::Oauth,
        );
        row.plan_label = " Pro ".to_owned();
        assert_eq!(
            redact_attempt(&Attempt::new(row), provider)
                .plan_label
                .as_deref(),
            Some("Pro")
        );
    }

    #[test]
    fn a_volcengine_key_or_stepfun_cookie_is_never_a_plan_label() {
        let provider = ProviderRegistry::registry()
            .get("volcengine")
            .expect("volcengine");
        for label in [
            "AKLTcanaryAccessKey0a1b2c",
            "aklt-lowercase",
            "Oasis-Token=secret",
        ] {
            let mut row = crate::limits::provider::LimitsProvider::new(
                "volcengine",
                LimitStatus::Ok,
                LimitSource::Api,
            );
            row.plan_label = label.to_owned();
            assert_eq!(
                redact_attempt(&Attempt::new(row), provider).plan_label,
                None,
                "label {label:?}"
            );
        }
    }

    #[test]
    fn openrouter_volcengine_and_stepfun_rows_never_leak_a_secret() {
        // Each of the new providers answers with a payload that carries only
        // quota, but the report must still prove no header value, token, or key
        // reaches it, whatever a provider derived into the row.
        const OPENROUTER: &str = "openrouter-canary-key-0a1b2c";
        const VOLC_AK: &str = "AKLTcanaryAccessKey9f8e7d";
        const VOLC_SK: &str = "volc-canary-secret-5c4d3e";
        const STEPFUN: &str = "stepfun-access-canary...stepfun-refresh-canary";

        type FixtureEntry<'a> = (&'a str, &'a str, u16, Vec<(&'a str, &'a str)>);
        let bodies: [FixtureEntry<'_>; 3] = [
            (
                "openrouter",
                openrouter_success(),
                200,
                vec![("providers/openrouter/apiKey", OPENROUTER)],
            ),
            (
                "volcengine",
                r#"{"Result":{"Status":"ok","PlanName":"Coding Pro","QuotaUsage":[{"Level":"session","Percent":25}]}}"#,
                200,
                vec![
                    ("providers/volcengine/accessKeyId", VOLC_AK),
                    ("providers/volcengine/secretAccessKey", VOLC_SK),
                ],
            ),
            (
                "stepfun",
                r#"{"status":1,"five_hour_usage_left_rate":0.75,"weekly_usage_left_rate":0.4,"five_hour_usage_reset_time":1794744000,"weekly_usage_reset_time":1795348800}"#,
                200,
                vec![("providers/stepfun/token", STEPFUN)],
            ),
        ];

        for (provider_id, body, status, credentials) in bodies {
            let store = TestCredentialStore::default();
            let service = CredentialService::start_test(store).expect("service");
            let mut generation = 1;
            for (logical, secret) in &credentials {
                service
                    .set(
                        generation,
                        &stable_credential_id(logical),
                        CredentialMaterial::from_secret_bytes(secret.as_bytes().to_vec())
                            .expect("material"),
                    )
                    .expect("seed");
                generation += 1;
            }
            // OpenRouter asks twice (`/key` and `/credits`); the extra recording
            // keeps both endpoints answering.
            let transport = RecordedTransport::new(vec![
                (status, body.to_owned()),
                (status, body.to_owned()),
                (status, body.to_owned()),
            ]);
            let report = run_live_probe_with(
                provider_id,
                &env_flag(Some("1")),
                &service,
                transport,
                generation,
                NOW_MS,
                &ProviderMeta::default(),
            )
            .expect("probe");
            assert_eq!(report.provider, provider_id);
            let text = render_text(&report);
            let json = render_json(&report).expect("json");
            for secret in credentials.iter().map(|(_, secret)| *secret) {
                assert!(
                    !text.contains(secret) && !json.contains(secret),
                    "{provider_id} leaked a secret"
                );
            }
            for forbidden in ["authorization", "Bearer", "cookie", "AKLT"] {
                assert!(
                    !text.contains(forbidden) && !json.contains(forbidden),
                    "{provider_id} leaked {forbidden}"
                );
            }
        }
    }

    fn openrouter_success() -> &'static str {
        r#"{"data":{"limit":20,"limit_reset":"monthly","limit_remaining":12.5,"usage":7.5,"usage_monthly":7.5,"is_free_tier":false,"total_credits":20,"total_usage":7.5}}"#
    }
}
