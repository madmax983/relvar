# ADR 0002: The WAL on a block device

- Status: accepted (decided by Mark, 2026-12-07)
- Date: 2026-12-07
- Issue: #1250

## Context

Since v0.7, heap files sit on the `BlockDevice` trait in
`relvar-storage-core`: fixed 4 KB pages that can be read and written by
number. A file backs them on a host, and flash or RAM backs them on a
microcontroller. The write-ahead log and the catalog still opened OS files
directly, so `PersistentEngine` could not run without `std`.

The WAL is a different shape of data from a heap:

- it only grows at its end, one CRC-framed record at a time;
- recovery reads it from the start;
- a crash can leave a flush half written;
- syncing after a group of records (group commit) is what makes a commit
  durable.

Two options were considered:

1. a new `LogDevice` trait (append, read, truncate, sync) that kept the old
   byte-stream file format;
2. the WAL in pages of a `BlockDevice`, with a page-framed log format.

Nobody uses Relvar yet, so changing the on-disk format costs nothing: there
are no existing logs to migrate.

## Decision

Use option 2. The WAL is CRC-checked pages on its own `BlockDevice`, the
same trait the heaps use. That gives one device abstraction for all
storage.

```mermaid
flowchart TB
  E[PersistentEngine] --> W["WalManager&lt;D: BlockDevice&gt;"]
  E --> H["HeapFile&lt;D: BlockDevice&gt;"]
  W --> FB1["FileBlockDevice: wal.log (std)"]
  W --> MB1[MemBlockDevice]
  W --> XB1[Board: WAL partition]
  H --> FB2["FileBlockDevice: heap files (std)"]
  H --> MB2[MemBlockDevice]
  H --> XB2[Board: heap partition]
```

### Layout (`relvar_storage_core::wal_page`)

> [ADR 0003](0003-wal-truncation-at-checkpoint.md) later added a second
> header slot (magic `RELVWAL5`), moving the tail slots to pages 2 and 3
> and the home pages to 4 and up, so a checkpoint can restart the log.
> The layout below is the one this ADR decided.

```text
page 0      : header [magic "RELVWAL4"][epoch u64][crc32 u32][zeros…]
pages 1, 2  : the two tail slots
pages 3..   : home pages; stream page k lives at page 3 + k

data page   : [crc32 u32][epoch u64][index u64][seq u64][count u32]
              [used u32][payload: low 31 bits of `used` bytes][zeros…]
```

All integers are little-endian.

- The record frames, `[lsn u64][len u64][postcard record][crc32]`
  (`encode_frame` / `decode_frames`), form one byte stream that is cut into
  page-sized pieces. `index` is a page's position in that stream.
- **Full pages go home once.** When stream page `k` is full, it is written
  to page `3 + k`, which has never held durable data. It is never written
  again.
- **The tail alternates between two slots.** The last, partly filled
  stream page (the tail) is kept in a tail slot. Each flush that extends it
  writes the new copy to the slot that does *not* hold the current copy.
  The top bit of `used` marks a slot copy.
- So **a durable page is never written over**, and a torn write can only
  damage the flush in progress. A small commit rewrites one page, and the
  log does not grow.
- `seq` numbers flush attempts (a retry after an error gets a new one), and
  `count` is how many pages the attempt writes. A flush is **complete** when
  all `count` of its pages are valid.
- Each data page's CRC covers everything after the CRC up to the end of
  its payload, so a torn page fails the check.
- **Epochs.** `create_on` gives the new log an epoch higher than any it
  finds on the device, even in pages with a damaged header. A page from an
  older log therefore never reads as part of the new one.

```mermaid
sequenceDiagram
  participant C as Commit
  participant W as WalManager
  participant D as BlockDevice
  C->>W: log(records)
  C->>W: flush()
  Note over W: stream = tail + buffer, cut into pages
  W->>D: write_page(3 + k, …) for each page that became full
  W->>D: write_page(other slot, new tail)
  W->>D: flush() (fsync)
  W-->>C: durable
```

### Recovery (`WalManager::open_on`)

1. **Torn creation.** A blank device, a partial first page that is the
   start of a header, or a damaged header with no data pages means
   `create_on` crashed. The log is re-initialized empty.
2. **Scan.** Every data page is read and checked. Pages that decode but
   sit in the wrong place (a home page at the wrong position, or a slot
   copy outside the slots) count as damaged.
3. **The last complete flush.** The last acknowledged flush is always
   complete on the device: later flushes write only home pages past its
   end and the slot it did not use. So the log is the state that the
   complete flush with the highest `seq` left: the home pages from stream
   page 0 up to the first gap, then that flush's tail copy, if it wrote
   one. A flush that was not acknowledged but did reach the device in full
   counts too. That is the same as a sync that succeeded just before the
   crash.
4. **Discard.** Pages of a later, unfinished flush (a higher `seq`) and
   damaged pages are zeroed on the device. An older valid copy in the
   unused slot is harmless and kept: the next flush writes over it.
