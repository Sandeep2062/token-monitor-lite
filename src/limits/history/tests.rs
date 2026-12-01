//! Tests for quota history: retention, gaps, resets, migration and alerts.

use super::*;
use crate::limits::provider::LimitSource;
use crate::limits::status::LimitStatus;
use crate::limits::window::{WindowKind, WindowMetric};

fn local_ms(year: i32, month: u32, day: u32, hour: u32) -> i64 {
    use chrono::TimeZone;
    Local
        .with_ymd_and_hms(year, month, day, hour, 0, 0)
        .earliest()
        .expect("local instant")
        .timestamp_millis()
}

fn percent_window(label: &str, used: f64, limit: f64) -> Window {
    Window {
        used: Some(used),
        limit: Some(limit),
        used_percent: Some(used / limit * 100.0),
        label: Some(label.to_owned()),
        resets_at: Some(iso(local_ms(2026, 12, 1, 12))),
        window_minutes: Some(300),
        ..Window::new(WindowKind::Session)
    }
    .normalize()
}

fn row_at(windows: Vec<Window>, at_ms: i64) -> LimitsProvider {
    let mut row = LimitsProvider::new("claude", LimitStatus::Ok, LimitSource::Api);
    row.account_key = "account-a".to_owned();
    row.account_label = "Work".to_owned();
    row.updated_at = Some(iso(at_ms));
    row.windows = windows;
    row
}

fn point(id: &str, at_ms: i64, used: f64) -> WindowPoint {
    WindowPoint::measured(
        id,
        at_ms,
        Reading {
            value: used,
            unit: "pp".to_owned(),
            balance: false,
            basis: Some("100".to_owned()),
        },
        300_000,
    )
}

fn store() -> HistoryStore {
    HistoryStore::in_memory().expect("in-memory history")
}

#[test]
fn an_unchanged_reading_extends_one_interval_instead_of_adding_rows() {
    let mut history = store();
    let base = local_ms(2026, 11, 20, 10);
    let mut first = point("w", base, 40.0);
    first.reset_ms = Some(local_ms(2026, 12, 1, 12));
    history
        .record(
            &[RecordAction {
                account: "a".to_owned(),
                windows: vec![first],
                snapshot: true,
            }],
            base,
        )
        .expect("record");

    let mut later = point("w", base + 300_000, 40.0);
    later.reset_ms = Some(local_ms(2026, 12, 1, 12));
    let action = RecordAction {
        account: "a".to_owned(),
        windows: vec![later],
        snapshot: true,
    };
    history.record(&[action], base + 300_000).expect("record");

    let runs: i64 = history
        .connection
        .query_row("SELECT COUNT(*) FROM runs WHERE stream = 'w'", [], |row| {
            row.get(0)
        })
        .expect("count");
    assert_eq!(runs, 1, "an unchanged value is stored once");
}

#[test]
fn a_value_change_starts_a_new_interval_and_is_measured_that_day() {
    let mut history = store();
    let base = local_ms(2026, 11, 20, 10);
    for (offset, used) in [(0, 10.0), (300_000, 25.0)] {
        let mut next = point("w", base + offset, used);
        next.reset_ms = Some(local_ms(2026, 12, 1, 12));
        history
            .record(
                &[RecordAction {
                    account: "a".to_owned(),
                    windows: vec![next],
                    snapshot: true,
                }],
                base + offset,
            )
            .expect("record");
    }
    let daily = history
        .daily("w", "2026-11-20", "2026-11-20")
        .expect("daily");
    assert_eq!(daily.len(), 1);
    assert_eq!(daily[0].value, Some(15.0));
    assert!(!daily[0].uncertain);
    assert_eq!(daily[0].observations, 2);
}

#[test]
fn a_sampling_gap_marks_the_days_unknown_rather_than_measuring_zero() {
    let mut history = store();
    let base = local_ms(2026, 11, 20, 10);
    for (offset, used) in [(0, 10.0), (86_400_000 * 2, 30.0)] {
        let mut next = point("w", base + offset, used);
        next.reset_ms = Some(local_ms(2026, 12, 1, 12));
        history
            .record(
                &[RecordAction {
                    account: "a".to_owned(),
                    windows: vec![next],
                    snapshot: true,
                }],
                base + offset,
            )
            .expect("record");
    }
    let daily = history
        .daily("w", "2026-11-20", "2026-11-22")
        .expect("daily");
    let values = daily
        .iter()
        .map(|day| (day.day.as_str(), day.value, day.uncertain))
        .collect::<Vec<_>>();
    // The first day has a measured interval; the gap days are unknown, and the
    // change across the gap is unallocated instead of attributed to a day.
    assert_eq!(
        values[0],
        ("2026-11-20", None, true),
        "one reading measures no interval, and the gap makes the day unknown"
    );
    assert_eq!(values[1].1, None, "a gap day draws nothing");
    assert!(values[1].2, "a gap day is uncertain, not zero");
    assert!(daily.iter().any(|day| day.unallocated > 0.0));
}

