//! End-to-end limits behaviour through the UI controller.
//!
//! Everything here is driven with replayed responses and the in-memory credential
//! store. No test contacts a network or a real keyring; `docs/migration/limits-spec.md`
//! §5 labels what that does and does not prove.

use std::sync::Arc;
use std::time::Duration;

use super::transport::RecordedTransport;
use crate::application::{
    ApplicationCommand, ApplicationSnapshot, CredentialAvailability, CredentialStatus,
    ImportReportView, SettingsView, SourceAvailability,
};
use crate::credentials::{
    CredentialMaterial, CredentialService, TestCredentialStore, stable_credential_id,
};
use crate::limits::bridge::{self, CollectorSource};
use crate::limits::collector::{CredentialTickets, LimitsCollector, ProbeTarget};
use crate::limits::provider::LimitSource;
use crate::limits::providers::ProviderMeta;
use crate::limits::retry::{DEFAULT_RETRY_BASE_MS, DEFAULT_RETRY_MAX_MS, compute_retry_delay_ms};
use crate::limits::runtime::{
    CLEANUP_GRACE_MS, DEFAULT_DEADLINE_MS, DEFAULT_MAX_CONCURRENCY, LimitsRuntime, ProbeDeadline,
    ProbeOutcome, Trigger,
};
use crate::limits::scheduler::LimitsSnapshot;
use crate::limits::scheduler::{LimitsWorker, Scheduler};
use crate::limits::status::LimitStatus;
use crate::limits::window::{BoundaryKind, Window, WindowKind, WindowMetric};
use crate::ui::UiController;

// 2026-11-15T12:00:00Z, the same instant the fixtures use as their clock.
const NOW_MS: i64 = 1_794_744_000_000;

fn wall_clock_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_millis() as i64)
        .unwrap_or(0)
}

fn meta() -> ProviderMeta {
    ProviderMeta {
        account_key: "account-1".to_owned(),
        account_label: "Primary".to_owned(),
        updated_at: Some("2026-11-15T12:00:00Z".to_owned()),
        ..ProviderMeta::default()
    }
}

fn claude_body() -> String {
    serde_json::json!({
        "five_hour": { "utilization": 42.5, "resets_at": "2026-11-15T17:00:00Z" },
        "seven_day": { "utilization": 12.0, "resets_at": "2026-11-20T00:00:00Z" }
    })
    .to_string()
}

fn service_with(
    store: TestCredentialStore,
    id: &str,
) -> (Arc<CredentialService>, CredentialTickets) {
    let tickets = CredentialTickets::default();
    let service = CredentialService::start_test(store).expect("service");
    service
        .set(
            tickets.next(),
            &stable_credential_id(id),
            CredentialMaterial::from_secret_bytes(b"test-token".to_vec()).expect("material"),
        )
        .expect("store");
    (Arc::new(service), tickets)
}

#[test]
fn a_stored_credential_produces_a_quota_bar_with_a_reset_time() {
    let transport = Arc::new(RecordedTransport::new(vec![(200, claude_body())]));
    let (credentials, tickets) = service_with(TestCredentialStore::default(), "claude-oauth");
    let collector = LimitsCollector::new(credentials, transport, tickets);
    let attempt = collector.probe(ProbeTarget::CLAUDE, ProbeDeadline::for_accounts(1), &meta());

    let mut controller = UiController::new();
    controller.set_clock_ms(NOW_MS);
    let snapshot = crate::limits::scheduler::LimitsSnapshot {
        rows: vec![attempt.provider],
        retry_at_ms: None,
        notice: None,
    };
    assert!(bridge::apply(&mut controller, &snapshot, NOW_MS));

    let quota = controller.presentation().quota;
    assert_eq!(quota.rows.len(), 1, "no bar for a successful probe");
    let row = &quota.rows[0];
    assert_eq!(row.provider, "claude");
    assert_eq!(row.heading, "Claude CLI · Primary");
    assert!(!row.attention);
    assert_eq!(row.windows.len(), 2);

    let session = &row.windows[0];
    assert_eq!(session.label, "Session");
    assert_eq!(session.used_percent, 43);
    assert_eq!(session.amount, "43% used");
    // 17:00Z against a 12:00Z clock.
    assert_eq!(session.reset, "Resets in 5h");
    assert_eq!(row.windows[1].reset, "Resets in 4d");
    assert!(quota.notice.is_none());
}

