# Limits specification — framework and the thirty-five implemented providers

Scope: the **limits** lane only — provider quota windows, their status, and the
scheduling rules around them. Token accounting is a separate subsystem
(`docs/migration/reader-contracts.md`); nothing here changes it.

Provider scope: **thirty-five** providers are implemented and registered, in
catalog order — `claude`, `codex`, `opencode`, `cursor`, `antigravity`, `cline`,
`factory`, `kimi`, `grok`, `copilot`, `zed`, `commandcode`, `mimo`, `muse`, `zai`,
`zaiteam`, `kiro`, `workbuddy`, `qoder`, `deepseek`, `devin`, `minimax`,
`mistral`, `typesafe`, `openrouter`, `volcengine`, `ollama`, `trae`, `alibaba`,
`stepfun`, `notion`, `manus`, `hark`, `opendesign`, `thirdparty`. §1.4, §1.5 and
§2.5 describe the two original OAuth lanes; §2.6.1–§2.6.8 specify the first
eight key/web lanes, §2.6.10 the twelve added after them, §2.6.11 the thirteen
after those, and §2.7 the UI wiring. Nothing below claims a live provider run;
every upstream endpoint and response shape is **ASSUMED** until a human approves
one run with a real account.

Read from the pinned reference at `token-monitor/`:
`src/shared/limits/{core,collector,providers,accounts,retryPolicy,resetBoundary,runtime}.js`,
`src/shared/limits/providerHelpers.js`, `src/shared/probeDeadline.js`,
`src/shared/providers/claude/{account,limits}.js`,
`src/shared/providers/codex/{account,limits}.js`, and for the eight key/web lanes
each provider's `src/shared/providers/<id>/{account,limits}.js`
(`deepseek`, `minimax`, `mistral`, `openrouter`, `stepfun`, `volcengine`, `zai`,
`zaiteam`).

Every claim carries an evidence label:

- **VERIFIED** — read from the pinned reference revision above, or produced by a
  command in this repository.
- **ASSUMED** — designed from the reference but not observed. Network behaviour
  is **ASSUMED** by default per the task rule: no live call is made until a
  human approves one run with a real account.

## 1. What the reference actually models

### 1.1 Status vocabulary

`core.js` declares exactly these statuses, and nothing else:

```
ok | disabled | notConfigured | unauthorized | rateLimited | sourceRateLimited | unavailable | error
```

`runtime.js` additionally recognises **`timeout`** internally: `ProbeTimeoutError`
sets `status = 'timeout'` (`probeDeadline.js`), and `TRANSIENT_STATUSES` includes
it. So `timeout` is a real wire value even though `core.js`'s `VALID_STATUSES`
omits it — the two lists disagree in the reference. **VERIFIED**.

Two deliberate differences from our task wording:

- The task names a `throttled` state. The reference has no `throttled`; it splits
  throttling into `rateLimited` (a provider-wide limit) and `sourceRateLimited`
  (one lane of a provider). We keep the reference split — collapsing them would
  lose which limit applies.
- The task names a `stale` state. The reference has no row status `stale`; it
  derives staleness from age (`isProviderStale`, `aggregateLimits`) and marks a
  retained row `unavailable` while keeping its old `updatedAt` and windows
  (`runtime.js` `applyAttempt`, lines 539–550). We therefore keep `stale` as a
  *derived* flag on our own row, not as a wire status.

### 1.2 Sources and window kinds

`normalizeSource` accepts `oauth | cli | web | rpc | local | api`; window
`source` is narrower: `web | local` only. Window kinds are ordered
`session, daily, weekly, billing` (`WINDOW_ORDER`). Boundary kind is
`reset | expiry | mixed`. **VERIFIED**.

### 1.3 Provider row shape

`normalizeLimitProvider` produces: `provider`, `accountKey`, `accountLabel`,
`planLabel`, `accountName`, `accountEmail`, `workspaceKind`, `status`, `source`,
`sourceDetail`, `updatedAt`, `windows[]`, `balanceUsd`, `balance`, `resetCredits`,
`region`, plus conditional `adapterId`, `relatedAccountKey`, `webAccountKey`,
`accountKeyAliases`, `actionRequired`, `usageSummary`. **VERIFIED**.

Each window: `kind`, `metric` (`credits | spend`), `source`, `limitId`,
`boundaryKind`, `additional`, `label`, `used`, `limit`, `remaining`,
`usedPercent`, `remainingPercent`, `resetsAt`, `windowMinutes`,
`resetDescription`, `detail`, `currency`, `showMeter`. **VERIFIED**.

`usedPercent` is derived by `percentFromWindow` from `used`/`limit` when not
given explicitly; `remainingPercent = 100 - usedPercent`. A missing quota reads
as `null`, never as `0` (`numberOrNull`). **VERIFIED**.

### 1.4 Claude lanes

`claude/account.js` declares two credential-bearing surfaces and one setting:
`claudeManagedAccounts` (managed, `persist: 'never'`), `claudeWebCookie`
(credential, `storePath: ['providers','claude','webCookie']`, env fallback
`CLAUDE_WEB_COOKIE`), and `claudeWebOrganizationId`. **VERIFIED**.

`fetchClaudeLimits` precedence, in order (**VERIFIED**, `claude/limits.js`
1481–1558):

1. A configured **Web cookie wins outright** — `fetchClaudeWebLimits`.
2. Otherwise local **OAuth credentials** (`readClaudeCredentials`): proactive
   refresh only when *not* macOS and within `CLAUDE_REFRESH_LEEWAY_MS` (5 min),
   then `GET /api/oauth/usage` (`CLAUDE_USAGE_URL`); on `unauthorized` it
   refreshes once and retries — the only reactive retry.
3. On failure it may fall back to the **Claude CLI** (`claude — usage text`)
   when `claudeCliFallbackEnabled !== false` and the error is one
   `shouldTryClaudeCliFallback` allows, and only if the CLI is authenticated.

Window mapping from the OAuth usage payload (`mapClaudeUsageToProvider`):
`five_hour` → `session`, `seven_day` → `weekly`, a `weekly_scoped` `limits[]`
entry named "Fable" → one extra `weekly` (a promo that self-removes),
and usage credits → one `billing` window with `metric: 'spend'` **when and only
when** the enable flags say credits are on (`spend.enabled` or
`extra_usage.is_enabled`) — never merely because a number exists. `spend` wins
over `extra_usage` because its units are self-describing
(`{amount_minor, currency, exponent}`). `spend.percent` is deliberately **not**
forwarded: it reports 0 rather than null when unlimited, which would paint a 0 %
meter over real spending. **VERIFIED**.

The CLI lane reports *percent left*, so `cliWindow` converts with
`100 - percentLeft`, clamped to 0..100, and carries `resetDescription` text plus
`windowMinutes` (session 300, weekly 10080). **VERIFIED**.

Reset credits come from the `cedar_ember` block; spent grants
(`resets_left <= 0`) and expired ones (`ends_at` past) are dropped — counting
them would promise a reset the account cannot use. **VERIFIED**.

### 1.5 Codex lanes

`codex/account.js` declares only `codexManagedAccounts`. **VERIFIED**.

`readCodexUsageOrRpc` prefers the **OAuth** usage endpoint
(`chatgpt.com/backend-api`, base URL overridable by `chatgpt_base_url` in
`config.toml`) and falls back to the **app-server RPC** only when the OAuth error
is `notConfigured`/`unauthorized` or a transient fallback is allowed. A missing
`auth.json` is `notConfigured`; an `auth.json` without `access_token` is
`unauthorized`. 401/403-with-`forbiddenIsUnauthorized` → `unauthorized`;
429 → `sourceRateLimited`; anything else → `unavailable`
(`providerHelpers.fetchJson`). **VERIFIED**.

Window kinds are derived from duration, not from names
(`codexWindowKind`): 30 days → `billing` (labelled "Monthly"), ≥ 7 days →
`weekly`, ≥ 1 day → `daily`, exactly 5 h → `session`, else `session`; a
`secondary` window with no duration → `weekly`. Named buckets in
`rateLimitsByLimitId` other than `codex` become **`additional: true`** windows
carrying their `limitId` and `limitName` — and only when a canonical quota
exists, so the same numbers are never published twice. **VERIFIED**.

### 1.6 Scheduler rules (`runtime.js`)

**Concurrency**: `DEFAULT_LIMITS_MAX_CONCURRENCY = 3`; `pump()` runs at most
`maxConcurrency` dispatches and one lane never runs two probes at once
(`lane.active`). Queue position is by intent `sequence` (oldest first).
**VERIFIED**.

