//! WAL manager for coordinating log writes and flushes.
//!
//! The WalManager maintains a buffer of log records and coordinates their
//! writing to the log's block device. It provides group commit: many
//! records are batched into one flush and one device sync.
//!
//! The log lives in its own [`BlockDevice`] (see ADR 0002). Page 0 is a
//! header holding the log's epoch. The CRC-framed records
//! (`[lsn u64][len u64][postcard payload][crc32]`) form a byte stream cut
//! into pages: full pages are written once to their home page, and the
//! partly filled last page alternates between two tail slots, so a small
//! flush rewrites one page and never overwrites a durable one. Each page
//! has its own CRC and names its flush and that flush's page count, so a
//! crash mid-flush is detected and discarded on open
//! ([`relvar_storage_core::wal_page`] has the layout).
//!
//! A checkpoint truncates the log with [`WalManager::restart`]: a new log
//! under a new epoch, holding one record, replaces the old one in a single
//! header write (ADR 0003).

use super::error::WalError;
use super::{Lsn, WalRecord, decode_frames, encode_frame};
use crate::storage::heap::DefaultBlockDevice;
use alloc::string::ToString;
use alloc::vec::Vec;
use relvar_storage_core::device::BlockDevice;
use relvar_storage_core::page::{PAGE_SIZE, PageId};
use relvar_storage_core::wal::WalError as CoreWalError;
use relvar_storage_core::wal_page::{
    DATA_PAGE_CAPACITY, FIRST_HOME_PAGE, HEADER_SLOTS, PageMeta, TAIL_SLOTS, WAL_PAGE_MAGIC,
    WalPageError, decode_data_page, decode_header, encode_data_page, encode_header, home_page,
};
#[cfg(feature = "std")]
use std::path::Path;

/// Default WAL buffer size (1MB).
///
/// This allows batching many small records before flushing to disk.
pub const DEFAULT_BUFFER_SIZE: usize = 1024 * 1024;

/// Maximum allowed WAL size (2GB) before rotation is required to prevent OOM.
pub const MAX_WAL_SIZE: u64 = 2 * 1024 * 1024 * 1024;

/// Maps a block device's error to [`WalError::Device`].
///
/// `BlockDevice::Error` is only bounded by [`core::fmt::Debug`], so the
/// error is kept as its `Debug` rendering, as the heap file does. Any
/// device works, including a board's own driver.
fn device_error<E: core::fmt::Debug>(error: E) -> WalError {
    WalError::Device(alloc::format!("{error:?}"))
}

/// Maps a framing error from the storage core to the host [`WalError`].
///
/// Serialization failures keep the precise `Record` variant; anything else
/// (unreachable on encode, but the type allows it) becomes `Corrupted`.
fn map_frame_error(lsn: Lsn, error: CoreWalError) -> WalError {
    match error {
        CoreWalError::Record(record_error) => WalError::Record(record_error),
        other => WalError::Corrupted(lsn, other.to_string()),
    }
}

/// Manages write-ahead logging operations.
///
/// The WalManager coordinates logging, buffering, and flushing of WAL records.
/// It implements a simple single-buffer design with automatic flushing when
/// the buffer reaches capacity.
///
/// # Examples
///
/// ```ignore
/// let mut wal = WalManager::create_on(MemBlockDevice::new()).unwrap();
///
/// // Log a transaction begin
/// let txn_id = TransactionId::new(1);
/// let lsn = wal.log(WalRecord::Begin { txn_id }).unwrap();
///
/// // Flush ensures durability
/// wal.flush().unwrap();
/// ```
pub struct WalManager<D: BlockDevice = DefaultBlockDevice> {
    /// The block device the log's pages live on (the WAL file on a host, a
    /// flash partition on a board).
    device: D,

    /// This log's epoch: every page it writes carries it, so pages from an
    /// older log on the same device never read as part of this one.
    epoch: u64,

    /// Which of [`HEADER_SLOTS`] holds this log's header. A restart writes
    /// the new header to the other one.
    header_slot: usize,

    /// The highest epoch found anywhere on the device (or written by this
    /// manager): a restart's new epoch is above it.
    highest_epoch: u64,

    /// Set when a restart failed while writing its header: the device may
    /// hold either log, so every operation fails until the device is
    /// reopened.
    indeterminate: bool,

