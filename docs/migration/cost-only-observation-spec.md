# Cost-only observations: a proposal (not implemented)

Status: **proposal, awaiting approval.** Nothing in this document is implemented;
the two Kiro lanes below remain unread. This exists so the decision can be made
deliberately instead of guessed at in a parser.

## The problem, stated precisely

Kiro writes two stores whose only measurement is **credits**:

```
~/.kiro/sessions/<workspace-key>/sess_<uuid>/messages.jsonl
  {"payload":{"type":"usage_summary",
    "promptTurnSummaries":[{"unit":"credit","unitPlural":"credits","usage":18.5044}],
    "elapsedTime":387160,"status":"success"}}

globalStorage/kiro.kiroagent/<ws-hash>/<session-hash>/<execution-hash>
  usageSummary[]: same kind of metering entry, plus chatSessionId/startTime/endTime/status
```

Neither contains a single token counter.

The reason they are unread is not squeamishness about credits. It is that this
crate's unit of account is `TokenCounts` — five non-overlapping buckets of tokens —
and `ResponseUsage::cost` is an **annotation on a measured size**. A row with a real
cost and zero tokens is, in the totals, *indistinguishable from a measured zero*.
That is the silent under-report `docs/migration/reader-contracts.md` exists to
prevent: a user would see "0 tokens, $4.20" and conclude the parser was broken, or
worse, add it to a total that pretends to be a count of work.

So the question is not "should we read them". It is **"what is a cost-only
observation, such that nothing downstream can mistake it for a count of tokens?"**

## Constraints the representation must satisfy

Derived from the existing contracts, not invented here:

1. **Unknown is not zero.** An absent measurement must not enter a sum as `0`
   (the rule already enforced for daily history and for `unmeasured_records`).
2. **Cost is never apportioned by tokens.** Generation speed refuses to divide a
   duration by a token count; the same discipline forbids turning credits into
   tokens by an assumed rate.
3. **No invented exchange rate.** `1 credit = $0.04` is a plan-specific rate the
   reference hard-codes; a rate that changes per plan and per contract date is a
   guess when applied to a file we cannot cross-check.
4. **The canonical sum must stay exact.** `input + output + cache_read +
   cache_write` is asserted in tests. Adding a phantom row with a cost but no
   counters must not perturb it.
5. **The UI must not show two numbers that look addable but are not.** A token
   total and a credit total on one screen is a trap unless they are visibly
   different quantities.

## Options considered

### A. Emit a zero-token row with `CostStatus::Reported`

**Rejected.** This is the exact failure mode: it passes every type check and
pollutes the token totals with rows that claim zero work. `evaluate` and the daily
history would fold it in as a real observation.

### B. Convert credits to tokens by a fixed factor

**Rejected.** There is no token count in the file and no published factor. Any
factor is fabricated, and fabricating a measurement is the one thing the reader
contracts forbid. It also violates constraint 2 — an apportionment by an assumed
ratio.

### C. Convert credits to currency at `$0.04` and emit a cost-only row

**Rejected for the same reason in a different unit.** `$0.04` is the reference's
constant, correct only for a plan whose price that is. A row claiming a currency
amount derived from a rate we cannot verify is a reported cost that is not
reported by the source — and `CostStatus::Reported` specifically means "the source
reported this". Mislabeling a derived value as reported is worse than a gap.

### D. A distinct observation kind that carries credits and no tokens — **recommended**

Introduce a **separate count**, parallel to `TokenCounts`, that the ledger keeps but
never mixes into token arithmetic:

```
struct CreditCounts {
    /// Credits, in ten-thousandths (18.5044 -> 185_044). Integer, so sums are
    /// exact and the 4-decimal wire precision is preserved without a float.
    credits_tenth_milli: u64,
}

enum Measured {
    /// A real token measurement. The only thing token totals sum.
    Tokens { tokens: TokenCounts, cost: CostStatus },
    /// A real credit measurement, with no token counterpart.
    Credits { credits: CreditCounts, cost: CostStatus },
}
```

Properties, each mapping to a constraint:

- **Constraint 1 (unknown ≠ zero).** A `Credits` observation contributes to no
  token bucket, no token total, and no average. It is *not* a zero-token token row;
  it is a different variant a token sum cannot even accept.
- **Constraint 2 & 3 (no apportionment, no invented rate).** Credits stay credits.
  `cost` on the variant is whatever the source reports in its own units, and Kiro
  reports credits — so `CostStatus::Unavailable` remains honest until a user
  supplies a plan rate in Settings (see below).
- **Constraint 4 (exact canonical sum).** `CanonicalLedger` sums only the `Tokens`
  arm into `input + output + cache_read + cache_write`. The `Credits` arm is
  counted and exposed separately, so a test asserting the token sum is unaffected
  whether or not credit rows exist.
- **Constraint 5 (nothing addable that isn't).** The UI gets a **separate** row —
  "Kiro credits (not tokens)" — and never merges it into a token figure. It is
  presented as a quantity in its own unit, exactly as subscriptions are formatted
  in their own currency rather than converted into the accounting total.

### Optional: credits → currency, only with a user-supplied rate

If the user enters a plan rate in Settings (an explicit, dated, per-plan number
they know to be true), a `Credits` observation **may** render an estimated cost.
That stays `CostStatus::Estimated`, is never `Reported`, and is never folded into
the token total either way. This is offered because it is the only conversion whose
input the user actually possesses — it is the same principle as the manual currency
rate override, where an unset or invalid rate falls back to "unavailable" rather
than to a guess.

## What implementing it would touch

Named so the size of the change is clear before approval:

| Area | Change |
| --- | --- |
| `src/parsers/kiro.rs` | Parse `usage_summary` and the pre-1.0 `usageSummary[]`, emitting `Measured::Credits`; reuse the existing "already reported from a session file" guard so the overlapping `~/.kiro/sessions` layout cannot double count |
| `src/accounting.rs` | A parallel `credits` sum with its own cap; the token sum path becomes exhaustive over `Measured` so a credit row cannot reach it |
| `src/sources.rs` | Carry the credit sum through `SourceSnapshot`, persisted like tokens |
| `src/storage.rs` | Schema addition for the credit column/table |
| `src/ui.rs` | A separate "credits, not tokens" line; never added to a token figure |
| `src/settings.rs` | Optional per-plan credit rate, `None` by default, `Estimated` only when set |
| docs | Update `reader-contracts.md`'s Kiro matrix and the two "not implemented" notes |

## Why this is a proposal and not a patch

Two reasons stated in the contracts and still true: **no Kiro installation exists
on this development host**, so neither shape has been read from a real file, and
the overlapping `~/.kiro/sessions` layout needs the same identity guard as the
SQLite lane. Implementing against a guessed shape, then discovering the real one
differs, would leave a representation that fits nothing. The design above is
**shape-independent** — it is about how a cost-only observation is *represented* —
so it can be approved now and implemented the moment the shape is confirmed.

## Recommendation

Approve **option D**, without the optional estimated-cost conversion until a real
Kiro install confirms the shapes. D is the only option that satisfies all five
constraints, and it is the smallest change that makes the data readable without
making any number unaddable.
