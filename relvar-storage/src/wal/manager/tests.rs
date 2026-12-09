//! WalManager over block devices: the in-memory device every target has,
//! plus the file device on hosts.

use super::*;
use crate::wal::{TransactionId, recover};
use proptest::prelude::*;
use relvar_storage_core::device::MemBlockDevice;
use relvar_storage_core::wal_page::DATA_PAGE_HEADER;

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

fn data_page(index: u64, seq: u64, count: u32, tail: bool, payload: &[u8]) -> [u8; PAGE_SIZE] {
    let meta = PageMeta {
        epoch: 1,
        index,
        seq,
        count,
        tail,
    };
    encode_data_page(&meta, payload).unwrap()
}

fn meta_at(device: &mut MemBlockDevice, page_id: PageId) -> PageMeta {
    decode_data_page(&read(device, page_id), 1).unwrap().meta
}

fn insert(id: u64, bytes: usize) -> WalRecord {
    WalRecord::Insert {
        txn_id: TransactionId::new(id),
        relation_name: "R".to_string(),
        tuple_data: vec![7u8; bytes],
    }
}

/// A log with two small flushes: {Begin 1, Commit 1}, then {Begin 2}. Both
/// fit in the tail page: the first copy is in slot 1, the second in slot 2.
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
fn small_flushes_alternate_tail_slots_and_do_not_grow_the_log() {
    let mut device = two_flushes();
    // The two header slots and the two tail slots; no home page yet.
    assert_eq!(device.page_count(), FIRST_HOME_PAGE);
    let first = meta_at(&mut device, TAIL_SLOTS[0]);
    let second = meta_at(&mut device, TAIL_SLOTS[1]);
    assert!(first.tail && second.tail);
    assert_eq!((first.index, second.index), (0, 0));
    assert!(second.seq > first.seq);

    let mut wal = WalManager::open_on(device).unwrap();
    wal.log(commit(2)).unwrap();
    wal.flush().unwrap();
    let mut device = wal.into_device();
    assert_eq!(
        device.page_count(),
        FIRST_HOME_PAGE,
        "a third small flush reuses slot 0"
    );
    assert!(meta_at(&mut device, TAIL_SLOTS[0]).seq > second.seq);
    let mut wal = WalManager::open_on(device).unwrap();
    assert_eq!(wal.scan().unwrap().len(), 4);
}

#[test]
fn tail_that_fills_moves_to_its_home_page() {
    let mut wal = WalManager::create_on(MemBlockDevice::new()).unwrap();
    let mut logged = 0;
    while wal.full_pages == 0 {
        wal.log(insert(logged, 500)).unwrap();
        wal.flush().unwrap();
        logged += 1;
    }
    let mut device = wal.into_device();
    let home = meta_at(&mut device, home_page(0));
    assert!(!home.tail);
    assert_eq!(home.index, 0);
    let mut wal = WalManager::open_on(device).unwrap();
    assert_eq!(wal.scan().unwrap().len(), usize::try_from(logged).unwrap());
}

