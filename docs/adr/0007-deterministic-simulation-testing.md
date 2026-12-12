# ADR 0007: Deterministic simulation testing

- Status: proposed
- Date: 2026-12-11
- Builds on: [ADR 0001](0001-mechanized-ttm-enforcement.md),
  [ADR 0002](0002-wal-on-block-device.md)

## Context

The engine's crash safety rests on flush ordering: WAL records are flushed
before heap pages go out, heaps are synced before a commit record, and the
commit record's flush is the commit point. The existing checks could not
see a mistake in that ordering:

- The in-memory device (`MemBlockDevice`) is durable the moment a page is
  written, and a "crash" in the tests and model checks drops the engine
  while every write it made, flushed or not, stays on the disk.
- File-backed tests crash the same way: the OS keeps unflushed writes, so
  nothing is ever lost.
- The torture test injects WAL failures through test-only hooks, but no
  other device ever fails.

Removing the heap sync from `commit_txn_durable` (step 3) leaves every
`relvar-storage` test green, its model check included.

Since ADR 0002 every byte the engine stores goes through one seam,
`DeviceProvider` and `BlockDevice`. A simulated machine behind that seam can
lose, tear and fail writes on purpose and replay any run from a seed, which
is deterministic simulation testing (DST) as FoundationDB and TigerBeetle
use it.

## Decision

### The simulated machine: `relvar_storage::sim` (feature `sim`)

```mermaid
flowchart LR
  H[dst.rs harness<br/>seeded workload + model] --> E[PersistentEngine&lt;SimProvider&gt;]
  E --> P[SimProvider]
  P --> D1[SimDevice wal.log]
  P --> D2[SimDevice catalog.db]
  P --> D3[SimDevice R.heap ...]
  D1 & D2 & D3 --> W[SimWorld<br/>SimDisk per device<br/>SimRng, FaultConfig, generation]
  H -- crash() --> W
```

- `SimDisk` keeps two layers: the medium (`durable`) and the operations the
  OS accepted but has not flushed (`pending`). Reads see both, a flush
  moves `pending` to the medium, and `crash` gives each pending operation a
  fate: kept, lost, or torn at sector granularity.
- `FaultConfig` injects read, write, flush and open errors at rates in
  basis points. `FlushFailure::DropDirty` reproduces Linux after an `fsync`
  error: some dirty data is dropped for good, and reads still show it until
  the next crash. `TearScope` chooses which devices can tear.
- `SimWorld::crash` advances a generation. Every provider and device handed
  out before fails afterwards, so nothing the dead engine does while it is
  dropped reaches the new one's disks.
- Everything random comes from one `SimRng` (SplitMix64) seeded per run,
  and `SimWorld::trace_hash` fingerprints the whole I/O history.

The disk model is proved in `verify/verus/sim_disk.rs`: a flush makes
everything durable (`theorem_flush_makes_durable`), a crash changes only
pages touched since the last flush (`theorem_crash_touches_only_pending`),
the extreme crashes are a flush and a rollback, and a crash before any
write is idempotent. `sim::tests::disk_refines_the_spec_on_random_histories`
checks the runtime disk against the same definitions.

### The harness: `relvar-storage/tests/dst.rs`

Each seed picks a fault profile (crashes only; I/O errors; I/O errors with
`DropDirty`; torn WAL and catalog pages) and an automatic checkpoint
policy (off, the default, or a random threshold from 1 byte to 64 KiB).
Then it runs 250 random steps on the real engine: up to three interleaved
transactions, autocommit writes, creating and dropping a relvar, manual
checkpoints, clean restarts, power failures and reads. A reference model
of the committed database checks every read and every recovery.

- An error with no injected fault is a bug.
- An injected fault that fails an operation is followed by a crash. Like
  a database that panics on an I/O error, the harness does not trust
  in-memory state that the disk has diverged from. A commit, autocommit or
  DDL that fails this way may have happened or not, and recovery must pick
  one of the two outcomes.
