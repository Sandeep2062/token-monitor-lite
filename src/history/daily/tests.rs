//! Tests for daily history: retention, unknown-vs-zero, rollups and speed.

use super::*;

fn day(value: &str) -> NaiveDate {
    parse_day(value).expect("day")
}

fn record(date: &str, client: &str, model: &str, total: u64) -> DailyRecord {
    DailyRecord {
        day: date.to_owned(),
        client: client.to_owned(),
        model: model.to_owned(),
        tokens: TokenCounts {
            input: total,
            ..TokenCounts::default()
        },
        state: DayState::Observed,
        timed: TimedCounts::ZERO,
        provenance: Provenance::Live,
    }
}

fn timed_record(date: &str, output: u64, duration_ms: u64) -> DailyRecord {
    DailyRecord {
        day: date.to_owned(),
        client: "claude".to_owned(),
        model: "opus".to_owned(),
        tokens: TokenCounts {
            output,
            ..TokenCounts::default()
        },
        state: DayState::Observed,
        timed: TimedCounts {
            output,
            duration_ms,
        },
        provenance: Provenance::Live,
    }
}

#[test]
fn the_window_is_inclusive_and_bounded() {
    let today = day("2026-11-30");
    let start = window_start(today, HISTORY_DAYS).expect("start");
    assert_eq!(
        today.signed_duration_since(start).num_days(),
        (HISTORY_DAYS - 1) as i64
    );
    assert_eq!(window_start(today, 1).expect("one day"), today);
}

#[test]
fn a_window_over_the_cap_is_refused() {
    let today = day("2026-11-30");
    assert!(matches!(
        window_start(today, HISTORY_DAYS + 1),
        Err(HistoryError::Window(_))
    ));
    assert!(matches!(
        window_start(today, 0),
        Err(HistoryError::Window(_))
    ));
}

#[test]
fn every_day_in_the_window_is_present() {
    let today = day("2026-11-30");
    let days = pack(&[], today, 10).expect("pack");
    assert_eq!(days.len(), 10);
    assert!(days.iter().all(|row| row.state == DayState::Unknown));
}

#[test]
fn a_day_with_no_records_is_unknown_not_zero() {
    let today = day("2026-11-30");
    let days = pack(&[record("2026-11-30", "claude", "opus", 100)], today, 3).expect("pack");
    let missing = days
        .iter()
        .find(|row| row.day == day("2026-11-28"))
        .expect("day");
    assert_eq!(missing.state, DayState::Unknown);
    assert_ne!(missing.state, DayState::Empty);
    assert!(
        !missing.state.is_known(),
        "an unknown day must not contribute to a sum"
    );
}

#[test]
fn a_measured_empty_day_is_known_zero() {
    let today = day("2026-11-30");
    let mut empty = record("2026-11-30", "claude", "opus", 0);
    empty.state = DayState::Empty;
    let days = pack(&[empty], today, 1).expect("pack");
    assert_eq!(days[0].state, DayState::Empty);
    assert!(days[0].state.is_known());
    assert_eq!(days[0].total, 0, "an empty day is a measured zero");
}

#[test]
fn a_day_outside_the_window_is_dropped() {
    let today = day("2026-11-30");
    let old = "2024-01-01";
    let days = pack(&[record(old, "claude", "opus", 500)], today, 30).expect("pack");
    assert!(days.iter().all(|row| row.total == 0));
    assert_eq!(days.len(), 30);
}

#[test]
fn records_for_one_day_are_summed_once() {
    let today = day("2026-11-30");
    let days = pack(
        &[
            record("2026-11-30", "claude", "opus", 100),
            record("2026-11-30", "claude", "sonnet", 50),
            record("2026-11-30", "codex", "gpt-5", 25),
        ],
        today,
        1,
    )
    .expect("pack");
    assert_eq!(days[0].total, 175);
    assert_eq!(days[0].models.len(), 3);
}

