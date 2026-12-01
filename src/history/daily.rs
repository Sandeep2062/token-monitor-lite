//! Daily history: the ~370-day record that outlives a session archive.
//!
//! Reference: `docs/export.md` (the trend window), `docs/architecture.md`
//! §"Exact accounting" and §"Session retention", `docs/API.md` §"throughput".
//!
//! Why a separate table: a session archive is pruned on its own schedule, and a
//! day's total must survive the deletion of the sessions that produced it. Daily
//! history is therefore its own table with its own retention, and nothing here
//! reads an archived session row.
//!
//! Two invariants run through the module:
//!
//! - **Unknown is not zero.** A day is `Observed` (the source had it and reported
//!   usage), `Empty` (the source had it and reported nothing) or `Unknown` (no
//!   evidence either way). Only the first two may contribute to a sum or an
//!   average; an `Unknown` day is excluded, never counted as `0`, because a mean
//!   that counts missing days as zero is wrong in the direction nobody notices.
//! - **Duration is never apportioned by tokens.** Generation speed is derived from
//!   *timed-output counters* a source reported: `timed_output_tokens` over
//!   `timed_duration_ms`, both raw sums. A rate cannot be summed, so the counters
//!   are stored and summed, and the division happens only at display.

use std::collections::BTreeMap;
use std::fmt;

use chrono::{Days, NaiveDate};
use serde::{Deserialize, Serialize};

use crate::accounting::TokenCounts;

/// How far back daily history is kept, in days.
///
/// The reference's "roughly the last 370 days" (`docs/export.md`), which is a year
/// plus a few days so a leap year and a timezone shift cannot clip a year of
/// history.
pub const HISTORY_DAYS: usize = 370;

/// Whether a day says anything about usage.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum DayState {
    /// The source had the day and reported usage for it.
    Observed,
    /// The source had the day and reported nothing. This *is* a measured zero and
    /// may contribute `0` to a sum.
    Empty,
    /// No evidence either way. Never contributes to a sum or an average.
    Unknown,
}

impl DayState {
    pub fn id(self) -> &'static str {
        match self {
            Self::Observed => "observed",
            Self::Empty => "empty",
            Self::Unknown => "unknown",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "observed" => Some(Self::Observed),
            "empty" => Some(Self::Empty),
            "unknown" => Some(Self::Unknown),
            _ => None,
        }
    }

    /// Whether this day may contribute to a sum or an average.
    pub fn is_known(self) -> bool {
        !matches!(self, Self::Unknown)
    }
}

/// Where a daily row came from.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Provenance {
    /// Captured by this build.
    Live,
    /// Imported from a legacy daily archive that validated.
    Imported,
}

impl Provenance {
    pub fn id(self) -> &'static str {
        match self {
            Self::Live => "live",
            Self::Imported => "imported",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "live" => Some(Self::Live),
            "imported" => Some(Self::Imported),
            _ => None,
        }
    }
}

/// Timed-output counters, as a source reported them.
///
/// Both are raw sums. `output` counts only output tokens whose message carried a
/// positive duration; `duration_ms` sums those durations. A ratio cannot be
/// summed across days or devices, so the rate is never stored.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TimedCounts {
    pub output: u64,
    pub duration_ms: u64,
}

impl TimedCounts {
    pub const ZERO: Self = Self {
        output: 0,
        duration_ms: 0,
    };

    /// Construct from raw counters, enforcing the physical bounds.
    ///
    /// Two rules from `docs/API.md`: `timed_output <= output` (a period cannot
    /// time more output than it produced), and output is `0` when the duration is
    /// `0` — an untimed message must not borrow another message's duration. Both
    /// are applied here so no caller can store an impossible pair.
    pub fn bounded(output: u64, duration_ms: u64, total_output: u64) -> Self {
        if duration_ms == 0 {
            return Self::ZERO;
        }
        Self {
            output: output.min(total_output),
            duration_ms,
        }
    }

    /// Whether a rate can be computed at all.
    ///
    /// Zero duration means *no reading*, not zero speed. Distinguishing them is
    /// what stops an untimed day from dragging a fleet rate toward zero.
    pub fn has_reading(self) -> bool {
        self.duration_ms > 0
    }

    /// Output tokens per second, or `None` when nothing was timed.
    ///
    /// This is the only place a rate exists. It is a display value, computed on
    /// demand from summed counters, and it is never persisted.
    pub fn output_per_second(self) -> Option<f64> {
        if !self.has_reading() {
            return None;
        }
        Some(self.output as f64 / (self.duration_ms as f64 / 1000.0))
    }

    /// Sum, saturating rather than wrapping.
    pub fn checked_add(self, other: Self) -> Self {
        Self {
            output: self.output.saturating_add(other.output),
            duration_ms: self.duration_ms.saturating_add(other.duration_ms),
        }
    }
}

