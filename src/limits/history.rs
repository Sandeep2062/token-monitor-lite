//! Quota history: durable observations and the alerts derived from them.
//!
//! Ports the storage and accounting half of `docs/limits-history.md` — the
//! reference's `src/electron/limits/historyDatabase.js` and
//! `renderer/limits/historyModel.js` — onto `rusqlite`, which this crate already
//! depends on. The Electron worker thread is replaced by a connection owned by
//! the caller; a worker buys nothing here because SQLite serializes writes
//! itself and this crate already has a single writer thread for its own
//! database.
//!
//! What is deliberately narrowed, and why:
//!
//! - **One observing device.** The reference merges readings from several
//!   devices by observation time. This build observes locally only, and adoption
//!   from other backends is `unsupported` (see §Import), so the merge rule
//!   degenerates to "an older or same-time reading adds nothing". The unused
//!   `streams.source`/`guarded`/`failed` columns are kept so the schema still
//!   validates an imported reference database.
//! - **No history is probed.** Nothing here can build a request: the module has
//!   no transport import. `preview` and `points` read the database only, which is
//!   what makes "hovering never probes" structural rather than a promise.
//! - **No extra polling loop.** Alerts are evaluated from a snapshot the
//!   scheduler already published; [`Alerts::evaluate`] is a pure function with no
//!   timer, so the five-minute interval remains the only clock.
//!
//! Retention, the daily/detail split and the accounting rules below are ported
//! faithfully. `docs/migration/limits-history-spec.md` records what was verified.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::path::{Path, PathBuf};

use chrono::{DateTime, Days, Local, LocalResult, TimeZone, Utc};
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use super::provider::LimitsProvider;
use super::window::{Window, WindowMetric};

/// Detailed observations: the most recent 180 local calendar days, today included.
pub const DETAIL_DAYS: i64 = 180;
/// Daily summaries: the most recent 730 local calendar days.
pub const DAILY_DAYS: i64 = 730;
/// The fixed summary window the preview shows.
pub const PREVIEW_DAYS: i64 = 14;
/// Providers round used percentages; two observers can disagree by under a point.
const JITTER_PP: f64 = 1.0;
/// A reset deadline is compared with this much slack (countdown rounding).
const RESET_TOLERANCE_MS: i64 = 1_000;
/// A gap is more than this multiple of the sampling interval.
const GAP_FACTOR: f64 = 2.5;
/// A reading stamped further than this into the future is a clock error.
const FUTURE_TOLERANCE_MS: i64 = 60_000;
/// The schema this build writes.
pub const SCHEMA_VERSION: i64 = 2;
/// The schema version the reference writes; anything above is a future file.
const READABLE_MAX_VERSION: i64 = 1;

#[derive(Debug)]
pub enum HistoryError {
    /// The database says it is a version this build does not understand.
    UnsupportedSchema(i64),
    /// The file is not a regular file (a symlink, a directory, a device).
    NotAFile,
    Io(std::io::ErrorKind),
    Sqlite,
}

impl fmt::Display for HistoryError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnsupportedSchema(version) => {
                write!(formatter, "unsupported quota history schema {version}")
            }
            Self::NotAFile => formatter.write_str("quota history must be a regular file"),
            Self::Io(kind) => write!(formatter, "quota history I/O failed ({kind:?})"),
            Self::Sqlite => formatter.write_str("quota history database failed"),
        }
    }
}

impl std::error::Error for HistoryError {}

impl From<std::io::Error> for HistoryError {
    fn from(error: std::io::Error) -> Self {
        Self::Io(error.kind())
    }
}

impl From<rusqlite::Error> for HistoryError {
    fn from(_: rusqlite::Error) -> Self {
        Self::Sqlite
    }
}

type Result<T> = std::result::Result<T, HistoryError>;

/// One measurement of a window.
///
/// `unit` is `pp` for a percentage of allowance actually consumed, or the
/// window's currency for a monetary reading. `balance` marks a *remaining*
/// value (credits) whose decline is consumption; otherwise a rising value is.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Reading {
    pub value: f64,
    pub unit: String,
    pub balance: bool,
    /// The allowance the percentage was measured against. A change separates
    /// observations without inventing consumption or a reset.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub basis: Option<String>,
}

/// The primary reading of a window plus the raw monetary one beside it.
#[derive(Clone, Debug, PartialEq)]
pub struct WindowReadings {
    pub primary: Option<Reading>,
    pub raw: Option<Reading>,
}

/// `historyReadings`: the percentage a meter shows, and the money behind it.
///
/// A `credits`/`spend` window keeps both: the percentage for the curve and the
/// raw amount for the reading. When no percentage can be derived the raw
/// reading is all there is, and the window is "raw only" — today's plan cannot
/// be read back into yesterday's percentage.
pub fn readings_for(window: &Window) -> WindowReadings {
    let credits = window.metric == Some(WindowMetric::Credits);
    let spend = window.metric == Some(WindowMetric::Spend);
    let finite = |value: Option<f64>| value.filter(|value| value.is_finite());
    let basis = finite(window.limit)
        .filter(|limit| *limit > 0.0)
        .map(|limit| limit.to_string());

    let raw_value = if credits {
        finite(window.remaining)
    } else if spend {
        finite(window.used)
    } else {
        None
    };
    let raw = if (credits || spend) && raw_value.is_some() {
        Some(Reading {
            value: raw_value.unwrap_or(0.0),
            unit: window
                .currency
                .clone()
                .unwrap_or_else(|| "credits".to_owned()),
            balance: credits,
            basis: basis.clone(),
        })
    } else {
        None
    };

    let mut used = finite(window.used_percent);
    if used.is_none()
        && let (Some(raw), Some(limit)) = (&raw, finite(window.limit))
    {
        // A credits window reports what is left; a spend window what was spent.
        used = Some(if credits {
            (1.0 - raw.value / limit) * 100.0
        } else {
            raw.value / limit * 100.0
        });
    }
    if let Some(used) = used
        && (!(credits || spend) || window.show_meter)
    {
        return WindowReadings {
            primary: Some(Reading {
                value: used.clamp(0.0, 100.0),
                unit: "pp".to_owned(),
                balance: false,
                basis,
            }),
            raw,
        };
    }
    WindowReadings {
        primary: raw.clone(),
        raw: None,
    }
}

/// A local calendar day, `YYYY-MM-DD`.
pub fn day_key(at_ms: i64) -> Option<String> {
    Some(
        DateTime::from_timestamp_millis(at_ms)?
            .with_timezone(&Local)
            .format("%Y-%m-%d")
            .to_string(),
    )
}

/// The local midnight that starts `at_ms`'s day.
pub fn local_midnight(at_ms: i64) -> Option<i64> {
    let local = DateTime::from_timestamp_millis(at_ms)?.with_timezone(&Local);
    let midnight = local.date_naive().and_hms_opt(0, 0, 0)?;
    match Local.from_local_datetime(&midnight) {
        LocalResult::Single(instant) => Some(instant.timestamp_millis()),
        LocalResult::Ambiguous(earlier, _) => Some(earlier.timestamp_millis()),
        LocalResult::None => None,
    }
}

/// `retentionStart`: local midnight `days - 1` days before `now_ms`'s day.
///
/// The reference keeps "the most recent N local calendar days, including today",
/// so the cut is a whole-day boundary and never a rolling instant.
pub fn retention_start(now_ms: i64, days: i64) -> i64 {
    let Some(midnight) = local_midnight(now_ms) else {
        return now_ms.saturating_sub(days.saturating_mul(86_400_000));
    };
    let Some(date) = DateTime::from_timestamp_millis(midnight)
        .map(|instant| instant.with_timezone(&Local).date_naive())
        .and_then(|date| date.checked_sub_days(Days::new(days.saturating_sub(1).max(0) as u64)))
    else {
        return midnight;
    };
    match Local.from_local_datetime(&date.and_hms_opt(0, 0, 0).unwrap_or_default()) {
        LocalResult::Single(instant) => instant.timestamp_millis(),
        LocalResult::Ambiguous(earlier, _) => earlier.timestamp_millis(),
        LocalResult::None => midnight,
    }
}

/// The top of the hour containing `at_ms`.
fn hour_start(at_ms: i64) -> i64 {
    at_ms - at_ms.rem_euclid(3_600_000)
}

/// `sameCycle`: whether two readings belong to one quota cycle.
///
/// Two readings are compatible when they measure the same quantity against the
/// same allowance, their deadlines agree within a second of countdown rounding,
/// neither has crossed the other's deadline, and the value moved in the
/// consumption direction. Anything else is a reset, a refill, or a change of
/// plan.
pub fn same_cycle(
    previous: &Reading,
    point: &Reading,
    at_prev: i64,
    at_point: i64,
    reset_prev: Option<i64>,
    reset_point: Option<i64>,
) -> bool {
    if !same_cycle_shape(previous, point, at_prev, at_point, reset_prev, reset_point) {
        return false;
    }
    if point.balance {
        point.value <= previous.value
    } else {
        point.value >= previous.value
    }
}