5. **Corruption.** A valid home page past a gap, or a tail copy that does
   not follow the home pages, means a page that was once durable is
   damaged. That is corruption, and `open_on` fails without changing the
   device. Damage to the last flush's own pages looks like a torn write
   and rolls back to the flush before it, as with any WAL.
6. **Frames.** Flushes hold whole frames, so a frame that does not decode
   inside the recovered stream is corruption, not a torn write.

A property test (`crash_mid_flush_keeps_every_earlier_flush`) crashes a
flush with every subset of its page writes landing and one page maybe torn,
and checks that reopening finds every earlier record and either all of the
last flush or none of it.

### Catalog (`relvar_storage_core::blob`)

The catalog stays JSON. `serde_json` works with `alloc` alone, so the format
is the same on every target. It changes as a whole, so it is stored as one
blob on its own `BlockDevice` (`catalog.db` on a host), replaced
atomically:

```text
pages 0, 1 : superblocks [magic "RELVBLB1"][generation][start][len]
             [blob crc32][superblock crc32]
pages 2..  : blob extents: `len` bytes from page `start`
```

- A save writes the new JSON to pages the live extent does not use (before
  it if it fits, after it otherwise) and syncs. Then it writes a superblock
  with the next generation to the slot that does not hold the live one, and
  syncs again.
- A load takes the valid superblock with the highest generation and checks
  the blob against its CRC. A torn superblock fails its own CRC, so the
  previous one is used, and its extent was never written over.
- The first save on a blank device writes an empty blob's superblock first.
  So a device with data pages always has a valid superblock, and one
  without any (and no longer than the two superblock pages) is a first save
  that tore: an empty catalog. Data with no valid superblock, or a blob
  that fails its CRC, is corruption.
- This replaces the host's write-temp-file, fsync, rename and fsync-directory
  protocol, which needed a file system.
- The catalog records each relation's heap file by name, relative to the
  database, instead of by absolute path. So a database directory can move.

### The engine over a device provider (`relvar_storage::provider`)

`PersistentEngine<P: DeviceProvider>` gets every device by name from a
provider: `wal.log`, `catalog.db` and `<relvar>.heap`. The provider opens,
creates and removes them.

```mermaid
flowchart LR
  E["PersistentEngine&lt;P&gt;"] --> P{{"P: DeviceProvider"}}
  P --> D["DirectoryProvider (std): files in a locked directory"]
  P --> M["MemProvider: shared memory devices"]
  P --> B["Board provider: flash partitions"]
```

- `DirectoryProvider` (std) is the default with `std`. It holds the
  directory's `LOCK` file, so `PersistentEngine::open(path)` keeps its
  one-engine-per-directory rule. The engine drops the provider last, so the
  lock outlives every open device.
- `MemProvider` keeps the devices in memory, and clones share them. Dropping
  an engine and opening another on a clone is a reopen. It runs the whole
  engine without `std`, and CI does that.
- Device errors become `Debug` strings (`WalError::Device`,
  `CatalogError::Device`, `HeapError::Device`), so any board driver's error
  type works.
- The engine hands out transaction ids from a plain counter under
  `&mut self`, not an atomic, so it stays `Send + Sync` on Cortex-M, which
  has no 64-bit atomics.
- The facade's `storage` feature no longer implies `std`.
  `relvar::open_on(provider)` works everywhere, and `relvar::open(path)`
  needs `std`.

## Consequences

- **One device trait for all storage.** A board can give the WAL its own
  partition, or its own range of a shared flash part, through the same
  `BlockDevice` driver as the heaps.
- **The on-disk WAL changes.** `wal.log` is now pages, with magic
  `RELVWAL4`. The old byte-stream format (`RELVAR01` and `RELVAR02`) and its
  legacy decoder are removed. No migration is needed (see Context).
- **Space and speed per flush.** A small flush costs one page write and a
  sync, and the log grows only when a page fills. An earlier draft started
  every flush on a fresh page. That cost 4 KB of log per commit and made the
  write benchmarks 15 to 32% slower than the old byte-stream WAL. With the
  tail slots, they are on par with it (see the PR for numbers). The log
  still only grows, capped at `MAX_WAL_SIZE`: truncating it at checkpoint is
  follow-up work, done in [ADR 0003](0003-wal-truncation-at-checkpoint.md).
- **Flash wear.** The two tail slots take most of the writes. On flash
  without a wear-levelling layer, the board's driver should spread them.
- **Discarding a torn tail writes zero pages** instead of truncating a file,
  so it works on any device.
- The WAL is still read into memory in full for recovery. Streaming
  recovery for small-RAM targets is separate work.

## Rejected: a `LogDevice` trait

A byte-stream trait would have kept the old file format byte-identical, and
it maps naturally onto a flash log partition. But it adds a second device
abstraction that every board must implement. Since there are no existing
logs to keep readable, its main advantage does not apply.
