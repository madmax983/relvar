//! The simulated disk against its spec (`verify/verus/sim_disk.rs`), and
//! the machine's fencing, fault injection and determinism.

use super::disk::{CrashPolicy, SimDisk};
use super::*;
use crate::provider::DeviceProvider;
use relvar_storage_core::device::BlockDevice;
use relvar_storage_core::page::{PAGE_SIZE, PageId};
use std::collections::BTreeMap;

fn page(byte: u8) -> [u8; PAGE_SIZE] {
    [byte; PAGE_SIZE]
}

fn read(disk: &SimDisk, page_id: PageId) -> [u8; PAGE_SIZE] {
    let mut buf = [0u8; PAGE_SIZE];
    disk.read(page_id, &mut buf);
    buf
}

fn read_durable(disk: &SimDisk, page_id: PageId) -> [u8; PAGE_SIZE] {
    let mut buf = [0u8; PAGE_SIZE];
    disk.read_durable(page_id, &mut buf);
    buf
}

const KEEP_ALL: CrashPolicy = CrashPolicy {
    keep_bp: 10_000,
    torn_bp: 0,
    sector_size: 512,
};
const LOSE_ALL: CrashPolicy = CrashPolicy {
    keep_bp: 0,
    torn_bp: 0,
    sector_size: 512,
};
const TEAR_ALL: CrashPolicy = CrashPolicy {
    keep_bp: 10_000,
    torn_bp: 10_000,
    sector_size: 512,
};

type Bytes = Box<[u8; PAGE_SIZE]>;

/// The spec's disk: pages as a map, `truncate` drops the keys at or past
/// the count (`sim_disk.rs`, `apply_op`).
#[derive(Clone, Default)]
struct SpecDisk {
    durable: BTreeMap<PageId, Bytes>,
    current: BTreeMap<PageId, Bytes>,
    /// Pages written or cut since the last flush.
    touched: Vec<PageId>,
}

impl SpecDisk {
    fn write(&mut self, page_id: PageId, bytes: &[u8; PAGE_SIZE]) {
        self.current.insert(page_id, Box::new(*bytes));
        self.touched.push(page_id);
    }

    fn truncate(&mut self, count: PageId) {
        let cut: Vec<PageId> = self.current.range(count..).map(|(k, _)| *k).collect();
        for k in cut {
            self.current.remove(&k);
        }
        // Every page at or past the count is touched, on disk or not.
        self.touched.extend(count..PAGES);
    }

    fn flush(&mut self) {
        self.durable.clone_from(&self.current);
        self.touched.clear();
    }

    fn get(map: &BTreeMap<PageId, Bytes>, page_id: PageId) -> [u8; PAGE_SIZE] {
        map.get(&page_id).map_or([0u8; PAGE_SIZE], |bytes| **bytes)
    }
}

/// Pages the random histories use (plus slack for reads past the end).
const PAGES: PageId = 10;

/// Where two pages first differ, if they do (keeps failure output short).
fn first_difference(a: &[u8; PAGE_SIZE], b: &[u8; PAGE_SIZE]) -> Option<usize> {
    a.iter().zip(b.iter()).position(|(x, y)| x != y)
}

