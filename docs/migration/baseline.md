# Baseline: measured state of the tree

**Commit measured:** `d7c0286` (`docs(inventory): record the first green macOS
acceptance run`), working tree clean.

**Build host:** `pixvault-vm`, Ubuntu 24.04, x86-64, 4 vCPU, 15.9 GiB.

**Provenance of the measured tree:** Mutagen does not sync `.git`, so the remote
copy cannot be checked with `git rev-parse`. Instead a deterministic digest was
computed over the same 239 source files on both machines:

```
local  D:\Github\token-monitor-lite         files=239  tree_sha256=760faa77bf88020e0127d59cd5c8eee0d22027068d65939d5d77d62c410a8968
remote /home/azureuser/Github/token-monitor-lite  files=239  tree_sha256=760faa77bf88020e0127d59cd5c8eee0d22027068d65939d5d77d62c410a8968
```

Identical. Every number below therefore describes commit `d7c0286`, not some
stale synced copy.

---

## 1. Verification matrix

Commands are the ones README documents. `fmt`, `check`, `clippy` and `test` ran for
both feature sets, so the headless boundary is exercised rather than inferred.

| Step | Command | Headless | Desktop |
| --- | --- | --- | --- |
| fmt | `cargo fmt --all -- --check` | exit 0 | — |
| check | `cargo check --locked <features> --all-targets` | exit 0 | exit 0 |
| clippy | `cargo clippy --locked <features> --all-targets -- -D warnings` | exit 0 | exit 0 |
| test | `cargo test --locked <features> --no-fail-fast` | exit 0 | exit 0 |
| release build | `cargo build --locked <features> --release` | exit 0 | exit 0 |

`<features>` is `--no-default-features` (headless) or `--all-features` (desktop).

**VERIFIED.** No lint, no test and no build failure at `d7c0286` on Linux.

---

## 2. Test counts, and how they compare with the docs

Measured with `cargo test --no-fail-fast` and summed over every
`test result: ok. N passed` line.

| Quantity | Headless | Desktop |
| --- | --- | --- |
| suites (`test result:` lines) | 85 | 86 |
| **passed (summed)** | **1348** | **1348** |
| failed | 0 | 0 |
| ignored | 3 | 3 |
| unique test names | 1287 | 1287 |
| `#[test]` in `tests/` | 1061 | |
| `#[test]` in `src/` | 293 | |

The two configurations are genuinely different runs, not the same output twice:
desktop compiles an extra `src/main.rs` unit-test binary (86 suites vs 85), and
the 36 duplicated test names come from suites present in both.

### Mismatches against README and inventory.md

| Doc claim | Location | Measured | Verdict |
| --- | --- | --- | --- |
| "**268 ordinary tests**" with two credential probes ignored | README:160, inventory:541 | **1348 passed** per configuration; 1287 unique | **Stale by 5x.** The tree has grown by roughly 1000 tests since that record. |
| "**220 ordinary tests**" | inventory:540, README:160 | same | Stale, superseded by the 268 record and by measurement. |
| "**236 ordinary tests**" (Windows) | README:160 | not run here | **UNVERIFIED.** No Windows host was available this session. |
| "97 suites / **2688 passed**" both configurations | inventory:344 | 85 + 86 suites; **2688 is exactly 1348 × 2** | The *total* is arithmetically right but the per-configuration number it implies (1344) is wrong in both directions: each configuration passes 1348. |
| "86 suites" for **headless** | inventory:342 | 85 | Off by one. Desktop is the one with 86. |
| "two intentional credential probes ignored" | README:160, inventory:541 | **three** ignored, only **two** are credential probes | Understated. The third is `probe_a_real_command_code_transcript`. |

---

## 3. Runtime and artefact measurements

Measured with the repository's own harness, not a parallel method:
`scripts/run-linux-acceptance.py gui` first (it generates the fixture *and* drives
the GUI setup flow that populates `--home`), then
`scripts/run-linux-resource-acceptance.py` against that populated home. This is
the same two-step sequence `scripts/remote-core-runner.py` uses for
`-Mode linux-resource`, so the output is directly comparable to the retained
`core-cdrti43e` evidence.

Fixture: 100 configured sources, 1000 canonical sessions, 2784 canonical
observations, 2786 usage observations (`mixed-2026-11-13.4`).