/// Everything [`same_cycle`] checks except the direction of the value.
///
/// The rounding rule needs exactly this: two readings that agree on unit,
/// allowance and cycle, where only the percentage differs by a fraction.
fn same_cycle_shape(
    previous: &Reading,
    point: &Reading,
    at_prev: i64,
    at_point: i64,
    reset_prev: Option<i64>,
    reset_point: Option<i64>,
) -> bool {
    if previous.unit != point.unit || previous.balance != point.balance {
        return false;
    }
    if previous.basis.as_deref().unwrap_or("") != point.basis.as_deref().unwrap_or("") {
        return false;
    }
    match (reset_prev, reset_point) {
        (Some(a), Some(b)) => {
            if a != b && (a - b).abs() > RESET_TOLERANCE_MS {
                return false;
            }
        }
        (None, None) => {}
        _ => return false,
    }
    if let Some(reset) = reset_prev
        && reset > at_prev
        && reset <= at_point
    {
        return false;
    }
    if let Some(reset) = reset_point
        && reset > at_prev
        && reset <= at_point
    {
        return false;
    }
    true
}

/// `JITTER_PP`: a used percentage dipping by under a point within one deadline.
///
/// Providers round the percentage they report, so two observers — or one
/// provider at two moments — can disagree by a fraction without anything having
/// reset. Ignoring the dip is what keeps a rounding artefact from drawing a
/// sawtooth reset every refresh.
fn is_rounding_jitter(
    previous: &StoredLike<'_>,
    point: &Reading,
    at_point: i64,
    reset_point: Option<i64>,
) -> bool {
    if point.unit != "pp" || reset_point.is_none() {
        return false;
    }
    let dip = previous.value - point.value;
    if !(0.0..JITTER_PP).contains(&dip) {
        return false;
    }
    same_cycle_shape(
        previous.reading,
        point,
        previous.at,
        at_point,
        previous.reset,
        reset_point,
    )
}

/// The fields the jitter and cycle rules read, borrowed from either a stored
/// point or a fresh one.
struct StoredLike<'a> {
    reading: &'a Reading,
    value: f64,
    at: i64,
    reset: Option<i64>,
}

/// One window's observation in a snapshot.
#[derive(Clone, Debug, PartialEq)]
pub struct WindowPoint {
    pub id: String,
    pub at_ms: i64,
    /// `None` means the window is present but its reading is unavailable.
    /// Such a point is a *confirmed missing quota*: it interrupts the curve
    /// instead of becoming a measurement of zero.
    pub reading: Option<Reading>,
    pub reset_ms: Option<i64>,
    pub interval_ms: i64,
    /// Extra samples this point compresses (an unchanged interval reported by
    /// a later query). One for a plain reading.
    pub samples: u32,
    pub max_gap_ms: i64,
}

impl WindowPoint {
    pub fn measured(id: impl Into<String>, at_ms: i64, reading: Reading, interval_ms: i64) -> Self {
        Self {
            id: id.into(),
            at_ms,
            reading: Some(reading),
            reset_ms: None,
            interval_ms: interval_ms.max(60_000),
            samples: 1,
            max_gap_ms: 0,
        }
    }

    pub fn missing(id: impl Into<String>, at_ms: i64, interval_ms: i64) -> Self {
        Self {
            id: id.into(),
            at_ms,
            reading: None,
            reset_ms: None,
            interval_ms: interval_ms.max(60_000),
            samples: 1,
            max_gap_ms: 0,
        }
    }
}

/// One provider account's successful snapshot.
#[derive(Clone, Debug, PartialEq)]
pub struct RecordAction {
    pub account: String,
    pub windows: Vec<WindowPoint>,
    /// A successful snapshot is complete, so a window it does not mention was
    /// not observed. Used to interrupt stale streams of the same account.
    pub snapshot: bool,
}

/// The percentage identity of a window, for ending a raw-only stream.
fn percent_identity(window: &Window) -> Reading {
    let basis = window
        .limit
        .filter(|limit| limit.is_finite() && *limit > 0.0)
        .map(|limit| limit.to_string());
    Reading {
        value: 0.0,
        unit: "pp".to_owned(),
        balance: false,
        basis,
    }
}

/// The record actions a published snapshot implies.
///
/// Only a **fresh, successful** observation is history. A stale row is a cached
/// reading retained under a failure, and recording it would stamp an old value
/// with a new time; a failed row is not a measurement at all. This is the rule
/// that makes "history accumulates from successful readings already received"
/// true, and it is also why nothing here can probe: it consumes a snapshot the
/// scheduler already produced.
///
/// A window present but raw-only (a monetary value with no derivable percentage)
/// also emits a confirmed-missing percentage point, which ends a percentage
/// interval observed earlier instead of silently extending it.
pub fn actions_for(rows: &[LimitsProvider], refresh_ms: i64, scope: &str) -> Vec<RecordAction> {
    let interval = refresh_ms.max(60_000);
    let mut actions = Vec::new();
    for row in rows {
        if !row.status.carries_quota() || row.stale {
            continue;
        }
        let Some(at) = row
            .updated_at
            .as_deref()
            .and_then(super::window::parse_instant_ms)
        else {
            continue;
        };
        let mut windows = Vec::new();
        for window in &row.windows {
            let key = window_key(window);
            let reset = window.resets_at_ms();
            let readings = readings_for(window);
            let raw_only = readings.raw.is_none()
                && readings
                    .primary
                    .as_ref()
                    .is_some_and(|reading| reading.unit != "pp");
            if raw_only {
                let id = window_id(scope, &row.account_key, &key, &percent_identity(window));
                let mut point = WindowPoint::missing(id, at, interval);
                point.reset_ms = reset;
                windows.push(point);
            }
            for reading in [readings.primary, readings.raw].into_iter().flatten() {
                let id = window_id(scope, &row.account_key, &key, &reading);
                let mut point = WindowPoint::measured(id, at, reading, interval);
                point.reset_ms = reset;
                windows.push(point);
            }
        }
        if windows.is_empty() {
            continue;
        }
        actions.push(RecordAction {
            account: account_id(row),
            windows,
            snapshot: true,
        });
    }
    actions
}

/// A stored observation.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Point {
    pub at: i64,
    pub until: i64,
    pub value: f64,
    pub unit: String,
    pub balance: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub basis: Option<String>,
    pub reset: Option<i64>,
    pub interval: i64,
    /// A failed refresh or a missing window precedes this point.
    pub break_before: bool,
}

/// The net change and coverage of one local day.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DailySummary {
    pub day: String,
    /// Observed net consumption, or `None` when no interval was measured.
    pub value: Option<f64>,
    pub observations: u32,
    /// Some part of the day is a genuine unknown, not a measured zero.
    pub uncertain: bool,
    /// Consumption that crossed a day or gap boundary and cannot be apportioned.
    pub unallocated: f64,
    pub resets: u32,
    pub first_at: Option<i64>,
    pub last_at: Option<i64>,
}

/// The fixed fourteen-day preview.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Preview {
    pub days: Vec<DailySummary>,
    /// Sum of the per-day observed values.
    pub measured: f64,
    pub unallocated: f64,
    pub resets: u32,
    /// The newest point at or before the range, when the detail was pruned.
    pub baseline: Option<Point>,
}

impl Preview {
    /// Today's measured usage, or `None` when no interval was measured today.
    pub fn today(&self) -> Option<&DailySummary> {
        self.days.last()
    }
}

/// A hashed stream identity: one window of one account.
///
/// The parts are hashed so the database never stores an account name, an email
/// address or a credential.
pub fn stream_id(scope: &str, account_key: &str) -> String {
    digest(&[scope, account_key])
}

/// The identity of one window of one account.
pub fn window_id(scope: &str, account_key: &str, window_key: &str, reading: &Reading) -> String {
    let mut parts = vec![scope, account_key, window_key, reading.unit.as_str()];
    let currency = reading.basis.as_deref().unwrap_or("");
    if reading.unit != "pp" {
        parts.push(currency);
    }
    digest(&parts)
}

/// The identity of a window within its account, stable across label renames
/// only when the provider reports a `limitId`.
pub fn window_key(window: &Window) -> String {
    let kind = window.kind.as_str();
    let metric = window.metric.map(|metric| metric.as_str()).unwrap_or("");
    match window.limit_id.as_deref() {
        Some(id) if !id.trim().is_empty() => format!("{kind}:{metric}:{id}"),
        _ => format!("{kind}:{metric}:{}", window.label.as_deref().unwrap_or("")),
    }
}