#[test]
fn a_reset_splits_the_curve_and_counts() {
    let mut history = store();
    let base = local_ms(2026, 11, 20, 10);
    // The first reading sits near the end of one cycle.
    let mut first = point("w", base, 90.0);
    first.reset_ms = Some(base + 3_600_000);
    let mut second = point("w", base + 3_600_000, 5.0);
    second.reset_ms = Some(base + 3_600_000 + 5 * 3_600_000);
    for (at, window) in [(base, first), (base + 3_600_000, second)] {
        history
            .record(
                &[RecordAction {
                    account: "a".to_owned(),
                    windows: vec![window],
                    snapshot: true,
                }],
                at,
            )
            .expect("record");
    }
    let daily = history
        .daily("w", "2026-11-20", "2026-11-21")
        .expect("daily");
    let resets: u32 = daily.iter().map(|day| day.resets).sum();
    assert_eq!(resets, 1, "a drop with a moved deadline is a reset");
    assert!(
        daily.iter().all(|day| day.value.unwrap_or(0.0) == 0.0),
        "a reset is not consumption"
    );
}

#[test]
fn retention_keeps_180_days_of_detail_and_730_of_summaries() {
    let mut history = store();
    let now = local_ms(2026, 11, 30, 12);
    let old = retention_start(now, DETAIL_DAYS) - 5 * 86_400_000;
    let recent = now - 3_600_000;

    for (at, id) in [(old, "old"), (recent, "recent")] {
        let mut window = point(id, at, 20.0);
        window.reset_ms = Some(local_ms(2026, 12, 1, 12));
        history
            .record(
                &[RecordAction {
                    account: "a".to_owned(),
                    windows: vec![window],
                    snapshot: true,
                }],
                at,
            )
            .expect("record");
    }
    // A daily summary older than the detail horizon survives on its own. The
    // stream row is required: foreign keys are on, exactly as in production.
    history
        .connection
        .execute(
            "INSERT INTO streams(id, account) VALUES ('archive', 'a')",
            [],
        )
        .expect("seed stream");
    history
        .connection
        .execute(
            "INSERT INTO daily(stream, day, value, observations) VALUES ('archive', ?1, 3.0, 1)",
            params![day_key(old).expect("day")],
        )
        .expect("seed summary");

    history.prune(now).expect("prune");

    let detail: i64 = history
        .connection
        .query_row(
            "SELECT COUNT(*) FROM coverage WHERE at < ?1",
            params![retention_start(now, DETAIL_DAYS)],
            |row| row.get(0),
        )
        .expect("count");
    assert_eq!(detail, 0, "detail before the horizon is gone");

    let summaries: i64 = history
        .connection
        .query_row(
            "SELECT COUNT(*) FROM daily WHERE stream = 'archive'",
            [],
            |row| row.get(0),
        )
        .expect("count");
    assert_eq!(summaries, 1, "a summary inside 730 days survives");

    let too_old = day_key(retention_start(now, DAILY_DAYS) - 86_400_000).expect("day");
    history
        .connection
        .execute(
            "INSERT INTO daily(stream, day, value) VALUES ('archive', ?1, 1.0)",
            params![too_old],
        )
        .expect("seed");
    history.prune(now).expect("prune again");
    let pruned: i64 = history
        .connection
        .query_row(
            "SELECT COUNT(*) FROM daily WHERE day = ?1",
            params![too_old],
            |row| row.get(0),
        )
        .expect("count");
    assert_eq!(pruned, 0, "a summary older than 730 days is pruned");
}