**Deadline**: every probe runs inside `runWithProbeDeadline`, twice — once in
`collector.probeLimitProvider`'s caller and once around `dispatchIntent`. The
bound is `providerPhysicalBoundMs + PROVIDER_CLEANUP_GRACE_MS` (5 s), where the
physical bound is 120 s scaled by the number of accounts a provider must probe
(`providerPhysicalBoundMs`). A timeout is **not** a provider failure: it aborts
the attempt with `status = 'timeout'`. **VERIFIED**.

**Backoff** (`retryPolicy.js`): failures in
`{timeout, rateLimited, sourceRateLimited, unavailable, error}` are retryable.
`computeRetryDelayMs` uses `Retry-After` when present (bounded to 1 h, plus up to
10 % jitter capped at 5 s), else exponential from 5 s doubling to 5 min, jittered
over the upper half of each cap. **VERIFIED**.

**Reset boundary** (`resetBoundary.js`): after a window resets, a refresh is
scheduled at `resetsAt + 30 s`, with a minimum timer of 5 s and the 32-bit timer
ceiling; attempted keys are pruned when they leave the snapshot. **VERIFIED**.

**Last-good retention** (`applyAttempt`): a successful attempt replaces
`lastGood`; a **transient** failure keeps `lastGood` untouched; a
**non-transient** status (`notConfigured`, `unauthorized`, `disabled`) clears it;
a success that only re-reports some windows keeps the rest **visibly stale** by
downgrading the row to `unavailable`, restoring the previous `updatedAt`, and
carrying the previous balance when a credits window was retained. **VERIFIED**.

**Trigger discipline**: the runtime has no hover, visibility or focus listener.
`refresh()` is driven by an interval, a reset boundary, or an explicit reason;
`COOLDOWN_BYPASS_REASONS` is an allowlist of *state changes* (login, credential
save, account add/remove, settings change), and `burn-rate` is deliberately
absent so it cannot bypass a cooldown. Local writes therefore do not probe
implicitly — a caller must name the reason. **VERIFIED**.

## 2. What we implement

`src/limits/` — one module tree, no HTTP client of its own, no second watcher.

| Module | Contents |
| --- | --- |
| `status.rs` | The status enum, ordering, `is_transient`, parse/format |
| `window.rs` | Window kinds/metrics, `Window`, `used_percent` derivation |
| `provider.rs` | `LimitsProvider` row, normalization, ordering |
| `store.rs` | Last-good retention: the `apply_attempt` rules |
| `retry.rs` | Backoff, `Retry-After` parsing, jitter — deterministic RNG injected |
| `reset_boundary.rs` | Next refresh after a reset |
| `runtime.rs` | Bounded concurrency, deadlines, queue, reasons |
| `providers/mod.rs` | The `LimitProvider` trait, `CredentialLane` (`oauth`/`fixed`), `CredentialReader`, `ProviderProbeSettings`, `ProviderRegistry` (the only place providers are named), and shared normalization helpers (`hash_key`, `status_for_http`, `transport_status`, `credential_error_status`, …) |
| `providers/claude.rs` | Claude: credential lane, endpoint/probe, normalization, recorded fixtures |
| `providers/codex.rs` | Codex: credential lane, endpoint/probe, normalization, recorded fixtures |
| `providers/zai.rs` | Z.ai / GLM: console-key lane, region origin, quota/subscription/balance |
| `providers/zaiteam.rs` | GLM Team: fixed BigModel origin, key + organization + project |
| `providers/deepseek.rs` | DeepSeek: wallet balance and optional console tool spend |
| `providers/minimax.rs` | MiniMax: Token Plan vs wallet, region walk, spend rollups |
| `providers/mistral.rs` | Mistral: web cookie, Flight-stream budgets, credits, Vibe fallback |
| `providers/openrouter.rs` | OpenRouter: named profiles, `/key` limit and `/credits` |
| `providers/volcengine.rs` | Volcengine: Ark key, signed Coding/Agent plan, Ark probe |
| `providers/stepfun.rs` | StepFun: Oasis token, coding/credit plan, single refresh retry |
| `providers/opencode.rs` | OpenCode: Go API key, rolling/weekly/monthly windows |
| `providers/cursor.rs` | Cursor: session cookie, unified/legacy plan shapes |
| `providers/antigravity.rs` | Antigravity: Google OAuth document, refresh, grouped quota buckets |
| `providers/cline.rs` | Cline: read-only ClinePass key, credits and month spend |
| `providers/factory.rs` | Factory Droid: API key, token-rate-limit pools plus the legacy fallback |
| `providers/kimi.rs` | Kimi: Code API key plus optional web token, cadence merge |
| `providers/grok.rs` | Grok: bearer token, gRPC-web protobuf billing |
| `providers/copilot.rs` | GitHub Copilot: OAuth token, premium/chat snapshots, enterprise host |
| `providers/mimo.rs` | Xiaomi MiMo: console cookie, wallet plus Token Plan |
| `providers/kiro.rs` | Kiro: bounded `kiro-cli /usage` report |
| `providers/workbuddy.rs` | WorkBuddy: personal/enterprise credits meter |
| `providers/hark.rs` | Hark: clearer-auth session cookie, daily/pool/per-feature windows |
| `seeding.rs` | `limit_providers_for_detected_clients` and `active_limit_providers`, in upstream catalog order |
| `live_probe.rs` | `--probe-live <provider>`, the `TOKEN_MONITOR_ALLOW_LIVE_PROBE=1` gate, `RedactedProbeReport` |
| `transport.rs` | The one authenticated request (GET/POST), `HttpsTransport` and `RecordedTransport` |
| `collector.rs` | Credential → transport → mapped rows, generation tickets |
| `bridge.rs` | `ProbeSource` adapter and the UI hand-off |
| `scheduler.rs` | Deterministic `Scheduler` plus the blocking `LimitsWorker` |

Each provider is self-contained: the registry holds one entry per module, so
adding a provider is a new module and one registry line, never a growing
`match` somewhere else. A mapper receives an already-fetched payload, performs no
IO, holds no credentials and cannot start a probe — which is what keeps the
mapping layer testable against recorded fixtures.

### 2.1 Decisions that differ from the reference, with reasons

1. **`stale` is derived, not sent.** A row carries `stale: bool` computed from
   `updated_at` age against the configured interval. We do not invent a wire
   status the reference never emits.
2. **`throttled` maps to two statuses.** `rate_limited` and
   `source_rate_limited` are kept apart, as the reference does.
3. **No credential file reading.** The reference reads `~/.claude/.credentials.json`,
   the macOS Keychain, Windows Credential Manager, `$CODEX_HOME/auth.json` and
   `config.toml`. We **do not**: every credential enters through the existing
   `CredentialService` (native `keyring`), and the provider parsers receive an
   already-resolved access token. This is a deliberate narrowing — one credential
   path, no plaintext on disk, nothing to leak in a log.
4. **`claudeWebCookie` becomes a keyring entry**, not a field inside
   `settings.json`. The environment fallback is retained only for tests.
5. **No CLI subprocess probes.** `claude — usage` and the codex app-server RPC are
   out of scope: both spawn processes, and the RPC needs a second live process.
   The OAuth lanes are the ones implemented; a CLI-sourced row is never produced,
   so `claude`/`codex` rows are `oauth` only. The other eight lanes are `api`
   (`zai`, `zaiteam`, `deepseek`, `minimax`, `openrouter`, `volcengine`) or `web`
   (`mistral`, `stepfun`). The same rule removes `zcode`, `arkcli` and the
   MiniMax Code credential-file lanes from those providers.
6. **Node-specific normalizations are omitted** — `opencode` aliases, antigravity
   grouping, `thirdparty` adapters, and each provider's discovery/CLI lane. Ids are
   validated against our catalog so the surface cannot drift from it (see
   `src/catalog.rs`).

### 2.2 Credential rules

- Every secret is a `CredentialMaterial`/`SecretBytes` from `src/credentials.rs`.
- `Debug` on anything holding a secret is redacted; the reference's redacted forms
  are matched.
- No token, cookie, bearer, or email is ever written to a log, an error string, or
  the ledger. Errors carry a status and a stable code only.
- A missing credential is `notConfigured`, never `unauthorized`; the distinction
  is what tells a user to sign in rather than to re-authenticate.

#### 2.2.1 The generation is a ticket, and it is consumed

Discovered while wiring the collector, and it changes the design:
`check_generation` does **not** compare against a fixed current generation. It
**raises** `latest_generation` on every request and refuses anything lower as
`StaleGeneration`. So a read is not free — it consumes the ticket — and the
collector cannot hard-code one.

Consequences, all enforced in code:

