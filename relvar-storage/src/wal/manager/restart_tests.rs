//! `WalManager::restart`: truncating the log at a checkpoint (ADR 0003).
//!
//! The crash cases mirror the Verus model in `verify/verus/wal.rs`: a crash
//! before the header write recovers the old log intact, and a crash at or
//! after it recovers the new one.

use super::*;
use crate::wal::TransactionId;
use proptest::prelude::*;
use relvar_storage_core::device::MemBlockDevice;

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

fn insert(id: u64, bytes: usize) -> WalRecord {
    WalRecord::Insert {
        txn_id: TransactionId::new(id),
        relation_name: "R".to_string(),
        tuple_data: vec![7u8; bytes],
    }
}

fn base(below: u64) -> WalRecord {
    WalRecord::Checkpoint {
        min_active_lsn: Lsn::new(0),
        dirty_pages: Default::default(),
        committed_below: TransactionId::new(below),
    }
}

/// A log whose records fill several home pages and a tail.
fn long_log() -> WalManager<MemBlockDevice> {
    let mut wal = WalManager::create_on(MemBlockDevice::new()).unwrap();
    for id in 1..=6 {
        wal.log(begin(id)).unwrap();
        wal.log(insert(id, PAGE_SIZE)).unwrap();
        wal.log(commit(id)).unwrap();
        wal.flush().unwrap();
    }
    assert!(wal.device.page_count() > FIRST_HOME_PAGE + 4);
    wal
}

fn reopen<D: BlockDevice>(wal: WalManager<D>) -> WalManager<D> {
    WalManager::open_on(wal.into_device()).unwrap()
}

#[test]
fn restart_leaves_only_the_base_record() {
    let mut wal = long_log();
    let next = wal.current_lsn();

    let lsn = wal.restart(base(7)).unwrap();

    assert_eq!(lsn, next, "the base record takes the next LSN");
    assert_eq!(wal.scan().unwrap(), vec![(next, base(7))]);
    assert_eq!(
        wal.device.page_count(),
        FIRST_HOME_PAGE,
        "the old home pages are reclaimed"
    );
    assert!(wal.log_bytes() < DATA_PAGE_CAPACITY as u64);
}

#[test]
fn restart_survives_reopen_and_lsns_continue() {
    let mut wal = long_log();
    let base_lsn = wal.restart(base(7)).unwrap();
    let after = wal.log(begin(7)).unwrap();
    wal.flush().unwrap();

    let mut wal = reopen(wal);

    assert!(after > base_lsn);
    assert_eq!(
        wal.scan().unwrap(),
        vec![(base_lsn, base(7)), (after, begin(7))]
    );
    assert_eq!(wal.current_lsn(), after.next());
}

#[test]
fn restart_drops_buffered_records() {
    let mut wal = long_log();
    wal.log(begin(99)).unwrap();
    assert!(!wal.is_buffer_empty());

    let lsn = wal.restart(base(7)).unwrap();

    assert!(wal.is_buffer_empty());
    assert_eq!(reopen(wal).scan().unwrap(), vec![(lsn, base(7))]);
}

#[test]
fn restart_of_an_empty_log() {
    let mut wal = WalManager::create_on(MemBlockDevice::new()).unwrap();
    let lsn = wal.restart(base(1)).unwrap();
    assert_eq!(reopen(wal).scan().unwrap(), vec![(lsn, base(1))]);
}

#[test]
fn restarts_repeat_and_alternate_header_slots() {
    let mut wal = long_log();
    let mut slots = Vec::new();
    for round in 0..5u64 {
        let lsn = wal.restart(base(round)).unwrap();
        slots.push(wal.header_slot);
        // Grow the new log past a home page before the next restart.
        wal.log(insert(round, 2 * PAGE_SIZE)).unwrap();
        wal.flush().unwrap();
        wal = reopen(wal);
        let records = wal.scan().unwrap();
        assert_eq!(records.first(), Some(&(lsn, base(round))));
        assert_eq!(records.len(), 2);
    }
    assert_eq!(slots, vec![1, 0, 1, 0, 1]);
}

