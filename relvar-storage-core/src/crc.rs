//! IEEE CRC-32 (ISO 3309) checksum.
//!
//! Backed by `crc32fast` (`no_std`, no heap allocation, usable on every
//! target including `thumbv8m`); the `const`-computed table below is the
//! byte-at-a-time reference the tests check it against. Used by the WAL v2
//! frame format to detect torn writes (each frame's CRC covers its length
//! headers plus payload, so a partial write can never decode silently), by
//! heap pages and by the page journal (ADR 0008).
//!
//! Polynomial: `0xEDB88320` (reflected form of the IEEE polynomial).

/// CRC-32 lookup table, computed at compile time.
#[cfg(test)]
const fn build_table() -> [u32; 256] {
    let mut table = [0u32; 256];
    let mut i = 0usize;
    while i < 256 {
        let mut crc = i as u32;
        let mut j = 0;
        while j < 8 {
            if crc & 1 == 1 {
                crc = (crc >> 1) ^ 0xEDB8_8320;
            } else {
                crc >>= 1;
            }
            j += 1;
        }
        table[i] = crc;
        i += 1;
    }
    table
}

#[cfg(test)]
static CRC_TABLE: [u32; 256] = build_table();

/// An incremental IEEE CRC-32: feed the input in pieces with
/// [`update`](Self::update), then read it with [`finish`](Self::finish).
///
/// `Crc32::new().update(a).update(b).finish() == crc32(&[a, b].concat())`.
/// Heap pages use it to checksum a page image with its checksum field left
/// out, without copying the page.
///
/// Backed by `crc32fast`: SIMD (PCLMULQDQ on x86-64, the CRC instructions
/// on ARMv8) when the CPU has it, a portable slicing-by-16 loop otherwise.
/// Every heap page read checksums 4 KiB (ADR 0008), which the byte-at-a-time
/// table loop made several times slower than the read itself.
///
/// # Examples
///
/// ```
/// use relvar_storage_core::crc::{Crc32, crc32};
///
/// let whole = crc32(b"123456789");
/// let pieces = Crc32::new().update(b"1234").update(b"56789").finish();
/// assert_eq!(pieces, whole);
/// ```
#[derive(Debug, Clone, Default)]
pub struct Crc32 {
    hasher: crc32fast::Hasher,
}

impl Crc32 {
    /// A checksum of no input yet.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Feeds `data`.
    #[must_use]
    pub fn update(mut self, data: &[u8]) -> Self {
        self.hasher.update(data);
        self
    }

    /// The CRC-32 of everything fed so far.
    #[must_use]
    pub fn finish(self) -> u32 {
        self.hasher.finalize()
    }
}

/// Computes the IEEE CRC-32 checksum of `data`.
///
/// # Examples
///
/// ```
/// use relvar_storage_core::crc::crc32;
///
/// // Standard check vector.
/// assert_eq!(crc32(b"123456789"), 0xCBF4_3926);
/// ```
pub fn crc32(data: &[u8]) -> u32 {
    crc32fast::hash(data)
}

/// The byte-at-a-time reference loop, for tests of the sliced one.
#[cfg(test)]
fn crc32_bytewise(data: &[u8]) -> u32 {
    let mut crc = 0xFFFF_FFFFu32;
    for &byte in data {
        let index = ((crc ^ u32::from(byte)) & 0xFF) as usize;
        crc = CRC_TABLE[index] ^ (crc >> 8);
    }
    !crc
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_crc32_standard_vector() {
        // The canonical CRC-32 check value.
        assert_eq!(crc32(b"123456789"), 0xCBF4_3926);
    }

    #[test]
    fn test_crc32_empty() {
        assert_eq!(crc32(b""), 0x0000_0000);
    }

    #[test]
    fn test_crc32_known_vectors() {
        assert_eq!(crc32(b"a"), 0xE8B7_BE43);
        assert_eq!(crc32(b"abc"), 0x3524_41C2);
        assert_eq!(crc32(b"message digest"), 0x2015_9D7F);
    }

    #[test]
    fn test_crc32_single_bit_flip_changes_checksum() {
        let a = crc32(b"hello world");
        let mut tampered = *b"hello world";
        tampered[0] ^= 0x01;
        assert_ne!(a, crc32(&tampered));
    }

    #[test]
    fn test_crc32_is_deterministic() {
        let data = b"The quick brown fox jumps over the lazy dog";
        assert_eq!(crc32(data), crc32(data));
    }

    #[test]
    fn test_crc32_table_first_entries() {
        // Spot-check the const-computed table against known values.
        assert_eq!(CRC_TABLE[0], 0x0000_0000);
        assert_eq!(CRC_TABLE[1], 0x7707_3096);
        assert_eq!(CRC_TABLE[255], 0x2D02_EF8D);
    }

    #[test]
    fn test_crc32_matches_bytewise_at_every_length() {
        // Every remainder length and alignment of the 8-byte loop.
        let data: alloc::vec::Vec<u8> = (0u32..300).map(|i| (i * 31 + 7) as u8).collect();
        for start in 0..8 {
            for end in start..data.len() {
                assert_eq!(crc32(&data[start..end]), crc32_bytewise(&data[start..end]));
            }
        }
    }

    #[test]
    fn test_crc32_incremental_matches_whole() {
        let data: alloc::vec::Vec<u8> = (0u32..4096).map(|i| (i ^ (i >> 3)) as u8).collect();
        for split in [0, 1, 3, 4, 8, 13, 4095, 4096] {
            let (a, b) = data.split_at(split);
            assert_eq!(Crc32::new().update(a).update(b).finish(), crc32(&data));
        }
    }

    proptest::proptest! {
        #[test]
        fn prop_equals_bytewise(data in proptest::collection::vec(proptest::num::u8::ANY, 0..2048)) {
            proptest::prop_assert_eq!(crc32(&data), crc32_bytewise(&data));
        }

        #[test]
        fn prop_split_anywhere(data in proptest::collection::vec(proptest::num::u8::ANY, 0..512), split in 0usize..512) {
            let split = split.min(data.len());
            let (a, b) = data.split_at(split);
            proptest::prop_assert_eq!(Crc32::new().update(a).update(b).finish(), crc32(&data));
        }
    }
}