- `CredentialTickets` allocates monotonically, shared by the whole lane.
- A probe must never use a constant generation; doing so works once and then
  makes the application's own next write look stale.
- `CredentialService` is now `Clone` over one `Arc` inner, so the application and
  the limits lane share **one** keyring worker thread rather than starting two.
- Secrets leave the service only through `authorize`, a scoped closure; the bytes
  are zeroed afterwards. There is no accessor that returns a secret by value.

### 2.2.2 Retention publishes the last good row

`apply` used to return the bare failure for a transient status, so a throttle
blanked a quota bar that was still valid — precisely what retention exists to
prevent. The retained entry keeps the reading it came from (so a later success
knows what it replaced), and the **published** row carries the failure status and
`stale: true` beside the retained windows. `a_transient_failure_keeps_the_last_good_quota`
pins both halves.

### 2.3 Trigger rules

- Nothing probes on hover, on window focus, or on a local write.
- The only reasons are: `interval`, `reset-boundary`, `manual`, and an explicit
  allowlist of state changes (`login`, `credential-save`, `settings-change`,
  `account-add`, `account-remove`).
- `burn-rate` is explicitly absent from that allowlist, as in the reference.

### 2.4 Fresh-install seeding

`ApplicationService::bootstrap` seeds a provider selection only on a **true fresh
install**: after credential bootstrap, `settings` is absent and there are no
import runs and no pending credential imports. In that state it maps each locally
detected source through `Catalog::provider_for_client`, deduplicates the ids, and
keeps the order of the upstream `assets/catalog.json` `providers` list — not the
order discovery happened to report. A client with no limits provider (`gemini`)
contributes nothing, and several clients that map to one provider (`droid` →
`factory`, `qodercn`/`qoder` → `qoder`) contribute one entry.

The result is written as the single `"limitProviders"` CSV key, and only when at
least one provider was detected; an empty detection writes nothing, so a
first-run install stays at revision 0. Seeding never overwrites an existing
settings file or a configured `limitProviders`, including an explicit empty
`""`: `Preferences::limit_providers` returns `Some(vec![])` for an empty string
and `None` only for an absent or null key, so an existing empty selection stays
empty rather than being refilled.

At startup the `Scheduler` is activated through `active_limit_providers`: an
absent selection keeps every registered provider (the pre-seeding behaviour),
while an explicit selection filters the registered set in registry order and
ignores unknown ids. A saved order therefore can never reorder probes.

### 2.5 Developer live probe (`--probe-live`)

`--probe-live` is a developer command, off by default. It is not run by CI, by
the desktop app, or by any test in this repository. To verify the wire paths
against real accounts, a developer runs it manually:

1. **Have an OAuth token.** Ensure an access token exists in the OS keyring under
   `stable_credential_id("claude-oauth")` and/or
   `stable_credential_id("codex-oauth")`. Nothing in the probe creates one.
2. **Confirm it is off by default.** Without the opt-in,
   `token-monitor-lite-agent --probe-live claude` refuses with exit code 2
   *before* the keyring worker is started or a transport is constructed:
   `live probing is disabled; set TOKEN_MONITOR_ALLOW_LIVE_PROBE=1 to enable
   --probe-live`.
3. **Run with explicit opt-in.** Only the exact value `"1"` enables it (absent,
   `""`, `"0"` and `"true"` all refuse). Add `--json` for machine-readable output.
   - `TOKEN_MONITOR_ALLOW_LIVE_PROBE=1 cargo run --locked --no-default-features --bin token-monitor-lite-agent -- --probe-live claude`
   - `TOKEN_MONITOR_ALLOW_LIVE_PROBE=1 cargo run --locked --no-default-features --bin token-monitor-lite-agent -- --probe-live codex`
4. **Read only the redacted report.** It prints `provider`, `credential_lane`,
   `status`, `source`, `updated_at`, `account: "[redacted]"`, a scrubbed
   `plan_label` (dropped when it looks like an address or a `sk-` key), and the
   normalized `windows` (`kind`, `used_percent`, `used`, `limit`, `resets_at`,
   `window_minutes`). It never prints a token, a credential id, an account email,
   name or key, an HTTP header, or a raw response body.
5. **Record what the run proves.** The §3 rows marked **ASSUMED** — any live
   Claude/Codex endpoint, every §2.6 provider endpoint, the exact wire paths, and
   the real keyring on each OS — stay **ASSUMED** until a developer runs
   `--probe-live <id>` against real accounts and confirms the wire paths, the OS
   keyring lookup and the response status/windows. Only then are those rows
   promoted to **VERIFIED**. `--probe-live` accepts any registered id, so the
   eight §2.6 lanes are exercised the same way.

### 2.6 The eight key and web lanes

Registered in this order after `claude`/`codex` (`REGISTERED` in
`src/limits/providers/mod.rs`, which `src/limits/providers/tests.rs`
`registry_ids_follow_the_upstream_catalog_order` pins against
`assets/catalog.json`): `zai`, `zaiteam`, `deepseek`, `minimax`, `mistral`,
`openrouter`, `volcengine`, `stepfun`.

**Every live endpoint and response shape in §2.6 is ASSUMED.** No request has
been sent to any of these hosts. Each provider's tests replay recorded fixtures
through `RecordedTransport`, and `--probe-live <id>` is the only path that would
touch a real host — gated on `TOKEN_MONITOR_ALLOW_LIVE_PROBE=1` as in §2.5. The
`live_probe.rs` "recorded fixtures" are local payloads, not captures from a
running account.

#### 2.6.0 Rules shared by all eight lanes

- **Credential precedence.** Each lane reads exactly the keyring entries its
  `credential_ids()` names, resolved through `stable_credential_id(logical)`. The
  lane is a `CredentialLane::fixed(id, source, logical_id)` — the id is derived
  from the logical name alone, not `{provider}-{id}` — so the keyring layout stays
  stable across renames. There is **no cross-account fallback**: if a configured
  key/profile fails, that account's row carries the failure and no other account,
  no environment variable and no local file is consulted. A multi-account lane
  (`minimax`, `openrouter`) probes each account independently and returns one row
  per account, so one rejected key never silently borrows another's quota.
- **Request policy.** Every request goes through the single `HttpsTransport`
  (`transport.rs`): the shared agent sets `https_only(true)` and
  `max_redirects(0)`, and `request()` additionally refuses a non-`https://` URL
  before touching the network. A redirect is therefore never followed with a
  credential attached; `mistral` classifies a 3xx as `unauthorized`. Bodies are
  capped at 1 MiB (`MAX_PROBE_BODY_BYTES`). One `ProbeDeadline` per probe;
  `ProbeContext::is_cancelled()` is checked before every request and between
  hops.
- **Identity.** Where a lane can derive one, `account_key` is
  `hash_key(parts)` returning `sha256:<hex>` over NUL-separated parts, which
  never exposes the input. `mistral` and `stepfun` differ deliberately (see their
  entries). An identity known before the request is stamped even on a failed
  attempt, so a rotation or failure keeps the same row.
- **Units and meters.** A window with a cap sets `used_percent` and
  `show_meter = true`; a balance sets `metric = Credits`, a `currency` and
  `show_meter = false`, because a balance has no denominator. An explicitly
  unlimited window sets `detail = "unlimited"` and no meter. `CREDITS` is the
  unit tag used when the provider counts credits rather than cash.
- **Boundaries.** `BoundaryKind` is `Reset`, `Expiry` or `Mixed`; the eight lanes
  below leave it unset, and Home treats unset as `Reset` (§2.7). `Expiry`/`Mixed`
  exist for windows that lapse rather than renew and are exercised by the UI
  projection tests, not claimed by any of these providers.
- **Partial success.** A lane that makes two or more requests reports `Ok` when
  at least one window was produced, and only fails when every lane failed; the
  worse refusal wins (`unauthorized` beats `unavailable`; `source_rate_limited`
  is reported when any sub-request was throttled).
- **Cancellation.** A cancelled probe issues no further request and normally
  reports `unavailable` with the identity it already resolved.
- **Redaction.** No row, `Debug`, `ProviderCredentialEntry` or
  `RedactedProbeReport` carries a token, cookie, bearer string, access key or
  account email. `Debug` on `MinimaxAccount`, `VolcCredentials`,
  `AgentCredentials` prints `[redacted]` for every secret field. Errors carry a
  status only.

#### 2.6.1 `zai` — Z.ai / GLM (console key, source `api`)

- **Credential.** `providers/zai/apiKey`, read as a Bearer key. Missing is
  `notConfigured`, and no request (a configured key never falls back to `zcode`
  discovery or to another account).
