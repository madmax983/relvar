# ADR 0002: The WAL and catalog on bare-metal storage

- Status: proposed (the WAL seam is implemented; the catalog follows)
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
- after a crash it is cut back to its last valid frame (a torn append);
- `fsync` after a group of appends is what makes a commit durable.

Two ways to put it on a device were considered.

1. **A new `LogDevice` trait** in `relvar-storage-core`: `len`, `read_at`,
   `append`, `truncate` and `sync` over a byte stream.
2. **Reserved pages of a `BlockDevice`**: store the WAL in pages of the
   same device as the heaps, behind a page-framed log format.

## Decision

Use option 1: a `LogDevice` trait.

```mermaid
flowchart TB
  E[PersistentEngine] --> W["WalManager&lt;L: LogDevice&gt;"]
  E --> H["HeapFile&lt;D: BlockDevice&gt;"]
  W --> FL[FileLogDevice: WAL file, std]
  W --> ML[MemLogDevice: RAM, tests and bring-up]
  W --> XL[Board log partition: flash driver]
  H --> FB[FileBlockDevice: heap file, std]
  H --> MB[MemBlockDevice]
  H --> XB[Board page partition]
```

- `relvar_storage_core::log_device::LogDevice` states the contract:
  appends are readable at once and durable after `sync`, reads past the end
  fail rather than zero-fill, and `truncate` never grows the log.
- `MemLogDevice` (no_std) is the reference implementation. A proptest
  checks that it refines a `Vec<u8>` model.
- `relvar_storage::FileLogDevice` (std) treats the existing WAL file's bytes
  as the log, so **the WAL format on disk is unchanged**: the `RELVAR01` and
  `RELVAR02` magic, the frames and the CRCs.
- `WalManager<L: LogDevice = DefaultLogDevice>` adds `create_on` and
  `open_on`. The path-based `create` and `open` stay as std conveniences.
  `DefaultLogDevice` is `FileLogDevice` with `std` and `MemLogDevice`
  without it.
- Recovery (`analyze`, `recover`) is generic over the device, so torn-frame
  truncation and mid-log corruption detection behave the same everywhere.

### Catalog

The catalog stays JSON. `serde_json` works with `alloc` alone, so the format
is the same on every target, and old catalogs need no migration. It will be
stored as one blob on a device: a `LogDevice` that is truncated and
rewritten, or a small blob-store trait if atomic replacement on flash needs
its own contract. That choice belongs to the PR that moves the catalog.

## Consequences

- Existing databases open unchanged: no WAL migration and no format
  version bump.
- A board needs two storage partitions, a page partition (`BlockDevice`)
  and a log partition (`LogDevice`). Flash parts are usually partitioned
  this way anyway, and a log partition maps directly to append-only
  programming with erase-on-truncate.
- `truncate` only ever cuts back to a frame boundary near the end (torn
  writes), or to zero when a log is re-created. A flash `LogDevice` can
  implement it cheaply by recording the new end in a small header, without
  erasing data.
- The WAL is still read into memory in full for recovery, capped at
  `MAX_WAL_SIZE`. Streaming recovery for small-RAM targets is separate
  work.

## Rejected: reserved `BlockDevice` pages

Storing the WAL in pages would need a new page-framed log format next to
the current byte-framed one. Existing WAL files would need migrating, or two
formats would need maintaining forever. Mapping a sequential log onto
random-access pages would also add a layer (a page cursor, a partial last
page, and torn-page detection on top of torn-frame detection) that a log
partition does not need.