#[test]
fn a_pruned_interval_keeps_one_baseline_for_the_next_gap() {
    let mut history = store();
    let now = local_ms(2026, 11, 30, 12);
    let old = retention_start(now, DETAIL_DAYS) - 10 * 86_400_000;
    let mut window = point("w", old, 30.0);
    window.reset_ms = Some(local_ms(2026, 12, 1, 12));
    history
        .record(
            &[RecordAction {
                account: "a".to_owned(),
                windows: vec![window],
                snapshot: true,
            }],
            old,
        )
        .expect("record");
    history.prune(now).expect("prune");

    let runs: i64 = history
        .connection
        .query_row("SELECT COUNT(*) FROM runs WHERE stream = 'w'", [], |row| {
            row.get(0)
        })
        .expect("count");
    assert_eq!(runs, 1, "one baseline run survives past the detail horizon");
    let coverage: i64 = history
        .connection
        .query_row("SELECT COUNT(*) FROM coverage", [], |row| row.get(0))
        .expect("count");
    assert_eq!(coverage, 0, "but it is not queryable detail");
}

#[test]
fn retention_runs_once_per_local_day() {
    let mut history = store();
    let now = local_ms(2026, 11, 30, 12);
    history.prune(now).expect("first prune");
    let stamp: String = history
        .connection
        .query_row(
            "SELECT value FROM history_meta WHERE key = 'maintained_day'",
            [],
            |row| row.get(0),
        )
        .expect("stamp");
    assert_eq!(stamp, "2026-11-30");
}

#[test]
fn the_preview_has_fourteen_days_and_leaves_unmeasured_days_blank() {
    let mut history = store();
    let now = local_ms(2026, 11, 30, 12);
    for (offset, used) in [(0, 10.0), (300_000, 20.0)] {
        let mut window = point("w", now - 3_600_000 + offset, used);
        window.reset_ms = Some(local_ms(2026, 12, 1, 12));
        history
            .record(
                &[RecordAction {
                    account: "a".to_owned(),
                    windows: vec![window],
                    snapshot: true,
                }],
                now - 3_600_000 + offset,
            )
            .expect("record");
    }
    let preview = history.preview("w", now).expect("preview");
    assert_eq!(preview.days.len(), PREVIEW_DAYS as usize);
    assert_eq!(preview.days.last().expect("today").day, "2026-11-30");
    assert_eq!(
        preview.days.last().and_then(|day| day.value),
        Some(10.0),
        "today's measured interval"
    );
    let blank = &preview.days[0];
    assert_eq!(blank.value, None, "a day with no measurement is blank");
}

#[test]
fn a_stale_or_failed_row_is_never_recorded() {
    let now = local_ms(2026, 11, 30, 12);
    let mut stale = row_at(vec![percent_window("session", 5.0, 100.0)], now);
    stale.stale = true;
    let mut failed = row_at(vec![percent_window("session", 5.0, 100.0)], now);
    failed.status = LimitStatus::Unavailable;
    let fresh = row_at(vec![percent_window("session", 5.0, 100.0)], now);

    let actions = actions_for(&[stale, failed, fresh], 300_000, "scope");
    assert_eq!(actions.len(), 1, "only the fresh success is history");
    assert_eq!(actions[0].account, account_id(&row_at(Vec::new(), now)));
}

#[test]
fn a_raw_only_window_ends_the_percentage_stream() {
    let now = local_ms(2026, 11, 30, 12);
    let wallet = Window {
        metric: Some(WindowMetric::Credits),
        remaining: Some(4.0),
        limit: Some(10.0),
        show_meter: false,
        label: Some("wallet".to_owned()),
        ..Window::new(WindowKind::Billing)
    };
    let actions = actions_for(&[row_at(vec![wallet], now)], 300_000, "scope");
    assert_eq!(actions.len(), 1);
    let kinds = actions[0]
        .windows
        .iter()
        .map(|window| {
            (
                window.reading.is_none(),
                window.reading.as_ref().map(|r| r.unit.clone()),
            )
        })
        .collect::<Vec<_>>();
    assert!(
        kinds.contains(&(true, None)),
        "a missing percentage interrupts the old stream"
    );
    assert!(kinds.iter().any(|(_, unit)| unit.as_deref() != Some("pp")));
}

#[test]
fn the_trend_starts_at_the_advertised_cycle_when_bounds_are_known() {
    let now = local_ms(2026, 11, 30, 12);
    let reset = local_ms(2026, 11, 30, 18);
    let window = Window {
        resets_at: Some(iso(reset)),
        window_minutes: Some(300),
        ..Window::new(WindowKind::Session)
    };
    assert_eq!(trend_start(&window, now), reset - 300 * 60_000);

    let unknown = Window::new(WindowKind::Billing);
    assert_eq!(
        trend_start(&unknown, now),
        now - PREVIEW_DAYS * 86_400_000,
        "without bounds the axis is the labelled recent range"
    );
}