    /// Stream pages that are full and written to their home pages; the
    /// tail is stream page `full_pages`.
    full_pages: u64,

    /// Bytes of the tail: the partly filled last stream page (always
    /// shorter than a page's capacity).
    tail: Vec<u8>,

    /// Which of [`TAIL_SLOTS`] holds the durable copy of the tail, if the
    /// tail is not empty. The next flush writes the other slot.
    tail_slot: Option<usize>,

    /// Sequence number of the next flush attempt.
    next_seq: u64,

    /// Current LSN (next to be assigned).
    current_lsn: Lsn,

    /// In-memory buffer for log records.
    buffer: Vec<u8>,

    /// Maximum buffer size before automatic flush.
    buffer_capacity: usize,

    /// LSN of the last flushed record.
    flush_lsn: Lsn,

    /// Test-only failure injection: when set, the next [`WalManager::log`]
    /// call fails instead of logging.
    #[cfg(test)]
    fail_next_log: bool,

    /// Test-only failure injection: when set, the next [`WalManager::flush`]
    /// call fails instead of flushing.
    #[cfg(test)]
    fail_next_flush: bool,

    /// Test-only failure injection: when `Some(n)`, the `n`th upcoming
    /// [`WalManager::flush`] call fails instead of flushing (0 = the next
    /// flush). Lets tests target a specific flush in a multi-flush
    /// operation such as commit.
    #[cfg(test)]
    fail_flush_in: Option<u32>,

    /// Test-only failure injection: when `Some(n)`, the `n`th upcoming
    /// [`WalManager::log`] call fails (0 = the next log). Lets tests fail a
    /// multi-record operation part-way.
    #[cfg(test)]
    fail_log_in: Option<u32>,
}

/// The durable state [`WalManager::open_on`] found on the device.
#[derive(Default)]
struct Scanned {
    /// Frame bytes of the log, in order (home pages, then the tail).
    stream: Vec<u8>,
    /// Stream pages at home.
    full_pages: u64,
    /// Bytes of the tail (also the end of `stream`).
    tail: Vec<u8>,
    /// The tail slot holding the tail.
    tail_slot: Option<usize>,
    /// The highest flush sequence number on the device.
    max_seq: u64,
    /// The highest epoch on the device, in any page, valid or not.
    highest_epoch: u64,
}

impl<D: BlockDevice> WalManager<D> {
    /// Starts a new, empty log on `device` and initializes the manager.
    ///
    /// Anything already on the device is abandoned: the new log's epoch is
    /// higher than that of every page found there, so none of them can be
    /// read as part of it.
    ///
    /// # Errors
    ///
    /// Returns the device's error if the header cannot be written durably.
    pub fn create_on(mut device: D) -> Result<Self, WalError> {
        let epoch = highest_epoch_on(&mut device)?.wrapping_add(1).max(1);
        // The other header slot may hold an older log's header: its epoch
        // is lower, so this one wins.
        device
            .write_page(HEADER_SLOTS[0], &encode_header(epoch))
            .map_err(device_error)?;
        device.flush().map_err(device_error)?;
        Ok(Self::with_state(
            device,
            epoch,
            0,
            Scanned {
                highest_epoch: epoch,
                ..Scanned::default()
            },
            Lsn::new(0),
        ))
    }

    /// Opens the log on `device`, recovering from a crash mid-flush.
    ///
    /// The log is the state the last *complete* flush left: every page that
    /// flush wrote is valid. Pages of a later, unfinished flush were never
    /// acknowledged as durable (their sync never returned), so they are
    /// discarded: zeroed on the device. A damaged page *before* the end of
    /// the last complete flush is corruption in the middle of the log and is
    /// rejected; nothing is changed then. A device
    /// with no valid header and no data pages (a crash during
    /// [`create_on`](Self::create_on)) holds no records and is
    /// re-initialized.
    ///
    /// # Errors
    ///
    /// Returns the device's error if pages cannot be read or written.
    /// Returns `WalError::Corrupted` if the header is invalid or records are
    /// damaged in the middle of the log.
    /// Returns `WalError::TooLarge` if the log exceeds [`MAX_WAL_SIZE`].
    pub fn open_on(mut device: D) -> Result<Self, WalError> {
        let log_bytes = device.page_count().saturating_mul(PAGE_SIZE as u64);
        if log_bytes > MAX_WAL_SIZE {
            return Err(WalError::TooLarge(log_bytes, MAX_WAL_SIZE));
        }

        let (header_slot, epoch) = match read_headers(&mut device)? {
            Headers::Valid { slot, epoch } => (slot, epoch),
            Headers::TornCreation => {
                // `create_on` crashed before its header was durable, so no
                // record was ever written.
                return Self::create_on(device);
            }
            Headers::Invalid(error) => return Err(error),
        };

        let scanned = scan_pages(&mut device, epoch)?;

        // Frames never straddle a flush boundary, so a frame that does not
        // decode inside completed flushes is corruption, not a torn write.
        let mut last_lsn = Lsn::new(0);
        for item in decode_frames(&scanned.stream) {
            let (lsn, _) = item.map_err(|e| WalError::Corrupted(last_lsn, e.to_string()))?;
            last_lsn = lsn;
        }

        Ok(Self::with_state(
            device,
            epoch,
            header_slot,
            scanned,
            last_lsn,
        ))
    }

