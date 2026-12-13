//! Page-based I/O for fixed-size disk blocks.
//!
//! This module provides the lowest-level storage abstraction: fixed-size pages
//! that serve as the unit of I/O between disk and memory. All higher-level
//! storage structures (heap files, indexes) are built on top of pages.
//!
//! Moved verbatim from `relvar-storage`'s page module into the `no_std`
//! storage core. The file-backed [`PageFile`](https://github.com/madmax983/relvar)
//! stays on the host side; what moved here is the [`Page`] type itself plus
//! the exact on-disk framing (a length and a CRC-32, then the data,
//! zero-padded to [`PAGE_SIZE`]), so every target encodes and decodes
//! identical bytes.
//!
//! # Page Layout
//!
//! Each page on disk has the following format:
//!
//! ```text
//! ┌────────────────────────────────────────────────────┐
//! │ data_length (4 bytes, little-endian u32)           │
//! ├────────────────────────────────────────────────────┤
//! │ checksum (4 bytes, little-endian CRC-32)           │
//! ├────────────────────────────────────────────────────┤
//! │ actual_data (variable, up to PAGE_SIZE - 8 bytes)  │
//! ├────────────────────────────────────────────────────┤
//! │ padding (zeros to fill PAGE_SIZE)                  │
//! └────────────────────────────────────────────────────┘
//! ```
//!
//! The checksum is the CRC-32 of the whole image with the checksum field
//! left out (bytes `0..4` and `8..PAGE_SIZE`), so a page that a power
//! failure tore (some sectors new, the rest old) fails to decode instead of
//! reading as wrong data (issue #1266, ADR 0008). An all-zero image is a
//! page that was never written, and decodes as an empty page.
//!
//! # Example
//!
//! ```
//! use relvar_storage_core::page::{Page, PAGE_SIZE};
//!
//! // Create a page and encode it to its exact on-disk image.
//! let page = Page::from_data(0, vec![1, 2, 3, 4, 5]).unwrap();
//! let bytes = page.to_bytes().unwrap();
//! assert_eq!(bytes.len(), PAGE_SIZE);
//! assert_eq!(u32::from_le_bytes(bytes[0..4].try_into().unwrap()), 5);
//!
//! // Decode it back. The page id is positional (offset = id * PAGE_SIZE),
//! // so the caller supplies it — it is not stored in the bytes.
//! let decoded = Page::from_bytes(0, &bytes).unwrap();
//! assert_eq!(decoded, page);
//! ```

use crate::crc::Crc32;
use alloc::string::String;
use alloc::vec::Vec;
use serde::{Deserialize, Serialize};
use thiserror::Error;

/// Page size in bytes (4KB).
///
/// This size (4096 bytes) is chosen to align with:
/// - Standard disk sector sizes (typically 4KB on modern SSDs/HDDs).
/// - Virtual memory page sizes (typically 4KB on x86/ARM).
///
/// # Trade-offs
/// - **I/O Efficiency:** Matches the atomic write unit of most storage hardware, minimizing write amplification.
/// - **Fragmentation:** Smaller pages reduce wasted space (internal fragmentation) for small tuples but increase metadata overhead.
/// - **Memory Usage:** 4KB is small enough to keep many pages cached in memory.
pub const PAGE_SIZE: usize = 4096;

/// Unique identifier for a page within a page file.
///
/// Pages are numbered sequentially starting from 0. The page ID determines
/// the byte offset in the file: `offset = page_id * PAGE_SIZE`.
pub type PageId = u64;

/// Bytes of framing before a page's data: the length and the checksum.
pub const PAGE_HEADER_SIZE: usize = 8;

/// The most data one page holds.
pub const MAX_PAGE_DATA: usize = PAGE_SIZE - PAGE_HEADER_SIZE;

/// The checksum of a page image: CRC-32 of every byte but the checksum
/// field itself (`4..8`).
fn image_checksum(bytes: &[u8; PAGE_SIZE]) -> u32 {
    Crc32::new()
        .update(&bytes[..4])
        .update(&bytes[PAGE_HEADER_SIZE..])
        .finish()
}

fn stored_checksum(bytes: &[u8; PAGE_SIZE]) -> u32 {
    u32::from_le_bytes([bytes[4], bytes[5], bytes[6], bytes[7]])
}