/// Random histories: reads always show the spec's current view, a flush
/// makes it durable, and a crash changes only pages touched since the last
/// flush (`theorem_crash_touches_only_pending`).
#[test]
fn disk_refines_the_spec_on_random_histories() {
    for seed in 0..200u64 {
        let mut rng = SimRng::new(seed);
        let mut disk = SimDisk::default();
        let mut spec = SpecDisk::default();
        for step in 0..60 {
            match rng.below(10) {
                0..=4 => {
                    let page_id = rng.below(PAGES - 2);
                    let bytes = page((rng.below(255) + 1) as u8);
                    disk.write(page_id, &bytes);
                    spec.write(page_id, &bytes);
                }
                5 => {
                    let count = rng.below(PAGES - 2);
                    disk.truncate(count);
                    spec.truncate(count);
                }
                6 | 7 => {
                    disk.flush();
                    spec.flush();
                }
                _ => {
                    let policy = CrashPolicy {
                        keep_bp: rng.below(10_001) as u32,
                        torn_bp: rng.below(10_001) as u32,
                        sector_size: 512,
                    };
                    disk.crash(&mut rng, policy);
                    for page_id in 0..PAGES {
                        if !spec.touched.contains(&page_id) {
                            let durable = SpecDisk::get(&spec.durable, page_id);
                            assert_eq!(
                                first_difference(&read(&disk, page_id), &durable),
                                None,
                                "seed {seed} step {step}: crash changed untouched page {page_id}"
                            );
                        }
                    }
                    // Resynchronise the spec with what the crash left.
                    spec.current.clear();
                    for page_id in 0..disk.page_count() {
                        spec.current.insert(page_id, Box::new(read(&disk, page_id)));
                    }
                    spec.flush();
                }
            }
            for page_id in 0..PAGES {
                let expected = SpecDisk::get(&spec.current, page_id);
                assert_eq!(
                    first_difference(&read(&disk, page_id), &expected),
                    None,
                    "seed {seed} step {step}: read of page {page_id}"
                );
            }
        }
    }
}

#[test]
fn writes_are_visible_before_they_are_durable() {
    let mut disk = SimDisk::default();
    disk.write(0, &page(7));
    assert_eq!(read(&disk, 0), page(7));
    assert_eq!(read_durable(&disk, 0), page(0));
    disk.flush();
    assert_eq!(read_durable(&disk, 0), page(7));
}

#[test]
fn crash_after_flush_loses_nothing() {
    let mut rng = SimRng::new(1);
    let mut disk = SimDisk::default();
    disk.write(0, &page(1));
    disk.write(3, &page(2));
    disk.flush();
    disk.crash(&mut rng, LOSE_ALL);
    assert_eq!(read(&disk, 0), page(1));
    assert_eq!(read(&disk, 3), page(2));
    assert_eq!(disk.page_count(), 4);
}

#[test]
fn crash_losing_everything_restores_the_medium() {
    let mut rng = SimRng::new(2);
    let mut disk = SimDisk::default();
    disk.write(0, &page(1));
    disk.flush();
    disk.write(0, &page(2));
    disk.write(5, &page(3));
    let outcome = disk.crash(&mut rng, LOSE_ALL);
    assert_eq!(outcome.lost, 2);
    assert_eq!(read(&disk, 0), page(1));
    assert_eq!(disk.page_count(), 1);
}

#[test]
fn crash_keeping_everything_equals_a_flush() {
    let mut rng = SimRng::new(3);
    let mut disk = SimDisk::default();
    disk.write(0, &page(1));
    disk.write(1, &page(2));
    disk.truncate(1);
    let outcome = disk.crash(&mut rng, KEEP_ALL);
    assert_eq!(outcome.kept, 3);
    assert_eq!(read(&disk, 0), page(1));
    assert_eq!(disk.page_count(), 1);
}

#[test]
fn a_torn_write_mixes_old_and_new_sectors() {
    // Some seed tears a page into a real mix; every sector is old or new.
    let mut saw_mix = false;
    for seed in 0..20 {
        let mut rng = SimRng::new(seed);
        let mut disk = SimDisk::default();
        disk.write(0, &page(0xAA));
        disk.flush();
        disk.write(0, &page(0xBB));
        let outcome = disk.crash(&mut rng, TEAR_ALL);
        assert_eq!(outcome.torn, 1);
        let bytes = read(&disk, 0);
        for sector in bytes.chunks(512) {
            assert!(
                sector.iter().all(|b| *b == 0xAA) || sector.iter().all(|b| *b == 0xBB),
                "a sector is all old or all new"
            );
        }
        saw_mix |= bytes.contains(&0xAA) && bytes.contains(&0xBB);
    }
    assert!(saw_mix);
}

