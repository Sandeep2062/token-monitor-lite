# Daily history, rollups and generation speed — implementation record

Reference: `docs/export.md` (the ~370-day window), `docs/architecture.md`
§"Exact accounting", §"Session retention", §"Pricing authority";
`docs/API.md` §"throughput"; `src/shared/dailyHistoryArchive.js`.

Native module: `src/history/` — `daily.rs`, `import.rs`, tests beside each, plus
`tests/daily_history.rs` for the storage round trip and `tests/ui.rs` for the view.

Status vocabulary: **VERIFIED** (a test here exercises it), **ASSUMED**, **UNVERIFIED**.

## 1. Persisted daily history

Schema v52 adds `daily_history`, one row per local day, client and model:

| Column | Meaning |
| --- | --- |
| `day` | local `YYYY-MM-DD` |
| `client`, `model` | the accounting identity |
| `input/output/cache_read/cache_write/reasoning_tokens` | the day's counts |
| `timed_output_tokens`, `timed_duration_ms` | raw timed-output counters |
| `day_state` | `observed` or `empty` |
| `provenance` | `live` or `imported` |
| `updated_at` | when this row was written |

Retention is **370 days** (`HISTORY_DAYS`), inclusive of today, applied as whole
local days. It is **separate from the session archive**: a different table, a
different window, and no foreign key between them, so keeping the daily record does
not keep a session and pruning an archive does not lose a day.

**VERIFIED**: `tests/daily_history.rs` —
`daily_history_round_trips_through_the_store`,
`a_second_commit_replaces_the_window_without_duplicating`,
`a_day_beyond_retention_is_not_persisted`,
`the_history_table_is_separate_from_imported_sessions`.

A commit replaces the retained window in one transaction: the caller supplies the
merged view, so a day it no longer holds is dropped and retention is applied at the
storage boundary rather than left to a caller.

**Not done**: nothing yet *feeds* the table from a live scan. The store API, the
merge rule and the retention rule are implemented and tested; the collector-side
call that would turn a snapshot into `DailyRecord`s is UNVERIFIED.

## 2. Heatmap and monthly rollups from persisted data

`daily::pack` builds one entry per calendar day in the window; `daily::months`
rolls them up. The Trends view already had heatmap and monthly rendering; it now
reads `ApplicationSnapshot::daily_history`, so the ~370-day record is drawn from
persistence rather than from whatever the current scan happens to see.

**VERIFIED**: `every_day_in_the_window_is_present`,
`a_day_outside_the_window_is_dropped`, `records_for_one_day_are_summed_once`,
`a_month_marks_a_partial_month_and_excludes_unknown_days`,
`a_month_split_across_a_window_boundary_keeps_its_own_totals`.

## 3. Unknown is not zero

Three states, and they are not interchangeable:

- `Observed` — the source had the day and reported usage.
- `Empty` — the source had the day and reported nothing. **This is a measured
  zero** and may contribute `0`.
- `Unknown` — no evidence either way. Contributes to **no** sum, average or rate.

`pack` produces every day in the window. A day with no record is `Unknown`, and a
`Unknown` record is dropped at the storage boundary so it can never round-trip back
as a stored zero.

**VERIFIED**: `a_day_with_no_records_is_unknown_not_zero`,
`a_measured_empty_day_is_known_zero`,
`an_unknown_day_is_never_stored_as_a_zero`,
`a_month_marks_a_partial_month_and_excludes_unknown_days`,
`an_unknown_day_contributes_no_speed`.

## 4. Legacy daily archive import

`history::import::import` validates a `daily-history-archive.json` and returns every
day's records, marked `Imported`. **The whole document is rejected on any
inconsistency** — nothing partial is ever returned — because a partly understood
archive would put unexplainable numbers into history that then look observed.

Refused, each because it is a real ambiguity:

| Condition | Error |
| --- | --- |
| not a JSON object | `NotJson` |
| `version` present and not `1` | `Version` |
| `version` present and not a number | `Schema("version")` |
| `days`/`liveDays`/`calendars`/`selectedCalendars` not an object | `Schema(key)` |
| `activeCalendar` naming an absent calendar | `Inconsistent("activeCalendar")` |
| a `selectedCalendars` key that is not a day | `DayKey` |
| a `selectedCalendars` value naming an absent calendar | `Inconsistent("selectedCalendars")` |
| a calendar scope that nests `calendars` | `Schema("calendars")` |
| a calendar scope with no `since` day | `Schema("calendars")` / `DayKey` |
| an unparseable IANA timezone | `Timezone` |
| a day key that is not `YYYY-MM-DD` | `DayKey` |

One concession, matching the reference: a document with **no** `version` field is
the original writer's format and is accepted. That is safe because a missing
version can only mean version 1.

Component handling mirrors `normalizeObservation`: components that exceed the
day's total are zeroed rather than trusted, and whatever the total holds beyond the
named components becomes `input`, so the day's total stays exact.

The top-level `days` section is adopted; a calendar scope duplicates the same day
for one zone, so importing both would double-count. `liveDays` is merged as a more
recent capture.

