//! Persisted daily history, its rollups, and generation speed.
//!
//! Scope: the ~370-day daily record that the Trends view's heatmap and monthly
//! bars are drawn from, plus the timed-output speed derived from it.
//!
//! Deliberately separate from the session archive. A session archive is pruned on
//! its own schedule; a day's total must survive the deletion of the sessions that
//! produced it. `daily` therefore owns its retention, and nothing here reads an
//! archived session row.
//!
//! See `docs/migration/daily-history-spec.md` for what is implemented, what is
//! refused, and which claims are VERIFIED versus ASSUMED.

pub mod daily;
pub mod import;

pub use daily::{
    DailyRecord, Day, DayState, HISTORY_DAYS, HistoryError, Month, Provenance, Speed, TimedCounts,
};
pub use import::{Archive, ImportError};
