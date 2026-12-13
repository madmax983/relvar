//! Automatic checkpointing by WAL size (ADR 0004): once the log reaches
//! the threshold, the first transaction end that leaves nothing live
//! checkpoints, and the log goes back to one record.

use super::common::*;
use crate::persistent_engine::*;
use crate::provider::{DeviceProvider, MemProvider};
use alloc::sync::Arc;
use core::num::NonZeroU64;
use core::sync::atomic::{AtomicBool, Ordering};
use relvar_core::tuple;
use relvar_core::values::ScalarValue;
use relvar_storage_core::device::BlockDevice;
use relvar_storage_core::page::PAGE_SIZE;

/// A small threshold: a few dozen autocommit inserts pass it.
const THRESHOLD: u64 = 2048;

fn at(bytes: u64) -> AutoCheckpoint {
    AutoCheckpoint::AtWalBytes(NonZeroU64::new(bytes).unwrap())
}

fn engine_on(provider: MemProvider, policy: AutoCheckpoint) -> PersistentEngine<MemProvider> {
    let mut engine = PersistentEngine::open_on(provider).unwrap();
    engine.set_auto_checkpoint(policy);
    if !engine.relation_exists("TEST") {
        engine.create_relation("TEST", test_rel_type()).unwrap();
    }
    engine
}

fn insert<P: DeviceProvider>(engine: &mut PersistentEngine<P>, id: i64) {
    engine
        .insert_tuple("TEST", tuple! { id: id, name: format!("n{id:03}") })
        .unwrap();
}

fn ids<P: DeviceProvider>(engine: &PersistentEngine<P>) -> Vec<i64> {
    let mut ids: Vec<i64> = engine
        .load_relation("TEST")
        .unwrap()
        .tuples()
        .map(|t| match t.get("id") {
            Some(ScalarValue::Int(id)) => *id,
            other => panic!("unexpected id {other:?}"),
        })
        .collect();
    ids.sort_unstable();
    ids
}

#[test]
fn the_default_policy_checkpoints_at_sixteen_mebibytes() {
    let engine = PersistentEngine::open_on(MemProvider::new()).unwrap();

    assert_eq!(
        engine.auto_checkpoint(),
        AutoCheckpoint::AtWalBytes(DEFAULT_AUTO_CHECKPOINT_WAL_BYTES)
    );
}

#[test]
fn set_auto_checkpoint_replaces_the_policy() {
    let mut engine = PersistentEngine::open_on(MemProvider::new()).unwrap();

    engine.set_auto_checkpoint(AutoCheckpoint::Disabled);

    assert_eq!(engine.auto_checkpoint(), AutoCheckpoint::Disabled);
}

/// The bound the Verus model proves: after every quiescent transaction
/// end the log is below the threshold.
#[test]
fn commits_keep_the_log_below_the_threshold() {
    let mut engine = engine_on(MemProvider::new(), at(THRESHOLD));
    let mut peak = 0;

    for id in 0..200 {
        insert(&mut engine, id);
        peak = peak.max(engine.wal_bytes());
        assert!(
            engine.wal_bytes() < THRESHOLD,
            "after insert {id}: {} bytes",
            engine.wal_bytes()
        );
    }

    assert!(peak > THRESHOLD / 2, "the log never grew: peak {peak}");
}

#[test]
fn disabled_lets_the_log_grow() {
    let mut engine = engine_on(MemProvider::new(), AutoCheckpoint::Disabled);

    for id in 0..200 {
        insert(&mut engine, id);
    }

    assert!(engine.wal_bytes() > 4 * THRESHOLD, "{}", engine.wal_bytes());
}

#[test]
fn manual_checkpoint_still_truncates_when_disabled() {
    let mut engine = engine_on(MemProvider::new(), AutoCheckpoint::Disabled);
    for id in 0..200 {
        insert(&mut engine, id);
    }
    let before = engine.wal_bytes();

    engine.checkpoint().unwrap();

    assert!(
        engine.wal_bytes() < before / 20,
        "{before} -> {}",
        engine.wal_bytes()
    );
}

#[test]
fn below_the_threshold_nothing_is_truncated() {
    let mut engine = engine_on(MemProvider::new(), at(1 << 30));
    let mut last = engine.wal_bytes();

    for id in 0..50 {
        insert(&mut engine, id);
        assert!(engine.wal_bytes() > last, "the log shrank at insert {id}");
        last = engine.wal_bytes();
    }
}