- **Origin.** `zai_region(ProviderProbeSettings.zai_api_region)` selects
  `https://api.z.ai` (global, default) or `https://open.bigmodel.cn`
  (`bigmodel-cn`; accepts `cn`/`china`/hostnames). Balance currency follows the
  region: CNY on BigModel, USD on z.ai.
- **Requests.** `GET /api/monitor/usage/quota/limit`, then
  `GET /api/biz/account/query-customer-account-report` for the cash balance, then
  — only when the quota produced usable windows and the probe is not cancelled —
  `GET /api/biz/subscription/list` to enrich the plan label and renew time. A
  revoked key or a no-plan answer never starts the subscription request.
- **Envelope.** HTTP 200 with a body `code` of 401/403 is `unauthorized`
  (`read_zai_body`); any other body code yields no windows but is not an error.
- **Windows.** `TOKENS_LIMIT`/`CREDIT_LIMIT` entries are sorted by
  `unit`/`number` (unit 5 = minutes, 3 = hours, 1 = days, 6 = weeks); one entry
  ≤ 6 h is the `session` "5-hour" window, a second is `weekly`. `TIME_LIMIT` is a
  `billing` "MCP" window that drops `window_minutes` (its unit is a misleading
  one-minute marker), carries `reset_description = "Monthly"`, and falls back to
  the subscription renew time. The balance is an uncapped `Credits` window with
  the region currency.
- **Identity.** `hash_key(["zai", key])`.
- **Fixtures.** `src/limits/providers/zai.rs` (unit tests + `FIXTURES`:
  success / 401 / 429 / malformed).

#### 2.6.2 `zaiteam` — GLM Team (key + org + project, source `api`)

- **Credential.** A compound credential of three keyring entries —
  `providers/zaiTeam/apiKey`, `providers/zaiTeam/organizationId`,
  `providers/zaiTeam/projectId`. All three are required: if any is missing the
  probe is `notConfigured` and **no request** is made, so a partial team identity
  never probes.
- **Origin.** Fixed `https://open.bigmodel.cn` — the team tier exists only on the
  China side, so there is no region selector and `region` is always
  `bigmodel-cn`.
- **Request.** `GET /api/monitor/usage/quota/limit?type=2` with
  `Authorization: Bearer <key>`, `bigmodel-organization: <org>`,
  `bigmodel-project: <project>`. Body-envelope classification and window parsing
  are shared with `zai` (`read_zai_body`, `parse_zai_usage`) so the two cannot
  drift.
- **Windows.** Same session/weekly mapping as `zai`.
- **Identity.** `hash_key(["zaiteam", organization, project])` — **not** the API
  key, so an identity survives a key rotation. `account_label` is the plan name,
  else `"Team"`.
- **Fixtures.** `src/limits/providers/zaiteam.rs` (success / 401 / 429 /
  malformed; missing-org and rotation tests).

#### 2.6.3 `deepseek` — DeepSeek (wallet, source `api`)

- **Credential.** `providers/deepseek/apiKey` (Bearer), plus the optional
  `providers/deepseek/webToken` for the console spend lane. Only the API key can
  start a request; a missing key is `notConfigured` with no request.
- **Requests.** `GET https://api.deepseek.com/user/balance` (`balance_infos`),
  then optionally `GET https://platform.deepseek.com/api/v0/usage/by_api_key/cost`
  for the current-month tool spend, using the normalized web token. The console
  call is skipped on a live probe (a save-time check must not read a
  not-yet-stored session), skipped without a token, and any failure is ignored —
  the balance already stands.
- **`selectFundedRow`.** Rows must carry both `total_balance` and
  `topped_up_balance` and a non-empty currency. The largest funded row wins, USD
  breaking a tie; with no funded row, USD, else the first usable row. Both
  counter spellings are strings on the wire and are parsed as numbers.
- **Units.** The row is one `billing` window, `metric = Credits`, label
  `"Balance"`, `remaining = total_balance`, `currency` from the row, **no meter**
  (a wallet has no cap). `BoundaryKind` is left unset (a balance does not reset).
  `ProviderBalance` carries `amount`/`currency` plus `search_spend`/`fetch_spend`
  when the console answered.
- **Identity.** `hash_key(["deepseek", key])`, stamped before the request so a
  401 still lands on the same account; `account_label = "Pay-as-you-go"`.
- **Fixtures.** `src/limits/providers/deepseek.rs` (success / 401 / 429 /
  malformed, funded-row selection, console spend and its skip modes, redaction).

#### 2.6.4 `minimax` — MiniMax (Token Plan / wallet, source `api`)

- **Credentials.** `providers/minimax/apiKey` (the legacy single key, used as
  profile `"default"`) and `providers/minimax/profiles` (a JSON map of named
  profiles `{apiKey, enabled, billingMode, apiRegion}`). Profiles come first and
  are deduplicated by key fingerprint; a disabled profile still claims its key so
  the legacy key cannot become a second row for the same account. Reserved names
  (`environment`, `__proto__`, `prototype`, `constructor`) and anything looking
  like an address or URL are refused.
- **Billing mode.** `ProviderProbeSettings.minimax_billing_mode`: `"api"` is the
  pay-as-you-go wallet, everything else is the Token Plan.
- **Origin.** `minimax_region_order` walks `api.minimax.io` (`en`) and
  `api.minimaxi.com` (`cn`): an explicit `cn`/`intl` pins one, `auto` tries `en`
  then `cn`, and a remembered region is consulted only for `auto`. Wallet
  currency follows the region (CNY on China, USD elsewhere).
- **Requests.** Wallet: `GET /account/query_balance`, then per-period
  `GET /account/amount` spend rollups (today/week/month/all; a repeated
  month-equals-today range reuses one bill). Token Plan:
  `GET /v1/token_plan/remains`, falling back to the legacy
  `GET /v1/api/openplatform/coding_plan/remains` on a 404/405, an empty body, or
  an auth answer. A foreign-region rejection (HTTP 400 + business 1004) walks to
  the other origin; a transport failure skips straight to the other origin rather
  than repeating the same host. Live probes skip the spend rollups.
- **Windows.** Token Plan: `current_interval_*` → `session` "5h" (300 min),
  `current_weekly_*` → `weekly` (10080 min), both from *remaining* percentages;
  status 3 with a full meter is the API-key "no reading yet" placeholder, not a
  100 % window. Code lane (`parse_minimax_code_plan`, fixture-tested but not
  wired): used/total percentages, status 3 = unlimited (`detail = "unlimited"`,
  no meter), plus a counted "Video" bucket. Wallet: one uncapped `Credits`
  "Balance" window plus `ProviderBalance` `amount`/`currency` and the spend
  rollups (a failed period is `None`, never zero).
- **Identity.** `hash_key(["minimax", api_key])` per account, so each account
  keeps its own row; `account_label` is `"Token Plan"` or `"Pay-as-you-go"`, and
  `region` is the origin that answered.
- **Fixtures.** `src/limits/providers/minimax.rs` (fixtures plus region walk,
  legacy fallback, placeholder, spend rollups, multi-profile independence, code
  plan, redaction).

#### 2.6.5 `mistral` — Mistral (web cookie, source `web`)

- **Credential.** `providers/mistral/cookie`. The pasted value is normalized by
  `mistral_cookie`: one `Cookie:` prefix stripped, every pair validated against
  the RFC 6265 grammar, and at least one `ory_session_*` pair required. Anything
  else — including a control character — is `notConfigured` and makes **no**
  request.
- **Origins.** `https://admin.mistral.ai` for
  `GET /subscription` (HTML) and `GET /api/billing/credits` (JSON). The bounded
  fallback hits `https://console.mistral.ai/api-ui/trpc/billing.vibeUsage`, and
  only when a CSRF token exists and no Vibe window was already found. That console
  request carries a **filtered cookie**: only the `ory_session_*` pair and
  `csrftoken`, never the unrelated cookies the admin host was given.
- **Parsing.** `parse_mistral_subscription` decodes the Next.js Flight stream
  (`self.__next_f.push` chunks), skips length-prefixed Flight text/binary records
  by their declared byte length, and reads `budget.api_budget` /
  `budget.vibe_budget` (`usage_percentage`, `initial_budget`, 3-letter
  `currency`, `reset_at`). Exactly one distinct budget is required.
  `parse_mistral_credits` computes `wallet + credit_notes - ongoing_usage` with a
  validated currency. `parse_mistral_vibe` reads the trpc `usage_percentage`.
- **Windows.** "Included API" and "Included Vibe Code" are `billing` metered
  windows (`used`/`limit`/`remaining`/`used_percent`, reset time). The credits
  balance is an uncapped `Credits` "Balance" window in the reported currency.
