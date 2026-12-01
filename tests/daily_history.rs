//! Daily history persistence, retention and unknown-vs-zero, through the store.

use std::collections::BTreeMap;
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};

use chrono::NaiveDate;
use token_monitor_lite::accounting::TokenCounts;
use token_monitor_lite::discovery::{HostPaths, HostPlatform, discover};
use token_monitor_lite::history::daily::{
    self, DailyRecord, DayState, HISTORY_DAYS, Provenance, Speed, TimedCounts,
};
use token_monitor_lite::storage::StoreHandle;

static NEXT: AtomicUsize = AtomicUsize::new(0);

struct Tree(PathBuf);

impl Tree {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!(
            "tm-daily-history-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&path).unwrap();
        Self(path)
    }

    fn paths(&self) -> HostPaths {
        HostPaths {
            platform: HostPlatform::Linux,
            home: self.0.clone(),
            app_data: None,
            local_app_data: None,
            xdg_config_home: None,
            xdg_data_home: None,
            xdg_state_home: None,
            legacy_shared_override: Some(self.0.join("legacy-shared")),
            native_data_override: Some(self.0.join("native-private")),
            enabled_clients: ["claude".to_owned()].into_iter().collect(),
            env_paths: BTreeMap::new(),
        }
    }
}

impl Drop for Tree {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn today() -> NaiveDate {
    daily::parse_day("2026-11-30").unwrap()
}

fn record(day: &str, client: &str, model: &str, input: u64, state: DayState) -> DailyRecord {
    DailyRecord {
        day: day.to_owned(),
        client: client.to_owned(),
        model: model.to_owned(),
        tokens: TokenCounts {
            input,
            ..TokenCounts::default()
        },
        state,
        timed: TimedCounts::ZERO,
        provenance: Provenance::Live,
    }
}

#[test]
fn daily_history_round_trips_through_the_store() {
    let tree = Tree::new();
    let discovery = discover(&tree.paths()).unwrap();
    let (store, _) = StoreHandle::open(discovery.native.clone()).unwrap();

    let rows = vec![
        record("2026-11-28", "claude", "opus", 10, DayState::Observed),
        record("2026-11-29", "claude", "opus", 20, DayState::Observed),
        record("2026-11-30", "claude", "opus", 0, DayState::Empty),
    ];
    let written = store.commit_daily_history(rows, today()).unwrap();
    assert_eq!(written, 3);

    let stored = store.daily_history(today()).unwrap();
    assert_eq!(stored.len(), 3);
    assert_eq!(stored[0].day, "2026-11-28");
    assert_eq!(stored[1].tokens.input, 20);
    // An empty day survives as a measured zero, not as an absent row.
    assert_eq!(stored[2].state, DayState::Empty);
}

#[test]
fn an_unknown_day_is_never_stored_as_a_zero() {
    let tree = Tree::new();
    let discovery = discover(&tree.paths()).unwrap();
    let (store, _) = StoreHandle::open(discovery.native.clone()).unwrap();

    let rows = vec![
        record("2026-11-29", "claude", "opus", 5, DayState::Observed),
        record("2026-11-30", "claude", "opus", 0, DayState::Unknown),
    ];
    store.commit_daily_history(rows, today()).unwrap();

    let stored = store.daily_history(today()).unwrap();
    assert_eq!(stored.len(), 1, "an unknown day leaves no row at all");
    assert!(stored.iter().all(|row| row.day != "2026-11-30"));

    // Through the view, the day is still present and still unknown.
    let days = daily::pack(&stored, today(), 3).unwrap();
    let missing = days
        .iter()
        .find(|row| row.day == daily::parse_day("2026-11-30").unwrap())
        .unwrap();
    assert_eq!(missing.state, DayState::Unknown);
}

#[test]
fn a_second_commit_replaces_the_window_without_duplicating() {
    let tree = Tree::new();
    let discovery = discover(&tree.paths()).unwrap();
    let (store, _) = StoreHandle::open(discovery.native.clone()).unwrap();

    store
        .commit_daily_history(
            vec![record(
                "2026-11-30",
                "claude",
                "opus",
                10,
                DayState::Observed,
            )],
            today(),
        )
        .unwrap();
    // The same day re-reported with a larger total: a scan re-reports the whole day.
    store
        .commit_daily_history(
            vec![record(
                "2026-11-30",
                "claude",
                "opus",
                99,
                DayState::Observed,
            )],
            today(),
        )
        .unwrap();

    let stored = store.daily_history(today()).unwrap();
    assert_eq!(stored.len(), 1, "one row per day/client/model");
    assert_eq!(stored[0].tokens.input, 99);
}

#[test]
fn a_day_beyond_retention_is_not_persisted() {
    let tree = Tree::new();
    let discovery = discover(&tree.paths()).unwrap();
    let (store, _) = StoreHandle::open(discovery.native.clone()).unwrap();

    let too_old = today()
        .checked_sub_days(chrono::Days::new(HISTORY_DAYS as u64 + 10))
        .unwrap()
        .format("%Y-%m-%d")
        .to_string();
    store
        .commit_daily_history(
            vec![
                record(&too_old, "claude", "opus", 100, DayState::Observed),
                record("2026-11-30", "claude", "opus", 5, DayState::Observed),
            ],
            today(),
        )
        .unwrap();

    let stored = store.daily_history(today()).unwrap();
    assert_eq!(stored.len(), 1, "a day past retention is dropped");
    assert_eq!(stored[0].day, "2026-11-30");
}

#[test]
fn timed_counters_survive_the_store_and_sum_across_days() {
    let tree = Tree::new();
    let discovery = discover(&tree.paths()).unwrap();
    let (store, _) = StoreHandle::open(discovery.native.clone()).unwrap();

    let mut first = record("2026-11-29", "claude", "opus", 0, DayState::Observed);
    first.tokens.output = 100;
    first.timed = TimedCounts {
        output: 100,
        duration_ms: 1000,
    };
    let mut second = record("2026-11-30", "claude", "opus", 0, DayState::Observed);
    second.tokens.output = 900;
    second.timed = TimedCounts {
        output: 900,
        duration_ms: 9000,
    };
    store
        .commit_daily_history(vec![first, second], today())
        .unwrap();

    let stored = store.daily_history(today()).unwrap();
    let days = daily::pack(&stored, today(), 2).unwrap();
    let speed = Speed::from_days(&days);
    assert_eq!(speed.timed.output, 1000);
    assert_eq!(speed.timed.duration_ms, 10_000);
    let rate = speed.output_per_second.expect("rate");
    assert!((rate - 100.0).abs() < 0.001);
}

#[test]
fn the_history_table_is_separate_from_imported_sessions() {
    // Deleting archived sessions must not touch daily history: they are different
    // tables with different retention. This is the property the feature exists for.
    let tree = Tree::new();
    let discovery = discover(&tree.paths()).unwrap();
    let (store, _) = StoreHandle::open(discovery.native.clone()).unwrap();
    store
        .commit_daily_history(
            vec![record(
                "2026-11-30",
                "claude",
                "opus",
                42,
                DayState::Observed,
            )],
            today(),
        )
        .unwrap();
    let snapshot = store.snapshot().unwrap();
    assert!(
        snapshot.sessions.is_empty(),
        "daily history does not create an imported session"
    );
    let stored = store.daily_history(today()).unwrap();
    assert_eq!(stored.len(), 1);
    assert_eq!(stored[0].tokens.input, 42);
}