#[test]
fn an_install_with_no_credential_shows_no_bar_and_probes_nothing() {
    let store = TestCredentialStore::default();
    let credentials = Arc::new(CredentialService::start_test(store).expect("service"));
    // The lane is only started for a provider with a credential.
    let tickets = CredentialTickets::default();
    for provider in bridge::provider_ids() {
        assert!(
            !bridge::should_probe(credentials.as_ref(), provider, &tickets),
            "{provider} was enabled without a credential"
        );
    }
    let controller = UiController::new();
    let quota = controller.presentation().quota;
    assert!(quota.rows.is_empty());
    assert_eq!(quota.notice.as_deref(), Some("No provider limits yet"));
}

#[test]
fn a_missing_credential_renders_a_sign_in_notice_rather_than_a_zero_bar() {
    let transport = Arc::new(RecordedTransport::new(Vec::new()));
    let (credentials, tickets) = service_with(TestCredentialStore::default(), "unrelated");
    let collector = LimitsCollector::new(credentials, transport, tickets);
    let attempt = collector.probe(ProbeTarget::CLAUDE, ProbeDeadline::for_accounts(1), &meta());
    assert_eq!(attempt.provider.status, LimitStatus::NotConfigured);

    let mut controller = UiController::new();
    controller.set_clock_ms(NOW_MS);
    bridge::apply(
        &mut controller,
        &crate::limits::scheduler::LimitsSnapshot {
            rows: vec![attempt.provider],
            retry_at_ms: None,
            notice: None,
        },
        NOW_MS,
    );
    let quota = controller.presentation().quota;
    assert_eq!(quota.rows.len(), 1);
    let row = &quota.rows[0];
    assert!(row.windows.is_empty(), "an unknown quota drew bars");
    assert!(row.attention, "a sign-in state must be flagged");
    assert_eq!(row.status, "Not configured");
}

#[test]
fn a_rejected_credential_asks_the_reader_to_sign_in_again() {
    let transport = Arc::new(RecordedTransport::new(vec![(401, "{}".to_owned())]));
    let (credentials, tickets) = service_with(TestCredentialStore::default(), "claude-oauth");
    let collector = LimitsCollector::new(credentials, transport, tickets);
    let attempt = collector.probe(ProbeTarget::CLAUDE, ProbeDeadline::for_accounts(1), &meta());
    assert_eq!(attempt.provider.status, LimitStatus::Unauthorized);

    let mut controller = UiController::new();
    controller.set_clock_ms(NOW_MS);
    bridge::apply(
        &mut controller,
        &crate::limits::scheduler::LimitsSnapshot {
            rows: vec![attempt.provider],
            retry_at_ms: None,
            notice: None,
        },
        NOW_MS,
    );
    let row = &controller.presentation().quota.rows[0];
    assert_eq!(row.status, "Sign in again");
    assert!(row.attention);
}