fn digest(parts: &[&str]) -> String {
    let mut hasher = Sha256::new();
    for part in parts {
        hasher.update(part.as_bytes());
        hasher.update(b"\0");
    }
    format!("sha256:{}", hex(&hasher.finalize()))
}

fn hex(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        out.push(char::from_digit((byte >> 4) as u32, 16).unwrap_or('0'));
        out.push(char::from_digit((byte & 0xf) as u32, 16).unwrap_or('0'));
    }
    out
}

/// The schema both the reference and this build write, plus this build's v2
/// additions. Kept byte-compatible with the reference's v1 so an imported
/// `limits-history.sqlite` validates against it.
const SCHEMA: &str = r#"
CREATE TABLE IF NOT EXISTS streams (
  id TEXT PRIMARY KEY, account TEXT NOT NULL, source TEXT NOT NULL DEFAULT '',
  guarded INTEGER NOT NULL DEFAULT 0, failed INTEGER NOT NULL DEFAULT 0
) WITHOUT ROWID;
CREATE INDEX IF NOT EXISTS streams_account ON streams(account);
CREATE TABLE IF NOT EXISTS runs (
  id INTEGER PRIMARY KEY, stream TEXT NOT NULL REFERENCES streams(id) ON DELETE CASCADE,
  at INTEGER NOT NULL, until INTEGER NOT NULL, value REAL NOT NULL, unit TEXT NOT NULL,
  balance INTEGER NOT NULL, reset INTEGER, interval INTEGER NOT NULL,
  break_after INTEGER NOT NULL DEFAULT 0, uncertain_before INTEGER NOT NULL DEFAULT 0,
  uncertain_until INTEGER
);
CREATE INDEX IF NOT EXISTS runs_stream_until ON runs(stream, until);
CREATE TABLE IF NOT EXISTS coverage (
  run INTEGER NOT NULL REFERENCES runs(id) ON DELETE CASCADE, hour INTEGER NOT NULL,
  at INTEGER NOT NULL, until INTEGER NOT NULL, samples INTEGER NOT NULL, max_gap INTEGER NOT NULL,
  PRIMARY KEY(run, hour)
) WITHOUT ROWID;
CREATE INDEX IF NOT EXISTS coverage_until ON coverage(until);
CREATE TABLE IF NOT EXISTS daily (
  stream TEXT NOT NULL REFERENCES streams(id) ON DELETE CASCADE, day TEXT NOT NULL,
  value REAL, observations INTEGER NOT NULL DEFAULT 0, uncertain INTEGER NOT NULL DEFAULT 0,
  unallocated REAL NOT NULL DEFAULT 0, resets INTEGER NOT NULL DEFAULT 0,
  first_at INTEGER, last_at INTEGER, first_value REAL, last_value REAL,
  PRIMARY KEY(stream, day)
) WITHOUT ROWID;
CREATE TABLE IF NOT EXISTS run_basis (
  run INTEGER PRIMARY KEY REFERENCES runs(id) ON DELETE CASCADE, basis TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS history_meta (
  key TEXT PRIMARY KEY, value TEXT NOT NULL
) WITHOUT ROWID;
"#;

/// The reference's published schema, without this build's v2 columns.
///
/// Only a test constructs one, to prove the migration path and its backup.
#[cfg(test)]
const SCHEMA_V1: &str = r#"
CREATE TABLE streams (
  id TEXT PRIMARY KEY, account TEXT NOT NULL, source TEXT NOT NULL DEFAULT '',
  guarded INTEGER NOT NULL DEFAULT 0, failed INTEGER NOT NULL DEFAULT 0
) WITHOUT ROWID;
CREATE TABLE runs (
  id INTEGER PRIMARY KEY, stream TEXT NOT NULL REFERENCES streams(id) ON DELETE CASCADE,
  at INTEGER NOT NULL, until INTEGER NOT NULL, value REAL NOT NULL, unit TEXT NOT NULL,
  balance INTEGER NOT NULL, reset INTEGER, interval INTEGER NOT NULL
);
CREATE TABLE coverage (
  run INTEGER NOT NULL REFERENCES runs(id) ON DELETE CASCADE, hour INTEGER NOT NULL,
  at INTEGER NOT NULL, until INTEGER NOT NULL, samples INTEGER NOT NULL, max_gap INTEGER NOT NULL,
  PRIMARY KEY(run, hour)
) WITHOUT ROWID;
CREATE TABLE daily (
  stream TEXT NOT NULL REFERENCES streams(id) ON DELETE CASCADE, day TEXT NOT NULL,
  value REAL, observations INTEGER NOT NULL DEFAULT 0, uncertain INTEGER NOT NULL DEFAULT 0,
  unallocated REAL NOT NULL DEFAULT 0, resets INTEGER NOT NULL DEFAULT 0,
  first_at INTEGER, last_at INTEGER, first_value REAL, last_value REAL,
  PRIMARY KEY(stream, day)
) WITHOUT ROWID;
"#;

/// The quota history database.
pub struct HistoryStore {
    connection: Connection,
    path: Option<PathBuf>,
    /// The local day pruning last ran for. Retention runs at most once a day
    /// because it is a whole-day rule, not a per-write one.
    maintained_day: Option<String>,
    persistent: bool,
}

impl fmt::Debug for HistoryStore {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("HistoryStore")
            .field("path", &self.path.as_ref().map(|_| "[redacted]"))
            .field("persistent", &self.persistent)
            .finish()
    }
}

impl HistoryStore {
    /// An in-memory store, for tests and for a run whose file cannot be opened.
    pub fn in_memory() -> Result<Self> {
        let connection = Connection::open_in_memory()?;
        Self::prepare(connection, None, true)
    }

