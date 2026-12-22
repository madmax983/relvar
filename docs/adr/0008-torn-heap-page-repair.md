# ADR 0008: Checksummed heap pages and a before-image page journal

- Status: proposed
- Date: 2026-12-12
- Issue: #1266
- Builds on: [ADR 0003](0003-wal-truncation-at-checkpoint.md),
  [ADR 0007](0007-deterministic-simulation-testing.md)

## Context

A heap page is rewritten in place. If power fails while the device writes
it, the page can tear: some 512-byte sectors hold the new image and the
rest hold the old one. DST (ADR 0007) showed what happened next. Heap
pages had no checksum and recovery had no copy of the page, so committed
tuples vanished or changed value with no error, or a scan failed with
`Tuple does not conform to relation type`. About 10 of the first 200 seeds
failed once heap pages could tear, so the DST sweep assumed 4 KiB atomic
heap writes.

The WAL and the catalog already survive torn pages (CRC-framed WAL pages,
two header slots, alternating catalog superblocks). Heap pages had neither
a CRC nor anything to restore from: WAL records are logical, and recovery
only undoes uncommitted versions. It never redoes anything.

The issue listed four options:

1. a per-page CRC, which detects a torn page but cannot repair it;
2. full-page images in the WAL (PostgreSQL's `full_page_writes`);
3. a double-write area (InnoDB);
4. requiring 4 KiB atomic writes from every `BlockDevice`.

Option 4 is not true of all flash or spinning disks. Option 1 alone turns
silent corruption into a database that cannot be read. So a CRC is
needed, plus a second copy to restore from.

Which copy? Recovery here is undo-only, and the engine flushes a heap
before it writes the commit record (WAL-before-data). So a page that tears
was written after the heap's last successful flush, and whatever any
committed transaction left on that page was durable at that flush. The
page's image as of the last flush (its **before-image**) is therefore
always a correct page to go back to. Anything it lacks belongs to
transactions that never committed, which recovery's undo pass handles
anyway. A redo-style full-page image (option 2) would also need redo
recovery, which this engine does not have.

## Decision

### 1. Every heap page carries a CRC-32

The page framing (`relvar_storage_core::page`) becomes:

```text
[data_length u32 LE][crc32 u32 LE][data …][zero padding to 4096]
```

The CRC covers the whole page except its own field. `page_image_is_intact`
accepts a page whose CRC matches, or an all-zero page (never written).
`Page::from_bytes` fails with `PageError::ChecksumMismatch` otherwise, so
a torn or corrupt page is a loud error, never wrong data. The length field
shrinks from 8 bytes to 4 so the header stays 8 bytes and the page's
capacity does not change. Relvar has no users, so there is no migration.

The CRC now runs over 4 KiB on every page read. With the byte-at-a-time
table loop that made a page read several times slower, so `crc` now uses
the `crc32fast` crate (`no_std`; SIMD with runtime CPU detection under
`std`, slicing-by-16 otherwise), behind an incremental `Crc32` type. Tests
check it against the old table loop. The WAL and the catalog use it too.

### 2. A page journal per heap: `JournaledDevice`

`relvar_storage_core::page_journal::JournaledDevice` wraps the heap's
device (`<name>.heap`) with a second device, its journal
(`<name>.heap.journal`).

- Writes stay in memory until the heap is flushed, or until more than
  1024 pages (4 MiB) are dirty. Reads see them.
- An **epoch** runs from one successful flush of the heap device to the
  next. Before a page is handed to the heap device for the first time in
  an epoch, its before-image is appended to the journal, tagged with the
  epoch. All new entries of a batch go out with **one** journal flush, and
  only then are the pages written to the heap device.
- When the heap device's flush succeeds, the epoch ends. The journal's
  seal page is overwritten with that epoch, without a flush of its own
  (the next batch's journal flush makes it durable), and the next epoch's
  entries reuse the slots from the start. Entries at or below the seal are
  stale.
- When a heap is opened, every page that fails its CRC and has a live
  journal entry is put back to the image of its newest entry (highest
  epoch), the heap device is flushed, and the journal is sealed.

```text
page 0          : seal  [magic "RELVPJS1"][sealed epoch u64][crc32 u32][zeros…]
page 1 + 2k     : entry [magic "RELVPJ01"][epoch u64][page_id u64][crc32 u32][zeros…]
page 1 + 2k + 1 : the entry's before-image
```

An entry's CRC covers its header and its image, so a torn entry is
ignored. That is safe because a batch writes no heap page until all its
entries are durable. A seal rather than a truncation keeps the journal
file's size fixed, so a commit changes no file metadata (a first version
truncated the journal after every flush, and the metadata sync that forced
cost a measurable share of every commit). Only an epoch that journaled
more than 1024 pages truncates the journal when it ends.

The seal also keeps stale entries from being used. A page that fails its
CRC with no live entry was corrupted by something other than a crash (the
medium, another writer), and repairing it from a stale before-image would
silently drop the commits since. It is left alone, and reading it fails.
If a crash loses a seal write, the last epoch's entries stay live, which
weakens only that case: newer epochs' entries still win.

Why the newest entry is the right one: a page can only tear while a write
to it is in flight, that is, after the last successful flush. Its first
write since then was preceded by a durable entry for the current epoch
holding exactly the flushed image. Epochs only grow (a reopened device
starts above every entry on disk), so no older entry can win. A failed
flush does not end the epoch, so pages written before it stay protected.

```mermaid
sequenceDiagram
  participant E as commit / checkpoint
  participant J as JournaledDevice
  participant L as journal device
  participant H as heap device
  E->>J: write_page (buffered)
  E->>J: flush()
  J->>H: read before-images (not yet written this epoch)
  J->>L: append entries (epoch e)
  J->>L: flush
  J->>H: write pages
  J->>H: flush
  J->>L: write seal e (no flush)
  Note over J: epoch e + 1
```

`StorageManager` opens every heap this way, creates the journal with the
heap and removes it with the relvar.

### 3. Scans no longer stop at the first empty page

Heap scans, recovery's undo pass, GC and the key-index rebuild used to stop
at the first empty page, while inserts allocate up to the device's page
count. A crash that loses a page's first write while a later page survives
(or a repair that puts a fresh page back to zeros) would then hide the
later page from undo and GC. Its dead versions would stay on disk, and once
a quiescent checkpoint raised the committed watermark (ADR 0003) past their
creator, they could come back as committed tuples. Every loop now runs to
the device's page count and skips empty pages.

### 4. `PersistentEngine::needs_reopen`

The torn-page DST profiles fail flushes, and that reached a gap in the
harness. A checkpoint that fails while switching to the truncated log
(ADR 0003's commit point) leaves the WAL refusing every operation until a
reopen. When the checkpoint is automatic, the harness used to carry on and
then reported the refusals as bugs. `needs_reopen` lets a caller see that
state, and the harness now crashes and recovers when it is set, as it does
after any fault that fails an operation.

## Proof and tests

- **Verus** (`verify/verus/page_journal.rs`), a model of one page under
  the protocol: `theorem_crash_then_repair_is_whole` (after any crash and
  the repair, the page is whole and is either its image at the last
  successful flush or an image written since),
  `lemma_untouched_page_is_kept`, `lemma_newest_is_flushed`, and the
  invariant kept by every step: journaling, a write, a successful flush,
  a failed flush that keeps or drops dirty data, a journal batch cut
  short, sealing the journal and recovery itself.
- **Runtime twin of the theorem:** the proptest
  `page_journal::tests::prop_every_page_recovers_whole` runs random
  writes, flushes, failed flushes and crashes (lose, keep or tear each
  pending write) against `JournaledDevice` and checks the same property.
- **Unit tests** for torn first writes, stale entries, a lost seal, torn
  journal entries, failed flushes, spilling, sealing and shrinking; page
  framing tests that tear an image every possible way at sector
  granularity and flip every bit.
- **Engine tests** (`persistent_engine/tests/torn_pages.rs`): the journal
  lives and dies with its heap, committed pages are checksummed and leave
  no live journal entry behind, and a page corrupted outside a crash fails
  loudly.
- **DST:** the torn-page profiles now tear every device, heaps and
  journals included, and fail flushes so that crashes land in the middle
  of an fsync (heap writes are only in flight then). A fifth profile adds
  Linux `fsync` semantics. 5000 seeds pass. With the repair disabled,
  about 3% of seeds fail (30 of the first 1000), so the sweep does
  exercise it.

## Consequences

- A torn heap page no longer loses committed data, on any medium. A page
  corrupted by anything other than a crash is an error, not wrong data.
- A heap flush costs two flushes (journal, then heap) instead of one, plus
  two 4 KiB journal writes and one 4 KiB read per page first written in
  the epoch. A durable commit goes from three fsyncs to four. Heap writes
  are batched in memory until the flush, so repeated writes to a page
  between flushes reach the device once. `FileBlockDevice::flush` now uses
  `fdatasync` instead of `fsync`: it still makes the data and the file
  length durable, without the timestamps, which makes every flush cheaper.

### Performance

Criterion A/B against trunk on the same machine (noise here is about
15%; median times):

| Benchmark | Trunk | This change | Change |
|-----------|------:|------------:|-------:|
| `v10_single_inserts/20` (durable autocommits) | 6.52 ms | 8.34 ms | +28% |
| `v10_single_inserts/100` | 28.3 ms | 31.5 ms | +11% |
| `v10_bulk_insert/20` | 1.10 ms | 1.35 ms | +23% |
| `v10_bulk_insert/100` | 1.79 ms | 1.92 ms | +7% |
| `mvcc_300_autocommits/auto_checkpoint_disabled` | 5.49 ms | 1.65 ms | −70% |
| `mvcc_store_relation_1000_tuples` | 6.66 ms | 5.58 ms | −16% |
| `mvcc_reopen_after_300_commits/full_log` | 663 µs | 385 µs | −42% |
| `mvcc_rollback_single_insert` | 659 µs | 777 µs | +18% |
| `page_read/1000` (CRC on every read) | 0.36 µs | 0.45 µs | +24% |
| `heap_scan/500` | 297 µs | 356 µs | +20% |
| `heap_load_relation/500` | 341 µs | 333 µs | −3% |

The first version (byte-at-a-time CRC, journal truncated after every
flush, `fsync`) made page reads seven times slower and durable
autocommits 65–85% slower; `crc32fast`, the seal page and `fdatasync`
brought it to the numbers above. What remains on the commit path is the
fourth fsync. Putting the before-images in the WAL, which is flushed
before the heaps anyway, would remove it, at the cost of coupling the heap
to the WAL and 4 KiB of WAL per page per commit; that is left for later.
(Superseded by [ADR 0011](0011-commit-by-log-only-and-redo.md): a commit
no longer flushes the heap or its journal, so the fourth fsync is gone.)
- A heap uses up to 4 MiB of memory for dirty pages between flushes. A
  larger transaction spills to the device early, still journaled.
- Each relvar has a second device. On a directory provider that is a
  second file, a few pages long.
- `relvar-storage-core` gains one dependency, `crc32fast`.
- The heap page format changed (4-byte length, CRC). Older heap files do
  not open; Relvar has no users, so none are migrated.
- The journal protects heap pages only. The WAL and the catalog keep
  their own torn-page handling.
