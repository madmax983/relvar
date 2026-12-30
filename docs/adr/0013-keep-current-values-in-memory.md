# ADR 0013: Keep a relvar's current value in memory

- Status: proposed
- Date: 2026-12-30
- Builds on: [ADR 0012](0012-statements-cost-what-they-change.md)

## Context

After ADR 0012 a statement costs what it changes, plus one read of the
relvar to find the tuples to change. On the persistent engine that read
decoded every tuple from the heap, every time. It was nearly all of the
9.5 ms that deleting one tuple of 10,000 took, and all of a repeated query.

## Decision

The persistent engine keeps the value that a read produced
(`persistent_engine/value_cache.rs`) and carries it through the writes that
follow. The body of a `Relation` is shared (ADR 0012), so handing it out is
O(1).

An entry is a relvar's **latest committed value**, or that value plus the
changes of one live transaction, its **writer**. It answers a read when:

- the last commit that changed the relvar is visible to the reader's
  snapshot, and
- the reader is the writer, or there is no writer and the reader has not
  changed the relvar.

Every other read goes to the heap, as before. When the cache cannot tell
what an entry should become (a second writer, a rollback, a failed
statement), it drops the entry. A missing entry is always correct.

```mermaid
stateDiagram-v2
  [*] --> Committed: a read decodes the heap
  Committed --> Writer: a transaction changes the relvar
  Writer --> Writer: the same transaction changes it again
  Writer --> Committed: the writer commits
  Writer --> [*]: rollback, second writer
  Committed --> [*]: eviction, drop, recovery
```

**Memory.** The entries together hold at most
`DEFAULT_VALUE_CACHE_TUPLES` tuples, 2^20 with `std`. The least recently used
relvar goes first, and a relvar larger than the bound is never kept.
`PersistentEngine::set_value_cache_capacity` changes the bound, and 0 turns
the cache off. Without `std` it is off by default. A tuple of the benchmark's
four attributes takes about 270 bytes (ADR 0014), so a full cache of those is
about 290 MB.

## Alternatives

- **Cache decoded pages.** The value would still have to be built from them
  for each read, which is most of the cost.
- **An index for predicates over keys.** A predicate is an arbitrary closure,
  so this needs a new API and helps only statements that use it. It can still
  be added, and would build on this.

## Proof and tests

- **Verus** (`verify/verus/value_cache.rs`): `theorem_steps_preserve_inv` (every
  step keeps each entry equal to the value it stands for) and
  `theorem_hit_is_the_value` (a cached read returns the snapshot's value).
- **Property test** (`persistent_engine/tests/value_cache.rs`): random
  interleavings of transactions, with cached reads compared to heap scans.
  Breaking a visibility rule in the code makes it fail.
- **Model check:** `persistent_engine_refines_the_model_with_cached_values`
  explores the engine with the cache on.
- **Simulation:** the DST seeds run with the cache off, on, small enough to
  evict, and with each cached read checked against the heap.

## Performance

10,000 tuples, medians of two interleaved runs on one machine:

| Benchmark | trunk | this change with ADR 0014 |
|---|---:|---:|
| `point_update` | 10.3–10.8 ms | 0.26–0.29 ms |
| `point_delete` | 9.5 ms | 0.24–0.26 ms |
| `repeated_query_10000` | 11–12 ms | 0.09 µs |

The other write-path benchmarks are no slower than trunk.

## Consequences

- The first read of a relvar, and a read that needs an older snapshot, still
  scan the heap.
- A delete or update still evaluates its predicate on every tuple, now in
  memory.
- The first change after a reader took a copy of the value, while that copy
  is alive, copies the body: O(N) reference-count increments, no values.
- A process uses more memory than before, up to the bound.
- Damage to a heap page is not noticed by reads that the cache answers.
  `needs reopen` refusals still are: such a heap is never read from the cache.
