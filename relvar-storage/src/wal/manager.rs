//! WAL manager for coordinating log writes and flushes.
//!
//! The WalManager maintains a buffer of log records and coordinates their
//! writing to disk. It provides group commit functionality to batch multiple
//! log records into a single fsync operation.
//!
//! Two on-disk formats are supported:
//!
//! - **V2** (current): magic `RELVAR02`; frames are
//!   `[lsn: u64 LE][payload_len: u64 LE][postcard payload][crc32: u32 LE]`.
//!   The CRC detects torn writes. New files are always created as V2.
//! - **V1** (pre-v0.7): magic `RELVAR01`; frames are
//!   `[lsn: u64 LE][payload_len: u64 LE][postcard payload]` with no CRC.
//!   V1 files stay readable *and* appendable: the manager keeps writing
//!   whichever format the file already uses, so a file never mixes layouts.

use super::error::WalError;
use super::{
    Lsn, WAL_MAGIC_V1, WAL_MAGIC_V2, WalRecord, decode_frames, decode_legacy_frames, encode_frame,
};
#[cfg(feature = "std")]
use crate::device::FileLogDevice;
use alloc::boxed::Box;
use alloc::string::ToString;
use alloc::vec;
use alloc::vec::Vec;
use relvar_storage_core::log_device::LogDevice;
use relvar_storage_core::wal::WalError as CoreWalError;
#[cfg(feature = "std")]
use std::path::Path;

/// The log device a [`WalManager`] uses when none is named: the WAL file
/// with `std`, RAM without it.
#[cfg(feature = "std")]
pub type DefaultLogDevice = FileLogDevice;
/// The log device a [`WalManager`] uses when none is named: the WAL file
/// with `std`, RAM without it.
#[cfg(not(feature = "std"))]
pub type DefaultLogDevice = relvar_storage_core::log_device::MemLogDevice;

/// Default WAL buffer size (1MB).
///
/// This allows batching many small records before flushing to disk.
pub const DEFAULT_BUFFER_SIZE: usize = 1024 * 1024;

/// Maximum allowed WAL file size (2GB) before rotation is required to prevent OOM.
pub const MAX_WAL_SIZE: u64 = 2 * 1024 * 1024 * 1024;

/// On-disk WAL format, detected from the file's magic header.
///
/// New files are always created as [`WalFormat::V2`]. V1 files (written
/// before v0.7) stay appendable: the manager keeps writing whichever
/// format the file already uses, so a file never mixes frame layouts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WalFormat {
    /// Pre-v0.7: magic `RELVAR01`, `[lsn][len][postcard]` frames, no CRC.
    V1,
    /// Current: magic `RELVAR02`, `[lsn][len][postcard][crc32]` frames.
    V2,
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
/// use relvar_storage::wal::WalManager;
/// use relvar_storage::wal::WalRecord;
/// use relvar_storage::wal::TransactionId;
///
/// let mut wal = WalManager::create("data.wal").unwrap();
///
/// // Log a transaction begin
/// let txn_id = TransactionId::new(1);
/// let lsn = wal.log(WalRecord::Begin { txn_id }).unwrap();
///
/// // Flush ensures durability
/// wal.flush().unwrap();
/// ```ignore
pub struct WalManager<L: LogDevice = DefaultLogDevice> {
    /// The append-only log the frames are written to (the WAL file on a
    /// host, a log partition on flash).
    log: L,

    /// On-disk format of this file (V1 legacy or V2 CRC-framed).
    format: WalFormat,

    /// Current LSN (next to be assigned).
    current_lsn: Lsn,

    /// In-memory buffer for log records.
    buffer: Vec<u8>,

    /// Maximum buffer size before automatic flush.
    buffer_capacity: usize,

    /// LSN of the last flushed record.
    flush_lsn: Lsn,

    /// Test-only failure injection: when set, the next [`WalManager::log`]
    /// call fails with an I/O error instead of logging.
    #[cfg(test)]
    fail_next_log: bool,

    /// Test-only failure injection: when set, the next [`WalManager::flush`]
    /// call fails with an I/O error instead of flushing.
    #[cfg(test)]
    fail_next_flush: bool,

    /// Test-only failure injection: when `Some(n)`, the `n`th upcoming
    /// [`WalManager::flush`] call fails with an I/O error instead of
    /// flushing (0 = the next flush). Lets tests target a specific flush
    /// in a multi-flush operation such as commit.
    #[cfg(test)]
    fail_flush_in: Option<u32>,

    /// Test-only failure injection: when `Some(n)`, the `n`th upcoming
    /// [`WalManager::log`] call fails with an I/O error (0 = the next
    /// log). Lets tests fail a multi-record operation part-way.
    #[cfg(test)]
    fail_log_in: Option<u32>,
}

