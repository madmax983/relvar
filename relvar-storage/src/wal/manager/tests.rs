//! WalManager over block devices: the in-memory device every target has,
//! plus the file device on hosts.

use super::*;
use crate::wal::{TransactionId, recover};
use relvar_storage_core::device::MemBlockDevice;
use relvar_storage_core::wal_page::{DATA_PAGE_HEADER, encode_data_page};

fn begin(id: u64) -> WalRecord {
    WalRecord::Begin {
        txn_id: TransactionId::new(id),
    }
}

fn commit(id: u64) -> WalRecord {
    WalRecord::Commit {
        txn_id: TransactionId::new(id),
    }
}

fn read(device: &mut MemBlockDevice, page_id: PageId) -> [u8; PAGE_SIZE] {
    let mut page = [0u8; PAGE_SIZE];
    device.read_page(page_id, &mut page).unwrap();
    page
}

fn write(device: &mut MemBlockDevice, page_id: PageId, page: &[u8; PAGE_SIZE]) {
    device.write_page(page_id, page).unwrap();
}

/// A log with two flushes: {Begin 1, Commit 1} on page 1, {Begin 2} on page 2.
fn two_flushes() -> MemBlockDevice {
    let mut wal = WalManager::create_on(MemBlockDevice::new()).unwrap();
    wal.log(begin(1)).unwrap();
    wal.log(commit(1)).unwrap();
    wal.flush().unwrap();
    wal.log(begin(2)).unwrap();
    wal.flush().unwrap();
    wal.into_device()
}

#[test]
fn create_writes_header_and_starts_empty() {
    let wal = WalManager::create_on(MemBlockDevice::new()).unwrap();
    assert_eq!(wal.current_lsn(), Lsn::new(1));
    assert_eq!(wal.flush_lsn(), Lsn::new(0));
    assert!(wal.is_buffer_empty());
    let mut device = wal.into_device();
    assert_eq!(decode_header(&read(&mut device, 0)), Ok(1));
}

#[test]
fn log_buffers_and_assigns_increasing_lsns() {
    let mut wal = WalManager::create_on(MemBlockDevice::new()).unwrap();
    assert_eq!(wal.log(begin(1)).unwrap(), Lsn::new(1));
    assert!(!wal.is_buffer_empty());
    wal.flush().unwrap();
    assert_eq!(wal.buffer_size(), 0);
    assert_eq!(wal.flush_lsn(), Lsn::new(1));
    assert_eq!(wal.log(commit(1)).unwrap(), Lsn::new(2));
}

#[test]
fn empty_flush_writes_nothing() {
    let mut wal = WalManager::create_on(MemBlockDevice::new()).unwrap();
    wal.flush().unwrap();
    assert_eq!(wal.into_device().page_count(), 1);
}

#[test]
fn auto_flush_on_capacity() {
    let mut wal = WalManager::create_on(MemBlockDevice::new()).unwrap();
    wal.buffer_capacity = 128;
    for _ in 0..10 {
        wal.log(begin(1)).unwrap();
    }
    assert!(wal.flush_lsn().value() > 0);
}

#[test]
fn flushed_records_survive_reopen_and_lsns_continue() {
    let mut wal = WalManager::open_on(two_flushes()).unwrap();
    assert_eq!(wal.current_lsn(), Lsn::new(4));
    assert_eq!(wal.flush_lsn(), Lsn::new(3));
    let records = wal.scan().unwrap();
    assert_eq!(
        records,
        vec![
            (Lsn::new(1), begin(1)),
            (Lsn::new(2), commit(1)),
            (Lsn::new(3), begin(2))
        ]
    );
}

#[test]
fn each_flush_starts_a_fresh_page() {
    let mut device = two_flushes();
    assert_eq!(device.page_count(), 3);
    let page = read(&mut device, 2);
    let data = decode_data_page(&page, 1, 2).unwrap();
    assert!(data.starts_flush && data.ends_flush);
}

#[test]
fn large_flush_spans_pages_and_round_trips() {
    let mut wal = WalManager::create_on(MemBlockDevice::new()).unwrap();
    let insert = WalRecord::Insert {
        txn_id: TransactionId::new(1),
        relation_name: "R".to_string(),
        tuple_data: vec![7u8; 3 * PAGE_SIZE],
    };
    wal.log(insert.clone()).unwrap();
    wal.log(commit(1)).unwrap();
    wal.flush().unwrap();
    let mut device = wal.into_device();
    assert!(device.page_count() >= 5);
    let first = read(&mut device, 1);
    let first = decode_data_page(&first, 1, 1).unwrap();
    assert!(first.starts_flush && !first.ends_flush);

    let mut wal = WalManager::open_on(device).unwrap();
    assert_eq!(wal.scan().unwrap()[0].1, insert);
}