/// Whether `bytes` is a whole page image: one that a single page write
/// produced, or a page that was never written (all zeros).
///
/// A write that a power failure tore (some sectors from the new image,
/// the rest from the old one) fails this check, except with probability
/// about 2⁻³² (the CRC-32 of the mixture would have to match).
///
/// # Examples
///
/// ```
/// use relvar_storage_core::page::{frame_page_image, page_image_is_intact, PAGE_SIZE};
///
/// let mut image = frame_page_image(&[7, 7, 7]).unwrap();
/// assert!(page_image_is_intact(&image));
/// assert!(page_image_is_intact(&[0u8; PAGE_SIZE]));
///
/// image[2048] ^= 1; // one sector from another write
/// assert!(!page_image_is_intact(&image));
/// ```
#[must_use]
pub fn page_image_is_intact(bytes: &[u8; PAGE_SIZE]) -> bool {
    let stored = stored_checksum(bytes);
    if stored == image_checksum(bytes) {
        return true;
    }
    // Never written: a framed image always has a non-zero length field or
    // the CRC of a zero-length page (non-zero), so an all-zero image cannot
    // be a framed one.
    stored == 0 && bytes.iter().all(|&b| b == 0)
}

/// Frames `data` as a page image: length, checksum, data, zero padding.
///
/// [`Page::to_bytes`] and the heap's allocation-free write path both use
/// this, so every page on disk carries the same framing.
///
/// # Errors
///
/// Returns [`PageError::PageTooLarge`] if `data` is longer than
/// [`MAX_PAGE_DATA`].
pub fn frame_page_image(data: &[u8]) -> Result<[u8; PAGE_SIZE], PageError> {
    if data.len() > MAX_PAGE_DATA {
        return Err(PageError::PageTooLarge);
    }
    let mut out = [0u8; PAGE_SIZE];
    // Fits: MAX_PAGE_DATA < u32::MAX.
    out[..4].copy_from_slice(&(data.len() as u32).to_le_bytes());
    out[PAGE_HEADER_SIZE..PAGE_HEADER_SIZE + data.len()].copy_from_slice(data);
    let checksum = image_checksum(&out);
    out[4..PAGE_HEADER_SIZE].copy_from_slice(&checksum.to_le_bytes());
    Ok(out)
}

/// Errors that can occur during page operations.
///
/// Core-only: unlike the host-side page error, there is no `std::io::Error`
/// variant here — I/O failures belong to the [`crate::device::BlockDevice`]
/// implementation on the host side.
#[derive(Debug, Error)]
pub enum PageError {
    /// Serialization or deserialization failed.
    #[error("Serialization error: {0}")]
    Serialization(String),

    /// The page data exceeds the maximum allowed size.
    #[error("Page data exceeds maximum size")]
    PageTooLarge,

    /// The page's checksum does not match its bytes: a write to it was torn
    /// by a power failure, or the medium corrupted it.
    #[error("Page {page_id} failed its checksum (torn write or corrupt medium)")]
    ChecksumMismatch {
        /// The page.
        page_id: PageId,
    },
}

/// A fixed-size block of data stored on disk.
///
/// Pages are the fundamental unit of I/O between disk and memory. Each page
/// has a unique ID and can hold up to [`PAGE_SIZE`] bytes of data. The actual
/// data is stored along with its length to handle variable-size content.
///
/// # Examples
///
/// ```
/// use relvar_storage_core::page::{Page, PAGE_SIZE};
///
/// // Create an empty page
/// let mut page = Page::new(0);
/// assert!(page.is_empty());
/// assert_eq!(page.available_space(), PAGE_SIZE);
///
/// // Create a page with data
/// let page = Page::from_data(1, vec![1, 2, 3, 4, 5]).unwrap();
/// assert_eq!(page.data().len(), 5);
/// ```
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Page {
    /// Page identifier.
    id: PageId,
    /// Raw page data (up to PAGE_SIZE bytes).
    data: Vec<u8>,
}

impl Page {
    /// Creates a new empty page with the given ID.
    ///
    /// # Examples
    ///
    /// ```
    /// use relvar_storage_core::page::Page;
    ///
    /// let page = Page::new(0);
    /// assert_eq!(page.id(), 0);
    /// assert!(page.is_empty());
    /// ```
    pub fn new(id: PageId) -> Self {
        Self {
            id,
            data: Vec::new(),
        }
    }

