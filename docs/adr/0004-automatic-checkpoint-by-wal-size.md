# ADR 0004: Automatic checkpoint by WAL size

- Status: proposed
- Date: 2026-12-11
- Builds on: [ADR 0003](0003-wal-truncation-at-checkpoint.md)

## Context

ADR 0003 made a quiescent `PersistentEngine::checkpoint` cut the WAL back
to one record, but only when the application calls it. An application
that never does still grows the log until `MAX_WAL_SIZE` stops the engine,
and every open reads the whole log. Nobody should have to remember to
checkpoint for the database to stay small.

Two facts constrain when the engine can do it on its own:

1. Only a checkpoint with **no live transaction** truncates. With one
   live, its Begin and write records are needed for recovery, and a
   checkpoint only appends a record.
2. A quiescent checkpoint opens and garbage-collects every heap, so it
   costs time proportional to the database. Running it after every
   transaction would make each commit that expensive.

## Decision

`AutoCheckpoint` (`relvar-storage/src/persistent_engine/auto_checkpoint.rs`)
is the policy:

- `AtWalBytes(threshold)`: at the end of every transaction (commit,
  rollback, a failed autocommit, whatever the outcome), if no transaction
  is left live and `wal_bytes()` is at least `threshold`, the engine runs
  `checkpoint()`.
- `Disabled`: only manual checkpoints.

The default is `AtWalBytes(16 MiB)` (`DEFAULT_AUTO_CHECKPOINT_WAL_BYTES`),
so a database opened with `PersistentEngine::open`, `open_on` or the
facade's `relvar::open` keeps its log bounded without the caller doing
anything. `set_auto_checkpoint` changes it at any time; the facade
re-exports `AutoCheckpoint`, and an engine configured before
`Database::new` keeps its policy. Manual `checkpoint()` works under every
policy.

```mermaid
flowchart TD
  E["commit / rollback ends"] --> Q{"any transaction live?"}
  Q -- yes --> K["keep the log: live transactions need it"]
  Q -- no --> T{"wal_bytes >= threshold?"}
  T -- no --> K2["keep the log"]
  T -- yes --> C["checkpoint(): GC every heap, restart WAL (ADR 0003)"]
  C -- error --> R["keep the error for take_auto_checkpoint_error;\nthe transaction's own result is returned"]
```

### Where the check runs

At the end of a transaction, not on a timer or in a background thread: the
engine is single-threaded (`&mut self`), runs on `no_std` targets, and a
transaction end is exactly when the live count can drop to zero. The check
is one comparison, so it costs nothing measurable when not due.

### A failed automatic checkpoint does not fail the transaction

The checkpoint runs after the transaction has ended. Its commit record is
already durable, so reporting the checkpoint's error as the commit's would
tell the caller a committed transaction failed, inviting a duplicate
retry. Instead the commit or rollback returns its own outcome, and the
error is kept for `take_auto_checkpoint_error()`. A failed checkpoint
leaves a database that reopens correctly (ADR 0003), and the next
quiescent end tries again.

### Long transactions

While any transaction is live the log grows past the threshold: no
checkpoint could truncate it. The first transaction end that leaves the
engine quiescent checkpoints. This is the same behaviour as a manual
checkpoint and as any WAL design with long readers.

## Proof and tests

- **Verus** (`verify/verus/auto_checkpoint.rs`):
  `lemma_due_only_when_quiescent` (an automatic checkpoint always
  truncates, never under a live transaction), `lemma_disabled_never_due`,
  `lemma_not_due_below_threshold`, `lemma_auto_truncates`,
  `theorem_end_bounds_the_log` (every end that leaves the engine
  quiescent leaves the log below the threshold or at one record, whatever
  it held before, so also after a reopen),
  `theorem_quiescent_checkpoint_bounds_the_log`,
  `theorem_bounded_is_invariant` and `theorem_run_stays_bounded` (every
  operation sequence keeps every quiescent state bounded),
  `lemma_only_checkpoints_shrink`.
- **Unit tests** (`auto_checkpoint.rs`): the decision at, above and below
  the threshold, with a live transaction, disabled, and the default.
- **Engine tests** (`persistent_engine/tests/auto_checkpoint.rs`): the log
  stays below the threshold across 200 commits; disabled lets it grow and a
  manual checkpoint still truncates; nothing shrinks below the threshold; a
  live transaction defers the checkpoint to its own end; a rollback
  triggers it; committed work and rolled-back transactions survive
  automatic truncations and reopen; a failing checkpoint keeps the commit,
  reports its error once, and the next commit checkpoints.
- **Model check** (`relvar-storage/tests/ttm_model_check.rs`): the
  snapshot-isolation model runs twice, with the policy off and with a
  one-byte threshold, so every quiescent end truncates and crashes recover
  from logs the engine cut on its own. It also checks that no automatic
  checkpoint failed and that the log is within the bound after every
  quiescent end.
- **Benchmark** (`relvar-storage/benches/mvcc.rs`,
  `mvcc_300_autocommits`): 300 autocommits with the policy off and at
  8 KiB. In memory both measured about 5.3 to 5.4 ms; the checkpoints are
  paid for by the smaller log.

## Consequences

- The WAL stays bounded by default. With no live transaction at a
  transaction end, it is below the threshold or one record.
- A commit that crosses the threshold pays for one quiescent checkpoint
  (sync and GC of every heap). Applications with large databases and
  latency limits can raise the threshold or disable the policy and
  checkpoint when convenient.
- A long-running transaction still holds the log.
- No on-disk format change.