#[test]
fn a_month_marks_a_partial_month_and_excludes_unknown_days() {
    let today = day("2026-11-30");
    let mut records = Vec::new();
    for day_of_month in 1..=29 {
        records.push(record(
            &format!("2026-11-{day_of_month:02}"),
            "claude",
            "opus",
            10,
        ));
    }
    // The 30th is missing, so the month is partial: 30 days in November.
    let days = pack(&records, today, 30).expect("pack");
    let months = months(&days);
    assert_eq!(months.len(), 1);
    assert_eq!(months[0].known_days, 29);
    assert_eq!(months[0].unknown_days, 1);
    assert!(!months[0].is_complete());
    assert_eq!(
        months[0].total, 290,
        "only the observed days contribute a total"
    );
}

#[test]
fn a_month_split_across_a_window_boundary_keeps_its_own_totals() {
    let today = day("2026-11-30");
    // A 40-day window reaches back into October.
    let days = pack(
        &[
            record("2026-11-01", "claude", "opus", 10),
            record("2026-10-25", "claude", "opus", 20),
        ],
        today,
        40,
    )
    .expect("pack");
    let months = months(&days);
    assert_eq!(months.len(), 2);
    assert_eq!(months[0].month, "2026-10");
    assert_eq!(months[0].total, 20);
    assert_eq!(months[1].month, "2026-11");
    assert_eq!(months[1].total, 10);
}

#[test]
fn a_live_capture_replaces_an_imported_row_for_the_same_day() {
    let today = day("2026-11-30");
    let imported = DailyRecord {
        provenance: Provenance::Imported,
        ..record("2026-11-30", "claude", "opus", 10)
    };
    let live = record("2026-11-30", "claude", "opus", 99);
    let merged = merge(&[imported], &[live], today);
    assert_eq!(merged.len(), 1);
    assert_eq!(merged[0].tokens.input, 99);
    assert_eq!(merged[0].provenance, Provenance::Live);
}

#[test]
fn an_imported_row_never_overwrites_a_live_one() {
    let today = day("2026-11-30");
    let live = record("2026-11-30", "claude", "opus", 99);
    let imported = DailyRecord {
        provenance: Provenance::Imported,
        ..record("2026-11-30", "claude", "opus", 1)
    };
    let merged = merge(std::slice::from_ref(&live), &[imported], today);
    assert_eq!(merged[0].tokens.input, 99);
}

#[test]
fn a_commit_does_not_delete_days_it_did_not_report() {
    let today = day("2026-11-30");
    let existing = vec![
        record("2026-11-28", "claude", "opus", 5),
        record("2026-11-29", "claude", "opus", 6),
    ];
    // The newest scan only reports today, which is normal for a watch tick.
    let merged = merge(
        &existing,
        &[record("2026-11-30", "claude", "opus", 7)],
        today,
    );
    assert_eq!(merged.len(), 3, "older days are retained");
}

#[test]
fn retention_drops_days_outside_the_window() {
    let today = day("2026-11-30");
    let too_old = today
        .checked_sub_days(Days::new(HISTORY_DAYS as u64 + 5))
        .expect("day")
        .format("%Y-%m-%d")
        .to_string();
    let merged = merge(&[record(&too_old, "claude", "opus", 100)], &[], today);
    assert!(merged.is_empty(), "a day past retention is dropped");
}

#[test]
fn speed_divides_once_from_summed_counters() {
    let today = day("2026-11-30");
    let days = pack(
        &[
            // Day one: 100 tokens in 1000 ms = 100 tok/s.
            timed_record("2026-11-29", 100, 1000),
            // Day two: 900 tokens in 9000 ms = 100 tok/s.
            timed_record("2026-11-30", 900, 9000),
        ],
        today,
        2,
    )
    .expect("pack");
    let speed = Speed::from_days(&days);
    assert_eq!(speed.timed.output, 1000);
    assert_eq!(speed.timed.duration_ms, 10_000);
    let rate = speed.output_per_second.expect("rate");
    assert!((rate - 100.0).abs() < 0.001, "1000 tokens in 10 s is 100/s");
}

