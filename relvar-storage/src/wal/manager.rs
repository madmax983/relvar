//! WAL manager for coordinating log writes and flushes.
//!
//! The WalManager maintains a buffer of log records and coordinates their
//! writing to the log's block device. It provides group commit: many
//! records are batched into one flush and one device sync.
//!
//! The log lives in its own [`BlockDevice`] (see ADR 0002). Page 0 is a
//! header holding the log's epoch; pages 1.. hold the CRC-framed records
//! (`[lsn u64][len u64][postcard payload][crc32]`) as a byte stream. Each
//! page has its own CRC, and the last page of every flush is marked, so a
//! crash mid-flush is detected and discarded on open
//! ([`relvar_storage_core::wal_page`] has the layout).

use super::error::WalError;
use super::{Lsn, WalRecord, decode_frames, encode_frame};
use crate::storage::heap::DefaultBlockDevice;
use alloc::string::ToString;
use alloc::vec::Vec;
use relvar_storage_core::device::BlockDevice;
use relvar_storage_core::page::{PAGE_SIZE, PageId};
use relvar_storage_core::wal::WalError as CoreWalError;
use relvar_storage_core::wal_page::{
    DATA_PAGE_CAPACITY, WAL_PAGE_MAGIC, WalPageError, decode_data_page, decode_header,
    encode_data_page, encode_header,
};
#[cfg(feature = "std")]
use std::path::Path;

/// Default WAL buffer size (1MB).
///
/// This allows batching many small records before flushing to disk.
pub const DEFAULT_BUFFER_SIZE: usize = 1024 * 1024;

/// Maximum allowed WAL size (2GB) before rotation is required to prevent OOM.
pub const MAX_WAL_SIZE: u64 = 2 * 1024 * 1024 * 1024;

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

    /// The next data page a flush writes (page 0 is the header).
    next_page: PageId,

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

/// What [`WalManager::open_on`] found on the device.
struct Scanned {
    /// Frame bytes of every completed flush, in order.
    stream: Vec<u8>,
    /// First page after the last completed flush.
    next_page: PageId,
}