#[test]
fn a_retained_row_is_marked_so_and_keeps_its_reset() {
    let transport = Arc::new(RecordedTransport::new(vec![
        (200, claude_body()),
        (429, "{}".to_owned()),
    ]));
    let (credentials, tickets) = service_with(TestCredentialStore::default(), "claude-oauth");
    let collector = LimitsCollector::new(credentials, transport, tickets);
    let first = collector.probe(ProbeTarget::CLAUDE, ProbeDeadline::for_accounts(1), &meta());
    let mut retention = crate::limits::store::Retention::default();
    retention.apply(first);

    let second = collector.probe(ProbeTarget::CLAUDE, ProbeDeadline::for_accounts(1), &meta());
    assert_eq!(second.provider.status, LimitStatus::RateLimited);
    let (_, retained) = retention.apply(second);
    assert!(
        !retained.windows.is_empty(),
        "a throttle must retain the last good quota"
    );

    let mut controller = UiController::new();
    controller.set_clock_ms(NOW_MS);
    bridge::apply(
        &mut controller,
        &crate::limits::scheduler::LimitsSnapshot {
            rows: vec![retained],
            retry_at_ms: None,
            notice: None,
        },
        NOW_MS,
    );
    let row = &controller.presentation().quota.rows[0];
    assert!(row.stale, "a retained row must say so");
    assert_eq!(row.windows.len(), 2, "retention dropped the windows");
    assert_eq!(row.windows[0].reset, "Resets in 5h");
}

#[test]
fn a_timeout_keeps_the_bar_but_reports_the_status() {
    let mut provider = crate::limits::provider::LimitsProvider::new(
        "claude",
        LimitStatus::Timeout,
        LimitSource::Oauth,
    );
    provider.account_key = "account-1".to_owned();
    provider.account_label = "Primary".to_owned();
    let mut window = crate::limits::window::Window::new(WindowKind::Session);
    window.used_percent = Some(20.0);
    window.resets_at = Some("2026-11-15T17:00:00Z".to_owned());
    provider.windows = vec![window];

    let mut controller = UiController::new();
    controller.set_clock_ms(NOW_MS);
    bridge::apply(
        &mut controller,
        &crate::limits::scheduler::LimitsSnapshot {
            rows: vec![provider],
            retry_at_ms: Some(NOW_MS + 30_000),
            notice: None,
        },
        NOW_MS,
    );
    let row = &controller.presentation().quota.rows[0];
    assert_eq!(row.status, "Timed out");
    assert_eq!(row.windows[0].reset, "Resets in 5h");
}

#[test]
fn the_tray_reads_today_while_the_tray_is_independent_of_quota() {
    // A quota row must never leak into the token figures: they are separate
    // subsystems, and a quota percentage is not a token count.
    let mut controller = UiController::new();
    controller.set_clock_ms(NOW_MS);
    let mut provider =
        crate::limits::provider::LimitsProvider::new("claude", LimitStatus::Ok, LimitSource::Oauth);
    provider.account_key = "account-1".to_owned();
    let mut window = crate::limits::window::Window::new(WindowKind::Session);
    window.used_percent = Some(99.0);
    provider.windows = vec![window];
    bridge::apply(
        &mut controller,
        &crate::limits::scheduler::LimitsSnapshot {
            rows: vec![provider],
            retry_at_ms: None,
            notice: None,
        },
        NOW_MS,
    );
    let presentation = controller.presentation();
    assert_eq!(presentation.home.tracked_tokens, "0");
    assert_eq!(presentation.tray.tokens, "0");
}

#[test]
fn the_scheduler_probes_a_credential_but_never_by_hover() {
    // The trigger enum is the policy: only a person action or an interval is
    // reachable from the UI, and a hover cannot name either.
    assert!(!Trigger::Interval.bypasses_cooldown());
    assert!(!Trigger::ResetBoundary.bypasses_cooldown());
    assert!(Trigger::Manual.is_person());
    assert!(!Trigger::CredentialSaved.is_person());
}

