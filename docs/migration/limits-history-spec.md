# Quota history and alerts — implementation record

Reference: [`token-monitor/docs/limits-history.md`](../../token-monitor/docs/limits-history.md),
`src/electron/limits/historyDatabase.js`, `historyStore.js`, `historyIdentity.js`,
`renderer/limits/historyModel.js`, `shared/limits/burnRate.js`.

Native module: `src/limits/history.rs`, tests in `src/limits/history/tests.rs`.

Status vocabulary used below: **VERIFIED** (a test in this repository exercises
it), **ASSUMED** (ported from the reference but not corroborated against a live
provider), **UNVERIFIED** (present but not exercised this session).

## 1. What is implemented

### 1.1 Storage

`HistoryStore` holds the reference's schema on `rusqlite`, which this crate
already depends on. The Electron worker thread is not ported: SQLite serializes
writes itself, and this application already runs a single writer thread for its
own database, so a second one buys nothing.

| Reference table | Native | Notes |
| --- | --- | --- |
| `streams` | yes | `source`/`guarded`/`failed` retained so a reference file validates; this build does not merge observers |
| `runs` | yes | plus `break_after`, `uncertain_before`, `uncertain_until` (v2) |
| `coverage` | yes | one row per hour of a run |
| `daily` | yes | plus `uncertain` (v2) |
| `run_basis` | yes | the allowance a percentage was measured against |
| `history_meta` | new | the local day retention last ran for |
| `history_origins`, `history_run_sources`, `history_adoptions`, `history_pending_interruptions` | **not ported** | these exist only for multi-device merging and cross-backend adoption of the same account, which this build does not do (see §4) |

A non-regular path (a symlink, a directory) is refused rather than followed. The
database file is created `0600` and a directory this code creates is `0700`.
An existing parent directory is **not** chmod-ed: it may be a person's home
directory, and tightening it is not this program's call.

**VERIFIED**: `a_non_file_path_is_refused`.

### 1.2 What is recorded

`actions_for` is the only producer of history. It consumes a snapshot the
scheduler already published and keeps a row only when it is **fresh and
successful** (`status.carries_quota()` and `!stale`). This is what makes two
requirements true at once:

- *history accumulates from successful readings already received* — a stale row
  is a cached value retained under a failure, and recording it would stamp an old
  reading with a new time;
- *hovering never probes* — the module has no transport import, so no code path
  here can make a request. `preview`, `points`, `daily` and `trend` read SQLite
  only.

**VERIFIED**: `a_stale_or_failed_row_is_never_recorded`.

### 1.3 Accounting

Ported from `historyDatabase.js`:

- **One interval per unchanged value.** A reading that repeats the last value,
  deadline and interval extends the run instead of inserting a row; coverage
  keeps one summary per hour.
- **Gaps.** An elapsed time over 2.5× the sampling interval, or a break an
  interruption set, is a gap. The days it spans are marked `uncertain`, never
  measured zero, and the change across it is counted as `unallocated` rather than
  attributed to a day.
- **Resets.** `same_cycle` decides compatibility: unit, allowance basis, deadline
  within one second of countdown rounding, and value moving in the consumption
  direction. An incompatible reading is a reset — it contributes no consumption
  and increments `resets`.
- **Rounding jitter.** Within one deadline, a used percentage dipping by under
  one point is a provider rounding artefact, not a reset; it adds no sample.
- **A confirmed missing quota** (a window present with no usable reading) breaks
  the curve instead of becoming a zero measurement.
- **A complete snapshot** that omits a window interrupts that stream.
- **An older or same-time reading adds nothing.**

**VERIFIED**: `an_unchanged_reading_extends_one_interval_instead_of_adding_rows`,
`a_value_change_starts_a_new_interval_and_is_measured_that_day`,
`a_sampling_gap_marks_the_days_unknown_rather_than_measuring_zero`,
`a_reset_splits_the_curve_and_counts`, `a_sub_point_rounding_dip_is_ignored_not_a_reset`,
`a_full_point_dip_is_a_real_reset`, `a_same_time_reading_adds_nothing`,
`a_missing_window_interrupts_the_interval`,
`an_older_reading_never_replaces_a_newer_one`.

### 1.4 Retention

Detail covers the most recent **180** local calendar days including today;
daily summaries cover **730**. Both cut at whole local day boundaries
(`retention_start`), never at a rolling instant. Retention runs inside the same
transaction as the write, at most once per local day.

One actual reading is kept past the detail horizon as a baseline, so an account
that returns after a long silence can still detect the gap or the reset. That run
has no coverage rows and is therefore not queryable detail; it is only a
reference point.

**VERIFIED**: `retention_keeps_180_days_of_detail_and_730_of_summaries`,
`a_pruned_interval_keeps_one_baseline_for_the_next_gap`,
`retention_runs_once_per_local_day`.

### 1.5 Preview

`preview` is a fixed **14-day** window of local days. Every day is present; a day
with no measured interval carries `value: None` so a view leaves it blank instead
of drawing a zero. `today()` returns today's summary or `None`.

**VERIFIED**: `the_preview_has_fourteen_days_and_leaves_unmeasured_days_blank`.

### 1.6 Trend bounds

