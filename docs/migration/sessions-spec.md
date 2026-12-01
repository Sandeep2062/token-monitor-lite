# Sessions area — implementation record

Reference: `docs/architecture.md` §"Metadata fallback", §"Session title display",
§"Session relationships", §"Publication and activity"; `docs/providers/*.md`
(title precedence, project resolution); `src/shared/sessionMetadata.js`
(`projectIdentity`, `spellProjectPath`).

Native module: `src/sessions/` — `metadata.rs`, `detail.rs`, `live.rs`, with tests
beside each. UI wiring: `src/ui.rs` (`SessionMetaIndex`, `SessionRow`), `ui/app.slint`,
`src/main.rs`.

Status vocabulary: **VERIFIED** (a test here exercises it), **ASSUMED** (ported
from the reference, not corroborated against a live provider), **UNVERIFIED**
(present, not exercised this session).

## The boundary that makes the rest safe

Nothing in `src/sessions/` writes a token count, a rollup, a canonical observation
or an archive row. `metadata` and `live` are pure rules over values the caller
supplies; `detail` reads one file and returns text. That is what guarantees the
first requirement — *metadata updates without advancing token/activity baselines* —
structurally rather than by discipline: there is no code path from a title, a
project label, a relationship or a live flag to a stored count.

## 1. Title and project metadata

`resolve_title` takes candidates and returns the highest-precedence usable one.
Precedence, highest first: **Explicit** (named in this app) → **ProviderTitle** →
**Preview** → **AgentName** → **Derived**. A blank candidate is skipped rather
than winning, which is what implements "fall back to `preview` when the title is
empty" without a special case at each call site.

`clean_title` collapses whitespace and bounds to **96 code points** (the
reference's limit). Truncation counts code points, not bytes, so a multibyte title
is not cut mid-character.

`MetadataCache::set_title` refuses a lower-precedence value, so a preview arriving
after the provider's real title cannot flip the display back and forth as sources
are re-read. `clear_title` is called only on a **confirmed** removal — an
unreadable store is not proof of absence.

`TitleVisibility` (`sessionTitlesEnabled`) defaults **on** and is a presentation
switch only. `display` falls back to the session id, never to an empty string.
Hiding changes no collection, no cache and no archive; it is independent of any
sync consent, and there is no path from the flag to a source read.

**VERIFIED**: `an_empty_title_candidate_falls_through_to_the_next`,
`precedence_is_explicit_then_provider_then_preview_then_agent`,
`a_title_is_bounded_in_code_points_not_bytes`,
`a_lower_precedence_title_never_replaces_a_higher_one`,
`a_confirmed_removal_clears_a_title`,
`a_hidden_title_falls_back_without_changing_collection`,
`titles_are_visible_by_default`.

## 2. Project identity and model aliases

**A decoded path becomes an identity; an opaque key never does.** This is the rule
the feature exists for.

- `spell_project_path` gives one spelling per directory: backslashes become `/`,
  trailing separators drop, a Windows path lowercases.
- `is_path` accepts a POSIX absolute path, a Windows drive path or a UNC path.
  Anything else — `ws_abc123`, a UUID, a bare name — is **opaque**.
- `project_from_path` returns `Project { id: Some(hash), source: Path }` for a
  path and `None` for an opaque key.
- `resolve_project` falls back to `Project { id: None, source: OpaqueLabel }` for a
  provider label. It never hashes the label.
- `Project::group_key` groups paths by identity and opaque labels by label, so two
  unrelated opaque keys sharing a label group together while neither claims a
  project identity it does not have.

`project_id` is `sha256("project\0" + normalized_path)`, matching the reference's
`hashKey('project', path)`. The path itself is never stored.

`ModelAliases` maps one spelling to one canonical id, provider-specific first, then
global. Resolution is **presentation only**: it never rewrites a stored
observation or a pricing identity, so two providers naming one model differently
keep their own token baselines.

**VERIFIED**: `a_decoded_path_becomes_a_project_identity`,
`one_directory_has_one_spelling`, `an_opaque_workspace_key_never_becomes_a_hash`,
`two_opaque_keys_with_one_label_group_together`,
`a_known_project_beats_an_opaque_label_for_the_same_row`,
`no_project_information_is_unknown_not_a_label`,
`a_provider_alias_wins_over_a_global_one`, `an_alias_lists_its_spellings`.

**Not done**: the reference's `project-roots.json` persistence (a resolved mapping
survives a deleted worktree) and linked-worktree → repository resolution via
`commondir`. Without them a deleted worktree resolves to itself rather than its
repository. ASSUMED safe because no test or UI path depends on it yet.

