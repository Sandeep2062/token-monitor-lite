//! Watch admission: native events when descriptors allow, budgeted polling when
//! they do not, and a stop when neither is honest.
//!
//! The kernel's watch descriptors are a **per-user budget shared with every other
//! watcher on the machine** — editors are the usual heavy consumer, so a busy
//! desktop can refuse our first watch through no fault of ours. A refused watch is
//! not a reason to stop noticing changes; it is a reason to use the mechanism that
//! needs no descriptors at all.
//!
//! Polling is cheap **here specifically** because an unchanged source costs
//! `open + fstat + stat` and reads zero bytes: `JsonlCursor::read_batch` returns an
//! empty batch when the source stamp is unchanged, and
//! `SourceInput::is_current` is a metadata comparison. So a poll of *n* unchanged
//! sources is *n* stat calls per interval, not *n* file re-reads.
//!
//! It is still not free, and the failure mode is known: polling a very large tree
//! on every interval is what took the reference application down (memory growth of
//! ~1.7 GB/min over ~1.1M stat watchers). Polling is therefore **budgeted** — to a
//! source count, an interval floor, and a total polling time — and a tree past the
//! budget is refused with a reason instead of being polled into the ground.
//!
//! This module is pure: it decides, and `runtime.rs` executes. That keeps the
//! thresholds testable without a display, a watcher, or a full descriptor table.

use std::time::Duration;

/// The most sources a single poll tick may examine.
///
/// At the 2 s perceivable floor and a 100-source fixture this is ~50 stat+open
/// calls per second while idle, which is noise next to an editor's own scans. A
/// tree past 4,096 sources is also past the canonical source cap, so it could not
/// be fully rendered anyway.
pub const MAX_POLLED_SOURCES: usize = 4_096;

/// The shortest interval between poll ticks.
///
/// Reconciliation is serial on the worker, so a shorter interval would only queue
/// work that cannot run. 2 s matches the debounce ceiling: a burst of writes is
/// admitted as one pass either way, so polling at 2 s is no less responsive than
/// native events for anything a person can perceive.
pub const MIN_POLL_INTERVAL: Duration = Duration::from_secs(2);

/// The longest interval, used when a failure suggests the tree is pathological.
///
/// Backing off rather than retrying at speed is the whole point: a poll that keeps
/// failing on a tree it cannot read is work that buys nothing.
pub const MAX_POLL_INTERVAL: Duration = Duration::from_secs(60);

/// How many consecutive failed polls before the watch is reported as unavailable.
///
/// One failure is usually a source being rotated or replaced between two stats.
/// Three in a row is a pattern, and by then the health row should say so rather
/// than claim live updates are happening.
pub const FAILED_POLLS_BEFORE_DEGRADED: u32 = 3;

/// How the monitor notices source changes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WatchMode {
    /// Native filesystem events. Costs one descriptor per watched directory.
    Native,
    /// Stat-based polling. Costs no descriptors, at the price of a bounded
    /// interval and a per-tick scan.
    Polling,
    /// Neither is admissible: polling would exceed its budget, or the
    /// environment forbids it. The caller falls back to manual refresh.
    Disabled,
}

/// Why the watch is in [`WatchMode::Disabled`], for diagnostics.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DisabledReason {
    /// Polling would cover more sources than [`MAX_POLLED_SOURCES`].
    PollingBudgetExceeded { sources: usize },
    /// The environment explicitly opted out of polling.
    PollingForbidden,
    /// No mechanism could be established and polling is also unavailable.
    Unavailable,
}

impl DisabledReason {
    /// A stable code for the diagnostics line, so log scrapers and the GUI agree.
    pub fn code(self) -> &'static str {
        match self {
            Self::PollingBudgetExceeded { .. } => "watch-polling-limit",
            Self::PollingForbidden => "watch-polling-forbidden",
            Self::Unavailable => "watch-unavailable",
        }
    }

    /// A sentence for the health row. Contains no path, ever.
    pub fn description(self) -> String {
        match self {
            Self::PollingBudgetExceeded { sources } => format!(
                "Too many sources to poll safely ({sources} > {MAX_POLLED_SOURCES}); manual refresh available"
            ),
            Self::PollingForbidden => {
                "Polling is disabled by the environment; manual refresh available".to_owned()
            }
            Self::Unavailable => "Live updates unavailable; manual refresh available".to_owned(),
        }
    }
}