#[test]
fn large_flush_spans_pages_and_round_trips() {
    let mut wal = WalManager::create_on(MemBlockDevice::new()).unwrap();
    let record = insert(1, 3 * PAGE_SIZE);
    wal.log(record.clone()).unwrap();
    wal.log(commit(1)).unwrap();
    wal.flush().unwrap();
    let mut device = wal.into_device();
    assert_eq!(device.page_count(), home_page(3));
    let first = meta_at(&mut device, home_page(0));
    assert_eq!(first.count, 4, "three full pages and a tail");
    assert!(meta_at(&mut device, TAIL_SLOTS[0]).tail);

    let mut wal = WalManager::open_on(device).unwrap();
    assert_eq!(wal.scan().unwrap()[0].1, record);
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
    // Tear the second flush's only page, the copy in slot 2.
    let mut page = read(&mut device, TAIL_SLOTS[1]);
    page[DATA_PAGE_HEADER + 2] ^= 0xFF;
    write(&mut device, TAIL_SLOTS[1], &page);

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
fn damaged_old_tail_copy_is_harmless() {
    let mut device = two_flushes();
    let mut page = read(&mut device, TAIL_SLOTS[0]);
    page[DATA_PAGE_HEADER + 2] ^= 0xFF;
    write(&mut device, TAIL_SLOTS[0], &page);

    let mut wal = WalManager::open_on(device).unwrap();
    assert_eq!(wal.scan().unwrap().len(), 3);
    let mut device = wal.into_device();
    assert_eq!(read(&mut device, TAIL_SLOTS[0]), [0u8; PAGE_SIZE]);
}

#[test]
fn unfinished_multi_page_flush_is_discarded() {
    let mut device = two_flushes();
    // A two-page flush that wrote its home page but crashed before its
    // tail copy.
    write(
        &mut device,
        home_page(0),
        &data_page(0, 9, 2, false, &[1; 4060]),
    );

    let mut wal = WalManager::open_on(device).unwrap();
    assert_eq!(wal.scan().unwrap().len(), 3);
    // The leftover page was zeroed, so it can never be read back.
    let mut device = wal.into_device();
    assert_eq!(read(&mut device, home_page(0)), [0u8; PAGE_SIZE]);
}

#[test]
fn torn_first_page_with_its_own_later_pages_is_a_torn_write() {
    let mut device = two_flushes();
    // An unfinished two-page flush whose home page tore while its tail copy
    // landed (writes reorder before a sync).
    let mut first = data_page(0, 3, 2, false, &[1; 4060]);
    first[DATA_PAGE_HEADER + 1] ^= 0xFF;
    write(&mut device, home_page(0), &first);
    write(
        &mut device,
        TAIL_SLOTS[0],
        &data_page(1, 3, 2, true, b"bbbb"),
    );

    let mut wal = WalManager::open_on(device).unwrap();
    assert_eq!(wal.scan().unwrap().len(), 3);
}

/// A log with three home pages, then a small flush after them.
fn homes_then_small_flush() -> MemBlockDevice {
    let mut wal = WalManager::create_on(MemBlockDevice::new()).unwrap();
    wal.log(insert(1, 3 * PAGE_SIZE)).unwrap();
    wal.flush().unwrap();
    wal.log(commit(1)).unwrap();
    wal.flush().unwrap();
    wal.into_device()
}

#[test]
fn damaged_page_before_a_later_flush_is_corruption() {
    let mut device = homes_then_small_flush();
    let mut page = read(&mut device, home_page(0));
    page[DATA_PAGE_HEADER + 2] ^= 0xFF;
    write(&mut device, home_page(0), &page);
    let before = device.clone();

    match WalManager::open_on(device.clone()) {
        Err(WalError::Corrupted(_, msg)) => {
            assert!(msg.contains(&format!("page {}", home_page(0))), "{msg}");
        }
        Err(e) => panic!("expected Corrupted, got {e:?}"),
        Ok(_) => panic!("expected Corrupted, got Ok"),
    }
    // Nothing was discarded: open must not destroy evidence.
    for page_id in 0..before.page_count() {
        assert_eq!(
            read(&mut device, page_id),
            read(&mut before.clone(), page_id)
        );
    }
}

#[test]
fn damaged_home_page_before_the_tail_is_corruption() {
    let mut device = homes_then_small_flush();
    // The last flush wrote only its tail copy; the home page before it is
    // durable data from an earlier flush.
    let mut page = read(&mut device, home_page(2));
    page[DATA_PAGE_HEADER + 2] ^= 0xFF;
    write(&mut device, home_page(2), &page);
    assert!(matches!(
        WalManager::open_on(device),
        Err(WalError::Corrupted(..))
    ));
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
    // Old slot 2 (epoch 1) is still on the device next to the new slot 1.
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
        TAIL_SLOTS[0],
        &data_page(0, 1, 1, true, &[0xAB; 40]),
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

/// Each insert's transaction and size: enough to compare logs readably.
fn summary(records: &[WalRecord]) -> Vec<(u64, usize)> {
    records
        .iter()
        .map(|record| match record {
            WalRecord::Insert {
                txn_id, tuple_data, ..
            } => (txn_id.value(), tuple_data.len()),
            _ => (u64::MAX, 0),
        })
        .collect()
}

/// Flushes `sizes` (record payload bytes per flush) on a fresh log, then
/// crashes during one more flush of `last` bytes: of the pages that flush
/// writes, only those `landed` selects reach the device, one maybe torn.
/// Reopening must find every earlier record and either all of the last
/// flush or none of it.
fn crash_during_flush(sizes: &[usize], last: usize, landed: &[bool], tear: Option<usize>) {
    let mut wal = WalManager::create_on(MemBlockDevice::new()).unwrap();
    let mut records = Vec::new();
    for (i, &size) in sizes.iter().enumerate() {
        let record = insert(i as u64, size);
        wal.log(record.clone()).unwrap();
        wal.flush().unwrap();
        records.push(record);
    }
    let before = wal.device.clone();
    let last_record = insert(999, last);
    wal.log(last_record.clone()).unwrap();
    wal.flush().unwrap();
    let mut after = wal.into_device();

    // Rebuild the crash: start from `before` and apply a subset of the
    // pages the last flush changed.
    let mut crashed = before.clone();
    let mut changed = Vec::new();
    for page_id in 0..after.page_count() {
        let new = read(&mut after, page_id);
        let old = if page_id < before.page_count() {
            read(&mut before.clone(), page_id)
        } else {
            [0u8; PAGE_SIZE]
        };
        if new != old {
            changed.push((page_id, old, new));
        }
    }
    for (n, (page_id, old, new)) in changed.iter().enumerate() {
        if tear == Some(n) {
            let mut torn = *old;
            torn[..PAGE_SIZE / 2].copy_from_slice(&new[..PAGE_SIZE / 2]);
            write(&mut crashed, *page_id, &torn);
        } else if landed.get(n).copied().unwrap_or(true) {
            write(&mut crashed, *page_id, new);
        }
    }
    // A tear that leaves the page's checked bytes as written (the tear fell
    // past the end of its payload) is a complete write.
    let all_landed = changed.iter().all(|(page_id, _, new)| {
        let now = read(&mut crashed, *page_id);
        decode_data_page(&now, 1).ok() == decode_data_page(new, 1).ok()
    });

    let mut wal = WalManager::open_on(crashed).unwrap();
    let found: Vec<WalRecord> = wal.scan().unwrap().into_iter().map(|(_, r)| r).collect();
    if all_landed {
        records.push(last_record);
    }
    assert_eq!(summary(&found), summary(&records));
    // The recovered log takes new flushes.
    wal.log(commit(1)).unwrap();
    wal.flush().unwrap();
    let mut wal = WalManager::open_on(wal.into_device()).unwrap();
    assert_eq!(wal.scan().unwrap().len(), records.len() + 1);
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(256))]

    /// A crash mid-flush, with any subset of its page writes landing and
    /// one of them maybe torn, never loses or damages an earlier flush.
    #[test]
    fn crash_mid_flush_keeps_every_earlier_flush(
        sizes in proptest::collection::vec(0usize..6000, 0..8),
        last in 0usize..9000,
        landed in proptest::collection::vec(any::<bool>(), 4),
        tear in proptest::option::of(0usize..4),
    ) {
        crash_during_flush(&sizes, last, &landed, tear);
    }
}

