use std::path::PathBuf;
use std::sync::Arc;

use token_monitor_lite::accounting::{SessionKey, TokenCounts};
use token_monitor_lite::aggregation::{
    CanonicalSnapshot, DayModelRollup, SessionDayRollup, SessionModelRollup, SourceRef,
};
use token_monitor_lite::analytics::UsagePeriod;
use token_monitor_lite::application::{
    ApplicationNotice, ApplicationSnapshot, CredentialAvailability, CredentialStatus,
    ImportReportItemView, ImportReportView, SettingsDraft, SettingsView, SourceAvailability,
    SourceChoice,
};
use token_monitor_lite::pricing::{CustomRate, ModelRates, PricingCatalog, Rate};
use token_monitor_lite::runtime::{
    MonitorSnapshot, RuntimeMetrics, SourceHealth, SourceHealthStatus, WatchStatus,
};
use token_monitor_lite::sources::{SourceFormat, SourceId};
use token_monitor_lite::storage::{ActivationState, ImportState, PreserveState};
use token_monitor_lite::ui::{SESSION_PAGE_SIZE, SnapshotMailbox, SourceSeverity, UiController};

fn session(
    client: &str,
    session: &str,
    model: &str,
    last_seen_ms: i64,
    tokens: TokenCounts,
) -> SessionModelRollup {
    SessionModelRollup {
        key: SessionKey::new(client, session),
        model: model.to_owned(),
        tokens,
        cache_write_1h: 0,
        cost_nano_usd: 0,
        cost_tokens: 0,
        first_seen_ms: last_seen_ms,
        last_seen_ms,
        sources: Arc::<[SourceRef]>::from([]),
    }
}

fn health(
    path: &str,
    format: SourceFormat,
    status: SourceHealthStatus,
    source_generation: Option<u64>,
) -> SourceHealth {
    SourceHealth {
        source_id: SourceId::for_path(format, &PathBuf::from(path)),
        format,
        client: format.client(),
        availability: token_monitor_lite::runtime::Availability::Detected,
        status,
        source_generation,
        declined_records: 0,
        truncated_head: false,
        unmeasured_records: 0,
    }
}

fn snapshot(
    generation: u64,
    totals: TokenCounts,
    sessions: Vec<SessionModelRollup>,
    source_health: Vec<SourceHealth>,
    watch_status: WatchStatus,
) -> Arc<MonitorSnapshot> {
    let session_days = sessions
        .iter()
        .map(|row| SessionDayRollup {
            day: chrono::DateTime::from_timestamp_millis(row.last_seen_ms)
                .expect("test timestamp")
                .date_naive(),
            key: row.key.clone(),
            tokens: row.tokens,
            cache_write_1h: row.cache_write_1h,
        })
        .collect::<Vec<_>>();
    let day_models = sessions
        .iter()
        .map(|row| DayModelRollup {
            day: chrono::DateTime::from_timestamp_millis(row.last_seen_ms)
                .expect("test timestamp")
                .date_naive(),
            client: row.key.client.clone(),
            model: row.model.clone(),
            tokens: row.tokens,
            cache_write_1h: row.cache_write_1h,
            cost_nano_usd: row.cost_nano_usd,
            cost_tokens: row.cost_tokens,
            first_seen_ms: row.first_seen_ms,
            last_seen_ms: row.last_seen_ms,
            sources: row.sources.clone(),
        })
        .collect::<Vec<_>>();
    Arc::new(MonitorSnapshot {
        generation,
        watch_policy: token_monitor_lite::watch::WatchPolicy::native(),
        runtime_generation: generation,
        runtime_initialized: true,
        settings_generation: 1,
        day_generation: 1,
        pricing_generation: 1,
        canonical: Arc::new(CanonicalSnapshot {
            generation,
            timezone_name: "UTC".to_owned(),
            totals,
            cache_write_1h: 0,
            day_models: day_models.into(),
            session_models: sessions.into(),
            session_days: session_days.into(),
            retained_periods: Arc::from([]),
            sources: Arc::from([]),
        }),
        source_health: source_health.into(),
        watch_status,
        metrics: RuntimeMetrics::default(),
    })
}

fn application_snapshot(
    revision: u64,
    settings_revision: u64,
    timezone: &str,
    draft: Option<SettingsDraft>,
    notice: Option<ApplicationNotice>,
    import_report: ImportReportView,
) -> Arc<ApplicationSnapshot> {
    Arc::new(ApplicationSnapshot {
        revision,
        settings: SettingsView {
            revision: settings_revision,
            enabled_clients: vec!["claude".to_owned()],
            timezone: timezone.to_owned(),
            selected_source_ids: vec![SourceId::from_bytes([1; 16]).as_storage_key()],
            close_to_tray: false,
            export_folder: None,
            export_interval_seconds: 60,
            appearance: token_monitor_lite::settings::SettingsValues::default(),
            hidden_home_modules: Vec::new(),
            limit_providers: None,
            provider_settings: token_monitor_lite::config::ProviderLimitsSettings::default(),
            sources: vec![
                SourceChoice {
                    id: SourceId::from_bytes([1; 16]).as_storage_key(),
                    client: "claude".to_owned(),
                },
                SourceChoice {
                    id: SourceId::from_bytes([2; 16]).as_storage_key(),
                    client: "codex".to_owned(),
                },
                SourceChoice {
                    id: SourceId::from_bytes([3; 16]).as_storage_key(),
                    client: "mixed".to_owned(),
                },
            ],
        },
        draft,
        import_report,
        monitor: None,
        source_availability: SourceAvailability::Unavailable,
        credential_status: CredentialStatus {
            availability: CredentialAvailability::Available,
            pending: false,
        },
        notice,
        limits: token_monitor_lite::limits::scheduler::LimitsSnapshot::default(),
        provider_settings: token_monitor_lite::config::ProviderLimitsSettings::default(),
        daily_history: Vec::new(),
        configured_limit_credentials: Default::default(),
        limit_credential_notice: None,
        credential_probe_event: None,
    })
}