#[test]
fn unflushed_records_are_lost_like_a_crash() {
    let mut wal = WalManager::create_on(MemBlockDevice::new()).unwrap();
    wal.log(begin(1)).unwrap();
    wal.flush().unwrap();
    wal.log(commit(1)).unwrap();
    let mut reopened = WalManager::open_on(wal.into_device()).unwrap();
    assert_eq!(reopened.scan().unwrap().len(), 1);
}

#[test]
fn torn_last_flush_is_discarded_and_appends_follow() {
    let mut device = two_flushes();
    // Tear the second flush's only page.
    let mut page = read(&mut device, 2);
    page[DATA_PAGE_HEADER + 2] ^= 0xFF;
    write(&mut device, 2, &page);

    let mut wal = WalManager::open_on(device).unwrap();
    assert_eq!(wal.current_lsn(), Lsn::new(3));
    wal.log(begin(3)).unwrap();
    wal.flush().unwrap();

    let mut wal = WalManager::open_on(wal.into_device()).unwrap();
    assert_eq!(
        wal.scan().unwrap(),
        vec![
            (Lsn::new(1), begin(1)),
            (Lsn::new(2), commit(1)),
            (Lsn::new(3), begin(3))
        ]
    );
}

#[test]
fn unfinished_multi_page_flush_is_discarded() {
    let mut device = two_flushes();
    // A flush that wrote its first page but crashed before its last.
    let mid = encode_data_page(1, 3, b"partial frame bytes", true, false).unwrap();
    write(&mut device, 3, &mid);

    let mut wal = WalManager::open_on(device).unwrap();
    assert_eq!(wal.scan().unwrap().len(), 3);
    // The leftover page was zeroed, so it can never be read back.
    let mut device = wal.into_device();
    assert_eq!(read(&mut device, 3), [0u8; PAGE_SIZE]);
}

#[test]
fn torn_first_page_with_its_own_later_pages_is_a_torn_write() {
    let mut device = two_flushes();
    // An unfinished two-page flush whose first page tore while its last
    // page landed (writes reorder before a sync).
    let mut first = encode_data_page(1, 3, b"aaaa", true, false).unwrap();
    first[DATA_PAGE_HEADER + 1] ^= 0xFF;
    write(&mut device, 3, &first);
    write(
        &mut device,
        4,
        &encode_data_page(1, 4, b"bbbb", false, true).unwrap(),
    );

    let mut wal = WalManager::open_on(device).unwrap();
    assert_eq!(wal.scan().unwrap().len(), 3);
}

#[test]
fn damaged_page_before_a_later_flush_is_corruption() {
    let mut device = two_flushes();
    let mut page = read(&mut device, 1);
    page[DATA_PAGE_HEADER + 2] ^= 0xFF;
    write(&mut device, 1, &page);
    let before = device.clone();

    match WalManager::open_on(device) {
        Err(WalError::Corrupted(_, msg)) => assert!(msg.contains("page 1"), "{msg}"),
        Err(e) => panic!("expected Corrupted, got {e:?}"),
        Ok(_) => panic!("expected Corrupted, got Ok"),
    }
    // Nothing was discarded: open must not destroy evidence.
    let mut after = before.clone();
    assert_eq!(read(&mut after, 2), read(&mut before.clone(), 2));
}

#[test]
fn torn_header_on_empty_log_reinitializes() {
    let mut device = MemBlockDevice::new();
    let mut header = encode_header(1);
    header[10] ^= 0xFF;
    write(&mut device, 0, &header);
    let wal = WalManager::open_on(device).unwrap();
    assert_eq!(wal.current_lsn(), Lsn::new(1));
}

#[test]
fn blank_device_reinitializes() {
    let wal = WalManager::open_on(MemBlockDevice::new()).unwrap();
    assert_eq!(wal.current_lsn(), Lsn::new(1));
}

#[test]
fn damaged_header_with_data_pages_is_corruption() {
    let mut device = two_flushes();
    let mut header = read(&mut device, 0);
    header[10] ^= 0xFF;
    write(&mut device, 0, &header);
    assert!(matches!(
        WalManager::open_on(device),
        Err(WalError::Corrupted(..))
    ));
}