## 3. Session relationships

`Relation { kind, from, to }` with `Parent`, `Continuation`, `Delegation`.
`is_complete` rejects an empty endpoint or a self-link: an incomplete link would
join every unresolved session to every other, the worst possible failure for
grouping.

`group_sessions` is a union-find over the edges, then classifies each group:

| Evidence | Result |
| --- | --- |
| one parent, no conflict | one group, `parent` set |
| a cycle | `Cycle`; every member retained; **distinct** group identities; no edge drawn |
| one session with two parents | `MultipleParents`; all members retained, distinct identities |
| two sessions claiming one parent | `MultipleChildren`; all members retained, distinct identities |

Distinct identities on a conflict is the reference's rule ("cycles/conflicting
parents retain all members with distinct group identities"): the honest answer is
that the tree is ambiguous, so no view may draw a parent edge the evidence does not
support. `group_sessions` returns grouping only — `Grouping` has no token field, so
a caller cannot add members' usage together without inventing numbers.
`group_has_cycle` walks only the group's own edges, so a parent outside the group
cannot make a normal chain look circular.

**VERIFIED**: `an_incomplete_relation_is_ignored`,
`a_parent_link_groups_the_pair_and_records_the_parent`,
`a_cycle_keeps_every_member`, `two_parents_are_reported_rather_than_picked_between`,
`two_children_of_one_parent_are_reported`, `a_clean_chain_has_no_cycle`,
`grouping_does_not_depend_on_relation_order`, `grouping_carries_no_usage`.

**Not done**: the T3 relationship reader (`t3SessionMetadata.js`) and native
`parentSessionId`/`parentClient` extraction from provider stores. The rules are
implemented and tested; the extraction that would feed them is not wired to a
provider in this session, so no real link is produced yet. UNVERIFIED for any live
source.

## 4. Session detail transcript read

`read_transcript(path, max_bytes)`:

- **Lazy.** Nothing calls it during collection. It opens exactly one file.
- **Bounded.** One record is capped at [`MAX_RECORD_BYTES`] = **16 MiB**, the same
  constant `parsers::jsonl` uses. A whole read is capped at `MAX_READ_BYTES`
  (64 MiB) and at `MAX_ENTRIES` (4096). A read that stops at a cap returns
  `truncated: true` with the entries it has — a person would rather see the first
  turns of a huge transcript than nothing.
- **An oversized record ends the read** rather than being skipped, because
  skipping it would silently reorder the transcript around a gap.
- **Replay dedup.** A record's own stable id wins; otherwise role+text. Never
  position, because a replay can start at a different offset.
- **Compressed formats.** zstd (magic-detected, via the `ruzstd` already in the
  tree). **gzip is refused by name**: no provider in either tree writes a gzip
  transcript, and a hand-written DEFLATE decoder for a format nothing produces
  would be 13 KB of untested risk. `detect_encoding` still recognises the magic so
  the refusal is specific rather than "unreadable".
- **Encoding by magic, not extension**, because providers disagree about whether a
  compressed transcript keeps its `.jsonl` name.
- A message longer than 32 768 characters is elided with `elided: true`.
- Malformed lines are skipped without losing the rest.

**No transcript is cached.** The reader owns its buffer and drops it on return.
Only titles, projects and groups are held (`SessionMetaIndex`).

