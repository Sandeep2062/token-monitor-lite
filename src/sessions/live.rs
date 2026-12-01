//! Live activity: which sessions are running right now.
//!
//! Reference: `docs/architecture.md` "Publication and activity" — a *separate*,
//! serial, generation-fenced lane. The separation is the whole design:
//!
//! - It has **its own clock**. Activity must never advance the accounting date or
//!   a session's `last_seen`, which is why [`Activity::observed_at_ms`] is carried
//!   apart from any usage timestamp.
//! - It is **generation-fenced**. A patch made against generation `N` is dropped
//!   once the lane has moved past `N`, so a slow reader cannot publish a stale
//!   picture over a fresh one.
//! - It is **bounded**. A lease expires, and there is no recursive history
//!   watcher; the lane sees only what a provider's own adapter reports.
//! - A **zero-token** session that is live stays local. It is not an archived
//!   observation and it carries no usage, so publishing it into an archive would
//!   invent a session the archive never saw.
//!
//! Adapters report; this module decides. Nothing here opens a file: the Claude
//! and Codex adapters supply [`Report`]s, which keeps the policy testable without
//! a process, a socket or a clock.

use std::collections::BTreeMap;
use std::fmt;

use serde::{Deserialize, Serialize};

/// The most live sessions one lane will hold.
///
/// A cap rather than a guess: a runaway adapter must not grow the map without
/// bound, and a person cannot act on more live sessions than this anyway.
pub const MAX_LIVE_SESSIONS: usize = 256;

/// How long a lease survives without being renewed.
///
/// The reference reconciles periodically; a lease is a liveness claim with a
/// deadline, not a permanent record. Two missed reconciliations expire it.
pub const LEASE_MS: i64 = 30_000;

/// The providers this lane supports.
///
/// Explicitly Claude and Codex only. A provider is added here when its adapter
/// can verify process identity, not merely read a file that looks recent.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum LiveProvider {
    Claude,
    Codex,
}

impl LiveProvider {
    pub fn id(self) -> &'static str {
        match self {
            Self::Claude => "claude",
            Self::Codex => "codex",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "claude" => Some(Self::Claude),
            "codex" => Some(Self::Codex),
            _ => None,
        }
    }
}

/// How confidently a session is known to be running.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Liveness {
    /// The adapter matched a live process or a lease renewal.
    Running,
    /// The adapter saw evidence but could not confirm liveness — a reused PID, a
    /// file that changed without a process. Shown as unverified, never as running.
    Unverified,
}

impl Liveness {
    /// Whether this state may replace an archived status.
    ///
    /// Only `Running` may. An unverified observation is not proof, and letting it
    /// overwrite a known-idle status would make the view flicker on a stale file.
    pub fn can_replace_archive(self) -> bool {
        self == Self::Running
    }
}

/// One adapter report about one session.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Report {
    pub provider: LiveProvider,
    pub session: String,
    pub liveness: Liveness,
    /// The report's own observation time. Never a usage timestamp.
    pub observed_at_ms: i64,
    /// Tokens this session has reported, when the adapter knows. Zero means the
    /// session is live but has produced nothing yet.
    pub tokens: u64,
    /// The transcript path, when the adapter has one, for the detail reader.
    pub transcript: Option<std::path::PathBuf>,
}

/// The published state of one live session.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LiveSession {
    pub provider: LiveProvider,
    pub session: String,
    pub liveness: Liveness,
    /// When the lane last heard about it. Its own clock.
    pub observed_at_ms: i64,
    pub tokens: u64,
    /// Whether this session belongs in an archive.
    ///
    /// False for a zero-token session: it is real activity, but it is not usage,
    /// and archiving it would create a row with nothing to count.
    pub archivable: bool,
}

impl LiveSession {
    pub fn is_running(&self) -> bool {
        self.liveness == Liveness::Running
    }
}

/// Why a patch was rejected.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FenceError {
    /// The patch was built against an older generation than the lane's.
    Stale { patched: u64, current: u64 },
    /// A provider this lane does not support.
    Unsupported,
    /// The lane's capacity was reached.
    Full,
}

impl fmt::Display for FenceError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Stale { patched, current } => {
                write!(formatter, "stale activity patch ({patched} < {current})")
            }
            Self::Unsupported => formatter.write_str("unsupported live activity provider"),
            Self::Full => formatter.write_str("live activity capacity reached"),
        }
    }
}

/// The live activity lane.
///
/// Serial by construction: it has no interior mutability and takes `&mut self`, so
/// two readers cannot patch it concurrently. That is the whole concurrency story,
/// and it is why the reference calls this lane serial rather than merely
/// sequential.
#[derive(Debug)]
pub struct Activity {
    generation: u64,
    sessions: BTreeMap<(LiveProvider, String), LiveSession>,
}