With a known deadline and duration (explicit `window_minutes`, the daily/weekly
kind, or session semantics) the axis spans the whole advertised cycle. Without
them it is explicitly the recent 14-day range and never a fabricated cycle start.

**VERIFIED**: `the_trend_starts_at_the_advertised_cycle_when_bounds_are_known`.

## 2. Schema migration

`SCHEMA_VERSION = 2`. Version 1 is the reference's published schema and is
upgraded in place by `upgrade_v1_to_v2`, which adds the v2 columns only when they
are absent. Version 0 is created at 2. A version above 2 is refused
(`UnsupportedSchema`), never downgraded.

`migrate_with_backup` writes a **verified** copy before any change:

1. copy the file to `backups/limits-history-pre-migration-v<version>.sqlite3`;
2. reopen the copy and require `PRAGMA integrity_check = ok`;
3. require the copy's `page_count` to equal the original's;
4. remove the copy and stop if either check fails.

The original is untouched until the backup is proven, and the backup is kept
afterwards.

**VERIFIED**: `a_v1_database_is_backed_up_and_migrated`,
`a_future_schema_is_refused_not_downgraded`.

## 3. Import of a reference `limits-history.sqlite`

Previously preserved as unsupported. It is now adopted **when the schema
validates**, and left untouched otherwise:

- `inspect_importable` opens the staged file **read-only** and requires the
  tables and columns the reader uses, `user_version <= 2`, and a passing
  `integrity_check`.
- `adopt_import` copies streams, runs, coverage and daily summaries into the
  local database. It reads `run_basis`/`daily.uncertain` when present and omits
  them when absent, so a v1 reference file imports without being rewritten.
- Adoption is **additive and idempotent**: an existing run whose `until` reaches
  at least as far as the imported one wins, and an existing daily summary is not
  replaced. A second pass adopts nothing.
- The staged file is never modified.

The migration report marks the artifact `NotAttempted` when it validates and
`Unsupported` when it does not. It is deliberately **not** listed in
`is_semantically_supported`: its content is validated, but a failure to *copy* it
must not abort an import that also carries settings and sessions. A history
database is recoverable; a refused migration is not.

**VERIFIED**: `a_reference_database_validates_and_is_adopted`,
`an_import_with_a_missing_table_is_refused`,
`an_import_never_displaces_a_newer_local_observation`.

**ASSUMED**: that a current reference database opens with exactly this schema;
the fixture is the schema the reference publishes, not a file exported by a
running reference build.

## 4. Deliberately not ported

- **Multi-device merging.** The reference merges readings from several devices
  by observation time and keeps five tables of provenance and adoption for it.
  This build observes locally; the merge rule reduces to "older or same-time adds
  nothing", which is implemented and tested. `status` on those tables is
  `unsupported` in the sense that they do not exist here.
- **Cross-backend adoption of an account's history** from Hub/iCloud, and alias
  retirement when a provider moves an account to a new key. Not implemented; the
  accounts it would join are not shared here.
- **A dedicated worker thread.** See §1.1.
- **The hover preview UI.** `preview` returns the data; the Slint card and its
  motion rules in §"preview" of the reference are not part of this change.

## 5. Alerts

New (the reference's alert delivery is not in the open-source tree). Three kinds:
**quota**, **reset**, and **burn rate**.

- Selection is per provider and per account, with per-account entries overriding
  the provider's. A hidden account wins over everything, including an explicit
  per-account selection.
- A condition fires **once per cycle** and is latched; it is released when the
  reading recovers or the window resets, so a quota parked below the threshold
  does not notify on every refresh.
- Burn rate is measured from **stored detail only** — two compatible points in
  one cycle — and reports `None` when there is not enough evidence. It never
  guesses from a single sample.
- **No extra polling loop.** `evaluate` is a pure function of a snapshot the
  scheduler already produced. It adds no timer, so the five-minute interval
  remains the only clock.
- Notifications go through the [`Notifier`] trait. This crate has no
  notification library and adding one for a single call was judged a larger
  change than the feature, so the platform sink is supplied by the caller and a
  build without one uses `SilentNotifier`.

**VERIFIED**: `a_low_quota_alerts_once_and_recovers`,
`a_hidden_account_never_alerts`,
`per_account_selection_overrides_the_provider_default`,
`a_disable_switch_silences_every_kind`,
`a_measured_burn_rate_reports_minutes_remaining`,
`no_measured_slope_means_no_burn_estimate`.

**UNVERIFIED**: the platform notification sink itself. Nothing in this session
displayed an operating-system notification; delivery is the caller's `Notifier`,
and the tests use `RecordingNotifier`.

## 6. Verification

Run on the remote Linux host (`pixvault-vm`), Rust 1.99.1:

| Command | Result |
| --- | --- |
| `cargo fmt --all -- --check` | clean |
| `cargo clippy --locked --no-default-features --all-targets -- -D warnings` | clean |
| `cargo clippy --locked --all-features --all-targets -- -D warnings` | clean |
| `cargo test --locked --no-default-features` | 1963 passed, 0 failed |
| `cargo test --locked --all-features` | 1963 passed, 0 failed |

The 25 history tests are in `src/limits/history/tests.rs` and are named in the
sections above.