impl<L: LogDevice> WalManager<L>
where
    WalError: From<L::Error>,
{
    /// Starts a new, empty log on `log` (discarding anything already on
    /// it) and initializes the manager.
    ///
    /// New logs always use the V2 format (magic `RELVAR02`, CRC-framed).
    ///
    /// # Errors
    ///
    /// Returns the device's error if the header cannot be written durably.
    pub fn create_on(mut log: L) -> Result<Self, WalError> {
        log.truncate(0)?;
        // Write magic header
        log.append(WAL_MAGIC_V2)?;
        log.sync()?;

        Ok(Self {
            log,
            format: WalFormat::V2,
            current_lsn: Lsn::new(1),
            buffer: Vec::with_capacity(DEFAULT_BUFFER_SIZE),
            buffer_capacity: DEFAULT_BUFFER_SIZE,
            flush_lsn: Lsn::new(0),
            #[cfg(test)]
            fail_next_log: false,
            #[cfg(test)]
            fail_next_flush: false,
            #[cfg(test)]
            fail_flush_in: None,
            #[cfg(test)]
            fail_log_in: None,
        })
    }

    /// Opens an existing WAL file.
    ///
    /// Detects the on-disk format from the magic header: `RELVAR02` files
    /// use CRC-framed V2 records, `RELVAR01` files use legacy V1 framing.
    /// Appending to a V1 file keeps writing V1 frames (formats are never
    /// mixed within a file).
    ///
    /// # Torn tails
    ///
    /// A crash in the middle of an append can leave the final frame
    /// incomplete or with a bad checksum. Such a torn FINAL frame was never
    /// acknowledged as durable (its flush never completed), so `open`
    /// treats it as the end of the log and truncates the file back to the
    /// last valid frame — otherwise later appends would land behind
    /// garbage. A bad frame that is followed by a valid frame is
    /// corruption in the middle of the log and is rejected; nothing is
    /// truncated then. A file torn inside its 8-byte magic (a crash during
    /// [`WalManager::create`]) holds no records and is re-initialized.
    ///
    /// # Errors
    ///
    /// Returns the device's error if the log cannot be read or truncated.
    /// Returns `WalError::Corrupted` if the header is invalid or a corrupt
    /// frame is followed by valid frames.
    pub fn open_on(mut log: L) -> Result<Self, WalError> {
        // Verify magic header and detect format
        let log_len = log.len()?;
        let magic_len = usize::try_from(log_len.min(WAL_MAGIC_V2.len() as u64)).unwrap_or(0);
        let mut magic = vec![0u8; magic_len];
        log.read_at(0, &mut magic)?;

        let format = if magic.as_slice() == WAL_MAGIC_V1 {
            WalFormat::V1
        } else if magic.as_slice() == WAL_MAGIC_V2 {
            WalFormat::V2
        } else if magic.len() < WAL_MAGIC_V2.len() && WAL_MAGIC_V2.starts_with(&magic) {
            // Torn magic: `create` crashed before its header was durable,
            // so no record was ever written. Re-initialize as empty V2.
            log.truncate(0)?;
            log.append(WAL_MAGIC_V2)?;
            log.sync()?;
            WalFormat::V2
        } else {
            return Err(WalError::Corrupted(
                Lsn::new(0),
                "Invalid WAL magic header".to_string(),
            ));
        };

        // Scan WAL to find the actual last LSN (records are variable
        // length, so the file length alone says nothing), truncating a
        // torn final frame.
        let (current_lsn, flush_lsn) = Self::scan_for_last_lsn(&mut log, format)?;

        Ok(Self {
            log,
            format,
            current_lsn,
            buffer: Vec::with_capacity(DEFAULT_BUFFER_SIZE),
            buffer_capacity: DEFAULT_BUFFER_SIZE,
            flush_lsn,
            #[cfg(test)]
            fail_next_log: false,
            #[cfg(test)]
            fail_next_flush: false,
            #[cfg(test)]
            fail_flush_in: None,
            #[cfg(test)]
            fail_log_in: None,
        })
    }

    /// Logs a record to the WAL buffer.
    ///
    /// Provides the newly assigned LSN for this record. If the buffer is full,
    /// it will be automatically flushed before adding the new record.
    ///
    /// The record is framed in the file's format: V2 files get
    /// CRC-protected frames via the storage core; V1 files keep the legacy
    /// `[lsn][len][postcard]` framing so formats are never mixed.
    ///
    /// # Errors
    ///
    /// Returns `WalError::Record` if serialization fails.
    /// Returns `WalError::Io` if flush fails.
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

        // Frame the record in the file's format (never mix V1 and V2).
        let frame = match self.format {
            WalFormat::V1 => {
                let serialized = record.serialize()?;
                let mut frame = Vec::with_capacity(16 + serialized.len());
                frame.extend_from_slice(&lsn.value().to_le_bytes());
                frame.extend_from_slice(&(serialized.len() as u64).to_le_bytes());
                frame.extend_from_slice(&serialized);
                frame
            }
            WalFormat::V2 => encode_frame(lsn, &record).map_err(|e| map_frame_error(lsn, e))?,
        };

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

    /// Flushes the buffer to disk and performs fsync.
    ///
    /// All buffered records are written to the log file and synchronized
    /// to disk, ensuring durability.
    ///
    /// # Errors
    ///
    /// Returns `WalError::Io` if write or sync fails.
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

        // Append the buffered frames to the log
        self.log.append(&self.buffer)?;

        // Ensure they are durable
        self.log.sync()?;

        // Update flush LSN to last logged record
        self.flush_lsn = Lsn::new(self.current_lsn.value() - 1);

        // Clear buffer
        self.buffer.clear();

        Ok(())
    }

    /// Gives back the log device, dropping records still in the buffer.
    ///
    /// Unflushed records were never durable, so this is what a crash leaves
    /// behind: reopen the device with [`open_on`](Self::open_on) to recover.
    /// Call [`flush`](Self::flush) first to keep them.
    pub fn into_log_device(self) -> L {
        self.log
    }

    /// Retrieves the current LSN, representing the next sequential identifier to be assigned.
    ///
    /// This is useful for checking the current logical position within the WAL
    /// before performing new log writes.
    pub fn current_lsn(&self) -> Lsn {
        self.current_lsn
    }

    /// Retrieves the LSN corresponding to the most recently flushed record.
    ///
    /// Any record with an LSN less than or equal to this value is guaranteed to
    /// be durably persisted to disk. This is heavily utilized during checkpoints.
    pub fn flush_lsn(&self) -> Lsn {
        self.flush_lsn
    }

    /// Retrieves the total size of the un-flushed log record buffer in bytes.
    ///
    /// This metric tracks how many bytes of WAL records are currently held in memory
    /// pending a sync to disk. Once it exceeds `buffer_capacity`, a flush is triggered automatically.
    pub fn buffer_size(&self) -> usize {
        self.buffer.len()
    }

    /// Returns true if the buffer is empty.
    pub fn is_buffer_empty(&self) -> bool {
        self.buffer.is_empty()
    }

    /// Test-only: the next [`WalManager::log`] call fails with an I/O
    /// error instead of logging. Used to exercise the engine's WAL failure
    /// paths (begin/commit/abort ordering) deterministically.
    #[cfg(test)]
    pub fn inject_next_log_failure(&mut self) {
        self.fail_next_log = true;
    }

    /// Test-only: the next [`WalManager::flush`] call fails with an I/O
    /// error instead of flushing. Used to exercise the engine's WAL
    /// failure paths (begin/commit ordering) deterministically.
    #[cfg(test)]
    pub fn inject_next_flush_failure(&mut self) {
        self.fail_next_flush = true;
    }

    /// Test-only: the `n`th upcoming [`WalManager::flush`] call fails with
    /// an I/O error instead of flushing (`n = 0` is the next flush).
    /// Used to target a specific flush inside multi-flush operations such
    /// as commit (whose commit-point flush is the second WAL flush).
    #[cfg(test)]
    pub fn inject_flush_failure_in(&mut self, n: u32) {
        self.fail_flush_in = Some(n);
    }

    /// Test-only: the `n`th upcoming [`WalManager::log`] call fails with an
    /// I/O error instead of logging (`n = 0` is the next log).
    #[cfg(test)]
    pub fn inject_log_failure_in(&mut self, n: u32) {
        self.fail_log_in = Some(n);
    }

    /// Test-only: disarms every pending injected failure, so a test can
    /// run bookkeeping steps without a leftover fault firing in them.
    #[cfg(test)]
    pub fn clear_injected_failures(&mut self) {
        self.fail_next_log = false;
        self.fail_next_flush = false;
        self.fail_flush_in = None;
        self.fail_log_in = None;
    }

    /// Scans the WAL file and yields all records in order.
    ///
    /// This reads from the beginning of the WAL file (after the header)
    /// and deserializes all records. Used during recovery. Frames are
    /// decoded with the storage core: V2 files get CRC-checked decoding,
    /// V1 files the legacy framing.
    ///
    /// # Errors
    ///
    /// Returns `WalError::Io` if reading fails.
    /// Returns `WalError::Corrupted` if a record cannot be deserialized.
    pub fn scan(&mut self) -> Result<Vec<(Lsn, WalRecord)>, WalError> {
        let buffer = self.read_record_bytes()?;

        // Both decoders yield the same item type; box them to share the loop.
        let decoder: Box<dyn Iterator<Item = Result<(Lsn, WalRecord), CoreWalError>>> =
            match self.format {
                WalFormat::V1 => Box::new(decode_legacy_frames(&buffer)),
                WalFormat::V2 => Box::new(decode_frames(&buffer)),
            };

        let mut records = Vec::new();
        let mut last_lsn = Lsn::new(0);
        for item in decoder {
            let (lsn, record) = item.map_err(|e| WalError::Corrupted(last_lsn, e.to_string()))?;
            last_lsn = lsn;
            records.push((lsn, record));
        }

        Ok(records)
    }

    /// Reads the raw record bytes after the magic header into memory.
    ///
    /// Flushes buffered records first and seeks back to the end afterwards,
    /// so the file stays positioned for future appends.
    fn read_record_bytes(&mut self) -> Result<Vec<u8>, WalError> {
        // Flush any buffered records first
        self.flush()?;
        read_records(&mut self.log)
    }

    /// Scans the WAL file to find the last LSN.
    ///
    /// Returns (next_lsn, last_flushed_lsn) by parsing the entire WAL.
    /// This is necessary because WAL records are variable-length.
    ///
    /// A torn final frame (nothing valid follows it) ends the log: the
    /// file is truncated back to the last valid frame and synced, so later
    /// appends follow valid data. A bad frame followed by a valid one is
    /// mid-log corruption and fails with `WalError::Corrupted`.
    fn scan_for_last_lsn(log: &mut L, format: WalFormat) -> Result<(Lsn, Lsn), WalError> {
        let buffer = read_records(log)?;

        let prefix = valid_prefix(&buffer, format);
        if prefix.len < buffer.len() {
            if let Some(error) = prefix.error
                && has_valid_frame_after(&buffer, prefix.len, prefix.last_lsn, format)
            {
                // A bad frame with valid frames behind it is not a torn
                // append: refuse to open rather than drop durable records.
                return Err(WalError::Corrupted(prefix.last_lsn, error.to_string()));
            }
            // Torn final frame: cut it off so appends follow valid data.
            log.truncate(8 + prefix.len as u64)?;
            log.sync()?;
        }

        // Next LSN is last_lsn + 1
        let next_lsn = prefix.last_lsn.next();

        // All scanned records are flushed (they're on disk)
        let flush_lsn = prefix.last_lsn;

        Ok((next_lsn, flush_lsn))
    }
}

