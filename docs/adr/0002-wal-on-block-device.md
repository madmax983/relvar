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

```text
page 0 (header): [magic "RELVWAL3"][epoch u64 LE][crc32 u32 LE][zeros…]
page n >= 1    : [crc32 u32 LE][epoch u64 LE][index u64 LE][used u32 LE]
                 [payload: low 30 bits of `used` bytes][zeros…]
```

- The payloads of pages 1, 2, … in order form a stream of the existing
  record frames, `[lsn u64][len u64][postcard record][crc32]`
  (`encode_frame` / `decode_frames`).
- Bit 30 of `used` marks the **first** page of a flush, and bit 31 marks
  the **last**.
- **Each flush starts on a fresh page** and holds whole frames. A page that
  holds durable records is never rewritten, so a torn write can only
  damage the flush in progress.
- Each data page's CRC covers its epoch, index, `used` and payload. The
  index catches a page written to the wrong place.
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
  W->>D: write_page(n, first, start bit)
  W->>D: write_page(n+1..m, …)
  W->>D: write_page(m, last, end bit)
  W->>D: flush() (fsync)
  W-->>C: durable
```

### Recovery (`WalManager::open_on`)

1. **Torn creation.** A blank device, a partial first page that is the
   start of a header, or a damaged header with no data pages means
   `create_on` crashed. The log is re-initialized empty.
2. **Scan.** Data pages are read in order. The log ends after the last page
   that carries the end mark. Pages after that point belong to a flush
   whose sync never returned, so it was never acknowledged. Those pages are
   zeroed on the device, and the next flush is written over them.
3. **Corruption.** Pages within one unsynced flush may reach the device in
   any order, but only a flush's first page carries the start mark. A
   damaged page followed by a valid page with a start mark therefore proves
   that a later flush began after the damaged page was synced. That is
   corruption, and `open_on` fails without changing the device.
4. **Frames.** Flushes hold whole frames, so a frame that does not decode
   inside completed flushes is corruption, not a torn write.

### Catalog

The catalog stays JSON. `serde_json` works with `alloc` alone, so the format
is the same on every target. Moving its storage onto a device is the next
part of #1250.

## Consequences

- **One device trait for all storage.** A board can give the WAL its own
  partition, or its own range of a shared flash part, through the same
  `BlockDevice` driver as the heaps.
- **The on-disk WAL changes.** `wal.log` is now pages, with magic
  `RELVWAL3`. The old byte-stream format (`RELVAR01` and `RELVAR02`) and its
  legacy decoder are removed. No migration is needed (see Context).
- **Space per flush.** Every flush takes at least one page, so a single
  commit costs 4 KB of log. That is fine on a host. On flash it argues for
  WAL truncation at checkpoint, which does not exist yet (the log only
  grows, capped at `MAX_WAL_SIZE`), and possibly for packing small flushes.
  Both are follow-up work.
- **Discarding a torn tail writes zero pages** instead of truncating a file,
  so it works on any device.
- The WAL is still read into memory in full for recovery. Streaming
  recovery for small-RAM targets is separate work.

## Rejected: a `LogDevice` trait

A byte-stream trait would have kept the old file format byte-identical, and
it maps naturally onto a flash log partition. But it adds a second device
abstraction that every board must implement. Since there are no existing
logs to keep readable, its main advantage does not apply.