#[test]
fn dropping_flush_failure_loses_data_a_retry_cannot_recover() {
    let mut rng = SimRng::new(4);
    let mut lost_some = false;
    for _ in 0..20 {
        let mut disk = SimDisk::default();
        for page_id in 0..8 {
            disk.write(page_id, &page(9));
        }
        disk.fail_flush_dropping(&mut rng);
        assert_eq!(disk.pending_len(), 0, "nothing is left to retry");
        // Reads still show every write…
        assert_eq!(read(&disk, 7), page(9));
        disk.flush();
        disk.crash(&mut rng, LOSE_ALL);
        // …but after the crash only what reached the medium is left.
        lost_some |= (0..8).any(|page_id| read(&disk, page_id) != page(9));
    }
    assert!(lost_some);
}

fn open(world: &SimWorld, name: &str) -> SimDevice {
    world.provider().open_device(name).unwrap()
}

#[test]
fn devices_round_trip_and_persist_across_a_crash_once_flushed() {
    let world = SimWorld::new(5, FaultConfig::crashes_only());
    let mut device = open(&world, "d");
    device.write_page(2, &page(4)).unwrap();
    device.flush().unwrap();
    assert_eq!(device.page_count(), 3);
    world.crash();
    let mut device = open(&world, "d");
    let mut buf = [0u8; PAGE_SIZE];
    device.read_page(2, &mut buf).unwrap();
    assert_eq!(buf, page(4));
}

#[test]
fn a_crash_fences_off_old_handles() {
    let world = SimWorld::new(6, FaultConfig::crashes_only());
    let mut provider = world.provider();
    let mut device = provider.open_device("d").unwrap();
    world.crash();
    assert_eq!(
        device.write_page(0, &page(1)),
        Err(SimIoError::Crashed),
        "a dead engine must not write"
    );
    assert_eq!(device.flush(), Err(SimIoError::Crashed));
    assert_eq!(device.page_count(), 0);
    assert!(provider.open_device("d").is_err());
    assert!(provider.create_device("e").is_err());
    assert!(provider.remove_device("d").is_err());
}

#[test]
fn create_replaces_and_remove_deletes() {
    let world = SimWorld::new(7, FaultConfig::crashes_only());
    let mut provider = world.provider();
    let mut old = provider.open_device("d").unwrap();
    old.write_page(0, &page(1)).unwrap();
    let mut new = provider.create_device("d").unwrap();
    assert_eq!(new.page_count(), 0);
    assert_eq!(old.write_page(0, &page(1)), Err(SimIoError::Removed));
    assert!(provider.device_exists("d"));
    assert_eq!(world.device_names(), vec!["d".to_string()]);
    provider.remove_device("d").unwrap();
    assert!(!provider.device_exists("d"));
    assert_eq!(new.flush(), Err(SimIoError::Removed));
    provider.remove_device("d").unwrap();
}

fn always(op: IoOp) -> FaultConfig {
    let mut config = FaultConfig::crashes_only();
    match op {
        IoOp::Read => config.read_error_bp = 10_000,
        IoOp::Write | IoOp::Truncate => config.write_error_bp = 10_000,
        IoOp::Flush => config.flush_error_bp = 10_000,
        IoOp::Open => config.open_error_bp = 10_000,
    }
    config
}

#[test]
fn every_kind_of_error_can_be_injected() {
    let mut buf = [0u8; PAGE_SIZE];
    let world = SimWorld::new(8, always(IoOp::Read));
    assert!(matches!(
        open(&world, "d").read_page(0, &mut buf),
        Err(SimIoError::Injected { op: IoOp::Read, .. })
    ));
    let world = SimWorld::new(8, always(IoOp::Write));
    let mut device = open(&world, "d");
    assert!(device.write_page(0, &page(1)).is_err());
    assert!(device.truncate(0).is_err());
    assert_eq!(device.page_count(), 0, "a failed write writes nothing");
    let world = SimWorld::new(8, always(IoOp::Flush));
    assert!(open(&world, "d").flush().is_err());
    assert_eq!(world.stats().injected_flush, 1);
    let world = SimWorld::new(8, always(IoOp::Open));
    assert!(world.provider().open_device("d").is_err());
    assert_eq!(world.injected(), 1);
    // Turned off, the same plan injects nothing.
    world.set_faults_enabled(false);
    assert!(world.provider().open_device("d").is_ok());
    world.set_config(FaultConfig::crashes_only());
    assert_eq!(world.config(), FaultConfig::crashes_only());
}