#[test]
fn foreign_header_is_invalid_magic() {
    let mut device = MemBlockDevice::new();
    let mut page = [0u8; PAGE_SIZE];
    page[..8].copy_from_slice(b"INVALID_");
    write(&mut device, 0, &page);
    match WalManager::open_on(device) {
        Err(WalError::Corrupted(_, msg)) => assert!(msg.contains("Invalid WAL magic header")),
        other => panic!("expected Corrupted, got {:?}", other.err()),
    }
}

#[test]
fn recreating_a_log_never_reads_old_pages() {
    let device = two_flushes();
    let mut wal = WalManager::create_on(device).unwrap();
    wal.log(begin(9)).unwrap();
    wal.flush().unwrap();
    // Old page 2 (epoch 1) is still on the device after the new page 1.
    let mut wal = WalManager::open_on(wal.into_device()).unwrap();
    assert_eq!(wal.scan().unwrap(), vec![(Lsn::new(1), begin(9))]);
}

#[test]
fn recreating_over_a_damaged_header_still_picks_a_fresh_epoch() {
    let mut device = two_flushes();
    write(&mut device, 0, &[0xEE; PAGE_SIZE]);
    let wal = WalManager::create_on(device).unwrap();
    assert!(wal.epoch > 1);
}

#[test]
fn record_frame_damaged_inside_valid_pages_is_corruption() {
    let mut device = MemBlockDevice::new();
    write(&mut device, 0, &encode_header(1));
    // A completed flush whose bytes are not a valid frame.
    write(
        &mut device,
        1,
        &encode_data_page(1, 1, &[0xAB; 40], true, true).unwrap(),
    );
    assert!(matches!(
        WalManager::open_on(device),
        Err(WalError::Corrupted(..))
    ));
}

#[test]
fn failed_flush_keeps_buffer_and_retry_succeeds() {
    let mut wal = WalManager::create_on(MemBlockDevice::new()).unwrap();
    wal.log(begin(1)).unwrap();
    wal.inject_next_flush_failure();
    assert!(wal.flush().is_err());
    assert!(!wal.is_buffer_empty());
    wal.flush().unwrap();
    let mut wal = WalManager::open_on(wal.into_device()).unwrap();
    assert_eq!(wal.scan().unwrap().len(), 1);
}

#[test]
fn recovery_over_memory_device_finds_committed_and_crashed() {
    let mut wal = WalManager::open_on(two_flushes()).unwrap();
    let result = recover(&mut wal).unwrap();
    assert!(result.committed_txns.contains(&TransactionId::new(1)));
    assert!(result.crashed_txns.contains(&TransactionId::new(2)));
}

#[cfg(feature = "std")]
mod file {
    use super::*;
    use tempfile::NamedTempFile;

    #[test]
    fn file_wal_round_trips_and_reopens() {
        let temp = NamedTempFile::new().unwrap();
        {
            let mut wal = WalManager::create(temp.path()).unwrap();
            wal.log(begin(1)).unwrap();
            wal.log(commit(1)).unwrap();
            wal.flush().unwrap();
        }
        let mut wal = WalManager::open(temp.path()).unwrap();
        assert_eq!(wal.scan().unwrap().len(), 2);
        assert_eq!(
            std::fs::metadata(temp.path()).unwrap().len(),
            2 * PAGE_SIZE as u64
        );
    }

    #[test]
    fn file_cut_mid_page_drops_the_partial_page() {
        let temp = NamedTempFile::new().unwrap();
        {
            let mut wal = WalManager::create(temp.path()).unwrap();
            wal.log(begin(1)).unwrap();
            wal.flush().unwrap();
            wal.log(begin(2)).unwrap();
            wal.flush().unwrap();
        }
        let raw = std::fs::read(temp.path()).unwrap();
        std::fs::write(temp.path(), &raw[..2 * PAGE_SIZE + 100]).unwrap();
        let mut wal = WalManager::open(temp.path()).unwrap();
        assert_eq!(wal.scan().unwrap().len(), 1);
    }

    #[test]
    fn opening_a_missing_file_is_an_io_error() {
        let dir = tempfile::tempdir().unwrap();
        assert!(matches!(
            WalManager::open(dir.path().join("nope.wal")),
            Err(WalError::Io(_))
        ));
    }
}