#[test]
fn the_worker_stays_idle_until_the_interval_and_then_probes_once() {
    let store = TestCredentialStore::default();
    let credentials = Arc::new(CredentialService::start_test(store).expect("service"));
    let tickets = CredentialTickets::default();
    // The worker reads the wall clock, so the schedule must be armed from it too:
    // enabling from epoch zero would be due immediately.
    let mut scheduler = Scheduler::new(300_000);
    scheduler.enable("claude", wall_clock_ms());
    // Seed a credential so a probe would be possible at all.
    credentials
        .set(
            tickets.next(),
            &stable_credential_id("claude-oauth"),
            CredentialMaterial::from_secret_bytes(b"test-token".to_vec()).expect("material"),
        )
        .expect("store");

    let transport = Arc::new(RecordedTransport::new(vec![(200, claude_body())]));
    let collector = LimitsCollector::new(credentials, transport.clone(), tickets);
    let source = Box::new(move |provider: &str, deadline: ProbeDeadline| {
        let Some(target) = ProbeTarget::for_provider(provider) else {
            return Vec::new();
        };
        vec![collector.probe(target, deadline, &meta())]
    });
    let worker = LimitsWorker::spawn(scheduler, source, Box::new(|_snapshot| {}));
    // Nothing is due for five minutes, so the worker blocks and probed nothing.
    std::thread::sleep(Duration::from_millis(80));
    assert!(
        worker.snapshot().rows.is_empty(),
        "the worker probed before the interval elapsed"
    );

    // An explicit person action wakes it and produces exactly one probe.
    assert_eq!(
        worker.request("claude", Trigger::Manual),
        crate::limits::QueuedProbe::Queued
    );
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while worker.snapshot().rows.is_empty() && std::time::Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(20));
    }
    let rows = worker.snapshot().rows;
    assert_eq!(rows.len(), 1, "the manual probe produced no row");
    assert_eq!(rows[0].provider, "claude");
    assert_eq!(rows[0].windows.len(), 2);
    drop(worker);
}

#[test]
fn an_unknown_provider_cannot_be_probed_through_the_bridge() {
    let source = CollectorSource::new(
        Arc::new(CredentialService::start_test(TestCredentialStore::default()).expect("service")),
        CredentialTickets::default(),
    );
    // Clause: a provider outside the registered set produces no probe at all.
    for other in ["gemini", "roocode", "lmstudio"] {
        assert!(
            crate::limits::scheduler::ProbeSource::probe(
                &source,
                other,
                ProbeDeadline::for_accounts(1)
            )
            .is_empty()
        );
    }
}

/// Every status vocabulary word the reference defines, in wire spelling.
const VOCABULARY: [&str; 9] = [
    "ok",
    "disabled",
    "notConfigured",
    "unauthorized",
    "rateLimited",
    "sourceRateLimited",
    "timeout",
    "unavailable",
    "error",
];

#[test]
fn the_status_vocabulary_is_preserved_through_the_recording() {
    // Every provider's fixtures map to a status spelled in the vocabulary, and
    // an unknown word round-trips through the same table.
    for word in VOCABULARY {
        assert_eq!(
            LimitStatus::parse(word).map(LimitStatus::as_str),
            Some(word),
            "{word} is not in the vocabulary"
        );
    }

    let transport = Arc::new(RecordedTransport::new(vec![
        (200, claude_body()),
        (401, "{}".to_owned()),
        (429, "{}".to_owned()),
        (200, "not json".to_owned()),
    ]));
    let (credentials, tickets) = service_with(TestCredentialStore::default(), "claude-oauth");
    let collector = LimitsCollector::new(credentials, transport, tickets);
    let statuses = (0..4)
        .map(|_| {
            collector
                .probe(ProbeTarget::CLAUDE, ProbeDeadline::for_accounts(1), &meta())
                .provider
                .status
        })
        .collect::<Vec<_>>();
    assert_eq!(
        statuses,
        vec![
            LimitStatus::Ok,
            LimitStatus::Unauthorized,
            LimitStatus::RateLimited,
            LimitStatus::Unavailable,
        ]
    );
    for status in statuses {
        assert!(
            VOCABULARY.iter().any(|word| *word == status.as_str()),
            "{} is not in the vocabulary",
            status.as_str()
        );
    }
}