    fn with_state(
        device: D,
        epoch: u64,
        header_slot: usize,
        scanned: Scanned,
        last_lsn: Lsn,
    ) -> Self {
        Self {
            device,
            epoch,
            header_slot,
            highest_epoch: scanned.highest_epoch.max(epoch),
            indeterminate: false,
            full_pages: scanned.full_pages,
            tail: scanned.tail,
            tail_slot: scanned.tail_slot,
            next_seq: scanned.max_seq.saturating_add(1),
            current_lsn: last_lsn.next(),
            buffer: Vec::with_capacity(DEFAULT_BUFFER_SIZE),
            buffer_capacity: DEFAULT_BUFFER_SIZE,
            // Everything found on the device is durable.
            flush_lsn: last_lsn,
            #[cfg(test)]
            fail_next_log: false,
            #[cfg(test)]
            fail_next_flush: false,
            #[cfg(test)]
            fail_flush_in: None,
            #[cfg(test)]
            fail_log_in: None,
        }
    }

    /// Logs a record and returns its LSN.
    ///
    /// The record is appended to the in-memory buffer. If the buffer is full,
    /// it is automatically flushed first.
    ///
    /// # Errors
    ///
    /// Returns `WalError::Record` if serialization fails.
    /// Returns the device's error if an automatic flush fails.
    pub fn log(&mut self, record: WalRecord) -> Result<Lsn, WalError> {
        // Test-only failure injection (see `fail_next_log`).
        #[cfg(test)]
        if self.fail_next_log {
            self.fail_next_log = false;
            return Err(WalError::Device("injected WAL log failure".to_string()));
        }
        // Test-only failure injection (see `fail_log_in`).
        #[cfg(test)]
        if let Some(n) = self.fail_log_in {
            if n == 0 {
                self.fail_log_in = None;
                return Err(WalError::Device("injected WAL log failure".to_string()));
            }
            self.fail_log_in = Some(n - 1);
        }

        if self.indeterminate {
            return Err(WalError::Indeterminate);
        }

        let lsn = self.current_lsn;
        let frame = encode_frame(lsn, &record).map_err(|e| map_frame_error(lsn, e))?;

        // Auto-flush if the buffer would overflow.
        if self
            .buffer
            .len()
            .checked_add(frame.len())
            .is_none_or(|len| len > self.buffer_capacity)
        {
            self.flush()?;
        }

        // Assign LSN
        self.current_lsn = self.current_lsn.next();

        // Buffer the framed record.
        self.buffer.extend_from_slice(&frame);

        Ok(lsn)
    }