/// The same snapshot with persisted daily history, for the Trends speed path.
fn application_snapshot_with_history(
    history: Vec<token_monitor_lite::history::DailyRecord>,
) -> Arc<ApplicationSnapshot> {
    let mut snapshot = Arc::unwrap_or_clone(application_snapshot(
        2,
        1,
        "UTC",
        None,
        None,
        ImportReportView::default(),
    ));
    snapshot.daily_history = history;
    Arc::new(snapshot)
}

#[test]
fn settings_keep_committed_and_draft_values_distinct_until_save_or_cancel() {
    let mut controller = UiController::new();
    assert!(controller.accept_application_snapshot(application_snapshot(
        1,
        7,
        "UTC",
        None,
        None,
        ImportReportView::default(),
    )));

    let initial = controller.presentation().settings;
    assert_eq!(initial.committed_timezone, "UTC");
    assert_eq!(initial.draft_timezone, "UTC");
    assert!(!initial.save_enabled);
    assert!(!initial.cancel_enabled);
    assert!(
        initial
            .sources
            .iter()
            .any(|row| { row.client == "Session archive" && row.status == "Available" })
    );

    controller.set_settings_timezone("Not/A_Timezone");
    let invalid = controller.presentation().settings;
    assert_eq!(invalid.committed_timezone, "UTC");
    assert_eq!(invalid.draft_timezone, "Not/A_Timezone");
    assert!(!invalid.save_enabled);
    assert!(invalid.cancel_enabled);
    assert_eq!(invalid.validation_notice, "Enter a valid IANA timezone.");

    controller.set_settings_timezone("America/New_York");
    controller.set_settings_client_enabled("codex", true);
    controller.select_all_settings_sources();
    assert_eq!(
        controller
            .settings_save_draft()
            .unwrap()
            .selected_source_ids
            .len(),
        3,
        "select-all includes both CLI sources and the mixed archive"
    );
    let edited = controller.presentation().settings;
    assert!(edited.save_enabled);
    assert!(edited.cancel_enabled);
    assert_eq!(
        controller.settings_save_draft().unwrap().timezone,
        "America/New_York"
    );

    controller.cancel_settings_draft();
    let cancelled = controller.presentation().settings;
    assert_eq!(cancelled.draft_timezone, "UTC");
    assert!(!cancelled.save_enabled);
    assert!(!cancelled.cancel_enabled);
    assert!(
        !cancelled
            .clients
            .iter()
            .find(|row| row.id == "codex")
            .unwrap()
            .enabled
    );
}

#[test]
fn settings_conflict_retains_user_input_with_a_short_redacted_notice() {
    let mut controller = UiController::new();
    controller.accept_application_snapshot(application_snapshot(
        1,
        7,
        "UTC",
        None,
        None,
        ImportReportView::default(),
    ));
    let retained = SettingsDraft {
        base_revision: 7,
        enabled_clients: vec!["claude".to_owned()],
        timezone: "America/Los_Angeles".to_owned(),
        selected_source_ids: vec![SourceId::from_bytes([1; 16]).as_storage_key()],
        close_to_tray: false,
        export_folder: None,
        export_interval_seconds: 60,
        appearance: token_monitor_lite::settings::SettingsValues::default(),
        hidden_home_modules: Vec::new(),
    };
    assert!(controller.accept_application_snapshot(application_snapshot(
        2,
        8,
        "America/Chicago",
        Some(retained),
        Some(ApplicationNotice::Conflict),
        ImportReportView::default(),
    )));

    let settings = controller.presentation().settings;
    assert_eq!(settings.committed_timezone, "America/Chicago");
    assert_eq!(settings.draft_timezone, "America/Los_Angeles");
    assert_eq!(
        settings.notice,
        "Settings changed elsewhere. Your edits are retained."
    );
    assert!(!settings.save_enabled);
    assert!(settings.cancel_enabled);
}

#[test]
fn migration_rows_label_preservation_import_and_activation_separately() {
    let mut controller = UiController::new();
    controller.accept_application_snapshot(application_snapshot(
        1,
        0,
        "UTC",
        None,
        None,
        ImportReportView {
            items: vec![
                ImportReportItemView {
                    artifact_kind: "settings".to_owned(),
                    preservation: PreserveState::Preserved,
                    import: ImportState::Imported,
                    activation: ActivationState::Activated,
                    records: 1,
                },
                ImportReportItemView {
                    artifact_kind: "plugin-package".to_owned(),
                    preservation: PreserveState::Preserved,
                    import: ImportState::Unsupported,
                    activation: ActivationState::Inactive,
                    records: 0,
                },
            ],
        },
    ));

    let rows = controller.presentation().settings.import_rows;
    assert_eq!(rows[0].preservation, "Preserved");
    assert_eq!(rows[0].semantic_import, "Imported");
    assert_eq!(rows[0].activation, "Active");
    assert_eq!(rows[1].preservation, "Preserved");
    assert_eq!(rows[1].semantic_import, "Unsupported");
    assert_eq!(rows[1].activation, "Inactive");
}

