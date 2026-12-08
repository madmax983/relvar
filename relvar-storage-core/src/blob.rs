//! One byte blob on a [`BlockDevice`], replaced atomically.
//!
//! The catalog is a single JSON document that changes as a whole. This
//! module keeps such a blob on its own device so that a crash during a save
//! leaves either the old blob or the new one, never a mix.
//!
//! ```text
//! pages 0, 1 : superblocks
//!              [magic "RELVBLB1"][generation u64][start u64][len u64]
//!              [blob crc32 u32][superblock crc32 u32][zeros…]  (all LE)
//! pages 2..  : blob extents: `len` bytes from page `start`, then zeros
//! ```
//!
//! A save writes the new blob to pages the live extent does not use and
//! syncs, then writes a superblock with the next generation to the slot
//! that does *not* hold the live one and syncs again. A load takes the
//! valid superblock with the highest generation. A torn superblock fails
//! its CRC, so the previous one, whose extent was never written over, is
//! still there.
//!
//! [`BlockDevice`]: crate::device::BlockDevice

use crate::crc::crc32;
use crate::device::BlockDevice;
use crate::page::{PAGE_SIZE, PageId};
use alloc::vec;
use alloc::vec::Vec;
use thiserror::Error;

/// Magic at the start of a blob superblock.
pub const BLOB_MAGIC: &[u8; 8] = b"RELVBLB1";

/// The pages of the two superblocks.
pub const SUPERBLOCKS: [PageId; 2] = [0, 1];

/// The first page a blob extent may use.
pub const FIRST_EXTENT_PAGE: PageId = 2;

/// Bytes of a superblock covered by its own CRC.
const SUPERBLOCK_FIELDS: usize = 36;

/// Why a blob could not be read or written.
#[derive(Debug, Error)]
pub enum BlobError<E: core::fmt::Debug> {
    /// The device failed.
    #[error("device error: {0:?}")]
    Device(E),
    /// The device holds data but no valid superblock, or the newest
    /// superblock's blob does not match its CRC.
    #[error("blob is corrupted: {0}")]
    Corrupted(&'static str),
    /// The blob is larger than the caller's limit.
    #[error("blob of {found} bytes exceeds the limit of {limit}")]
    TooLarge {
        /// Size recorded in the superblock (or given to write).
        found: u64,
        /// The limit.
        limit: u64,
    },
}

/// A decoded superblock: where the live blob is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Superblock {
    generation: u64,
    start: PageId,
    len: u64,
    crc: u32,
}

impl Superblock {
    fn pages(&self) -> u64 {
        self.len.div_ceil(PAGE_SIZE as u64)
    }

    fn encode(&self) -> [u8; PAGE_SIZE] {
        let mut page = [0u8; PAGE_SIZE];
        page[..8].copy_from_slice(BLOB_MAGIC);
        page[8..16].copy_from_slice(&self.generation.to_le_bytes());
        page[16..24].copy_from_slice(&self.start.to_le_bytes());
        page[24..32].copy_from_slice(&self.len.to_le_bytes());
        page[32..36].copy_from_slice(&self.crc.to_le_bytes());
        let crc = crc32(&page[..SUPERBLOCK_FIELDS]);
        page[36..40].copy_from_slice(&crc.to_le_bytes());
        page
    }

    fn decode(page: &[u8; PAGE_SIZE]) -> Option<Self> {
        let u64_at = |at: usize| {
            let mut bytes = [0u8; 8];
            bytes.copy_from_slice(&page[at..at + 8]);
            u64::from_le_bytes(bytes)
        };
        let u32_at = |at: usize| {
            let mut bytes = [0u8; 4];
            bytes.copy_from_slice(&page[at..at + 4]);
            u32::from_le_bytes(bytes)
        };
        if &page[..8] != BLOB_MAGIC || u32_at(36) != crc32(&page[..SUPERBLOCK_FIELDS]) {
            return None;
        }
        Some(Self {
            generation: u64_at(8),
            start: u64_at(16),
            len: u64_at(24),
            crc: u32_at(32),
        })
    }
}