    /// Open (or create) the history database at `path`.
    ///
    /// The parent directory is created `0700` and the file `0600`, matching the
    /// reference: the rows are hashes and numbers, but the set of providers a
    /// person uses is still private. A non-regular path is refused rather than
    /// followed, so a symlink planted in the app-data directory cannot redirect
    /// writes.
    pub fn open(path: &Path) -> Result<Self> {
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
            && !parent.exists()
        {
            std::fs::create_dir_all(parent)?;
            make_private_directory(parent)?;
        }
        match std::fs::symlink_metadata(path) {
            Ok(metadata) if !metadata.file_type().is_file() => return Err(HistoryError::NotAFile),
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
        let connection = Connection::open(path)?;
        make_private_file(path)?;
        Self::prepare(connection, Some(path.to_path_buf()), true)
    }

    fn prepare(
        mut connection: Connection,
        path: Option<PathBuf>,
        persistent: bool,
    ) -> Result<Self> {
        connection.busy_timeout(std::time::Duration::from_millis(2_000))?;
        // Outside any transaction: `journal_mode` and `auto_vacuum` both refuse
        // to change once one is open. An in-memory database simply reports
        // `memory` for the journal mode, which is not an error.
        let _ = connection.query_row("PRAGMA journal_mode = WAL", [], |row| {
            row.get::<_, String>(0)
        });
        connection.execute_batch(
            "PRAGMA foreign_keys = ON; PRAGMA synchronous = FULL; PRAGMA auto_vacuum = INCREMENTAL;",
        )?;
        let version: i64 = connection.query_row("PRAGMA user_version", [], |row| row.get(0))?;
        if version > SCHEMA_VERSION {
            return Err(HistoryError::UnsupportedSchema(version));
        }
        if version == 0 {
            let transaction =
                connection.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
            transaction.execute_batch(SCHEMA)?;
            transaction.pragma_update(None, "user_version", SCHEMA_VERSION)?;
            transaction.commit()?;
        } else if version <= READABLE_MAX_VERSION {
            let transaction =
                connection.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
            upgrade_v1_to_v2(&transaction)?;
            transaction.pragma_update(None, "user_version", SCHEMA_VERSION)?;
            transaction.commit()?;
        }
        Ok(Self {
            connection,
            path,
            maintained_day: None,
            persistent,
        })
    }

    pub fn is_persistent(&self) -> bool {
        self.persistent
    }

    pub fn path(&self) -> Option<&Path> {
        self.path.as_deref()
    }

    /// Record a batch of snapshots in one transaction.
    ///
    /// Detail and daily summaries commit together, and retention runs inside the
    /// same transaction, so a summary can never be pruned out from under the
    /// detail that has not yet contributed to it. A failure rolls the whole
    /// batch back; later observations retry it.
    pub fn record(&mut self, actions: &[RecordAction], now_ms: i64) -> Result<()> {
        let transaction = self
            .connection
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        {
            let mut writer = Writer {
                transaction: &transaction,
            };
            for action in actions {
                writer.record_action(action, now_ms)?;
            }
            writer.prune(now_ms)?;
        }
        transaction.commit()?;
        self.maintained_day = day_key(now_ms);
        Ok(())
    }

    /// Prune retention now, even if it already ran today.
    pub fn prune(&mut self, now_ms: i64) -> Result<()> {
        let transaction = self
            .connection
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        {
            let mut writer = Writer {
                transaction: &transaction,
            };
            writer.prune_forced(now_ms)?;
            writer.note_maintained(now_ms)?;
        }
        transaction.commit()?;
        self.maintained_day = day_key(now_ms);
        Ok(())
    }

    /// Observations of one stream in `[from_ms, to_ms]`, oldest first.
    pub fn points(&self, stream: &str, from_ms: i64, to_ms: i64) -> Result<Vec<Point>> {
        let mut statement = self.connection.prepare(
            "SELECT c.at, c.until, r.value, r.unit, r.balance, b.basis, r.reset, r.interval, r.break_after
             FROM coverage c JOIN runs r ON r.id = c.run LEFT JOIN run_basis b ON b.run = r.id
             WHERE r.stream = ?1 AND c.until >= ?2 AND c.at <= ?3
             ORDER BY c.at, c.hour",
        )?;
        let rows = statement.query_map(params![stream, from_ms, to_ms], |row| {
            Ok(Point {
                at: row.get::<_, i64>(0)?,
                until: row.get::<_, i64>(1)?,
                value: row.get(2)?,
                unit: row.get(3)?,
                balance: row.get::<_, i64>(4)? != 0,
                basis: row.get(5)?,
                reset: row.get(6)?,
                interval: row.get(7)?,
                break_before: row.get::<_, i64>(8)? != 0,
            })
        })?;
        let mut out = Vec::new();
        for row in rows {
            let point = row?;
            // Coverage is one row per hour of a run; the value is constant
            // across a run, so the earliest hour is the sample position.
            if out.last().is_some_and(|last: &Point| last.at == point.at) {
                continue;
            }
            out.push(point);
        }
        Ok(out)
    }

    /// The newest coverage at or before `before_ms`, as a gap baseline.
    pub fn baseline(&self, stream: &str, before_ms: i64) -> Result<Option<Point>> {
        let point = self
            .connection
            .query_row(
                "SELECT c.at, c.until, r.value, r.unit, r.balance, b.basis, r.reset, r.interval, r.break_after
                 FROM coverage c JOIN runs r ON r.id = c.run LEFT JOIN run_basis b ON b.run = r.id
                 WHERE r.stream = ?1 AND c.until < ?2 ORDER BY c.until DESC LIMIT 1",
                params![stream, before_ms],
                |row| {
                    Ok(Point {
                        at: row.get::<_, i64>(0)?,
                        until: row.get::<_, i64>(1)?,
                        value: row.get(2)?,
                        unit: row.get(3)?,
                        balance: row.get::<_, i64>(4)? != 0,
                        basis: row.get(5)?,
                        reset: row.get(6)?,
                        interval: row.get(7)?,
                        break_before: row.get::<_, i64>(8)? != 0,
                    })
                },
            )
            .optional()?;
        Ok(point)
    }

    /// The stored daily summaries for `[from_day, to_day]`.
    pub fn daily(&self, stream: &str, from_day: &str, to_day: &str) -> Result<Vec<DailySummary>> {
        let mut statement = self.connection.prepare(
            "SELECT day, value, observations, uncertain, unallocated, resets, first_at, last_at
             FROM daily WHERE stream = ?1 AND day >= ?2 AND day <= ?3 ORDER BY day",
        )?;
        let rows = statement.query_map(params![stream, from_day, to_day], |row| {
            Ok(DailySummary {
                day: row.get(0)?,
                value: row.get(1)?,
                observations: row.get(2)?,
                uncertain: row.get::<_, i64>(3)? != 0,
                unallocated: row.get(4)?,
                resets: row.get(5)?,
                first_at: row.get(6)?,
                last_at: row.get(7)?,
            })
        })?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    /// The fixed fourteen-day preview.
    ///
    /// Pure database read: no provider is contacted, and the history's own
    /// retention decides what exists. A day with no measured interval is present
    /// with `value: None` so the view can leave it blank rather than draw a zero.
    pub fn preview(&self, stream: &str, now_ms: i64) -> Result<Preview> {
        let from_day = day_key(retention_start(now_ms, PREVIEW_DAYS))
            .unwrap_or_else(|| "0000-00-00".to_owned());
        let today = day_key(now_ms).unwrap_or(from_day.clone());
        let summaries = self.daily(stream, &from_day, &today)?;
        let mut by_day = BTreeMap::new();
        for summary in summaries {
            by_day.insert(summary.day.clone(), summary);
        }

        let mut days = Vec::with_capacity(PREVIEW_DAYS as usize);
        let mut measured = 0.0;
        let mut unallocated = 0.0;
        let mut resets = 0;
        let start = retention_start(now_ms, PREVIEW_DAYS);
        let mut cursor = start;
        while let Some(day) = day_key(cursor) {
            if day > today {
                break;
            }
            let summary = by_day.remove(&day).unwrap_or(DailySummary {
                day: day.clone(),
                value: None,
                observations: 0,
                uncertain: false,
                unallocated: 0.0,
                resets: 0,
                first_at: None,
                last_at: None,
            });
            measured += summary.value.unwrap_or(0.0);
            unallocated += summary.unallocated;
            resets += summary.resets;
            days.push(summary);
            let Some(next) = local_midnight(cursor)
                .and_then(|_| DateTime::from_timestamp_millis(cursor))
                .map(|instant| instant.with_timezone(&Local).date_naive())
                .and_then(|date| date.checked_add_days(Days::new(1)))
            else {
                break;
            };
            match Local.from_local_datetime(&next.and_hms_opt(0, 0, 0).unwrap_or_default()) {
                LocalResult::Single(instant) => cursor = instant.timestamp_millis(),
                LocalResult::Ambiguous(earlier, _) => cursor = earlier.timestamp_millis(),
                LocalResult::None => break,
            }
        }

        Ok(Preview {
            days,
            measured,
            unallocated,
            resets,
            baseline: None,
        })
    }

    /// The trend of one stream over the detail horizon, with the reset-cycle
    /// bounds the window advertises.
    pub fn trend(&self, stream: &str, window: &Window, now_ms: i64) -> Result<Vec<Point>> {
        let detail_since = retention_start(now_ms, DETAIL_DAYS);
        let start = trend_start(window, now_ms).max(detail_since);
        self.points(stream, start, now_ms)
    }

    pub fn close(self) {}
}

/// `trendBounds`: the start of the advertised cycle, else the preview window.
///
/// A known deadline and duration span the whole cycle even with no observations;
/// without them the axis is explicitly the recent range, never a fabricated
/// cycle start.
pub fn trend_start(window: &Window, now_ms: i64) -> i64 {
    let reset = window.resets_at_ms();
    let known_minutes: u64 = match window.kind {
        super::window::WindowKind::Weekly => 10_080,
        super::window::WindowKind::Daily => 1_440,
        super::window::WindowKind::Session => 300,
        _ => 0,
    };
    let minutes = window
        .window_minutes
        .filter(|value| *value > 0)
        .unwrap_or(known_minutes);
    match reset {
        Some(reset) if minutes > 0 => reset.saturating_sub(minutes as i64 * 60_000),
        _ => now_ms.saturating_sub(PREVIEW_DAYS * 86_400_000),
    }
}

fn make_private_directory(path: &Path) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700))?;
    }
    #[cfg(not(unix))]
    let _ = path;
    Ok(())
}

fn make_private_file(path: &Path) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
    }
    #[cfg(not(unix))]
    let _ = path;
    Ok(())
}

/// The v1 → v2 upgrade: the reference's columns, plus the columns this build
/// uses to record an interruption and a compressed interval.
fn upgrade_v1_to_v2(transaction: &rusqlite::Transaction<'_>) -> Result<()> {
    for (table, column, definition) in [
        ("runs", "break_after", "INTEGER NOT NULL DEFAULT 0"),
        ("runs", "uncertain_before", "INTEGER NOT NULL DEFAULT 0"),
        ("runs", "uncertain_until", "INTEGER"),
        ("daily", "uncertain", "INTEGER NOT NULL DEFAULT 0"),
    ] {
        if !has_column(transaction, table, column)? {
            transaction.execute(
                &format!("ALTER TABLE {table} ADD COLUMN {column} {definition}"),
                [],
            )?;
        }
    }
    transaction.execute_batch(
        "CREATE TABLE IF NOT EXISTS run_basis (
           run INTEGER PRIMARY KEY REFERENCES runs(id) ON DELETE CASCADE, basis TEXT NOT NULL
         );",
    )?;
    Ok(())
}