#[test]
fn application_projection_drops_private_backend_values_and_unknown_identifiers() {
    let private_path = "/home/alice/private/settings.json";
    let secret = "PRIVATE_UI_SECRET_SENTINEL";
    let credential_id = "credential-account-private";
    let mut input = application_snapshot(
        1,
        1,
        private_path,
        None,
        Some(ApplicationNotice::StorageUnavailable),
        ImportReportView {
            items: vec![ImportReportItemView {
                artifact_kind: format!("{secret}-{credential_id}"),
                preservation: PreserveState::Preserved,
                import: ImportState::Unsupported,
                activation: ActivationState::Inactive,
                records: 0,
            }],
        },
    );
    Arc::make_mut(&mut input)
        .settings
        .sources
        .push(SourceChoice {
            id: format!("{private_path}-{secret}"),
            client: "claude".to_owned(),
        });

    let mut controller = UiController::new();
    controller.accept_application_snapshot(input);
    let rendered = format!("{:?}", controller.presentation());
    assert!(!rendered.contains(private_path));
    assert!(!rendered.contains(secret));
    assert!(!rendered.contains(credential_id));
    assert!(rendered.contains("Settings storage unavailable"));
    assert!(rendered.contains("Retained legacy item"));
}

#[test]
fn exact_values_and_current_reader_components_remain_truthful() {
    let counts = TokenCounts {
        input: 9_007_199_254_740_993,
        output: 7,
        cache_read: 3,
        cache_write: 2,
        reasoning: 1,
    };
    let mut controller = UiController::new();
    controller.set_clock_ms(10);
    assert!(controller.accept_snapshot(snapshot(
        1,
        counts,
        vec![session("claude", "s", "sonnet", 10, counts)],
        Vec::new(),
        WatchStatus::Available,
    )));

    let presentation = controller.presentation();
    assert_eq!(presentation.home.input, "9,007,199,254,740,993");
    assert_eq!(presentation.home.tracked_tokens, "9,007,199,254,741,006");
    assert_eq!(presentation.home.cache, "5");
    assert_eq!(presentation.home.reasoning, "1");
    assert_eq!(presentation.home.cost, "—");
    assert!(presentation.home.has_usage);
}

#[test]
fn home_period_controls_switch_between_calendar_windows() {
    let day = |value: &str| {
        chrono::NaiveDate::parse_from_str(value, "%Y-%m-%d")
            .expect("test date")
            .and_hms_opt(12, 0, 0)
            .expect("test time")
            .and_utc()
            .timestamp_millis()
    };
    let mut controller = UiController::new();
    controller.set_clock_ms(day("2026-11-13"));
    controller.accept_snapshot(snapshot(
        1,
        TokenCounts::default(),
        vec![
            session(
                "claude",
                "today",
                "sonnet",
                day("2026-11-13"),
                TokenCounts {
                    input: 7,
                    ..TokenCounts::default()
                },
            ),
            session(
                "claude",
                "month",
                "sonnet",
                day("2026-11-01"),
                TokenCounts {
                    input: 11,
                    ..TokenCounts::default()
                },
            ),
            session(
                "claude",
                "previous",
                "sonnet",
                day("2026-10-31"),
                TokenCounts {
                    input: 13,
                    ..TokenCounts::default()
                },
            ),
        ],
        Vec::new(),
        WatchStatus::Available,
    ));

    let today = controller.presentation();
    assert_eq!(today.home.period_index, 0);
    assert_eq!(today.home.period_heading, "TRACKED TOKENS · TODAY");
    assert_eq!(today.home.input, "7");

    controller.set_period(UsagePeriod::Month);
    let month = controller.presentation();
    assert_eq!(month.home.period_index, 1);
    assert_eq!(month.home.input, "18");

    controller.set_period_index(2);
    let all = controller.presentation();
    assert_eq!(all.home.input, "31");
    assert_eq!(all.home.period_heading, "TRACKED TOKENS · ALL CAPTURED");

    controller.set_period_index(9);
    assert_eq!(controller.presentation().home.period_index, 2);
}

#[test]
fn trends_are_contiguous_and_scale_to_the_busiest_day() {
    let day = |value: &str| {
        chrono::NaiveDate::parse_from_str(value, "%Y-%m-%d")
            .expect("test date")
            .and_hms_opt(12, 0, 0)
            .expect("test time")
            .and_utc()
            .timestamp_millis()
    };
    let mut controller = UiController::new();
    controller.set_clock_ms(day("2026-11-13"));
    controller.accept_snapshot(snapshot(
        1,
        TokenCounts::default(),
        vec![
            session(
                "claude",
                "today",
                "sonnet",
                day("2026-11-13"),
                TokenCounts {
                    input: 10,
                    ..TokenCounts::default()
                },
            ),
            session(
                "claude",
                "yesterday",
                "sonnet",
                day("2026-11-12"),
                TokenCounts {
                    input: 20,
                    ..TokenCounts::default()
                },
            ),
        ],
        Vec::new(),
        WatchStatus::Available,
    ));

    let trends = controller.presentation().trends;
    assert_eq!(trends.rows.len(), token_monitor_lite::ui::TREND_DAYS);
    // The window is ~370 days, matching the reference's exported history.
    assert!(
        trends.headline.contains("last 370 days"),
        "headline pins the wrong span: {}",
        trends.headline
    );
    let last = trends.rows.len() - 1;
    let yesterday = last - 1;
    assert_eq!(trends.rows[yesterday].label, "2026-11-12");
    assert_eq!(trends.rows[yesterday].total, "20");
    assert_eq!(trends.rows[yesterday].permille, 1_000);
    assert_eq!(trends.rows[last].label, "2026-11-13");
    assert_eq!(trends.rows[last].total, "10");
    assert_eq!(trends.rows[last].permille, 500);
    // A day before tracking began is unknown, NOT zero: drawing it as 0 would
    // claim the user used nothing.
    assert_eq!(trends.rows[0].total, "unknown");
    assert_eq!(trends.rows[0].permille, 0);
    assert!(trends.unknown_days > 0, "the leading days must be unknown");
    assert_eq!(trends.known_days + trends.unknown_days, trends.rows.len());
}

