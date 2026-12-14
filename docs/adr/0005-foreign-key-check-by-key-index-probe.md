# ADR 0005: Foreign-key check on insert by key-index probe

- Status: proposed
- Date: 2026-12-11
- Context: issue #1259 ("Also observed"), key index from #23

## Context

Every insert into a relvar with a foreign key loaded the whole referenced
relvar, built a set of its referenced-key values and probed it
(`InsertContentPlan`, v0.11). The set is built once per statement, so a
bulk insert pays it once, but an autocommit `insert` is its own statement
and pays it every time. Each single insert therefore cost
O(|referenced relvar|): the Bolt profile in #1259 measured it at 17% of its
workload with only 100 referenced tuples, and the cost grows with the
referenced relvar.

The `Database` already keeps that set. The key index
(`database/key_index.rs`) maps each declared key of each relvar to the set
of its values, and a foreign key must reference exactly one declared key
(`validate_foreign_key_declaration`). Key checks on insert already trust
it. The issue left the change open because it "touches MVCC visibility".
It does not: the index belongs to one `Database`, which owns its engine
exclusively (a persistent directory is locked against a second open), and
it is snapshotted and restored with each transaction, so it describes the
same state the insert's own key checks read.

## Decision

A foreign key from the inserted relvar to **another** relvar is decided by
one probe of the referenced key's index entry:

- `warm_foreign_key_targets` makes sure the entries of every referenced
  relvar exist before the plan is prepared (a reopened database builds
  each once, from storage).
- The index stores a key's values in the key's attribute order, which can
  differ from the order the foreign key lists its referenced attributes
  in. The plan builds a position table once per statement and probes with
  the referencing values permuted into key order (`IndexedForeignKey`).
  Single-attribute keys probe with a borrowed slice, so they allocate
  nothing per tuple.
- If an entry is absent anyway (warming failed), the plan falls back to the
  old load-and-build path, lazily, so the same error surfaces at the same
  point as before. Self-referencing foreign keys keep the old path: their
  referenced side is the post-insert value, existing tuples plus the batch.
- Foreign keys are still checked in declaration order, so the first
  violated one is the one reported.

### The index must now be exact in both directions

A key check needs the index to miss nothing: a missing value lets a
duplicate in. A foreign-key check also needs it to claim nothing extra: a
phantom value lets a dangling reference in. Every committed write already
kept the entries exact (staged values applied after commit; delete, update
and assignment rebuild from the value in hand; rollback restores the
snapshot). Two failure paths could leave them out of step with storage,
and both now drop the affected relvars' entries so the next use rebuilds
them:

- a write that fails part way. Inside a user transaction with no
  assertions a bulk insert has no statement guard, so the tuples written
  before the failure stay while their staged index values were discarded;
- a statement whose undo or commit fails (`finish_statement` now takes
  the affected relvars).

An assertion violation whose undo succeeds keeps the entries, which still
match the restored state.

```mermaid
flowchart TD
  I["insert into EMP"] --> W["warm key-index entries of FK targets"]
  W --> P{"entry for the referenced key present?"}
  P -- yes --> Q["probe with EMP's values in key order"]
  P -- no --> L["load DEPT, build probe set (old path)"]
  Q --> K["key checks, write, assertions"]
  L --> K
  K -- committed --> S["apply staged key values"]
  K -- write failed / undo or commit failed --> D["drop the relvar's entries; rebuilt on next use"]
```

## Proof and tests

- **Verus** (`verify/verus/fk_probe.rs`), modelled positionally as the
  runtime does it: `lemma_probe_vector_matches` (the permuted probe equals
  a referenced tuple's key vector exactly when that tuple matches in the
  scan's sense; it needs the referenced attributes to be distinct, and
  fails without that), `theorem_probe_equals_scan` (under the index
  invariant the runtime's decision, probe or fallback scan, is the
  scan's), `theorem_probe_decides_fk_insert` (accepting keeps the foreign
  key, rejecting is required), and the invariant kept by every entry
  change: `lemma_entry_insert`, `lemma_entry_rebuild`,
  `lemma_entry_invalidate`, `lemma_entry_restore`.
- **Tests** (`relvar-core/src/database/tests/fk_key_index.rs`): no
  referenced load during warm autocommit and bulk inserts; a cold index is
  loaded once and then probed; dangling references rejected (single and
  bulk); a composite key referenced in another order and under other names
  accepts matches and rejects crossed values; deleted, updated, rolled-back
  and assertion-undone referenced tuples are not targets; a bulk write
  that fails part way inside a transaction leaves exactly the written
  tuples as targets (this one fails without the invalidation); self
  references still see the batch.
- The existing Golden Rule model check, refinement tests and foreign-key
  suites pass unchanged.

## Performance

`relvar/benches/insert_path.rs`, same machine, trunk `b1e360d` built in
its own target directory as the baseline:

| Benchmark | trunk | this change |
|---|---|---|
| `v12_mem_fk_single_by_referenced_size/100` (20 inserts) | 600 µs | 51 µs |
| `…/1000` | 6.0 ms | 48 µs |
| `…/10000` | 93 ms | 66 µs |
| `v11_single_inserts_fk/100` (persistent, 100 departments) | 35.9 ms | 28.1 ms (−22%) |
| `v11_bulk_insert_fk/*`, `v11_mem_fk_bulk/*` | | no significant change |

The per-insert cost no longer depends on the referenced relvar's size.

## Consequences

- A single insert's foreign-key check is O(1) in the referenced relvar.
- A reopened database pays one load per referenced relvar, on the first
  insert that needs it, to build the entry.
- A failed write or a failed undo or commit costs one rebuild of the
  affected entries on next use. These are error paths.
- Deletes from and updates of a referenced relvar still load the
  referencing relvar to find orphans; a reverse index for that direction
  is possible follow-up work, done in
  [ADR 0010](0010-foreign-key-check-on-delete-by-reference-entry.md).
- No on-disk format or public API change.