**VERIFIED**: `a_plain_transcript_reads_roles_and_timestamps`,
`a_codex_payload_wrapper_is_read`, `a_replayed_record_is_shown_once`,
`identical_text_without_ids_is_also_deduplicated`,
`a_read_stops_at_the_byte_bound_and_says_so`,
`a_record_over_the_cap_ends_the_read_instead_of_reordering_it`,
`a_long_message_is_elided_rather_than_unbounded`, `a_directory_is_not_a_transcript`,
`a_missing_file_is_an_io_error_not_a_panic`,
`malformed_lines_are_skipped_without_losing_the_rest`,
`a_gzip_transcript_is_refused_by_name`,
`encoding_is_detected_by_magic_not_extension`,
`a_zstd_transcript_round_trips`.

**Not done**: source-specific costs and the visible upstream-detail/parser
discrepancy note in the inventory row. The reader reports what the transcript says;
it does not reconcile it against the accounting row. UNVERIFIED.

## 5. Live activity lane

`Activity` is the reference's separate, serial, generation-fenced lane.

- **Own clock.** `LiveSession::observed_at_ms` is apart from any usage timestamp,
  and nothing in the lane exposes one. Applying a report cannot advance an
  accounting date or a `last_seen`.
- **Serial.** No interior mutability; every mutator takes `&mut self`, so two
  readers cannot patch it concurrently.
- **Generation-fenced.** Every accepted batch advances the generation.
  `apply_fenced(patched, …)` refuses a patch whose `patched < generation` with
  `FenceError::Stale` rather than merging it, because merging would resurrect a
  session the newer snapshot already removed.
- **Bounded.** `MAX_LIVE_SESSIONS` (256) and a `LEASE_MS` (30 s) lease that expires
  unless renewed. No recursive history watcher.
- **Claude and Codex only.** `LiveProvider::parse` accepts nothing else.
- **Zero-token sessions stay local.** `archivable` is `tokens > 0`, decided in one
  place, and `archivable()` is the only archive-facing accessor. A live session
  with no usage is still live activity; it is not an archive row.
- **Transcript fallback is `Unverified`** and never downgrades a `Running` process;
  only `Running` may replace an archived status (`can_replace_archive`).

**VERIFIED**: `a_running_session_is_published`,
`a_zero_token_session_is_live_but_not_archivable`, `a_stale_patch_is_fenced_out`,
`a_current_patch_is_accepted`, `a_lease_expires_without_renewal`,
`a_lease_survives_while_it_is_renewed`,
`an_older_report_does_not_replace_a_newer_one`,
`a_zero_token_session_does_not_change_the_accounting_clock`,
`only_a_running_session_may_replace_an_archived_status`,
`a_transcript_fallback_never_downgrades_a_verified_process`,
`a_transcript_fallback_is_unverified_for_an_unknown_session`,
`providers_are_distinct`, `the_lane_is_bounded`,
`only_claude_and_codex_are_supported`, `an_empty_session_id_is_ignored`.

**Not done**: the actual Claude and Codex process-liveness adapters that would
produce `Report`s. The lane, its fencing, its leases and its archive rule are
implemented and tested; no adapter process is started, so nothing reports yet.
UNVERIFIED for a live provider.

## UI and storage wiring

- `SessionRow` gained `title`, `project` and `group`; `ui/app.slint` shows
  `title` (falling back to the session id) and `project` when present.
- `SessionMetaIndex` holds per-session presentation metadata and a hidden set.
  `is_hidden` filters the list **without touching usage, history or archive rows** —
  the display-hiding rule.
- `SessionMetaIndex::from_cache` builds the index from a `MetadataCache` and the
  per-client grouping.

**Not done**: nothing yet populates the index from provider stores at startup, and
there is no transcript panel in the Slint view. The data path and the bounded
reader exist and are tested; the fetch that fills them is UNVERIFIED.

## Verification

Run on the remote Linux host (`pixvault-vm`), Rust 1.99.1:

| Command | Result |
| --- | --- |
| `cargo fmt --all -- --check` | clean |
| `cargo clippy --locked --no-default-features --all-targets -- -D warnings` | clean |
| `cargo clippy --locked --all-features --all-targets -- -D warnings` | clean |
| `cargo test --locked --no-default-features` | 2002 passed, 0 failed |
| `cargo test --locked --all-features` | 2002 passed, 0 failed |
| `cargo test --locked --no-default-features --lib sessions::` | 39 passed, 0 failed |

The 39 session tests are named in the sections above.