/// A memory device whose writes start failing after a budget runs out.
#[derive(Clone)]
struct FlakyDevice {
    inner: MemBlockDevice,
    writes_left: Option<usize>,
}

#[derive(Debug)]
struct Flaky;

impl From<Flaky> for WalError {
    fn from(_: Flaky) -> Self {
        WalError::Device("flaky write".to_string())
    }
}

impl BlockDevice for FlakyDevice {
    type Error = Flaky;
    fn read_page(&mut self, page_id: PageId, buf: &mut [u8; PAGE_SIZE]) -> Result<(), Flaky> {
        self.inner.read_page(page_id, buf).map_err(|e| match e {})
    }
    fn write_page(&mut self, page_id: PageId, buf: &[u8; PAGE_SIZE]) -> Result<(), Flaky> {
        match &mut self.writes_left {
            Some(0) => return Err(Flaky),
            Some(n) => *n -= 1,
            None => {}
        }
        self.inner.write_page(page_id, buf).map_err(|e| match e {})
    }
    fn flush(&mut self) -> Result<(), Flaky> {
        self.inner.flush().map_err(|e| match e {})
    }
    fn page_count(&self) -> PageId {
        self.inner.page_count()
    }
}

/// A log on a flaky device with one small flush, then a multi-page flush
/// whose second page write fails.
fn failed_multi_page_flush() -> WalManager<FlakyDevice> {
    let device = FlakyDevice {
        inner: MemBlockDevice::new(),
        writes_left: None,
    };
    let mut wal = WalManager::create_on(device).unwrap();
    wal.log(begin(1)).unwrap();
    wal.flush().unwrap();
    wal.log(insert(2, 2 * PAGE_SIZE)).unwrap();
    wal.device.writes_left = Some(1);
    assert!(wal.flush().is_err());
    wal
}

#[test]
fn device_failure_mid_flush_then_retry_keeps_every_record() {
    let mut wal = failed_multi_page_flush();
    wal.device.writes_left = None;
    wal.log(commit(2)).unwrap();
    wal.flush().unwrap();
    let mut wal = WalManager::open_on(wal.into_device()).unwrap();
    assert_eq!(wal.scan().unwrap().len(), 3);
}

#[test]
fn device_failure_mid_flush_then_crash_keeps_earlier_flushes() {
    let mut device = failed_multi_page_flush().into_device();
    device.writes_left = None;
    let mut wal = WalManager::open_on(device).unwrap();
    assert_eq!(wal.scan().unwrap(), vec![(Lsn::new(1), begin(1))]);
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
        // Header slot 0, header slot 1 (blank) and tail slot 0.
        assert_eq!(
            std::fs::metadata(temp.path()).unwrap().len(),
            (TAIL_SLOTS[0] + 1) * PAGE_SIZE as u64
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
        // Keep tail slot 0 (the first flush) and part of tail slot 1.
        let cut = TAIL_SLOTS[1] as usize * PAGE_SIZE + 100;
        std::fs::write(temp.path(), &raw[..cut]).unwrap();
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