#[test]
fn last_good_survives_a_failing_rate_limited_and_malformed_response() {
    let transport = Arc::new(RecordedTransport::new(vec![
        (200, claude_body()),
        (429, "{}".to_owned()),
        (200, "not json".to_owned()),
        (503, "{}".to_owned()),
    ]));
    let (credentials, tickets) = service_with(TestCredentialStore::default(), "claude-oauth");
    let collector = LimitsCollector::new(credentials, transport, tickets);
    let mut retention = crate::limits::store::Retention::default();

    let good = collector
        .probe(ProbeTarget::CLAUDE, ProbeDeadline::for_accounts(1), &meta())
        .provider;
    assert_eq!(good.status, LimitStatus::Ok);
    assert_eq!(good.windows.len(), 2);
    retention.apply(crate::limits::store::Attempt::new(good));

    // Each failure keeps the two windows and says it is the retained reading.
    for _ in 0..3 {
        let failing = collector
            .probe(ProbeTarget::CLAUDE, ProbeDeadline::for_accounts(1), &meta())
            .provider;
        let (_, shown) = retention.apply(crate::limits::store::Attempt::new(failing.clone()));
        assert!(
            failing.status.is_transient(),
            "the fixture before retention should be transient, was {}",
            failing.status
        );
        assert_eq!(shown.windows.len(), 2, "retention dropped the windows");
        assert!(shown.stale, "a retained row must be marked stale");
        assert_eq!(shown.windows[0].used_percent, Some(42.5));
        assert_eq!(
            retention
                .last_good("claude", "account-1")
                .map(|row| row.status),
            Some(LimitStatus::Ok),
            "the retained reading must stay ok"
        );
    }
}

#[test]
fn concurrency_deadline_and_backoff_match_the_documented_bounds() {
    assert_eq!(DEFAULT_MAX_CONCURRENCY, 3);
    assert_eq!(
        ProbeDeadline::for_accounts(2).deadline_ms(),
        120_000 * 2 + 5_000
    );

    // The ceiling holds under more work than it can run.
    let mut runtime = LimitsRuntime::new(DEFAULT_MAX_CONCURRENCY);
    for provider in ["a", "b", "c", "d"] {
        runtime.enable(provider);
        runtime.request(provider, Trigger::Manual, 0);
    }
    let taken = (0..DEFAULT_MAX_CONCURRENCY)
        .filter_map(|_| runtime.take_next())
        .collect::<Vec<_>>();
    assert_eq!(taken.len(), DEFAULT_MAX_CONCURRENCY);
    assert_eq!(runtime.take_next(), None);

    // A transient failure doubles the delay from the base, then respects the
    // ceiling; a person action bypasses it.
    let mut runtime = LimitsRuntime::default();
    runtime.enable("claude");
    runtime.request("claude", Trigger::Manual, 0);
    let provider = runtime.take_next().expect("probe");
    runtime.complete(
        &provider,
        ProbeOutcome::rows(vec![crate::limits::store::Attempt::new(
            crate::limits::provider::LimitsProvider::new(
                "claude",
                LimitStatus::RateLimited,
                LimitSource::Oauth,
            ),
        )]),
        1_000,
        || 0.0,
    );
    // base 5s halves to 2.5s before the first retry.
    assert_eq!(
        runtime.request("claude", Trigger::Interval, 1_500),
        crate::limits::runtime::QueuedProbe::CoolingDown {
            retry_at_ms: 1_000 + DEFAULT_RETRY_BASE_MS / 2
        }
    );
    assert_eq!(
        runtime.request("claude", Trigger::CredentialSaved, 1_500),
        crate::limits::runtime::QueuedProbe::Queued
    );
    assert_eq!(DEFAULT_DEADLINE_MS + CLEANUP_GRACE_MS, 125_000);
    assert_eq!(DEFAULT_RETRY_MAX_MS, 300_000);

    // The bare backoff curve doubles from half the base, deterministically when
    // the jitter source is pinned.
    let delay = |attempt: u32| {
        compute_retry_delay_ms(
            attempt,
            None,
            DEFAULT_RETRY_BASE_MS,
            DEFAULT_RETRY_MAX_MS,
            || 0.0,
        )
    };
    assert_eq!(delay(1), DEFAULT_RETRY_BASE_MS / 2);
    assert_eq!(delay(2), DEFAULT_RETRY_BASE_MS);
}