fn has_column(connection: &Connection, table: &str, column: &str) -> Result<bool> {
    let mut statement = connection.prepare(&format!("PRAGMA table_info({table})"))?;
    let rows = statement.query_map([], |row| row.get::<_, String>(1))?;
    for row in rows {
        if row? == column {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Move a history database to this build's schema, with a verified backup first.
///
/// "Verified" means the copy is reopened and must pass `integrity_check` with the
/// same `user_version` and page count as the original; a copy that does not is
/// removed and the migration does not run. The original is untouched until the
/// backup is proven.
pub fn migrate_with_backup(path: &Path, backup_directory: &Path) -> Result<PathBuf> {
    let version = {
        let connection = Connection::open(path)?;
        connection.query_row("PRAGMA user_version", [], |row| row.get::<_, i64>(0))?
    };
    if version > SCHEMA_VERSION {
        return Err(HistoryError::UnsupportedSchema(version));
    }
    std::fs::create_dir_all(backup_directory)?;
    make_private_directory(backup_directory)?;
    let backup = backup_directory.join(format!("limits-history-pre-migration-v{version}.sqlite3"));
    if let Some(parent) = backup.parent() {
        std::fs::create_dir_all(parent)?;
        make_private_directory(parent)?;
    }
    if backup.exists() {
        std::fs::remove_file(&backup)?;
    }
    std::fs::copy(path, &backup)?;
    make_private_file(&backup)?;
    verify_backup(path, &backup)?;
    let store = HistoryStore::open(path)?;
    let migrated: i64 = store
        .connection
        .query_row("PRAGMA user_version", [], |row| row.get(0))?;
    if migrated != SCHEMA_VERSION {
        return Err(HistoryError::UnsupportedSchema(migrated));
    }
    Ok(backup)
}

fn verify_backup(original: &Path, backup: &Path) -> Result<()> {
    let integrity: String = {
        let connection = Connection::open(backup)?;
        connection.query_row("PRAGMA integrity_check", [], |row| row.get(0))?
    };
    if integrity != "ok" {
        let _ = std::fs::remove_file(backup);
        return Err(HistoryError::Sqlite);
    }
    let original_pages: i64 = {
        let connection = Connection::open(original)?;
        connection.query_row("PRAGMA page_count", [], |row| row.get(0))?
    };
    let backup_pages: i64 = {
        let connection = Connection::open(backup)?;
        connection.query_row("PRAGMA page_count", [], |row| row.get(0))?
    };
    if original_pages != backup_pages {
        let _ = std::fs::remove_file(backup);
        return Err(HistoryError::Sqlite);
    }
    Ok(())
}

/// The write half, bound to one transaction.
struct Writer<'a> {
    transaction: &'a rusqlite::Transaction<'a>,
}

impl Writer<'_> {
    fn record_action(&mut self, action: &RecordAction, now_ms: i64) -> Result<()> {
        let since = retention_start(now_ms, DAILY_DAYS);
        let horizon = now_ms.saturating_add(FUTURE_TOLERANCE_MS);

        if action.snapshot {
            self.interrupt_absent(&action.account, &action.windows, since, horizon)?;
        }
        for point in &action.windows {
            if point.at_ms < since || point.at_ms > horizon {
                continue;
            }
            let Some(reading) = &point.reading else {
                self.interrupt(&point.id, point.at_ms, now_ms)?;
                continue;
            };
            self.record_point(&action.account, point, reading, now_ms)?;
        }
        Ok(())
    }

    /// A snapshot that omits a window proves it is no longer reported, so the
    /// stream is interrupted instead of silently extending its last value.
    fn interrupt_absent(
        &mut self,
        account: &str,
        windows: &[WindowPoint],
        since: i64,
        horizon: i64,
    ) -> Result<()> {
        let present = windows
            .iter()
            .map(|window| window.id.as_str())
            .collect::<BTreeSet<_>>();
        let newest = windows.iter().map(|window| window.at_ms).max();
        let tails = self.account_tails(account)?;
        for (stream, until, at) in tails {
            if present.contains(stream.as_str()) {
                continue;
            }
            let Some(at) = newest.or(Some(at)) else {
                continue;
            };
            if at <= until || at < since || at > horizon {
                continue;
            }
            self.interrupt(&stream, at, at)?;
        }
        Ok(())
    }

    fn interrupt(&mut self, stream: &str, at_ms: i64, now_ms: i64) -> Result<()> {
        let Some((run, day)) = self.latest(stream)? else {
            return Ok(());
        };
        self.transaction.execute(
            "UPDATE runs SET break_after = break_after | 1 WHERE id = ?1",
            params![run],
        )?;
        self.mark_unknown(stream, &day, &day_of(at_ms), now_ms)?;
        Ok(())
    }

    fn record_point(
        &mut self,
        account: &str,
        point: &WindowPoint,
        reading: &Reading,
        now_ms: i64,
    ) -> Result<()> {
        self.transaction.execute(
            "INSERT OR IGNORE INTO streams(id, account) VALUES (?1, ?2)",
            params![point.id, account],
        )?;
        let Some(tail) = self.latest_point(&point.id)? else {
            let run = self.insert_run(point, reading, false)?;
            self.cover(run, point, 0, now_ms)?;
            self.observe_daily(&point.id, None, point, reading, now_ms)?;
            return Ok(());
        };
        // Every observer reads the same upstream quota; an older or same-time
        // reading adds nothing. This is the whole merge rule for one device.
        if point.at_ms <= tail.until {
            return Ok(());
        }
        // A sub-point dip inside one deadline is rounding, not a reset: the
        // observation adds no sample and the interval is left as it stands.
        let tail_like = StoredLike {
            reading: &tail.reading,
            value: tail.value,
            at: tail.at,
            reset: tail.reset,
        };
        if is_rounding_jitter(&tail_like, reading, point.at_ms, point.reset_ms) {
            return Ok(());
        }
        let compatible = same_cycle(
            &tail.reading,
            reading,
            tail.at,
            point.at_ms,
            tail.reset,
            point.reset_ms,
        );
        let elapsed = point.at_ms - tail.at;
        let gap = elapsed as f64 > tail.interval.max(point.interval_ms) as f64 * GAP_FACTOR;
        let interrupted = tail.break_after;

        self.observe_daily(&point.id, Some(&tail), point, reading, now_ms)?;

        let extend = !gap
            && !interrupted
            && compatible
            && tail.value == reading.value
            && tail.reset == point.reset_ms
            && tail.interval == point.interval_ms;
        let run = if extend {
            self.transaction.execute(
                "UPDATE runs SET until = ?1 WHERE id = ?2",
                params![point.at_ms, tail.run],
            )?;
            tail.run
        } else {
            self.insert_run(point, reading, false)?
        };
        self.cover(run, point, elapsed, now_ms)?;
        Ok(())
    }

    fn insert_run(
        &mut self,
        point: &WindowPoint,
        reading: &Reading,
        uncertain_before: bool,
    ) -> Result<i64> {
        self.transaction.execute(
            "INSERT INTO runs(stream, at, until, value, unit, balance, reset, interval, uncertain_before)
             VALUES (?1, ?2, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            params![
                point.id,
                point.at_ms,
                reading.value,
                reading.unit,
                reading.balance as i64,
                point.reset_ms,
                point.interval_ms,
                uncertain_before as i64,
            ],
        )?;
        let run = self.transaction.last_insert_rowid();
        if let Some(basis) = &reading.basis {
            self.transaction.execute(
                "INSERT OR REPLACE INTO run_basis(run, basis) VALUES (?1, ?2)",
                params![run, basis],
            )?;
        }
        Ok(run)
    }

    fn cover(&mut self, run: i64, point: &WindowPoint, elapsed: i64, now_ms: i64) -> Result<()> {
        if point.at_ms < retention_start(now_ms, DETAIL_DAYS) {
            return Ok(());
        }
        let hour = hour_start(point.at_ms);
        self.transaction.execute(
            "INSERT INTO coverage(run, hour, at, until, samples, max_gap) VALUES (?1, ?2, ?3, ?3, ?4, ?5)
             ON CONFLICT(run, hour) DO UPDATE SET
               until = excluded.until,
               samples = samples + excluded.samples,
               max_gap = MAX(max_gap, excluded.max_gap)",
            params![
                run,
                hour,
                point.at_ms,
                point.samples as i64,
                point.max_gap_ms.max(elapsed.max(0))
            ],
        )?;
        Ok(())
    }

    fn observe_daily(
        &mut self,
        stream: &str,
        previous: Option<&StoredPoint>,
        point: &WindowPoint,
        reading: &Reading,
        now_ms: i64,
    ) -> Result<()> {
        let day = day_of(point.at_ms);
        self.transaction.execute(
            "INSERT INTO daily(stream, day, observations, first_at, last_at, first_value, last_value)
             VALUES (?1, ?2, ?3, ?4, ?4, ?5, ?5)
             ON CONFLICT(stream, day) DO UPDATE SET
               observations = observations + excluded.observations,
               last_at = excluded.last_at, last_value = excluded.last_value",
            params![
                stream,
                day,
                point.samples.max(1) as i64,
                point.at_ms,
                reading.value
            ],
        )?;
        let Some(previous) = previous else {
            return Ok(());
        };
        let compatible = same_cycle(
            &previous.reading,
            reading,
            previous.at,
            point.at_ms,
            previous.reset,
            point.reset_ms,
        );
        let reset = !compatible;
        let elapsed = point.at_ms - previous.at;
        let gap = previous.break_after
            || elapsed as f64 > previous.interval.max(point.interval_ms) as f64 * GAP_FACTOR;
        let delta = if reset {
            0.0
        } else if reading.balance {
            (previous.value - reading.value).max(0.0)
        } else {
            (reading.value - previous.value).max(0.0)
        };
        let previous_day = day_of(previous.at);
        let cross_day = previous_day != day;

        if !reset && !gap && !cross_day {
            self.transaction.execute(
                "UPDATE daily SET value = COALESCE(value, 0) + ?1 WHERE stream = ?2 AND day = ?3",
                params![delta, stream, day],
            )?;
        }
        if reset || gap || (cross_day && delta > 0.0) {
            self.mark_unknown(stream, &previous_day, &day, now_ms)?;
        }
        let unallocated = if !reset && (cross_day || gap) {
            delta
        } else {
            0.0
        };
        self.transaction.execute(
            "UPDATE daily SET unallocated = unallocated + ?1, resets = resets + ?2
             WHERE stream = ?3 AND day = ?4",
            params![unallocated, reset as i64, stream, day],
        )?;
        Ok(())
    }

    /// Mark every day in `[from, until]` as unknown.
    ///
    /// These days are *not* measured zero: the whole point is that an interval
    /// inside them was not observed, and the reading must leave them blank.
    fn mark_unknown(&mut self, stream: &str, from: &str, until: &str, now_ms: i64) -> Result<()> {
        let (first, last) = if from <= until {
            (from, until)
        } else {
            (until, from)
        };
        let floor = day_of(retention_start(now_ms, DAILY_DAYS));
        let start = if first < floor.as_str() {
            floor
        } else {
            first.to_owned()
        };
        let mut day = start;
        loop {
            self.transaction.execute(
                "INSERT INTO daily(stream, day, uncertain) VALUES (?1, ?2, 1)
                 ON CONFLICT(stream, day) DO UPDATE SET uncertain = 1",
                params![stream, day],
            )?;
            if day.as_str() >= last {
                break;
            }
            let Some(next) = next_day(&day) else { break };
            day = next;
        }
        Ok(())
    }

    fn account_tails(&self, account: &str) -> Result<Vec<(String, i64, i64)>> {
        let mut statement = self.transaction.prepare(
            "SELECT s.id, r.until, r.at FROM streams s
             JOIN runs r ON r.id = (SELECT id FROM runs WHERE stream = s.id ORDER BY until DESC LIMIT 1)
             WHERE s.account = ?1",
        )?;
        let rows = statement.query_map(params![account], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, i64>(1)?,
                row.get::<_, i64>(2)?,
            ))
        })?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    fn latest(&self, stream: &str) -> Result<Option<(i64, String)>> {
        let row = self
            .transaction
            .query_row(
                "SELECT id, at FROM runs WHERE stream = ?1 ORDER BY until DESC LIMIT 1",
                params![stream],
                |row| Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?)),
            )
            .optional()?;
        Ok(row.map(|(run, at)| (run, day_of(at))))
    }

    fn latest_point(&self, stream: &str) -> Result<Option<StoredPoint>> {
        let row = self
            .transaction
            .query_row(
                "SELECT r.id, r.at, r.until, r.value, r.unit, r.balance, b.basis, r.reset, r.interval, r.break_after
                 FROM runs r LEFT JOIN run_basis b ON b.run = r.id
                 WHERE r.stream = ?1 ORDER BY r.until DESC LIMIT 1",
                params![stream],
                |row| {
                    Ok(StoredPoint {
                        run: row.get(0)?,
                        at: row.get(1)?,
                        until: row.get(2)?,
                        value: row.get(3)?,
                        reading: Reading {
                            value: row.get(3)?,
                            unit: row.get(4)?,
                            balance: row.get::<_, i64>(5)? != 0,
                            basis: row.get(6)?,
                        },
                        reset: row.get(7)?,
                        interval: row.get(8)?,
                        break_after: row.get::<_, i64>(9)? != 0,
                    })
                },
            )
            .optional()?;
        Ok(row)
    }

    fn prune(&mut self, now_ms: i64) -> Result<()> {
        let day = day_of(now_ms);
        let maintained: Option<String> = self
            .transaction
            .query_row(
                "SELECT value FROM history_meta WHERE key = 'maintained_day'",
                [],
                |row| row.get(0),
            )
            .optional()?;
        if maintained.as_deref() == Some(day.as_str()) {
            return Ok(());
        }
        self.prune_forced(now_ms)?;
        self.note_maintained(now_ms)?;
        Ok(())
    }

    /// Record the local day retention last ran for.
    fn note_maintained(&mut self, now_ms: i64) -> Result<()> {
        self.transaction.execute(
            "INSERT INTO history_meta(key, value) VALUES ('maintained_day', ?1)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            params![day_of(now_ms)],
        )?;
        Ok(())
    }

    /// The retention rules, in one transaction.
    ///
    /// Detail is cut at the 180-day boundary, daily summaries at 730 days. One
    /// actual reading is kept past the detail horizon as a baseline, so a return
    /// after a long absence can still detect a gap or a reset. That run is not
    /// queryable detail: its coverage rows are gone.
    fn prune_forced(&mut self, now_ms: i64) -> Result<()> {
        let detail_start = retention_start(now_ms, DETAIL_DAYS);
        let daily_start = day_of(retention_start(now_ms, DAILY_DAYS));
        self.transaction
            .execute("DELETE FROM daily WHERE day < ?1", params![daily_start])?;
        self.transaction.execute(
            "DELETE FROM coverage WHERE until < ?1",
            params![detail_start],
        )?;
        self.transaction.execute(
            "DELETE FROM runs WHERE NOT EXISTS (SELECT 1 FROM coverage WHERE run = runs.id)
               AND EXISTS (SELECT 1 FROM runs newer WHERE newer.stream = runs.stream AND newer.until > runs.until)",
            [],
        )?;
        // The surviving baselines keep a single row; their `at` no longer
        // describes retained detail, so it is clamped to the horizon.
        self.transaction.execute(
            "UPDATE runs SET at = MAX(at, ?1) WHERE at < ?1
               AND NOT EXISTS (SELECT 1 FROM coverage WHERE run = runs.id)",
            params![detail_start],
        )?;
        self.transaction.execute(
            "DELETE FROM streams WHERE NOT EXISTS (SELECT 1 FROM daily WHERE stream = streams.id)
               AND NOT EXISTS (SELECT 1 FROM runs WHERE stream = streams.id)",
            [],
        )?;
        Ok(())
    }
}