#[test]
fn trends_carry_monthly_rollups_and_a_heatmap() {
    let day = |value: &str| {
        chrono::NaiveDate::parse_from_str(value, "%Y-%m-%d")
            .expect("test date")
            .and_hms_opt(12, 0, 0)
            .expect("test time")
            .and_utc()
            .timestamp_millis()
    };
    let mut controller = UiController::new();
    controller.set_clock_ms(day("2026-11-13"));
    controller.accept_snapshot(snapshot(
        1,
        TokenCounts::default(),
        vec![
            session(
                "codex",
                "today",
                "gpt-5",
                day("2026-11-13"),
                TokenCounts {
                    input: 10,
                    ..TokenCounts::default()
                },
            ),
            session(
                "claude",
                "yesterday",
                "sonnet",
                day("2026-11-12"),
                TokenCounts {
                    input: 20,
                    ..TokenCounts::default()
                },
            ),
        ],
        Vec::new(),
        WatchStatus::Available,
    ));

    let trends = controller.presentation().trends;
    // A month containing any unknown day is marked partial, never drawn complete.
    assert!(!trends.months.is_empty(), "no monthly rollups");
    let november = trends
        .months
        .iter()
        .find(|month| month.month == "2026-11")
        .expect("November");
    assert!(
        november.partial,
        "November has unknown days but is not partial"
    );
    // The heatmap is seven weekday rows of equal width.
    assert_eq!(trends.heatmap.len(), 7);
    let widths = trends
        .heatmap
        .iter()
        .map(|row| row.cells.len())
        .collect::<Vec<_>>();
    assert!(
        widths.windows(2).all(|pair| pair[0] == pair[1]),
        "the heatmap is not rectangular: {widths:?}"
    );
    // An unknown cell is a distinct level from an empty one.
    assert!(
        trends
            .heatmap
            .iter()
            .flat_map(|row| row.cells.iter())
            .any(|cell| cell.level == token_monitor_lite::ui::HeatCell::Unknown),
        "no unknown cells were produced"
    );
    assert!(!trends.heatmap_note.is_empty());
}

#[test]
fn model_breakdown_tracks_the_selected_period_and_share() {
    let day = |value: &str| {
        chrono::NaiveDate::parse_from_str(value, "%Y-%m-%d")
            .expect("test date")
            .and_hms_opt(12, 0, 0)
            .expect("test time")
            .and_utc()
            .timestamp_millis()
    };
    let mut controller = UiController::new();
    controller.set_clock_ms(day("2026-11-13"));
    controller.accept_snapshot(snapshot(
        1,
        TokenCounts::default(),
        vec![
            session(
                "claude",
                "a",
                "sonnet",
                day("2026-11-13"),
                TokenCounts {
                    input: 10,
                    ..TokenCounts::default()
                },
            ),
            session(
                "claude",
                "b",
                "opus",
                day("2026-11-02"),
                TokenCounts {
                    input: 20,
                    ..TokenCounts::default()
                },
            ),
            session(
                "codex",
                "c",
                "haiku",
                day("2026-10-20"),
                TokenCounts {
                    input: 30,
                    ..TokenCounts::default()
                },
            ),
        ],
        Vec::new(),
        WatchStatus::Available,
    ));

    let today = controller.presentation().models;
    assert!(today.headline.contains("Today"));
    assert_eq!(today.rows.len(), 1);
    assert_eq!(today.rows[0].label, "claude · sonnet");

    controller.set_period(UsagePeriod::Month);
    let month = controller.presentation().models;
    assert!(month.headline.contains("Month"));
    assert_eq!(
        month
            .rows
            .iter()
            .map(|row| (row.label.as_str(), row.total.as_str()))
            .collect::<Vec<_>>(),
        vec![("claude · opus", "20"), ("claude · sonnet", "10")]
    );
    assert_eq!(month.rows[0].permille, 666);
    assert_eq!(month.rows[1].permille, 333);

    controller.set_period(UsagePeriod::AllTime);
    assert_eq!(
        controller.presentation().models.rows[0].label,
        "codex · haiku"
    );
}

#[test]
fn empty_data_is_distinct_from_a_captured_zero_row() {
    let mut controller = UiController::new();
    assert!(!controller.presentation().home.has_usage);
    assert_eq!(
        controller.presentation().home.empty_message,
        "No sources configured"
    );

    assert!(controller.accept_snapshot(snapshot(
        1,
        TokenCounts::default(),
        vec![session(
            "claude",
            "captured-zero",
            "sonnet",
            10,
            TokenCounts::default(),
        )],
        vec![health(
            "/secret/project/transcript.jsonl",
            SourceFormat::ClaudeCli,
            SourceHealthStatus::Healthy,
            Some(1),
        )],
        WatchStatus::Available,
    )));
    controller.set_clock_ms(10);
    let presentation = controller.presentation();
    assert!(presentation.home.has_usage);
    assert_eq!(presentation.home.tracked_tokens, "0");
    assert_eq!(presentation.home.empty_message, "");
}