#[test]
fn a_kept_dirty_flush_failure_is_retried() {
    let world = SimWorld::new(9, always(IoOp::Flush));
    let mut device = open(&world, "d");
    device.write_page(0, &page(3)).unwrap();
    assert!(device.flush().is_err());
    assert_eq!(world.pending_ops("d"), 1);
    world.set_faults_enabled(false);
    device.flush().unwrap();
    assert_eq!(world.pending_ops("d"), 0);
}

#[test]
fn a_dropped_dirty_flush_failure_leaves_nothing_to_retry() {
    let mut config = always(IoOp::Flush);
    config.flush_failure = FlushFailure::DropDirty;
    let world = SimWorld::new(10, config);
    let mut device = open(&world, "d");
    device.write_page(0, &page(3)).unwrap();
    assert!(device.flush().is_err());
    assert_eq!(world.pending_ops("d"), 0);
    assert_eq!(world.pending_ops("missing"), 0);
}

#[test]
fn tear_scope_picks_the_devices_that_tear() {
    for (scope, wal, heap) in [
        (TearScope::Never, false, false),
        (TearScope::LogAndCatalog, true, false),
        (TearScope::Every, true, true),
    ] {
        let mut config = FaultConfig::crashes_only();
        config.crash_keep_bp = 10_000;
        config.torn_write_bp = 10_000;
        config.tear_scope = scope;
        let world = SimWorld::new(11, config);
        open(&world, "wal.log").write_page(0, &page(1)).unwrap();
        let outcome_wal = world.crash();
        open(&world, "R.heap").write_page(0, &page(1)).unwrap();
        let outcome_heap = world.crash();
        assert_eq!(outcome_wal.torn == 1, wal, "{scope:?} wal");
        assert_eq!(outcome_heap.torn == 1, heap, "{scope:?} heap");
    }
}

fn run(seed: u64) -> (u64, SimStats) {
    let mut config = FaultConfig::crashes_only();
    config.write_error_bp = 2_000;
    config.flush_error_bp = 2_000;
    config.torn_write_bp = 5_000;
    config.tear_scope = TearScope::Every;
    let world = SimWorld::new(seed, config);
    for round in 0..10u8 {
        let mut device = open(&world, "d");
        for page_id in 0..5 {
            let _ = device.write_page(page_id, &page(round));
        }
        let _ = device.flush();
        world.crash();
    }
    (world.trace_hash(), world.stats())
}

#[test]
fn a_seed_replays_exactly() {
    assert_eq!(run(12), run(12));
    assert_ne!(run(12).0, run(13).0);
    let stats = run(12).1;
    assert_eq!(stats.crashes, 10);
    assert!(stats.injected > 0);
    assert!(stats.writes > 0 && stats.flushes > 0);
}

#[test]
fn rng_is_seeded_and_bounded() {
    let mut a = SimRng::new(1);
    let mut b = SimRng::new(1);
    assert_eq!(a.next_u64(), b.next_u64());
    assert_eq!(a.below(0), 0);
    assert!(a.below(3) < 3);
    assert!(a.chance_bp(10_000));
    assert!(!a.chance_bp(0));
    let mut fork = a.fork();
    assert_ne!(fork.next_u64(), a.next_u64());
}

#[test]
fn errors_say_what_failed() {
    let injected = SimIoError::Injected {
        op: IoOp::Flush,
        device: "wal.log".to_string(),
    };
    assert!(injected.to_string().contains("Flush"));
    assert!(injected.to_string().contains("wal.log"));
    assert!(SimIoError::Crashed.to_string().contains("crash"));
    assert!(SimIoError::Removed.to_string().contains("removed"));
}