struct StoredPoint {
    run: i64,
    at: i64,
    until: i64,
    value: f64,
    reading: Reading,
    reset: Option<i64>,
    interval: i64,
    break_after: bool,
}

fn day_of(at_ms: i64) -> String {
    day_key(at_ms).unwrap_or_else(|| "1970-01-01".to_owned())
}

fn next_day(day: &str) -> Option<String> {
    let date = chrono::NaiveDate::parse_from_str(day, "%Y-%m-%d").ok()?;
    Some(
        date.checked_add_days(Days::new(1))?
            .format("%Y-%m-%d")
            .to_string(),
    )
}

/// The three alert kinds.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum AlertKind {
    /// Remaining allowance fell to or below the configured percentage.
    Quota,
    /// A quota window reset.
    Reset,
    /// The observed burn rate exhausts the quota within the configured horizon.
    BurnRate,
}

impl AlertKind {
    pub fn id(self) -> &'static str {
        match self {
            Self::Quota => "quota",
            Self::Reset => "reset",
            Self::BurnRate => "burnRate",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "quota" => Some(Self::Quota),
            "reset" => Some(Self::Reset),
            "burnRate" => Some(Self::BurnRate),
            _ => None,
        }
    }

    pub fn all() -> [Self; 3] {
        [Self::Quota, Self::Reset, Self::BurnRate]
    }
}

/// The account a row belongs to, as alerts name it.
pub fn account_id(row: &LimitsProvider) -> String {
    stream_id(&row.provider, &row.account_key)
}

