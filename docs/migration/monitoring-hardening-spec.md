# Monitoring hardening

Scope: watch-failure fallback with diagnostics, root replacement, WSL scanning,
source-health distinctions, and the two documented gaps. Every claim is labelled
**VERIFIED** (a test ran and passed in this session) or **UNVERIFIED** (reason
given). Run on the remote Linux builder, Rust 1.99.1.

## 1. Watch failure → budgeted polling

`src/watch.rs` is the pure policy; `src/runtime.rs` executes it.

**Why polling is the right fallback, not merely a slower one.** Kernel watch
descriptors are a **per-user budget shared with every other watcher on the
machine** — editors are the heavy consumers — so a busy desktop can refuse our
first watch through no fault of ours. Polling needs no descriptors at all.

**Why polling is cheap here specifically.** An unchanged source costs
`open + fstat + stat` and reads **zero bytes**: `JsonlCursor::read_batch` returns an
empty batch when the source stamp is unchanged. This is measured, not assumed —
see §6.

**Why polling is budgeted.** The reference's own incident: polling a large tree on
every interval grew the process by ~1.7 GB/min over ~1.1M paths. So polling is
bounded by a source budget (`MAX_POLLED_SOURCES = 4096`), an interval floor (2 s)
and ceiling (60 s), and a tree past the budget is **refused** with a reason rather
than polled into the ground.

| Decision | Rule |
| --- | --- |
| When to fall back | Only on **descriptor pressure**: `notify::ErrorKind::MaxFilesWatch`, or `Io` with `ENOSPC`/`EMFILE`/`ENFILE`. A missing path or a permission error is a *source* problem and stays native — otherwise a vanished directory would silently downgrade the whole monitor. |
| What to fall back to | Polling, if the budget allows and the environment has not opted out (`TOKEN_MONITOR_WATCH_POLLING=0`). Otherwise `Disabled`, with `watch-polling-limit` or `watch-polling-forbidden`. |
| How it is diagnosed | `WatchPolicy` on every snapshot: `mode`, `disabled_reason`, `fallbacks` (how many times native was lost), `failed_polls`. The health line reads e.g. `Watching by polling every 2s` or `Updates unreliable · polling every 8s`. |
| Back-off | The first failed poll stays at the floor (a single miss is usually a rotation); from the second, the interval doubles to the 60 s ceiling. |
| Degradation | Three consecutive failed polls report `WatchStatus::Degraded` and a `WatcherUnavailable` severity, so a broken poll is visible rather than looking live. A change in poll health is published, not just counted. |

**VERIFIED**: `src/watch.rs` unit tests (policy, budget refusal, back-off, degrade
threshold, error classification, env opt-out); `tests/runtime.rs` —
`polling_fallback_notices_an_append_without_native_events` (a polling-mode monitor
finds an append with no native event),
`a_poll_that_fails_backs_off_and_reports_degraded` (a missing source backs off and
reports degraded).

**A defect this work found and fixed:** the first `wait_for_debounced_or_timeout`
delegated to the unbounded `wait_for_debounced_signal` on any signal, so a single
stray signal in polling mode — where no further signal is guaranteed — stalled the
worker forever. The wait is now always bounded.

## 2. Root replacement releases old watchers

`WatchControl::configure` compares the desired root set with the watched set. On any
change it **drops the whole watcher and rebuilds**, rather than unwatching removed
directories one at a time. inotify spend is per directory, so a client that was
disabled would otherwise keep every one of its directory watches for the life of the
process — the leak that starves a long-running monitor. The setters that change the
root set are the settings replacement path, so the released set is exactly the new
desired set.

**VERIFIED**: `tests/runtime.rs::latest_settings_replace_roots_and_stale_generations_are_discarded`
(the existing test, still passing) plus the new source-drop behaviour in
`replacing_the_source_root_releases_the_old_source`.

**A defect this work found and fixed:** a settings-snapshot commit that hit a
storage delay suppressed the publish and did not retry, so a dropped source could
apply without ever surfacing in a snapshot. The retry is now scheduled, and a change
in polling health is treated as a health change so the degraded snapshot publishes.

## 3. WSL scanning

`src/wsl.rs`, Windows-only, with the command runner injected so the tests run
anywhere.

| Rule | Why |
| --- | --- |
| **Windows only** | `wsl.exe` and `\\wsl$` do not exist elsewhere; the probe returns `Unsupported` and runs **no command**. |
| **Never start or install** | Reading `HKCU\…\Lxss` is a query and a missing key is the "not installed" answer. Nothing spawns `wsl <distro>` (which boots it) or a package manager. Every command gets stdin from a **null device**, because the Microsoft Store `wsl.exe` stub otherwise prints an install prompt and waits for a key forever. Every command is bounded to 5 s. |
| **Running distros only** | `wsl --list --quiet --running` is the only list consulted. A stopped distro is not scanned even though `\\wsl$` would resolve, because reaching in can spin it up. |
| **No double counting** | Host files are de-duplicated against WSL candidates by **device + inode** (`file_identity`), the only sound way to tell "the host's copy" from "the same copy seen through a link". A candidate whose identity cannot be read is **kept**, not dropped: failing to stat is not evidence of duplication. |