#[test]
fn a_same_time_reading_adds_nothing() {
    let mut history = store();
    let at = local_ms(2026, 11, 20, 10);
    let mut window = point("w", at, 40.0);
    window.reset_ms = Some(local_ms(2026, 12, 1, 12));
    let action = RecordAction {
        account: "a".to_owned(),
        windows: vec![window],
        snapshot: true,
    };
    history
        .record(std::slice::from_ref(&action), at)
        .expect("record");
    history.record(&[action], at).expect("record again");
    let observations: i64 = history
        .connection
        .query_row(
            "SELECT observations FROM daily WHERE stream = 'w'",
            [],
            |row| row.get(0),
        )
        .expect("count");
    assert_eq!(observations, 1, "a repeated instant is not a new sample");
}

#[test]
fn a_missing_window_interrupts_the_interval() {
    let mut history = store();
    let base = local_ms(2026, 11, 20, 10);
    let mut window = point("w", base, 40.0);
    window.reset_ms = Some(local_ms(2026, 12, 1, 12));
    history
        .record(
            &[RecordAction {
                account: "a".to_owned(),
                windows: vec![window],
                snapshot: true,
            }],
            base,
        )
        .expect("record");

    let next = base + 300_000;
    history
        .record(
            &[RecordAction {
                account: "a".to_owned(),
                windows: vec![WindowPoint::missing("w", next, 300_000)],
                snapshot: true,
            }],
            next,
        )
        .expect("interrupt");

    let flag: i64 = history
        .connection
        .query_row(
            "SELECT break_after FROM runs WHERE stream = 'w'",
            [],
            |row| row.get(0),
        )
        .expect("flag");
    assert_eq!(flag, 1, "a confirmed missing quota breaks the curve");
}

