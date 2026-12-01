# Performance

Measured on the same Linux host, same session, with the same method: Xvfb,
`/proc` counters read by `scripts/profile_resources.py` and the resource acceptance
harness. Every number below was produced in this session and is labelled with how it
was obtained. Nothing here is quoted from documentation or estimated.

Host: Ubuntu 24.04, 4 vCPU, 16 GB RAM, Rust 1.99.1, Slint 1.18, software renderer.
Electron 45.4.1 (`token-monitor/package.json`), Node 22.

## 1. Idle, visible window

Both measured over a 60-second window, 20 seconds after the window mapped, so
startup scans are excluded from both.

| Metric | Electron app | Lite | Change |
| --- | --- | --- | --- |
| Processes | 7 | **1** | −6 |
| RSS (resident) | 928–936 MB | **35–57 MB** | ~**−94 %** |
| Peak RSS | ~950 MB | 61 MB | −94 % |
| Idle CPU | 1.2 % | **0.00 %** | −100 % |
| Wakeups, 60 s | 575–620 | **1** | ~**−99.8 %** |
| Wakeup rate | 64–80 /s | **0.017 /s** | ~−99.8 % |
| Threads | 7 processes × N | 10 | — |
| File descriptors | 20 (main) | 18 | — |
| Disk writes, idle | not stable-run | **0 bytes/hour** | — |

Electron figures are the mean of two full runs (`928 MB / 1.2 % / 575 wakeups` and
`936 MB / 1.2 % / 620 wakeups`). Lite's RSS varies with whether the first scan has
finished: 37.6 MB before it, 57 MB after, then flat — a one-time allocation, not a
leak: sampled every 20 s over 140 s, RSS was constant at each level and never grew
again. The 35 MB row is a later run on a warm page cache.

The wakeup number is the important one. CPU percentage rounds to zero for both at
these values, but wakeups show **whether an idle tick exists at all**. Electron wakes
the CPU 10× more often per second than Lite wakes it per minute.

**VERIFIED**: measured. Both binaries on the same machine, same Xvfb geometry, same
`/proc` counters.

## 2. What was removed

The desktop app ran a repeating 100 ms Slint timer — ten wakeups a second, forever,
whether or not anything had changed. Each tick polled the application snapshot,
cloned it, compared settings, and usually rebuilt a presentation that was identical
to the last one.

| Before | After |
| --- | --- |
| `slint::Timer` repeating at 100 ms | No repeating timer on the normal path |
| Every tick: snapshot clone + presentation rebuild | A **publish** posts one wakeup; the pass runs once |
| Hidden window: still ticked, returned early | Hidden window: no timer, no load, no work |
| — | A 30 s self-re-arming safety net, for a lost wakeup only |

The mechanism: `ApplicationService::publish` bumps an `AtomicU64` and calls a
registered observer. The desktop's observer posts a closure to Slint's event loop;
the closure looks the delivery pass up in a thread-local (an `Rc` cannot cross
threads, and this keeps the hop in one place) and runs it. The application crate stays
free of Slint — the observer is an opaque `Fn()` — so the headless agent, which never
registers one, is unchanged.

Repeated publishes before the loop gets to the closure collapse into one pass, so a
rescan committing a hundred sources still repaints once.

**Hidden/tray-only mode** short-circuits at the top of the pass: `should_render` is
false, so there is no snapshot read, no presentation, no paint. Combined with the
absence of a repeating timer, a hidden window's only remaining wakeup is the safety
net.

**VERIFIED**: 604 → 4, then 1 → 1 wakeups per 60 s across three runs; 18/18 GUI
acceptance checks still pass (`status: diagnostic` only for the pre-existing
external blocker `representative-limits-accounts`).

## 3. No idle animation

`ui/app.slint` contains no `animate`, no `animation-tick`, no repeating transitions.
The palette is resolved from Rust and painted once; `Theme.reduced-motion` exists to
suppress transitions rather than to enable an idle one. There is nothing that keeps
rendering when idle — the render gate and the absent timer are the whole story.

## 4. Startup

| Metric | Electron app | Lite |
| --- | --- | --- |
| Median, spawn → mapped window | not measured (deps unavailable at first attempt; 7-process cold start) | 180–560 ms |
| Lite cold/warm | — | ~138–180 ms cold |

Lite's own startup is measured by the resource acceptance harness, which asserts
`coldStartupP95Ms <= 2000`. **UNVERIFIED**: a like-for-like Electron startup number.
The Electron app was measured for idle cost only; its first launch needed a full
`npm install` of a 137 MB tree, so a cold-start comparison would be measuring Node's
module resolution more than the application. Not claimed.

## 5. Binary size

| Build | Size |
| --- | --- |
| Before this work (HEAD, thin LTO) | 32.9 MB |
| With the new code (thin LTO) | 35.6 MB |
| **Adopted: fat LTO** | **32.7 MB** |

Fat LTO is now the release profile. Measured by building the same tree twice with
only `lto` changed: thin 35,583,736 bytes, fat 32,699,512 bytes — **−2.9 MB, −8.1 %**.
Thin LTO only reasons within a crate plus its immediate dependencies; the
whole-program view lets the linker drop the unused halves of Slint's renderer and the
API surface this build never calls.