/// A live transaction still needs its records, so the log is kept until
/// it ends; its own end then checkpoints.
#[test]
fn a_live_transaction_defers_the_checkpoint_until_it_ends() {
    let mut engine = engine_on(MemProvider::new(), at(THRESHOLD));
    let long = engine.begin_transaction().unwrap();
    insert(&mut engine, 1000);
    engine.suspend_transaction().unwrap();

    for id in 0..100 {
        insert(&mut engine, id);
    }
    assert!(engine.wal_bytes() > 2 * THRESHOLD, "{}", engine.wal_bytes());

    engine.resume_transaction(&long).unwrap();
    engine.commit_transaction(long).unwrap();

    assert!(engine.wal_bytes() < THRESHOLD, "{}", engine.wal_bytes());
    let mut expected: Vec<i64> = (0..100).collect();
    expected.push(1000);
    assert_eq!(ids(&engine), expected);
}

#[test]
fn a_rollback_that_leaves_nothing_live_checkpoints() {
    let mut engine = engine_on(MemProvider::new(), AutoCheckpoint::Disabled);
    for id in 0..100 {
        insert(&mut engine, id);
    }
    assert!(engine.wal_bytes() > THRESHOLD, "{}", engine.wal_bytes());
    engine.set_auto_checkpoint(at(THRESHOLD));
    let txn = engine.begin_transaction().unwrap();
    insert(&mut engine, 100);

    engine.rollback_transaction(txn).unwrap();

    assert!(engine.wal_bytes() < THRESHOLD, "{}", engine.wal_bytes());
    assert_eq!(ids(&engine), (0..100).collect::<Vec<_>>());
}

#[test]
fn committed_work_survives_automatic_checkpoints_and_reopen() {
    let provider = MemProvider::new();
    let mut engine = engine_on(provider.clone(), at(THRESHOLD));
    for id in 0..150 {
        insert(&mut engine, id);
    }
    // A rolled-back transaction after the last checkpoint: its id must
    // not be counted as committed after the reopen.
    let txn = engine.begin_transaction().unwrap();
    insert(&mut engine, 999);
    engine.rollback_transaction(txn).unwrap();
    drop(engine);

    let mut engine = engine_on(provider.clone(), at(THRESHOLD));
    assert_eq!(ids(&engine), (0..150).collect::<Vec<_>>());

    // Transaction ids keep going up across automatic truncations.
    for id in 150..200 {
        insert(&mut engine, id);
    }
    let txn = engine.begin_transaction().unwrap();
    insert(&mut engine, 998);
    engine.rollback_transaction(txn).unwrap();
    drop(engine);

    let engine = engine_on(provider, at(THRESHOLD));
    assert_eq!(ids(&engine), (0..200).collect::<Vec<_>>());
}

/// A [`MemProvider`] that can refuse to open heaps the session has not
/// opened yet, which makes a quiescent checkpoint (it collects every
/// relation) fail while commits keep working.
#[derive(Clone)]
struct RefusingProvider {
    inner: MemProvider,
    refuse_heaps: Arc<AtomicBool>,
}

impl DeviceProvider for RefusingProvider {
    type Device = <MemProvider as DeviceProvider>::Device;

    fn open_device(&mut self, name: &str) -> Result<Self::Device, StorageError> {
        if name.ends_with(".heap") && self.refuse_heaps.load(Ordering::SeqCst) {
            return Err(StorageError::Other(format!("refused to open {name}")));
        }
        self.inner.open_device(name)
    }

    fn create_device(&mut self, name: &str) -> Result<Self::Device, StorageError> {
        self.inner.create_device(name)
    }

    fn device_exists(&self, name: &str) -> bool {
        self.inner.device_exists(name)
    }

    fn remove_device(&mut self, name: &str) -> Result<(), StorageError> {
        self.inner.remove_device(name)
    }
}

/// The commit is durable before the checkpoint runs, so a failed
/// automatic checkpoint does not fail the commit. Its error is kept for
/// the caller, and the next quiescent end tries again.
#[test]
fn a_failed_automatic_checkpoint_keeps_the_commit_and_reports_later() {
    let inner = MemProvider::new();
    {
        let mut engine = engine_on(inner.clone(), AutoCheckpoint::Disabled);
        engine.create_relation("OTHER", test_rel_type()).unwrap();
    }
    let refuse_heaps = Arc::new(AtomicBool::new(false));
    let provider = RefusingProvider {
        inner,
        refuse_heaps: Arc::clone(&refuse_heaps),
    };
    let mut engine = PersistentEngine::open_on(provider).unwrap();
    engine.set_auto_checkpoint(at(THRESHOLD));
    insert(&mut engine, 0); // opens TEST's heap; OTHER stays unopened
    refuse_heaps.store(true, Ordering::SeqCst);

    for id in 1..100 {
        insert(&mut engine, id);
    }

    assert!(engine.wal_bytes() > THRESHOLD, "{}", engine.wal_bytes());
    let error = engine.take_auto_checkpoint_error().expect("an error");
    assert!(error.to_string().contains("OTHER"), "{error}");
    assert!(engine.take_auto_checkpoint_error().is_none());
    assert_eq!(ids(&engine), (0..100).collect::<Vec<_>>());

    // Once the device is back, the next commit checkpoints.
    refuse_heaps.store(false, Ordering::SeqCst);
    insert(&mut engine, 100);
    assert!(engine.wal_bytes() < THRESHOLD, "{}", engine.wal_bytes());
    assert!(engine.take_auto_checkpoint_error().is_none());
}

