# ADR 0011: Commit by the log only, and redo at recovery

- Status: proposed
- Date: 2026-12-22
- Builds on: [ADR 0003](0003-wal-truncation-at-checkpoint.md),
  [ADR 0004](0004-automatic-checkpoint-by-wal-size.md)
- Replaces the commit protocol assumed by
  [ADR 0008](0008-torn-heap-page-repair.md)

## Context

A durable autocommit cost five `fdatasync`s: the Begin record, the change
records, the page journal, the heap, and the Commit record. Recovery only
knew how to *undo* (remove versions of transactions that did not commit),
so every heap page a transaction touched had to be on disk before its
Commit record was. Nearly all of the latency of a small transaction was
those flushes, and most of them wrote pages the next transaction would
write again.

The protocol also had a hole. On Linux a failed `fsync` drops the dirty
pages, and the next `fsync` succeeds. A heap flush that failed once could
therefore "succeed" at the next checkpoint without its data, and the
checkpoint then truncated the log that still had it (#1274, found by the
nightly simulation).

## Decision

**A commit flushes the log once and nothing else. Recovery redoes.**

- **Lazy Begin.** A transaction's Begin record is written with its first
  change and is not flushed. A transaction that changes nothing writes
  nothing.
- **Write-back.** Changed heap pages stay in the page journal's memory
  until a checkpoint, or until one heap would hold more than 1024 of them
  (4 MiB). Before any page is handed to a device, the log is flushed. So
  every transaction id on a heap page is also in the durable log, and an id
  is never used twice.
- **Undo, then redo.** Recovery first removes what uncommitted transactions
  left, as before. It then takes, for every tuple the log names, the last
  committed change, and makes the heap agree: exactly one live version
  after an insert, none after a delete. The log names tuples by value, so
  redo does too, and no physical address enters the log. Redoing twice
  changes nothing, so a crash during recovery needs no special case.
- **Compensation.** A statement that fails part way has already logged some
  changes. It logs the opposite of each, so if the transaction commits
  anyway the net change is that of the statements that succeeded.
- **Relation incarnations.** The catalog records the log position at which a
  relation was created (`created_lsn`). Redo ignores older records of the
  same name, which belong to a relation that was dropped.
- **A long recovery ends with a checkpoint.** If redo changed 1000 tuples or
  more, the engine checkpoints before it returns, so the work is not
  repeated by the next open. If that checkpoint fails, the database is still
  open and correct, and the error is reported by `auto_checkpoint_error`.
- **Lost writes.** After a failed flush the page journal refuses every
  operation until it is reopened. The log is never truncated on the strength
  of a later flush, so recovery restores the lost pages from it.
- **Batched pages.** Statements and redo insert up to 256 tuples at a time,
  and the tuples of one batch that land on one page cost one page write. The
  search for a page with space remembers the pages it already found full.

```mermaid
sequenceDiagram
  participant S as Statement
  participant L as Log
  participant J as Page journal (memory)
  participant H as Heap device
  S->>L: Begin (first change), change records
  S->>J: changed pages
  S->>L: Commit record
  L->>L: one fdatasync, the commit point
  Note over J,H: later, at a checkpoint or when a heap has 1024 changed pages
  L->>L: fdatasync
  J->>H: before-images flushed, then pages
  H->>H: fdatasync, then the checkpoint truncates the log
```

```mermaid
flowchart LR
  O["open"] --> R["repair torn pages (ADR 0008)"] --> U["undo uncommitted versions"]
  U --> D["redo the last committed change of each tuple in the log"]
  D --> Q{"1000 or more changes redone?"}
  Q -- yes --> C["checkpoint"] --> E["ready"]
  Q -- no --> E
```

## Proof and tests

- **Verus** (`verify/verus/redo.rs`): `lemma_undo_keeps_committed`,
  `theorem_redo_decides_presence` (whatever part of the changes reached the
  heap, redo gives the logged value), `theorem_redo_idempotent`,
  `lemma_compensated_statement_is_invisible` and `theorem_no_id_reuse`.
- **Engine tests** (`persistent_engine/tests/redo.rs`) crash with nothing,
  part and all of the changes written back, and check the flush count of a
  commit, dropped and recreated relations, and the closing checkpoint.
- **DST** runs the real engine with lost and torn writes, failed flushes and
  crashes during recovery. Seed 416144684, the one that found #1274, passes.

## Performance

`relvar/benches/write_path.rs`, on files, EMP with a primary key and 10,000
tuples. Trunk `734bcde` built in its own target directory, two interleaved
runs each, ranges of medians. The numbers include ADR 0012.

| Benchmark | trunk | this change |
|---|---:|---:|
| `autocommit_insert` | 369–420 µs | 69–79 µs |
| `transaction_of_100_inserts` | 20.5–22.2 ms | 0.91–0.95 ms |
| `bulk_load_10000` | 115–116 ms | 28–32 ms |
| `empty_transaction` | 1.3–1.4 ms | 0.6 µs |
| `reopen_after_10000_inserts` | 5.5–6.6 ms | 32–34 ms |

## Consequences

- **Reopening after a crash or without a checkpoint is slower.** It now does
  the heap writes that commits used to do. The work is bounded by the log,
  which the automatic checkpoint keeps under 16 MiB: about 0.9 s for a full
  log of 200,000 small tuples. An engine configured with automatic
  checkpoints off has no such bound.
- Each heap holds up to 4 MiB of changed pages in memory between
  checkpoints, not only between commits.
- If the one flush of a commit fails, its outcome is unknown until the
  database is reopened, as it was before for the last flush.
- Recovery reads every heap the log names, so a corrupt page in one of them
  can fail the open instead of a later query. It is an error either way.
- Before-images in the log (ADR 0008's follow-up) are no longer worth
  having: a commit does not flush the page journal at all.
- The catalog format gained `created_lsn`. Relvar has no users, so nothing
  is migrated.