#[test]
fn a_v1_database_is_backed_up_and_migrated() {
    let directory = std::env::temp_dir().join(format!(
        "tm-history-{}-{}",
        std::process::id(),
        local_ms(2026, 11, 30, 12)
    ));
    std::fs::create_dir_all(&directory).expect("directory");
    let path = directory.join("limits-history.sqlite");
    {
        let connection = Connection::open(&path).expect("open");
        connection.execute_batch(SCHEMA_V1).expect("v1 schema");
        connection
            .execute_batch(
                "INSERT INTO streams(id, account) VALUES ('w', 'a');
                 INSERT INTO runs(stream, at, until, value, unit, balance, reset, interval)
                   VALUES ('w', 1, 1, 42.0, 'pp', 0, NULL, 300000);",
            )
            .expect("seed");
        connection
            .pragma_update(None, "user_version", 1)
            .expect("version");
    }

    let backup_directory = directory.join("backups");
    let backup = migrate_with_backup(&path, &backup_directory).expect("migrate");
    assert!(backup.exists(), "the backup is kept");

    // The backup still opens at the pre-migration version with its row intact.
    let backup_version: i64 = {
        let connection = Connection::open(&backup).expect("open backup");
        connection
            .query_row("PRAGMA user_version", [], |row| row.get(0))
            .expect("version")
    };
    assert_eq!(backup_version, 1);

    let store = HistoryStore::open(&path).expect("open migrated");
    let version: i64 = store
        .connection
        .query_row("PRAGMA user_version", [], |row| row.get(0))
        .expect("version");
    assert_eq!(version, SCHEMA_VERSION);
    // A seeded run with no coverage is a baseline, not queryable detail, so the
    // migration is verified against the table it actually lives in.
    let (runs, value): (i64, f64) = store
        .connection
        .query_row(
            "SELECT COUNT(*), MAX(value) FROM runs WHERE stream = 'w'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .expect("count");
    assert_eq!(runs, 1, "the seeded run survives the migration");
    assert_eq!(value, 42.0);
    drop(store);

    let _ = std::fs::remove_dir_all(&directory);
}

#[test]
fn a_future_schema_is_refused_not_downgraded() {
    let directory = std::env::temp_dir().join(format!(
        "tm-history-future-{}-{}",
        std::process::id(),
        local_ms(2026, 11, 30, 12)
    ));
    std::fs::create_dir_all(&directory).expect("directory");
    let path = directory.join("limits-history.sqlite");
    {
        let connection = Connection::open(&path).expect("open");
        connection
            .pragma_update(None, "user_version", SCHEMA_VERSION + 1)
            .expect("version");
    }
    let error = HistoryStore::open(&path).expect_err("future schema");
    assert!(matches!(error, HistoryError::UnsupportedSchema(_)));
    let _ = std::fs::remove_dir_all(&directory);
}

#[test]
fn a_non_file_path_is_refused() {
    let directory = std::env::temp_dir().join(format!(
        "tm-history-dir-{}-{}",
        std::process::id(),
        local_ms(2026, 11, 30, 12)
    ));
    std::fs::create_dir_all(&directory).expect("directory");
    let error = HistoryStore::open(&directory).expect_err("a directory is not a database");
    assert!(
        matches!(
            error,
            HistoryError::NotAFile | HistoryError::Io(_) | HistoryError::Sqlite
        ),
        "a directory never becomes a database, got {error:?}"
    );
    let _ = std::fs::remove_dir_all(&directory);
}

#[test]
fn a_low_quota_alerts_once_and_recovers() {
    let now = local_ms(2026, 11, 30, 12);
    let history = store();
    let settings = AlertSettings::new();
    let mut state = AlertState::new();
    let notifier = RecordingNotifier::default();

    let tight = row_at(vec![percent_window("session", 95.0, 100.0)], now);
    let alerts = deliver(
        std::slice::from_ref(&tight),
        &history,
        &settings,
        &mut state,
        &notifier,
        now,
    );
    assert_eq!(alerts.len(), 1);
    assert_eq!(alerts[0].kind, AlertKind::Quota);

    // The same condition on the next refresh does not notify again.
    let again = deliver(
        std::slice::from_ref(&tight),
        &history,
        &settings,
        &mut state,
        &notifier,
        now + 300_000,
    );
    assert!(again.is_empty());
    assert_eq!(notifier.alerts().len(), 1);

    // Recovery clears the latch, so the next crossing fires.
    let recovered = row_at(vec![percent_window("session", 10.0, 100.0)], now + 600_000);
    deliver(
        std::slice::from_ref(&recovered),
        &history,
        &settings,
        &mut state,
        &notifier,
        now + 600_000,
    );
    let crossed = deliver(
        std::slice::from_ref(&tight),
        &history,
        &settings,
        &mut state,
        &notifier,
        now + 900_000,
    );
    assert_eq!(crossed.len(), 1);
}

#[test]
fn a_hidden_account_never_alerts() {
    let now = local_ms(2026, 11, 30, 12);
    let history = store();
    let row = row_at(vec![percent_window("session", 95.0, 100.0)], now);
    let mut settings = AlertSettings::new();
    settings.hide(&row);
    let mut state = AlertState::new();
    let alerts = evaluate(&[row], &history, &settings, &mut state, now);
    assert!(alerts.is_empty(), "a hidden account supplies no alerts");
}

#[test]
fn per_account_selection_overrides_the_provider_default() {
    let now = local_ms(2026, 11, 30, 12);
    let row = row_at(vec![percent_window("session", 95.0, 100.0)], now);
    let mut settings = AlertSettings::new();
    settings.providers.insert(
        "claude".to_owned(),
        [AlertKind::Reset].into_iter().collect(),
    );
    assert!(!settings.wants(&row, AlertKind::Quota));
    settings
        .accounts
        .insert(account_id(&row), [AlertKind::Quota].into_iter().collect());
    assert!(settings.wants(&row, AlertKind::Quota));
    assert!(!settings.wants(&row, AlertKind::Reset));
}

#[test]
fn a_disable_switch_silences_every_kind() {
    let now = local_ms(2026, 11, 30, 12);
    let row = row_at(vec![percent_window("session", 99.0, 100.0)], now);
    let mut settings = AlertSettings::new();
    settings.enabled = false;
    for kind in AlertKind::all() {
        assert!(!settings.wants(&row, kind));
    }
}

#[test]
fn a_measured_burn_rate_reports_minutes_remaining() {
    let mut history = store();
    let now = local_ms(2026, 11, 30, 12);
    let window = percent_window("session", 50.0, 100.0);
    let key = window_key(&window);
    let reading = percent_identity(&window);
    let id = window_id("claude", "account-a", &key, &reading);

    // 20 points consumed over two hours: 10 points an hour, 50 left.
    for (offset, used) in [(2 * 3_600_000, 30.0), (0, 50.0)] {
        let mut point = point(&id, now - offset, used);
        point.reset_ms = Some(local_ms(2026, 12, 1, 12));
        history
            .record(
                &[RecordAction {
                    account: "a".to_owned(),
                    windows: vec![point],
                    snapshot: true,
                }],
                now - offset,
            )
            .expect("record");
    }
    let row = row_at(vec![window], now);
    let minutes = burn_rate_minutes_remaining(&history, &row, now).expect("rate");
    assert!(
        (minutes - 300.0).abs() < 5.0,
        "50 points at 10/hour is five hours, got {minutes}"
    );
}

#[test]
fn no_measured_slope_means_no_burn_estimate() {
    let history = store();
    let now = local_ms(2026, 11, 30, 12);
    let row = row_at(vec![percent_window("session", 50.0, 100.0)], now);
    assert_eq!(burn_rate_minutes_remaining(&history, &row, now), None);
}

#[test]
fn an_older_reading_never_replaces_a_newer_one() {
    let mut history = store();
    let now = local_ms(2026, 11, 20, 10);
    for (offset, used) in [(0, 10.0), (300_000, 40.0)] {
        let mut window = point("w", now + offset, used);
        window.reset_ms = Some(local_ms(2026, 12, 1, 12));
        history
            .record(
                &[RecordAction {
                    account: "a".to_owned(),
                    windows: vec![window],
                    snapshot: true,
                }],
                now + offset,
            )
            .expect("record");
    }
    // A late report of an older observation adds nothing.
    let mut stale = point("w", now, 99.0);
    stale.reset_ms = Some(local_ms(2026, 12, 1, 12));
    history
        .record(
            &[RecordAction {
                account: "a".to_owned(),
                windows: vec![stale],
                snapshot: true,
            }],
            now + 600_000,
        )
        .expect("record");
    let points = history.points("w", 0, i64::MAX).expect("points");
    assert_eq!(points.last().map(|point| point.value), Some(40.0));
}

#[test]
fn a_sub_point_rounding_dip_is_ignored_not_a_reset() {
    let mut history = store();
    let base = local_ms(2026, 11, 20, 10);
    let reset = local_ms(2026, 12, 1, 12);
    for (offset, used) in [(0, 40.0), (300_000, 39.4)] {
        let mut window = point("w", base + offset, used);
        window.reset_ms = Some(reset);
        history
            .record(
                &[RecordAction {
                    account: "a".to_owned(),
                    windows: vec![window],
                    snapshot: true,
                }],
                base + offset,
            )
            .expect("record");
    }
    let runs: i64 = history
        .connection
        .query_row("SELECT COUNT(*) FROM runs WHERE stream = 'w'", [], |row| {
            row.get(0)
        })
        .expect("count");
    assert_eq!(runs, 1, "a 0.6-point dip is rounding, not a new interval");
    let resets: u32 = history
        .daily("w", "2026-11-20", "2026-11-20")
        .expect("daily")
        .iter()
        .map(|day| day.resets)
        .sum();
    assert_eq!(resets, 0, "rounding never counts as a reset");
}

#[test]
fn a_full_point_dip_is_a_real_reset() {
    let mut history = store();
    let base = local_ms(2026, 11, 20, 10);
    let reset = local_ms(2026, 12, 1, 12);
    for (offset, used) in [(0, 40.0), (300_000, 39.0)] {
        let mut window = point("w", base + offset, used);
        window.reset_ms = Some(reset);
        history
            .record(
                &[RecordAction {
                    account: "a".to_owned(),
                    windows: vec![window],
                    snapshot: true,
                }],
                base + offset,
            )
            .expect("record");
    }
    let resets: u32 = history
        .daily("w", "2026-11-20", "2026-11-20")
        .expect("daily")
        .iter()
        .map(|day| day.resets)
        .sum();
    assert_eq!(resets, 1, "a whole point is beyond rounding tolerance");
}

#[test]
fn a_reference_database_validates_and_is_adopted() {
    let directory = std::env::temp_dir().join(format!(
        "tm-history-import-{}-{}",
        std::process::id(),
        local_ms(2026, 11, 30, 12)
    ));
    std::fs::create_dir_all(&directory).expect("directory");
    let path = directory.join("limits-history.sqlite");
    let now = local_ms(2026, 11, 30, 12);
    let at = now - 3_600_000;

    {
        let connection = Connection::open(&path).expect("open");
        connection.execute_batch(SCHEMA_V1).expect("schema");
        connection
            .execute_batch(
                "INSERT INTO streams(id, account) VALUES ('imported', 'acct');
                 INSERT INTO runs(stream, at, until, value, unit, balance, reset, interval)
                   VALUES ('imported', 1, 1, 12.0, 'pp', 0, NULL, 300000);",
            )
            .expect("seed");
        connection
            .execute(
                "INSERT INTO daily(stream, day, value, observations) VALUES ('imported', ?1, 4.0, 2)",
                params![day_key(at).expect("day")],
            )
            .expect("daily");
        connection
            .pragma_update(None, "user_version", 1)
            .expect("version");
    }

    inspect_importable(&path).expect("a reference database is importable");

    let mut store = HistoryStore::in_memory().expect("store");
    let adopted = adopt_import(&mut store, &path).expect("adopt");
    assert_eq!(adopted, 2, "one run and one daily summary");
    // The reference seed has no coverage, so its run is a baseline rather than
    // queryable detail — exactly how this build treats its own bare runs.
    let runs: i64 = store
        .connection
        .query_row(
            "SELECT COUNT(*) FROM runs WHERE stream = 'imported'",
            [],
            |row| row.get(0),
        )
        .expect("count");
    assert_eq!(runs, 1, "the imported run is present");
    let daily = store
        .daily(
            "imported",
            &day_key(at).expect("day"),
            &day_key(at).expect("day"),
        )
        .expect("daily");
    assert_eq!(daily[0].value, Some(4.0));

    // Adoption is idempotent: a second pass adds nothing. The summary and the
    // run are already at least as new as the file's.
    let again = adopt_import(&mut store, &path).expect("adopt again");
    assert_eq!(again, 0, "a second pass adopts nothing");

    let _ = std::fs::remove_dir_all(&directory);
}

#[test]
fn an_import_with_a_missing_table_is_refused() {
    let directory = std::env::temp_dir().join(format!(
        "tm-history-bad-{}-{}",
        std::process::id(),
        local_ms(2026, 11, 30, 12)
    ));
    std::fs::create_dir_all(&directory).expect("directory");
    let path = directory.join("limits-history.sqlite");
    {
        let connection = Connection::open(&path).expect("open");
        connection
            .execute_batch("CREATE TABLE streams(id TEXT PRIMARY KEY, account TEXT NOT NULL);")
            .expect("partial schema");
    }
    let error = inspect_importable(&path).expect_err("a partial schema is not importable");
    assert!(matches!(error, HistoryError::Sqlite));

    let mut store = HistoryStore::in_memory().expect("store");
    assert!(adopt_import(&mut store, &path).is_err());
    let _ = std::fs::remove_dir_all(&directory);
}

#[test]
fn an_import_never_displaces_a_newer_local_observation() {
    let directory = std::env::temp_dir().join(format!(
        "tm-history-newer-{}-{}",
        std::process::id(),
        local_ms(2026, 11, 30, 12)
    ));
    std::fs::create_dir_all(&directory).expect("directory");
    let path = directory.join("limits-history.sqlite");
    let now = local_ms(2026, 11, 30, 12);
    {
        let connection = Connection::open(&path).expect("open");
        connection.execute_batch(SCHEMA_V1).expect("schema");
        connection
            .execute_batch(
                "INSERT INTO streams(id, account) VALUES ('w', 'a');
                 INSERT INTO runs(stream, at, until, value, unit, balance, reset, interval)
                   VALUES ('w', 1, 1, 10.0, 'pp', 0, NULL, 300000);",
            )
            .expect("seed");
        connection
            .pragma_update(None, "user_version", 1)
            .expect("version");
    }

    let mut store = HistoryStore::in_memory().expect("store");
    let mut window = point("w", now, 80.0);
    window.reset_ms = Some(local_ms(2026, 12, 1, 12));
    store
        .record(
            &[RecordAction {
                account: "a".to_owned(),
                windows: vec![window],
                snapshot: true,
            }],
            now,
        )
        .expect("record");

    adopt_import(&mut store, &path).expect("adopt");
    let points = store.points("w", 0, i64::MAX).expect("points");
    assert_eq!(
        points.last().map(|point| point.value),
        Some(80.0),
        "the newer local reading stands"
    );
    let _ = std::fs::remove_dir_all(&directory);
}
