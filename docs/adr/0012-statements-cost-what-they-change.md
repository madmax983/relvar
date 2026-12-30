# ADR 0012: Statements cost what they change

- Status: proposed
- Date: 2026-12-22
- Builds on: [ADR 0005](0005-foreign-key-check-by-key-index-probe.md),
  [ADR 0010](0010-foreign-key-check-on-delete-by-reference-entry.md)

## Context

Deleting or updating one tuple of a relvar computed the relvar's whole new
value, checked every constraint against all of it, handed all of it to the
storage engine, which scanned the heap again to find the difference, and
rebuilt the key index from it. `Database::begin` copied the whole key index
so that a rollback could put it back, even for an empty transaction. Reading
a relvar's value copied every tuple.

TTM defines a statement as the assignment of a new value (RM Prescription
21), and the Golden Rule judges that value. It does not say the value has to
be computed again from nothing.

## Decision

A statement is carried through the engine as its **net change**: the tuples
removed and the tuples added, with nothing in both.

- **Constraints** (`database/change_check.rs`). The state before a statement
  satisfies every constraint, because every earlier statement was held to
  the Golden Rule. So only an added tuple can break a key, a type
  constraint, a CHECK or a foreign key to another relvar, and only a removed
  key value can break a foreign key from another relvar. Those are what
  `delete` and `update` look at, by probes of the key index. A foreign key of a
  relvar to itself is still checked on the whole new value, as is
  everything in `multiple_assign`. Database assertions are evaluated after
  the write, as before.
- **Storage** (`StorageEngine::apply_changes(name, removed, added)`). Both
  engines apply the change in place. The trait's default method loads the
  relation and stores the new value, so an engine written outside this
  repository keeps working.
- **Key index** (`database/key_index.rs`). The entries are adjusted by the
  difference instead of rebuilt. A reference value is dropped only if no
  remaining tuple has it.
- **Rollback** (`database/key_index_undo.rs`). The transaction records how to
  take back each change to the index, instead of copying the index.
- **Values.** The body of a `Relation` is shared and copied only when a
  shared one is written to, so cloning a relation is O(1). It is not
  observable: a relation is still a value. The hash of a `Tuple` covers its
  attribute values and not their names, since the tuples of one body share
  one heading. Equality still compares both.

```mermaid
flowchart TD
  S["delete / update R"] --> C["net change: removed, added"]
  C --> K["probe R's keys, evaluate type and CHECK constraints on added"]
  K --> F["probe referenced keys for added, reference entries for removed"]
  F --> E["engine.apply_changes(R, removed, added)"]
  E --> A{"database assertions hold?"}
  A -- yes --> I["adjust the key index by the change, record its undo"]
  A -- no --> U["undo the statement, reject"]
```

## Proof and tests

- **Verus** (`verify/verus/delta_check.rs`): one theorem per kind of
  constraint, each saying that the decision on the change equals the decision
  on the whole new value when the old value satisfies the constraint.
  `verify/verus/key_index_delta.rs`: `theorem_delta_exact` and
  `theorem_undo_restores`.
- **Property test** (`database/tests/change_check.rs`): random statements on
  relvars with keys, CHECKs and foreign keys are run through `delete` and
  `update` and, on a second database, through the whole-value check of
  `multiple_assign`. Decisions and states must agree.
- The engine model check and the simulation delete both by change and by
  value.

## Performance

Same setup as ADR 0011, 10,000 tuples, ranges of medians:

| Benchmark | trunk | this change |
|---|---:|---:|
| `point_update` | 34–46 ms | 8.7–8.8 ms |
| `point_delete` | 39 ms | 9.1–9.2 ms |

What is left is one scan to evaluate the predicate, which is an arbitrary
closure. In the algebra suite, `restrict_comparison` is 3 to 7 times faster
because it clones a relation; no benchmark there was slower than the
trunk beyond the noise between identical runs.

## Consequences

- The premise is that the stored state satisfies its constraints. A database
  whose files were changed by something else can hold a violation that a
  later `delete` or `update` of another tuple does not notice.
  `Database::verify_integrity` checks everything.
- `StorageEngine` has a new method with a default. An engine that wraps
  another one should forward it, or it falls back to load and store.
- The hash of a tuple changed. It was never stored or documented.
- Finding the tuples to change is still a scan. An access path for
  predicates over keys is separate work.
  [ADR 0013](0013-keep-current-values-in-memory.md) later made that scan read
  memory instead of the heap.