/// One day's history for one client and model.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DailyRecord {
    /// Local calendar day, `YYYY-MM-DD`.
    pub day: String,
    pub client: String,
    pub model: String,
    pub tokens: TokenCounts,
    pub state: DayState,
    pub timed: TimedCounts,
    pub provenance: Provenance,
}

impl DailyRecord {
    pub fn total(&self) -> u128 {
        u128::from(self.tokens.input)
            + u128::from(self.tokens.output)
            + u128::from(self.tokens.cache_read)
            + u128::from(self.tokens.cache_write)
            + u128::from(self.tokens.reasoning)
    }

    /// Whether this record may contribute to a sum.
    pub fn contributes(&self) -> bool {
        self.state.is_known()
    }

    /// This record's timed counters after the physical bounds are applied.
    ///
    /// A hand-built or imported record could carry a timed output above its own
    /// total; clamping at read time means a stored row can never produce a rate
    /// that claims more output than the row contains.
    pub fn bounded_timed(&self) -> TimedCounts {
        TimedCounts::bounded(
            self.timed.output,
            self.timed.duration_ms,
            self.tokens.output,
        )
    }

    /// A tok/s label, or `None` when this record has no timing.
    pub fn speed_label(&self) -> Option<String> {
        let clamp = self.bounded_timed();
        clamp
            .output_per_second()
            .map(|rate| format!("{} tok/s", rate.round() as i64))
    }
}

/// A packed day: every client and model that spoke on it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Day {
    pub day: NaiveDate,
    pub state: DayState,
    pub tokens: TokenCounts,
    pub total: u128,
    pub timed: TimedCounts,
    pub models: Vec<DailyRecord>,
}

impl Day {
    pub fn is_known(&self) -> bool {
        self.state.is_known()
    }
}

#[derive(Debug)]
pub enum HistoryError {
    /// More days were requested than the window allows.
    Window(usize),
    InvalidDay,
    InvalidTimezone,
    Arithmetic,
}

impl fmt::Display for HistoryError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Window(days) => write!(formatter, "history window out of range: {days}"),
            Self::InvalidDay => formatter.write_str("invalid history day"),
            Self::InvalidTimezone => formatter.write_str("invalid history timezone"),
            Self::Arithmetic => formatter.write_str("history arithmetic overflow"),
        }
    }
}

impl std::error::Error for HistoryError {}

type Result<T> = std::result::Result<T, HistoryError>;

/// Parse a `YYYY-MM-DD` day.
pub fn parse_day(value: &str) -> Option<NaiveDate> {
    if value.len() != 10 {
        return None;
    }
    NaiveDate::parse_from_str(value, "%Y-%m-%d").ok()
}

/// The first day retained for a window ending at `today`.
///
/// The window is inclusive, so `HISTORY_DAYS` days ending today start
/// `HISTORY_DAYS - 1` days back.
pub fn window_start(today: NaiveDate, days: usize) -> Result<NaiveDate> {
    if days == 0 || days > HISTORY_DAYS {
        return Err(HistoryError::Window(days));
    }
    let offset = u64::try_from(days - 1).map_err(|_| HistoryError::Window(days))?;
    today
        .checked_sub_days(Days::new(offset))
        .ok_or(HistoryError::Arithmetic)
}

/// Whether a day belongs in the retained window.
pub fn in_window(day: NaiveDate, today: NaiveDate) -> bool {
    match window_start(today, HISTORY_DAYS) {
        Ok(start) => day >= start && day <= today,
        Err(_) => false,
    }
}

/// Pack records into days, oldest first, one entry per calendar day in the window.
///
/// Every day in `[start, today]` is present. A day with no records is `Unknown`,
/// which is the honest answer for a day this installation never observed — and it
/// is emphatically not the same as a day that was observed with no usage.
pub fn pack(records: &[DailyRecord], today: NaiveDate, days: usize) -> Result<Vec<Day>> {
    let start = window_start(today, days)?;
    let mut by_day: BTreeMap<NaiveDate, Vec<DailyRecord>> = BTreeMap::new();
    for record in records {
        let Some(day) = parse_day(&record.day) else {
            continue;
        };
        if day < start || day > today {
            continue;
        }
        by_day.entry(day).or_default().push(record.clone());
    }

    let mut out = Vec::new();
    let mut cursor = start;
    loop {
        let models = by_day.remove(&cursor).unwrap_or_default();
        // A day is known when at least one record for it says something. An
        // explicit `Empty` record makes the day a measured zero; no record at all
        // leaves it `Unknown`.
        let state = if models
            .iter()
            .any(|record| record.state == DayState::Observed)
        {
            DayState::Observed
        } else if models.iter().any(|record| record.state == DayState::Empty) {
            DayState::Empty
        } else {
            DayState::Unknown
        };
        let mut tokens = TokenCounts::default();
        let mut timed = TimedCounts::ZERO;
        let mut failed = false;
        for record in &models {
            if record.state == DayState::Unknown {
                continue;
            }
            match tokens.checked_add(record.tokens) {
                Ok(sum) => tokens = sum,
                Err(_) => {
                    failed = true;
                    break;
                }
            }
            timed = timed.checked_add(record.bounded_timed());
        }
        if failed {
            return Err(HistoryError::Arithmetic);
        }
        let total = u128::from(tokens.input)
            + u128::from(tokens.output)
            + u128::from(tokens.cache_read)
            + u128::from(tokens.cache_write)
            + u128::from(tokens.reasoning);
        // `models` must be ordered for a stable view.
        let mut models = models;
        models.sort_by(|left, right| {
            (left.client.as_str(), left.model.as_str())
                .cmp(&(right.client.as_str(), right.model.as_str()))
        });
        out.push(Day {
            day: cursor,
            state,
            tokens,
            total,
            timed,
            models,
        });
        if cursor >= today {
            break;
        }
        let Some(next) = cursor.checked_add_days(Days::new(1)) else {
            break;
        };
        cursor = next;
    }
    Ok(out)
}

