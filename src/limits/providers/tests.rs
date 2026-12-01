//! Provider mapping tests.
//!
//! Every payload here is a fixture: a hand-built representation of the documented
//! wire contract, not a capture from a live account. Spec §5 states which claims
//! these tests do and do not support.

use std::time::Duration;

use serde_json::{Value, json};

use super::*;
use crate::limits::transport::RecordedTransport;
use crate::limits::window::WindowKind;

fn meta() -> ProviderMeta {
    ProviderMeta {
        account_key: "account-1".to_owned(),
        account_label: "Primary".to_owned(),
        updated_at: Some("2026-11-15T12:00:00Z".to_owned()),
        ..ProviderMeta::default()
    }
}

#[test]
fn claude_maps_the_session_and_weekly_windows() {
    let usage = json!({
        "five_hour": { "utilization": 42.5, "resets_at": "2026-11-15T17:00:00Z" },
        "seven_day": { "utilization": 12.0, "resets_at": "2026-11-20T00:00:00Z" }
    });
    let attempt = claude_from_usage(&usage, &meta()).expect("attempt");
    assert_eq!(attempt.provider.provider, "claude");
    assert_eq!(attempt.provider.status, LimitStatus::Ok);
    assert_eq!(attempt.provider.windows.len(), 2);
    let session = &attempt.provider.windows[0];
    assert_eq!(session.kind, WindowKind::Session);
    assert_eq!(session.used_percent, Some(42.5));
    assert_eq!(session.remaining_percent(), Some(57.5));
    assert_eq!(session.resets_at.as_deref(), Some("2026-11-15T17:00:00Z"));
    assert_eq!(attempt.provider.windows[1].kind, WindowKind::Weekly);
}

#[test]
fn claude_accepts_the_camel_case_spellings() {
    let usage = json!({ "fiveHour": { "percent": 10.0 }, "sevenDay": { "percent": 20.0 } });
    let attempt = claude_from_usage(&usage, &meta()).expect("attempt");
    assert_eq!(attempt.provider.windows.len(), 2);
    assert_eq!(attempt.provider.windows[0].used_percent, Some(10.0));
}

#[test]
fn claude_derives_percent_from_used_and_limit() {
    let usage = json!({ "five_hour": { "used": 25, "limit": 200 } });
    let attempt = claude_from_usage(&usage, &meta()).expect("attempt");
    assert_eq!(attempt.provider.windows[0].used_percent, Some(12.5));
}

#[test]
fn a_percentage_is_clamped_rather_than_displayed_raw() {
    let usage = json!({ "five_hour": { "utilization": 140.0 } });
    let attempt = claude_from_usage(&usage, &meta()).expect("attempt");
    assert_eq!(attempt.provider.windows[0].used_percent, Some(100.0));
}

#[test]
fn a_window_without_any_percentage_is_not_invented() {
    // No utilisation, and no used/limit pair to derive one from: the reference
    // refuses the window rather than rendering a zero bar.
    let usage = json!({ "five_hour": { "resets_at": "2026-11-15T17:00:00Z" } });
    assert!(claude_from_usage(&usage, &meta()).is_none());
}

#[test]
fn a_usage_payload_with_no_windows_yields_no_row() {
    assert!(claude_from_usage(&json!({}), &meta()).is_none());
    assert!(claude_from_usage(&json!({ "unexpected": true }), &meta()).is_none());
}

#[test]
fn a_non_rfc3339_reset_is_dropped_not_passed_through() {
    let usage = json!({ "five_hour": { "utilization": 5.0, "resets_at": "in 3 hours" } });
    let attempt = claude_from_usage(&usage, &meta()).expect("attempt");
    assert_eq!(attempt.provider.windows[0].resets_at, None);
}

#[test]
fn codex_maps_primary_and_secondary_to_session_and_weekly() {
    let payload = json!({
        "planType": "plus",
        "primary": { "usedPercent": 31.0, "resetsAt": "2026-11-15T15:00:00Z" },
        "secondary": { "usedPercent": 8.0, "resetsAt": "2026-11-20T00:00:00Z" }
    });
    let attempt = codex_from_rate_limits(&payload, &meta()).expect("attempt");
    assert_eq!(attempt.provider.provider, "codex");
    assert_eq!(attempt.provider.plan_label, "plus");
    assert_eq!(attempt.provider.windows[0].kind, WindowKind::Session);
    assert_eq!(attempt.provider.windows[1].kind, WindowKind::Weekly);
    assert_eq!(attempt.provider.windows[0].used_percent, Some(31.0));
}