    /// Flushes the buffer to the device and syncs it.
    ///
    /// The buffered frames extend the log's byte stream. Stream pages that
    /// become full are written to their home pages, which have never held
    /// durable data, and what is left (the new tail) goes to the tail slot
    /// that does not hold the current tail. Then the device is synced. Only
    /// then are the records durable and the buffer cleared. A page holding
    /// durable records is never rewritten, so a torn write can only damage
    /// the flush in progress. A small flush rewrites just the tail: one
    /// page, and the log does not grow.
    ///
    /// # Errors
    ///
    /// Returns the device's error if a write or the sync fails. The buffer is
    /// kept, so a later flush retries the same records.
    pub fn flush(&mut self) -> Result<(), WalError> {
        // Test-only failure injection (see `fail_next_flush`).
        #[cfg(test)]
        if self.fail_next_flush {
            self.fail_next_flush = false;
            return Err(WalError::Device("injected WAL flush failure".to_string()));
        }
        // Test-only failure injection (see `fail_flush_in`): count down to
        // the targeted flush. Note `log`'s auto-flush on buffer overflow
        // also consumes the countdown.
        #[cfg(test)]
        if let Some(n) = self.fail_flush_in {
            if n == 0 {
                self.fail_flush_in = None;
                return Err(WalError::Device("injected WAL flush failure".to_string()));
            }
            self.fail_flush_in = Some(n - 1);
        }

        if self.indeterminate {
            return Err(WalError::Indeterminate);
        }
        if self.buffer.is_empty() {
            return Ok(());
        }

        let mut stream = Vec::with_capacity(self.tail.len() + self.buffer.len());
        stream.extend_from_slice(&self.tail);
        stream.extend_from_slice(&self.buffer);
        let full = (stream.len() / DATA_PAGE_CAPACITY) as u64;
        let new_tail_len = stream.len() % DATA_PAGE_CAPACITY;
        // Pages on the device once this flush lands: the header, the slots
        // and every home page.
        let end_bytes =
            home_page(self.full_pages.saturating_add(full)).saturating_mul(PAGE_SIZE as u64);
        if end_bytes > MAX_WAL_SIZE {
            return Err(WalError::TooLarge(end_bytes, MAX_WAL_SIZE));
        }
        let pages = stream.len().div_ceil(DATA_PAGE_CAPACITY);
        let count =
            u32::try_from(pages).map_err(|_| WalError::TooLarge(end_bytes, MAX_WAL_SIZE))?;

        // Every attempt gets its own number, so pages a failed attempt left
        // behind never count toward a later one.
        let seq = self.next_seq;
        self.next_seq = seq.saturating_add(1);
        let slot = self.tail_slot.map_or(0, |current| 1 - current);

        for (index, chunk) in (self.full_pages..).zip(stream.chunks(DATA_PAGE_CAPACITY)) {
            let tail = chunk.len() < DATA_PAGE_CAPACITY;
            let meta = PageMeta {
                epoch: self.epoch,
                index,
                seq,
                count,
                tail,
            };
            let page = encode_data_page(&meta, chunk)
                .map_err(|e| WalError::Corrupted(self.current_lsn, e.to_string()))?;
            let target = if tail {
                TAIL_SLOTS[slot]
            } else {
                home_page(index)
            };
            self.device
                .write_page(target, &page)
                .map_err(device_error)?;
        }

        // Ensure the pages are durable before acknowledging the records.
        self.device.flush().map_err(device_error)?;

        self.full_pages += full;
        stream.drain(..stream.len() - new_tail_len);
        self.tail = stream;
        self.tail_slot = (new_tail_len > 0).then_some(slot);
        // Update flush LSN to last logged record
        self.flush_lsn = Lsn::new(self.current_lsn.value() - 1);
        self.buffer.clear();

        Ok(())
    }

    /// Whether a failed [`restart`](Self::restart) left the manager unable
    /// to tell which log is durable. It then refuses every operation with
    /// [`WalError::Indeterminate`] until the device is reopened.
    pub const fn is_indeterminate(&self) -> bool {
        self.indeterminate
    }