/// A month of history.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Month {
    /// `YYYY-MM`.
    pub month: String,
    pub tokens: TokenCounts,
    pub total: u128,
    pub known_days: usize,
    pub unknown_days: usize,
    pub timed: TimedCounts,
}

impl Month {
    /// Whether every day of the month is accounted for.
    pub fn is_complete(&self) -> bool {
        self.unknown_days == 0
    }
}

/// Monthly rollups, oldest first.
///
/// Unknown days are counted and excluded, so `is_complete` can mark a partial
/// month rather than letting it look whole.
pub fn months(days: &[Day]) -> Vec<Month> {
    let mut out: Vec<Month> = Vec::new();
    for day in days {
        let key = day.day.format("%Y-%m").to_string();
        if out.last().is_none_or(|month| month.month != key) {
            out.push(Month {
                month: key.clone(),
                tokens: TokenCounts::default(),
                total: 0,
                known_days: 0,
                unknown_days: 0,
                timed: TimedCounts::ZERO,
            });
        }
        let Some(month) = out.last_mut() else {
            continue;
        };
        if !day.state.is_known() {
            month.unknown_days += 1;
            continue;
        }
        month.known_days += 1;
        // A saturated sum is a display problem, not a crash: the month keeps the
        // largest representable total rather than wrapping to a small one.
        month.tokens = month.tokens.checked_add(day.tokens).unwrap_or(month.tokens);
        month.total = month.total.saturating_add(day.total);
        month.timed = month.timed.checked_add(day.timed);
    }
    out
}

/// A generation-speed summary for the visible window.
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Speed {
    pub timed: TimedCounts,
    /// Output tokens per second, or `None` when nothing in the window was timed.
    pub output_per_second: Option<f64>,
}

impl Speed {
    /// Build a speed summary from days.
    ///
    /// The counters are summed across *all* the days and the division happens
    /// once. Dividing each day and averaging the rates would weight a one-token
    /// fast day the same as a long slow one.
    pub fn from_days(days: &[Day]) -> Self {
        let mut timed = TimedCounts::ZERO;
        for day in days {
            if day.state.is_known() {
                timed = timed.checked_add(day.timed);
            }
        }
        Self {
            timed,
            output_per_second: timed.output_per_second(),
        }
    }

    pub fn has_reading(&self) -> bool {
        self.output_per_second.is_some()
    }
}

/// The set of days already retained, so a commit can merge rather than replace.
///
/// A newer observation for a day replaces the older one for the same client and
/// model — a scan re-reports the whole day — but a day this build never observed
/// in the current run is not deleted merely because it was not in the newest
/// snapshot.
pub fn merge(
    existing: &[DailyRecord],
    incoming: &[DailyRecord],
    today: NaiveDate,
) -> Vec<DailyRecord> {
    let mut by_key: BTreeMap<(String, String, String), DailyRecord> = BTreeMap::new();
    for record in existing {
        let Some(day) = parse_day(&record.day) else {
            continue;
        };
        if !in_window(day, today) {
            continue;
        }
        by_key.insert(
            (
                record.day.clone(),
                record.client.clone(),
                record.model.clone(),
            ),
            record.clone(),
        );
    }
    for record in incoming {
        let Some(day) = parse_day(&record.day) else {
            continue;
        };
        if !in_window(day, today) {
            continue;
        }
        let key = (
            record.day.clone(),
            record.client.clone(),
            record.model.clone(),
        );
        // A live capture always beats an imported row for the same day, and a
        // later live capture replaces an older one: the scan re-reports the day.
        let replace = match by_key.get(&key) {
            None => true,
            Some(current) => match (current.provenance, record.provenance) {
                (Provenance::Imported, Provenance::Live) => true,
                (Provenance::Live, Provenance::Imported) => false,
                _ => true,
            },
        };
        if replace {
            by_key.insert(key, record.clone());
        }
    }
    by_key.into_values().collect()
}

#[cfg(test)]
mod tests;