/// The valid prefix of a WAL record stream (the bytes after the magic).
#[cfg(feature = "std")]
impl WalManager<FileLogDevice> {
    /// Creates a new WAL file at `path` (replacing any file there) and
    /// initializes the manager.
    ///
    /// New files always use the V2 format (magic `RELVAR02`, CRC-framed).
    ///
    /// # Errors
    ///
    /// Returns `WalError::Io` if file creation or header write fails.
    pub fn create<P: AsRef<Path>>(path: P) -> Result<Self, WalError> {
        Self::create_on(FileLogDevice::create(path)?)
    }

    /// Opens the existing WAL file at `path`, detects its format, and
    /// cuts off a torn final frame.
    ///
    /// # Errors
    ///
    /// Returns `WalError::Io` if file open fails.
    /// Returns `WalError::Corrupted` if the header is invalid or a corrupt
    /// frame is followed by valid ones.
    pub fn open<P: AsRef<Path>>(path: P) -> Result<Self, WalError> {
        Self::open_on(FileLogDevice::open(path)?)
    }
}

/// Reads every byte after the 8-byte magic header.
///
/// Refuses logs over [`MAX_WAL_SIZE`] so a damaged length cannot make
/// recovery allocate without bound.
fn read_records<L: LogDevice>(log: &mut L) -> Result<Vec<u8>, WalError>
where
    WalError: From<L::Error>,
{
    let log_len = log.len()?;
    if log_len > MAX_WAL_SIZE {
        return Err(WalError::TooLarge(log_len, MAX_WAL_SIZE));
    }
    // Both magics are 8 bytes; `open_on` has already checked the header.
    let records_len = usize::try_from(log_len.saturating_sub(8))
        .map_err(|_| WalError::TooLarge(log_len, MAX_WAL_SIZE))?;
    let mut buffer = vec![0u8; records_len];
    log.read_at(8, &mut buffer)?;
    Ok(buffer)
}

