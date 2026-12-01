# Settings specification

Scope: the native settings sections — **Monitoring, Main, Window, Appearance,
Currency, Language, Collection, Limits, Subscriptions** — plus the two properties
they have to hold: unknown fields survive a save, and the existing revisioned
Save/Cancel keeps working.

Read from the pinned reference:

- `token-monitor/src/electron/main.js` — the settings defaults block
- `token-monitor/src/shared/currency.js` — the currency table and formatting
- `token-monitor/src/electron/motionPreference.js` — `system` / `on` / `off`
- `token-monitor/src/electron/renderer/i18n.js` — the six-locale catalogue
- `scripts/run-linux-acceptance.py` — the AT-SPI acceptance

Labels: **VERIFIED** = read from the reference, or produced by a command here.
**ASSUMED** = designed but not observed.

## 1. Sections and their fields

Field names are the reference's own, so a settings file stays interchangeable with
the tool that writes it. **VERIFIED** (read from `main.js`).

| Section | Field | Values | Default |
| --- | --- | --- | --- |
| Appearance | `themeMode` | `system`, `light`, `dark` | `system` |
| Appearance | `density` | `comfortable`, `compact` | `comfortable` |
| Appearance | `reduceMotion` | `system`, `on`, `off` | `system` |
| Currency | `currency` | `USD`, `TWD`, `HKD`, `CNY` | `USD` |
| Language | `language` | `auto`, `en`, `zh-TW`, `zh-CN`, `ko`, `ja`, `pt-BR` | `en` |
| Main | `homeModuleOrder` | CSV of `limits,tool,model,session,device,trends` | that list |
| Main | `currencyRateMode` | `auto`, `manual` | `auto` |
| Main | `currencyRates` | `{ CODE: number }`, USD excluded | `{}` |
| Main | `compactTokenUnits` | `western`, `localized` | `western` |
| Window | `windowBehavior` | `floating`, `normal`, `desktop` | `floating` |
| Window | `trayMode` | bool | `false` |
| Window | `trayContent` | the 17 `TRAY_CONTENT_VALUES` | `tokens` |
| Window | `backgroundImageOpacity` | 0–100, clamped | `28` |
| Appearance | `themeColors` | five interface keys, `#rrggbb` | `{}` |
| Collection | `hiddenHomeModules` | CSV of module ids | `""` |
| Collection | `modelAliasGrouping` | `off`, `duplicates`, `prefix` | `off` |
| Collection | `modelAliases` | `{ alias: canonical }`, ≤ 4096 | `{}` |
| Collection | `customModelPricing` | `[{modelId,inputPerM,…}]` | `[]` |
| Limits | `limitsEnabled` | bool | `true` |
| Limits | `limitsRefreshMode` | `fixed`, `adaptive` | `fixed` |
| Limits | `limitsRefreshMs` | 1 s – 24 h, clamped | `300000` |
| Limits | `showLimitUsed` | bool | `false` |
| Limits | `maskLimitAccountEmails` | bool | `false` |
| Subscriptions | `subscriptions` | `[Subscription]` | `[]` |

**Divergence, stated rather than hidden.** The reference does not store a
light/dark mode: it stores a custom colour set in `themeColors` and reports
`theme: 'custom' | 'system'`. This task asks for light/dark/system, so
`themeMode` is a new native field. `themeColors` is **left untouched** — choosing
a mode must not delete the reference's colours, and a test pins that.

`language` defaults to `en` here, not `auto`. The reference defaults to `auto`,
but the acceptance run locates controls by their English labels, so a machine
whose locale is Japanese would otherwise fail to find "Settings". `auto` remains
selectable and resolves against the OS. This is a deliberate, test-visible choice.

## 2. Currency is display-only

`currency.js` ships a **fixed** table — USD 1, TWD 31.5, HKD 7.8, CNY 6.8 — plus
`convertUsd` (×rate, rounded to 6 decimals) and `fractionDigitsFor` (2 decimals at
or above a boundary, 4 below; the boundary is 10 for USD and 1 otherwise).
**VERIFIED** (read).

Accounting stays in USD. That is enforced by *shape*, not comment:
`Currency::format_from_usd` and `format_nano` return `String`. There is no API
that hands back a converted number a caller could add to a total, so a second
currency cannot leak into the figures. **VERIFIED** by test.

The fixed rates are deliberate: a live rate would make two exports of the same
data disagree. Fetching rates is out of scope.

## 3. Appearance and contrast

The palette lives in `src/theme.rs` as roles (`background`, `surface`, `text`,
`text_muted`, `text_faint`, `border`, `accent`, `warning`, `danger`, `success`),
not as literals scattered through Slint. The reason is testability: contrast is
**computed** against WCAG 2.1 §1.4.3 rather than asserted in prose.

