use super::*;
use proptest::prelude::*;

#[test]
fn header_round_trip() {
    assert_eq!(decode_header(&encode_header(7)), Ok(7));
}

#[test]
fn blank_header_is_reported_as_blank() {
    assert_eq!(decode_header(&[0u8; PAGE_SIZE]), Err(WalPageError::Blank));
}

#[test]
fn foreign_header_is_bad_magic() {
    let mut page = encode_header(1);
    page[0] = b'X';
    assert_eq!(decode_header(&page), Err(WalPageError::BadMagic));
}

#[test]
fn corrupt_header_epoch_fails_checksum() {
    let mut page = encode_header(1);
    page[9] ^= 0x01;
    assert_eq!(decode_header(&page), Err(WalPageError::BadChecksum));
}

#[test]
fn data_page_round_trip() {
    let page = encode_data_page(3, 5, b"frames", true, true).unwrap();
    let decoded = decode_data_page(&page, 3, 5).unwrap();
    assert_eq!(decoded.payload, b"frames");
    assert!(decoded.starts_flush && decoded.ends_flush);
}

#[test]
fn full_and_empty_payloads_round_trip() {
    let full = [0xA5u8; DATA_PAGE_CAPACITY];
    let page = encode_data_page(1, 1, &full, true, true).unwrap();
    assert_eq!(decode_data_page(&page, 1, 1).unwrap().payload, &full[..]);
    let page = encode_data_page(1, 2, &[], true, true).unwrap();
    assert_eq!(decode_data_page(&page, 1, 2).unwrap().payload, &[][..]);
}

#[test]
fn oversized_payload_is_rejected() {
    let big = [0u8; DATA_PAGE_CAPACITY + 1];
    assert_eq!(
        encode_data_page(1, 1, &big, true, true),
        Err(WalPageError::PayloadTooLarge(DATA_PAGE_CAPACITY + 1))
    );
}

#[test]
fn blank_data_page_is_blank() {
    assert_eq!(
        decode_data_page(&[0u8; PAGE_SIZE], 1, 1),
        Err(WalPageError::Blank)
    );
}

#[test]
fn page_from_older_log_is_wrong_epoch() {
    let page = encode_data_page(1, 4, b"old", true, true).unwrap();
    assert_eq!(
        decode_data_page(&page, 2, 4),
        Err(WalPageError::WrongEpoch {
            found: 1,
            expected: 2
        })
    );
}

#[test]
fn misplaced_page_is_wrong_index() {
    let page = encode_data_page(1, 4, b"x", true, true).unwrap();
    assert_eq!(
        decode_data_page(&page, 1, 5),
        Err(WalPageError::WrongIndex {
            found: 4,
            expected: 5
        })
    );
}

#[test]
fn absurd_length_is_bad_length() {
    let mut page = encode_data_page(1, 1, b"x", true, true).unwrap();
    page[20..24].copy_from_slice(&u32::MAX.to_le_bytes());
    assert_eq!(
        decode_data_page(&page, 1, 1),
        Err(WalPageError::BadLength(u32::MAX))
    );
}

#[test]
fn end_of_flush_flag_round_trips() {
    let page = encode_data_page(1, 1, b"mid", false, false).unwrap();
    let decoded = decode_data_page(&page, 1, 1).unwrap();
    assert_eq!(decoded.payload, b"mid");
    assert!(!decoded.starts_flush);
    assert!(!decoded.ends_flush);
    let page = encode_data_page(1, 2, b"first", true, false).unwrap();
    let decoded = decode_data_page(&page, 1, 2).unwrap();
    assert!(decoded.starts_flush);
    assert!(!decoded.ends_flush);
}

proptest! {
    /// Any single-bit flip in the covered bytes of a data page is detected:
    /// a torn or corrupted page never decodes as valid.
    #[test]
    fn any_bit_flip_in_data_page_is_detected(
        payload in proptest::collection::vec(any::<u8>(), 0..64),
        byte in 0usize..(DATA_PAGE_HEADER + 64),
        bit in 0u8..8,
    ) {
        let mut page = encode_data_page(9, 3, &payload, true, true).unwrap();
        let covered = DATA_PAGE_HEADER + payload.len();
        prop_assume!(byte < covered);
        page[byte] ^= 1 << bit;
        prop_assert!(decode_data_page(&page, 9, 3).is_err());
    }

    /// Encode then decode is the identity on payload, epoch and index.
    #[test]
    fn data_page_round_trips(
        payload in proptest::collection::vec(any::<u8>(), 0..DATA_PAGE_CAPACITY),
        epoch in any::<u64>(),
        index in any::<u64>(),
    ) {
        let page = encode_data_page(epoch, index, &payload, true, true).unwrap();
        let decoded = decode_data_page(&page, epoch, index).unwrap();
        prop_assert_eq!(decoded.payload, &payload[..]);
        prop_assert!(decoded.ends_flush);
    }
}