#[test]
fn restart_record_that_does_not_fit_in_a_page_changes_nothing() {
    let mut wal = long_log();
    let before = wal.scan().unwrap();
    let mut dirty_pages = hashbrown::HashMap::new();
    dirty_pages.insert("R".to_string(), vec![0u64; PAGE_SIZE]);
    let huge = WalRecord::Checkpoint {
        min_active_lsn: Lsn::new(0),
        dirty_pages,
        committed_below: TransactionId::new(1),
    };

    assert!(matches!(
        wal.restart(huge),
        Err(WalError::RestartRecordTooLarge(_))
    ));
    assert_eq!(reopen(wal).scan().unwrap(), before);
}

#[test]
fn a_damaged_old_header_does_not_matter_after_a_restart() {
    let mut wal = long_log();
    let lsn = wal.restart(base(3)).unwrap();
    let old = HEADER_SLOTS[1 - wal.header_slot];
    let mut device = wal.into_device();
    device.write_page(old, &[0xA5; PAGE_SIZE]).unwrap();

    let mut wal = WalManager::open_on(device).unwrap();

    assert_eq!(wal.scan().unwrap(), vec![(lsn, base(3))]);
}

#[test]
fn open_ignores_a_lower_epoch_header() {
    // A restart wrote epoch 2 to slot 1; slot 0 still holds epoch 1.
    let mut wal = WalManager::create_on(MemBlockDevice::new()).unwrap();
    wal.log(begin(1)).unwrap();
    wal.flush().unwrap();
    let lsn = wal.restart(base(2)).unwrap();
    let mut device = wal.into_device();
    let mut page = [0u8; PAGE_SIZE];
    device.read_page(HEADER_SLOTS[0], &mut page).unwrap();
    assert_eq!(decode_header(&page), Ok(1));

    let mut wal = WalManager::open_on(device).unwrap();

    assert_eq!(wal.header_slot, 1);
    assert_eq!(wal.scan().unwrap(), vec![(lsn, base(2))]);
}

// ---------------------------------------------------------------------------
// Crashes and device failures during a restart.
// ---------------------------------------------------------------------------

/// A memory device that crashes after a budget of page writes: the write
/// that exhausts the budget is dropped or torn (its first `tear_at` bytes
/// land), and
/// every later write and sync fails. Uses the trait's default `truncate`,
/// which zeroes pages one write at a time, so a crash can also hit the
/// middle of reclaiming.
struct CrashDevice {
    inner: MemBlockDevice,
    writes_left: Option<usize>,
    torn: bool,
    tear_at: usize,
    crashed: bool,
}

#[derive(Debug)]
struct Crashed;

impl CrashDevice {
    fn new(inner: MemBlockDevice) -> Self {
        Self {
            inner,
            writes_left: None,
            torn: false,
            tear_at: PAGE_SIZE / 2,
            crashed: false,
        }
    }
}

impl BlockDevice for CrashDevice {
    type Error = Crashed;
    fn read_page(&mut self, page_id: PageId, buf: &mut [u8; PAGE_SIZE]) -> Result<(), Crashed> {
        self.inner.read_page(page_id, buf).map_err(|e| match e {})
    }
    fn write_page(&mut self, page_id: PageId, buf: &[u8; PAGE_SIZE]) -> Result<(), Crashed> {
        if self.crashed {
            return Err(Crashed);
        }
        match &mut self.writes_left {
            Some(0) => {
                self.crashed = true;
                if self.torn {
                    let mut page = [0u8; PAGE_SIZE];
                    self.inner
                        .read_page(page_id, &mut page)
                        .map_err(|e| match e {})?;
                    let cut = self.tear_at.min(PAGE_SIZE);
                    page[..cut].copy_from_slice(&buf[..cut]);
                    self.inner
                        .write_page(page_id, &page)
                        .map_err(|e| match e {})?;
                }
                return Err(Crashed);
            }
            Some(n) => *n -= 1,
            None => {}
        }
        self.inner.write_page(page_id, buf).map_err(|e| match e {})
    }
    fn flush(&mut self) -> Result<(), Crashed> {
        if self.crashed {
            return Err(Crashed);
        }
        Ok(())
    }
    fn page_count(&self) -> PageId {
        self.inner.page_count()
    }
}

