use super::*;
use proptest::prelude::*;

fn meta(epoch: u64, index: u64) -> PageMeta {
    PageMeta {
        epoch,
        index,
        seq: 1,
        count: 1,
        tail: false,
    }
}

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
    let written = PageMeta {
        epoch: 3,
        index: 5,
        seq: 42,
        count: 7,
        tail: true,
    };
    let page = encode_data_page(&written, b"frames").unwrap();
    let decoded = decode_data_page(&page, 3).unwrap();
    assert_eq!(decoded.payload, b"frames");
    assert_eq!(decoded.meta, written);
}

#[test]
fn home_and_tail_copies_are_told_apart() {
    let page = encode_data_page(&meta(1, 0), b"x").unwrap();
    assert!(!decode_data_page(&page, 1).unwrap().meta.tail);
}

#[test]
fn full_and_empty_payloads_round_trip() {
    let full = [0xA5u8; DATA_PAGE_CAPACITY];
    let page = encode_data_page(&meta(1, 0), &full).unwrap();
    assert_eq!(decode_data_page(&page, 1).unwrap().payload, &full[..]);
    let page = encode_data_page(&meta(1, 1), &[]).unwrap();
    assert_eq!(decode_data_page(&page, 1).unwrap().payload, &[][..]);
}

#[test]
fn oversized_payload_is_rejected() {
    let big = [0u8; DATA_PAGE_CAPACITY + 1];
    assert_eq!(
        encode_data_page(&meta(1, 0), &big),
        Err(WalPageError::PayloadTooLarge(DATA_PAGE_CAPACITY + 1))
    );
}

#[test]
fn blank_data_page_is_blank() {
    assert_eq!(
        decode_data_page(&[0u8; PAGE_SIZE], 1),
        Err(WalPageError::Blank)
    );
}

#[test]
fn page_from_older_log_is_wrong_epoch() {
    let page = encode_data_page(&meta(1, 4), b"old").unwrap();
    assert_eq!(
        decode_data_page(&page, 2),
        Err(WalPageError::WrongEpoch {
            found: 1,
            expected: 2
        })
    );
}

#[test]
fn absurd_length_is_bad_length() {
    let mut page = encode_data_page(&meta(1, 0), b"x").unwrap();
    page[32..36].copy_from_slice(&LENGTH_MASK.to_le_bytes());
    assert_eq!(
        decode_data_page(&page, 1),
        Err(WalPageError::BadLength(LENGTH_MASK))
    );
}

#[test]
fn home_pages_follow_the_slots() {
    assert_eq!(home_page(0), FIRST_HOME_PAGE);
    assert!(
        TAIL_SLOTS
            .iter()
            .all(|&slot| slot < FIRST_HOME_PAGE && !HEADER_SLOTS.contains(&slot))
    );
    assert!(HEADER_SLOTS.iter().all(|&slot| slot < TAIL_SLOTS[0]));
    assert_eq!(home_page(u64::MAX), PageId::MAX);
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
        let mut page = encode_data_page(&meta(9, 3), &payload).unwrap();
        let covered = DATA_PAGE_HEADER + payload.len();
        prop_assume!(byte < covered);
        page[byte] ^= 1 << bit;
        prop_assert!(decode_data_page(&page, 9).is_err());
    }

    /// Encode then decode is the identity on payload and fields.
    #[test]
    fn data_page_round_trips(
        payload in proptest::collection::vec(any::<u8>(), 0..DATA_PAGE_CAPACITY),
        epoch in any::<u64>(),
        index in any::<u64>(),
        seq in any::<u64>(),
        count in any::<u32>(),
        tail in any::<bool>(),
    ) {
        let written = PageMeta { epoch, index, seq, count, tail };
        let page = encode_data_page(&written, &payload).unwrap();
        let decoded = decode_data_page(&page, epoch).unwrap();
        prop_assert_eq!(decoded.payload, &payload[..]);
        prop_assert_eq!(decoded.meta, written);
    }
}