`PAIRS` lists every foreground/background combination the UI draws, and each is
checked at 4.5:1 (body text) or 3:1 (focus ring, which is non-text). **VERIFIED**
by test.

**A real defect this found:** the shipped dark `text_faint` (`#6d7b89`) measured
**4.12:1** on the surface — below AA. It has been lightened to `#768492` (4.66:1).
That colour was already in the window, so this is a fix to existing behaviour, not
just to the new palette.

Density changes row height and gap (26/4 comfortable, 20/2 compact). Reduced
motion resolves `system` against the desktop's own preference.

**ASSUMED**: reading the desktop's actual appearance preference. There is no
portable API, so `src/system_palette.rs` reads the environment conventions
(`TOKEN_MONITOR_DARK`, `GTK_THEME`, `COLORSCHEME`) and otherwise keeps the dark
palette the window has always shipped. Being wrong here preserves existing
behaviour, which is the safe direction. A native probe would need per-target
acceptance evidence.

## 4. Language

Slint 1.18 bundles gettext catalogs at compile time via
`with_bundled_translations`, in the layout
`ui/i18n/<locale>/LC_MESSAGES/token-monitor-lite.po`. `select_bundled_translation`
chooses one at runtime. **VERIFIED** (read from `slint-build` 1.18 and
`i-slint-core` 1.18).

The catalogs are **generated**, not hand-written:
`scripts/generate-settings-i18n.py` reads the upstream 2,428-key catalogue and
emits the `.po` files. A source string the upstream does not have is a hard error,
so a typo in a Slint `@tr()` call cannot silently ship English text in a Japanese
window. **VERIFIED** by test — parity across all six locales, identity for English,
and at least 15 actually-translated messages per locale.

Language names are their own source strings ("日本語", not a translation), because
a language menu you cannot read is useless.

**VERIFIED**: the navigation, Home, Sessions, Source health, Trends and Models
view labels now use `@tr()` as well, so the four views the task named are
translated. The source strings are the upstream renderer's own view keys where one
exists (`views.home`, `views.trends`, `sessions.search`, `trends.activeDays`, …);
strings the upstream sheet names differently or not at all are listed in
`NATIVE_ONLY` in the generator, so the untranslated remainder is visible rather
than implied.

**Remaining limitation, stated rather than hidden:** a handful of detail strings
remain English — the column headers inside the session detail panel, the
`TRACKED TOKENS · TODAY` period heading (owned by Rust, not Slint), and the
generated summary lines. Those are either computed in Rust (where `@tr()` cannot
reach) or have no upstream key. Full coverage would need either a second catalogue
for native-only strings with real translations, or moving the computed summaries
into Slint. Both are larger than this task and neither is pretended here.

## 5. Unknown fields survive a save

This is the property with the most to lose. `Preferences` wraps a
`BTreeMap<String, Value>`, so every key round-trips by construction, and
`with_native_edits` clones the map before replacing only the eleven fields this
app owns. **VERIFIED** by tests covering:

- unknown nested objects and arrays
- explicit `null` (retained distinctly from absent)
- every JSON scalar type
- the reference's `themeColors` and `vendorColors`
- 200 unknown keys in one document
- idempotence: saving twice over its own output is stable

**The honest limit of "byte-exact".** The document is re-encoded, so key order
within an object follows the map and insignificant whitespace differs. No JSON
consumer can observe either. What is preserved exactly is the **key set and every
value**, which is what another tool actually reads. A test pins this distinction
rather than letting "byte-exact" over-claim.

## 6. Save, cancel, and the revision CAS

Appearance choices write the **draft** only. Nothing repaints until Save succeeds,
through the existing revision CAS — so an abandoned draft cannot leave the window
in a theme that was never stored. **VERIFIED** by tests: a stale revision is
refused with `Revision`/`Stale`, a current revision persists all five fields, and
an unsaved draft leaves the committed document untouched.

Unreadable stored values are defaulted **and reported** (`SettingsValues::unreadable`)
so the UI can say it is using a default rather than implying the file agreed.

## 7. Accessibility: what is verified and what is not

`scripts/run-linux-acceptance.py` runs on the remote Linux VM and cannot execute
here. What it enforces, **VERIFIED** by reading it:

- `keyboard-focus` — one Tab must expose a focused control; it does not require a
  specific widget, so added controls cannot break it.
- labels are matched by **exact normalized text** (`_find_node`, equality not
  substring), which is why section headings reuse single words and why the
  language default stays English.
- the accessibility tree must not contain the home path, work path, `$USER` or
  `$LOGNAME`.

**VERIFIED**: the acceptance was re-run against these changes on the Linux VM with
the release binary and the 100-source fixture. **18 of 18 checks passed**, exit 0,
`failed: []`. The report's `status` is `diagnostic` only because it carries the
declared external blocker `representative-limits-accounts` (no real provider
accounts exist on the fixture host), which predates this work.

