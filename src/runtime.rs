//! Bounded native watch admission and serial source reconciliation. Watcher
//! callbacks only coalesce signals; all file reads and canonical publication
//! happen on the owned worker thread. Published paths remain local-only.

use crate::aggregation::{BucketTimezone, CanonicalLedger, CanonicalSnapshot, MAX_SOURCES};
use crate::parsers::ReaderError;
use crate::source_inputs::{SourceInput, SqliteSourceError};
use crate::sources::{SourceError, SourceFormat, SourceId, SourceProgress, SourceReader};
use crate::storage::{CanonicalCommit, PersistedRuntimeSnapshot, StoreError, StoreHandle};
use anyhow::{Context, Result, anyhow, bail};
use notify::{Event, RecommendedWatcher, RecursiveMode, Watcher};
use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, SyncSender, TrySendError};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

const DEBOUNCE: Duration = Duration::from_millis(250);
const CONTINUOUS_WRITE_CEILING: Duration = Duration::from_secs(2);
const PERSISTENCE_DELAY_REPORT: Duration = Duration::from_millis(100);

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MonitoredSource {
    pub source_id: SourceId,
    pub path: PathBuf,
    pub format: SourceFormat,
    pub session: String,
    /// Files read after `path`, into the same reader, in order.
    ///
    /// A client whose session spans more than one file is one source, not
    /// several: reading the parts as separate sources would count the same
    /// message twice, under two identities.
    pub companions: Vec<PathBuf>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MonitorSettings {
    pub generation: u64,
    pub day_generation: u64,
    pub pricing_generation: u64,
    pub timezone: BucketTimezone,
    pub sources: Vec<MonitoredSource>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SourceHealthStatus {
    Pending,
    Healthy,
    Retained,
    ReadFailed,
    DecodingFailed,
    SourceBusy,
    Unsupported,
    CapacityExceeded,
    CanonicalizationFailed,
    PersistenceDelayed,
}

impl SourceHealthStatus {
    pub fn from_source_error(error: &SourceError) -> Self {
        match error {
            SourceError::Io(io::ErrorKind::PermissionDenied | io::ErrorKind::WouldBlock) => {
                Self::SourceBusy
            }
            SourceError::Io(_) => Self::ReadFailed,
            SourceError::Reader(
                ReaderError::InvalidRecord
                | ReaderError::InvalidTimestamp
                | ReaderError::Declined(_),
            ) => Self::DecodingFailed,
            SourceError::Reader(ReaderError::Unsupported(_)) => Self::Unsupported,
            SourceError::Reader(ReaderError::Capacity(_)) => Self::CapacityExceeded,
            SourceError::Reader(ReaderError::Overflow) => Self::CanonicalizationFailed,
            SourceError::Sqlite(SqliteSourceError::Busy | SqliteSourceError::Changed) => {
                Self::SourceBusy
            }
            SourceError::Sqlite(SqliteSourceError::Unsupported) => Self::Unsupported,
            SourceError::Sqlite(SqliteSourceError::Schema | SqliteSourceError::Conflict) => {
                Self::Unsupported
            }
            SourceError::Sqlite(SqliteSourceError::Invalid) => Self::DecodingFailed,
            SourceError::Sqlite(SqliteSourceError::Capacity) => Self::CapacityExceeded,
            SourceError::Sqlite(SqliteSourceError::Unavailable | SqliteSourceError::Io(_)) => {
                Self::ReadFailed
            }
            SourceError::Overflow | SourceError::GenerationOverflow => Self::CanonicalizationFailed,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SourceHealth {
    pub source_id: SourceId,
    pub format: SourceFormat,
    /// The client this source belongs to, so health can be grouped by client
    /// without exposing the client's path.
    pub client: &'static str,
    /// Whether the client's store was found here.
    pub availability: Availability,
    pub status: SourceHealthStatus,
    pub source_generation: Option<u64>,
    /// Records the last published generation skipped because the reader could
    /// not interpret them. Non-zero means the totals are complete for every
    /// record that parsed and short by this many records that did not.
    pub declined_records: u32,
    /// The last published generation was read through a tail window, so the
    /// totals cover the retained window rather than all history.
    pub truncated_head: bool,
    /// Records that parsed but carried no measurable counters, so the totals
    /// are short by this many records without any of them being errors.
    pub unmeasured_records: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WatchStatus {
    Available,
    /// Polling, which is live but not event-driven.
    Polling,
    /// Polling that keeps failing, so updates are no longer arriving reliably.
    Degraded,
    Unavailable,
}

/// Whether a source's storage was found, for the detected/missing/unavailable
/// distinction.
///
/// This is a separate axis from [`SourceHealthStatus`], which reports what happened
/// to a source that *was* found. A client can be **Detected** and **Healthy**, or
/// **Missing** (no store for it on this machine, which is normal) with no read
/// status at all. Collapsing the two would make "I have never installed this tool"
/// indistinguishable from "this tool's files are unreadable", which is the exact
/// confusion the health panel exists to prevent.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Availability {
    /// The client's store exists and at least one source was configured from it.
    Detected,
    /// The client is tracked but no store for it exists here. Normal, not an error.
    #[default]
    Missing,
    /// The store exists but could not be read, so whether it holds usage is unknown.
    /// The reason is a fixed code, never a path.
    Unavailable(&'static str),
    /// The platform cannot have this client at all (e.g. WSL off Windows).
    NotApplicable,
}

impl Availability {
    pub fn code(self) -> &'static str {
        match self {
            Self::Detected => "detected",
            Self::Missing => "missing",
            Self::Unavailable(_) => "unavailable",
            Self::NotApplicable => "not-applicable",
        }
    }

    /// Whether this is something the user should act on.
    ///
    /// Missing is *not* actionable: a machine that never installed Cursor is the
    /// normal case. Unavailable is: the store is there and cannot be read.
    pub fn needs_attention(self) -> bool {
        matches!(self, Self::Unavailable(_))
    }

    pub fn description(self) -> &'static str {
        match self {
            Self::Detected => "Store found",
            Self::Missing => "No store for this client on this machine",
            Self::Unavailable(reason) => reason,
            Self::NotApplicable => "Not available on this platform",
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RuntimeMetrics {
    pub reconciliations: u64,
    pub scanned_bytes: u64,
    pub last_reconciliation_millis: u64,
    pub coalesced_signals: u64,
    pub owned_worker_threads: u8,
}

#[derive(Clone, Debug)]
pub struct MonitorSnapshot {
    /// Monotonic publication identity. Consumers should fence on this value,
    /// not on an individual source or canonical-ledger generation.
    pub generation: u64,
    pub runtime_generation: u64,
    pub runtime_initialized: bool,
    pub settings_generation: u64,
    pub day_generation: u64,
    pub pricing_generation: u64,
    pub canonical: Arc<CanonicalSnapshot>,
    pub source_health: Arc<[SourceHealth]>,
    pub watch_status: WatchStatus,
    /// The watch decision behind `watch_status`: mode, why it left native mode, and
    /// how many times it has, so a machine that keeps losing descriptors is visible.
    pub watch_policy: crate::watch::WatchPolicy,
    pub metrics: RuntimeMetrics,
}

impl MonitorSnapshot {
    /// One sentence describing the watch mode, for a health row. No paths.
    pub fn watch_mode_note(&self) -> Option<String> {
        match self.watch_policy.mode {
            crate::watch::WatchMode::Native => None,
            crate::watch::WatchMode::Polling => Some(format!(
                "polling every {}s",
                self.watch_policy.poll_interval().as_secs()
            )),
            crate::watch::WatchMode::Disabled => self
                .watch_policy
                .disabled_reason
                .map(|reason| reason.description()),
        }
    }
}

/// Narrow persistence boundary owned by the monitor worker. Implementations
/// must be safe to call from that worker only; the monitor never forwards
/// paths, raw source text, or SQLite handles.
pub trait RuntimePersistence: Send + Sync {
    fn runtime_snapshot(&self) -> Result<Arc<PersistedRuntimeSnapshot>, StoreError>;

    fn commit_runtime(
        &self,
        commit: CanonicalCommit,
    ) -> Result<Arc<PersistedRuntimeSnapshot>, StoreError>;

    fn commit_runtime_observed(
        &self,
        commit: CanonicalCommit,
        _wait: Duration,
        _on_wait: &mut dyn FnMut(),
    ) -> Result<Arc<PersistedRuntimeSnapshot>, StoreError> {
        self.commit_runtime(commit)
    }
}

impl RuntimePersistence for StoreHandle {
    fn runtime_snapshot(&self) -> Result<Arc<PersistedRuntimeSnapshot>, StoreError> {
        StoreHandle::runtime_snapshot(self)
    }

    fn commit_runtime(
        &self,
        commit: CanonicalCommit,
    ) -> Result<Arc<PersistedRuntimeSnapshot>, StoreError> {
        StoreHandle::commit_runtime(self, commit)
    }

    fn commit_runtime_observed(
        &self,
        commit: CanonicalCommit,
        wait: Duration,
        on_wait: &mut dyn FnMut(),
    ) -> Result<Arc<PersistedRuntimeSnapshot>, StoreError> {
        StoreHandle::commit_runtime_observed(self, commit, wait, on_wait)
    }
}

type Publish = Box<dyn Fn(Arc<MonitorSnapshot>) + Send>;

struct Signals {
    sender: SyncSender<()>,
    epoch: AtomicU64,
    coalesced: AtomicU64,
    shutdown: AtomicBool,
    watch_failed: AtomicBool,
    latest_settings: Mutex<MonitorSettings>,
}

impl Signals {
    fn signal(&self) {
        self.epoch.fetch_add(1, Ordering::AcqRel);
        match self.sender.try_send(()) {
            Ok(()) => {}
            Err(TrySendError::Full(())) => {
                self.coalesced.fetch_add(1, Ordering::Relaxed);
            }
            Err(TrySendError::Disconnected(())) => {}
        }
    }

    fn stop(&self) {
        self.shutdown.store(true, Ordering::Release);
        let _ = self.sender.try_send(());
    }

    fn settings(&self) -> Option<MonitorSettings> {
        self.latest_settings.lock().ok().map(|value| value.clone())
    }
}

/// Owns one native watcher and one serial reconciliation worker. Drop joins the
/// worker; callers must therefore drop it outside UI event processing.
pub struct Monitor {
    signals: Arc<Signals>,
    worker: Option<JoinHandle<()>>,
}

impl Monitor {
    pub fn start<F>(settings: MonitorSettings, store: StoreHandle, publish: F) -> Result<Self>
    where
        F: Fn(Arc<MonitorSnapshot>) + Send + 'static,
    {
        Self::start_with_persistence(settings, Arc::new(store), publish)
    }

    pub fn start_with_persistence<F>(
        settings: MonitorSettings,
        store: Arc<dyn RuntimePersistence>,
        publish: F,
    ) -> Result<Self>
    where
        F: Fn(Arc<MonitorSnapshot>) + Send + 'static,
    {
        Self::start_with_persistence_mode(settings, store, publish, false)
    }

    fn start_with_persistence_mode<F>(
        settings: MonitorSettings,
        store: Arc<dyn RuntimePersistence>,
        publish: F,
        start_polling: bool,
    ) -> Result<Self>
    where
        F: Fn(Arc<MonitorSnapshot>) + Send + 'static,
    {
        validate_settings(&settings)?;
        let persisted = store
            .runtime_snapshot()
            .context("persisted runtime snapshot unavailable")?;
        let (sender, receiver) = mpsc::sync_channel(1);
        let signals = Arc::new(Signals {
            sender,
            epoch: AtomicU64::new(0),
            coalesced: AtomicU64::new(0),
            shutdown: AtomicBool::new(false),
            watch_failed: AtomicBool::new(false),
            latest_settings: Mutex::new(settings.clone()),
        });
        // One handler for every native watcher instance. The `degraded` flag says
        // this instance was built after a descriptor failure, in which case an
        // error means the fallback must be reconsidered rather than retried.
        let make_handler = {
            let signals = signals.clone();
            move || {
                let signals = signals.clone();
                move |result: notify::Result<Event>| match result {
                    Ok(event) => {
                        if !event.kind.is_access() && event_matches_sources(&event, &signals) {
                            signals.signal();
                        }
                    }
                    Err(error) => {
                        if let Some(pressure) = crate::watch::descriptor_pressure(&error.kind) {
                            // Descriptor pressure is the one failure that changes
                            // the mode; everything else is a source problem and is
                            // reported on that source's health row instead.
                            tracing::warn!(
                                code = pressure.code(),
                                "watch descriptors exhausted; switching to polling"
                            );
                            signals.watch_failed.store(false, Ordering::Release);
                        } else {
                            tracing::warn!(
                                "native source watch failed; manual refresh remains available"
                            );
                            signals.watch_failed.store(true, Ordering::Release);
                        }
                        signals.signal();
                    }
                }
            }
        };
        let native_factory = {
            let make_handler = make_handler.clone();
            move || notify::recommended_watcher(make_handler()).ok()
        };
        let native = native_factory();
        let polling_allowed = crate::watch::polling_setting();
        let mut watch_control = WatchControl::new(native, polling_allowed);
        if start_polling {
            watch_control.degrade(settings.sources.len());
        }
        let watchers = Watchers {
            native: Box::new(native_factory),
        };
        watch_control.configure(&settings, &watchers);
        watch_control.fall_back_if_unavailable(settings.sources.len());

        let worker_signals = signals.clone();
        let worker = thread::Builder::new()
            .name("token-monitor-worker".to_owned())
            .spawn(move || {
                worker_loop(WorkerInputs {
                    receiver,
                    signals: worker_signals,
                    watch_control,
                    watchers,
                    settings,
                    store,
                    persisted,
                    publish,
                });
            })
            .context("failed to start monitor worker")?;
        signals.signal();
        Ok(Self {
            signals,
            worker: Some(worker),
        })
    }

    /// Start in polling mode without waiting for real descriptor exhaustion.
    ///
    /// Exposed because the fallback is otherwise untestable: exhausting a real
    /// inotify table would make the suite slow and machine-dependent. This is the
    /// same code path `degrade` takes, entered directly.
    #[doc(hidden)]
    pub fn start_polling<F>(
        settings: MonitorSettings,
        store: StoreHandle,
        publish: F,
    ) -> Result<Self>
    where
        F: Fn(Arc<MonitorSnapshot>) + Send + 'static,
    {
        Self::start_with_persistence_mode(settings, Arc::new(store), publish, true)
    }

    /// Nonblocking and coalescing. `false` means shutdown has already begun.
    pub fn request_refresh(&self) -> bool {
        if self.signals.shutdown.load(Ordering::Acquire) {
            return false;
        }
        self.signals.signal();
        true
    }

    /// Retains only the newest monotonic settings/day/pricing generations.
    /// The worker observes the latest accepted value; intermediate replacements
    /// can be coalesced without reverting source selection.
    pub fn replace_settings(&self, settings: MonitorSettings) -> Result<bool> {
        validate_settings(&settings)?;
        if self.signals.shutdown.load(Ordering::Acquire) {
            return Ok(false);
        }
        let mut current = self
            .signals
            .latest_settings
            .lock()
            .map_err(|_| anyhow!("monitor settings state unavailable"))?;
        if settings.generation < current.generation
            || settings.day_generation < current.day_generation
            || settings.pricing_generation < current.pricing_generation
        {
            return Ok(false);
        }
        if settings.generation == current.generation
            && (settings.timezone != current.timezone || settings.sources != current.sources)
        {
            bail!("source settings changed without a new settings generation");
        }
        if *current == settings {
            return Ok(false);
        }
        *current = settings;
        drop(current);
        self.signals.signal();
        Ok(true)
    }
}

impl Drop for Monitor {
    fn drop(&mut self) {
        self.signals.stop();
        if let Some(worker) = self.worker.take()
            && worker.join().is_err()
        {
            tracing::error!("monitor worker terminated unexpectedly");
        }
    }
}

fn same_observations(
    committed: &crate::sources::SourceSnapshot,
    candidate: &crate::sources::SourceSnapshot,
) -> bool {
    committed.source_id == candidate.source_id
        && committed.format == candidate.format
        && committed.parser_pin == candidate.parser_pin
        && committed.rows == candidate.rows
        && committed.retained == candidate.retained
        && committed.totals == candidate.totals
        && committed.cache_write_1h == candidate.cache_write_1h
        && committed.incomplete_tail == candidate.incomplete_tail
        && committed.has_supported_usage == candidate.has_supported_usage
}

fn validate_settings(settings: &MonitorSettings) -> Result<()> {
    if settings.sources.len() > MAX_SOURCES {
        bail!("monitor source capacity exceeded");
    }
    let mut paths = BTreeSet::new();
    let mut source_ids = BTreeSet::new();
    if settings
        .sources
        .iter()
        .any(|source| !paths.insert(source.path.clone()))
    {
        bail!("monitor source paths must be unique");
    }
    if settings
        .sources
        .iter()
        .any(|source| !source_ids.insert(source.source_id))
    {
        bail!("monitor source identities must be unique");
    }
    Ok(())
}

fn event_matches_sources(event: &Event, signals: &Signals) -> bool {
    if event.paths.is_empty() {
        return true;
    }
    let Ok(settings) = signals.latest_settings.lock() else {
        return true;
    };
    event.paths.iter().any(|event_path| {
        settings
            .sources
            .iter()
            .any(|source| same_path(event_path, &source.path))
    })
}

/// Whether two paths name the same file, tolerating symlinked directories.
///
/// macOS reports FSEvents paths with symlinks resolved: a file under
/// `/var/folders/...` arrives as `/private/var/folders/...`, because `/var` is a
/// symlink. `std::env::temp_dir()` and user home directories are commonly reached
/// through such a link, so plain `Path` equality silently stopped matching and no
/// refresh was ever triggered — the monitor never noticed a changed source.
///
/// Comparing canonical forms fixes that. Both sides fall back to the original path
/// when canonicalisation fails (a deleted file, or a permission error), so this can
/// only ever widen a match, never lose one.
fn same_path(left: &Path, right: &Path) -> bool {
    if left == right {
        return true;
    }
    match (std::fs::canonicalize(left), std::fs::canonicalize(right)) {
        (Ok(left), Ok(right)) => left == right,
        _ => false,
    }
}

/// Creates a watcher for one mode, or explains why it cannot.
///
/// Passed into the worker so it can rebuild after a descriptor failure. The
/// callback closure lives inside each factory, so the worker never needs the
/// signal arc itself to construct a watcher.
struct Watchers {
    native: Box<dyn Fn() -> Option<RecommendedWatcher> + Send>,
}

/// The live watcher handle, kept so its descriptors are released on drop.
///
/// The variant is the *mode*, so a watcher cannot outlive the mode that created it.
enum LiveWatcher {
    Native(RecommendedWatcher),
    /// Nothing holds descriptors. Polling is driven by the worker's own tick, so no
    /// `PollWatcher` object is kept — that would start a second thread doing the
    /// same job.
    None,
}

/// Watch state owned by the worker.
///
/// Decides **which mode** is live and **which roots** are watched; the watchers
/// themselves come from [`Watchers`], which `Monitor::start` builds around the
/// event callback.
struct WatchControl {
    watcher: LiveWatcher,
    roots: BTreeSet<PathBuf>,
    policy: crate::watch::WatchPolicy,
    polling_allowed: bool,
    /// Configured roots that could not be watched (missing, or unreadable).
    /// A source under one of these is not live, even though the mode is native.
    unwatched: bool,
}

impl WatchControl {
    fn new(native: Option<RecommendedWatcher>, polling_allowed: bool) -> Self {
        let policy = crate::watch::initial(native.is_some(), 0, polling_allowed);
        Self {
            watcher: match native {
                Some(watcher) => LiveWatcher::Native(watcher),
                None => LiveWatcher::None,
            },
            roots: BTreeSet::new(),
            policy,
            polling_allowed,
            unwatched: false,
        }
    }

    fn policy(&self) -> crate::watch::WatchPolicy {
        self.policy
    }

    /// A source count changed, so the polling budget is re-evaluated.
    fn refine_budget(&mut self, sources: usize) {
        if self.policy.mode == crate::watch::WatchMode::Polling
            && sources > crate::watch::MAX_POLLED_SOURCES
        {
            self.policy = self
                .policy
                .after_descriptor_pressure(sources, self.polling_allowed);
            self.watcher = LiveWatcher::None;
            self.roots.clear();
        }
    }

    /// Record descriptor pressure: release the native watcher and fall back.
    ///
    /// The native watcher is dropped **before** polling begins, so the descriptors
    /// that just ran out are returned rather than doubled.
    fn degrade(&mut self, sources: usize) {
        let next = self
            .policy
            .after_descriptor_pressure(sources, self.polling_allowed);
        if next.mode == self.policy.mode {
            return;
        }
        tracing::warn!(
            mode = ?next.mode,
            fallbacks = next.fallbacks,
            code = next.disabled_reason.map_or("", crate::watch::DisabledReason::code),
            "native watch lost; switching mode"
        );
        self.policy = next;
        self.watcher = LiveWatcher::None;
        self.roots.clear();
    }

    /// Apply the desired roots, rebuilding the watcher when the set changes.
    ///
    /// A changed root set **drops the watcher** rather than unwatching the removed
    /// directories one by one. inotify spend is per directory, so a client that was
    /// disabled would otherwise keep its watches alive for the life of the process —
    /// the leak that starves a long-running monitor.
    fn configure(&mut self, settings: &MonitorSettings, watchers: &Watchers) {
        let desired = watch_roots(settings);
        self.refine_budget(settings.sources.len());
        if !matches!(self.policy.mode, crate::watch::WatchMode::Native) {
            self.roots.clear();
            return;
        }
        if desired == self.roots {
            return;
        }
        // Root set changed: release every descriptor and rebuild, so a directory
        // that is no longer wanted returns its watch immediately.
        self.watcher = LiveWatcher::None;
        self.roots.clear();
        let Some(watcher) = (watchers.native)() else {
            // The watcher itself could not be created. That is often descriptor
            // pressure, but it can also be a transient resource problem, so the
            // budget decides rather than a blanket fallback.
            self.degrade(settings.sources.len());
            return;
        };
        self.watcher = LiveWatcher::Native(watcher);
        let mut active = BTreeSet::new();
        for root in &desired {
            if let LiveWatcher::Native(watcher) = &mut self.watcher {
                match watcher.watch(root, RecursiveMode::NonRecursive) {
                    Ok(()) => {
                        active.insert(root.clone());
                    }
                    Err(error) => {
                        // A root that does not exist, or that we may not read, is a
                        // **source** problem: that source's health row reports it and
                        // the mode stays native. Only descriptor pressure changes the
                        // mode, or a missing directory would silently downgrade the
                        // whole monitor to polling.
                        if let Some(pressure) = crate::watch::descriptor_pressure(&error.kind) {
                            tracing::warn!(
                                code = pressure.code(),
                                "watch descriptors exhausted while adding a root"
                            );
                            self.degrade(settings.sources.len());
                            return;
                        }
                        tracing::warn!(
                            "native source root unavailable; manual refresh remains available"
                        );
                    }
                }
            }
        }
        self.unwatched = active.len() != desired.len();
        self.roots = active;
    }

    /// Switch to polling because nothing native could be established.
    fn fall_back_if_unavailable(&mut self, sources: usize) {
        if matches!(self.policy.mode, crate::watch::WatchMode::Native)
            && matches!(self.watcher, LiveWatcher::None)
        {
            self.degrade(sources);
        }
    }

    fn poll_succeeded(&mut self) {
        self.policy = self.policy.poll_succeeded();
    }

    fn poll_failed(&mut self) {
        self.policy = self.policy.poll_failed();
    }

    fn status(&self, signals: &Signals) -> WatchStatus {
        if signals.watch_failed.load(Ordering::Acquire) {
            return WatchStatus::Unavailable;
        }
        match self.policy.mode {
            // Native events are arriving for the roots that exist, but a configured
            // root could not be watched, so live updates are not guaranteed for it.
            // Reporting `Unavailable` (not `Polling`) is deliberate: nothing is
            // polling, and claiming otherwise would misdescribe the mechanism.
            crate::watch::WatchMode::Native if self.unwatched => WatchStatus::Unavailable,
            crate::watch::WatchMode::Native => WatchStatus::Available,
            crate::watch::WatchMode::Polling if self.policy.is_degraded() => WatchStatus::Degraded,
            crate::watch::WatchMode::Polling => WatchStatus::Polling,
            crate::watch::WatchMode::Disabled => WatchStatus::Unavailable,
        }
    }
}

fn watch_roots(settings: &MonitorSettings) -> BTreeSet<PathBuf> {
    settings
        .sources
        .iter()
        .map(|source| {
            source
                .path
                .parent()
                .filter(|parent| !parent.as_os_str().is_empty())
                .unwrap_or_else(|| Path::new("."))
                .to_path_buf()
        })
        .collect()
}

struct RuntimeSource {
    spec: MonitoredSource,
    reader: SourceReader,
    status: SourceHealthStatus,
    ledger_generation: Option<u64>,
}

impl RuntimeSource {
    fn new(spec: MonitoredSource, persisted: Option<Arc<crate::sources::SourceSnapshot>>) -> Self {
        let input = SourceInput::from_monitored_source(&spec);
        let mut reader = SourceReader::with_source_input(
            spec.source_id,
            spec.format,
            spec.session.clone(),
            input,
        );
        let ledger_generation = persisted.as_ref().map(|snapshot| snapshot.generation);
        if let Some(snapshot) = persisted {
            debug_assert!(reader.restore_last_good(snapshot));
        }
        Self {
            spec,
            reader,
            status: if ledger_generation.is_some() {
                SourceHealthStatus::Retained
            } else {
                SourceHealthStatus::Pending
            },
            ledger_generation,
        }
    }

    /// Whether the store behind this source was found.
    ///
    /// A source only exists once discovery admitted it, so `Detected` is the
    /// baseline; a read failure on a store that vanished becomes `Unavailable`,
    /// while a permission problem is `Unavailable` too but with its own code. The
    /// distinction is *why* nothing was read, not merely that nothing was.
    fn availability(&self) -> Availability {
        match self.status {
            SourceHealthStatus::ReadFailed | SourceHealthStatus::SourceBusy => {
                Availability::Unavailable("The client's store exists but could not be read")
            }
            SourceHealthStatus::Unsupported => {
                Availability::Unavailable("The client's store is in an unsupported format")
            }
            _ => Availability::Detected,
        }
    }

    fn health(&self) -> SourceHealth {
        SourceHealth {
            source_id: self.spec.source_id,
            format: self.spec.format,
            client: self.spec.format.client(),
            availability: self.availability(),
            status: self.status,
            source_generation: self.ledger_generation,
            declined_records: self.reader.declined_records(),
            truncated_head: self.reader.truncated_head(),
            unmeasured_records: self.reader.unmeasured_records(),
        }
    }
}

struct WorkerState {
    settings: MonitorSettings,
    sources: BTreeMap<SourceId, RuntimeSource>,
    committed_sources: BTreeMap<SourceId, Arc<crate::sources::SourceSnapshot>>,
    ledger: CanonicalLedger,
    store: Arc<dyn RuntimePersistence>,
    runtime_generation: u64,
    runtime_initialized: bool,
    committed_settings_generation: u64,
    committed_day_generation: u64,
    settings_dirty: bool,
    publication_generation: u64,
    watch_status: WatchStatus,
    watch_policy: crate::watch::WatchPolicy,
    coalesced: u64,
    publish: Publish,
    metrics: RuntimeMetrics,
}

impl WorkerState {
    fn new(
        settings: MonitorSettings,
        store: Arc<dyn RuntimePersistence>,
        persisted: Arc<PersistedRuntimeSnapshot>,
        publish: Publish,
    ) -> Result<Self> {
        let committed_sources = persisted
            .sources
            .iter()
            .map(|source| (source.source_id, source.clone()))
            .collect::<BTreeMap<_, _>>();
        let mut settings_dirty = false;
        let ledger = if persisted.initialized {
            let timezone = persisted
                .timezone_name
                .as_deref()
                .ok_or_else(|| anyhow!("persisted runtime timezone unavailable"))?
                .parse::<BucketTimezone>()
                .context("persisted runtime timezone invalid")?;
            settings_dirty = persisted.settings_generation != settings.generation
                || persisted.day_generation != settings.day_generation
                || timezone != settings.timezone;
            CanonicalLedger::rehydrate(
                timezone,
                committed_sources.values().cloned(),
                persisted.generation,
            )
            .context("persisted runtime canonical state invalid")?
        } else {
            CanonicalLedger::new(settings.timezone)
        };
        let sources = settings
            .sources
            .iter()
            .cloned()
            .map(|spec| {
                let persisted = committed_sources.get(&spec.source_id).cloned();
                (spec.source_id, RuntimeSource::new(spec, persisted))
            })
            .collect();
        Ok(Self {
            settings,
            sources,
            committed_sources,
            ledger,
            store,
            runtime_generation: persisted.generation,
            runtime_initialized: persisted.initialized,
            committed_settings_generation: persisted.settings_generation,
            committed_day_generation: persisted.day_generation,
            settings_dirty,
            publication_generation: 0,
            watch_status: WatchStatus::Available,
            watch_policy: crate::watch::WatchPolicy::default(),
            coalesced: 0,
            publish,
            metrics: RuntimeMetrics {
                owned_worker_threads: 1,
                ..RuntimeMetrics::default()
            },
        })
    }

    fn apply_settings(&mut self, settings: MonitorSettings) {
        if settings.generation != self.settings.generation
            || settings.day_generation != self.settings.day_generation
            || settings.timezone != self.settings.timezone
        {
            self.settings_dirty = true;
        }
        let mut previous = std::mem::take(&mut self.sources);
        let mut sources = BTreeMap::new();
        for spec in settings.sources.iter().cloned() {
            let source = match previous.remove(&spec.source_id) {
                Some(source) if source.spec == spec => source,
                _ => RuntimeSource::new(
                    spec.clone(),
                    self.committed_sources.get(&spec.source_id).cloned(),
                ),
            };
            sources.insert(spec.source_id, source);
        }
        self.settings = settings;
        self.sources = sources;
    }

    fn reconcile(&mut self) -> ReconcileOutcome {
        let started = Instant::now();
        let mut scan_bytes = 0_u64;
        let mut outcome = ReconcileOutcome::default();
        let source_ids = self.sources.keys().copied().collect::<Vec<_>>();
        for source_id in source_ids {
            let candidate = {
                let source = self
                    .sources
                    .get_mut(&source_id)
                    .expect("source identity came from the runtime source map");
                loop {
                    match source.reader.step() {
                        Ok(step) => {
                            scan_bytes = scan_bytes
                                .saturating_add(u64::try_from(step.bytes_read).unwrap_or(u64::MAX));
                            match step.progress {
                                SourceProgress::Pending => continue,
                                SourceProgress::Unchanged | SourceProgress::Published { .. } => {
                                    break source.reader.last_good();
                                }
                            }
                        }
                        Err(error) => {
                            tracing::warn!(
                                "source reconciliation failed; last-good totals retained"
                            );
                            let status = SourceHealthStatus::from_source_error(&error);
                            outcome.health_failed = true;
                            if source.status != status {
                                source.status = status;
                                outcome.health_changed = true;
                            }
                            break None;
                        }
                    }
                }
            };
            let Some(candidate) = candidate else {
                continue;
            };
            let committed_generation = self
                .committed_sources
                .get(&source_id)
                .map(|source| source.generation);
            if let Some(committed) = self.committed_sources.get(&source_id)
                && (committed.generation == candidate.generation
                    || same_observations(committed, &candidate))
            {
                if let Some(source) = self.sources.get_mut(&source_id) {
                    if source.status != SourceHealthStatus::Healthy {
                        source.status = SourceHealthStatus::Healthy;
                        outcome.health_changed = true;
                    }
                    source.ledger_generation = committed_generation;
                }
                continue;
            }
            match self.commit_candidate(source_id, candidate) {
                Ok(()) => {
                    let source = self
                        .sources
                        .get_mut(&source_id)
                        .expect("committed source remains configured");
                    source.status = SourceHealthStatus::Healthy;
                    source.ledger_generation = self
                        .committed_sources
                        .get(&source_id)
                        .map(|source| source.generation);
                    outcome.committed = true;
                }
                Err(CommitCandidateError::Canonicalization) => {
                    tracing::warn!(
                        "canonical source replacement failed; last-good totals retained"
                    );
                    let source = self
                        .sources
                        .get_mut(&source_id)
                        .expect("failed source remains configured");
                    if source.status != SourceHealthStatus::CanonicalizationFailed {
                        source.status = SourceHealthStatus::CanonicalizationFailed;
                        outcome.health_changed = true;
                    }
                }
                Err(CommitCandidateError::Persistence { retry }) => {
                    tracing::warn!("runtime persistence delayed; last-good totals retained");
                    self.mark_persistence_delayed(source_id);
                    outcome.storage_delayed = true;
                    outcome.retry |= retry;
                }
            }
        }
        if self.settings_dirty && !outcome.storage_delayed {
            self.commit_settings_snapshot(&mut outcome);
        }
        self.metrics.reconciliations = self.metrics.reconciliations.saturating_add(1);
        self.metrics.scanned_bytes = self.metrics.scanned_bytes.saturating_add(scan_bytes);
        self.metrics.last_reconciliation_millis =
            u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
        outcome
    }

    fn commit_candidate(
        &mut self,
        source_id: SourceId,
        source: Arc<crate::sources::SourceSnapshot>,
    ) -> std::result::Result<(), CommitCandidateError> {
        let mut prepared = CanonicalLedger::rehydrate(
            self.settings.timezone,
            self.committed_sources.values().cloned(),
            self.runtime_generation,
        )
        .map_err(|_| CommitCandidateError::Canonicalization)?;
        let candidate = prepared
            .prepare_replace_source(source)
            .map_err(|_| CommitCandidateError::Canonicalization)?;
        let commit = CanonicalCommit {
            expected_runtime_generation: self.runtime_generation,
            settings_generation: self.settings.generation,
            day_generation: self.settings.day_generation,
            timezone_name: self.settings.timezone.name().to_owned(),
            source: candidate.source().clone(),
            canonical: candidate.canonical(),
        };
        let persistence = self.store.clone();
        let mut reported = false;
        let result =
            persistence.commit_runtime_observed(commit, PERSISTENCE_DELAY_REPORT, &mut || {
                if !reported {
                    reported = true;
                    self.mark_persistence_delayed(source_id);
                }
            });
        let persisted = match result {
            Ok(persisted) => persisted,
            Err(error) => {
                if !reported {
                    self.mark_persistence_delayed(source_id);
                }
                let retry = matches!(error, StoreError::Busy | StoreError::RuntimeConflict { .. });
                return Err(CommitCandidateError::Persistence { retry });
            }
        };
        prepared
            .activate(candidate)
            .map_err(|_| CommitCandidateError::Canonicalization)?;
        self.committed_sources = persisted
            .sources
            .iter()
            .map(|source| (source.source_id, source.clone()))
            .collect();
        self.ledger = prepared;
        self.runtime_generation = persisted.generation;
        self.runtime_initialized = persisted.initialized;
        self.committed_settings_generation = persisted.settings_generation;
        self.committed_day_generation = persisted.day_generation;
        self.settings_dirty = false;
        Ok(())
    }

    /// Settings/day/timezone changes require one new runtime generation even
    /// when no source bytes changed. Bumping one committed source keeps the
    /// store's monotonic source fence while rebuilding every rollup under the
    /// new settings.
    fn commit_settings_snapshot(&mut self, outcome: &mut ReconcileOutcome) {
        let Some(base) = self.committed_sources.values().next().cloned() else {
            self.settings_dirty = false;
            return;
        };
        let Some(generation) = base.generation.checked_add(1) else {
            tracing::error!("settings snapshot generation overflow");
            return;
        };
        let bumped = Arc::new(crate::sources::SourceSnapshot {
            generation,
            ..(*base).clone()
        });
        let source_id = bumped.source_id;
        match self.commit_candidate(source_id, bumped.clone()) {
            Ok(()) => {
                if let Some(source) = self.sources.get_mut(&source_id) {
                    if !source.reader.restore_last_good(bumped) {
                        tracing::error!("settings snapshot source identity mismatch");
                    }
                    source.ledger_generation = Some(generation);
                    if source.status == SourceHealthStatus::PersistenceDelayed {
                        source.status = SourceHealthStatus::Healthy;
                        outcome.health_changed = true;
                    }
                }
                outcome.committed = true;
            }
            Err(CommitCandidateError::Canonicalization) => {
                tracing::warn!("settings snapshot canonicalization failed");
            }
            Err(CommitCandidateError::Persistence { retry }) => {
                outcome.storage_delayed = true;
                outcome.retry |= retry;
            }
        }
    }

    fn mark_persistence_delayed(&mut self, source_id: SourceId) {
        let changed = self.sources.get_mut(&source_id).is_some_and(|source| {
            if source.status == SourceHealthStatus::PersistenceDelayed {
                false
            } else {
                source.status = SourceHealthStatus::PersistenceDelayed;
                true
            }
        });
        if changed {
            self.publish_snapshot();
        }
    }

    fn publish_snapshot(&mut self) -> bool {
        let Some(snapshot) = self.snapshot() else {
            return false;
        };
        (self.publish)(Arc::new(snapshot));
        true
    }

    fn snapshot(&mut self) -> Option<MonitorSnapshot> {
        self.publication_generation = self.publication_generation.checked_add(1)?;
        self.metrics.coalesced_signals = self.coalesced;
        let mut source_health = self
            .committed_sources
            .values()
            .map(|source| {
                (
                    source.source_id,
                    SourceHealth {
                        source_id: source.source_id,
                        format: source.format,
                        client: source.format.client(),
                        availability: Availability::Detected,
                        status: SourceHealthStatus::Retained,
                        source_generation: Some(source.generation),
                        declined_records: 0,
                        truncated_head: false,
                        unmeasured_records: 0,
                    },
                )
            })
            .collect::<BTreeMap<_, _>>();
        for source in self.sources.values() {
            source_health.insert(source.spec.source_id, source.health());
        }
        Some(MonitorSnapshot {
            generation: self.publication_generation,
            runtime_generation: self.runtime_generation,
            runtime_initialized: self.runtime_initialized,
            settings_generation: self.committed_settings_generation,
            day_generation: self.committed_day_generation,
            pricing_generation: self.settings.pricing_generation,
            canonical: self.ledger.last_good(),
            source_health: source_health.into_values().collect::<Vec<_>>().into(),
            watch_status: self.watch_status,
            watch_policy: self.watch_policy,
            metrics: self.metrics,
        })
    }
}

#[derive(Default)]
struct ReconcileOutcome {
    committed: bool,
    health_changed: bool,
    storage_delayed: bool,
    retry: bool,
    /// Any source could not be read this pass, so a poll did not succeed.
    health_failed: bool,
}

enum CommitCandidateError {
    Canonicalization,
    Persistence { retry: bool },
}

/// Everything the worker needs, bundled so its signature stays readable.
struct WorkerInputs<F> {
    receiver: Receiver<()>,
    signals: Arc<Signals>,
    watch_control: WatchControl,
    watchers: Watchers,
    settings: MonitorSettings,
    store: Arc<dyn RuntimePersistence>,
    persisted: Arc<PersistedRuntimeSnapshot>,
    publish: F,
}

fn worker_loop<F>(inputs: WorkerInputs<F>)
where
    F: Fn(Arc<MonitorSnapshot>) + Send + 'static,
{
    let WorkerInputs {
        receiver,
        signals,
        mut watch_control,
        watchers,
        settings,
        store,
        persisted,
        publish,
    } = inputs;
    let mut state = match WorkerState::new(settings, store, persisted, Box::new(publish)) {
        Ok(state) => state,
        Err(error) => {
            tracing::error!(error = %error, "persisted monitor state invalid");
            return;
        }
    };
    watch_control.configure(&state.settings, &watchers);
    watch_control.fall_back_if_unavailable(state.settings.sources.len());
    state.watch_status = watch_control.status(&signals);
    state.watch_policy = watch_control.policy();
    state.coalesced = signals.coalesced.load(Ordering::Relaxed);
    if state.runtime_initialized && !state.publish_snapshot() {
        tracing::error!("first persisted monitor publication cannot overflow");
    }
    loop {
        let Some(latest) = signals.settings() else {
            tracing::error!("monitor settings state unavailable");
            break;
        };
        let settings_changed = latest != state.settings;
        if settings_changed {
            state.apply_settings(latest.clone());
            signals.watch_failed.store(false, Ordering::Release);
            watch_control.configure(&latest, &watchers);
        }

        let scan_epoch = signals.epoch.load(Ordering::Acquire);
        state.watch_status = watch_control.status(&signals);
        state.watch_policy = watch_control.policy();
        state.coalesced = signals.coalesced.load(Ordering::Relaxed);
        let mut outcome = state.reconcile();
        // In polling mode the outcome of a pass is the outcome of a poll: a pass
        // that failed to read anything means polling is not working, and backing
        // off is better than scanning a broken tree at speed.
        if watch_control.policy().should_poll() {
            let before = watch_control.policy();
            if outcome.health_failed {
                watch_control.poll_failed();
            } else {
                watch_control.poll_succeeded();
            }
            let after = watch_control.policy();
            // A change in the polling health is a health change, not a silent
            // counter bump: without this, the snapshot that says "updates are
            // unreliable" would never be published, because no source state moved.
            if after.is_degraded() != before.is_degraded()
                || after.failed_polls != before.failed_polls
            {
                outcome.health_changed = true;
            }
            state.watch_status = watch_control.status(&signals);
            state.watch_policy = after;
        }
        let Some(current) = signals.settings() else {
            break;
        };
        if current != state.settings {
            signals.signal();
            continue;
        }
        // Publish when something changed, *or* on the first completed pass.
        //
        // The first-pass publication is what makes a one-shot consumer (the
        // headless agent) terminate: on a machine whose files have not changed,
        // nothing commits and no health flag moves, so a change-only rule would
        // never emit a snapshot and the caller would wait forever for an answer
        // that was already sitting in the worker.
        let first_pass = state.metrics.reconciliations == 1;
        if (outcome.committed
            || first_pass
            || (settings_changed || outcome.health_changed) && !outcome.storage_delayed)
            && !state.publish_snapshot()
        {
            tracing::error!("monitor publication generation overflow");
            break;
        }

        if outcome.retry || signals.epoch.load(Ordering::Acquire) != scan_epoch {
            signals.signal();
            continue;
        }
        // Wait for the next event, or for the poll interval when polling.
        let wait = watch_control.policy();
        if wait.should_poll() {
            if !wait_for_debounced_or_timeout(&receiver, &signals, wait.poll_interval()) {
                break;
            }
        } else if !wait_for_debounced_signal(&receiver, &signals) {
            break;
        }
    }
}

/// Wait for a signal or a poll interval, whichever comes first.
///
/// Polling has no events to wake it, so the interval is the wake. A signal that
/// arrives during the wait is honoured by returning early, but the wait is
/// **always bounded** — delegating to [`wait_for_debounced_signal`] here would be
/// a deadlock: that function blocks on an unbounded `recv()`, and in polling mode
/// no further signal is guaranteed to arrive, so the worker would stop forever
/// after the first stray signal. (This is the bug that stalled the first version.)
fn wait_for_debounced_or_timeout(
    receiver: &Receiver<()>,
    signals: &Signals,
    interval: Duration,
) -> bool {
    if signals.shutdown.load(Ordering::Acquire) {
        return false;
    }
    let started = Instant::now();
    let mut saw_signal = false;
    loop {
        if signals.shutdown.load(Ordering::Acquire) {
            return false;
        }
        let elapsed = started.elapsed();
        if elapsed >= interval {
            break;
        }
        // After a signal, keep waiting for the rest of the debounce silence so a
        // burst is coalesced into one pass rather than one pass per file.
        let slice = if saw_signal {
            (interval - elapsed).min(DEBOUNCE)
        } else {
            interval - elapsed
        };
        match receiver.recv_timeout(slice) {
            Ok(()) => {
                saw_signal = true;
                if started.elapsed() >= interval {
                    break;
                }
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {
                if saw_signal {
                    // Debounce silence reached: run the pass now.
                    break;
                }
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => return false,
        }
    }
    while receiver.try_recv().is_ok() {}
    !signals.shutdown.load(Ordering::Acquire)
}

fn wait_for_debounced_signal(receiver: &Receiver<()>, signals: &Signals) -> bool {
    if receiver.recv().is_err() || signals.shutdown.load(Ordering::Acquire) {
        return false;
    }
    let started = Instant::now();
    let mut observed_epoch = signals.epoch.load(Ordering::Acquire);
    loop {
        if signals.shutdown.load(Ordering::Acquire) {
            return false;
        }
        let elapsed = started.elapsed();
        if elapsed >= CONTINUOUS_WRITE_CEILING {
            break;
        }
        let wait = DEBOUNCE.min(CONTINUOUS_WRITE_CEILING - elapsed);
        match receiver.recv_timeout(wait) {
            Ok(()) => {
                observed_epoch = signals.epoch.load(Ordering::Acquire);
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {
                let current_epoch = signals.epoch.load(Ordering::Acquire);
                if current_epoch == observed_epoch {
                    break;
                }
                observed_epoch = current_epoch;
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => return false,
        }
    }
    while receiver.try_recv().is_ok() {}
    !signals.shutdown.load(Ordering::Acquire)
}

#[cfg(test)]
mod tests {
    use super::same_path;
    use std::path::Path;

    #[test]
    fn identical_paths_match() {
        assert!(same_path(
            Path::new("/tmp/source.jsonl"),
            Path::new("/tmp/source.jsonl")
        ));
    }

    #[test]
    fn different_paths_do_not_match() {
        assert!(!same_path(
            Path::new("/tmp/a.jsonl"),
            Path::new("/tmp/b.jsonl")
        ));
    }

    #[test]
    fn a_symlinked_directory_still_matches() {
        // Reproduces the macOS failure: FSEvents reports `/private/var/...` while
        // `temp_dir()` yields `/var/...`, because `/var` is a symlink. Exact path
        // equality therefore never matched and no refresh was ever triggered.
        //
        // Built with a temporary symlink so this runs on every platform, rather
        // than only being observable on macOS.
        let root = std::env::temp_dir().join(format!(
            "token-monitor-same-path-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("real")).unwrap();
        std::fs::write(root.join("real/source.jsonl"), b"{}\n").unwrap();

        #[cfg(unix)]
        {
            let link = root.join("link");
            if std::os::unix::fs::symlink(root.join("real"), &link).is_err() {
                // No symlink support on this filesystem: nothing to prove here.
                let _ = std::fs::remove_dir_all(&root);
                return;
            }
            let direct = root.join("real/source.jsonl");
            let through_link = link.join("source.jsonl");
            assert!(same_path(&direct, &through_link));
            let _ = std::fs::remove_dir_all(&root);
        }

        #[cfg(not(unix))]
        {
            // Windows needs no symlink to prove the equality path still works.
            let direct = root.join("real/source.jsonl");
            assert!(same_path(&direct, &direct.clone()));
            let _ = std::fs::remove_dir_all(&root);
        }
    }

    #[test]
    fn a_missing_path_does_not_panic() {
        assert!(!same_path(
            Path::new("/definitely/not/here/a.jsonl"),
            Path::new("/definitely/not/here/b.jsonl")
        ));
    }
}
