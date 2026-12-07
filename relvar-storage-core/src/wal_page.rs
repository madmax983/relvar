//! The write-ahead log's page layout on a [`BlockDevice`].
//!
//! The WAL lives in its own block device (a file on a host, a flash
//! partition on a board). Its pages hold the CRC-framed records from
//! [`wal`](crate::wal) as a byte stream, split across pages. See
//! `docs/adr/0002-wal-on-block-device.md`.
//!
//! ```text
//! page 0 (header): [magic "RELVWAL3"][epoch u64 LE][crc32 u32 LE][zeros…]
//! page n >= 1    : [crc32 u32 LE][epoch u64 LE][index u64 LE][used u32 LE]
//!                  [payload: `used` bytes][zeros…]
//! ```
//!
//! The top two bits of `used` mark the first and the last page of a flush.
//! Each flush starts on a fresh page and holds whole frames, so the log ends
//! after the last page marked as a flush's end. Pages after it belong to a
//! flush that never finished (a crash before its `fsync`), and recovery
//! discards them. A damaged page followed by a valid *start* mark is
//! different: flushes run one at a time, each synced before the next
//! starts, so the damaged page was durable, and that is corruption.
//!
//! - The header's CRC covers the magic and the epoch.
//! - A data page's CRC covers its epoch, index, `used`, and payload, so a
//!   torn page write fails the check.
//! - Every page carries the log's epoch. Re-creating a log bumps it, so
//!   pages left over from an older log never read as part of the new one.
//! - The index catches a page written to the wrong place.
//!
//! [`BlockDevice`]: crate::device::BlockDevice

use crate::crc::crc32;
use crate::page::{PAGE_SIZE, PageId};
use thiserror::Error;

/// Magic at the start of a WAL device's header page.
pub const WAL_PAGE_MAGIC: &[u8; 8] = b"RELVWAL3";

/// Bytes of the fixed fields at the start of a data page.
pub const DATA_PAGE_HEADER: usize = 24;

/// Payload bytes a data page can hold.
pub const DATA_PAGE_CAPACITY: usize = PAGE_SIZE - DATA_PAGE_HEADER;

/// Top bit of `used`: this page ends a flush.
const END_OF_FLUSH: u32 = 1 << 31;

/// Second bit of `used`: this page starts a flush.
const START_OF_FLUSH: u32 = 1 << 30;

/// The bits of `used` that hold the payload length.
const LENGTH_MASK: u32 = START_OF_FLUSH - 1;

/// A decoded data page.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DataPage<'a> {
    /// The frame bytes the page holds.
    pub payload: &'a [u8],
    /// Whether this is the first page of a flush.
    pub starts_flush: bool,
    /// Whether this is the last page of a flush.
    pub ends_flush: bool,
}

/// Why a WAL page did not decode.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum WalPageError {
    /// The page is all zeros: never written.
    #[error("WAL page is blank")]
    Blank,
    /// The header page does not start with [`WAL_PAGE_MAGIC`].
    #[error("WAL header has an invalid magic")]
    BadMagic,
    /// The stored CRC does not match the page: a torn or corrupted write.
    #[error("WAL page CRC mismatch")]
    BadChecksum,
    /// The page belongs to a different (older) log.
    #[error("WAL page is from epoch {found}, expected {expected}")]
    WrongEpoch {
        /// Epoch in the page.
        found: u64,
        /// Epoch of the log being read.
        expected: u64,
    },
    /// The page records a different position than the one it was read from.
    #[error("WAL page records index {found}, read from {expected}")]
    WrongIndex {
        /// Index in the page.
        found: u64,
        /// Index the page was read from.
        expected: PageId,
    },
    /// The page's `used` length is larger than a page can hold.
    #[error("WAL page claims {0} payload bytes")]
    BadLength(u32),
    /// A payload larger than [`DATA_PAGE_CAPACITY`] was given to encode.
    #[error("WAL page payload of {0} bytes exceeds the page capacity")]
    PayloadTooLarge(usize),
}

fn read_u64(page: &[u8; PAGE_SIZE], at: usize) -> u64 {
    let mut bytes = [0u8; 8];
    bytes.copy_from_slice(&page[at..at + 8]);
    u64::from_le_bytes(bytes)
}

fn read_u32(page: &[u8; PAGE_SIZE], at: usize) -> u32 {
    let mut bytes = [0u8; 4];
    bytes.copy_from_slice(&page[at..at + 4]);
    u32::from_le_bytes(bytes)
}