struct ValidPrefix {
    /// Length in bytes of the decodable prefix.
    len: usize,
    /// LSN of the last decodable frame (`0` when there is none).
    last_lsn: Lsn,
    /// The decode error that ended the prefix, if any. `None` with
    /// `len < data.len()` means a legacy tail too short for a header.
    error: Option<CoreWalError>,
}

/// Decodes `data` until the first bad frame.
fn valid_prefix(data: &[u8], format: WalFormat) -> ValidPrefix {
    match format {
        WalFormat::V1 => {
            let mut decoder = decode_legacy_frames(data);
            walk_frames(&mut decoder, |d| d.offset())
        }
        WalFormat::V2 => {
            let mut decoder = decode_frames(data);
            walk_frames(&mut decoder, |d| d.offset())
        }
    }
}

/// Drives a frame decoder to its end, recording the valid prefix.
fn walk_frames<D>(decoder: &mut D, offset: impl Fn(&D) -> usize) -> ValidPrefix
where
    D: Iterator<Item = Result<(Lsn, WalRecord), CoreWalError>>,
{
    let mut last_lsn = Lsn::new(0);
    loop {
        match decoder.next() {
            Some(Ok((lsn, _))) => last_lsn = lsn,
            Some(Err(error)) => {
                return ValidPrefix {
                    len: offset(decoder),
                    last_lsn,
                    error: Some(error),
                };
            }
            None => {
                return ValidPrefix {
                    len: offset(decoder),
                    last_lsn,
                    error: None,
                };
            }
        }
    }
}

