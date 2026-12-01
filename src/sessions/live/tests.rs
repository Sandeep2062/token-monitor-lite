//! Tests for the live activity lane: fencing, leases and archive rules.

use super::*;

fn report(session: &str, at: i64, tokens: u64) -> Report {
    Report {
        provider: LiveProvider::Claude,
        session: session.to_owned(),
        liveness: Liveness::Running,
        observed_at_ms: at,
        tokens,
        transcript: None,
    }
}

#[test]
fn a_running_session_is_published() {
    let mut activity = Activity::new();
    activity
        .apply(&[report("s1", 1_000, 42)], 1_000)
        .expect("apply");
    let rows = activity.rows();
    assert_eq!(rows.len(), 1);
    assert!(rows[0].is_running());
    assert!(rows[0].archivable);
}

#[test]
fn a_zero_token_session_is_live_but_not_archivable() {
    let mut activity = Activity::new();
    activity
        .apply(&[report("empty", 1_000, 0)], 1_000)
        .expect("apply");
    assert_eq!(activity.rows().len(), 1, "it is still live activity");
    assert!(
        activity.archivable().is_empty(),
        "a session that counted nothing must not enter an archive"
    );
}

#[test]
fn a_stale_patch_is_fenced_out() {
    let mut activity = Activity::new();
    activity
        .apply(&[report("s1", 1_000, 1)], 1_000)
        .expect("first");
    let current = activity.generation();
    activity
        .apply(&[report("s2", 2_000, 2)], 2_000)
        .expect("second");
    let error = activity
        .apply_fenced(current, &[report("ghost", 3_000, 3)], 3_000)
        .expect_err("an older patch is refused");
    assert!(matches!(error, FenceError::Stale { .. }));
    assert!(
        activity.rows().iter().all(|row| row.session != "ghost"),
        "a fenced patch must not resurrect a session"
    );
}

#[test]
fn a_current_patch_is_accepted() {
    let mut activity = Activity::new();
    activity
        .apply(&[report("s1", 1_000, 1)], 1_000)
        .expect("first");
    activity
        .apply_fenced(activity.generation(), &[report("s2", 1_000, 1)], 1_000)
        .expect("current generation is accepted");
    assert_eq!(activity.rows().len(), 2);
}

#[test]
fn a_lease_expires_without_renewal() {
    let mut activity = Activity::new();
    activity
        .apply(&[report("s1", 1_000, 5)], 1_000)
        .expect("apply");
    assert_eq!(activity.rows().len(), 1);
    // A later read long after the lease, with no report, drops it.
    activity.apply(&[], 1_000 + LEASE_MS + 1).expect("tick");
    assert!(activity.rows().is_empty(), "an unrenewed lease expires");
}

#[test]
fn a_lease_survives_while_it_is_renewed() {
    let mut activity = Activity::new();
    activity
        .apply(&[report("s1", 1_000, 5)], 1_000)
        .expect("apply");
    activity
        .apply(
            &[report("s1", 1_000 + LEASE_MS / 2, 5)],
            1_000 + LEASE_MS / 2,
        )
        .expect("renew");
    activity.apply(&[], 1_000 + LEASE_MS + 1).expect("tick");
    assert_eq!(activity.rows().len(), 1, "a renewed lease holds");
}

#[test]
fn an_older_report_does_not_replace_a_newer_one() {
    let mut activity = Activity::new();
    activity
        .apply(&[report("s1", 5_000, 10)], 5_000)
        .expect("newer");
    activity
        .apply(&[report("s1", 1_000, 1)], 5_000)
        .expect("older");
    let rows = activity.rows();
    assert_eq!(rows[0].tokens, 10, "a late older report adds nothing");
    assert_eq!(rows[0].observed_at_ms, 5_000);
}

#[test]
fn a_zero_token_session_does_not_change_the_accounting_clock() {
    // Activity has its own clock: applying a report must not touch anything a
    // usage reader would see. `LiveSession` carries its own `observed_at_ms`, and
    // nothing in this lane exposes a usage timestamp.
    let mut activity = Activity::new();
    activity
        .apply(&[report("s1", 99_000, 0)], 99_000)
        .expect("apply");
    let row = &activity.rows()[0];
    assert_eq!(row.observed_at_ms, 99_000);
    assert_eq!(row.tokens, 0);
}

#[test]
fn only_a_running_session_may_replace_an_archived_status() {
    let mut activity = Activity::new();
    activity
        .apply(&[report("s1", 1_000, 1)], 1_000)
        .expect("apply");
    assert!(activity.may_replace_archive(LiveProvider::Claude, "s1"));

    activity
        .apply(
            &[Report {
                liveness: Liveness::Unverified,
                ..report("s2", 1_000, 1)
            }],
            1_000,
        )
        .expect("apply");
    assert!(
        !activity.may_replace_archive(LiveProvider::Claude, "s2"),
        "an unverified observation is not proof of liveness"
    );
}

#[test]
fn a_transcript_fallback_never_downgrades_a_verified_process() {
    let mut activity = Activity::new();
    activity
        .apply(&[report("s1", 1_000, 1)], 1_000)
        .expect("apply");
    let liveness = activity.observe_transcript(LiveProvider::Claude, "s1", 2_000, 1);
    assert_eq!(
        liveness,
        Liveness::Running,
        "a verified process outranks a file that changed"
    );
}

#[test]
fn a_transcript_fallback_is_unverified_for_an_unknown_session() {
    let mut activity = Activity::new();
    let liveness = activity.observe_transcript(LiveProvider::Codex, "s1", 1_000, 5);
    assert_eq!(liveness, Liveness::Unverified);
    assert!(!activity.may_replace_archive(LiveProvider::Codex, "s1"));
}

#[test]
fn providers_are_distinct() {
    let mut activity = Activity::new();
    activity
        .apply(&[report("same-id", 1_000, 1)], 1_000)
        .expect("apply");
    activity
        .apply(
            &[Report {
                provider: LiveProvider::Codex,
                ..report("same-id", 1_000, 1)
            }],
            1_000,
        )
        .expect("apply");
    assert_eq!(
        activity.rows().len(),
        2,
        "one session id under two providers is two sessions"
    );
}

#[test]
fn the_lane_is_bounded() {
    let mut activity = Activity::new();
    let reports = (0..MAX_LIVE_SESSIONS + 10)
        .map(|index| report(&format!("s{index}"), 1_000, 1))
        .collect::<Vec<_>>();
    let error = activity.apply(&reports, 1_000).expect_err("capacity");
    assert!(matches!(error, FenceError::Full));
    assert!(activity.len() <= MAX_LIVE_SESSIONS);
}

#[test]
fn only_claude_and_codex_are_supported() {
    assert_eq!(LiveProvider::parse("claude"), Some(LiveProvider::Claude));
    assert_eq!(LiveProvider::parse("codex"), Some(LiveProvider::Codex));
    for other in ["gemini", "cursor", "opencode"] {
        assert_eq!(
            LiveProvider::parse(other),
            None,
            "{other} has no live adapter"
        );
    }
}

#[test]
fn an_empty_session_id_is_ignored() {
    let mut activity = Activity::new();
    activity
        .apply(&[report("   ", 1_000, 1)], 1_000)
        .expect("apply");
    assert!(activity.is_empty());
}