impl<D: BlockDevice> WalManager<D>
where
    WalError: From<D::Error>,
{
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
        device.write_page(0, &encode_header(epoch))?;
        device.flush()?;
        Ok(Self::with_state(device, epoch, 1, Lsn::new(0)))
    }

    /// Opens the log on `device`, recovering from a crash mid-flush.
    ///
    /// Pages after the last completed flush were never acknowledged as
    /// durable (their sync never returned), so they are discarded: zeroed
    /// on the device, and the next flush is written over them. A damaged
    /// page *followed by a later completed flush* is corruption in the
    /// middle of the log and is rejected; nothing is changed then. A device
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

        let mut page = [0u8; PAGE_SIZE];
        device.read_page(0, &mut page)?;
        if device.page_count() == 0 && is_torn_header(&page) {
            // Not even a whole header page, and what is there is the start
            // of one: `create_on` crashed first.
            return Self::create_on(device);
        }
        let epoch = match decode_header(&page) {
            Ok(epoch) => epoch,
            Err(WalPageError::Blank | WalPageError::BadChecksum) if device.page_count() <= 1 => {
                // Torn header: `create_on` crashed before its header was
                // durable, so no record was ever written.
                return Self::create_on(device);
            }
            Err(WalPageError::BadMagic) => {
                return Err(WalError::Corrupted(
                    Lsn::new(0),
                    "Invalid WAL magic header".to_string(),
                ));
            }
            Err(error) => {
                return Err(WalError::Corrupted(
                    Lsn::new(0),
                    alloc::format!("WAL header: {error}"),
                ));
            }
        };

        let scanned = scan_pages(&mut device, epoch)?;
        discard_from(&mut device, scanned.next_page)?;

        // Frames never straddle a flush boundary, so a frame that does not
        // decode inside completed flushes is corruption, not a torn write.
        let mut last_lsn = Lsn::new(0);
        for item in decode_frames(&scanned.stream) {
            let (lsn, _) = item.map_err(|e| WalError::Corrupted(last_lsn, e.to_string()))?;
            last_lsn = lsn;
        }

        Ok(Self::with_state(device, epoch, scanned.next_page, last_lsn))
    }

    fn with_state(device: D, epoch: u64, next_page: PageId, last_lsn: Lsn) -> Self {
        Self {
            device,
            epoch,
            next_page,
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
    /// The buffered frames are written to fresh pages, the last one marked as
    /// the end of this flush, and the device is synced. Only then are the
    /// records durable and the buffer cleared. A page already holding
    /// durable records is never rewritten, so a torn write can only damage
    /// the flush in progress.
    ///
    /// # Errors
    ///
    /// Returns the device's error if a write or the sync fails. The buffer is
    /// kept, so a later flush retries the same records over the same pages.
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

        if self.buffer.is_empty() {
            return Ok(());
        }

        let pages = self.buffer.len().div_ceil(DATA_PAGE_CAPACITY) as u64;
        let end_bytes = (self.next_page + pages).saturating_mul(PAGE_SIZE as u64);
        if end_bytes > MAX_WAL_SIZE {
            return Err(WalError::TooLarge(end_bytes, MAX_WAL_SIZE));
        }

        let mut page_id = self.next_page;
        let mut chunks = self.buffer.chunks(DATA_PAGE_CAPACITY).peekable();
        while let Some(chunk) = chunks.next() {
            let starts_flush = page_id == self.next_page;
            let ends_flush = chunks.peek().is_none();
            let page = encode_data_page(self.epoch, page_id, chunk, starts_flush, ends_flush)
                .map_err(|e| WalError::Corrupted(self.current_lsn, e.to_string()))?;
            self.device.write_page(page_id, &page)?;
            page_id += 1;
        }

        // Ensure the pages are durable before acknowledging the records.
        self.device.flush()?;

        self.next_page = page_id;
        // Update flush LSN to last logged record
        self.flush_lsn = Lsn::new(self.current_lsn.value() - 1);
        self.buffer.clear();

        Ok(())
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
        for page_id in 1..self.next_page {
            self.device.read_page(page_id, &mut page)?;
            let data = decode_data_page(&page, self.epoch, page_id).map_err(|e| {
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
fn highest_epoch_on<D: BlockDevice>(device: &mut D) -> Result<u64, WalError>
where
    WalError: From<D::Error>,
{
    let mut page = [0u8; PAGE_SIZE];
    let mut highest = 0;
    for page_id in 0..device.page_count() {
        device.read_page(page_id, &mut page)?;
        let epoch = if page_id == 0 {
            decode_header(&page).unwrap_or(0)
        } else {
            let mut field = [0u8; 8];
            field.copy_from_slice(&page[4..12]);
            u64::from_le_bytes(field)
        };
        highest = highest.max(epoch);
    }
    Ok(highest)
}

/// Reads the data pages of the log with `epoch`, up to the last completed
/// flush.
///
/// A page that fails to decode ends the log, unless a *later* flush started
/// after it: flushes are written one after another, each synced before the
/// next starts, so a later flush proves the damaged page was once durable.
/// That is corruption, and it is an error. Pages of the unfinished flush
/// itself may reach the device in any order, but only its first page
/// carries a start mark, so they never look like a later flush.
fn scan_pages<D: BlockDevice>(device: &mut D, epoch: u64) -> Result<Scanned, WalError>
where
    WalError: From<D::Error>,
{
    let page_count = device.page_count();
    let mut page = [0u8; PAGE_SIZE];
    let mut stream = Vec::new();
    // Bytes of `stream` and the next page as of the last completed flush.
    let mut committed: (usize, PageId) = (0, 1);

    let mut page_id: PageId = 1;
    while page_id < page_count {
        device.read_page(page_id, &mut page)?;
        match decode_data_page(&page, epoch, page_id) {
            Ok(data) => {
                stream.extend_from_slice(data.payload);
                if data.ends_flush {
                    committed = (stream.len(), page_id + 1);
                }
            }
            Err(error) => {
                if flush_started_after(device, epoch, page_id)? {
                    return Err(WalError::Corrupted(
                        Lsn::new(0),
                        alloc::format!("WAL page {page_id}: {error}"),
                    ));
                }
                break;
            }
        }
        page_id += 1;
    }

    stream.truncate(committed.0);
    Ok(Scanned {
        stream,
        next_page: committed.1,
    })
}

/// Whether a valid page after `bad` starts a flush of this log.
fn flush_started_after<D: BlockDevice>(
    device: &mut D,
    epoch: u64,
    bad: PageId,
) -> Result<bool, WalError>
where
    WalError: From<D::Error>,
{
    let mut page = [0u8; PAGE_SIZE];
    for page_id in bad + 1..device.page_count() {
        device.read_page(page_id, &mut page)?;
        if decode_data_page(&page, epoch, page_id).is_ok_and(|data| data.starts_flush) {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Zeroes every non-blank page from `from` to the end of the device, then
/// syncs, so pages of an unfinished flush can never be read back later.
fn discard_from<D: BlockDevice>(device: &mut D, from: PageId) -> Result<(), WalError>
where
    WalError: From<D::Error>,
{
    let blank = [0u8; PAGE_SIZE];
    let mut page = [0u8; PAGE_SIZE];
    let mut wrote = false;
    for page_id in from..device.page_count() {
        device.read_page(page_id, &mut page)?;
        if page != blank {
            device.write_page(page_id, &blank)?;
            wrote = true;
        }
    }
    if wrote {
        device.flush()?;
    }
    Ok(())
}

#[cfg(test)]
mod tests;