/// Encodes the header page of a log with the given epoch.
#[must_use]
pub fn encode_header(epoch: u64) -> [u8; PAGE_SIZE] {
    let mut page = [0u8; PAGE_SIZE];
    page[..8].copy_from_slice(WAL_PAGE_MAGIC);
    page[8..16].copy_from_slice(&epoch.to_le_bytes());
    let crc = crc32(&page[..16]);
    page[16..20].copy_from_slice(&crc.to_le_bytes());
    page
}

/// Decodes a header page and returns the log's epoch.
///
/// # Errors
/// [`WalPageError::Blank`] for an unwritten page,
/// [`WalPageError::BadMagic`] for a page that is not a WAL header, and
/// [`WalPageError::BadChecksum`] for a torn or corrupted header.
pub fn decode_header(page: &[u8; PAGE_SIZE]) -> Result<u64, WalPageError> {
    if page.iter().all(|&b| b == 0) {
        return Err(WalPageError::Blank);
    }
    if &page[..8] != WAL_PAGE_MAGIC {
        return Err(WalPageError::BadMagic);
    }
    if read_u32(page, 16) != crc32(&page[..16]) {
        return Err(WalPageError::BadChecksum);
    }
    Ok(read_u64(page, 8))
}

/// CRC of everything after the stored CRC, up to the end of the payload.
fn data_page_crc(page: &[u8; PAGE_SIZE], used: usize) -> u32 {
    crc32(&page[4..DATA_PAGE_HEADER + used])
}

/// Encodes data page `index` of the log with `epoch`, holding `payload`.
/// `starts_flush` and `ends_flush` mark the first and last page a flush
/// writes (a one-page flush sets both).
///
/// # Errors
/// [`WalPageError::PayloadTooLarge`] if `payload` is longer than
/// [`DATA_PAGE_CAPACITY`].
pub fn encode_data_page(
    epoch: u64,
    index: PageId,
    payload: &[u8],
    starts_flush: bool,
    ends_flush: bool,
) -> Result<[u8; PAGE_SIZE], WalPageError> {
    if payload.len() > DATA_PAGE_CAPACITY {
        return Err(WalPageError::PayloadTooLarge(payload.len()));
    }
    let mut page = [0u8; PAGE_SIZE];
    page[4..12].copy_from_slice(&epoch.to_le_bytes());
    page[12..20].copy_from_slice(&index.to_le_bytes());
    // Fits: payload.len() <= DATA_PAGE_CAPACITY <= LENGTH_MASK.
    let mut used = payload.len() as u32;
    if starts_flush {
        used |= START_OF_FLUSH;
    }
    if ends_flush {
        used |= END_OF_FLUSH;
    }
    page[20..24].copy_from_slice(&used.to_le_bytes());
    page[DATA_PAGE_HEADER..DATA_PAGE_HEADER + payload.len()].copy_from_slice(payload);
    let crc = data_page_crc(&page, payload.len());
    page[..4].copy_from_slice(&crc.to_le_bytes());
    Ok(page)
}

/// Decodes data page `index` of the log with `epoch`.
///
/// # Errors
/// [`WalPageError::Blank`] for an unwritten page,
/// [`WalPageError::BadLength`] or [`WalPageError::BadChecksum`] for a torn
/// or corrupted page, and [`WalPageError::WrongEpoch`] or
/// [`WalPageError::WrongIndex`] for a page that is not this log's page
/// `index`.
pub fn decode_data_page(
    page: &[u8; PAGE_SIZE],
    epoch: u64,
    index: PageId,
) -> Result<DataPage<'_>, WalPageError> {
    if page.iter().all(|&b| b == 0) {
        return Err(WalPageError::Blank);
    }
    let used_raw = read_u32(page, 20);
    let starts_flush = used_raw & START_OF_FLUSH != 0;
    let ends_flush = used_raw & END_OF_FLUSH != 0;
    let used_len = used_raw & LENGTH_MASK;
    let used = usize::try_from(used_len).map_err(|_| WalPageError::BadLength(used_raw))?;
    if used > DATA_PAGE_CAPACITY {
        return Err(WalPageError::BadLength(used_raw));
    }
    if read_u32(page, 0) != data_page_crc(page, used) {
        return Err(WalPageError::BadChecksum);
    }
    let found_epoch = read_u64(page, 4);
    if found_epoch != epoch {
        return Err(WalPageError::WrongEpoch {
            found: found_epoch,
            expected: epoch,
        });
    }
    let found_index = read_u64(page, 12);
    if found_index != index {
        return Err(WalPageError::WrongIndex {
            found: found_index,
            expected: index,
        });
    }
    Ok(DataPage {
        payload: &page[DATA_PAGE_HEADER..DATA_PAGE_HEADER + used],
        starts_flush,
        ends_flush,
    })
}

#[cfg(test)]
mod tests;