### Thresholds, from `scripts/run-linux-resource-acceptance.py`

| Metric | Limit | Measured at `d7c0286` | Verdict |
| --- | --- | --- | --- |
| cold startup p95 | ≤ 2000 ms | **836 ms** | pass |
| idle CPU | ≤ 0.5 % | **0.2999 %** | pass |
| idle RSS max | ≤ 102400 KiB | **74820 KiB** | pass |
| append (visible) | ≤ 2000 ms | 639 ms | pass |
| burst (visible) | ≤ 2000 ms | 644 ms | pass |
| removal (visible) | ≤ 2000 ms | 464 ms | pass |
| rewrite (visible) | ≤ 2000 ms | 645 ms | pass |
| recovery (visible) | ≤ 2000 ms | 774 ms | pass |
| warm startup | — | median 602.0 ms, p95 614 ms | recorded |
| inventory | — | 55 descriptors, 12 threads, 42 watches | recorded |
| network listeners | 0 | 0 | pass |
| child processes | 0 | 0 | pass |

All thresholds passed. One check is `blocked`, not failed:
`detail-history-peak-memory` → `gate-3-5-views-not-implemented`.

### Comparison with the documented numbers

| Metric | inventory:548 (`core-cdrti43e`) | Measured now | Change |
| --- | --- | --- | --- |
| cold startup p95 | 727 ms | 836 ms | +109 ms |
| warm startup p95 | 630 ms | 614 ms | −16 ms |
| idle RSS max | 45,512 KiB | **74,820 KiB** | **+29,308 KiB (+64 %)** |
| idle CPU | 0.1 % | 0.2999 % | **3× higher** |
| append | 565 ms | 639 ms | +74 ms |
| burst | 716 ms | 644 ms | −72 ms |
| removal | 503 ms | 464 ms | −39 ms |
| rewrite | 531 ms | 645 ms | +114 ms |
| recovery | 702 ms | 774 ms | +72 ms |
| descriptors | 54 | 55 | +1 |
| threads | 11 | 12 | +1 |
| watches | 3 | **42** | **+39** |

Every threshold still passes, so the README's "all approved resource thresholds
passed" remains true. But two movements are large enough to be worth naming
rather than smoothing over:

- **Idle RSS rose 64 %** (45.5 → 74.8 MiB). Still under the 100 MiB limit with
  25 MiB of headroom, but the trend is the wrong direction and the limit is now
  within one dependency of being breached.
- **inotify watches rose 3 → 42.** That is the expected consequence of the
  `inventory:548` measurement having been taken against a lighter fixture, and it
  should be recorded as a fixture difference rather than read as a leak — the
  fixture now configures 100 sources.

Linux-only numbers. They are not comparable to Windows or macOS and do not
substitute for either.

### Artefacts

| Artefact | Bytes | Notes |
| --- | --- | --- |
| `token-monitor-lite` (release, stripped PIE) | **32,881,144** | sha256 `72e9506f8e757e41de44d15e63992809235d37158403f8da1f3ad157379cf239` |
| `token-monitor-lite-agent` | **7,140,728** | sha256 `3d1e883220f88cc59d6eb79c0f3f70a71ef7bcbacc1ce6fd76534823645dc636` |

`file` reports it stripped and `readelf -S` finds no `.symtab`. Direct `NEEDED`
entries remain exactly as documented: `libdbus-1.so.3`, `libfontconfig.so.1`,
`libgcc_s.so.1`, `libm.so.6`, `libc.so.6`, `ld-linux-x86-64.so.2` — no
`libzstd`, no `libsqlite3`, no GTK.

**Binary size contradicts README:164**, which states 25,422,072 bytes (the
`core-cdrti43e` artefact). Measured now: 32,881,144 bytes, **+7,459,072 (+29 %)**.
The README numbers are a retained historical receipt, not a current description.

---

## 4. Stale or contradictory documentation

Ordered by how likely each is to mislead.

1. **Test counts are stale by ~5x.** README:160 and inventory:540–541 say 220 and
   268 ordinary tests; the tree passes **1348** per configuration. Any statement
   that the test suite "has 268 tests" is wrong at `d7c0286`.

2. **inventory:344 claims "2688 passed" for "both configurations".** Literally
   that is 1348 × 2 and true, but read as a per-configuration figure it is wrong:
   each configuration passes 1348, not 1344. The framing invites a false reading.

