# ADR 0009: Foreign-key check on delete by reference entry

- Status: proposed
- Date: 2026-12-14
- Builds on: [ADR 0005](0005-foreign-key-check-by-key-index-probe.md)

## Context

ADR 0005 made an insert into a referencing relvar (EMP) decide its foreign
key by one probe of the referenced relvar's (DEPT's) key-index entry. The
other direction was left as follow-up: a statement that removes or changes
DEPT tuples (`delete`, `update`, `multiple_assign`) still loaded the whole
of EMP and checked every EMP tuple against DEPT's new value, to find an
orphan. Deleting one department therefore cost O(|EMP|), and EMP is usually
the large side: a hundred departments, a hundred thousand employees.

The statement only needs to know which department values EMP uses, and
that set is far smaller than EMP and changes only when EMP does.

## Decision

The key index (`relvar-core/src/database/key_index.rs`) keeps, beside one
entry per declared key, one **reference entry** per foreign key of a relvar
to *another* relvar: the set of the relvar's referencing values, taken in
the referenced key's attribute order (the same permutation the insert probe
uses, now shared as `foreign_key_alignment`).

- When a statement changes a referenced relvar and leaves a referencing
  relvar alone, `validate_foreign_keys_for_changes` reads the referencing
  relvar's reference entry and checks that every value in it is a key of
  the referenced relvar's new value. It does not load the referencing
  relvar. The cost is one pass over the referenced relvar's new value,
  which the statement already holds, plus one probe per distinct
  referencing value.
- `delete`, `update` and `multiple_assign` warm the reference entries of
  the relvars that reference what they change (`warm_referencing_entries`)
  before the check. A reopened database pays one load of each, once. If
  warming fails the entry stays absent and the check loads and scans as
  before, so the same error surfaces at the same point.
- Self-referencing foreign keys, and foreign keys whose referencing relvar
  the same statement also assigns, keep the scan: their referencing side
  is a new value the statement has in hand.

A reference entry is a key-index entry in every way that matters: an exact
projection of one relvar on a list of attributes. So it is kept by exactly
the paths ADR 0005 already made exact: values staged by the insert plan and
applied after commit, rebuilt from the value in hand after a delete, update
or assignment, dropped after a failed write, undo or commit, and restored
with the snapshot on rollback. Three changes keep it exact across schema
changes and cold starts:

- `apply_staged_key_values` now only adds to an entry that is present. An
  absent entry claims nothing; starting one from the staged values alone
  would miss every value already stored, and a reference entry that misses
  a value accepts a delete that orphans it. The write paths warm the
  entries before staging, so this is a guard, not a fix.
- `set_foreign_key_constraints` rebuilds the relvar's entries for its new
  foreign keys.
- `set_key_constraints` drops the entries of every relvar that references
  the relvar, since a redeclared key can list its attributes in a
  different order.

To keep inserts from paying for the extra entry, the index is now keyed
by relation first: `KeyIndex` maps a relation name to a `RelationIndex`
holding its lists in a fixed order (keys, primary first, then reference
lists). A relation is either indexed with every current list or absent,
so the warm check on every insert is one lookup by borrowed name, and the
insert plan stages each tuple's values positionally rather than with a
clone of each list's attribute names.

```mermaid
flowchart TD
  D["delete / update / assign DEPT"] --> W["warm reference entries of relvars referencing DEPT"]
  W --> C{"EMP also assigned by the statement?"}
  C -- yes --> S["load or use EMP's new value, scan (old path)"]
  C -- no --> E{"EMP's reference entry present?"}
  E -- no --> S
  E -- yes --> K["keys of DEPT's new value"]
  K --> Q{"every value in the entry is a key?"}
  Q -- yes --> OK["accept"]
  Q -- no --> V["ForeignKeyViolation"]
```

## Proof and tests