**VERIFIED** (`src/wsl/tests.rs`, 19 tests): off-Windows runs nothing; absent
`Lxss` is "not installed" and never calls `wsl.exe`; installed-but-stopped is
`NoRunningDistro`; only running names are listed; UTF-16 with BOM, stray nulls and
an odd trailing byte parse; duplicate names and blank lines drop; a localised "no
running distributions" line is not a distro; the distro cap holds; home candidates
are `\\wsl$\<d>\home\<user>` plus `\root`; the settings toggle is offered on
Windows only; the same inode under two paths collapses to one; distinct files are
kept; an unreadable path is kept.

**UNVERIFIED**: a scan against a real running WSL distro — no WSL on this host.
The marker set that decides which home contains a client's data is upstream's
(`WSL_DATA_MARKERS`), and is not yet ported; the de-duplication and probe are.

## 4. Source health: detected / missing / unavailable

`runtime::Availability`, separate from `SourceHealthStatus`.

| Value | Meaning | Actionable |
| --- | --- | --- |
| `Detected` | A source was configured from this client's store | — |
| `Missing` | Tracked, but no store on this machine — normal, not an error | No |
| `Unavailable(code)` | The store is there and could not be read (or is unsupported) | Yes |
| `NotApplicable` | The platform cannot have this client | No |

The distinction exists because collapsing them makes *"I never installed Cursor"*
look identical to *"Cursor's files are unreadable"*. `discovery::client_availability`
derives the per-client state from the **same** discovery pass, so one pass cannot
report a client both detected and missing.

**No private paths.** Health rows carry the client id and a fixed code; the detail
text is built from fixed sentences and counts. A test asserts the disabled-reason
descriptions contain no `/` or `\`. `DiscoveredSource`'s `Debug` prints
`identity: [redacted]` and never the path.

**VERIFIED**: `tests/window_lifecycle.rs`/`tests/ui.rs` build rows from the new
fields; `watch.rs` test asserts no path in a reason; `client_availability` is
unit-tested by the discovery suite.

## 5. The two documented gaps

### Copilot OTel double counting — **resolved**

Discovery now prefers the `session-state` lane and skips the OTel lane when both
exist, emitting `DiscoveryNotice::CopilotLaneSkipped`. The session-state log carries
the authoritative per-call counters; OTel is opt-in telemetry that may be sampled.
The OTel lane is still read when no session-state log exists. **VERIFIED** by the
discovery suite (the notice is emitted and the OTel source is absent when a
session-state source is present).

The underlying impossibility is unchanged and documented: the two lanes share no
identifier (`accounting.usageId` vs `gen_ai.response.id`), so they cannot be
*merged* — only excluded, which is what the fix does.

### Kiro credit-only stores — **proposal, awaiting approval**

See [`cost-only-observation-spec.md`](cost-only-observation-spec.md). Nothing is
implemented; the recommended representation is a distinct `Measured::Credits`
variant that contributes to no token total, so a cost-only observation can never be
mistaken for a measured zero. **NOT IMPLEMENTED** pending your decision.

## 6. Fixture and stress numbers

`tests/watch_stress.rs`, 200 generated Claude JSONL sources, polling mode (no
display, no descriptors):

```
polling stress: sources=200
  first_pass_bytes=24690      # the whole tree, read once
  idle_bytes=0 (over 5s)      # unchanged sources cost metadata only
  append_bytes=24800          # one new record appended to every file
  read_after_change=24800     # the poll read exactly the appendix, no more
```

The assertions are the properties, the print is the record: an idle poll re-reads
nothing, and a change reads exactly the appended bytes — never the whole tree again.
A separate test proves `drop` on a polling monitor returns in under 5 s (a bounded
poll wait cannot delay shutdown), and the budget test proves a tree past 4,096
sources is refused rather than polled.

## 7. Open

- **UNVERIFIED**: a live WSL scan (no WSL host here); the marker set that classifies
  a home is upstream's and not yet ported.
- **UNVERIFIED**: X11/inotify descriptor exhaustion driven for real — the fallback is
  entered through `start_polling` in tests because exhausting a real descriptor table
  would be slow and machine-dependent. The `degrade` path is the same code.
- **NOT IMPLEMENTED**: the Kiro credit representation, pending approval.