/// Why the monitor stopped using native events.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DescriptorPressure {
    /// The kernel's watch limit is reached (inotify `ENOSPC`).
    WatchLimitReached,
    /// Out of file descriptors (`EMFILE`/`ENFILE`).
    DescriptorsExhausted,
    /// `notify` reported `MaxFilesWatch`.
    MaxFilesWatch,
}

impl DescriptorPressure {
    pub fn code(self) -> &'static str {
        match self {
            Self::WatchLimitReached => "watch-descriptor-limit",
            Self::DescriptorsExhausted => "watch-descriptor-exhausted",
            Self::MaxFilesWatch => "watch-max-files",
        }
    }
}

/// The current watch decision, published on every snapshot.
///
/// `mode` is what is happening *now*; `fallbacks` counts how many times the
/// monitor had to leave native mode, so a machine that keeps losing descriptors is
/// visible rather than silently slower.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WatchPolicy {
    pub mode: WatchMode,
    pub disabled_reason: Option<DisabledReason>,
    pub fallbacks: u32,
    pub failed_polls: u32,
}

impl Default for WatchPolicy {
    fn default() -> Self {
        Self {
            mode: WatchMode::Native,
            disabled_reason: None,
            fallbacks: 0,
            failed_polls: 0,
        }
    }
}

impl WatchPolicy {
    pub fn native() -> Self {
        Self::default()
    }

    /// A watch that could not be established at all.
    pub fn disabled(reason: DisabledReason) -> Self {
        Self {
            mode: WatchMode::Disabled,
            disabled_reason: Some(reason),
            fallbacks: 0,
            failed_polls: 0,
        }
    }

    /// Whether a poll tick should run. Only polling mode does.
    pub fn should_poll(self) -> bool {
        self.mode == WatchMode::Polling
    }

    /// Whether live updates are happening at all.
    pub fn is_live(self) -> bool {
        matches!(self.mode, WatchMode::Native | WatchMode::Polling)
    }

    /// The poll interval, backing off as consecutive failures accumulate.
    ///
    /// `MIN_POLL_INTERVAL * 2^(failures-1)`, capped, and never shorter than the
    /// floor. A single failure doubles the interval; backing off further each time
    /// keeps a broken tree from being scanned at speed indefinitely.
    pub fn poll_interval(self) -> Duration {
        if self.failed_polls == 0 {
            return MIN_POLL_INTERVAL;
        }
        let doublings = self.failed_polls.saturating_sub(1).min(5);
        let scaled = MIN_POLL_INTERVAL.saturating_mul(1u32 << doublings.min(30));
        scaled.min(MAX_POLL_INTERVAL)
    }

    /// Whether the watch should be reported as degraded in source health.
    ///
    /// Polling that keeps failing is not live, and saying so is the difference
    /// between a monitor and one you cannot trust.
    pub fn is_degraded(self) -> bool {
        match self.mode {
            WatchMode::Disabled => true,
            WatchMode::Polling => self.failed_polls >= FAILED_POLLS_BEFORE_DEGRADED,
            WatchMode::Native => false,
        }
    }

    /// Record a successful poll: the back-off resets, but the fallback count stays
    /// so a flapping machine is still visible.
    pub fn poll_succeeded(self) -> Self {
        Self {
            failed_polls: 0,
            ..self
        }
    }

    /// Record a failed poll.
    pub fn poll_failed(self) -> Self {
        Self {
            failed_polls: self.failed_polls.saturating_add(1),
            ..self
        }
    }

    /// Switch to polling after losing native descriptors.
    ///
    /// Returns `Disabled` when polling itself would exceed the budget — refusing is
    /// the safe answer, and the reference's own incident support that.
    pub fn after_descriptor_pressure(self, sources: usize, polling_allowed: bool) -> Self {
        let fallbacks = self.fallbacks.saturating_add(1);
        if !polling_allowed {
            return Self {
                mode: WatchMode::Disabled,
                disabled_reason: Some(DisabledReason::PollingForbidden),
                fallbacks,
                failed_polls: 0,
            };
        }
        if sources > MAX_POLLED_SOURCES {
            return Self {
                mode: WatchMode::Disabled,
                disabled_reason: Some(DisabledReason::PollingBudgetExceeded { sources }),
                fallbacks,
                failed_polls: 0,
            };
        }
        Self {
            mode: WatchMode::Polling,
            disabled_reason: None,
            fallbacks,
            failed_polls: 0,
        }
    }
}