    /// Truncates the log: replaces it with a new log whose only record is
    /// `base`, and returns `base`'s LSN.
    ///
    /// Every record logged so far is dropped, including any still in the
    /// buffer, so `base` must carry whatever recovery needs from them (the
    /// engine's checkpoint record carries the committed-transaction
    /// watermark). LSNs continue: `base` gets the next one, so they never
    /// repeat across a restart.
    ///
    /// The switch is crash-atomic (ADR 0003, Verus model in
    /// `verify/verus/wal.rs`):
    ///
    /// 1. `base`'s page, under a new epoch above every epoch on the device,
    ///    goes to the tail slot the current log does not use, and the device
    ///    is synced. The current log is untouched, so a crash recovers it.
    /// 2. A header with the new epoch goes to the header slot the current
    ///    log does not use, and the device is synced. This is the commit
    ///    point: the highest valid header's epoch names the log. A torn
    ///    header write fails its CRC, so the current header still wins.
    /// 3. The old log's pages are reclaimed: its tail slot copy is zeroed
    ///    and the device is cut back to the header and tail slots
    ///    ([`BlockDevice::truncate`]). This is not synced: lost, it leaves
    ///    only old-epoch pages, which can never read as part of the new log.
    ///
    /// # Errors
    ///
    /// Returns `WalError::RestartRecordTooLarge` if `base` does not fit in
    /// one page, and `WalError::Record` if it cannot be encoded; nothing is
    /// changed then. Returns the device's error if a write or sync fails:
    /// before the commit point the current log stays in place; if the header
    /// write or its sync fails, the manager becomes
    /// [`Indeterminate`](WalError::Indeterminate) and must be reopened; if
    /// reclaiming fails, the new log is already in place.
    pub fn restart(&mut self, base: WalRecord) -> Result<Lsn, WalError> {
        if self.indeterminate {
            return Err(WalError::Indeterminate);
        }
        let lsn = self.current_lsn;
        let frame = encode_frame(lsn, &base).map_err(|e| map_frame_error(lsn, e))?;
        // The new log is one partly filled page: its tail.
        if frame.len() >= DATA_PAGE_CAPACITY {
            return Err(WalError::RestartRecordTooLarge(frame.len()));
        }
        let epoch = self
            .highest_epoch
            .checked_add(1)
            .ok_or_else(|| WalError::Corrupted(lsn, "WAL epoch overflow".to_string()))?;
        // Never reuse this epoch, even if the restart fails below.
        self.highest_epoch = epoch;

        // 1. The new log's page, in the tail slot the current log does not use.
        let slot = self.tail_slot.map_or(0, |current| 1 - current);
        let meta = PageMeta {
            epoch,
            index: 0,
            seq: 1,
            count: 1,
            tail: true,
        };
        let page =
            encode_data_page(&meta, &frame).map_err(|e| WalError::Corrupted(lsn, e.to_string()))?;
        self.device
            .write_page(TAIL_SLOTS[slot], &page)
            .map_err(device_error)?;
        self.device.flush().map_err(device_error)?;

        // 2. The commit point: the new epoch's header in the other slot.
        let header_slot = 1 - self.header_slot;
        let switched = self
            .device
            .write_page(HEADER_SLOTS[header_slot], &encode_header(epoch))
            .and_then(|()| self.device.flush());
        if let Err(error) = switched {
            self.indeterminate = true;
            return Err(device_error(error));
        }

        let old_tail_slot = self.tail_slot;
        self.epoch = epoch;
        self.header_slot = header_slot;
        self.full_pages = 0;
        self.tail = frame;
        self.tail_slot = Some(slot);
        self.next_seq = 2;
        self.buffer.clear();
        self.current_lsn = lsn.next();
        self.flush_lsn = lsn;

        // 3. Reclaim the old log's pages. They carry an older epoch, so
        // they could never read as part of the new log; this only frees
        // the space.
        if let Some(old) = old_tail_slot {
            self.device
                .write_page(TAIL_SLOTS[old], &[0u8; PAGE_SIZE])
                .map_err(device_error)?;
        }
        // No sync: a crash that loses the reclaim leaves old-epoch pages,
        // which open discards, and the next flush syncs the device anyway.
        self.device
            .truncate(FIRST_HOME_PAGE)
            .map_err(device_error)?;
        Ok(lsn)
    }

    /// Bytes of record frames in the durable log (not counting the
    /// buffer). A restart brings it back down to one record.
    #[must_use]
    pub fn log_bytes(&self) -> u64 {
        self.full_pages
            .saturating_mul(DATA_PAGE_CAPACITY as u64)
            .saturating_add(self.tail.len() as u64)
    }

    /// Gives back the block device, dropping records still in the buffer.
    ///
    /// Unflushed records were never durable, so this is what a crash leaves
    /// behind: reopen the device with [`open_on`](Self::open_on) to recover.
    /// Call [`flush`](Self::flush) first to keep them.
    pub fn into_device(self) -> D {
        self.device
    }

    /// Returns the current LSN (next LSN to be assigned).
    pub fn current_lsn(&self) -> Lsn {
        self.current_lsn
    }

    /// Returns the LSN of the last flushed record.
    pub fn flush_lsn(&self) -> Lsn {
        self.flush_lsn
    }

    /// Returns the current buffer size in bytes.
    pub fn buffer_size(&self) -> usize {
        self.buffer.len()
    }