#[test]
fn codex_reads_the_cadence_from_the_declared_duration() {
    // A 24-hour primary is daily, not a session: the duration outranks the slot.
    let payload = json!({
        "primary": { "usedPercent": 5.0, "windowDurationMins": 1440 },
        "secondary": { "usedPercent": 6.0, "windowDurationMins": 10080 }
    });
    let attempt = codex_from_rate_limits(&payload, &meta()).expect("attempt");
    assert_eq!(attempt.provider.windows[0].kind, WindowKind::Daily);
    assert_eq!(attempt.provider.windows[0].window_minutes, Some(1440));
    assert_eq!(attempt.provider.windows[1].kind, WindowKind::Weekly);
}

#[test]
fn codex_reads_a_duration_in_seconds() {
    let payload = json!({ "primary": { "usedPercent": 5.0, "limitWindowSeconds": 300 } });
    let attempt = codex_from_rate_limits(&payload, &meta()).expect("attempt");
    assert_eq!(attempt.provider.windows[0].kind, WindowKind::Session);
    assert_eq!(attempt.provider.windows[0].window_minutes, Some(5));
}

#[test]
fn a_monthly_codex_quota_is_a_billing_window() {
    let payload = json!({ "primary": { "usedPercent": 5.0, "windowDurationMins": 43200 } });
    let attempt = codex_from_rate_limits(&payload, &meta()).expect("attempt");
    assert_eq!(attempt.provider.windows[0].kind, WindowKind::Billing);
}

#[test]
fn codex_ignores_the_named_bucket_side_channel() {
    // `rateLimitsByLimitId` only adds buckets beside a canonical quota, and the
    // lane that produces it is out of scope; it must not fabricate windows.
    let payload = json!({
        "rateLimitsByLimitId": { "codex": { "primary": { "usedPercent": 90.0 } } }
    });
    assert!(codex_from_rate_limits(&payload, &meta()).is_none());
}

#[test]
fn the_source_defaults_to_oauth_and_is_never_guessed() {
    let attempt = claude_from_usage(&json!({ "five_hour": { "utilization": 1.0 } }), &meta())
        .expect("attempt");
    assert_eq!(attempt.provider.source, LimitSource::Oauth);
}

#[test]
fn a_failure_row_carries_no_windows() {
    let attempt = failure(
        "claude",
        LimitStatus::Unauthorized,
        LimitSource::Oauth,
        &meta(),
    );
    assert!(attempt.provider.windows.is_empty());
    assert_eq!(attempt.provider.status, LimitStatus::Unauthorized);
    assert_eq!(attempt.provider.account_key, "account-1");
}

#[test]
fn default_meta_never_erases_a_provider_derived_identity() {
    // A provider that names its own account and plan keeps them when the caller
    // passes an empty meta: `ProviderMeta::default()` means "nothing to merge",
    // not "clear".
    let mut row = LimitsProvider::new("deepseek", LimitStatus::Ok, LimitSource::Api);
    row.account_key = "provider-key".to_owned();
    row.account_label = "Pay-as-you-go".to_owned();
    row.plan_label = "Plan".to_owned();
    let applied = ProviderMeta::default().apply(row);
    assert_eq!(applied.account_key, "provider-key");
    assert_eq!(applied.account_label, "Pay-as-you-go");
    assert_eq!(applied.plan_label, "Plan");
    assert_eq!(applied.source, LimitSource::Api);
}

#[test]
fn a_non_empty_meta_field_still_overwrites_the_row() {
    let row = LimitsProvider::new("claude", LimitStatus::Ok, LimitSource::Oauth);
    let applied = ProviderMeta {
        account_key: "caller-key".to_owned(),
        account_label: "Caller".to_owned(),
        plan_label: "Pro".to_owned(),
        updated_at: Some("2026-11-15T12:00:00Z".to_owned()),
        ..ProviderMeta::default()
    }
    .apply(row);
    assert_eq!(applied.account_key, "caller-key");
    assert_eq!(applied.account_label, "Caller");
    assert_eq!(applied.plan_label, "Pro");
    assert_eq!(applied.updated_at.as_deref(), Some("2026-11-15T12:00:00Z"));
}