/// The valid superblock with the highest generation, and its slot.
fn live_superblock<D: BlockDevice>(
    device: &mut D,
) -> Result<Option<(usize, Superblock)>, BlobError<D::Error>> {
    let mut page = [0u8; PAGE_SIZE];
    let mut live: Option<(usize, Superblock)> = None;
    for (slot, &page_id) in SUPERBLOCKS.iter().enumerate() {
        device
            .read_page(page_id, &mut page)
            .map_err(BlobError::Device)?;
        if let Some(found) = Superblock::decode(&page)
            && live.is_none_or(|(_, best)| found.generation > best.generation)
        {
            live = Some((slot, found));
        }
    }
    Ok(live)
}

/// Reads the blob on `device`, or `None` if no blob was ever saved there.
///
/// A device with no valid superblock that is no longer than the two
/// superblock pages is a save that tore before its first superblock was
/// durable: it holds no blob.
///
/// # Errors
/// [`BlobError::Device`] if the device fails, [`BlobError::TooLarge`] if
/// the blob is longer than `limit` bytes, and [`BlobError::Corrupted`] if
/// the device holds data but no valid superblock, or the blob does not
/// match its CRC.
pub fn read_blob<D: BlockDevice>(
    device: &mut D,
    limit: u64,
) -> Result<Option<Vec<u8>>, BlobError<D::Error>> {
    let Some((_, live)) = live_superblock(device)? else {
        return if device.page_count() <= FIRST_EXTENT_PAGE {
            Ok(None)
        } else {
            Err(BlobError::Corrupted("no valid superblock"))
        };
    };
    if live.len > limit {
        return Err(BlobError::TooLarge {
            found: live.len,
            limit,
        });
    }
    let len = usize::try_from(live.len).map_err(|_| BlobError::TooLarge {
        found: live.len,
        limit,
    })?;
    let mut bytes = vec![0u8; len];
    let mut page = [0u8; PAGE_SIZE];
    for (chunk, page_id) in bytes.chunks_mut(PAGE_SIZE).zip(live.start..) {
        device
            .read_page(page_id, &mut page)
            .map_err(BlobError::Device)?;
        chunk.copy_from_slice(&page[..chunk.len()]);
    }
    if crc32(&bytes) != live.crc {
        return Err(BlobError::Corrupted("blob does not match its CRC"));
    }
    Ok(Some(bytes))
}

/// Replaces the blob on `device` with `bytes`, durably and atomically.
///
/// # Errors
/// [`BlobError::Device`] if the device fails (the old blob is then still
/// the one a load finds, unless the final superblock write landed), and
/// [`BlobError::TooLarge`] if `bytes` cannot be addressed on the device.
pub fn write_blob<D: BlockDevice>(device: &mut D, bytes: &[u8]) -> Result<(), BlobError<D::Error>> {
    let too_large = || BlobError::TooLarge {
        found: bytes.len() as u64,
        limit: u64::MAX,
    };
    let live = match live_superblock(device)? {
        Some(live) => live,
        None => {
            // First save: make an empty blob durable first, so that a
            // device with data pages always has a valid superblock.
            let empty = Superblock {
                generation: 1,
                start: FIRST_EXTENT_PAGE,
                len: 0,
                crc: crc32(&[]),
            };
            device
                .write_page(SUPERBLOCKS[0], &empty.encode())
                .map_err(BlobError::Device)?;
            device.flush().map_err(BlobError::Device)?;
            (0, empty)
        }
    };
    let (live_slot, live) = live;

    let pages = (bytes.len() as u64).div_ceil(PAGE_SIZE as u64);
    // Never write over the live extent: go before it if the blob fits
    // there, after it otherwise.
    let start = if pages <= live.start.saturating_sub(FIRST_EXTENT_PAGE) {
        FIRST_EXTENT_PAGE
    } else {
        live.start.checked_add(live.pages()).ok_or_else(too_large)?
    };
    start.checked_add(pages).ok_or_else(too_large)?;

    let mut page = [0u8; PAGE_SIZE];
    for (chunk, page_id) in bytes.chunks(PAGE_SIZE).zip(start..) {
        page.fill(0);
        page[..chunk.len()].copy_from_slice(chunk);
        device
            .write_page(page_id, &page)
            .map_err(BlobError::Device)?;
    }
    device.flush().map_err(BlobError::Device)?;

    let next = Superblock {
        generation: live.generation.wrapping_add(1),
        start,
        len: bytes.len() as u64,
        crc: crc32(bytes),
    };
    device
        .write_page(SUPERBLOCKS[1 - live_slot], &next.encode())
        .map_err(BlobError::Device)?;
    device.flush().map_err(BlobError::Device)?;
    Ok(())
}

#[cfg(test)]
mod tests;