    /// Checks if the buffer is empty.
    pub fn is_buffer_empty(&self) -> bool {
        self.buffer.is_empty()
    }

    /// Makes the next [`log`](Self::log) call fail (test-only).
    #[cfg(test)]
    pub fn inject_next_log_failure(&mut self) {
        self.fail_next_log = true;
    }

    /// Makes the next [`flush`](Self::flush) call fail (test-only).
    #[cfg(test)]
    pub fn inject_next_flush_failure(&mut self) {
        self.fail_next_flush = true;
    }

    /// Makes the `n`th upcoming [`flush`](Self::flush) fail (test-only).
    #[cfg(test)]
    pub fn inject_flush_failure_in(&mut self, n: u32) {
        self.fail_flush_in = Some(n);
    }

    /// Makes the `n`th upcoming [`log`](Self::log) fail (test-only).
    #[cfg(test)]
    pub fn inject_log_failure_in(&mut self, n: u32) {
        self.fail_log_in = Some(n);
    }

    /// Clears every injected failure (test-only).
    #[cfg(test)]
    pub fn clear_injected_failures(&mut self) {
        self.fail_next_log = false;
        self.fail_next_flush = false;
        self.fail_flush_in = None;
        self.fail_log_in = None;
    }

    /// Scans all WAL records from the beginning.
    ///
    /// Flushes the buffer first, then reads every record on the device.
    ///
    /// # Errors
    ///
    /// Returns the device's error if reading fails.
    /// Returns `WalError::Corrupted` if a record cannot be decoded.
    pub fn scan(&mut self) -> Result<Vec<(Lsn, WalRecord)>, WalError> {
        self.flush()?;

        let mut stream = Vec::new();
        let mut page = [0u8; PAGE_SIZE];
        let reads = (0..self.full_pages)
            .map(home_page)
            .chain(self.tail_slot.map(|slot| TAIL_SLOTS[slot]));
        for page_id in reads {
            self.device
                .read_page(page_id, &mut page)
                .map_err(device_error)?;
            let data = decode_data_page(&page, self.epoch).map_err(|e| {
                WalError::Corrupted(self.flush_lsn, alloc::format!("page {page_id}: {e}"))
            })?;
            stream.extend_from_slice(data.payload);
        }

        let mut records = Vec::new();
        let mut last_lsn = Lsn::new(0);
        for item in decode_frames(&stream) {
            let (lsn, record) = item.map_err(|e| WalError::Corrupted(last_lsn, e.to_string()))?;
            last_lsn = lsn;
            records.push((lsn, record));
        }
        Ok(records)
    }
}

#[cfg(feature = "std")]
impl WalManager<crate::device::FileBlockDevice> {
    /// Creates a new WAL file at `path` (replacing any file there) and
    /// initializes the manager.
    ///
    /// # Errors
    ///
    /// Returns `WalError::Io` if file creation or the header write fails.
    pub fn create<P: AsRef<Path>>(path: P) -> Result<Self, WalError> {
        Self::create_on(crate::device::FileBlockDevice::create(path)?)
    }

    /// Opens the existing WAL file at `path` (see
    /// [`open_on`](Self::open_on)).
    ///
    /// # Errors
    ///
    /// Returns `WalError::Io` if the file cannot be opened, and otherwise
    /// what [`open_on`](Self::open_on) returns.
    pub fn open<P: AsRef<Path>>(path: P) -> Result<Self, WalError> {
        // `FileBlockDevice::open` creates a missing file; a WAL that is not
        // there must not silently become an empty log.
        std::fs::metadata(path.as_ref())?;
        Self::open_on(crate::device::FileBlockDevice::open(path)?)
    }
}

/// What the two header slots say.
enum Headers {
    /// The valid header with the highest epoch.
    Valid {
        /// Its slot in [`HEADER_SLOTS`].
        slot: usize,
        /// The log's epoch.
        epoch: u64,
    },
    /// No valid header and nothing else on the device: `create_on` crashed
    /// before its header was durable.
    TornCreation,
    /// No valid header, but the device is not a torn creation.
    Invalid(WalError),
}