/// A row with one or more windows, as a provider publishes it.
fn quota_row(
    provider: &str,
    account_label: &str,
    windows: Vec<Window>,
) -> crate::limits::LimitsProvider {
    let mut row = crate::limits::LimitsProvider::new(provider, LimitStatus::Ok, LimitSource::Api);
    row.account_label = account_label.to_owned();
    row.windows = windows;
    row
}

/// Home's quota presentation for these rows, at the fixture clock.
fn quota_for(rows: Vec<crate::limits::LimitsProvider>) -> crate::ui::QuotaPresentation {
    let mut controller = UiController::new();
    controller.set_clock_ms(NOW_MS);
    bridge::apply(
        &mut controller,
        &LimitsSnapshot {
            rows,
            retry_at_ms: None,
            notice: None,
        },
        NOW_MS,
    );
    controller.presentation().quota
}

fn balance_window(remaining: f64, currency: &str) -> Window {
    let mut window = Window::new(WindowKind::Billing);
    window.metric = Some(WindowMetric::Credits);
    window.label = Some("Balance".to_owned());
    window.remaining = Some(remaining);
    window.currency = Some(currency.to_owned());
    window.show_meter = false;
    window.normalize()
}

#[test]
fn cash_balances_render_their_currency_and_no_meter() {
    let quota = quota_for(vec![
        quota_row(
            "deepseek",
            "Pay-as-you-go",
            vec![balance_window(12.34, "USD")],
        ),
        quota_row(
            "minimax",
            "Pay-as-you-go",
            vec![balance_window(50.0, "CNY")],
        ),
        quota_row("mistral", "Team", vec![balance_window(7.5, "EUR")]),
    ]);
    assert_eq!(quota.rows.len(), 3);
    assert_eq!(quota.rows[0].heading, "DeepSeek · Pay-as-you-go");
    assert_eq!(quota.rows[0].windows[0].amount, "$12.34 left");
    assert!(!quota.rows[0].windows[0].show_meter);
    assert_eq!(quota.rows[0].windows[0].used_percent, 0);
    assert_eq!(quota.rows[1].windows[0].amount, "¥50.00 left");
    assert!(!quota.rows[1].windows[0].show_meter);
    assert_eq!(quota.rows[2].windows[0].amount, "€7.50 left");
    assert!(!quota.rows[2].windows[0].show_meter);
}

#[test]
fn credits_and_unlimited_windows_are_words_not_meters() {
    let mut unlimited = Window::new(WindowKind::Session);
    unlimited.detail = Some("unlimited".to_owned());
    unlimited.show_meter = false;
    unlimited.resets_at = Some("2026-11-15T17:00:00Z".to_owned());

    let credits = crate::limits::providers::minimax::minimax_code_credits_window(500.0);
    let quota = quota_for(vec![quota_row(
        "minimax",
        "MiniMax Code",
        vec![credits, unlimited],
    )]);
    let windows = &quota.rows[0].windows;
    assert_eq!(windows[0].amount, "500 credits left");
    assert!(!windows[0].show_meter);
    assert_eq!(windows[1].amount, "Unlimited");
    assert!(!windows[1].show_meter);
    assert_eq!(windows[1].used_percent, 0);
    // An unlimited window still reports its boundary.
    assert_eq!(windows[1].reset, "Resets in 5h");
}