- **Identity.** `account_key` is **always empty** — a session cookie rotates and
  no response carries a stable account id, so a cookie is never turned into an
  identity (a `ProviderMeta` account key is explicitly cleared on every row).
- **Status.** A Cloudflare challenge (`cf-mitigated: challenge`, a 403) is
  `unavailable` (an outage), a 3xx is `unauthorized` (the browser would have to
  sign in again), and a partial success is `Ok` with the windows that did arrive.
- **Fixtures.** `src/limits/providers/mistral.rs` (fixtures plus Flight-record
  skipping, Cloudflare/redirect classification, the bounded Vibe fallback and its
  cookie filtering, cookie normalization, empty identity).

#### 2.6.6 `openrouter` — OpenRouter (API keys, source `api`)

- **Credentials.** `providers/openrouter/apiKey` plus
  `providers/openrouter/profiles` (JSON map `{apiKey, enabled}`). Enabled
  profiles are probed in stored order, then the fixed key when it is not a
  duplicate by key fingerprint. Reserved profile names (`environment`,
  `default (env)`, `__proto__`, `prototype`) and address/URL-like names are
  refused. A configured key never falls back to another account or the
  environment.
- **Requests.** `GET https://openrouter.ai/api/v1/key` and
  `GET https://openrouter.ai/api/v1/credits`, each with `Authorization: Bearer`,
  the `HTTP-Referer` and `X-OpenRouter-Title` headers the reference sends.
- **Windows.** `/key`: a metered window labelled by `limit_reset`
  (`daily` → `session`, `weekly` → `weekly`, `monthly` → `billing`, else
  "API key limit"). `limit_remaining` wins over a derived spend; without it the
  period-matching usage counter is used, plus the `byok_*` counter when
  `include_byok_in_limit` is true. A missing counter is not zero, so no window is
  invented. `/credits`: a `Credits` window of `total_credits` vs `total_usage`.
- **Balance and plan.** `ProviderBalance` carries `amount = total_credits -
  total_usage` (USD) and the `usage_daily`/`usage_weekly`/`usage_monthly`/`usage`
  rollups. `plan_label` is `Management`, `Free` or `Pay-as-you-go` from the key
  flags.
- **Identity.** `hash_key(["openrouter", key])`; `account_name`/`account_label`
  are the profile name (empty for the fixed key).
- **Partial success.** Both lanes failing is `unauthorized` (both 401),
  `source_rate_limited` (either 429) or `unavailable`; otherwise `Ok` with
  whatever arrived.
- **Fixtures.** `src/limits/providers/openrouter.rs` (fixtures plus profile
  dedupe, disabled/reserved skip, per-account independence, BYOK, partial success,
  plan labels, redaction).

#### 2.6.7 `volcengine` — Volcengine (Ark / OpenAPI, source `api`)

- **Credentials.** Up to five entries: `providers/volcengine/accessKeyId`,
  `secretAccessKey`, `apiKey`, `agentAccessKeyId`, `agentSecretAccessKey`.
  `volcengine_credentials` resolves one mode: an `AKLT…` id plus a secret is
  `Signed` (OpenAPI HMAC-SHA256); a non-`AKLT` id, or a bare `apiKey`, is `Ark`
  (unsigned Bearer). An incomplete or unsignable set is `notConfigured` with no
  request — never an `arkcli` fallback, and a configured key never borrows another
  identity.
- **Origins.** Signed `POST https://open.volcengineapi.com/?Action=GetCodingPlanUsage`
  and `…?Action=GetAFPUsage` with region (default `cn-beijing`), service `ark`,
  and the signed headers `content-type;host;x-content-sha256;x-date`. Ark probe
  `POST https://ark.cn-beijing.volces.com/api/coding/v3/chat/completions`
  (`max_tokens: 1`), walking `doubao-seed-2.0-code`, `doubao-1.5-pro-32k`,
  `doubao-lite-32k` until one answers about the key.
- **Windows.** Coding Plan `QuotaUsage[]` maps `Level` `session`/`weekly`/
  `monthly` to `session` (300 min) / `weekly` (10080) / `billing` (43200) from
  `Percent`. Agent Plan `AFPFiveHour`/`AFPDaily`/`AFPWeekly`/`AFPMonthly` report
  absolute `Quota`/`Used` (a zero `Quota` omits the window). Ark reads
  `x-ratelimit-remaining-requests` / `-limit-requests` / `-reset-requests` into a
  `session` "Requests" window; an ambiguous 200-at-zero is confirmed with one
  repeat probe before being reported.
- **Identity.** `hash_key(["volcengine", access_key_id, region])`; the Agent Plan
  row appends `"agent-plan"` so it is a distinct row. `region` is the effective
  region; `account_label` is the plan text or `"Coding Plan"` / `"Agent Plan"` /
  `"Ark API"`.
- **Agent Plan override.** An explicit usable agent pair is used as given; an
  inherited pair (no override) shares the Coding key. An override that cannot
  sign yields an `unauthorized` Agent row rather than silently reporting a
  different account's plan. A Coding-only account's 401/403/404 for a plan it
  lacks is silent (no row) when it is inherited.
- **Fixtures.** `src/limits/providers/volcengine.rs` (fixtures plus signing
  vectors, mode resolution, Agent override rules, plan/Ark parsing, redaction).

#### 2.6.8 `stepfun` — StepFun (Oasis token, source `web`)

- **Credential.** `providers/stepfun/token`. The pasted value is a pair of JWTs
  joined by `...`; `stepfun_token` accepts an `Oasis-Token=` cookie pair or an
  `Oasis-Token:` header, strips the wrapper and rejects control characters/`;`.
  Anything else is `notConfigured` with no request.
- **Requests.** `POST` to `QueryStepPlanRateLimit` with the web client headers
  (`oasis-appid: 10300`, `oasis-platform: web`, `oasis-webid`, browser UA) and
  `Cookie: Oasis-Token=…; Oasis-Webid=…`. `oasis-webid` is the token's JWT
  `device_id`, else the documented default web id.
- **Single retry + persistence.** The access half expires every ~30 minutes. Only
  a rejection (HTTP 401/403 or a body-level login refusal) spends the refresh
  half on `RefreshToken` **once**, rebuilds the pair (`combine_stepfun_token`
  keeps the previous refresh half when the server omits one), retries, and — off a
  live probe and only when the new pair is valid — persists it via
  `CredentialReader::update_secret`. A rotation that cannot be stored costs one
  extra refresh on the next poll; a transient outage is not retried, since the
  credential is fine.
- **Windows.** Coding Plan: `five_hour_usage_left_rate` / `weekly_usage_left_rate`
  with their reset times → `session` "5-hour" (300 min) and `weekly` (10080).
  Credit Plan (`plan_credit_rate_limit`): weighted `credit_buckets`
  (`credit_residual / credit_total` summed), else the reported left rate, as a
  `billing` "Credit" window (`window_minutes` only when a reset is present). A
  bucket list that is malformed fails the mapping rather than guessing.
- **Plan label.** An optional `GetStepPlanStatus` lookup fills `account_label`;
  its failure is ignored because the quota already stands.
- **Identity.** `hash_key(["stepfun", refresh_half])` where the refresh half is
  hashed — the access half rotates, so keying on the whole token would change the
  identity every renewal ("one session, one identity"). The effective token's
  refresh half is used, so a renewal keeps the same row.
- **Fixtures.** `src/limits/providers/stepfun.rs` (fixtures plus coding/credit
  plans, the single retry and `update_secret` persistence, bucket weighting, plan
  label, redaction).

#### 2.6.9 How the eight lanes are wired, and what remains

- The registry is the only place providers are named; the collector's
  `LimitsCollector::targets()` reaches the UI in catalog order
  (`src/limits/collector/tests.rs`
  `every_registered_provider_is_wired_in_catalog_order`).
- **Fixture-only tests.** Each provider module has its own unit tests over
  `RecordedTransport` plus a `FIXTURES` set (success / an error status /
  malformed). `src/limits/providers/tests.rs` asserts every registered provider
  names a matching lane/endpoint and replays each fixture.
  `src/limits/live_probe.rs` covers the gate and redaction with local payloads.
  `src/limits/e2e_tests.rs` drives Home/Settings through the real `UiController`;
  `tests/ui.rs` and `tests/application.rs` cover the credential panel and the
  save/normalize path.
- **ASSUMED, not verified.** Every endpoint path, header set, envelope and field
  name above is read from the pinned reference and replayed from local fixtures.
  No call has been made to `api.z.ai`, `open.bigmodel.cn`, `api.deepseek.com`,
  `api.minimax.io`/`api.minimaxi.com`, `admin.mistral.ai`/`console.mistral.ai`,
  `openrouter.ai`, `openvolcengineapi.com`/`ark.cn-beijing.volces.com`, or
  `platform.stepfun.com`. Real-account acceptance is a separate, human-approved
  run and would be needed before any of these rows is promoted to **VERIFIED**.

