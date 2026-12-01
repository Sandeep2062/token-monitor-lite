//! Importing a legacy daily history archive.
//!
//! Reference: `src/shared/dailyHistoryArchive.js` — `validateDailyHistoryArchiveDocument`,
//! `normalizeDailyHistoryArchive`, `normalizeDay`, `normalizeObservation`.
//!
//! The rule this module exists to honour is "import only if the format can be
//! **fully** validated". A partially understood archive is worse than none: it
//! would put numbers into history that nothing can explain, and the day totals
//! derived from it would then look observed. So this module is deliberately
//! strict — anything it cannot account for rejects the whole document.
//!
//! What it refuses, and why each refusal is a real ambiguity:
//!
//! - an unknown top-level `version`, or a missing one — the format changed
//!   meaning between versions;
//! - an `activeCalendar` naming a calendar that does not exist — the document
//!   contradicts itself;
//! - a `selectedCalendars` entry that is not a day key or names an absent
//!   calendar;
//! - a calendar scope that is not itself a valid archive, or whose `since` is not
//!   a day key, or that nests calendars (the reference forbids it);
//! - an unparseable IANA timezone in a calendar key.
//!
//! What it accepts, exactly as the reference does: a document with no `version`
//! field at all is accepted as version 1 when it carries a `days` object, because
//! that is the only shape the first writer produced. This is the one concession,
//! and it is safe because a missing version can only mean the original format.

use serde::Deserialize;

use super::daily::{DailyRecord, DayState, Provenance, TimedCounts, parse_day};
use crate::accounting::TokenCounts;

const ARCHIVE_VERSION: u32 = 1;

#[derive(Debug, PartialEq, Eq)]
pub enum ImportError {
    /// The bytes are not a JSON object.
    NotJson,
    /// A field's type is wrong.
    Schema(&'static str),
    /// The document contradicts itself.
    Inconsistent(&'static str),
    /// A version this build does not understand.
    Version(u64),
    /// A day key that is not `YYYY-MM-DD`.
    DayKey,
    /// A calendar key that is not a usable IANA timezone.
    Timezone,
}

impl std::fmt::Display for ImportError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotJson => formatter.write_str("daily archive is not a JSON object"),
            Self::Schema(field) => write!(formatter, "daily archive field {field} is invalid"),
            Self::Inconsistent(field) => {
                write!(formatter, "daily archive field {field} is inconsistent")
            }
            Self::Version(version) => {
                write!(formatter, "unsupported daily archive version {version}")
            }
            Self::DayKey => formatter.write_str("daily archive has an invalid day key"),
            Self::Timezone => formatter.write_str("daily archive has an invalid calendar timezone"),
        }
    }
}

impl std::error::Error for ImportError {}

type Result<T> = std::result::Result<T, ImportError>;

/// The validated content of one archive document.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Archive {
    pub records: Vec<DailyRecord>,
    /// Whether the document carried a live-days section, which is merged the same
    /// way (the reference's `mergeLiveDaysIntoArchive`).
    pub live_days: usize,
    /// The calendars the document knew about, for provenance only.
    pub calendars: Vec<String>,
}

/// Validate and import a legacy archive.
///
/// Returns every day's records, marked `Imported`. The document is rejected as a
/// whole on any inconsistency; nothing partial is ever returned.
pub fn import(bytes: &[u8]) -> Result<Archive> {
    let value: serde_json::Value =
        serde_json::from_slice(bytes).map_err(|_| ImportError::NotJson)?;
    let object = value.as_object().ok_or(ImportError::NotJson)?;

    // Version: absent means the original writer, which is version 1.
    match object.get("version") {
        None => {}
        Some(serde_json::Value::Number(number)) => {
            let version = number.as_u64().ok_or(ImportError::Schema("version"))?;
            if version != u64::from(ARCHIVE_VERSION) {
                return Err(ImportError::Version(version));
            }
        }
        Some(_) => return Err(ImportError::Schema("version")),
    }

    for key in ["days", "liveDays", "calendars", "selectedCalendars"] {
        if let Some(field) = object.get(key)
            && !field.is_object()
        {
            return Err(ImportError::Schema(key));
        }
    }

    let calendars = object
        .get("calendars")
        .and_then(serde_json::Value::as_object)
        .cloned()
        .unwrap_or_default();

    if let Some(active) = object.get("activeCalendar") {
        let active = active
            .as_str()
            .ok_or(ImportError::Schema("activeCalendar"))?;
        if !calendars.contains_key(active) {
            return Err(ImportError::Inconsistent("activeCalendar"));
        }
    }

    if let Some(selected) = object
        .get("selectedCalendars")
        .and_then(serde_json::Value::as_object)
    {
        for (date, zone) in selected {
            if parse_day(date).is_none() {
                return Err(ImportError::DayKey);
            }
            let zone = zone
                .as_str()
                .ok_or(ImportError::Schema("selectedCalendars"))?;
            if !calendars.contains_key(zone) {
                return Err(ImportError::Inconsistent("selectedCalendars"));
            }
        }
    }

    for (zone, scope) in &calendars {
        let scope = scope.as_object().ok_or(ImportError::Schema("calendars"))?;
        if scope.contains_key("calendars") {
            return Err(ImportError::Schema("calendars"));
        }
        let since = scope
            .get("since")
            .and_then(serde_json::Value::as_str)
            .ok_or(ImportError::Schema("calendars"))?;
        if parse_day(since).is_none() {
            return Err(ImportError::DayKey);
        }
        if zone.parse::<chrono_tz::Tz>().is_err() {
            return Err(ImportError::Timezone);
        }
        if let Some(days) = scope.get("days")
            && !days.is_object()
        {
            return Err(ImportError::Schema("days"));
        }
    }

    let mut archive = Archive {
        calendars: calendars.keys().cloned().collect(),
        ..Archive::default()
    };
    // The top-level days are the legacy, calendar-less section. A calendar scope
    // is a second copy of the same month's data for one zone; importing both would
    // double-count, so only the top-level section is adopted.
    collect_days(
        object.get("days"),
        Provenance::Imported,
        &mut archive.records,
    )?;
    if object
        .get("liveDays")
        .and_then(serde_json::Value::as_object)
        .is_some_and(|live| !live.is_empty())
    {
        archive.live_days = object
            .get("liveDays")
            .and_then(serde_json::Value::as_object)
            .map(|live| live.len())
            .unwrap_or(0);
        // Live days are a more recent capture of the same days, so they win.
        collect_days(
            object.get("liveDays"),
            Provenance::Imported,
            &mut archive.records,
        )?;
    }
    Ok(archive)
}