#[test]
fn a_row_never_carries_a_credential() {
    let attempt = claude_from_usage(&json!({ "five_hour": { "utilization": 1.0 } }), &meta())
        .expect("attempt");
    let rendered = serde_json::to_string(&attempt.provider).expect("json");
    for forbidden in ["Bearer ", "access_token", "refresh_token", "sk-"] {
        assert!(!rendered.contains(forbidden), "row leaked {forbidden}");
    }
}

#[test]
fn a_pasted_header_is_split_into_valid_cookie_pairs_only() {
    let pairs = cookie_pairs("a=1; b=2;  c=3");
    assert_eq!(pairs.len(), 3);
    assert_eq!(pairs[1].name, "b");
    assert_eq!(pairs[1].value, "2");
    // A leading `Cookie:` label is accepted, since that is what DevTools copies.
    assert_eq!(cookie_pairs("Cookie: a=1; b=2").len(), 2);
    // A control character means a mangled paste, not a session: the whole
    // header is rejected rather than half-forwarded.
    assert!(cookie_pairs("a=1; b=\u{7}evil").is_empty());
    assert!(cookie_pairs("a=1\r\nX-Attack: 1").is_empty());
    // A pair with no `=` is not a cookie, and rejects the header.
    assert!(cookie_pairs("a=1; junk").is_empty());
    assert!(cookie_pairs("").is_empty());
}

#[test]
fn only_the_named_cookies_survive_and_a_required_one_must_be_present() {
    let pairs = filter_cookie_header(
        "zed.session=abc; _ga=drop; __cf_bm=keep",
        &["zed.session", "__cf_bm"],
        &["zed.session"],
    );
    assert_eq!(cookie_header(&pairs), "zed.session=abc; __cf_bm=keep");
    // Without the namespaced session cookie the header is not a session for
    // this lane, so nothing survives.
    assert!(
        filter_cookie_header("_ga=drop; other=1", &["zed.session"], &["zed.session"]).is_empty()
    );
    // Names are matched case-insensitively, values are preserved verbatim.
    assert_eq!(cookie_value(&pairs, "ZED.SESSION"), Some("abc"));
}

#[test]
fn a_header_secret_with_a_line_break_is_refused_not_trimmed() {
    assert_eq!(header_safe_secret("  'token'  "), "token");
    assert_eq!(header_safe_secret("token\r\nX: 1"), "");
    assert_eq!(header_safe_secret("token\n"), "");
}

#[test]
fn an_instant_accepts_epoch_seconds_millis_and_strings() {
    assert_eq!(
        instant_from_value(&json!(1_794_744_000_u64)).as_deref(),
        Some("2026-11-15T12:00:00.000Z")
    );
    assert_eq!(
        instant_from_value(&json!("1794744000")).as_deref(),
        Some("2026-11-15T12:00:00.000Z")
    );
    assert_eq!(
        instant_from_value(&json!("2026-11-15T12:00:00Z")).as_deref(),
        Some("2026-11-15T12:00:00.000Z")
    );
    // A non-positive epoch is not a date.
    assert_eq!(instant_from_value(&json!(0)), None);
    assert_eq!(instant_from_value(&json!("not a date")), None);
}

fn registered() -> Vec<&'static dyn LimitProvider> {
    ProviderRegistry::registry().all().to_vec()
}

fn success_fixture(provider: &dyn LimitProvider) -> &'static ProviderFixture {
    provider
        .fixtures()
        .iter()
        .find(|fixture| fixture.name == "success")
        .expect("a success fixture")
}

#[test]
fn registry_ids_follow_the_upstream_catalog_order() {
    const CATALOG: &str = include_str!("../../../assets/catalog.json");
    let catalog: Value = serde_json::from_str(CATALOG).expect("catalog");
    let upstream: Vec<&str> = catalog["providers"]
        .as_array()
        .expect("providers")
        .iter()
        .filter_map(|entry| entry["id"].as_str())
        .collect();
    let registered = ProviderRegistry::registry().ids();
    let expected: Vec<&str> = upstream
        .into_iter()
        .filter(|id| registered.iter().any(|known| known == id))
        .collect();
    assert_eq!(registered, expected, "registry drifted from the catalog");
    assert_eq!(
        registered,
        vec![
            "claude",
            "codex",
            "opencode",
            "cursor",
            "antigravity",
            "cline",
            "factory",
            "kimi",
            "grok",
            "copilot",
            "zed",
            "commandcode",
            "mimo",
            "muse",
            "zai",
            "zaiteam",
            "kiro",
            "workbuddy",
            "qoder",
            "deepseek",
            "devin",
            "minimax",
            "mistral",
            "typesafe",
            "openrouter",
            "volcengine",
            "ollama",
            "trae",
            "alibaba",
            "stepfun",
            "notion",
            "manus",
            "hark",
            "opendesign",
            "thirdparty",
        ]
    );
}