#[test]
fn sessions_are_sorted_searched_and_paged_without_source_work() {
    let sessions = (0..55)
        .map(|index| {
            session(
                if index == 54 { "Codex" } else { "claude" },
                &format!("session-{index:02}"),
                if index == 54 { "GPT-5" } else { "sonnet" },
                index,
                TokenCounts {
                    input: index as u64,
                    ..TokenCounts::default()
                },
            )
        })
        .collect();
    let mut controller = UiController::new();
    controller.accept_snapshot(snapshot(
        1,
        TokenCounts::default(),
        sessions,
        Vec::new(),
        WatchStatus::Available,
    ));

    let first = controller.presentation();
    assert_eq!(first.sessions.len(), SESSION_PAGE_SIZE);
    assert_eq!(first.sessions[0].identity.session, "session-54");
    assert!(first.can_next);
    assert!(!first.can_previous);
    assert_eq!(first.page_label, "1 / 2");

    controller.next_page();
    controller.next_page();
    let second = controller.presentation();
    assert_eq!(second.sessions.len(), 5);
    assert!(second.can_previous);
    assert!(!second.can_next);

    controller.previous_page();
    controller.previous_page();
    let clamped_first = controller.presentation();
    assert_eq!(clamped_first.page_label, "1 / 2");
    assert!(!clamped_first.can_previous);

    controller.set_search("cOdEx gPt-5");
    let filtered = controller.presentation();
    assert_eq!(filtered.page_label, "1 / 1");
    assert_eq!(filtered.sessions.len(), 1);
    assert_eq!(filtered.sessions[0].identity.session, "session-54");
}

#[test]
fn selection_survives_only_while_stable_identity_exists() {
    let selected = session("claude", "selected", "sonnet", 10, TokenCounts::default());
    let mut controller = UiController::new();
    controller.accept_snapshot(snapshot(
        1,
        TokenCounts::default(),
        vec![selected.clone()],
        Vec::new(),
        WatchStatus::Available,
    ));
    let key = controller.presentation().sessions[0].selection_key.clone();
    assert!(!controller.select_session("unknown identity"));
    assert!(controller.select_session(&key));

    controller.accept_snapshot(snapshot(
        2,
        TokenCounts::default(),
        vec![selected],
        Vec::new(),
        WatchStatus::Available,
    ));
    assert_eq!(
        controller
            .presentation()
            .selected_session
            .as_ref()
            .map(|identity| identity.session.as_str()),
        Some("selected")
    );

    controller.accept_snapshot(snapshot(
        3,
        TokenCounts::default(),
        Vec::new(),
        Vec::new(),
        WatchStatus::Available,
    ));
    let cleared = controller.presentation();
    assert!(cleared.selected_session.is_none());
    assert_eq!(
        cleared.selection_notice.as_deref(),
        Some("The selected session is no longer in the captured snapshot.")
    );

    controller.accept_snapshot(snapshot(
        4,
        TokenCounts::default(),
        Vec::new(),
        Vec::new(),
        WatchStatus::Available,
    ));
    assert!(controller.presentation().selection_notice.is_none());
}

#[test]
fn selected_session_exposes_bounded_detail_and_can_be_cleared() {
    let mut controller = UiController::new();
    controller.set_clock_ms(10);
    controller.accept_snapshot(snapshot(
        1,
        TokenCounts::default(),
        vec![
            session(
                "claude",
                "shared",
                "sonnet",
                10,
                TokenCounts {
                    input: 10,
                    ..TokenCounts::default()
                },
            ),
            session(
                "claude",
                "shared",
                "opus",
                10,
                TokenCounts {
                    input: 30,
                    ..TokenCounts::default()
                },
            ),
        ],
        Vec::new(),
        WatchStatus::Available,
    ));
    let key = controller.presentation().sessions[0].selection_key.clone();
    assert!(controller.select_session(&key));
    let detail = controller.presentation().detail.expect("selected detail");
    assert!(detail.heading.contains("shared"));
    let selected = controller
        .presentation()
        .selected_session
        .expect("selected identity");
    assert_eq!(detail.selected_model, selected.model);
    assert_eq!(detail.tracked, "40");
    assert_eq!(detail.input, "40");
    assert_eq!(detail.models.len(), 2);
    assert_eq!(detail.models[0].label, "opus");
    assert_eq!(detail.models[0].permille, 750);

    controller.clear_session_selection();
    assert!(controller.presentation().detail.is_none());
    assert!(controller.presentation().selected_session.is_none());
}

#[test]
fn update_state_tracks_check_download_and_install_outcomes() {
    let mut controller = UiController::new();
    assert!(!controller.presentation().update.busy);

    controller.set_update_checking();
    assert!(controller.presentation().update.busy);
    assert!(!controller.presentation().update.available);

    controller.set_update_available("0.2.0");
    let available = controller.presentation().update;
    assert!(available.available);
    assert!(!available.busy);
    assert!(available.status.contains("0.2.0"));

    controller.set_update_downloading();
    assert!(controller.presentation().update.busy);

    controller.set_update_manual("C:\\updates\\setup.exe");
    let manual = controller.presentation().update;
    assert!(!manual.available);
    assert!(!manual.busy);
    assert!(manual.status.contains("setup.exe"));

    controller.set_update_unavailable();
    assert!(
        controller
            .presentation()
            .update
            .status
            .contains("unavailable")
    );
}