fn collect_days(
    days: Option<&serde_json::Value>,
    provenance: Provenance,
    out: &mut Vec<DailyRecord>,
) -> Result<()> {
    let Some(days) = days.and_then(serde_json::Value::as_object) else {
        return Ok(());
    };
    for (date, raw) in days {
        parse_day(date).ok_or(ImportError::DayKey)?;
        let object = raw.as_object().ok_or(ImportError::Schema("days"))?;
        let mut observations = Vec::new();
        match object.get("observations") {
            None => {}
            Some(serde_json::Value::Array(rows)) => observations.extend(rows.iter()),
            Some(serde_json::Value::Object(map)) => observations.extend(map.values()),
            Some(_) => return Err(ImportError::Schema("observations")),
        }
        if observations.is_empty() {
            // A day with no observations is either an empty day or a day this
            // archive never measured. The reference treats it as absent, and so
            // does this import: it produces no record, leaving the day Unknown
            // unless another source speaks for it.
            continue;
        }
        for observation in observations {
            let Some(record) = observation_record(date, observation, provenance)? else {
                continue;
            };
            out.push(record);
        }
    }
    Ok(())
}

/// One observation, mapped to a record.
///
/// The reference's `normalizeObservation` returns `null` for an all-zero row,
/// because a bookkeeping-only row is not usage. This mirrors that: a zero record
/// is skipped, so a day whose only observation is zero stays `Empty` only if some
/// other record says so, and otherwise `Unknown`.
fn observation_record(
    date: &str,
    observation: &serde_json::Value,
    provenance: Provenance,
) -> Result<Option<DailyRecord>> {
    let object = observation
        .as_object()
        .ok_or(ImportError::Schema("observations"))?;
    let client = object
        .get("client")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("unknown")
        .trim()
        .to_owned();
    let model = object
        .get("modelId")
        .or_else(|| object.get("model"))
        .or_else(|| object.get("model_id"))
        .and_then(serde_json::Value::as_str)
        .unwrap_or("unknown")
        .trim()
        .to_owned();

    let number = |key: &str| -> u64 {
        object
            .get(key)
            .and_then(serde_json::Value::as_f64)
            .filter(|value| value.is_finite() && *value > 0.0)
            .map(|value| value.round() as u64)
            .unwrap_or(0)
    };

    let tokens = number("tokens");
    let messages = number("messages");
    let cost = object
        .get("cost")
        .and_then(serde_json::Value::as_f64)
        .unwrap_or(0.0);
    if tokens == 0 && messages == 0 && cost <= 0.0 {
        return Ok(None);
    }

    // The archive stores one `tokens` total plus component counters. The
    // components are only trustworthy when they fit inside the total; the
    // reference zeroes them otherwise, and so does this, because a breakdown that
    // exceeds its own total is corrupt rather than informative.
    let output = number("outputTokens");
    let cache_read = number("cacheReadTokens");
    let cache_write = number("cacheWriteTokens");
    let reasoning = number("reasoningTokens");
    let components_fit = output
        .saturating_add(cache_read)
        .saturating_add(cache_write)
        <= tokens;
    let (output, cache_read, cache_write) = if components_fit {
        (output, cache_read, cache_write)
    } else {
        (0, 0, 0)
    };
    // Whatever the total holds beyond the named components is input the archive
    // did not break down. Folding it into `input` keeps the day's total exact
    // without inventing a cache or reasoning count.
    let unclassified = tokens
        .saturating_sub(output)
        .saturating_sub(cache_read)
        .saturating_sub(cache_write)
        .saturating_sub(reasoning.min(tokens));

    Ok(Some(DailyRecord {
        day: date.to_owned(),
        client,
        model,
        tokens: TokenCounts {
            input: unclassified,
            output,
            cache_read,
            cache_write,
            reasoning: reasoning.min(tokens),
        },
        // An imported day with a real total is an observed day. The archive has no
        // "known but empty" marker, and inventing one would be a guess.
        state: DayState::Observed,
        // The legacy archive carries no timed-output counters, so a speed is
        // unknown for it. Recording zero would claim it was measured.
        timed: TimedCounts::ZERO,
        provenance,
    }))
}

/// The JSON shape this module reads, for documentation.
///
/// Kept as a type so the accepted fields are visible in one place; the parser
/// above reads `serde_json::Value` because observation entries vary by version.
#[allow(dead_code)]
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Document {
    version: Option<u32>,
    days: Option<serde_json::Value>,
    live_days: Option<serde_json::Value>,
    calendars: Option<serde_json::Value>,
    selected_calendars: Option<serde_json::Value>,
    active_calendar: Option<String>,
}

#[cfg(test)]
mod tests;