/// Builds a log of `flushes` on a crash device, each flush a Begin, an
/// Insert of the given size and a Commit.
fn log_on_crash_device(sizes: &[usize]) -> WalManager<CrashDevice> {
    let mut wal = WalManager::create_on(CrashDevice::new(MemBlockDevice::new())).unwrap();
    for (id, &size) in (1u64..).zip(sizes) {
        wal.log(begin(id)).unwrap();
        wal.log(insert(id, size)).unwrap();
        wal.log(commit(id)).unwrap();
        wal.flush().unwrap();
    }
    wal
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(256))]

    /// A crash at any write of a restart, torn or not, recovers the old log
    /// whole (crash before the header write lands) or exactly the new one
    /// (after it). Write 0 is the new log's page, write 1 the header; a
    /// torn header write is one or the other, depending on whether the
    /// header's bytes landed whole.
    #[test]
    fn crash_during_restart_recovers_old_or_new_log(
        sizes in proptest::collection::vec(0usize..3 * PAGE_SIZE, 0..5),
        budget in 0usize..12,
        torn in any::<bool>(),
        tear_at in prop_oneof![1usize..24, 24usize..PAGE_SIZE],
    ) {
        let mut wal = log_on_crash_device(&sizes);
        let old = wal.scan().unwrap();
        let base_lsn = wal.current_lsn();
        wal.device.writes_left = Some(budget);
        wal.device.torn = torn;
        wal.device.tear_at = tear_at;

        let result = wal.restart(base(9));

        let crashed = wal.device.crashed;
        prop_assert_eq!(result.is_ok(), !crashed);
        if budget == 1 && crashed {
            // The header write was the one that failed.
            prop_assert!(matches!(wal.log(begin(1)), Err(WalError::Indeterminate)));
        }
        let mut device = wal.into_device();
        device.writes_left = None;
        device.crashed = false;
        let mut reopened = WalManager::open_on(device).unwrap();
        let recovered = reopened.scan().unwrap();
        let new = vec![(base_lsn, base(9))];
        if budget >= 2 {
            prop_assert_eq!(recovered, new);
        } else if budget == 1 && torn {
            prop_assert!(recovered == old || recovered == new);
        } else {
            prop_assert_eq!(recovered, old);
        }

        // The device stays usable: another restart and reopen work.
        let next = reopened.restart(base(10)).unwrap();
        let mut again = WalManager::open_on(reopened.into_device()).unwrap();
        prop_assert_eq!(again.scan().unwrap(), vec![(next, base(10))]);
    }
}

#[test]
fn failed_page_write_before_the_header_keeps_the_log_usable() {
    let mut wal = log_on_crash_device(&[100, PAGE_SIZE]);
    let old = wal.scan().unwrap();
    wal.device.writes_left = Some(0);
    assert!(wal.restart(base(5)).is_err());

    // The device recovers (a transient error): the old log carries on.
    wal.device.writes_left = None;
    wal.device.crashed = false;
    let lsn = wal.log(begin(3)).unwrap();
    wal.flush().unwrap();

    let mut wal = WalManager::open_on(wal.into_device()).unwrap();
    let mut expected = old;
    expected.push((lsn, begin(3)));
    assert_eq!(wal.scan().unwrap(), expected);
}

#[test]
fn failed_header_write_makes_the_manager_indeterminate() {
    let mut wal = log_on_crash_device(&[100]);
    wal.device.writes_left = Some(1);
    assert!(wal.restart(base(5)).is_err());

    assert!(matches!(wal.log(begin(3)), Err(WalError::Indeterminate)));
    assert!(matches!(wal.flush(), Err(WalError::Indeterminate)));
    assert!(matches!(wal.scan(), Err(WalError::Indeterminate)));
    assert!(matches!(wal.restart(base(6)), Err(WalError::Indeterminate)));
}

#[test]
fn file_restart_shrinks_the_file() {
    let temp = tempfile::NamedTempFile::new().unwrap();
    let mut wal = WalManager::create(temp.path()).unwrap();
    for id in 1..=4 {
        wal.log(insert(id, 2 * PAGE_SIZE)).unwrap();
        wal.flush().unwrap();
    }
    let grown = std::fs::metadata(temp.path()).unwrap().len();

    let lsn = wal.restart(base(5)).unwrap();
    drop(wal);

    let len = std::fs::metadata(temp.path()).unwrap().len();
    assert!(len < grown);
    assert_eq!(len, FIRST_HOME_PAGE * PAGE_SIZE as u64);
    let mut wal = WalManager::open(temp.path()).unwrap();
    assert_eq!(wal.scan().unwrap(), vec![(lsn, base(5))]);
}