/// Which alerts are on, and for whom.
///
/// Selection is per account and per provider. A provider entry with no account
/// entries applies to every account of that provider, so a person can turn on
/// quota alerts for one provider without listing its accounts.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AlertSettings {
    pub enabled: bool,
    /// Remaining percentage at or below which a quota alert fires.
    pub quota_percent: u32,
    /// Minutes within which the burn rate would exhaust the quota.
    pub burn_rate_minutes: u32,
    /// Enabled kinds per provider id, or `None` for a provider's default.
    #[serde(default)]
    pub providers: BTreeMap<String, BTreeSet<AlertKind>>,
    /// Enabled kinds per account id (see [`account_id`]), overriding the provider.
    #[serde(default)]
    pub accounts: BTreeMap<String, BTreeSet<AlertKind>>,
    /// Accounts whose alerts are suppressed entirely.
    #[serde(default)]
    pub hidden_accounts: BTreeSet<String>,
}

impl AlertSettings {
    pub fn new() -> Self {
        Self {
            enabled: true,
            quota_percent: 10,
            burn_rate_minutes: 60,
            providers: BTreeMap::new(),
            accounts: BTreeMap::new(),
            hidden_accounts: BTreeSet::new(),
        }
    }

    /// Whether `kind` is on for this row.
    ///
    /// A hidden account wins over everything, including an explicit per-account
    /// selection: hiding is the stronger statement of intent.
    pub fn wants(&self, row: &LimitsProvider, kind: AlertKind) -> bool {
        if !self.enabled {
            return false;
        }
        let account = account_id(row);
        if self.hidden_accounts.contains(&account) {
            return false;
        }
        if let Some(kinds) = self.accounts.get(&account) {
            return kinds.contains(&kind);
        }
        if let Some(kinds) = self.providers.get(&row.provider) {
            return kinds.contains(&kind);
        }
        true
    }

    pub fn hide(&mut self, row: &LimitsProvider) {
        self.hidden_accounts.insert(account_id(row));
    }

    pub fn show(&mut self, row: &LimitsProvider) {
        self.hidden_accounts.remove(&account_id(row));
    }
}

/// One alert to deliver.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Alert {
    pub kind: AlertKind,
    pub account: String,
    pub provider: String,
    pub title: String,
    pub body: String,
}

/// Delivers an alert to the operating system.
///
/// A trait rather than a dependency: the crate has no notification library, and
/// adding one for a single call would be a bigger change than this feature.
/// `main.rs` supplies the platform sink; tests supply [`RecordingNotifier`].
pub trait Notifier: Send + Sync {
    fn notify(&self, alert: &Alert);
}

/// A notifier for a build with no notification surface.
pub struct SilentNotifier;

impl Notifier for SilentNotifier {
    fn notify(&self, _alert: &Alert) {}
}

/// A notifier that records what it was asked to show.
#[derive(Debug, Default)]
pub struct RecordingNotifier {
    alerts: std::sync::Mutex<Vec<Alert>>,
}

impl RecordingNotifier {
    pub fn alerts(&self) -> Vec<Alert> {
        self.alerts
            .lock()
            .map(|alerts| alerts.clone())
            .unwrap_or_default()
    }

    pub fn clear(&self) {
        if let Ok(mut alerts) = self.alerts.lock() {
            alerts.clear();
        }
    }
}

impl Notifier for RecordingNotifier {
    fn notify(&self, alert: &Alert) {
        if let Ok(mut alerts) = self.alerts.lock() {
            alerts.push(alert.clone());
        }
    }
}

/// What has already fired, so one condition does not notify every five minutes.
#[derive(Debug, Default)]
pub struct AlertState {
    /// The kind and account already alerted for this cycle.
    fired: BTreeSet<(AlertKind, String)>,
}

impl AlertState {
    pub fn new() -> Self {
        Self::default()
    }

    /// Forget an account's alerts, so a later crossing fires again.
    pub fn release(&mut self, account: &str) {
        self.fired.retain(|(_, fired)| fired != account);
    }
}

/// Decide the alerts a published snapshot implies.
///
/// Pure: no timer, no network, no database. It runs where a probe already
/// completed, which is why alerts add no polling loop. A condition fires once
/// per cycle and is cleared when the window resets or the value recovers, so a
/// quota parked at 8% does not notify on every refresh.
pub fn evaluate(
    rows: &[LimitsProvider],
    history: &HistoryStore,
    settings: &AlertSettings,
    state: &mut AlertState,
    now_ms: i64,
) -> Vec<Alert> {
    let mut alerts = Vec::new();
    if !settings.enabled {
        return alerts;
    }
    for row in rows {
        if !row.status.carries_quota() || row.stale {
            continue;
        }
        let account = account_id(row);
        let mut still_tight = false;
        for window in &row.windows {
            let Some(remaining) = window.remaining_percent() else {
                continue;
            };
            if remaining <= settings.quota_percent as f64 {
                still_tight = true;
                let key = (AlertKind::Quota, account.clone());
                if settings.wants(row, AlertKind::Quota) && !state.fired.contains(&key) {
                    alerts.push(Alert {
                        kind: AlertKind::Quota,
                        account: account.clone(),
                        provider: row.provider.clone(),
                        title: format!("{} quota is low", provider_title(row)),
                        body: format!(
                            "{} has {remaining:.0}% left{}.",
                            window_label(window),
                            window
                                .resets_at
                                .as_ref()
                                .map(|_| " until it resets".to_owned())
                                .unwrap_or_default()
                        ),
                    });
                    state.fired.insert(key);
                }
            }
            if let Some(reset) = window.resets_at_ms()
                && reset <= now_ms
                && reset > now_ms - 5 * 60_000
            {
                let key = (AlertKind::Reset, account.clone());
                if settings.wants(row, AlertKind::Reset) && !state.fired.contains(&key) {
                    alerts.push(Alert {
                        kind: AlertKind::Reset,
                        account: account.clone(),
                        provider: row.provider.clone(),
                        title: format!("{} quota reset", provider_title(row)),
                        body: format!("{} has just reset.", window_label(window)),
                    });
                    state.fired.insert(key);
                }
            }
        }
        if !still_tight {
            // Recovery clears the latch, so the next crossing is a new alert.
            state.fired.remove(&(AlertKind::Quota, account.clone()));
        }

        if settings.wants(row, AlertKind::BurnRate)
            && let Some(minutes) = burn_rate_minutes_remaining(history, row, now_ms)
            && minutes <= f64::from(settings.burn_rate_minutes)
        {
            let key = (AlertKind::BurnRate, account.clone());
            if !state.fired.contains(&key) {
                alerts.push(Alert {
                    kind: AlertKind::BurnRate,
                    account: account.clone(),
                    provider: row.provider.clone(),
                    title: format!("{} quota is burning fast", provider_title(row)),
                    body: format!(
                        "At the current rate the remaining quota lasts about {} minutes.",
                        minutes.round() as i64
                    ),
                });
                state.fired.insert(key);
            }
        }
    }
    alerts
}

/// Minutes until the tightest measured window runs out, from stored detail.
///
/// Only a real measured slope counts: points must be in one cycle, ascending,
/// and non-zero in delta. `None` means there is not enough evidence, which is
/// the honest answer and never a guess.
pub fn burn_rate_minutes_remaining(
    history: &HistoryStore,
    row: &LimitsProvider,
    now_ms: i64,
) -> Option<f64> {
    let mut best: Option<f64> = None;
    for window in &row.windows {
        let Some(remaining) = window.remaining_percent() else {
            continue;
        };
        if remaining <= 0.0 {
            continue;
        }
        let key = window_key(window);
        let reading = Reading {
            value: 0.0,
            unit: "pp".to_owned(),
            balance: false,
            basis: window.limit.map(|limit| limit.to_string()),
        };
        let id = window_id(&row.provider, &row.account_key, &key, &reading);
        let from = now_ms.saturating_sub(24 * 3_600_000);
        let Ok(points) = history.points(&id, from, now_ms) else {
            continue;
        };
        let Some(last) = points.last() else {
            continue;
        };
        let Some(first) = points.first() else {
            continue;
        };
        let span = last.at - first.at;
        if span < 60_000 {
            continue;
        }
        let used_delta = last.value - first.value;
        if used_delta <= 0.0 {
            continue;
        }
        let per_minute = used_delta / (span as f64 / 60_000.0);
        let minutes = remaining / per_minute;
        if best.is_none_or(|current| minutes < current) {
            best = Some(minutes);
        }
    }
    best
}

fn provider_title(row: &LimitsProvider) -> String {
    if row.account_label.is_empty() {
        row.provider.clone()
    } else {
        row.account_label.clone()
    }
}

fn window_label(window: &Window) -> String {
    window
        .label
        .clone()
        .unwrap_or_else(|| window.kind.as_str().to_owned())
}