#[test]
fn stale_monitor_generation_cannot_replace_current_presentation() {
    let mut controller = UiController::new();
    controller.set_clock_ms(10);
    let counts = TokenCounts {
        input: 2,
        ..TokenCounts::default()
    };
    assert!(controller.accept_snapshot(snapshot(
        2,
        counts,
        vec![session("claude", "current", "sonnet", 10, counts)],
        Vec::new(),
        WatchStatus::Available,
    )));
    let stale = TokenCounts {
        input: 99,
        ..TokenCounts::default()
    };
    assert!(!controller.accept_snapshot(snapshot(
        1,
        stale,
        vec![session("claude", "stale", "sonnet", 10, stale)],
        Vec::new(),
        WatchStatus::Available,
    )));
    assert_eq!(controller.presentation().home.input, "2");
}

#[test]
fn source_health_is_redacted_and_distinguishes_recovery_states() {
    let sources = vec![
        health(
            "/Users/alice/secret/one.jsonl",
            SourceFormat::ClaudeCli,
            SourceHealthStatus::Pending,
            None,
        ),
        health(
            "C:\\Users\\alice\\private\\two.jsonl",
            SourceFormat::CodexCli,
            SourceHealthStatus::Healthy,
            Some(2),
        ),
        health(
            "/private/three.jsonl",
            SourceFormat::ClaudeCli,
            SourceHealthStatus::ReadFailed,
            Some(1),
        ),
        health(
            "/private/four.jsonl",
            SourceFormat::CodexCli,
            SourceHealthStatus::ReadFailed,
            None,
        ),
        health(
            "/private/five.jsonl",
            SourceFormat::ClaudeCli,
            SourceHealthStatus::PersistenceDelayed,
            Some(1),
        ),
        health(
            "/private/six.jsonl",
            SourceFormat::CodexCli,
            SourceHealthStatus::DecodingFailed,
            None,
        ),
    ];
    let mut controller = UiController::new();
    controller.accept_snapshot(snapshot(
        1,
        TokenCounts::default(),
        Vec::new(),
        sources,
        WatchStatus::Available,
    ));
    let rows = controller.presentation().sources;
    assert_eq!(rows[0].name, "Source 1");
    assert_eq!(rows[0].severity, SourceSeverity::Waiting);
    assert_eq!(rows[1].format, "Codex CLI");
    assert_eq!(rows[1].severity, SourceSeverity::Healthy);
    assert_eq!(rows[2].severity, SourceSeverity::Retained);
    assert_eq!(rows[3].severity, SourceSeverity::Failed);
    assert_eq!(rows[4].severity, SourceSeverity::Retained);
    assert_eq!(rows[4].status, "Persistence delayed");
    assert!(rows[4].detail.contains("Last-good generation 1"));
    assert_eq!(rows[5].severity, SourceSeverity::Failed);
    assert_eq!(rows[5].status, "Decoding failed");
    let rendered = format!("{rows:?}");
    assert!(!rendered.contains("alice"));
    assert!(!rendered.contains("private"));

    controller.accept_snapshot(snapshot(
        2,
        TokenCounts::default(),
        Vec::new(),
        vec![health(
            "/still/secret.jsonl",
            SourceFormat::ClaudeCli,
            SourceHealthStatus::Healthy,
            Some(3),
        )],
        WatchStatus::Unavailable,
    ));
    assert_eq!(
        controller.presentation().sources[0].severity,
        SourceSeverity::WatcherUnavailable
    );
}

#[test]
fn mailbox_coalesces_to_one_latest_scheduled_snapshot() {
    let mailbox = SnapshotMailbox::default();
    let mut schedule_requests = 0;
    for generation in 1..=10_000 {
        if mailbox.submit(snapshot(
            generation,
            TokenCounts::default(),
            Vec::new(),
            Vec::new(),
            WatchStatus::Available,
        )) {
            schedule_requests += 1;
        }
    }
    assert_eq!(schedule_requests, 1);
    assert_eq!(mailbox.take().unwrap().generation, 10_000);
    assert!(!mailbox.finish_delivery());

    assert!(mailbox.submit(snapshot(
        10_001,
        TokenCounts::default(),
        Vec::new(),
        Vec::new(),
        WatchStatus::Available,
    )));
    assert_eq!(mailbox.take().unwrap().generation, 10_001);
}

#[test]
fn cost_columns_use_the_active_catalog_for_home_models_and_sessions() {
    let mut controller = UiController::new();
    controller.set_clock_ms(10);
    controller.set_pricing_catalog(Arc::new(
        PricingCatalog::bundled()
            .as_ref()
            .clone()
            .with_custom(vec![CustomRate {
                provider: Some("claude".to_owned()),
                model: "sonnet".to_owned(),
                rates: ModelRates {
                    input: Some(Rate::from_per_million("3").expect("rate")),
                    output: Some(Rate::from_per_million("15").expect("rate")),
                    ..ModelRates::default()
                },
            }]),
    ));
    let counts = TokenCounts {
        input: 1_000_000,
        output: 100_000,
        ..TokenCounts::default()
    };
    assert!(controller.accept_snapshot(snapshot(
        1,
        counts,
        vec![session("claude", "s", "sonnet", 10, counts)],
        Vec::new(),
        WatchStatus::Available,
    )));

    let presentation = controller.presentation();
    assert_eq!(presentation.home.cost, "$4.50");
    assert_eq!(presentation.models.rows[0].cost, "$4.50");
    assert_eq!(presentation.sessions[0].cost, "$4.50");
    assert_eq!(presentation.recent_sessions[0].cost, "$4.50");
}