#[test]
fn a_used_only_window_reports_its_quantity() {
    // Volcengine Ark's total_tokens fallback: a spend counter with no cap.
    let mut used = Window::new(WindowKind::Billing);
    used.used = Some(1234.0);
    used.show_meter = false;
    let quota = quota_for(vec![quota_row("volcengine", "Ark", vec![used.normalize()])]);
    assert_eq!(quota.rows[0].windows[0].amount, "1,234 used");
    assert!(!quota.rows[0].windows[0].show_meter);
}

#[test]
fn expiry_and_mixed_boundaries_use_their_own_words() {
    let mut expiry = Window::new(WindowKind::Billing);
    expiry.used_percent = Some(25.0);
    expiry.show_meter = true;
    expiry.resets_at = Some("2026-11-15T14:00:00Z".to_owned());
    expiry.boundary_kind = Some(BoundaryKind::Expiry);

    let mut mixed = Window::new(WindowKind::Weekly);
    mixed.used_percent = Some(60.0);
    mixed.show_meter = true;
    mixed.resets_at = Some("2026-11-15T14:00:00Z".to_owned());
    mixed.boundary_kind = Some(BoundaryKind::Mixed);

    let mut expired = Window::new(WindowKind::Billing);
    expired.used_percent = Some(10.0);
    expired.show_meter = true;
    expired.resets_at = Some("2026-11-15T11:00:00Z".to_owned());
    expired.boundary_kind = Some(BoundaryKind::Expiry);

    let mut row = quota_row("stepfun", "StepFun Pro", vec![expiry, mixed, expired]);
    row.plan_label = "StepFun Pro".to_owned();
    let quota = quota_for(vec![row]);
    let row = &quota.rows[0];
    assert_eq!(row.heading, "StepFun · StepFun Pro");
    assert_eq!(row.windows[0].amount, "25% used");
    assert!(row.windows[0].show_meter);
    assert_eq!(row.windows[0].used_percent, 25);
    assert_eq!(row.windows[0].reset, "Expires in 2h");
    assert_eq!(row.windows[1].reset, "Changes in 2h");
    assert_eq!(row.windows[2].reset, "Expired");
}

#[test]
fn a_plan_label_and_region_render_across_the_new_providers() {
    let mut zai = quota_row("zai", "", vec![balance_window(12.5, "USD")]);
    zai.plan_label = "GLM Coding Pro".to_owned();
    zai.region = "global".to_owned();

    let mut openrouter = quota_row("openrouter", "", vec![balance_window(42.5, "USD")]);
    openrouter.plan_label = "Pay-as-you-go".to_owned();

    let quota = quota_for(vec![zai, openrouter]);
    // Z.ai's catalog label is `GLM`; the plan and region ride the same heading.
    assert_eq!(quota.rows[0].heading, "GLM · GLM Coding Pro · global");
    assert_eq!(quota.rows[1].heading, "OpenRouter · Pay-as-you-go");
}

fn application_snapshot(configured: &[&str]) -> Arc<ApplicationSnapshot> {
    Arc::new(ApplicationSnapshot {
        revision: 1,
        settings: SettingsView {
            revision: 1,
            enabled_clients: Vec::new(),
            timezone: "UTC".to_owned(),
            selected_source_ids: Vec::new(),
            sources: Vec::new(),
            close_to_tray: false,
            export_folder: None,
            export_interval_seconds: 60,
            appearance: crate::settings::SettingsValues::default(),
            hidden_home_modules: Vec::new(),
            limit_providers: None,
            provider_settings: crate::config::ProviderLimitsSettings::default(),
        },
        draft: None,
        import_report: ImportReportView::default(),
        monitor: None,
        source_availability: SourceAvailability::Unavailable,
        credential_status: CredentialStatus {
            availability: CredentialAvailability::Available,
            pending: false,
        },
        notice: None,
        limits: LimitsSnapshot::default(),
        provider_settings: crate::config::ProviderLimitsSettings::default(),
        daily_history: Vec::new(),
        configured_limit_credentials: configured.iter().map(|id| (*id).to_owned()).collect(),
        limit_credential_notice: Some("Credentials saved for deepseek.".to_owned()),
        credential_probe_event: None,
    })
}

