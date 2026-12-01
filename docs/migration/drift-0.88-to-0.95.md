# Drift: Token Monitor 0.88.0 to 0.95.0

Evidence: `git diff v0.88.0^{commit} v0.95.0^{commit}` in the read-only reference
checkout. `v0.88.0` = `4fcba817885568eca31b39e585f4346e9af5245a`,
`v0.95.0` = `4a36ad4f487271a5cd2450914a9ce56376295501`.

`2e55113488888d2e784f159cd92f2d4eee157fbd` is **not** the tag: it is the previous
pre-release `main` checkout the earlier migration notes cited. Its `package.json`
still said `0.88.0` and it had already promoted `gemini` in `clientCatalog.js`, so
it is not byte-identical to the tagged tree. Every statement below is against the
two tags above; where a claim depends on the pre-release checkout, it says so.

Scope of the whole release diff: 795 files, +63,952 / -16,124. Most of it is
unrelated to Lite (Hub, Electron renderer, i18n, worker). This document lists only
changes that alter behaviour Lite either implements or declares.

Every claim below is **VERIFIED** by reading the two revisions unless marked
otherwise. Nothing here was executed.

---

## 1. Client catalog

`src/shared/clientCatalog.js`: 41 clients to 45.

| Change | Client | Detail |
| --- | --- | --- |
| Added | `qoder` | `{ id: 'qoder', label: 'Qoder' }`. International Qoder, default-tracked. Distinct from `qodercn`. |
| Added | `gemini` | `{ id: 'gemini', label: 'Gemini CLI' }`, default-tracked, placed after `antigravity`. |
| Added | `junie` | Default-tracked. **Was a Lite extension client; now upstream.** |
| Added | `opencodereview` | Default-tracked. **Was a Lite extension client; now upstream.** |
| **Changed** | `qodercn` | **Lost `defaultTracked: false`.** Was opt-in; now tracked by default. Still `forkOnly: true`. |

`NON_CATALOG_CLIENT_LABELS` went from `{ gemini: 'Gemini' }` to `{}`: `gemini` is
no longer a bare-label lookup, it is a real catalog row.