/// Whether polling is permitted by the environment.
///
/// Polling is on by default: it is the correct degraded mode rather than merely a
/// slower one, and defaulting it off would leave a descriptor-starved machine
/// silently stuck on manual refresh. `TOKEN_MONITOR_WATCH_POLLING=0` (or
/// `false`/`no`/`off`) opts out; an unset or unrecognised value leaves it on.
pub fn polling_allowed(raw: Option<&str>) -> bool {
    match raw.map(str::trim) {
        None | Some("") => true,
        Some(value) => !matches!(
            value.to_ascii_lowercase().as_str(),
            "0" | "false" | "no" | "off"
        ),
    }
}

/// The environment's polling override, if it sets one.
pub fn polling_setting() -> bool {
    let raw = std::env::var("TOKEN_MONITOR_WATCH_POLLING").ok();
    polling_allowed(raw.as_deref())
}

/// Decide the watch mode at startup from whether a native watcher was obtained.
pub fn initial(native_available: bool, sources: usize, polling_allowed: bool) -> WatchPolicy {
    if native_available {
        return WatchPolicy::native();
    }
    // No native watcher: polling is the fallback, subject to the same budget.
    WatchPolicy::native().after_descriptor_pressure(sources, polling_allowed)
}

/// Classify a `notify` error as descriptor pressure, if it is.
///
/// Only the three kernel-budget conditions qualify. A missing path or a permission
/// error is a **source** problem, reported on that source's health row, and must
/// not silently switch the whole monitor into polling — doing so would hide a real
/// failure behind a slower mode that appears to work.
pub fn descriptor_pressure(kind: &notify::ErrorKind) -> Option<DescriptorPressure> {
    match kind {
        notify::ErrorKind::MaxFilesWatch => Some(DescriptorPressure::MaxFilesWatch),
        notify::ErrorKind::Io(error) => match error.raw_os_error() {
            #[cfg(unix)]
            Some(libc_enospc) if libc_enospc == 28 => Some(DescriptorPressure::WatchLimitReached),
            #[cfg(unix)]
            Some(code) if code == 23 || code == 24 => {
                Some(DescriptorPressure::DescriptorsExhausted)
            }
            _ => match error.kind() {
                std::io::ErrorKind::OutOfMemory => Some(DescriptorPressure::DescriptorsExhausted),
                _ => None,
            },
        },
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_native_watch_is_live_and_never_polls() {
        let policy = WatchPolicy::native();
        assert_eq!(policy.mode, WatchMode::Native);
        assert!(policy.is_live());
        assert!(!policy.should_poll());
        assert!(!policy.is_degraded());
    }

    #[test]
    fn descriptor_pressure_falls_back_to_polling() {
        let policy = WatchPolicy::native().after_descriptor_pressure(100, true);
        assert_eq!(policy.mode, WatchMode::Polling);
        assert!(policy.should_poll());
        assert!(policy.is_live());
        assert_eq!(policy.fallbacks, 1);
    }

    #[test]
    fn a_tree_past_the_polling_budget_is_refused_not_polled() {
        let policy = WatchPolicy::native().after_descriptor_pressure(MAX_POLLED_SOURCES + 1, true);
        assert_eq!(policy.mode, WatchMode::Disabled);
        assert_eq!(
            policy.disabled_reason,
            Some(DisabledReason::PollingBudgetExceeded {
                sources: MAX_POLLED_SOURCES + 1
            })
        );
        assert!(!policy.should_poll());
    }

    #[test]
    fn an_environment_opt_out_disables_polling() {
        let policy = WatchPolicy::native().after_descriptor_pressure(10, false);
        assert_eq!(policy.mode, WatchMode::Disabled);
        assert_eq!(
            policy.disabled_reason,
            Some(DisabledReason::PollingForbidden)
        );
    }

    #[test]
    fn every_fallback_is_counted_so_a_flapping_machine_is_visible() {
        let once = WatchPolicy::native().after_descriptor_pressure(5, true);
        let twice = once.after_descriptor_pressure(5, true);
        assert_eq!(twice.fallbacks, 2);
        assert_eq!(twice.mode, WatchMode::Polling);
    }

    #[test]
    fn poll_interval_starts_at_the_floor_and_backs_off() {
        assert_eq!(WatchPolicy::default().poll_interval(), MIN_POLL_INTERVAL);
        let mut policy = WatchPolicy {
            mode: WatchMode::Polling,
            ..WatchPolicy::default()
        };
        assert_eq!(policy.poll_interval(), MIN_POLL_INTERVAL);
        // The first failure stays at the floor: a single missed poll is usually a
        // rotation between two stats, and backing off on it would slow a healthy
        // tree for a non-problem.
        policy = policy.poll_failed();
        assert_eq!(policy.poll_interval(), MIN_POLL_INTERVAL);
        // From the second failure the interval doubles each time.
        policy = policy.poll_failed();
        assert_eq!(policy.poll_interval(), MIN_POLL_INTERVAL * 2);
        policy = policy.poll_failed();
        assert_eq!(policy.poll_interval(), MIN_POLL_INTERVAL * 4);
        for _ in 0..20 {
            policy = policy.poll_failed();
        }
        assert_eq!(policy.poll_interval(), MAX_POLL_INTERVAL);
    }

    #[test]
    fn a_successful_poll_resets_the_backoff_but_not_the_fallback_count() {
        let policy = WatchPolicy::native()
            .after_descriptor_pressure(5, true)
            .poll_failed()
            .poll_failed()
            .poll_succeeded();
        assert_eq!(policy.failed_polls, 0);
        assert_eq!(policy.poll_interval(), MIN_POLL_INTERVAL);
        assert_eq!(
            policy.fallbacks, 1,
            "the fallback is history, not a counter to reset"
        );
    }

    #[test]
    fn repeated_poll_failures_are_reported_as_degraded() {
        let mut policy = WatchPolicy::native().after_descriptor_pressure(5, true);
        for _ in 0..FAILED_POLLS_BEFORE_DEGRADED - 1 {
            policy = policy.poll_failed();
        }
        assert!(
            !policy.is_degraded(),
            "one or two hiccups are not a pattern"
        );
        policy = policy.poll_failed();
        assert!(policy.is_degraded());
    }

    #[test]
    fn a_disabled_watch_is_always_degraded() {
        assert!(WatchPolicy::disabled(DisabledReason::Unavailable).is_degraded());
    }

    #[test]
    fn polling_defaults_on_and_only_an_explicit_no_turns_it_off() {
        assert!(polling_allowed(None));
        assert!(polling_allowed(Some("")));
        assert!(polling_allowed(Some("1")));
        assert!(polling_allowed(Some("true")));
        assert!(polling_allowed(Some("nonsense")));
        assert!(!polling_allowed(Some("0")));
        assert!(!polling_allowed(Some("false")));
        assert!(!polling_allowed(Some("NO")));
        assert!(!polling_allowed(Some(" off ")));
    }

    #[test]
    fn startup_without_a_native_watcher_polls() {
        let policy = initial(false, 50, true);
        assert_eq!(policy.mode, WatchMode::Polling);
    }

    #[test]
    fn startup_without_a_native_watcher_and_no_polling_is_disabled() {
        let policy = initial(false, 50, false);
        assert_eq!(policy.mode, WatchMode::Disabled);
    }

    #[test]
    fn a_native_watcher_is_preferred_when_available() {
        assert_eq!(initial(true, 50, true).mode, WatchMode::Native);
        assert_eq!(initial(true, 50, false).mode, WatchMode::Native);
    }

    #[test]
    fn disabled_reasons_have_stable_codes_and_no_paths() {
        for reason in [
            DisabledReason::PollingBudgetExceeded { sources: 9_000 },
            DisabledReason::PollingForbidden,
            DisabledReason::Unavailable,
        ] {
            assert!(!reason.code().is_empty());
            let description = reason.description();
            assert!(!description.contains('/'), "no path in {description:?}");
            assert!(!description.contains('\\'), "no path in {description:?}");
        }
    }

    #[test]
    fn the_max_files_watch_error_is_descriptor_pressure() {
        assert_eq!(
            descriptor_pressure(&notify::ErrorKind::MaxFilesWatch),
            Some(DescriptorPressure::MaxFilesWatch)
        );
    }

    #[test]
    fn a_missing_path_is_not_descriptor_pressure() {
        // A source that vanished is that source's problem; switching the whole
        // monitor to polling would hide it.
        assert_eq!(descriptor_pressure(&notify::ErrorKind::PathNotFound), None);
        let permission =
            notify::ErrorKind::Io(std::io::Error::from(std::io::ErrorKind::PermissionDenied));
        assert_eq!(descriptor_pressure(&permission), None);
    }

    #[test]
    fn enospc_and_emfile_are_descriptor_pressure() {
        #[cfg(unix)]
        {
            let enospc = notify::ErrorKind::Io(std::io::Error::from_raw_os_error(28));
            assert_eq!(
                descriptor_pressure(&enospc),
                Some(DescriptorPressure::WatchLimitReached)
            );
            let emfile = notify::ErrorKind::Io(std::io::Error::from_raw_os_error(24));
            assert_eq!(
                descriptor_pressure(&emfile),
                Some(DescriptorPressure::DescriptorsExhausted)
            );
        }
    }
}