/// Reads both header slots and picks the log's header: the valid one with
/// the highest epoch. A restart writes the new header to the slot the
/// current one does not use, so a torn header write leaves the current
/// header valid, and it still wins.
fn read_headers<D: BlockDevice>(device: &mut D) -> Result<Headers, WalError> {
    let mut first = [0u8; PAGE_SIZE];
    let mut second = [0u8; PAGE_SIZE];
    device
        .read_page(HEADER_SLOTS[0], &mut first)
        .map_err(device_error)?;
    device
        .read_page(HEADER_SLOTS[1], &mut second)
        .map_err(device_error)?;
    let decoded = [decode_header(&first), decode_header(&second)];
    let best = decoded
        .iter()
        .enumerate()
        .filter_map(|(slot, header)| header.as_ref().ok().map(|&epoch| (slot, epoch)))
        .max_by_key(|&(_, epoch)| epoch);
    if let Some((slot, epoch)) = best {
        return Ok(Headers::Valid { slot, epoch });
    }

    // `create_on` writes only the first slot, so a crash during it leaves
    // at most that one page: blank, the start of a header, or torn.
    let only_first = device.page_count() <= 1;
    if device.page_count() == 0 && is_torn_header(&first) {
        return Ok(Headers::TornCreation);
    }
    let first_error = match decoded[0] {
        Ok(epoch) => return Ok(Headers::Valid { slot: 0, epoch }),
        Err(error) => error,
    };
    Ok(match first_error {
        WalPageError::Blank | WalPageError::BadChecksum if only_first => Headers::TornCreation,
        WalPageError::BadMagic => Headers::Invalid(WalError::Corrupted(
            Lsn::new(0),
            "Invalid WAL magic header".to_string(),
        )),
        error => Headers::Invalid(WalError::Corrupted(
            Lsn::new(0),
            alloc::format!("WAL header: {error}"),
        )),
    })
}

/// Whether `page` is the start of a header page followed by nothing: a
/// header write that tore before it finished.
fn is_torn_header(page: &[u8; PAGE_SIZE]) -> bool {
    let matched = page
        .iter()
        .zip(WAL_PAGE_MAGIC.iter())
        .take_while(|(byte, magic)| byte == magic)
        .count();
    page[matched..].iter().all(|&byte| byte == 0)
}

/// The highest epoch found anywhere on `device`, or 0 for a blank device.
///
/// Reads every data page's epoch field without checking its CRC, so even a
/// damaged header cannot let a new log reuse an epoch an old page carries.
fn highest_epoch_on<D: BlockDevice>(device: &mut D) -> Result<u64, WalError> {
    let mut page = [0u8; PAGE_SIZE];
    let mut highest = 0;
    for page_id in 0..device.page_count() {
        device.read_page(page_id, &mut page).map_err(device_error)?;
        highest = highest.max(raw_epoch(page_id, &page));
    }
    Ok(highest)
}

/// The epoch a page carries, without checking its CRC: a header's (0 when
/// it does not decode), or a data page's epoch field.
fn raw_epoch(page_id: PageId, page: &[u8; PAGE_SIZE]) -> u64 {
    if HEADER_SLOTS.contains(&page_id) {
        decode_header(page).unwrap_or(0)
    } else {
        let mut field = [0u8; 8];
        field.copy_from_slice(&page[4..12]);
        u64::from_le_bytes(field)
    }
}

/// A valid data page found on the device.
struct Found {
    /// Where it was read from.
    page_id: PageId,
    /// Its fixed fields.
    meta: PageMeta,
    /// Its payload.
    payload: Vec<u8>,
}