#### 2.6.10 The twelve batch-B lanes

A second batch of lanes was added after the eight above, all in catalog order:
`opencode`, `cursor`, `antigravity`, `cline`, `factory`, `kimi`, `grok`,
`copilot`, `mimo`, `kiro`, `workbuddy`, `hark`. Each is one module under
`src/limits/providers/` plus one `REGISTERED` entry; nothing else grew a
`match`.

Shared rules (§2.6.0) apply unchanged: credentials only through the keyring, no
credential-file lane, no request without a credential, identity stamped before
the request so a failure lands on the row a success would have used, and every
new endpoint **ASSUMED**.

| Lane | Module | Credential (keyring) | Source | Endpoint |
| --- | --- | --- | --- | --- |
| `opencode` | `opencode.rs` | `providers/opencode/apiKey` | `api` | `opencode.ai/zen/go/v1/usage` |
| `cursor` | `cursor.rs` | `providers/cursor/cookie` | `web` | `cursor.com/api/{usage-summary,auth/me,usage,dashboard/*}` |
| `antigravity` | `antigravity.rs` | `providers/antigravity/credentials` (JSON) | `oauth` | `oauth2.googleapis.com/token`, `cloudcode-pa.googleapis.com/v1internal:*` |
| `cline` | `cline.rs` | `providers/cline/apiKey` | `api` | `api.cline.bot/api/v1/users/…` |
| `factory` | `factory.rs` | `providers/factory/apiKey` | `api` | `api.factory.ai/api/{app/auth/me,billing/limits,…}` |
| `kimi` | `kimi.rs` | `providers/kimi/apiKey` + `…/webAccessToken` | `api`/`web` | `api.kimi.com/coding/v1/usages`, `www.kimi.com/apiv2/…GetUsages` |
| `grok` | `grok.rs` | `providers/grok/bearerToken` | `web` | `grok.com/grok_api_v2.GrokBuildBilling/GetGrokCreditsConfig` |
| `copilot` | `copilot.rs` | `providers/copilot/apiToken` + `…/enterpriseHost` | `api` | `api.github.com/copilot_internal/user`, `/user` |
| `mimo` | `mimo.rs` | `providers/mimo/cookie` | `web` | `platform.xiaomimimo.com/api/v1/{balance,tokenPlan/*,…}` |
| `kiro` | `kiro.rs` | *(CLI-owned sign-in)* | `cli` | `kiro-cli chat --no-interactive --agent-engine=v2 /usage` |
| `workbuddy` | `workbuddy.rs` | `providers/workbuddy/{accessToken,userId,enterpriseId,realm,domain}` | `api` | `copilot.tencent.com/v2/billing/meter/get-user-resource`, `www.workbuddy.ai` |
| `hark` | `hark.rs` | `providers/hark/cookie` | `web` | `hark.com/api/billing/summary` |

Per-lane decisions that differ from a straight transcription:

- **`cline` — Cline-owned credentials are read-only and never refreshed.** Cline
  rotates its own access and refresh token and writes them back into
  `settings/providers.json`. A probe that spent the refresh half would leave Cline
  holding a retired token, so the stored value is used exactly as it stands, a
  rejection is `unauthorized`, and nothing here writes a credential. A rejected
  configured key never falls back to another account, because there is no other
  account. The free tier (`cline-free/*`) has no read surface — its cap exists
  only in the body of a 429 — so the windows are the subscription's. Credits are
  micro-credits (`/1e6`) and the daily report's `costUsd` is hundred-millionths of
  a dollar (`/1e8`); free-tier rows are excluded so no money nobody paid is
  reported. A planless 404 is a state, not a failure, so the credit line decides
  the row.
- **`cursor` — one cookie, one account.** The reference's managed desktop
  accounts are the app's own sign-in store (a credential file), so only the
  pasted cookie is a lane. The plan shape decides the windows: `unified` (the X
  Subscription) has one included pool shared with Grok, so the Grok Bot allowance
  and prepaid balance are the only additions; `legacy` reports requests, two
  model pools, or one overall pool; `unknown` (a failed plan lookup) publishes no
  legacy window and **invalidates** the untrusted legacy labels in last-good.
  `used_percent` for a legacy `Overall` window comes from `percentFromUsedLimit`,
  and money is cents (`/100`).
- **`antigravity` — OAuth only.** The reference's other lane is a local RPC
  against the Antigravity language server: enumerate processes (`ps`,
  `Get-CimInstance`), find a port (`lsof`, `Get-NetTCPConnection`), POST to
  loopback. That is a subprocess probe over plain HTTP and is out of scope
  (§2.1.5). The managed-account store is a credential file (§2.1.3). A token with
  **no recorded expiry is refreshed**, not trusted: absent means unknown, not
  eternal. A `429` and Google's `403` verification answer both read
  `unauthorized`, and the `permissionDenied` cases are `unavailable`. A summary
  that answers with no usable bucket is `unavailable`, never a live zero, while
  the identity and plan it did establish are kept.
- **`factory` — keyring key only.** The `droid-env` lane reads
  `~/.factory/.env`, a credential file. `droid`'s usage reader and its catalog
  mapping to `factory` are untouched. A `Core` pool rides as `additional`
  windows; a window whose end has passed with no countdown reads 0%; the extra
  usage balance is USD cents.
- **`kimi` — two credentials, one identity.** The Code API is primary and the Web
  gateway only fills a cadence the API did not answer, on the reference's own
  three-kind check. Identity is the configured **primary** credential, not the
  answering lane, so a transient Code failure cannot create a second row. Every
  `*Ratio` field is a 0–1 fraction: a value past 1 is over-consumption, not a
  0–100 scale, and `used`/`limit` wins when both exist. The membership-statistics
  lane is not ported (`parse_membership` was removed rather than left unwired).
- **`grok` — web billing only.** The reference prefers a CLI JSON-RPC lane, but
  only for an `auth.json`-sourced credential; a keyring bearer token lands on the
  web lane upstream too. The endpoint is gRPC-web, so `HttpRequest` gained a
  `body_bytes` field and `ProbeResponse` a `body_bytes`/`with_bytes` pair: the
  request is a five-byte frame and the response is protobuf, scanned generically
  (first plausible `float` at path `…1`, smallest future epoch-second reset, with
  `1.5.1` preferred). The **JSON** envelope is what `normalize` maps, so the
  mapping layer stays fixture-testable. Identity is the OIDC `iss`/`sub` pair when
  the token is a JWT, so a rotation keeps the row.
- **`copilot` — the read half only, and no platform claim.** The device/browser
  flow that *issues* the token is the desktop app's own interactive loop and is
  not ported, so nothing here is verified for sign-in on any platform. What is
  implemented is the read half: `api.github.com/copilot_internal/user` for the
  quota and `/user` for the identity. `github.com` keeps the plain identity hash;
  any other GitHub installation is namespaced so a fork cannot collide. An
  all-zero placeholder is not a 0% quota, and `unlimited` is a real answer.
  The **per-platform question is answered honestly as unverified**: the read half
  is exercised only through recorded fixtures on Linux x86_64, and the enterprise
  host path is covered by a test but has never been run against a real install.
  A developer with a Copilot token can settle it with `--probe-live copilot`.
  **Platform note:** the enterprise host is a non-secret setting
  (`providers/copilot/enterpriseHost`) that moves both the API origin and the
  identity namespace; the tests cover the `github.com` and enterprise paths, and
  no browser/device authorization has been exercised on any platform.
- **`mimo` — no duplicate wallet or components.** The console cookie is pasted;
  the session-minting redirect walk and the desktop membership store are the
  app's own credential file and are not read. `percent` is a 0–1 ratio and
  `used`/`limit` wins when both exist. A component list without its
  `month_total_token` row is an incomplete reading, not a partial total. A
  redirect from the console is the sign-out signal beside 401/403.