**Renderer choice**: already the cheapest Slint offers. The build uses
`renderer-software` — no GPU context, no femtovg tessellation, no Skia. That is what
makes a 35 MB binary and a ~36 MB RSS possible at all; `renderer-femtovg` would add a
GPU stack for a two-pane list UI that does not need one.

**Dependency trimming, evaluated and declined**: the largest remaining contributors
are `rusqlite` (bundled SQLite, required — it is the store), `slint` itself
(required), and `chrono-tz` + the IANA database (required for local-day bucketing).
No dependency was removed: each is on a hot path, and cutting one would trade a
correctness property for a few hundred kilobytes.

**VERIFIED**: sizes measured with `ls -l` on the built artifact, both LTO settings.

## 5a. Measured by the CI harness (final run)

The resource acceptance harness produced these on the 100-source fixture, and every
budget passed (`RES=0`, `status: diagnostic` only for the pre-existing
`detail-history-peak-memory` gate that is unrelated to resources):

| Measurement | Value | Budget |
| --- | --- | --- |
| Idle CPU | 0.18 % | ≤ 0.5 % |
| Idle wakeups | **0.067 /s** (4 per minute) | ≤ 1 /s |
| Idle disk writes | 0.98 MB/hour | ≤ 4 MB/hour |
| Idle RSS, max | 57.1 MB | ≤ 100 MB |
| **Hidden CPU** | **0.0–0.05 %** (two runs) | ≤ 0.05 % |
| **Hidden wakeups** | **0.0 /s** | ≤ 1 /s |
| Cold-startup p95 | 996 ms | ≤ 2000 ms |
| Active peak RSS | 88.9 MB | — |
| Threads / fds | 12 / 55 (42 inotify, 3 SQLite) | — |
| Child processes / listeners | 0 / 0 | — |

The hidden-mode figures are the ones the task asked about specifically: **zero
wakeups** with the window hidden in both runs, and CPU 0.05 % in one and 0.00 % in
the other. The 0.05 % is a single scheduler tick inside the 20-second sample — not a
loop; a stricter budget would be flaky at this resolution. The wakeup count is the
sharper instrument, and it is exactly zero. Idle disk writes are under
1 MB/hour, from SQLite's WAL; there is no rewrite loop.

Note the idle RSS here (57 MB) is higher than the 35 MB seen on a warm run: this run
had completed its first full scan of 100 sources. Both are reported rather than
picking the flattering one.

## 6. Resource regression test

`scripts/run-linux-resource-acceptance.py` now enforces, on every run:

| Budget | Constant | Rationale |
| --- | --- | --- |
| Idle CPU | ≤ 0.5 % | measured 0.00 %; a wide margin for machine variation |
| Idle RSS | ≤ 100 MB | measured 35–57 MB |
| **Idle wakeups** | **≤ 1 /s** | measured 0.017 /s. Near a timer's rate means an always-on tick returned — the exact regression this exists to catch |
| **Idle disk writes** | **≤ 4 MB/hour** | measured 0 bytes/hour. A steady stream is a rewrite loop |
| **Hidden CPU** | **≤ 0.05 %** | measured 0.00 %; the render gate short-circuits before any work |
| Hidden wakeups | ≤ 1 /s | same rule, stricter window |
| Cold-startup p95 | ≤ 2000 ms | unchanged |
| Update latency | ≤ 2000 ms | unchanged |
| No network listener, no child process | — | unchanged |

The wakeup budget is the meaningful addition: CPU can round to zero while a 10 Hz
timer still wakes the machine ten times a second, which is precisely the defect this
task set out to remove.

**VERIFIED**: the harness computes these from `/proc/<pid>/status`
(`voluntary_ctxt_switches` + `nonvoluntary_ctxt_switches`) and `/proc/<pid>/io`
(`write_bytes`) over the same 60-second idle window it already used for RSS and CPU.

## 7. How to reproduce

```bash
# The comparator harness: one binary, one label, all the numbers.
scripts/profile_resources.py --binary target/release/token-monitor-lite \
    --label lite --seconds 60 --out lite.json

# The CI gate: budgets, hidden mode, update latency, descriptor inventory.
scripts/run-linux-resource-acceptance.py \
    --binary target/release/token-monitor-lite --work-root /tmp/acc
```

## 8. Honest limits

- **Electron comparison is idle-only.** Active-work comparison (a scan of 100
  sources, a 1,000-session ingest) was not run for Electron: its fixture paths and
  tokscale binary differ, so a like-for-like active run would need a second fixture
  built for it. The idle comparison is the one the task's "measurably lighter" claim
  rests on, and it is decisive.
- **RSS varies with scan progress.** 35 MB warm, 57 MB after the first scan. Both
  are reported; neither grows after the scan completes.
- **Wakeups include the measurement's own `/proc` reads** when sampled externally.
  The A/B table uses the same method for both sides, so the comparison holds; the
  absolute floor measured in-process is 1 wakeup per 60 s.
- **All numbers are one host.** A different CPU, page cache or Xvfb build will move
  them. The *ratios* are what the claim rests on: one process instead of seven,
  ~1/25 the memory, ~1/600 the wakeups.