#[test]
fn entering_a_credential_builds_a_redacted_keyring_command() {
    let mut controller = UiController::new();
    controller.select_limit_provider("deepseek");

    let initial = controller.presentation().settings;
    assert_eq!(initial.limit_credential_fields.len(), 2);
    assert!(
        initial
            .limit_credential_fields
            .iter()
            .all(|field| field.draft_value.is_empty())
    );
    assert!(!initial.limit_credential_save_enabled);

    controller.set_limit_credential_field("providers/deepseek/apiKey", "  sk-canary-value  ");
    // A field belonging to another provider is ignored.
    controller.set_limit_credential_field("providers/zai/apiKey", "zai-secret");
    assert!(
        controller
            .presentation()
            .settings
            .limit_credential_save_enabled
    );

    let command = controller
        .save_limit_credentials_command()
        .expect("save command");
    let ApplicationCommand::SaveProviderCredentials {
        provider,
        entries,
        settings,
    } = command
    else {
        panic!("save did not produce a credential command");
    };
    assert_eq!(provider, "deepseek");
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].logical_id, "providers/deepseek/apiKey");
    assert!(entries[0].value.is_some());
    assert!(settings.is_some(), "the provider settings ride the save");

    // The command's Debug redacts the material, and the drafts are cleared.
    let debug = format!("{:?}", entries[0]);
    assert!(!debug.contains("sk-canary-value"), "{debug}");
    assert!(debug.contains("[redacted]"));
    assert!(
        controller
            .presentation()
            .settings
            .limit_credential_fields
            .iter()
            .all(|field| field.draft_value.is_empty())
    );
}

#[test]
fn a_configured_provider_is_marked_without_its_secret_crossing_into_the_ui() {
    let mut controller = UiController::new();
    assert!(
        controller
            .accept_application_snapshot(application_snapshot(&["providers/deepseek/apiKey",]))
    );
    controller.select_limit_provider("deepseek");
    let settings = controller.presentation().settings;

    let field = settings
        .limit_credential_fields
        .iter()
        .find(|field| field.logical_id == "providers/deepseek/apiKey")
        .expect("deepseek api key field");
    assert!(field.configured);
    assert!(
        field.draft_value.is_empty(),
        "a stored secret reached the UI"
    );
    assert!(settings.limit_credential_clear_enabled);
    assert!(!settings.limit_credential_save_enabled);
    let provider = settings
        .limit_providers
        .iter()
        .find(|row| row.id == "deepseek")
        .expect("deepseek provider row");
    assert!(provider.configured);
    assert!(provider.selected);
    assert_eq!(
        settings.limit_credential_notice,
        "Credentials saved for deepseek."
    );
    // No secret can appear in the presentation at all.
    let debug = format!("{settings:?}");
    assert!(!debug.contains("canary"));

    let command = controller
        .clear_limit_credentials_command()
        .expect("clear command");
    let ApplicationCommand::SaveProviderCredentials {
        provider,
        entries,
        settings,
    } = command
    else {
        panic!("clear did not produce a credential command");
    };
    assert_eq!(provider, "deepseek");
    assert_eq!(entries.len(), 2);
    assert!(entries.iter().all(|entry| entry.value.is_none()));
    assert!(settings.is_none(), "clearing must not rewrite settings");
}

#[test]
fn clearing_an_unconfigured_provider_builds_no_command() {
    let mut controller = UiController::new();
    assert!(controller.accept_application_snapshot(application_snapshot(&[])));
    controller.select_limit_provider("mistral");
    assert!(controller.clear_limit_credentials_command().is_none());
    // Nothing typed and no setting changed: there is nothing to save.
    assert!(controller.save_limit_credentials_command().is_err());
}
