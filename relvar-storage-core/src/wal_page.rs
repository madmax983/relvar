//! The write-ahead log's page layout on a [`BlockDevice`].
//!
//! The WAL lives in its own block device (a file on a host, a flash
//! partition on a board). Its pages hold the CRC-framed records from
//! [`wal`](crate::wal) as one byte stream, cut into page-sized pieces. See
//! `docs/adr/0002-wal-on-block-device.md`.
//!
//! ```text
//! pages 0, 1  : the two header slots
//!               [magic "RELVWAL5"][epoch u64 LE][crc32 u32 LE][zeros…]
//! pages 2, 3  : the two tail slots
//! pages 4..   : home pages; stream page k lives at page 4 + k
//!
//! data page   : [crc32 u32][epoch u64][index u64][seq u64][count u32]
//!               [used u32][payload: `used` bytes][zeros…]   (all LE)
//! ```
//!
//! Stream page `k` is written to its home page once, when it is full. The
//! last, partly filled stream page (the *tail*) lives in a tail slot
//! instead, and each flush that extends it writes the new copy to the slot
//! that does *not* hold the current one. So a small flush costs one page
//! write and the log does not grow, and a durable page is never written
//! over: a torn write can only damage the flush in progress.
//!
//! - `seq` numbers flush attempts, and `count` is how many pages the attempt
//!   writes. A flush is complete when all `count` of its pages are valid.
//! - The top bit of `used` marks a tail slot copy.
//! - The header's CRC covers the magic and the epoch. The log's epoch is
//!   the highest epoch among the valid headers. Restarting the log (WAL
//!   truncation at checkpoint, ADR 0003) writes the new epoch's header to
//!   the slot that does not hold the current one, so a torn header write
//!   leaves the current header, and the log, intact.
//! - A data page's CRC covers everything after it up to the end of the
//!   payload, so a torn page write fails the check.
//! - Every page carries the log's epoch. Re-creating a log bumps it, so
//!   pages left over from an older log never read as part of the new one.
//!
//! [`BlockDevice`]: crate::device::BlockDevice

use crate::crc::crc32;
use crate::page::{PAGE_SIZE, PageId};
use thiserror::Error;

/// Magic at the start of a WAL device's header pages.
pub const WAL_PAGE_MAGIC: &[u8; 8] = b"RELVWAL5";

/// The device pages of the two header slots.
pub const HEADER_SLOTS: [PageId; 2] = [0, 1];

/// The device pages of the two tail slots.
pub const TAIL_SLOTS: [PageId; 2] = [2, 3];

/// The device page of stream page 0; stream page `k` lives at
/// `FIRST_HOME_PAGE + k`.
pub const FIRST_HOME_PAGE: PageId = 4;

/// Bytes of the fixed fields at the start of a data page.
pub const DATA_PAGE_HEADER: usize = 36;

/// Payload bytes a data page can hold.
pub const DATA_PAGE_CAPACITY: usize = PAGE_SIZE - DATA_PAGE_HEADER;

/// Top bit of `used`: the page is a tail slot copy.
const TAIL_COPY: u32 = 1 << 31;

/// The bits of `used` that hold the payload length.
const LENGTH_MASK: u32 = TAIL_COPY - 1;

/// The device page that holds stream page `index` once it is full.
#[must_use]
pub const fn home_page(index: u64) -> PageId {
    FIRST_HOME_PAGE.saturating_add(index)
}

/// The fixed fields of a data page.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PageMeta {
    /// Epoch of the log the page belongs to.
    pub epoch: u64,
    /// Position of the page in the log's byte stream.
    pub index: u64,
    /// The flush attempt that wrote the page.
    pub seq: u64,
    /// How many pages that flush attempt writes.
    pub count: u32,
    /// Whether this is a tail slot copy rather than a home page.
    pub tail: bool,
}

/// A decoded data page.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DataPage<'a> {
    /// The page's fixed fields.
    pub meta: PageMeta,
    /// The frame bytes the page holds.
    pub payload: &'a [u8],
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

/// Encodes a data page with the fields in `meta`, holding `payload`.
///
/// # Errors
/// [`WalPageError::PayloadTooLarge`] if `payload` is longer than
/// [`DATA_PAGE_CAPACITY`].
pub fn encode_data_page(meta: &PageMeta, payload: &[u8]) -> Result<[u8; PAGE_SIZE], WalPageError> {
    if payload.len() > DATA_PAGE_CAPACITY {
        return Err(WalPageError::PayloadTooLarge(payload.len()));
    }
    let mut page = [0u8; PAGE_SIZE];
    page[4..12].copy_from_slice(&meta.epoch.to_le_bytes());
    page[12..20].copy_from_slice(&meta.index.to_le_bytes());
    page[20..28].copy_from_slice(&meta.seq.to_le_bytes());
    page[28..32].copy_from_slice(&meta.count.to_le_bytes());
    let mut used =
        u32::try_from(payload.len()).map_err(|_| WalPageError::PayloadTooLarge(payload.len()))?;
    if meta.tail {
        used |= TAIL_COPY;
    }
    page[32..36].copy_from_slice(&used.to_le_bytes());
    page[DATA_PAGE_HEADER..DATA_PAGE_HEADER + payload.len()].copy_from_slice(payload);
    let crc = data_page_crc(&page, payload.len());
    page[..4].copy_from_slice(&crc.to_le_bytes());
    Ok(page)
}

/// Decodes a data page of the log with `epoch`. The caller checks that
/// the page's index and kind match where it was read from.
///
/// # Errors
/// [`WalPageError::Blank`] for an unwritten page,
/// [`WalPageError::BadLength`] or [`WalPageError::BadChecksum`] for a torn
/// or corrupted page, and [`WalPageError::WrongEpoch`] for a page of
/// another log.
pub fn decode_data_page(page: &[u8; PAGE_SIZE], epoch: u64) -> Result<DataPage<'_>, WalPageError> {
    if page.iter().all(|&b| b == 0) {
        return Err(WalPageError::Blank);
    }
    let used_raw = read_u32(page, 32);
    let used =
        usize::try_from(used_raw & LENGTH_MASK).map_err(|_| WalPageError::BadLength(used_raw))?;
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
    Ok(DataPage {
        meta: PageMeta {
            epoch,
            index: read_u64(page, 12),
            seq: read_u64(page, 20),
            count: read_u32(page, 28),
            tail: used_raw & TAIL_COPY != 0,
        },
        payload: &page[DATA_PAGE_HEADER..DATA_PAGE_HEADER + used],
    })
}

#[cfg(test)]
mod tests;