/// Smallest possible frame: 16 header bytes, a 1-byte payload and (V2)
/// a 4-byte CRC. Bounds how many frames the bytes after a bad frame could
/// hold, which bounds the LSNs a genuine later frame could carry.
const MIN_FRAME_LEN: usize = 16 + 1;

/// Does a valid frame start anywhere after the bad frame at `bad`?
///
/// A genuine later frame continues the LSN sequence: its LSN exceeds
/// `last_lsn` by at most the number of frames that fit in the remaining
/// bytes. Only offsets carrying such an LSN are fully decoded (CRC-checked
/// for V2), so the resync costs O(1) per byte on random data.
fn has_valid_frame_after(data: &[u8], bad: usize, last_lsn: Lsn, format: WalFormat) -> bool {
    let remaining = data.len().saturating_sub(bad);
    let max_lsn = last_lsn
        .value()
        .saturating_add((remaining / MIN_FRAME_LEN) as u64 + 1);
    (bad + 1..data.len().saturating_sub(MIN_FRAME_LEN - 1)).any(|start| {
        let Some(lsn) = data
            .get(start..start + 8)
            .and_then(|bytes| <[u8; 8]>::try_from(bytes).ok())
            .map(u64::from_le_bytes)
        else {
            return false;
        };
        if lsn <= last_lsn.value() || lsn > max_lsn {
            return false;
        }
        let candidate = &data[start..];
        let decoded = match format {
            WalFormat::V1 => decode_legacy_frames(candidate).next(),
            WalFormat::V2 => decode_frames(candidate).next(),
        };
        matches!(decoded, Some(Ok((found, _))) if found.value() == lsn)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::wal::TransactionId;
    use tempfile::NamedTempFile;
    #[test]
    fn test_open_invalid_magic_header() {
        let temp = NamedTempFile::new().unwrap();
        let path = temp.path().to_path_buf();

        // Write invalid magic header
        {
            let mut file = std::fs::OpenOptions::new()
                .write(true)
                .create(true)
                .truncate(true)
                .open(&path)
                .unwrap();
            use std::io::Write;
            file.write_all(b"INVALID_").unwrap();
        }

        let result = WalManager::open(&path);
        assert!(result.is_err());
        match result {
            Err(WalError::Corrupted(_, msg)) => {
                assert!(msg.contains("Invalid WAL magic header"));
            }
            _ => panic!("Expected Corrupted error"),
        }
    }

    #[test]
    fn test_v2_roundtrip_crc_framing() {
        let temp = NamedTempFile::new().unwrap();
        let path = temp.path().to_path_buf();

        let txn_id = TransactionId::new(1);
        let records_to_log = [
            WalRecord::Begin { txn_id },
            WalRecord::Insert {
                txn_id,
                relation_name: "test".to_string(),
                tuple_data: vec![1, 2, 3],
            },
            WalRecord::Commit { txn_id },
        ];
        {
            let mut wal = WalManager::create(&path).unwrap();
            for record in &records_to_log {
                wal.log(record.clone()).unwrap();
            }
            wal.flush().unwrap();
        }

        // New files use the V2 magic, and each frame carries a 4-byte CRC:
        // file = magic(8) + sum( lsn(8) + len(8) + payload + crc(4) ).
        let raw = std::fs::read(&path).unwrap();
        assert_eq!(&raw[..8], WAL_MAGIC_V2);
        let expected_len: usize = 8 + records_to_log
            .iter()
            .map(|r| 8 + 8 + r.serialize().unwrap().len() + 4)
            .sum::<usize>();
        assert_eq!(raw.len(), expected_len);

        // Reopen and scan: all records come back with their LSNs.
        let mut wal = WalManager::open(&path).unwrap();
        let records = wal.scan().unwrap();
        assert_eq!(records.len(), 3);
        for (i, (lsn, record)) in records.iter().enumerate() {
            assert_eq!(*lsn, Lsn::new(i as u64 + 1));
            assert_eq!(record, &records_to_log[i]);
        }
    }

    #[test]
    fn test_v2_crc_detects_corruption() {
        let temp = NamedTempFile::new().unwrap();
        let path = temp.path().to_path_buf();

        let txn_id = TransactionId::new(1);
        {
            let mut wal = WalManager::create(&path).unwrap();
            wal.log(WalRecord::Begin { txn_id }).unwrap();
            wal.log(WalRecord::Commit { txn_id }).unwrap();
            wal.flush().unwrap();
        }

        // Corrupt one payload byte of the FIRST frame (after magic + lsn +
        // len): a valid frame follows it, so this is mid-log corruption.
        {
            let mut raw = std::fs::read(&path).unwrap();
            let payload_offset = 8 + 8 + 8;
            raw[payload_offset] ^= 0xFF;
            std::fs::write(&path, &raw).unwrap();
        }

        match WalManager::open(&path) {
            Err(WalError::Corrupted(_, msg)) => {
                assert!(msg.contains("CRC mismatch"), "unexpected: {msg}");
            }
            Err(other) => panic!("expected Corrupted, got {other:?}"),
            Ok(_) => panic!("expected Corrupted, got Ok"),
        }
    }

    #[test]
    fn test_v2_crc_mismatch_on_final_frame_is_truncated() {
        // A bad CRC on the LAST frame is a torn append: it ends the log
        // and is truncated, never misread.
        let temp = NamedTempFile::new().unwrap();
        let path = temp.path().to_path_buf();

        let txn_id = TransactionId::new(1);
        {
            let mut wal = WalManager::create(&path).unwrap();
            wal.log(WalRecord::Begin { txn_id }).unwrap();
            wal.log(WalRecord::Commit { txn_id }).unwrap();
            wal.flush().unwrap();
        }
        let mut raw = std::fs::read(&path).unwrap();
        let first_frame_len = 8 + 8 + WalRecord::Begin { txn_id }.serialize().unwrap().len() + 4;
        let last = raw.len() - 1;
        raw[last] ^= 0xFF; // the final frame's CRC
        std::fs::write(&path, &raw).unwrap();

        let mut wal = WalManager::open(&path).unwrap();
        assert_eq!(wal.current_lsn(), Lsn::new(2));
        let records = wal.scan().unwrap();
        assert_eq!(records.len(), 1);
        assert!(matches!(records[0].1, WalRecord::Begin { .. }));
        assert_eq!(
            std::fs::metadata(&path).unwrap().len() as usize,
            8 + first_frame_len
        );
    }

    /// Hand-writes a V1 (pre-v0.7) WAL file: magic `RELVAR01` followed by
    /// legacy `[lsn:8][len:8][postcard]` frames with no CRC.
    fn write_v1_wal(path: &std::path::Path, records: &[(u64, WalRecord)]) {
        use std::io::Write;
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .open(path)
            .unwrap();
        file.write_all(WAL_MAGIC_V1).unwrap();
        for (lsn, record) in records {
            let payload = record.serialize().unwrap();
            file.write_all(&lsn.to_le_bytes()).unwrap();
            file.write_all(&(payload.len() as u64).to_le_bytes())
                .unwrap();
            file.write_all(&payload).unwrap();
        }
    }

    #[test]
    fn test_v1_hand_written_compat() {
        let temp = NamedTempFile::new().unwrap();
        let path = temp.path().to_path_buf();

        let txn_id = TransactionId::new(1);
        let logged = [
            (1u64, WalRecord::Begin { txn_id }),
            (
                2u64,
                WalRecord::Insert {
                    txn_id,
                    relation_name: "test".to_string(),
                    tuple_data: vec![7, 8, 9],
                },
            ),
        ];
        write_v1_wal(&path, &logged);

        // V1 files open and scan without the CRC layer.
        let mut wal = WalManager::open(&path).unwrap();
        assert_eq!(wal.current_lsn(), Lsn::new(3));
        let records = wal.scan().unwrap();
        assert_eq!(records.len(), 2);
        assert_eq!(records[0].0, Lsn::new(1));
        assert_eq!(records[0].1, logged[0].1);
        assert_eq!(records[1].0, Lsn::new(2));
        assert_eq!(records[1].1, logged[1].1);

        // Appending to a V1 file continues V1 framing: no CRC bytes appear,
        // so the file never mixes layouts.
        wal.log(WalRecord::Commit { txn_id }).unwrap();
        wal.flush().unwrap();
        drop(wal);

        let raw = std::fs::read(&path).unwrap();
        let commit_payload = WalRecord::Commit { txn_id }.serialize().unwrap();
        let expected_len: usize = 8
            + logged
                .iter()
                .map(|(_, r)| 8 + 8 + r.serialize().unwrap().len())
                .sum::<usize>()
            + (8 + 8 + commit_payload.len());
        assert_eq!(raw.len(), expected_len);

        let mut wal = WalManager::open(&path).unwrap();
        let records = wal.scan().unwrap();
        assert_eq!(records.len(), 3);
        assert_eq!(records[2].0, Lsn::new(3));
        assert!(matches!(records[2].1, WalRecord::Commit { .. }));
    }

    #[test]
    fn test_v1_corrupt_payload_fails_scan() {
        let temp = NamedTempFile::new().unwrap();
        let path = temp.path().to_path_buf();

        {
            let mut file = std::fs::OpenOptions::new()
                .write(true)
                .create(true)
                .truncate(true)
                .open(&path)
                .unwrap();
            use std::io::Write;

            // Write V1 magic header
            file.write_all(WAL_MAGIC_V1).unwrap();

            // Write a validly framed record but with an un-deserializable payload
            let lsn = 1u64;
            let bad_payload = vec![0xFF; 20];
            let len = bad_payload.len() as u64;

            file.write_all(&lsn.to_le_bytes()).unwrap();
            file.write_all(&len.to_le_bytes()).unwrap();
            file.write_all(&bad_payload).unwrap();

            // ...followed by a valid frame, so the bad one is mid-log
            // corruption rather than a torn tail.
            let good = WalRecord::Begin {
                txn_id: TransactionId::new(2),
            }
            .serialize()
            .unwrap();
            file.write_all(&2u64.to_le_bytes()).unwrap();
            file.write_all(&(good.len() as u64).to_le_bytes()).unwrap();
            file.write_all(&good).unwrap();
        }

        match WalManager::open(&path) {
            Err(WalError::Corrupted(_, msg)) => {
                assert!(msg.contains("WAL record error"), "unexpected: {msg}");
            }
            _ => panic!("Expected Corrupted error from deserialization"),
        }
    }

    #[test]
    fn test_scan_partial_record() {
        let temp = NamedTempFile::new().unwrap();
        let path = temp.path().to_path_buf();

        {
            let mut file = std::fs::OpenOptions::new()
                .write(true)
                .create(true)
                .truncate(true)
                .open(&path)
                .unwrap();
            use std::io::Write;

            // Write magic header
            file.write_all(WAL_MAGIC_V1).unwrap();

            // Write partial LSN
            file.write_all(&[1, 2, 3]).unwrap();
        }

        let mut wal = WalManager::open(&path).unwrap();
        // Scan handles partial LSN gracefully by breaking the loop, returning Ok with empty records.
        let result = wal.scan();
        assert!(result.is_ok());
        assert!(result.unwrap().is_empty());
    }

    #[test]
    fn test_create_wal() {
        let temp = NamedTempFile::new().unwrap();
        let wal = WalManager::create(temp.path()).unwrap();

        assert_eq!(wal.current_lsn(), Lsn::new(1));
        assert_eq!(wal.flush_lsn(), Lsn::new(0));
        assert!(wal.is_buffer_empty());
    }

    #[test]
    fn test_log_appends_to_buffer() {
        let temp = NamedTempFile::new().unwrap();
        let mut wal = WalManager::create(temp.path()).unwrap();

        let txn_id = TransactionId::new(1);
        let record = WalRecord::Begin { txn_id };

        assert!(wal.is_buffer_empty());

        let lsn = wal.log(record).unwrap();

        assert_eq!(lsn, Lsn::new(1));
        assert!(!wal.is_buffer_empty());
        assert_eq!(wal.current_lsn(), Lsn::new(2));
    }

    #[test]
    fn test_flush_writes_to_file() {
        let temp = NamedTempFile::new().unwrap();
        let mut wal = WalManager::create(temp.path()).unwrap();

        let txn_id = TransactionId::new(1);
        wal.log(WalRecord::Begin { txn_id }).unwrap();
        wal.log(WalRecord::Commit { txn_id }).unwrap();

        assert!(!wal.is_buffer_empty());

        wal.flush().unwrap();

        assert!(wal.is_buffer_empty());
        assert_eq!(wal.flush_lsn(), Lsn::new(2));
    }

    #[test]
    fn test_flush_clears_buffer() {
        let temp = NamedTempFile::new().unwrap();
        let mut wal = WalManager::create(temp.path()).unwrap();

        let txn_id = TransactionId::new(1);
        wal.log(WalRecord::Begin { txn_id }).unwrap();

        let size_before = wal.buffer_size();
        assert!(size_before > 0);

        wal.flush().unwrap();

        assert_eq!(wal.buffer_size(), 0);
    }

    #[test]
    fn test_auto_flush_on_capacity() {
        let temp = NamedTempFile::new().unwrap();
        let mut wal = WalManager::create(temp.path()).unwrap();

        // Override buffer capacity to small size for testing
        wal.buffer_capacity = 128;

        let txn_id = TransactionId::new(1);

        // Log records until auto-flush triggers
        for _ in 0..10 {
            wal.log(WalRecord::Begin { txn_id }).unwrap();
        }

        // Buffer should have been flushed at least once
        // (flush_lsn > 0 indicates at least one flush occurred)
        assert!(wal.flush_lsn().value() > 0);
    }

    #[test]
    fn test_lsn_monotonic_after_flush() {
        let temp = NamedTempFile::new().unwrap();
        let mut wal = WalManager::create(temp.path()).unwrap();

        let txn_id = TransactionId::new(1);

        let lsn1 = wal.log(WalRecord::Begin { txn_id }).unwrap();
        wal.flush().unwrap();
        let lsn2 = wal.log(WalRecord::Commit { txn_id }).unwrap();

        assert!(lsn2 > lsn1);
        assert_eq!(lsn2, Lsn::new(2));
    }

    #[test]
    fn test_open_existing_wal() {
        let temp = NamedTempFile::new().unwrap();
        let path = temp.path().to_path_buf();

        {
            let mut wal = WalManager::create(&path).unwrap();
            wal.log(WalRecord::Begin {
                txn_id: TransactionId::new(1),
            })
            .unwrap();
            wal.flush().unwrap();
        }

        // Reopen
        let wal = WalManager::open(&path).unwrap();
        assert!(wal.current_lsn().value() > 0);
    }

    #[test]
    fn test_scan_reads_all_records() {
        let temp = NamedTempFile::new().unwrap();
        let mut wal = WalManager::create(temp.path()).unwrap();

        let txn_id = TransactionId::new(1);

        // Log several records
        wal.log(WalRecord::Begin { txn_id }).unwrap();
        wal.log(WalRecord::Insert {
            txn_id,
            relation_name: "test".to_string(),
            tuple_data: vec![1, 2, 3],
        })
        .unwrap();
        wal.log(WalRecord::Commit { txn_id }).unwrap();

        // Scan should return all records
        let records = wal.scan().unwrap();

        assert_eq!(records.len(), 3);
        assert!(matches!(records[0].1, WalRecord::Begin { .. }));
        assert!(matches!(records[1].1, WalRecord::Insert { .. }));
        assert!(matches!(records[2].1, WalRecord::Commit { .. }));
    }

    #[test]
    fn test_wal_record_length_overflow() {
        let temp = NamedTempFile::new().unwrap();
        let path = temp.path().to_path_buf();

        // Create a WAL file with a malicious record length
        {
            let mut file = std::fs::OpenOptions::new()
                .write(true)
                .create(true)
                .truncate(true)
                .open(&path)
                .unwrap();

            use std::io::Write; // Import Write trait

            // Write magic header
            file.write_all(WAL_MAGIC_V1).unwrap();

            // Write a record: LSN=1, Len=u64::MAX
            // On 64-bit systems, u64::MAX fits in usize, but offset + len overflows.
            // On 32-bit systems, u64::MAX exceeds usize::MAX, so try_from fails early.
            let lsn = 1u64;
            let bad_len = u64::MAX;

            file.write_all(&lsn.to_le_bytes()).unwrap();
            file.write_all(&bad_len.to_le_bytes()).unwrap();

            // Write a few bytes of "data"
            file.write_all(&[1, 2, 3]).unwrap();
        }

        // The absurd length is rejected without allocating. Nothing valid
        // follows the bad frame, so it is a torn tail: open truncates it
        // and the scan never misreads it.
        let mut wal = WalManager::open(&path).unwrap();
        assert!(wal.scan().unwrap().is_empty());
        assert_eq!(std::fs::metadata(&path).unwrap().len(), 8);
    }

    #[test]
    fn test_wal_record_length_overflow_mid_log_is_corruption() {
        let temp = NamedTempFile::new().unwrap();
        let path = temp.path().to_path_buf();
        {
            let mut wal = WalManager::create(&path).unwrap();
            for id in 1..=3 {
                wal.log(WalRecord::Begin {
                    txn_id: TransactionId::new(id),
                })
                .unwrap();
            }
            wal.flush().unwrap();
        }
        // Overwrite the first frame's length with u64::MAX.
        let mut raw = std::fs::read(&path).unwrap();
        raw[16..24].copy_from_slice(&u64::MAX.to_le_bytes());
        std::fs::write(&path, &raw).unwrap();

        match WalManager::open(&path) {
            Err(WalError::Corrupted(_, msg)) => {
                assert!(
                    msg.contains("exceeds maximum record size"),
                    "Unexpected error message: {msg}"
                );
            }
            Err(e) => panic!("Expected WalError::Corrupted, got {e:?}"),
            Ok(_) => panic!("Expected WalError::Corrupted, got Ok"),
        }
        assert_eq!(std::fs::read(&path).unwrap(), raw, "nothing truncated");
    }
}