impl Default for Activity {
    fn default() -> Self {
        Self::new()
    }
}

impl Activity {
    pub fn new() -> Self {
        Self {
            generation: 1,
            sessions: BTreeMap::new(),
        }
    }

    pub fn generation(&self) -> u64 {
        self.generation
    }

    /// Apply a batch of reports at `now_ms`.
    ///
    /// Returns the number of sessions that changed. Every accepted report advances
    /// the generation, so a reader that patched against the old value is fenced.
    pub fn apply(
        &mut self,
        reports: &[Report],
        now_ms: i64,
    ) -> std::result::Result<usize, FenceError> {
        for report in reports {
            if report.session.trim().is_empty() {
                continue;
            }
            let key = (report.provider, report.session.clone());
            let is_new = !self.sessions.contains_key(&key);
            if is_new && self.sessions.len() >= MAX_LIVE_SESSIONS {
                return Err(FenceError::Full);
            }
            // A report stamped in the future is a clock error, not a newer fact.
            // Keeping the older observation is safer than trusting it.
            if let Some(existing) = self.sessions.get(&key)
                && report.observed_at_ms < existing.observed_at_ms
            {
                continue;
            }
            self.sessions.insert(
                key,
                LiveSession {
                    provider: report.provider,
                    session: report.session.clone(),
                    liveness: report.liveness,
                    observed_at_ms: report.observed_at_ms,
                    tokens: report.tokens,
                    // A zero-token session is live activity without usage. It is
                    // deliberately not archivable: an archive of counts cannot
                    // hold a row that counts nothing.
                    archivable: report.tokens > 0,
                },
            );
        }
        self.generation = self.generation.saturating_add(1);
        self.expire(now_ms);
        Ok(self.sessions.len())
    }

    /// Apply a patch built against `patched` generation.
    ///
    /// This is the fence: a patch from a reader that has fallen behind is refused
    /// outright rather than merged, because merging would resurrect a session the
    /// newer snapshot already removed.
    pub fn apply_fenced(
        &mut self,
        patched: u64,
        reports: &[Report],
        now_ms: i64,
    ) -> std::result::Result<usize, FenceError> {
        if patched < self.generation {
            return Err(FenceError::Stale {
                patched,
                current: self.generation,
            });
        }
        self.apply(reports, now_ms)
    }

    /// Drop leases that have not been renewed.
    fn expire(&mut self, now_ms: i64) {
        let deadline = now_ms.saturating_sub(LEASE_MS);
        self.sessions
            .retain(|_, session| session.observed_at_ms >= deadline);
    }

    /// Mark a session's transcript as read, which renews its lease.
    ///
    /// Used by the transcript fallback: when no adapter can verify a process, a
    /// transcript that is still growing is evidence, but only `Unverified`
    /// evidence.
    pub fn observe_transcript(
        &mut self,
        provider: LiveProvider,
        session: &str,
        observed_at_ms: i64,
        tokens: u64,
    ) -> Liveness {
        let key = (provider, session.to_owned());
        let liveness = Liveness::Unverified;
        if let Some(existing) = self.sessions.get(&key)
            && existing.liveness == Liveness::Running
        {
            // A verified process outranks a transcript fallback; do not downgrade.
            return existing.liveness;
        }
        self.sessions.insert(
            key,
            LiveSession {
                provider,
                session: session.to_owned(),
                liveness,
                observed_at_ms,
                tokens,
                archivable: tokens > 0,
            },
        );
        self.generation = self.generation.saturating_add(1);
        liveness
    }

    /// Whether a session may replace an archived status.
    pub fn may_replace_archive(&self, provider: LiveProvider, session: &str) -> bool {
        self.sessions
            .get(&(provider, session.to_owned()))
            .is_some_and(|live| live.liveness.can_replace_archive())
    }

    /// The live sessions, newest observation first.
    ///
    /// A projection, not the store: a caller gets owned rows and cannot mutate the
    /// lane through them.
    pub fn rows(&self) -> Vec<LiveSession> {
        let mut rows = self.sessions.values().cloned().collect::<Vec<_>>();
        rows.sort_by(|left, right| {
            right
                .observed_at_ms
                .cmp(&left.observed_at_ms)
                .then_with(|| left.session.cmp(&right.session))
        });
        rows
    }

    /// The sessions that belong in an archive.
    ///
    /// A zero-token session is excluded here rather than filtered by each caller,
    /// so there is exactly one place that can get the rule wrong.
    pub fn archivable(&self) -> Vec<&LiveSession> {
        self.sessions
            .values()
            .filter(|session| session.archivable)
            .collect()
    }

    pub fn len(&self) -> usize {
        self.sessions.len()
    }

    pub fn is_empty(&self) -> bool {
        self.sessions.is_empty()
    }
}

#[cfg(test)]
mod tests;