/// Reads every data page of the log with `epoch` and works out the state
/// the last complete flush left, then discards the pages of any later,
/// unfinished flush.
///
/// A flush is complete when all of the pages it says it wrote are valid.
/// The last acknowledged flush is always complete: later flushes write
/// only home pages past its end and the tail slot it did not use. So the
/// log is the state of the highest complete flush `C`: home pages from 0
/// up to the first gap, then `C`'s tail copy, if it wrote one. A valid page
/// at or below `C`'s end after a gap, or a tail copy of `C` that does not
/// follow the home pages, means a page that was once durable is damaged:
/// that is corruption, an error, and nothing is discarded.
fn scan_pages<D: BlockDevice>(device: &mut D, epoch: u64) -> Result<Scanned, WalError> {
    let mut page = [0u8; PAGE_SIZE];
    let mut found: Vec<Found> = Vec::new();
    // Pages that are not blank but did not decode as this log's page in
    // the right place: torn, foreign, or damaged.
    let mut damaged: Vec<PageId> = Vec::new();
    let mut highest_epoch = epoch;
    for page_id in TAIL_SLOTS[0]..device.page_count() {
        device.read_page(page_id, &mut page).map_err(device_error)?;
        highest_epoch = highest_epoch.max(raw_epoch(page_id, &page));
        match decode_data_page(&page, epoch) {
            Ok(data) if in_place(page_id, &data.meta) => found.push(Found {
                page_id,
                meta: data.meta,
                payload: data.payload.to_vec(),
            }),
            Ok(_)
            | Err(WalPageError::WrongEpoch { .. } | WalPageError::BadChecksum)
            | Err(WalPageError::BadLength(_)) => damaged.push(page_id),
            Err(_) => {}
        }
    }

    let max_seq = found.iter().map(|f| f.meta.seq).max().unwrap_or(0);
    let committed = highest_complete_seq(&found);

    // Home pages from stream page 0 up to the first gap.
    let mut homes: Vec<&Found> = found
        .iter()
        .filter(|f| !f.meta.tail && f.meta.seq <= committed)
        .collect();
    homes.sort_by_key(|f| f.meta.index);
    let full_pages = homes
        .iter()
        .zip(0u64..)
        .take_while(|(f, index)| f.meta.index == *index)
        .count() as u64;
    if let Some(stray) = homes.get(usize::try_from(full_pages).unwrap_or(usize::MAX)) {
        return Err(WalError::Corrupted(
            Lsn::new(0),
            alloc::format!(
                "WAL page {} is damaged or missing before page {}",
                home_page(full_pages),
                stray.page_id
            ),
        ));
    }

    let tail = found
        .iter()
        .find(|f| f.meta.tail && f.meta.seq == committed && committed > 0);
    if let Some(tail) = tail
        && tail.meta.index != full_pages
    {
        return Err(WalError::Corrupted(
            Lsn::new(0),
            alloc::format!(
                "WAL page {} is damaged or missing before the tail",
                home_page(full_pages)
            ),
        ));
    }
    let tail_slot = tail.and_then(|t| TAIL_SLOTS.iter().position(|&slot| slot == t.page_id));

    let mut stream = Vec::new();
    for home in homes
        .iter()
        .take(usize::try_from(full_pages).unwrap_or(usize::MAX))
    {
        stream.extend_from_slice(&home.payload);
    }
    let tail_bytes = tail.map(|t| t.payload.clone()).unwrap_or_default();
    stream.extend_from_slice(&tail_bytes);

    // Discard what an unfinished flush left (its pages carry a higher
    // sequence number) and every damaged page, none of which is part of
    // the log. An older valid copy in the unused tail slot is harmless and
    // kept: the next flush writes over it.
    let mut discard: Vec<PageId> = found
        .iter()
        .filter(|f| f.meta.seq > committed)
        .map(|f| f.page_id)
        .chain(damaged)
        .collect();
    discard.sort_unstable();
    discard.dedup();
    let blank = [0u8; PAGE_SIZE];
    for &page_id in &discard {
        device.write_page(page_id, &blank).map_err(device_error)?;
    }
    if !discard.is_empty() {
        device.flush().map_err(device_error)?;
    }

    Ok(Scanned {
        stream,
        full_pages,
        tail: tail_bytes,
        tail_slot,
        max_seq,
        highest_epoch,
    })
}

/// Whether a decoded page sits where its fields say it belongs.
fn in_place(page_id: PageId, meta: &PageMeta) -> bool {
    if meta.tail {
        TAIL_SLOTS.contains(&page_id)
    } else {
        page_id >= FIRST_HOME_PAGE && home_page(meta.index) == page_id
    }
}

/// The highest flush sequence number all of whose pages were found valid,
/// or 0 if there is none (an empty log).
fn highest_complete_seq(found: &[Found]) -> u64 {
    let mut seqs: Vec<(u64, u32)> = found.iter().map(|f| (f.meta.seq, f.meta.count)).collect();
    seqs.sort_unstable();
    let mut best = 0;
    for group in seqs.chunk_by(|a, b| a.0 == b.0) {
        let (seq, count) = group[0];
        let consistent = group.iter().all(|&(_, c)| c == count);
        if consistent && u32::try_from(group.len()).is_ok_and(|n| n == count) {
            best = best.max(seq);
        }
    }
    best
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod restart_tests;