    /// Creates a page with the given ID and data.
    ///
    /// # Errors
    ///
    /// Returns [`PageError::PageTooLarge`] if `data.len() > PAGE_SIZE - 8`.
    /// The 8 bytes are reserved for the length prefix written by
    /// [`to_bytes`](Self::to_bytes), keeping the total on-disk size at
    /// exactly [`PAGE_SIZE`].
    ///
    /// # Examples
    ///
    /// ```
    /// use relvar_storage_core::page::Page;
    ///
    /// let page = Page::from_data(42, vec![1, 2, 3]).unwrap();
    /// assert_eq!(page.id(), 42);
    /// assert_eq!(page.data(), &[1, 2, 3]);
    /// ```
    pub fn from_data(id: PageId, data: Vec<u8>) -> Result<Self, PageError> {
        // Leave room for the 8-byte header written by to_bytes(), so the
        // on-disk image is exactly PAGE_SIZE.
        if data.len() > MAX_PAGE_DATA {
            return Err(PageError::PageTooLarge);
        }
        Ok(Self { id, data })
    }

    /// Obtains the `PageId`, which serves as the physical address of this page on disk.
    ///
    /// The page ID corresponds to the offset in the page file (`page_id * PAGE_SIZE`).
    /// This is strictly for internal storage engine routing and is never exposed to
    /// the logical relational layer (TTM Proscription 6).
    ///
    /// # Examples
    ///
    /// ```
    /// use relvar_storage_core::page::Page;
    ///
    /// let page = Page::new(42);
    /// assert_eq!(page.id(), 42);
    /// ```
    pub fn id(&self) -> PageId {
        self.id
    }

    /// Exposes the underlying byte array of the page for reading.
    pub fn data(&self) -> &[u8] {
        &self.data
    }

    /// Replaces the page's data.
    ///
    /// # Errors
    ///
    /// Returns [`PageError::PageTooLarge`] if `data.len() > PAGE_SIZE`.
    pub fn set_data(&mut self, data: Vec<u8>) -> Result<(), PageError> {
        if data.len() > PAGE_SIZE {
            return Err(PageError::PageTooLarge);
        }
        self.data = data;
        Ok(())
    }

    /// Calculates the remaining free space in bytes within this page.
    ///
    /// This is `PAGE_SIZE - data.len()`.
    ///
    /// # Examples
    ///
    /// ```
    /// use relvar_storage_core::page::{Page, PAGE_SIZE};
    ///
    /// let page = Page::new(1);
    /// // A new page starts completely empty (data length is 0).
    /// assert_eq!(page.available_space(), PAGE_SIZE);
    /// ```
    pub fn available_space(&self) -> usize {
        PAGE_SIZE - self.data.len()
    }

    /// Returns `true` if the page contains no data.
    pub fn is_empty(&self) -> bool {
        self.data.is_empty()
    }

    /// Encodes this page to its exact on-disk image: `[u8; PAGE_SIZE]`.
    ///
    /// Layout: 4-byte little-endian data length, 4-byte CRC-32 checksum,
    /// then the data, then zero padding to fill [`PAGE_SIZE`] (see
    /// [`frame_page_image`]).
    ///
    /// # Errors
    ///
    /// Returns [`PageError::PageTooLarge`] if the length-prefixed image would
    /// exceed [`PAGE_SIZE`] (possible when data was installed via
    /// [`set_data`](Self::set_data), which permits up to `PAGE_SIZE` bytes).
    pub fn to_bytes(&self) -> Result<[u8; PAGE_SIZE], PageError> {
        frame_page_image(&self.data)
    }