- Recovery is itself run under faults. If opening hits an injected fault,
  the machine crashes again, so recovery is tested when interrupted
  partway.
- A fault that does not fail an operation, such as a failed automatic
  checkpoint, is carried on from, and later checks must find no harm.
- Transactions write disjoint keys, so the model stays exact without a
  write conflict. Isolation and conflicts are left to the exhaustive model
  check (`ttm_model_check.rs`), and DST supplies the scale and the faults.

`cargo xtask dst` runs 5000 fixed seeds (about 30 seconds). It is the
"Deterministic simulation (DST)" job in `verify.yml`. The test suite runs
48 seeds. `RELVAR_DST_SEED=<n>` replays one failure exactly.

### Determinism in the engine

Two engine maps were `std` `HashMap`s with a random hasher seed, so heap
syncs and the catalog's JSON came out in a different order on every run.
They are now `BTreeMap`s (`StorageManager::heap_files`,
`Catalog::relations`). I/O order is a function of the workload, and the
catalog's bytes are identical for identical contents. Lookups by name go
from O(1) to O(log n) over the relvars, which is negligible.
`dst_is_deterministic` fails if any nondeterminism reaches the I/O order
again.

## Findings

- **Torn heap pages corrupt committed data silently (issue #1266).** Heap
  pages have no checksum and no full-page image, so a torn heap write
  after a crash makes committed tuples vanish or change, with no error.
  `RELVAR_DST_TEAR_HEAPS=1` reproduces it, failing about 10 of the first
  200 seeds. Until #1266 is fixed, the sweep assumes 4 KiB atomic heap
  writes (`TearScope::LogAndCatalog`).
- **A missing heap sync at commit loses committed data.** DST finds this at
  once, where the unit tests and model checks do not.
- With heap pages atomic, 5000 seeds pass. They cover over 170 thousand
  commits, 75 thousand crashes, 2600 recoveries interrupted by faults,
  11 thousand injected I/O errors, and 17 thousand lost or torn unflushed
  writes.

## Consequences

- Any change to the WAL, checkpoints, heaps, catalog or recovery now gets
  tested against lost, torn and failed writes on every PR, from the same
  seeds every time.
- `sim` is a test-only cargo feature. It adds no dependency and builds
  without `std`.
- The harness checks durability and atomicity, not isolation. It stays
  exact only because its transactions write disjoint keys. A workload with
  conflicts needs the snapshot-isolation model from `ttm_model_check.rs`.
- PR CI uses fixed seeds, so a red build never depends on the run.
  Exploration happens nightly (below).

## Nightly rotating seeds

Added 2026-12-12. `.github/workflows/dst-nightly.yml` runs
`cargo xtask dst --nightly` every night: 20000 seeds starting at
`(UTC days since 1970) × 20000`, so each night covers a range no earlier
run covered, and the range is printed in the log. A manual run takes a
`first_seed` input instead.

When the run fails, `.github/scripts/file-dst-issue.sh` files an issue
labelled `dst-nightly`. The issue holds the harness's report: each
failing seed, its message and the last steps before it, and the
`RELVAR_DST_SEED=…` command that replays it. If an issue with that label
is already open, the script comments on it instead, so a failure that
persists stays one issue. If the run fails before DST reports anything
(a build error, say), the issue says so and links the run.
`RELVAR_DST_REPORT` sets where the harness writes the report.

The first rotating range turned up five seeds that ended with "WAL
restart left the log indeterminate". An automatic checkpoint had failed at
the WAL restart's commit point (the header write or its sync). By design
(`WalManager::restart`), the engine then refuses every operation until it
is reopened, because the device may hold either log. That is fail-stop,
not data loss: each seed recovered correctly once reopened. The harness
now treats that error, after a failed automatic checkpoint, as the fault
it comes from. The engine's docs no longer claim that the next transaction
end simply retries in that case.