/// Every catalog id this build registers, in catalog order.
const ALL_IDS: [&str; 35] = [
    "claude",
    "codex",
    "opencode",
    "cursor",
    "antigravity",
    "cline",
    "factory",
    "kimi",
    "grok",
    "copilot",
    "zed",
    "commandcode",
    "mimo",
    "muse",
    "zai",
    "zaiteam",
    "kiro",
    "workbuddy",
    "qoder",
    "deepseek",
    "devin",
    "minimax",
    "mistral",
    "typesafe",
    "openrouter",
    "volcengine",
    "ollama",
    "trae",
    "alibaba",
    "stepfun",
    "notion",
    "manus",
    "hark",
    "opendesign",
    "thirdparty",
];

#[test]
fn the_registry_resolves_known_providers_and_refuses_unknown_ones() {
    let registry = ProviderRegistry::registry();
    for id in ALL_IDS {
        assert_eq!(registry.get(id).map(|p| p.id()), Some(id), "{id}");
    }
    assert!(registry.get("unknown").is_none());
    assert_eq!(registry.all().len(), ALL_IDS.len());
}

#[test]
fn each_provider_names_its_catalog_id_lane_and_endpoint() {
    for provider in registered() {
        assert_eq!(provider.endpoint().provider, provider.id());
        let lane = provider.credential_lane();
        match provider.id() {
            "claude" | "codex" | "antigravity" => assert_eq!(lane.source, LimitSource::Oauth),
            "mistral" | "stepfun" | "cursor" | "mimo" | "hark" | "grok" | "zed" | "commandcode"
            | "muse" | "qoder" | "typesafe" | "opendesign" | "notion" | "manus" | "devin"
            | "alibaba" => assert_eq!(lane.source, LimitSource::Web),
            "kiro" => assert_eq!(lane.source, LimitSource::Cli),
            other => assert_eq!(lane.source, LimitSource::Api, "{other}"),
        }
        assert_eq!(
            lane.credential_id(provider.id()),
            provider.endpoint().credential_id(),
            "{} lane and endpoint disagree",
            provider.id()
        );
    }
}

#[test]
fn every_provider_probes_through_the_injected_transport() {
    for provider in registered() {
        let fixture = success_fixture(provider);
        let transport = RecordedTransport::new(vec![(fixture.status, fixture.body.to_owned())]);
        let response = provider
            .probe(&transport, "test-token", Duration::from_secs(1))
            .expect("recorded response");
        assert_eq!(response.status, 200);
        assert!(response.is_success());
    }
}

#[test]
fn every_recorded_fixture_maps_to_its_expected_status() {
    for provider in registered() {
        let fixtures = provider.fixtures();
        assert!(
            fixtures.iter().any(|fixture| fixture.name == "success"),
            "{} has no success fixture",
            provider.id()
        );
        assert!(
            fixtures.iter().any(|fixture| fixture.status >= 400),
            "{} has no error fixture",
            provider.id()
        );

        for fixture in fixtures {
            let transport = RecordedTransport::new(vec![(fixture.status, fixture.body.to_owned())]);
            let response = provider
                .probe(&transport, "test-token", Duration::from_secs(1))
                .expect("recorded response");
            let status = if response.is_success() {
                // A body that is not JSON (Mistral's Flight stream) is handed to
                // `normalize` as the string it is; every other provider's payload
                // is JSON.
                let payload: Value = serde_json::from_str(&response.body)
                    .unwrap_or_else(|_| Value::String(response.body.clone()));
                provider
                    .normalize(&payload, &meta())
                    .map(|attempt| attempt.provider.status)
                    .unwrap_or(LimitStatus::Unavailable)
            } else {
                response.failure_status()
            };
            assert_eq!(
                status.carries_quota(),
                fixture.name == "success",
                "{} fixture {} mapped to {status:?}",
                provider.id(),
                fixture.name
            );
        }
    }
}