/// A [`MemProvider`] whose WAL device can refuse writes to its header
/// slots (pages 0 and 1), which fails a checkpoint at its commit point.
#[derive(Clone)]
struct HeaderFailingProvider {
    inner: MemProvider,
    fail_headers: Arc<AtomicBool>,
}

struct HeaderFailingDevice {
    inner: <MemProvider as DeviceProvider>::Device,
    fail_headers: Option<Arc<AtomicBool>>,
}

impl BlockDevice for HeaderFailingDevice {
    type Error = &'static str;

    fn read_page(&mut self, page_id: u64, buf: &mut [u8; PAGE_SIZE]) -> Result<(), Self::Error> {
        self.inner.read_page(page_id, buf).map_err(|e| match e {})
    }

    fn write_page(&mut self, page_id: u64, buf: &[u8; PAGE_SIZE]) -> Result<(), Self::Error> {
        if page_id < 2
            && self
                .fail_headers
                .as_ref()
                .is_some_and(|fail| fail.load(Ordering::SeqCst))
        {
            return Err("refused WAL header write");
        }
        self.inner.write_page(page_id, buf).map_err(|e| match e {})
    }

    fn flush(&mut self) -> Result<(), Self::Error> {
        self.inner.flush().map_err(|e| match e {})
    }

    fn page_count(&self) -> u64 {
        self.inner.page_count()
    }

    fn truncate(&mut self, page_count: u64) -> Result<(), Self::Error> {
        self.inner.truncate(page_count).map_err(|e| match e {})
    }
}

impl DeviceProvider for HeaderFailingProvider {
    type Device = HeaderFailingDevice;

    fn open_device(&mut self, name: &str) -> Result<Self::Device, StorageError> {
        Ok(HeaderFailingDevice {
            inner: self.inner.open_device(name)?,
            fail_headers: (name == crate::provider::WAL_DEVICE)
                .then(|| Arc::clone(&self.fail_headers)),
        })
    }

    fn create_device(&mut self, name: &str) -> Result<Self::Device, StorageError> {
        Ok(HeaderFailingDevice {
            inner: self.inner.create_device(name)?,
            fail_headers: None,
        })
    }

    fn device_exists(&self, name: &str) -> bool {
        self.inner.device_exists(name)
    }

    fn remove_device(&mut self, name: &str) -> Result<(), StorageError> {
        self.inner.remove_device(name)
    }
}

/// An automatic checkpoint that fails at the log switch leaves the engine
/// refusing everything; `needs_reopen` says so, and a reopen keeps every
/// commit.
#[test]
fn a_checkpoint_failing_at_the_log_switch_needs_a_reopen() {
    let inner = MemProvider::new();
    engine_on(inner.clone(), AutoCheckpoint::Disabled);
    let fail_headers = Arc::new(AtomicBool::new(false));
    let provider = HeaderFailingProvider {
        inner: inner.clone(),
        fail_headers: Arc::clone(&fail_headers),
    };
    let mut engine = PersistentEngine::open_on(provider.clone()).unwrap();
    engine.set_auto_checkpoint(at(THRESHOLD));
    assert!(!engine.needs_reopen());
    fail_headers.store(true, Ordering::SeqCst);

    let mut committed = 0;
    while engine.take_auto_checkpoint_error().is_none() {
        insert(&mut engine, committed);
        committed += 1;
        assert!(committed < 1000, "the automatic checkpoint never ran");
    }

    assert!(engine.needs_reopen());
    assert!(
        engine
            .insert_tuple("TEST", tuple! { id: 5000i64, name: "x" })
            .is_err()
    );
    drop(engine);
    fail_headers.store(false, Ordering::SeqCst);
    let engine = PersistentEngine::open_on(provider).unwrap();
    assert!(!engine.needs_reopen());
    assert_eq!(ids(&engine), (0..committed).collect::<Vec<_>>());
}