#[test]
fn a_healthy_source_reports_declined_records_and_a_windowed_scan() {
    // A source can be healthy and current while its totals are short by the
    // records the reader declined, or while it covers only the retained tail of
    // an unbounded log. Both are stated on the row rather than hidden behind a
    // plain "current snapshot".
    let mut declined = health(
        "/one.jsonl",
        SourceFormat::ClaudeCli,
        SourceHealthStatus::Healthy,
        Some(4),
    );
    declined.declined_records = 3;
    let mut windowed = health(
        "/two.log",
        SourceFormat::LmstudioLog,
        SourceHealthStatus::Healthy,
        Some(5),
    );
    windowed.truncated_head = true;

    let mut controller = UiController::new();
    controller.accept_snapshot(snapshot(
        1,
        TokenCounts::default(),
        Vec::new(),
        vec![declined, windowed],
        WatchStatus::Available,
    ));
    let rows = controller.presentation().sources;
    assert_eq!(rows[0].severity, SourceSeverity::Healthy);
    assert!(rows[0].detail.contains("3 record(s) declined"));
    assert!(!rows[0].detail.contains("current snapshot"));
    assert_eq!(rows[1].severity, SourceSeverity::Healthy);
    assert!(
        rows[1]
            .detail
            .contains("older records outside the scan window")
    );
}

#[test]
fn a_healthy_source_reports_unmeasured_turns() {
    // Kiro's Auto agent writes zero to mean "not measured". Those turns are not
    // errors, but they are absent from the totals, so the row says so instead
    // of claiming a current snapshot.
    let mut source = health(
        "/kiro.json",
        SourceFormat::KiroJson,
        SourceHealthStatus::Healthy,
        Some(6),
    );
    source.unmeasured_records = 4;

    let mut controller = UiController::new();
    controller.accept_snapshot(snapshot(
        1,
        TokenCounts::default(),
        Vec::new(),
        vec![source],
        WatchStatus::Available,
    ));
    let rows = controller.presentation().sources;
    assert_eq!(rows[0].severity, SourceSeverity::Healthy);
    assert!(
        rows[0]
            .detail
            .contains("4 turn(s) with no recorded counters")
    );
    assert!(!rows[0].detail.contains("current snapshot"));
}

#[test]
fn tray_always_reports_today_even_when_the_window_shows_all_time() {
    let day = |text: &str| {
        chrono::NaiveDate::parse_from_str(text, "%Y-%m-%d")
            .expect("test date")
            .and_hms_opt(12, 0, 0)
            .expect("test time")
            .and_utc()
            .timestamp_millis()
    };
    let mut controller = UiController::new();
    controller.set_clock_ms(day("2026-11-13"));
    controller.accept_snapshot(snapshot(
        1,
        TokenCounts::default(),
        vec![
            session(
                "claude",
                "a",
                "sonnet",
                day("2026-11-13"),
                TokenCounts {
                    input: 10,
                    ..TokenCounts::default()
                },
            ),
            session(
                "claude",
                "b",
                "opus",
                day("2026-11-02"),
                TokenCounts {
                    input: 20,
                    ..TokenCounts::default()
                },
            ),
            session(
                "codex",
                "c",
                "haiku",
                day("2026-10-20"),
                TokenCounts {
                    input: 30,
                    ..TokenCounts::default()
                },
            ),
        ],
        Vec::new(),
        WatchStatus::Available,
    ));

    let today = controller.presentation();
    assert_eq!(today.home.tracked_tokens, "10");
    assert_eq!(today.tray.tokens, "10");
    assert_eq!(today.tray.full_tokens, "10");
    assert!(
        today.tray.tooltip.contains("today 10 tokens"),
        "{}",
        today.tray.tooltip
    );

    controller.set_period(UsagePeriod::AllTime);
    let all_time = controller.presentation();
    assert_eq!(all_time.home.tracked_tokens, "60");
    // The window changed period; the tray does not.
    assert_eq!(all_time.tray.tokens, "10");
    assert_eq!(all_time.tray, today.tray);
}

#[test]
fn close_to_tray_draft_is_dirty_only_when_it_differs_from_the_committed_value() {
    let mut controller = UiController::new();
    controller.accept_application_snapshot(application_snapshot(
        1,
        1,
        "UTC",
        None,
        None,
        ImportReportView::default(),
    ));
    let committed = controller.presentation().settings;
    assert!(!committed.draft_close_to_tray);
    assert!(!committed.save_enabled);

    controller.set_settings_close_to_tray(true);
    let edited = controller.presentation().settings;
    assert!(edited.draft_close_to_tray);
    assert!(!edited.committed_close_to_tray);
    assert!(edited.save_enabled);

    controller.set_settings_close_to_tray(false);
    assert!(!controller.presentation().settings.save_enabled);
}

#[test]
fn the_settings_client_list_is_exactly_the_catalog() {
    // The settings screen carried its own hardcoded list, which drifted from the
    // catalog in both directions: it was missing 11 clients that the catalog
    // tracks and the validator accepted, so their rows could not be toggled.
    let mut controller = UiController::new();
    controller.accept_application_snapshot(application_snapshot(
        1,
        1,
        "UTC",
        None,
        None,
        ImportReportView::default(),
    ));
    let rows = controller.presentation().settings.clients;
    let catalog = token_monitor_lite::catalog::catalog();

    let listed = rows.iter().map(|row| row.id.as_str()).collect::<Vec<_>>();
    let expected = catalog
        .clients
        .iter()
        .map(|row| row.id.as_str())
        .collect::<Vec<_>>();
    assert_eq!(listed, expected);
    // A row without a real label would render as "Unavailable client".
    for row in &rows {
        assert_ne!(row.label, "Unavailable client", "{} has no label", row.id);
    }
}