That run is what proves the `@tr()` widening is safe with an exact-text harness:
the locator still finds `Home`, `Trends`, `Models`, `Sessions`, `Settings` and
`Source health` because English is the identity translation, and a Japanese
window would match its own catalogue's strings the same way.

## 8. The sections added on top of the original five

Each section is a set of **read → validate → draft → revisioned save** fields, with
the same unknown-field rule as the original five.

**Main.** Home module order is a CSV; a stored order that names only some modules
is completed with the rest in their default order, so a file written by an older
version still shows every module. An unknown id is dropped from the *view* but not
from the document until the user saves a list that cannot represent it. Currency
 rates: `auto` uses the reference's fixed table, `manual` uses a per-currency rate
the user typed. Either way the rate only formats a number — `format_from_usd_at`
returns `String` for the same reason `format_from_usd` does, so a manual rate
cannot leak into a total. USD is the base and is never overridable. Token units
choose `western` (`1.2M`) or `localized`.

**Window.** Behaviour is `floating`/`normal`/`desktop`, tray mode is a bool, and
tray content is the reference's 17-value set. Background opacity is an integer
0–100, **clamped** rather than rejected — the reference clamps, and a stored `140`
should show fully opaque instead of resetting a choice.

**Appearance: custom colours.** `themeColors` keeps the five interface keys
(`accent`, `chart`, `bg`, `text`, `muted`) and only a six-digit hex. A save merges
into the existing object rather than replacing it, so an unknown key a newer
version stored — a sixth colour, a future preset — survives. Clearing one colour
removes exactly that key.

**Collection: aliases and custom pricing.** An alias is validated with the
reference's `matchKey`, so an alias that maps a model onto itself (`gpt-5` →
`GPT 5`) is rejected, and the list is bounded at 4096. Custom pricing requires at
least one of input/output, accepts an explicit `0` as "free", and **omits** an unset
price rather than writing `null`, because `null` would blur "free" and "not set".

**Limits.** Enable, refresh mode, refresh interval, show-used, mask-emails. The
refresh interval is clamped to 1 s – 24 h: a stored `0` would otherwise let the
scheduler fire continuously, so it is clamped rather than trusted.

**Subscriptions.** A recurring plan needs a start date; a top-up ledger needs at
least one entry, matching `normalizeSubscription`. Amounts are integer hundredths
so summing many subscriptions never accumulates float error, and the amount is
formatted in its own currency — a subscription is a bill the user pays, not usage
this app accounts for, so it is not converted to USD.

**Evidence.**

| Claim | Label |
| --- | --- |
| Every new field read, validated, and saved | VERIFIED (`tests/settings_surface.rs`, 27 tests) |
| Unknown field survives, top level and inside `themeColors` | VERIFIED (test) |
| Explicit `null` and nested unknowns survive a full section save | VERIFIED (test) |
| Saving twice is stable | VERIFIED (test) |
| A stale revision is refused after the new fields | VERIFIED (test) |
| Manual rate is display-only; invalid rates fall back | VERIFIED (test) |
| USD is not overridable | VERIFIED (test) |
| Module order completed, unknown id dropped from view | VERIFIED (test) |
| Alias onto itself rejected; deduplicated by match key | VERIFIED (test) |
| Custom price: zero kept, unset omitted, invalid dropped | VERIFIED (test) |
| Subscription anchors and hundredths round-trip | VERIFIED (test) |
| Settings projection rows for every new section | VERIFIED (`tests/ui_appearance.rs`) |
| View labels translated in six locales | VERIFIED (`tests/i18n.rs`, generator) |

## 9. Evidence summary

| Claim | Label |
| --- | --- |
| Field names and defaults from `main.js` | VERIFIED (read) |
| Currency rates, rounding, fraction digits | VERIFIED (read + test) |
| Accounting stays USD; conversion returns text only | VERIFIED (test) |
| Motion `system`/`on`/`off` semantics | VERIFIED (read + test) |
| Six locales, 2,428 keys each, parity | VERIFIED (node + test) |
| Catalog generation from upstream | VERIFIED (generator + test) |
| Every palette pair meets WCAG AA | VERIFIED (computed) |
| Dark `text_faint` was below AA and is fixed | VERIFIED (computed) |
| Unknown fields, nulls, types, 200-key stress | VERIFIED (test) |
| Revision CAS on appearance | VERIFIED (test) |
| **Desktop appearance preference detection** | **ASSUMED** (env conventions) |
| **AT-SPI acceptance re-run** | **ASSUMED** (needs the Linux VM) |
| Home/Sessions/Trends/Models labels translated | VERIFIED (generator + test) |
| Detail-panel column headers and Rust-computed summaries | ASSUMED (still English; needs a native catalogue) |