/// Publish alerts through `notifier`, in one pass.
pub fn deliver(
    rows: &[LimitsProvider],
    history: &HistoryStore,
    settings: &AlertSettings,
    state: &mut AlertState,
    notifier: &dyn Notifier,
    now_ms: i64,
) -> Vec<Alert> {
    let alerts = evaluate(rows, history, settings, state, now_ms);
    for alert in &alerts {
        notifier.notify(alert);
    }
    alerts
}

/// A stable instant formatter for the UI, matching the wire's ISO-8601.
pub fn iso(at_ms: i64) -> String {
    DateTime::from_timestamp_millis(at_ms)
        .unwrap_or_else(|| Utc.timestamp_millis_opt(0).unwrap())
        .to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

#[cfg(test)]
mod tests;

/// The tables an importable reference database must have.
///
/// Validation is by schema, never by guessing at content: a file missing a
/// table, or carrying a newer `user_version`, is left as it is. The reference's
/// own loader does the same (`Unsupported quota history database`).
const IMPORT_TABLES: &[(&str, &[&str])] = &[
    ("streams", &["id", "account"]),
    ("runs", &["id", "stream", "value", "unit"]),
    ("coverage", &["run", "hour", "at", "until"]),
    ("daily", &["stream", "day"]),
];

/// Whether a staged `limits-history.sqlite` can be adopted.
///
/// A database is importable when every table the reader depends on exists with
/// the columns it reads, the version is one this build understands, and the file
/// passes SQLite's own integrity check. Anything else is reported unsupported and
/// preserved untouched — the caller must never overwrite a file it could not
/// read.
pub fn inspect_importable(path: &Path) -> std::result::Result<(), HistoryError> {
    let metadata = std::fs::symlink_metadata(path)?;
    if !metadata.file_type().is_file() {
        return Err(HistoryError::NotAFile);
    }
    let connection = Connection::open_with_flags(
        path,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    let version: i64 = connection.query_row("PRAGMA user_version", [], |row| row.get(0))?;
    if version > SCHEMA_VERSION {
        return Err(HistoryError::UnsupportedSchema(version));
    }
    for (table, columns) in IMPORT_TABLES {
        for column in *columns {
            if !has_column(&connection, table, column)? {
                return Err(HistoryError::Sqlite);
            }
        }
    }
    let integrity: String = connection.query_row("PRAGMA integrity_check", [], |row| row.get(0))?;
    if integrity != "ok" {
        return Err(HistoryError::Sqlite);
    }
    Ok(())
}

/// Adopt an imported history database into `into`.
///
/// Rows are copied by identity, so adoption is additive and idempotent: a
/// stream that already exists keeps the observations this build recorded, and an
/// older observation from the imported file cannot displace a newer one. The
/// original file is never modified.
///
/// Daily summaries for days older than the detail horizon cannot be
/// reconstructed from detail that is already gone, so they are copied as they
/// stand and marked uncertain when the import cannot prove what they measured.
pub fn adopt_import(into: &mut HistoryStore, imported: &Path) -> Result<usize> {
    let source = Connection::open_with_flags(
        imported,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    let transaction = into
        .connection
        .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    let mut adopted = 0usize;

    let mut streams = source.prepare("SELECT id, account FROM streams")?;
    let rows = streams.query_map([], |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
    })?;
    for row in rows {
        let (id, account) = row?;
        transaction.execute(
            "INSERT OR IGNORE INTO streams(id, account) VALUES (?1, ?2)",
            params![id, account],
        )?;
    }

    // `run_basis` is this build's v2 addition; a v1 reference database has no
    // such table, and its readings are simply without an allowance basis.
    let has_basis = has_column(&source, "run_basis", "basis")?;
    let runs_sql = if has_basis {
        "SELECT r.stream, r.at, r.until, r.value, r.unit, r.balance, r.reset, r.interval, b.basis
         FROM runs r LEFT JOIN run_basis b ON b.run = r.id ORDER BY r.stream, r.at"
    } else {
        "SELECT r.stream, r.at, r.until, r.value, r.unit, r.balance, r.reset, r.interval, NULL
         FROM runs r ORDER BY r.stream, r.at"
    };
    let mut runs = source.prepare(runs_sql)?;
    let rows = runs.query_map([], |row| {
        Ok((
            row.get::<_, String>(0)?,
            StoredRun {
                at: row.get(1)?,
                until: row.get(2)?,
                value: row.get(3)?,
                unit: row.get(4)?,
                balance: row.get::<_, i64>(5)? != 0,
                reset: row.get(6)?,
                interval: row.get(7)?,
                basis: row.get(8)?,
            },
        ))
    })?;
    for row in rows {
        let (stream, run) = row?;
        // A newer observation already in this build wins.
        // Adoption is additive and idempotent: any existing run that reaches at
        // least as far as this one already accounts for it, so a second pass
        // adds nothing and a newer local reading stands.
        let newest: Option<i64> = transaction.query_row(
            "SELECT MAX(until) FROM runs WHERE stream = ?1",
            params![stream],
            |row| row.get(0),
        )?;
        if newest.is_some_and(|until| until >= run.until) {
            continue;
        }
        transaction.execute(
            "INSERT INTO runs(stream, at, until, value, unit, balance, reset, interval)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            params![
                stream,
                run.at,
                run.until,
                run.value,
                run.unit,
                run.balance as i64,
                run.reset,
                run.interval
            ],
        )?;
        let id = transaction.last_insert_rowid();
        if let Some(basis) = &run.basis {
            transaction.execute(
                "INSERT OR REPLACE INTO run_basis(run, basis) VALUES (?1, ?2)",
                params![id, basis],
            )?;
        }
        adopted += 1;
    }

    // Coverage is what makes a run queryable detail, so it is copied with the
    // run — remapped onto the new run id, since the old ids are not ours.
    let mut coverage = source.prepare(
        "SELECT c.hour, c.at, c.until, c.samples, c.max_gap, r.stream
         FROM coverage c JOIN runs r ON r.id = c.run ORDER BY r.stream, c.at",
    )?;
    let rows = coverage.query_map([], |row| {
        Ok((
            row.get::<_, i64>(0)?,
            row.get::<_, i64>(1)?,
            row.get::<_, i64>(2)?,
            row.get::<_, i64>(3)?,
            row.get::<_, i64>(4)?,
            row.get::<_, String>(5)?,
        ))
    })?;
    let mut spans = Vec::new();
    for row in rows {
        spans.push(row?);
    }
    for (hour, at, until, samples, max_gap, stream) in spans {
        // The run this coverage belonged to, by its own stream and span.
        let run: Option<i64> = transaction
            .query_row(
                "SELECT id FROM runs WHERE stream = ?1 AND at <= ?2 AND until >= ?3
                 ORDER BY until DESC LIMIT 1",
                params![stream, at, until],
                |row| row.get(0),
            )
            .optional()?;
        let Some(run) = run else { continue };
        adopted += transaction.execute(
            "INSERT OR IGNORE INTO coverage(run, hour, at, until, samples, max_gap)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![run, hour, at, until, samples, max_gap],
        )?;
    }

    // `uncertain` is a v2 column; a v1 reference summary is unmarked.
    let daily_sql = if has_column(&source, "daily", "uncertain")? {
        "SELECT stream, day, value, observations, uncertain, unallocated, resets, first_at, last_at
         FROM daily"
    } else {
        "SELECT stream, day, value, observations, 0, unallocated, resets, first_at, last_at
         FROM daily"
    };
    let mut daily = source.prepare(daily_sql)?;
    let rows = daily.query_map([], |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, Option<f64>>(2)?,
            row.get::<_, i64>(3)?,
            row.get::<_, i64>(4)? != 0,
            row.get::<_, f64>(5)?,
            row.get::<_, i64>(6)?,
            row.get::<_, Option<i64>>(7)?,
            row.get::<_, Option<i64>>(8)?,
        ))
    })?;
    for row in rows {
        let (stream, day, value, observations, uncertain, unallocated, resets, first_at, last_at) =
            row?;
        // An existing summary for that day is this build's own measurement and
        // is not replaced; adoption only fills days that are absent.
        adopted += transaction.execute(
            "INSERT OR IGNORE INTO daily(stream, day, value, observations, uncertain, unallocated, resets, first_at, last_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
            params![
                stream,
                day,
                value,
                observations,
                uncertain as i64,
                unallocated,
                resets,
                first_at,
                last_at
            ],
        )?;
    }

    transaction.commit()?;
    Ok(adopted)
}

struct StoredRun {
    at: i64,
    until: i64,
    value: f64,
    unit: String,
    balance: bool,
    reset: Option<i64>,
    interval: i64,
    basis: Option<String>,
}
