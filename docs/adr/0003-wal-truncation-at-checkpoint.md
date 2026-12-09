# ADR 0003: WAL truncation at checkpoint

- Status: proposed
- Date: 2026-12-09
- Issue: #1260
- Builds on: [ADR 0002](0002-wal-on-block-device.md)

## Context

ADR 0002 put the WAL on a `BlockDevice` but left it growing forever:
`PersistentEngine::checkpoint` logged a checkpoint record and ran GC, yet
every record stayed on the device until `MAX_WAL_SIZE` (2 GB) stopped the
engine, and every open read the whole log into memory.

Recovery does no redo: heaps are synced at commit. What it takes from the
log is:

1. **The committed set.** MVCC visibility asks "did the creator (or
   deleter) of this version commit?", and recovery answered by collecting
   every Commit record. Drop those records and committed tuples vanish.
2. **The next transaction id.** It is seeded from the highest id in the
   log. Reusing an id would let a new transaction claim an old version.
3. **The live transactions at a crash**, from Begin records, so their
   versions are undone.
4. **LSN continuity** within a session (the transaction pool compares
   commit LSNs).

The in-memory committed set had the same problem in RAM: one entry per
transaction, forever.

## Decision

### A committed set with a watermark

`CommittedTxns` (`relvar-storage/src/mvcc/committed.rs`) is "every id below
`below`, plus the ids in `above`".

A checkpoint with **no live transaction** (quiescent):

1. flushes the WAL and syncs every heap;
2. garbage-collects **every relation in the catalog**, opening heaps this
   session never touched. With nothing live, GC removes every version whose
   creator never committed and clears every deletion mark whose deleter
   never committed;
3. syncs the heaps again, so GC's page writes are durable. Now no version
   on disk names a non-committed transaction;
4. compacts the set to `below = next transaction id`; `above` becomes
   empty;
5. restarts the WAL with one record, `Checkpoint { committed_below, .. }`.

Recovery takes the highest `committed_below` it finds, counts every id
below it as committed, and never hands out an id below it again. A
checkpoint with live transactions keeps the log (their Begin records are
needed) and only logs a checkpoint record. It still carries the current
watermark, which stays valid once a quiescent checkpoint set it: new
transactions always get ids above it.

### Restarting the log (`WalManager::restart`)

The layout gains a second header slot (magic `RELVWAL5`):

```text
pages 0, 1  : header slots [magic "RELVWAL5"][epoch u64][crc32 u32][zeros…]
pages 2, 3  : tail slots
pages 4..   : home pages; stream page k lives at page 4 + k
```

The log's epoch is the highest epoch among the valid headers. A restart:

1. writes the new log (one record, so one tail page) under epoch
   `highest epoch on the device + 1` to the tail slot the current log does
   not use, then syncs. The current log is untouched;
2. writes the new epoch's header to the header slot the current log does
   not use, then syncs. **This is the commit point.** A torn header fails
   its CRC, so the current header still wins and the current log is
   recovered;
3. reclaims the old log: zeroes its tail slot copy and calls
   `BlockDevice::truncate(4)`, without a sync of its own. Old pages carry
   an older epoch, so they can never read as part of the new log; this
   only frees space, and if a crash loses it, open discards those pages.

The base record takes the next LSN, so LSNs never repeat. If the header
write or its sync fails, the manager cannot tell which log is durable, so
it refuses every operation (`WalError::Indeterminate`) until the device is
reopened.

```mermaid
sequenceDiagram
  participant E as checkpoint()
  participant H as Heaps
  participant W as WalManager
  participant D as WAL device
  E->>W: flush()
  E->>H: sync, GC every relation, sync
  E->>E: committed.compact(next_txn_id)
  E->>W: restart(Checkpoint { committed_below })
  W->>D: new epoch's page → free tail slot; flush
  W->>D: new epoch's header → other header slot; flush (commit point)
  W->>D: zero old tail slot; truncate(4)
```

### `BlockDevice::truncate`

A new trait method with a default: pages at or past `n` read as zeros
afterwards. The default writes zero pages, which works on any medium; the
file device shrinks the file, the memory devices shrink their vectors, and
a flash driver should erase blocks.

## Proof and tests

- **Verus** (`verify/verus/wal.rs`):
  `lemma_compact_keeps_commits`, `lemma_compact_adds_only_below`,
  `lemma_gc_leaves_only_committed`,
  `theorem_compaction_preserves_visibility` (every version that survives GC
  is seen the same way by every snapshot before and after compaction),
  `theorem_restart_recovers_engine_state` (the restarted log, plus anything
  logged after it, recovers exactly the engine's compacted set), and the
  restart protocol's crash cases: `lemma_step1_crash_keeps_old`,
  `lemma_step2` (torn header: old log; written: new log),
  `lemma_step3_reclaim_keeps_new`, `lemma_restart_repeats`.
- **Crash property test**
  (`wal/manager/restart_tests.rs::crash_during_restart_recovers_old_or_new_log`):
  crashes a restart at every write, torn at any offset or dropped, and
  checks the reopened log is the old one whole or exactly the new one.
- **Engine tests** (`persistent_engine/tests/checkpoint.rs`): data and
  deletes survive truncation and reopen; an aborted version in a heap this
  session never opened stays invisible; ids are not reused; a crash after
  truncation undoes the live transaction; a checkpoint with a live
  transaction keeps the log; the in-memory set is bounded.
- **Model check** (`relvar-storage/tests/ttm_model_check.rs`): checkpoints
  are an action, interleaved with transactions and crashes.

## Consequences

- The log no longer grows without bound if the application checkpoints
  while quiescent. Nothing checkpoints automatically yet; an automatic
  checkpoint when the log passes a size is possible follow-up work.
- The committed set in memory is bounded the same way.
- A quiescent checkpoint opens and garbage-collects every heap, so it
  costs time proportional to the database, not to the work since the last
  checkpoint.
- The WAL format changes (`RELVWAL4` to `RELVWAL5`, home pages move up one
  page). Nobody uses Relvar yet, so no migration is needed.
- A checkpoint while any transaction is live never truncates. A
  long-running transaction therefore holds the log, as in any WAL design.