3. **inventory:342 says the headless run has 86 suites.** It has 85; the desktop
   run is the one with 86 (the extra `src/main.rs` binary).

4. **"two intentional credential probes ignored" is understated.** Three tests are
   ignored. Two are credential probes; the third,
   `probe_a_real_command_code_transcript`, reads a real transcript from the host.

5. **README:164's 25,422,072-byte binary is obsolete.** Measured 32,881,144
   (+29 %). The `.deb` figure of 10,033,476 bytes at inventory:394 was built
   against that older binary and is likewise a historical receipt.

6. **README contradicts itself on exports.** Line 14 describes data export as
   implemented, with byte-exact goldens, a shared writer and auto-export cadence.
   Line 54 lists "exports" among "Not yet implemented". `src/export/` and
   `tests/export_golden.rs` exist, so line 54 is the stale one.

7. **README contradicts itself on tray.** Line 54 lists "tray/dock/platform
   surfaces" as unfinished. `Cargo.toml` enables Slint's `system-tray`,
   `src/tray.rs` exists (302 lines) and `ui/app.slint` exposes
   `tray-capable` / `settings-close-to-tray`. At runtime the tray does initialise
   and fails only because the headless host has no
   `org.kde.StatusNotifierWatcher`. "Unfinished" may still be the honest word,
   but the reason is not "absent".

8. **inventory:393 says `nm` finds 0 `rfd` symbols.** Reproduced: `nm` finds 0
   (the binary is stripped, so it has no `.symtab`). But `nm -D` finds 1 — and it
   is `dirfd@GLIBC`, a libc symbol, not `rfd`. The claim is true for the wrong
   reason; a stripped binary could not prove absence this way.

9. **The harness itself is broken on every timeout path.**
   `scripts/run-linux-acceptance.py::_wait_for` interpolates `_visible_text(env)`
   but `env` is not a parameter of that function, so any timeout raises
   `NameError: name 'env' is not defined` instead of the intended diagnostic.
   Observed directly twice this session. This makes a failing GUI run report a
   Python bug rather than what the window showed — which is exactly the
   information the message was written to provide.

10. **The documented resource procedure is not discoverable from the command
    line.** `run-linux-resource-acceptance.py --help` does not say that `--home`
    must be pre-populated by `run-linux-acceptance.py gui` first. Running it
    directly against an empty home makes the app configure zero sources and the
    wait times out. Both `--work-root` values must also not pre-exist. This cost
    three failed runs to work out; the two-step ordering lives only inside
    `remote-core-runner.py`.

11. **macOS acceptance is still listed as open at inventory:552** while the
    README and the top of the same inventory now record the first green run. The
    line predates the fix and was not reconciled.

---

## What was not run

- **Windows** (README's 236-test figure, MSVC installer, ACL/long-path). No
  Windows host was reachable; `wyse` and `anuj` accepted an SSH connection but
  their shell echoed the command instead of executing it.
- **macOS** locally. Verified in CI instead — see the macOS section of
  `inventory.md`; not re-run here.
- **`cargo deny` / `cargo audit`.** Not installed, no `deny.toml` in the tree.
- **Live provider endpoints.** Not contacted, per standing rule; the resource
  and GUI harnesses replay fixtures only.

## Reproducing

```bash
export PATH="$HOME/.cargo/bin:$PATH"
cargo fmt --all -- --check
cargo clippy --locked --no-default-features --all-targets -- -D warnings
cargo clippy --locked --all-features        --all-targets -- -D warnings
cargo test   --locked --no-default-features --no-fail-fast
cargo test   --locked --all-features        --no-fail-fast
cargo build  --locked --no-default-features --release
cargo build  --locked --all-features        --release

python3 scripts/run-linux-acceptance.py gui \
  --binary target/release/token-monitor-lite \
  --work-root /tmp/setup --report /tmp/gui-report.json \
  --source-snapshot-sha256 <sha256>
python3 scripts/run-linux-resource-acceptance.py \
  --binary target/release/token-monitor-lite \
  --home /tmp/setup/fixture/home --fixture-root /tmp/setup/fixture \
  --work-root /tmp/resource --report /tmp/resource-report.json \
  --source-snapshot-sha256 <sha256>
```