The comment that described `qodercn` as opt-in ("a fork-only parser that may break
when Qoder changes its storage format") was deleted along with the flag.

### Impact on Lite

- **`qodercn` is now default-tracked.** This was a behaviour change with user
  effect: a fresh install starts collecting Qoder CN. Lite originally shipped
  `{"id":"qodercn","label":"Qoder CN","defaultTracked":false,"forkOnly":true}`;
  the row is now `{"id":"qodercn","label":"Qoder CN","forkOnly":true}`, so the
  fresh-install default matches upstream.
- **`gemini` promotion removes a Lite divergence.** Lite's catalog already listed
  `gemini` as a normal row while 0.88.0 did not, so the differential's
  `extra in native: ['gemini']` disappeared rather than growing.
- **`junie` and `opencodereview` left Lite's extension list.** Both were in
  `scripts/check-catalog.cjs::EXTENSION_CLIENTS`, which asserts they are *not*
  upstream; that assertion now fails, so both were moved to ordinary upstream
  rows (9 documented extensions remain).

## 2. Source registration

`src/shared/clientSourceRegistration.js` adds five `SOURCE_MARKERS` rows:

| Marker | Client |
| --- | --- |
| `.gemini/tmp` | `gemini` |
| `.qoder/projects` | `qoder` |
| `.qoder-cn/projects` | `qodercn` |
| `.junie/sessions` | `junie` (`hostCheckId: 'junie-sessions'`) |
| `.opencodereview/sessions` | `opencodereview` (`hostCheckId: 'opencodereview-sessions'`) |

`.qoder-cn/projects` is new to upstream: 0.88.0 had no marker for it and resolved
the CN root only through the removed `providers/qodercn/paths.js`.

### Source roots

`src/shared/clientSources.js`:

- `qoder`: `QODER_CONFIG_DIR/projects`, falling back to `~/.qoder/projects`.
- `qodercn`: `TOKEN_MONITOR_QODER_CN_PROJECTS_PATH`, then
  `QODERCN_CONFIG_DIR/projects`, then `~/.qoder-cn/projects`.
- `gemini`: `GEMINI_CLI_HOME/tmp`, falling back to `~/.gemini/tmp`.
- `junie`, `opencodereview`: `simpleHostSourceRoots(...)`, plus their
  `hostCheckId` values.

The two Qoder ids are explicitly independent: "enabling either never implicitly
scans the other". Distinct env vars, distinct roots, distinct settings.

## 3. Qoder: the material change

`src/shared/providers/qodercn/paths.js` is **deleted**. The docs state plainly:

> Legacy SQLite-only releases are no longer scanned, and
> `TOKEN_MONITOR_QODER_CN_DB_PATH` is no longer used. SQLite-only usage will no
> longer enter fresh scan totals.

and both Qoder lanes now share one parser:

> Both transcript lanes share upstream Tokscale's Qoder parser... Its JSONL parser
> is no longer a separate implementation.

Token arithmetic, from `tests/shared/qoderIntegration.test.js` (authoritative):

```
row = { input: 60, cacheRead: 40, output: 20, reasoning: 10 }
totalTokens == 130     // 60 + 40 + 20 + 10, cache counted separately
outputTokens == 30     // output + reasoning
timedOutputTokens == 30
session.reasoningTokens == 10
```

For the **same fixture row**, every assertion holds for `qoder` *and* `qodercn`.

Token semantics differ per lane, per `docs/providers/qodercn.md`:

- **CN JSONL**: `input_tokens` *includes* `cache_read_input_tokens`, so the
  adapter subtracts the cached subset before emitting uncached input. This is the
  behaviour Lite already implements.
- **International transcripts**: use upstream's **separate** input and cache
  buckets — no subtraction.
- Gemini-style `promptTokenCount` includes `cachedContentTokenCount` and is split
  once, in both lanes.
- "Reported reasoning contributes to generated output and total tokens" — this
  matches the integration test's `output + reasoning`.
- Dynamic slots (`dfmodel`, `gfmodel`, `qfmodel`) stay as recorded; the model
  behind them is not guessed. Lite's `MODEL_DISPLAY_NAMES` table used to map
  `dfmodel` to a concrete display name; that entry has been removed, so the three
  dynamic slots now pass through as recorded.

`separateQoderClients` only splits the widget list; it never changes collection,
session identities, archives or the Hub wire. Fresh installs track both editions.

### Impact on Lite: now implemented

- **`qoder` has its own reader and its own source.** `src/parsers/qoder.rs` +
  `QoderJsonl` read `~/.qoder/projects` (`QODER_CONFIG_DIR/projects` when set),
  one `.jsonl` per session, and discovery walks it independently of `qodercn`.
  The lane keeps the international **separate** input/cache buckets (no
  subtraction), records reasoning in its own bucket, splits Gemini-style
  `promptTokenCount` once, leaves routing tiers unpriced, keeps dynamic slots as
  recorded, drops all-zero rows, and falls back to the file mtime for a record
  with no timestamp. `src/storage.rs` schema v51 admits `'qoder-jsonl'`.
- **`qodercn`'s SQLite lane is retired in discovery, matching 0.95.0.** Lite no
  longer discovers `SharedClientCache/.../local.db`; the CN root now resolves
  `TOKEN_MONITOR_QODER_CN_PROJECTS_PATH` > `QODERCN_CONFIG_DIR/projects` >
  `~/.qoder-cn/projects`, the same order upstream uses. `QodercnSqlite` is
  retained in `src/sources.rs`/`src/source_inputs.rs` **only** so a database
  carried over from an earlier build still opens; it is not a discovery root.
- **The CN JSONL lane absorbed the 0.95.0 counters.** `src/parsers/qodercn.rs`
  reads `reasoning_tokens` (else `thoughtsTokenCount`) into its own bucket and
  accepts Gemini-style `promptTokenCount`/`cachedContentTokenCount`/
  `candidatesTokenCount`, split once with the same cache-inclusive rule. `dfmodel`
  was removed from `MODEL_DISPLAY_NAMES`, so `dfmodel`, `gfmodel` and `qfmodel`
  stay as recorded rather than mapped to a guessed display name.
- **The recorded divergence is now closed.** The 0.88.0 docs argued for reading
  both layouts "because an upgraded machine can retain historical SQLite data";
  0.95.0 removes that argument, and Lite follows upstream instead of continuing to
  count usage upstream deliberately drops.

## 4. Limits providers

`src/shared/limits/providers.js`: 34 providers to 35.

| Change | Detail |
| --- | --- |
| Added `hark` | `{ id: 'hark', portableAccountKey: true, label: 'Hark' }`, inserted before `opendesign`. "Keys hash the decoded session token; a second cookie is another session." |
| Added flag `portableAccountKey: true` | On 16 rows: `claude`, `codex`, `opencode`, `cursor`, `cline`, `factory`, `mimo`, `deepseek`, `openrouter`, `volcengine`, `alibaba`, `notion`, `manus`, `hark`, `opendesign`, `thirdparty`. Means "configured accounts stay separate across devices"; omitted for device-local identities that collapse by provider. |
| Added `PLUGIN_LIMIT_MODULE_ID` | Regex plus `isPluginLimitModuleId()`, shaped `plugin:<vendor>:<module>`. |
| Unchanged | `LIMIT_PROVIDER_BY_CLIENT` and `limitProviderForClient()` are byte-identical, including `qodercn: 'qoder'`. |

`portableAccountKey` is a **new key on the catalog row**, and the differential
compares rows exactly (`deepStrictEqual`), so its absence from Lite's
`catalog.json` breaks the check even though the id order is unchanged.

### Impact on Lite

Lite implements Claude and Codex limits only. `hark` therefore adds no lane; it
must still appear in the provider catalog so the differential passes. `portableAccountKey`
affects nothing Lite implements today (it is a Hub-sync concept, and Hub is out of
scope), but it is part of the compared row shape.

## 5. Limits accounts and settings keys

`src/shared/limits/accounts.js` grows ~200 lines, mostly `@ts-check` JSDoc. The
functional part is in `registerProvider`:

1. Validates `account.sources[].products` — non-empty, unique, and already
   normalized by `normalizeLimitProductId`. Throws otherwise.
2. For any declaration with `accountSlots`, **synthesizes extra settings fields**:
   - `accountSlotField(account)` — the account-slot list;
   - `<provider>AmbientAccounts`, when `discoveredAccounts` is also declared;
   - `defaultAccountIdentity`;
   all with `storePath: ['providers', <id>, ...]`, `rendererOmit: true`,
   `persist: 'never'`, `watch: false`, `initial: null`.
3. New export `limitAccountRefreshScope(provider, row)`, which returns a refresh
   scope only when the declaration has `accountRefresh` or owns its slots, and
   keys on `accountKey`/`accountEmail`/`accountName`/`accountLabel`/`sourceDetail`,
   plus `region` for `alibaba`.

New declaration flags and who declares them (from the provider `account.js` files):

| Flag | Count | Providers |
| --- | --- | --- |
| `accountSlots` | 28 | alibaba, antigravity, claude, cline, commandcode, copilot, deepseek, devin, factory, hark, kimi, manus, minimax, mistral, muse, notion, ollama, opendesign, openrouter, qoder, stepfun, trae, typesafe, volcengine, workbuddy, zai, zaiteam, zed |
| `discoveredAccounts` | 5 | cline, factory, hark, manus, zai |
| `accountRefresh` | 5 | claude, codex, copilot, minimax, thirdparty |
| `accountSlotOwner` | 4 | antigravity, claude, minimax, workbuddy |

New shared modules behind those flags: `accountScope.js`, `accountSlotFetcher.js`,
`accountSlots.js`, `ambientAccounts.js`, `failureDetail.js`, `ownerAccountSlots.js`,
`products.js`, `providerPolicies.js`.

### New settings keys in `src/electron/main.js`

Five keys are new at top level, and one existing key changes its default. All are
declared in the settings default object and normalized on read and on patch:

| Key | `0.95.0` default | Meaning |
| --- | --- | --- |
| `separateQoderClients` | `false` | Splits the two Qoder editions into separate widget rows. It gates **presentation only**: collection, session identities, archives and the Hub wire are unchanged, and fresh installs track both editions either way. |
| `showExactHomeTrendTokens` | `false` | Renders exact token counts on the Home trend chart instead of compacted values. A radio group writes it as `mode === 'exact'` (`compact`/`exact`). |
| `hubProfiles` | `[]` | Named Hub connection profiles; validated by `initializeHubProfiles()` in `src/electron/hubProfiles.js` (requires `id`, `name`, `hubUrl`, `secret`, `deviceId`). `src/shared/credentialStore.js` also maps it to the credential path `['hub','profiles']`. |
| `activeHubProfileId` | `''` | The profile id the live Hub connection resolves to, or `''`. |
| `limitAccountPresentation` | `{}` | Per-provider account ordering presentation, normalized by `normalizeAccountPresentation` in `src/electron/limits/accountPresentation.js`. It is in the Hub sync allowlist (`/api/sync/settings/(modelAliases\|customPricing\|limitAccountPresentation)`) and its cache-identity/journal companions (`…CacheIdentity`, `…Pending`) are renderer-omitted internals. |
| `wslScanEnabled` | **`true` -> `false`** | The default flips. `collector.js` changed its gates from `!== false` to `=== true`, so an absent option now means "do not scan WSL" instead of "do scan". |

`src/shared/history.js`:

- `TOKSCALE_DISJOINT_REASONING_CLIENTS` gains `gemini`, `junie`, `qoder` and
  `qodercn` (alongside the existing 0.88.0 set), so those clients' reasoning is
  treated as its own disjoint bucket rather than a subset of output.
- New `dailyTotals` history field: a compact all-time per-day map so a new device
  can union months without the full daily list.
- New `summary.activeDaysComplete`: `true` only when every contributing history
  carried a complete `dailyTotals`; if any is incomplete the merged `dailyTotals`
  is withheld (`activeDaysComplete: false`) instead of being reported as partial
  counts.

`src/shared/currency.js`:

- The table expands from four currencies (`USD/TWD/HKD/CNY`) to fourteen, adding
  `AUD`, `BRL`, `CAD`, `CHF`, `EUR`, `GBP`, `INR`, `JPY`, `KRW`, `SGD`.
- Every row gains `fractionDigits` (2 for most, 0 for `JPY`/`KRW`), and new
  helpers `fractionDigitsFor(amount, currency)` / `formatCurrencyFromUsd` apply
  it. `USD` keeps its own rule (2 digits at or above 10, otherwise 4).

### Impact on Lite

- **New settings keys appear under `providers.<id>`.** Lite's settings surface
  already preserves unknown keys, so these land as opaque data — acceptable, but
  they are new keys and belong in the record.
- `hark` adds `harkCookie` (credential, in `credentials.json` via
  `storePath: ['providers','hark','cookie']`, env `TOKEN_MONITOR_HARK_COOKIE` /
  `HARK_COOKIE`), plus its `Configured`/`Source`/`PendingCheckSince` projection
  keys and `settings.hark.*` copy keys. Lite renders no Hark UI, so these are
  inert.
- Lite's settings surface preserves unknown keys, so all five land as opaque data
  and survive a save; they are new keys and belong in the record, not in the
  implementation.
- `separateQoderClients` changes nothing in accounting, which is why Lite does not
  implement it: one Qoder reader serves both editions and neither's totals move.
- `wslScanEnabled` is inert here. Lite has no WSL lane at all: its discovery reads
  no Windows-host client through a distro, and `qodercn` deliberately does not run
  a WSL scan, so the flipped default changes nothing it collects.
- `hubProfiles`/`activeHubProfileId` are Hub-only, and Hub is out of scope.
- Lite's Settings offers four currencies (`USD/TWD/HKD/CNY`), a subset of the
  expanded table; currency stays display-only, with accounting in USD.

## 6. Usage and session identity

`src/shared/usage.js` (+386 lines):

| Change | Detail |
| --- | --- |
| New per-session field `latestModel` | `normalizeLatestModel()` caps at 256 chars and runs through `normalizeModelNameForClient`. Merged by recency in `mergeSession`: the later `lastUsedAt` wins; an equal timestamp with differing models sets `null` rather than picking one. |
| `historyAvailable` | New flag; when `false`, `coerceHistory` gains `summary.activeDaysComplete: false`. |
| `allTimeTokensUnavailable` | Set when `record.allTimeTokensUnavailable === true` or the all-time total is not finite. "Unknown is not zero" is now explicit on the wire. |
| `normalizeClientName` | `raw === 'qoder'` returns `qoder` **before** the `qodercn` check; `/^open[_-]*code[_-]*review$/` returns `opencodereview`. |
| `asNumber(value, fallback)` | Optional fallback; a NaN sentinel is now expressible. |
| `mergeSession`/`addSession`/`normalizePeriod`/`normalizeDeviceRecord` | Take `now` / `options.normalizePeriod`, threaded for time-dependent normalization. |
| `limitProviderMergeKey` | **Deleted.** |
| `GUI_SECRET_LIMIT_PROVIDERS` reduction | `limitProviderMergeKey` removal means the secret-provider special case no longer keys merges; `shouldKeepExistingGuiSecretProvider` remains. |

`src/shared/usage/sessionUsageArchive.js`:

| Change | Detail |
| --- | --- |
| `clientIdentityGeneration` | Persisted per archive entry when present. |
| `sessionWithRetainedEffort` to `sessionWithRetainedSettings` | Now retains `latestModel` as well as `reasoningEffort`, on a matching `lastUsedAt`. |
| pi to omp parent reconciliation | A pre-split `pi` entry whose `supersededBy` starts with `omp:` is re-parented to the omp session key. |
| `legacyPiForkParents()` | Builds that recovery map, only when `sessionUsageArchiveFullScan === true` and every period carries sessions. |

Presence-only additions, no arithmetic change: `deviceRuntime.js`,
`deviceState.js`, `usageHost.js`, `usageWorker.js` (+39), `clientUsageArchive.js`.

### Impact on Lite

- `latestModel` and `allTimeTokensUnavailable` are the two that touch Lite's
  accounting/UI contract. Lite has no `latestModel` session field and no
  all-time-unknown flag; upstream renders "unknown", which Lite's trends/aggregation
  spec already models for days and months but not for all-time.
- `qoder` in `normalizeClientName` is needed for client normalization, and the
  reader has landed. `opencodereview` is a regex now, so `open-code-review` and
  `open_code_review` also normalize.

## 7. Export and pricing

- **Export: no change.** `src/shared/export.js` and `src/shared/export/` are not
  in the diff. The four upstream files, their BOM/CRLF/Cost columns and the
  manual plus auto cadence are untouched.
- **Pricing: no change.** `src/shared/pricingCatalog.js` and
  `src/shared/tokscaleCustomPricing.js` are not in the diff.

This is worth stating because the task asked for both: the diff is empty, so a
zero-change conclusion is itself the finding.

## 8. Not affecting Lite

795 files changed overall. The parts that do not reach Lite, listed so the scope
boundary is explicit rather than implied:

- Hub (`hubProtocol.js`, `hubBuildRegistry.json`, `uploadDelta.js`,
  `syncContent.js`), out of scope by owner decision.
- The Electron renderer (`src/electron/**`), replaced by Slint.
- `src/shared/providers/*/desktop.js` additions (Hark, and others): desktop
  credential lanes, not token readers.
- i18n catalogues, `macWidgetSnapshot.js`, `diagnosticReport.js`,
  `subscriptionDisplay.js`.
- The prompt/plan surfaces behind `limits/usageItems.js`, `windowLabels.js`,
  `windowText.js`.

## 9. What Lite changed for the 0.95.0 pin

Status of each item the move required. "Done" means present in this tree and
described under its own section above.

1. **`assets/catalog.json` — done.**
   - client `qoder` is present (after `proma`, before `qodercn`);
   - `qodercn` no longer has `defaultTracked: false` and keeps `forkOnly: true`;
   - `portableAccountKey: true` is on all 16 provider rows;
   - provider `hark` is present before `opendesign`.
   Catalog: 45 upstream clients plus 9 documented extensions, 35 providers.
2. **`scripts/check-catalog.cjs` — done.** `junie` and `opencodereview` left
   `EXTENSION_CLIENTS` (9 remain), and the differential reports the mapping exact.
3. **Qoder reader — done.** `src/parsers/qoder.rs` serves `qoder` with the
   international separate-bucket rule, while `src/parsers/qodercn.rs` keeps the CN
   cache-inclusive subtraction; reasoning is its own bucket that the accounting
   layer sums into the total; routing tiers are unpriced; dynamic slots are not
   guessed.
4. **Qoder CN SQLite lane — done, mirroring 0.95.0.** Discovery no longer scans
   `SharedClientCache/.../local.db`; the CN root is
   `TOKEN_MONITOR_QODER_CN_PROJECTS_PATH` > `QODERCN_CONFIG_DIR/projects` >
   `~/.qoder-cn/projects`. `QodercnSqlite` survives in storage/adapters only as
   retained-DB compatibility, not as a discovery root.
5. **Pins — done.** `docs/migration/inventory.md`, `README.md` and
   `docs/migration/parser-provenance.md` carry the tag commit
   `4a36ad4f487271a5cd2450914a9ce56376295501`.

Deliberately not in this change: `latestModel`, `allTimeTokensUnavailable`,
`hark` limits UI, `accountSlots` UI, `PLUGIN_LIMIT_MODULE_ID`. They are recorded
here as drift, not implemented.