    /// Decodes a page from its exact on-disk image.
    ///
    /// The page ID is positional (`offset = page_id * PAGE_SIZE`) and is not
    /// stored in the bytes, so the caller — which knows which page it read —
    /// supplies it.
    ///
    /// # Errors
    ///
    /// Returns [`PageError::ChecksumMismatch`] if the image is not intact
    /// (see [`page_image_is_intact`]), and [`PageError::Serialization`] if
    /// an intact image declares more data than [`MAX_PAGE_DATA`].
    pub fn from_bytes(id: PageId, bytes: &[u8; PAGE_SIZE]) -> Result<Self, PageError> {
        if !page_image_is_intact(bytes) {
            return Err(PageError::ChecksumMismatch { page_id: id });
        }
        let data_len = u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]) as usize;
        if data_len > MAX_PAGE_DATA {
            return Err(PageError::Serialization(alloc::format!(
                "Page data length {data_len} exceeds maximum {MAX_PAGE_DATA}"
            )));
        }
        let actual_data = bytes[PAGE_HEADER_SIZE..PAGE_HEADER_SIZE + data_len].to_vec();
        Page::from_data(id, actual_data)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::vec;

    #[test]
    fn test_page_creation() {
        let page = Page::new(0);
        assert_eq!(page.id(), 0);
        assert!(page.is_empty());
        assert_eq!(page.available_space(), PAGE_SIZE);
    }

    #[test]
    fn test_page_from_data() {
        let data = vec![1, 2, 3, 4, 5];
        let page = Page::from_data(42, data.clone()).unwrap();

        assert_eq!(page.id(), 42);
        assert_eq!(page.data(), &data);
        assert_eq!(page.available_space(), PAGE_SIZE - 5);
    }

    #[test]
    fn test_page_too_large() {
        let data = vec![0u8; PAGE_SIZE + 1];
        let result = Page::from_data(0, data);

        assert!(result.is_err());
        assert!(matches!(result.unwrap_err(), PageError::PageTooLarge));
    }

    #[test]
    fn test_page_set_data() {
        let mut page = Page::new(0);
        let data = vec![1, 2, 3];

        page.set_data(data.clone()).unwrap();
        assert_eq!(page.data(), &data);
    }

    #[test]
    fn test_page_set_data_too_large() {
        let mut page = Page::new(0);
        let huge_data = vec![0; PAGE_SIZE + 1];

        let result = page.set_data(huge_data);
        assert!(matches!(result, Err(PageError::PageTooLarge)));
    }

    #[test]
    fn test_header_roundtrip() {
        let data = vec![1, 2, 3, 4, 5];
        let page = Page::from_data(7, data.clone()).unwrap();

        let bytes = page.to_bytes().unwrap();
        assert_eq!(bytes.len(), PAGE_SIZE);

        // 4-byte little-endian length, then the checksum
        assert_eq!(
            u32::from_le_bytes(bytes[0..4].try_into().unwrap()),
            data.len() as u32
        );
        assert_eq!(stored_checksum(&bytes), image_checksum(&bytes));
        // Payload follows the header
        assert_eq!(&bytes[8..8 + data.len()], data.as_slice());
        // Zero padding fills the rest
        assert!(bytes[8 + data.len()..].iter().all(|&b| b == 0));

        // Decode roundtrip preserves id and data
        let decoded = Page::from_bytes(7, &bytes).unwrap();
        assert_eq!(decoded, page);
    }

    #[test]
    fn test_header_roundtrip_empty_page() {
        let page = Page::new(3);
        let bytes = page.to_bytes().unwrap();

        assert_eq!(u32::from_le_bytes(bytes[0..4].try_into().unwrap()), 0);
        // A framed empty page is not the never-written image.
        assert_ne!(stored_checksum(&bytes), 0);
        assert!(bytes[8..].iter().all(|&b| b == 0));

        let decoded = Page::from_bytes(3, &bytes).unwrap();
        assert_eq!(decoded, page);
        assert!(decoded.is_empty());
    }

    #[test]
    fn test_never_written_page_decodes_empty() {
        let decoded = Page::from_bytes(5, &[0u8; PAGE_SIZE]).unwrap();
        assert!(decoded.is_empty());
    }

    #[test]
    fn test_header_roundtrip_max_data() {
        let data = vec![0xABu8; PAGE_SIZE - 8];
        let page = Page::from_data(9, data.clone()).unwrap();

        let bytes = page.to_bytes().unwrap();
        assert_eq!(
            u32::from_le_bytes(bytes[0..4].try_into().unwrap()),
            (PAGE_SIZE - 8) as u32
        );

        let decoded = Page::from_bytes(9, &bytes).unwrap();
        assert_eq!(decoded.data(), data.as_slice());
    }

    #[test]
    fn test_to_bytes_rejects_oversize_data() {
        // set_data permits up to PAGE_SIZE bytes, but the 8-byte header
        // would then overflow the fixed-size image.
        let mut page = Page::new(0);
        page.set_data(vec![0u8; PAGE_SIZE - 4]).unwrap();

        let result = page.to_bytes();
        assert!(matches!(result, Err(PageError::PageTooLarge)));
    }

    /// Re-frames `bytes` with a correct checksum, whatever its length says.
    fn reseal(bytes: &mut [u8; PAGE_SIZE]) {
        let checksum = image_checksum(bytes);
        bytes[4..8].copy_from_slice(&checksum.to_le_bytes());
    }

    #[test]
    fn test_from_bytes_rejects_corrupt_length() {
        // An intact image whose length is larger than PAGE_SIZE - 8.
        let mut bytes = [0u8; PAGE_SIZE];
        bytes[0..4].copy_from_slice(&9999u32.to_le_bytes());
        reseal(&mut bytes);

        let result = Page::from_bytes(0, &bytes);
        match result {
            Err(PageError::Serialization(msg)) => {
                assert!(msg.contains("exceeds maximum"));
            }
            other => panic!("Expected Serialization error, got {other:?}"),
        }
    }

    #[test]
    fn test_from_bytes_rejects_u32_max_length() {
        let mut bytes = [0u8; PAGE_SIZE];
        bytes[0..4].copy_from_slice(&u32::MAX.to_le_bytes());
        reseal(&mut bytes);

        let result = Page::from_bytes(0, &bytes);
        assert!(matches!(result, Err(PageError::Serialization(_))));
    }

    #[test]
    fn test_from_bytes_length_boundary() {
        // Max allowed length (PAGE_SIZE - 8) decodes fine.
        let mut bytes = [0u8; PAGE_SIZE];
        bytes[0..4].copy_from_slice(&((PAGE_SIZE - 8) as u32).to_le_bytes());
        reseal(&mut bytes);
        let page = Page::from_bytes(0, &bytes).unwrap();
        assert_eq!(page.data().len(), PAGE_SIZE - 8);

        // Max allowed length + 1 is rejected.
        let mut bytes = [0u8; PAGE_SIZE];
        bytes[0..4].copy_from_slice(&((PAGE_SIZE - 7) as u32).to_le_bytes());
        reseal(&mut bytes);
        let result = Page::from_bytes(0, &bytes);
        assert!(matches!(result, Err(PageError::Serialization(_))));
    }

    #[test]
    fn test_from_bytes_rejects_bad_checksum() {
        let mut bytes = frame_page_image(&[1, 2, 3]).unwrap();
        bytes[4] ^= 0xFF;
        assert!(matches!(
            Page::from_bytes(4, &bytes),
            Err(PageError::ChecksumMismatch { page_id: 4 })
        ));
    }

    #[test]
    fn test_torn_page_is_detected() {
        // Issue #1266: a power failure mid-write leaves some 512-byte
        // sectors from the new image and the rest from the old one.
        let old = frame_page_image(&[0x11; MAX_PAGE_DATA]).unwrap();
        let new = frame_page_image(&[0x22; MAX_PAGE_DATA - 1]).unwrap();
        for mask in 1u8..0xFF {
            let mut torn = old;
            for sector in 0..8 {
                if mask & (1 << sector) != 0 {
                    let range = sector * 512..(sector + 1) * 512;
                    torn[range.clone()].copy_from_slice(&new[range]);
                }
            }
            assert!(!page_image_is_intact(&torn), "mask {mask:#010b}");
            assert!(matches!(
                Page::from_bytes(0, &torn),
                Err(PageError::ChecksumMismatch { .. })
            ));
        }
    }

    #[test]
    fn test_torn_first_write_is_detected() {
        // The first write of a page tears against zeros.
        let new = frame_page_image(&[0x5A; 4000]).unwrap();
        let mut torn = [0u8; PAGE_SIZE];
        torn[..512].copy_from_slice(&new[..512]);
        assert!(!page_image_is_intact(&torn));
    }

    #[test]
    fn test_frame_rejects_oversize() {
        assert!(matches!(
            frame_page_image(&[0u8; PAGE_SIZE - 7]),
            Err(PageError::PageTooLarge)
        ));
    }

    proptest::proptest! {
        #[test]
        fn prop_frame_roundtrips(data in proptest::collection::vec(proptest::num::u8::ANY, 0..MAX_PAGE_DATA)) {
            let bytes = frame_page_image(&data).unwrap();
            proptest::prop_assert!(page_image_is_intact(&bytes));
            let page = Page::from_bytes(1, &bytes).unwrap();
            proptest::prop_assert_eq!(page.data(), data.as_slice());
        }

        #[test]
        fn prop_any_flipped_bit_is_detected(
            data in proptest::collection::vec(proptest::num::u8::ANY, 0..MAX_PAGE_DATA),
            bit in 0usize..PAGE_SIZE * 8,
        ) {
            let mut bytes = frame_page_image(&data).unwrap();
            bytes[bit / 8] ^= 1 << (bit % 8);
            proptest::prop_assert!(!page_image_is_intact(&bytes));
        }
    }

    #[test]
    fn test_page_id_is_positional_not_stored() {
        // The on-disk image carries no page id; the same bytes decode under
        // any id the caller supplies.
        let page = Page::from_data(11, vec![1, 2, 3]).unwrap();
        let bytes = page.to_bytes().unwrap();

        let as_other = Page::from_bytes(99, &bytes).unwrap();
        assert_eq!(as_other.id(), 99);
        assert_eq!(as_other.data(), page.data());
    }
}