#[test]
fn every_catalog_client_can_be_toggled_on_and_off() {
    let mut controller = UiController::new();
    controller.accept_application_snapshot(application_snapshot(
        1,
        1,
        "UTC",
        None,
        None,
        ImportReportView::default(),
    ));
    for client in token_monitor_lite::catalog::catalog()
        .clients
        .iter()
        .map(|row| row.id.as_str())
    {
        controller.set_settings_client_enabled(client, true);
    }
    let draft = controller
        .settings_save_draft()
        .expect("an enabled draft must be savable");
    assert_eq!(
        draft.enabled_clients.len(),
        token_monitor_lite::catalog::catalog().clients.len()
    );
    assert!(
        controller
            .presentation()
            .settings
            .validation_notice
            .is_empty()
    );
}

#[test]
fn limit_credential_entry_is_draft_only_and_follows_the_selected_provider() {
    let mut controller = UiController::new();
    assert!(controller.accept_application_snapshot(application_snapshot(
        1,
        7,
        "UTC",
        None,
        None,
        ImportReportView::default(),
    )));
    let settings = controller.presentation().settings;
    let ids = settings
        .limit_providers
        .iter()
        .map(|row| row.id.as_str())
        .collect::<Vec<_>>();
    assert_eq!(
        ids,
        [
            "opencode",
            "cursor",
            "antigravity",
            "cline",
            "factory",
            "kimi",
            "grok",
            "copilot",
            "mimo",
            "zai",
            "zaiteam",
            "deepseek",
            "minimax",
            "mistral",
            "openrouter",
            "volcengine",
            "stepfun",
            "workbuddy",
            "hark",
            "zed",
            "commandcode",
            "muse",
            "qoder",
            "devin",
            "typesafe",
            "ollama",
            "trae",
            "alibaba",
            "notion",
            "manus",
            "opendesign",
            "thirdparty",
        ]
    );
    assert_eq!(settings.selected_limit_provider, "zai");
    assert!(
        settings
            .limit_credential_fields
            .iter()
            .all(|field| field.draft_value.is_empty())
    );
    assert!(!settings.limit_credential_save_enabled);
    assert!(!settings.limit_credential_clear_enabled);

    // A non-secret setting change alone makes Save available.
    controller.set_limit_setting("zaiApiRegion", "bigmodel-cn");
    assert!(
        controller
            .presentation()
            .settings
            .limit_credential_save_enabled
    );

    controller.select_limit_provider("volcengine");
    let settings = controller.presentation().settings;
    assert_eq!(settings.selected_limit_provider, "volcengine");
    assert_eq!(settings.limit_credential_fields.len(), 5);
    assert!(
        settings
            .limit_credential_fields
            .iter()
            .all(|field| field.secret && field.draft_value.is_empty())
    );
    assert!(settings.limit_setting_options.is_empty());
    assert_eq!(settings.volcengine_region_draft, "cn-beijing");
    assert_eq!(settings.volcengine_agent_region_draft, "cn-beijing");
}

#[test]
fn trends_report_generation_speed_from_persisted_timed_counters() {
    use token_monitor_lite::accounting::TokenCounts as Counts;
    use token_monitor_lite::history::daily::{DailyRecord, DayState, Provenance, TimedCounts};
    let day = |value: &str| {
        chrono::NaiveDate::parse_from_str(value, "%Y-%m-%d")
            .expect("test date")
            .and_hms_opt(12, 0, 0)
            .expect("test time")
            .and_utc()
            .timestamp_millis()
    };
    let mut controller = UiController::new();
    controller.set_clock_ms(day("2026-11-13"));
    controller.accept_snapshot(snapshot(
        1,
        Counts::default(),
        vec![session(
            "claude",
            "today",
            "opus",
            day("2026-11-13"),
            Counts {
                output: 900,
                ..Counts::default()
            },
        )],
        Vec::new(),
        WatchStatus::Available,
    ));
    // No persisted history yet: the speed is explicitly absent, never "0 tok/s".
    let without = controller.presentation().trends;
    assert!(
        without.speed.contains("no timed output"),
        "an unmeasured window must say so, got {:?}",
        without.speed
    );

    // Now give the snapshot persisted timed counters: 1000 output over 10 s.
    let mut history = Vec::new();
    for (offset, output) in [(0_i64, 900_u64), (1, 100)] {
        let date = chrono::NaiveDate::parse_from_str("2026-11-13", "%Y-%m-%d")
            .expect("date")
            .checked_sub_days(chrono::Days::new(offset as u64))
            .expect("day")
            .format("%Y-%m-%d")
            .to_string();
        history.push(DailyRecord {
            day: date,
            client: "claude".to_owned(),
            model: "opus".to_owned(),
            tokens: Counts {
                output,
                ..Counts::default()
            },
            state: DayState::Observed,
            timed: TimedCounts {
                output,
                duration_ms: 5_000,
            },
            provenance: Provenance::Live,
        });
    }
    controller.accept_application_snapshot(application_snapshot_with_history(history));
    let trends = controller.presentation().trends;
    assert!(
        trends.speed.contains("100 tok/s"),
        "1000 output over 10 s is 100 tok/s, got {:?}",
        trends.speed
    );
}