**VERIFIED**: 20 tests in `src/history/import/tests.rs`, including
`a_valid_document_imports_its_days`,
`components_larger_than_the_total_are_zeroed_not_trusted`,
`a_document_without_a_version_is_the_original_format`,
`an_unknown_version_is_refused`,
`an_active_calendar_naming_a_missing_calendar_is_refused`,
`a_valid_calendar_document_imports_its_top_level_days_only`,
`a_day_with_no_observations_produces_no_record`.

**Not done**: the import is not yet wired to the migration's staged
`daily-history-archive.json`. The validator and mapper exist and are tested; the
call that would feed a staged file into the store is UNVERIFIED, and the artifact
is still reported as preservation-only.

## 5. Generation speed

Derived **only** from timed-output counters: `timed_output_tokens` over
`timed_duration_ms`, both raw sums. No duration is ever apportioned by tokens.

- `TimedCounts::bounded` enforces `timed_output <= output` and forces output to `0`
  when the duration is `0` — an untimed message must not borrow another message's
  duration (`docs/API.md`).
- `Speed::from_days` sums the counters across every known day and divides **once**,
  so the rate is duration-weighted. Averaging per-day rates would let a one-token
  fast day outvote a long slow one; a test pins the difference (1.01 tok/s versus
  the ~500 tok/s an average would give).
- Zero duration is **no reading**, not zero speed: `output_per_second` returns
  `None` and the view says "no timed output in this window".
- A rate is never stored. `DailyRecord` holds counters only, and a test fails to
  compile if a rate field is added.

The Trends view shows `Generation speed · N tok/s · N timed minutes`, or the
explicit absence.

**VERIFIED**: `speed_divides_once_from_summed_counters`,
`speed_is_duration_weighted_not_a_mean_of_daily_rates`,
`an_untimed_day_has_no_rate_rather_than_zero_speed`,
`timed_output_can_never_exceed_the_output_total`,
`zero_duration_means_no_timed_output`,
`a_hand_built_record_is_clamped_when_its_rate_is_read`,
`a_rate_is_never_stored_in_a_record`,
`timed_counters_survive_the_store_and_sum_across_days`,
`trends_report_generation_speed_from_persisted_timed_counters`.

**Not done**: no provider parser emits these counters. Every parser in this build
reports `TokenCounts` only; DSH documents per-call duration as deliberately not
implemented. So a live scan will show "no timed output" until a parser supplies the
two counters. That is the honest state, and the absence is visible rather than a
fabricated zero.

## 6. Migration

Schema 51 → 52 adds the table. The pre-migration backup is created for version 51
like every other step, and the migration is idempotent (`CREATE TABLE IF NOT
EXISTS`) so a database that already carries the table — as the downgrade test
fixture does — still upgrades.

**VERIFIED**: the whole storage suite (`tests/storage.rs`, 14 tests) and
`tests/persisted_runtime.rs` (19 tests) pass at version 52.

## 7. Verification

Run on the remote Linux host (`pixvault-vm`), Rust 1.99.1:

| Command | Result |
| --- | --- |
| `cargo fmt --all -- --check` | clean |
| `cargo clippy --locked --no-default-features --all-targets -- -D warnings` | clean |
| `cargo clippy --locked --all-features --all-targets -- -D warnings` | clean |
| `cargo test --locked --no-default-features` | 2055 passed, 0 failed |
| `cargo test --locked --all-features` | 2055 passed, 0 failed |
| `cargo test --locked --no-default-features --lib history::` | 47 passed |
| `cargo test --locked --no-default-features --test daily_history` | 6 passed |
| `cargo test --locked --no-default-features --test ui` | 26 passed |

### GUI acceptance (Linux fixture)

Run on `pixvault-vm` with the release binary against the generated 100-source
fixture, isolated Xvfb display, D-Bus and the accessibility bus:

```
python3 scripts/run-linux-acceptance.py gui \
  --binary target/release/token-monitor-lite \
  --work-root ~/acceptance-work \
  --report ~/acceptance-report.json \
  --source-snapshot-sha256 <sha256 of src/lib.rs>
```

**18 of 18 checks passed**, exit 0, no failed check:

```
initial-empty-state  migration-report  settings-cancel-restores
settings-save-activates-sources  home-period-selection  trends-view
models-view  session-pagination  session-detail  session-search-page-select
manual-refresh  source-error-last-good-recovery  about-view  update-check
keyboard-focus  settings-persist-reopen  native-accessibility-tree
bounded-application-shutdown
```

The report's `status` is `diagnostic`, not `passed`, because it carries the
declared external blocker `representative-limits-accounts` (no real provider
accounts exist on the fixture host). That blocker predates this work and is not a
failure; `failed: []`.

Two harness defects had to be fixed to reach the checks, both of which had been
masked while the Settings view happened to fit on screen:

- **The Settings view outgrew the window.** The credential panel and the Migration
  report card both live below the fold, and the accessibility inspector only
  reports what the toolkit realised, so the report card was absent from the tree.
  `_scroll_to` now wheels the view until a fragment appears, and `_scroll_to_top`
  brings the monitoring fields back before typing into the timezone.
- **`_wait_for` referenced an undefined `env`.** Its timeout branch — the path that
  explains a stuck wait — had never executed, so the helper was broken exactly when
  it was needed. The phase now publishes its environment to the helper, and a
  timeout reports the visible text instead of raising `NameError`.