- **`kiro` — the one lane that shells out, bounded.** No usage API exists; the
  quota is the CLI's `/usage` text. The argv is fixed here and never interpolated,
  stdin is `/dev/null`, both streams are piped, and the child is killed at the
  probe deadline (and is not started at all when the probe is already cancelled).
  The pinned engine is `--agent-engine=v2` because a `v3` engine forwards
  `/usage` to the model and bills a turn per refresh. Two fallbacks are kept,
  both triggered only by the CLI's own output: dropping the flag when it is
  rejected, and the legacy UI when a 2.x build collapses the report to a
  plan-only summary. A report with no recognisable meter is `unavailable`; a
  **managed** plan reporting a plan name and no quota is an answer.
  **Termination is group-scoped and non-blocking**: the child leads its own
  process group, the timeout kills that group (with `--` so a negative pid is
  read as a group rather than a flag), and the pipe readers are deliberately not
  joined on the timeout path — a descendant that escaped the group could hold a
  pipe open, and the deadline must not then be spent waiting on it. The spawn
  path is **VERIFIED** on Linux x86_64 against a fake CLI: a well-formed report
  is captured and parsed, a hung CLI is terminated at the deadline, and a
  cancelled probe ends the wait mid-run rather than waiting for the clock. No
  orphaned process is left behind in either case.
- **`workbuddy` — an encryption failure is not a sign-out.** Upstream reads the
  app's session and reports `notConfigured` with an `appSessionEncrypted` action
  when the app sealed it, deliberately not `unauthorized`, because signing in
  again cannot fix it. This lane has no app-session lane, so the invariant it must
  hold is that nothing short of a genuine 401/403 reads as a sign-out: a missing
  token is `notConfigured` and an unreadable payload is `unavailable`. Realm and
  domain are guarded against each other before dispatch, and the realm prefixes
  the identity so CN and AI accounts never collide.
- **`hark` — one session, one row.** The better-auth token is percent-decoded for
  validation and identity while the header keeps the accepted spelling, because
  the server rejects a re-encoded signature. `perFeature` rows count only the
  `day`/`month` periods and never the `instances` meter. An `unlimited` plan
  reports no token windows — an answer, not an absence — while a ceiling with no
  consumption is a shape break and reads `unavailable`.

**What is uniform across all twelve.** Each provider overrides
`probe_accounts` through the shared `probe_with_credentials` helper (added in
`providers/mod.rs`), so the read/borrow/status mapping has one implementation.
Every provider has a `success` fixture and at least one `status >= 400` fixture;
`src/limits/providers/tests.rs` replays all of them and asserts every registered
provider names a matching lane, endpoint and source. Every row is built through
`meta.apply`, and no row or `Debug` output carries a credential — each module has
a test for that.

#### 2.6.11 The thirteen batch-C lanes

A third batch, again in catalog order: `zed`, `commandcode`, `muse`, `qoder`,
`devin`, `typesafe`, `ollama`, `trae`, `alibaba`, `notion`, `manus`,
`opendesign`, `thirdparty`. These are the manual-cookie / bearer-token lanes, and
every one carries an undocumented or reverse-engineered endpoint.

Three rules govern all of them, in addition to §2.6.0:

1. **Restrict request origins.** `HttpRequest` now carries `allowed_hosts`, and
   the transport refuses a dispatch whose URL host is not listed (or, when the
   list is empty, is not the URL's own host). `RecordedTransport` enforces the
   same rule, so a lane that builds an off-origin URL fails in a test. Redirects
   are not followed at all (`max_redirects(0)`), and a 3xx is a failure status,
   never a success.
2. **Say "unsupported" or "unverified" rather than guess.** Two statuses were
   added. `unsupported` means the lane cannot run in this build — it needs a
   browser sign-in, an arbitrary-URL fetch, or a build-hashed server action —
   and no credential will change that. `unverified` means the lane read real
   quota from a lane nobody has corroborated against a live account; the row is
   shown, marked, and treated as carrying quota by retention (`carries_quota`),
   unlike `unsupported`, which clears a stale bar.
3. **A fixture that maps must map honestly.** The cross-provider invariant
   requires every provider's `success` fixture to carry quota, so each lane's
   mapper reflects what its real payload yields — `unsupported` where the balance
   is genuinely out of reach, `unverified` where a reading is real but
   unconfirmed.

| Lane | Module | Credential (keyring) | Source | Endpoint | Status |
| --- | --- | --- | --- | --- | --- |
| `zed` | `zed.rs` | `providers/zed/cookie` | web | `cloud.zed.dev/frontend/billing/{usage,subscriptions/current}` | unverified |
| `commandcode` | `commandcode.rs` | `providers/commandcode/cookie` | web | `api.commandcode.ai/internal/billing/{credits,subscriptions}` | unverified |
| `muse` | `muse.rs` | `providers/muse/webCookie` | web | `muse.ai/` (session probe only) | unsupported |
| `qoder` | `qoder.rs` | `providers/qoder/cookie` | web | `qoder.com[.cn]/api/…big_model_credits` | unverified |
| `devin` | `devin.rs` | `providers/devin/{bearerToken,organization}` | web | `app.devin.ai/api/<org>/billing/quota/usage` | unverified |
| `typesafe` | `typesafe.rs` | `providers/typesafe/cookie` | web | `console.typesafe.ai/{settings/billing,api/usage}` | unsupported |
| `ollama` | `ollama.rs` | `providers/ollama/apiKey` (+ `cookie`) | api | `ollama.com/api/balance` | unverified |
| `trae` | `trae.rs` | `providers/trae/accessToken` (+ `cookie`) | api | `api.trae.cn/trae/api/v2/pay/ide_user_ent_usage` | unverified |
| `alibaba` | `alibaba.rs` | `providers/alibaba/cookie` | web | `<console>/data/api.json?action=GetSubscriptionSummary` | unverified |
| `notion` | `notion.rs` | `providers/notion/cookie` | web | *(none — no request ever)* | unsupported |
| `manus` | `manus.rs` | `providers/manus/sessionToken` | web | `api.manus.im/user.v1.UserService/GetAvailableCredits` | unverified |
| `opendesign` | `opendesign.rs` | `providers/opendesign/cookie` | web | `amr-api.open-design.ai/api/v1/workspaces/…` | unverified |
| `thirdparty` | `thirdparty.rs` | `providers/thirdparty/profiles` | api | per-profile `baseUrl` + `/api/…` | unverified / unsupported (custom) |

Per-lane decisions and the parts deliberately not ported:

- **`zed`.** The cookie lane forwards only `zed.session` and the Cloudflare
  helpers; a header without the namespaced session cookie is not a Zed session.
  The plan label is words (`token_based_pro` → `Pro`), and the token-spend window
  is dollars from cents. All requests go to `cloud.zed.dev`, never
  `dashboard.zed.dev`.
- **`commandcode`.** Only `commandcode_prod_.session_token` and `session_data`
  are forwarded; better-auth's own default cookie names are **not** accepted,
  because any better-auth site produces an indistinguishable header. A DevTools
  cURL capture is accepted only when its request URL is one of Command Code's
  hosts. The monthly allowance is the one figure not on the wire, so it is
  corroborated against the account's own 5-hour and weekly caps before it becomes
  a denominator; uncorroborated, the money ships with no meter.
- **`muse`.** The reference's CLI lane is a subprocess and its web lane scrapes a
  build-hashed Next.js server-action id. Neither is ported: the probe validates a
  cookie at the origin, then reports `unsupported` because the numbers need the
  action it will not scrape. The Flight-stream mapper remains for fixtures.
- **`qoder`.** Site (`global`/`cn`) and identity are bound: the same user id on
  each site is a different account, so the identity is namespaced by region and
  the cookie hash is kept only as an alias. Optional summary fields
  (`remainingValue`, `usagePercentage`) are derived, never required.
- **`devin`.** Token and organization are two entries; both are required, and a
  `403` whose body says no organizations are bound is `notConfigured`, not
  `unauthorized`. An organization may be pasted as a slug, a path, or a settings
  URL.
- **`typesafe`.** The reference discovers a server-action id and per-token USD
  rates by scanning the JavaScript bundle. That is not ported: the probe proves
  the session at the origin and reports `unsupported`, because the balance lives
  behind the action it will not replay. The usage-series mapper remains for
  fixtures, so no spend figure is invented from rates it cannot verify.
- **`ollama`.** The API-key lane reads `/api/balance` (rolling session/weekly
  windows or the new included-credit allowance). The cookie lane scrapes the
  settings HTML and the `/api/me` identity call — both reduced out — so a
  cookie-only account reports `unsupported` and makes no request.
- **`trae`.** The access-token lane sums entitlement packs into one credits
  window; a pack whose quota carries no `credits_limit` is a feature toggle and
  contributes nothing, while spend on such a pack makes the aggregate unsafe and
  reports nothing. The web-cookie lane's token exchange is not ported; a
  cookie-only account is `unsupported`.
- **`alibaba`.** One cookie, four variants (`cn`, `intl`, `cn-personal`,
  `intl-personal`), each binding a host, a gateway action and a window shape. The
  `bl`/`bailian` CLI lane is a subprocess and is not ported. The gateway answers
  HTTP 200 for login and permission failures, so the body is classified: an
  expired cookie reads `unauthorized`, a workspace permission failure reads
  `unavailable` (a valid cookie that lacks a grant must not look like a sign-out),
  and an HTML login shell reads `unauthorized`.
- **`notion`.** Fixture-only by design: the probe makes **no request at all** and
  reports `unsupported`. The allowance mapper is kept so the shape stays honest
  and testable. Its private `/api/v3/` endpoints are not polled with a user's
  cookies.
- **`manus`.** A pasted session token drives the credits RPC. The desktop read is
  **plaintext-only**: a cookie that exists solely as `encrypted_value` is not
  decrypted, because that needs a platform secret this application does not
  touch. An empty field does not silently fall back to reading another app's
  cookie store. Identity is the JWT's user id, so a rotation keeps the row.
- **`opendesign`.** A two-step read: the current workspace, then its coding-plan
  usage (session and weekly windows). The workspace id is the identity, so a
  later failure keeps the row. A denied billing permission is not a sign-out.
- **`thirdparty`.** New API (`newapi-account`, `newapi-token`) and Sub2API
  adapters read a self-hosted gateway. The `custom` adapter — an arbitrary URL
  with an arbitrary JSON path — is **not** ported: it is a general-purpose HTTP
  client, and the origin restriction exists to prevent exactly that. A `custom`
  profile reports `unsupported`. A base URL is validated to be a bare `https://`
  origin, and every request for a profile is pinned to that host.

**Settings UI.** Each lane above appears in the credential panel in catalog
order. A lane whose supported credential is not a secret lists it beside the one
that is (`devin`'s organization). The panel probes only the lane whose Save was
pressed (the `credential_probe_seq` stamp names one provider), and the credential
draft map is cleared on a successful save, so a late result cannot overwrite
newer text: `accept_application_snapshot` replaces the committed snapshot, never
the draft map, and a draft is only ever built from what was typed.

### 2.7 UI wiring

**Home quota bars.** `UiController::quota_presentation` (`src/ui.rs`) projects
retained rows into `QuotaPresentation`; the Slint surface is `QuotaBar` /
`QuotaRowCard` in `ui/app.slint`. A row with no windows and an ok status
produces no bar — a 0 % meter would claim an untouched quota. Per window,
`quota_window_text` decides:

- `show_meter` — drawn only when `Window::is_meterable()` (`show_meter` **and** a
  percentage); the fill is the consumed share.
- Currency vs credits vs unlimited — `CREDITS` renders "N credits left", `USD` /
  `CNY` / `EUR` render `$`/`¥`/`€` amounts, any other currency renders
  `CODE amount left`; `detail == "unlimited"` renders "Unlimited"; a bare spend
  counter renders "N used"; otherwise "Not reported".
- `BoundaryKind` badge — `reset_text` says "Resets in …" for `Reset`/unset,
  "Expires in …" for `Expiry`, "Changes in …" for `Mixed`, with the same wording
  when the boundary is already due.
- `related_account_key` / balance / subscription — a sharing parent is carried on
  the row's `related_account_key` (empty when the row stands alone); the
  `ProviderBalance` and plan/subscription label appear in the row heading
  (`provider · account_label · region`).

**Settings "Provider credentials".** The card in `ui/app.slint`
(`settings-provider-credentials-heading`, `settings-limit-provider-<id>`,
`settings-limit-credential-<logical-id>`) is backed by `LIMIT_PROVIDERS` in
`src/ui.rs` and is strictly keyring-routed:

- Entry is `ApplicationCommand::SaveProviderCredentials { provider, entries,
  settings }`, where each `ProviderCredentialEntry { logical_id, value }` holds a
  `CredentialMaterial`. Only the logical ids in `LIMIT_CREDENTIAL_LOGICAL_IDS`
  (`src/application.rs`) are accepted, so a typo cannot write an unrelated
  keyring entry. The write goes through `CredentialService` only.
- Fields are masked (`InputType.password` for `secret`), and no stored secret is
  ever read back into the window — the fields hold unsaved draft text only.
- **Clear on empty.** An empty draft is not an entry; clearing uses
  `clear_limit_credentials_command`, which sends `value: None` for every field of
  the provider so the keyring entries are deleted (a cleaned-to-empty value on
  save also deletes rather than storing an empty secret). A provider with nothing
  configured yields no clear command, so a disabled button cannot issue a no-op
  write.
- Non-secret knobs (`ProviderLimitsSettings`: `zaiApiRegion`,
  `minimaxApiRegion`, `minimaxBillingMode`, `volcengineRegion`,
  `volcengineAgentRegion`) travel in the same save as `settings` and can never
  carry a secret; they reach probes through `ProviderProbeSettings`.

## 3. Evidence

| Claim | Label |
| --- | --- |
| Status vocabulary, window kinds, row/window fields | VERIFIED (read) |
| Claude OAuth precedence and window mapping | VERIFIED (read) |
| Codex OAuth/RPC precedence and duration→kind rules | VERIFIED (read) |
| Concurrency 3, deadline composition, backoff formula, reset-boundary delay | VERIFIED (read) |
| Last-good retention rules | VERIFIED (read) |
| Reference implementation compiles / runs | not required — reference only |
| Provider registry and our mapping against recorded payloads | **VERIFIED** — `src/limits/providers/tests.rs`; the registry order reaches the UI through `src/limits/e2e_tests.rs` |
| Each of the eight key/web lanes is registered, names a matching lane/endpoint, and maps its recorded fixtures | **VERIFIED** — `src/limits/providers/<id>.rs` tests and `src/limits/providers/tests.rs` |
| Credential precedence, no cross-account fallback, multi-account independence, redaction | **VERIFIED (fixtures)** — `src/limits/providers/{zai,zaiteam,deepseek,minimax,mistral,openrouter,volcengine,stepfun}.rs` |
| HTTPS-only, `max_redirects(0)`, 1 MiB body cap, cancellation before each request | **VERIFIED** — `src/limits/transport.rs` |
| Settings credential panel writes through `CredentialService` only, accepts only declared logical ids, clears on empty | **VERIFIED** — `src/application.rs` (`LIMIT_CREDENTIAL_LOGICAL_IDS`, `normalize_provider_entries`), `src/ui.rs`, `tests/ui.rs`, `tests/application.rs` |
| Home quota bars: `show_meter`, currency/credits/`Unlimited`, boundary badge, heading | **VERIFIED** — `src/ui.rs` (`quota_presentation`, `quota_window_text`, `reset_text`), `src/limits/e2e_tests.rs` |
| Fresh-install seeding, catalog order, and no overwrite of an existing or explicit-empty selection | **VERIFIED** — `src/limits/seeding.rs`, `tests/application.rs`, `tests/config.rs` |
| `--probe-live` refuses before any credential read, and its report carries no token, credential id or account identity | **VERIFIED** — `src/limits/live_probe.rs`, `src/agent/config.rs` |
| Retention, backoff, reset boundary, scheduling, deadlines, concurrency | **VERIFIED** — `src/limits/{store,retry,reset_boundary,scheduler,runtime}.rs` tests |
| No probe without a credential, and no request when the keyring is unreachable | **VERIFIED** — `src/limits/collector/tests.rs` counts transport calls |
| No probe triggered by hover, focus or a local write | **VERIFIED** — `Trigger` has no hover/focus variant and an allowlist gates cooldown bypass |
| No second collector: one worker, blocked until due | **VERIFIED** — `the_worker_starts_idle_and_releases_its_thread` |
| Quota bars, reset time, retained-row marking, sign-in states | **VERIFIED** — `src/limits/e2e_tests.rs` against the real `UiController` |
| Slint surface compiles and lays out | **VERIFIED** — `cargo check --all-targets` builds `ui/app.slint` |
| **Any live Claude endpoint** | **ASSUMED** — requires an approved run with a real account |
| **Any live Codex endpoint** | **ASSUMED** — requires an approved run with a real account |
| **Any live `zai`, `zaiteam`, `deepseek`, `minimax`, `mistral`, `openrouter`, `volcengine` or `stepfun` endpoint** | **ASSUMED** — read from the reference, replayed only from local fixtures; no request has been made |
| **The eight lanes' response envelopes and field names** (§2.6) | **ASSUMED** — fixture-only; a real account may differ (e.g. business codes, plan tiers, region routing) |
| **The exact wire paths** (`/api/oauth/usage`, `/backend-api/wham/usage`, and every §2.6 path) | **ASSUMED** — read from the reference, never contacted |
| **The real keyring on each OS** | **ASSUMED** — tests use the in-memory backend |