- **Verus** (`verify/verus/fk_reference.rs`), on top of `fk_probe.rs`:
  `lemma_reference_vector_found` (a referencing tuple's permuted vector is
  a key vector of the referenced relvar exactly when some tuple matches it
  in the scan's sense), `theorem_reference_check_equals_fk` (the subset
  check on an exact entry is the foreign key), and
  `theorem_runtime_reference_check` (the runtime's decision, subset check
  or scan, is exactly whether the foreign key holds on the post-statement
  state). The entry invariant is `fk_probe.rs`'s `entry_inv`, stated for
  any attribute list, so `lemma_entry_insert`, `lemma_entry_rebuild`,
  `lemma_entry_invalidate` and `lemma_entry_restore` cover the reference
  entry too; `lemma_reference_entry_insert` states the insert case in its
  terms.
- **Tests** (`relvar-core/src/database/tests/fk_reference_index.rs`): no
  load of the referencing relvar once warm, on an accepted and a rejected
  delete, on update and on `multiple_assign`; a cold entry is loaded once
  and then read; a referencing relvar with no declared key still gets an
  entry; a composite key referenced in another order rejects deleting a
  referenced tuple and accepts deleting tuples that share only one value;
  an assignment that removes the references along with the referenced
  tuple is accepted; inserted, bulk-inserted, deleted, moved, rolled-back
  and assertion-undone references keep the entry exact; a bulk write that
  fails part way inside a transaction leaves exactly the written
  references; replacing a relvar's foreign keys, or redeclaring the
  referenced key in another order, rebuilds the entry. A proptest runs
  random statements and transactions on two databases, one with warm
  entries and one whose index is cleared before every statement (so every
  check scans), and requires the same accept/reject decision for every
  statement and the same final state.
- The six cost tests failed before the change; the decision tests, the
  Golden Rule model check, the refinement tests and the foreign-key suites
  pass before and after.

## Performance

`relvar/benches/insert_path.rs`, same machine, trunk `81978af` built in its
own target directory as the baseline, two interleaved runs each (ranges
are the two medians). The new `v13` groups delete 10 unreferenced
departments, one autocommit `delete` each, from 100 departments, while
EMP grows:

| Benchmark | trunk | this change |
|---|---|---|
| `v13_mem_delete_referenced_by_referencing_size/1000` | 6.2–6.6 ms | 0.68–0.85 ms (≈ −88%) |
| `v13_mem_delete_referenced_by_referencing_size/10000` | 78–81 ms | 0.69–0.75 ms (≈ −99%) |
| `v13_mem_delete_referenced_by_referencing_size/100000` | 1.72–1.94 s | 0.70–0.73 ms (≈ −99.96%) |
| `v13_delete_referenced_by_referencing_size/1000` (persistent) | 20.5–24.3 ms | 6.2–7.8 ms (≈ −68%) |
| `v13_delete_referenced_by_referencing_size/10000` (persistent) | 157–183 ms | 7.3–7.8 ms (≈ −95%) |

The delete cost no longer depends on the size of the referencing relvar.

The insert benchmarks varied by up to 40% between identical runs here,
so the insert path was measured by instruction count instead (callgrind,
in-memory, EMP with a key and a foreign key to 100 departments):

| Insert workload | trunk Ir | this change Ir |
|---|---|---|
| 20 autocommit inserts | 605.6k | 479.5k (−21%) |
| `bulk_insert` of 20 | 515.7k | 525.1k (+1.8%) |
| `bulk_insert` of 100 | 2.149M | 2.170M (+1.0%) |

Single inserts got cheaper because the index is now keyed by relation
first (`RelationIndex`): "is this relation indexed?" is one borrowed
lookup instead of rebuilding every list and probing a map keyed by
`(String, Vec<String>)`, and staged values are positional instead of
carrying a clone of their attribute names. A bulk insert pays that
lookup once anyway, so it keeps only the cost of staging one more vector
per tuple.

## Consequences

- Deleting from, updating or assigning a referenced relvar no longer
  loads the relvars that reference it. The cost no longer grows with the
  referencing relvar.
- Each foreign key to another relvar costs one set of its distinct
  referencing values in memory, and each insert into the referencing
  relvar stages one more vector (+1–2% instructions for a bulk insert).
- The key index is keyed by relation, then by attribute list, and a
  relation is either fully indexed or absent. Every schema change that
  can change a relation's lists rebuilds or drops its index.
- A reopened database pays one load per referencing relvar, on the first
  statement that needs its entry.
- No on-disk format or public API change.