#[test]
fn speed_is_duration_weighted_not_a_mean_of_daily_rates() {
    let today = day("2026-11-30");
    let days = pack(
        &[
            // A tiny fast day: 1 token in 1 ms = 1000 tok/s.
            timed_record("2026-11-29", 1, 1),
            // A long slow day: 100 tokens in 100_000 ms = 1 tok/s.
            timed_record("2026-11-30", 100, 100_000),
        ],
        today,
        2,
    )
    .expect("pack");
    let speed = Speed::from_days(&days);
    let rate = speed.output_per_second.expect("rate");
    // 101 tokens over 100.001 s ≈ 1.01/s. Averaging the two daily rates would
    // give ~500/s, which is the error this design exists to prevent.
    assert!(
        (rate - 1.01).abs() < 0.01,
        "duration-weighted rate is {rate}, expected about 1.01"
    );
}

#[test]
fn an_untimed_day_has_no_rate_rather_than_zero_speed() {
    let today = day("2026-11-30");
    let days = pack(&[record("2026-11-30", "claude", "opus", 500)], today, 1).expect("pack");
    let speed = Speed::from_days(&days);
    assert_eq!(speed.timed, TimedCounts::ZERO);
    assert_eq!(
        speed.output_per_second, None,
        "no duration is no reading, never a zero rate"
    );
    assert!(!speed.has_reading());
}

#[test]
fn an_unknown_day_contributes_no_speed() {
    let today = day("2026-11-30");
    let mut unknown = timed_record("2026-11-29", 1000, 1000);
    unknown.state = DayState::Unknown;
    let days = pack(&[unknown, timed_record("2026-11-30", 100, 1000)], today, 2).expect("pack");
    let speed = Speed::from_days(&days);
    assert_eq!(
        speed.timed.output, 100,
        "a day with no evidence contributes nothing"
    );
}

#[test]
fn a_rate_is_never_stored_in_a_record() {
    // A `DailyRecord` holds counters only. This test fails to compile if a `rate`
    // or `speed` field is added to it, which is the guarantee that duration is
    // never apportioned by tokens.
    let record = timed_record("2026-11-30", 10, 1000);
    let _ = record.timed.output;
    let _ = record.timed.duration_ms;
    assert_eq!(record.timed.output_per_second(), Some(10.0));
}

#[test]
fn day_state_round_trips_through_its_id() {
    for state in [DayState::Observed, DayState::Empty, DayState::Unknown] {
        assert_eq!(DayState::parse(state.id()), Some(state));
    }
    assert_eq!(DayState::parse("something"), None);
}

#[test]
fn provenance_round_trips_through_its_id() {
    for provenance in [Provenance::Live, Provenance::Imported] {
        assert_eq!(Provenance::parse(provenance.id()), Some(provenance));
    }
}

#[test]
fn a_malformed_day_key_is_not_a_day() {
    assert!(parse_day("2026-11-30").is_some());
    for bad in ["2026-1-30", "not-a-day", "2026-11-30T00:00:00Z", ""] {
        assert!(parse_day(bad).is_none(), "{bad} must not parse");
    }
}

#[test]
fn timed_output_can_never_exceed_the_output_total() {
    let timed = TimedCounts::bounded(500, 1000, 100);
    assert_eq!(
        timed.output, 100,
        "timed output is capped at the row's output"
    );
    assert_eq!(timed.duration_ms, 1000);
}

#[test]
fn zero_duration_means_no_timed_output() {
    let timed = TimedCounts::bounded(500, 0, 1000);
    assert_eq!(timed, TimedCounts::ZERO);
    assert_eq!(timed.output_per_second(), None);
}

#[test]
fn a_hand_built_record_is_clamped_when_its_rate_is_read() {
    let mut record = timed_record("2026-11-30", 100, 1000);
    // Someone stores an impossible pair: 1000 timed output against a 100 total.
    record.timed.output = 10_000;
    assert_eq!(record.bounded_timed().output, 100);
    assert_eq!(record.speed_label().as_deref(), Some("100 tok/s"));
}

#[test]
fn an_untimed_record_has_no_speed_label() {
    let record = record("2026-11-30", "claude", "opus", 500);
    assert_eq!(record.speed_label(), None);
}
