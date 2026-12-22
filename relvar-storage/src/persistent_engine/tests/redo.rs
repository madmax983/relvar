//! Commits that make only the log durable, and the redo that makes up for it
//! at recovery (ADR 0011). DST (`tests/dst.rs`) and the torture test cover
//! random histories; these pin each rule on its own.

use super::common::*;
use crate::persistent_engine::*;
use crate::provider::{DeviceProvider, MemProvider};
use alloc::sync::Arc;
use core::sync::atomic::{AtomicUsize, Ordering};
use relvar_core::tuple;
use relvar_storage_core::page::{PAGE_SIZE, PageId};

/// Counts the flushes of every device it hands out.
#[derive(Clone, Default)]
struct CountingProvider {
    inner: MemProvider,
    flushes: Arc<AtomicUsize>,
}

struct CountingDevice {
    inner: <MemProvider as DeviceProvider>::Device,
    flushes: Arc<AtomicUsize>,
}

impl BlockDevice for CountingDevice {
    type Error = <<MemProvider as DeviceProvider>::Device as BlockDevice>::Error;

    fn read_page(&mut self, id: PageId, buf: &mut [u8; PAGE_SIZE]) -> Result<(), Self::Error> {
        self.inner.read_page(id, buf)
    }

    fn write_page(&mut self, id: PageId, buf: &[u8; PAGE_SIZE]) -> Result<(), Self::Error> {
        self.inner.write_page(id, buf)
    }

    fn flush(&mut self) -> Result<(), Self::Error> {
        self.flushes.fetch_add(1, Ordering::Relaxed);
        self.inner.flush()
    }

    fn page_count(&self) -> PageId {
        self.inner.page_count()
    }

    fn truncate(&mut self, page_count: PageId) -> Result<(), Self::Error> {
        self.inner.truncate(page_count)
    }
}

impl DeviceProvider for CountingProvider {
    type Device = CountingDevice;

    fn open_device(&mut self, name: &str) -> Result<Self::Device, StorageError> {
        Ok(CountingDevice {
            inner: self.inner.open_device(name)?,
            flushes: self.flushes.clone(),
        })
    }

    fn create_device(&mut self, name: &str) -> Result<Self::Device, StorageError> {
        Ok(CountingDevice {
            inner: self.inner.create_device(name)?,
            flushes: self.flushes.clone(),
        })
    }

    fn device_exists(&self, name: &str) -> bool {
        self.inner.device_exists(name)
    }

    fn remove_device(&mut self, name: &str) -> Result<(), StorageError> {
        self.inner.remove_device(name)
    }
}

fn person(id: i64) -> Tuple {
    tuple! { id: id, name: format!("n{id}") }
}

fn people(ids: impl IntoIterator<Item = i64>) -> Relation {
    Relation::from_tuples(test_rel_type(), ids.into_iter().map(person)).unwrap()
}

fn engine_on(provider: &MemProvider) -> PersistentEngine<MemProvider> {
    PersistentEngine::open_on(provider.clone()).unwrap()
}

#[test]
fn a_commit_flushes_one_device_once() {
    let provider = CountingProvider::default();
    let mut engine = PersistentEngine::open_on(provider.clone()).unwrap();
    engine.create_relation("TEST", test_rel_type()).unwrap();
    let flushes = |run: &mut dyn FnMut()| {
        let before = provider.flushes.load(Ordering::Relaxed);
        run();
        provider.flushes.load(Ordering::Relaxed) - before
    };

    assert_eq!(
        flushes(&mut || engine.insert_tuple("TEST", person(1)).unwrap()),
        1
    );
    let batch = &mut || {
        let snapshot = engine.begin_transaction().unwrap();
        for id in 2..50 {
            engine.insert_tuple("TEST", person(id)).unwrap();
        }
        engine.commit_transaction(snapshot).unwrap();
    };
    assert_eq!(flushes(batch), 1);
    assert_eq!(
        flushes(&mut || engine.store_relation("TEST", &people(0..10)).unwrap()),
        1
    );
}

#[test]
fn a_transaction_that_changes_nothing_writes_nothing() {
    let provider = CountingProvider::default();
    let mut engine = PersistentEngine::open_on(provider.clone()).unwrap();
    engine.create_relation("TEST", test_rel_type()).unwrap();
    let before = provider.flushes.load(Ordering::Relaxed);
    for commit in [true, false] {
        let snapshot = engine.begin_transaction().unwrap();
        engine.load_relation("TEST").unwrap();
        if commit {
            engine.commit_transaction(snapshot).unwrap();
        } else {
            engine.rollback_transaction(snapshot).unwrap();
        }
    }
    assert!(engine.wal.is_buffer_empty());
    assert_eq!(provider.flushes.load(Ordering::Relaxed), before);
}

#[test]
fn committed_changes_survive_without_their_heap_pages() {
    let mut provider = MemProvider::new();
    let mut engine = engine_on(&provider);
    engine.create_relation("TEST", test_rel_type()).unwrap();
    engine.store_relation("TEST", &people(0..100)).unwrap();
    engine.store_relation("TEST", &people(50..120)).unwrap();
    drop(engine);
    assert_eq!(provider.open_device("TEST.heap").unwrap().page_count(), 0);

    // Twice: redo leaves the log as it was, so it must be repeatable.
    for _ in 0..2 {
        let engine = engine_on(&provider);
        assert_eq!(engine.load_relation("TEST").unwrap(), people(50..120));
    }
    // A checkpoint puts the redone changes on the heap.
    let mut engine = engine_on(&provider);
    engine.checkpoint().unwrap();
    assert_eq!(engine.wal.scan().unwrap().len(), 1);
    drop(engine);
    assert_eq!(
        engine_on(&provider).load_relation("TEST").unwrap(),
        people(50..120)
    );
}

#[test]
fn changes_of_a_dropped_relation_are_not_redone_into_its_successor() {
    let provider = MemProvider::new();
    let mut engine = engine_on(&provider);
    engine.create_relation("TEST", test_rel_type()).unwrap();
    engine.store_relation("TEST", &people(0..5)).unwrap();
    engine.drop_relation("TEST").unwrap();
    drop(engine);
    let mut engine = engine_on(&provider);
    assert!(!engine.relation_exists("TEST"));

    engine.create_relation("TEST", test_rel_type()).unwrap();
    engine.insert_tuple("TEST", person(9)).unwrap();
    drop(engine);
    assert_eq!(
        engine_on(&provider).load_relation("TEST").unwrap(),
        people([9])
    );
}

/// The transaction commits after one of its statements failed half-way:
/// recovery must not redo what the statement took back.
#[test]
fn a_failed_statement_is_not_redone() {
    let provider = MemProvider::new();
    let mut engine =
        PersistentEngine::open_on_with_pool_capacities(provider.clone(), 16, 6, 4).unwrap();
    engine.create_relation("TEST", test_rel_type()).unwrap();
    engine.store_relation("TEST", &people(0..4)).unwrap();

    // Six version records: one insert, then a statement that needs seven.
    let snapshot = engine.begin_transaction().unwrap();
    engine.insert_tuple("TEST", person(4)).unwrap();
    engine.store_relation("TEST", &people(2..10)).unwrap_err();
    assert_eq!(engine.load_relation("TEST").unwrap(), people(0..5));
    // Its records stay claimed until the transaction ends, so a plain insert
    // fails too, after logging its change.
    engine.insert_tuple("TEST", person(30)).unwrap_err();
    assert_eq!(engine.load_relation("TEST").unwrap(), people(0..5));
    engine.commit_transaction(snapshot).unwrap();
    drop(engine);

    assert_eq!(
        engine_on(&provider).load_relation("TEST").unwrap(),
        people(0..5)
    );
}

/// A begin logs nothing, so a snapshot can be taken at the log position the
/// commit of another transaction then uses.
#[test]
fn a_snapshot_taken_just_before_a_commit_does_not_see_it() {
    let provider = MemProvider::new();
    let mut engine = engine_on(&provider);
    engine.create_relation("TEST", test_rel_type()).unwrap();
    let writer = engine.begin_transaction().unwrap();
    engine.insert_tuple("TEST", person(1)).unwrap();
    engine.suspend_transaction().unwrap();
    let reader = engine
        .begin_transaction_with_isolation(IsolationLevel::RepeatableRead)
        .unwrap();
    engine.suspend_transaction().unwrap();
    engine.commit_transaction(writer).unwrap();

    engine.resume_transaction(&reader).unwrap();
    assert_eq!(engine.load_relation("TEST").unwrap().cardinality(), 0);
    engine.commit_transaction(reader).unwrap();
    assert_eq!(engine.load_relation("TEST").unwrap().cardinality(), 1);
}

/// With almost no memory for changed pages, pages of a live transaction reach
/// the device all the time; the log goes first, so recovery undoes them.
#[test]
fn pages_written_back_before_the_commit_are_undone() {
    let provider = MemProvider::new();
    let mut engine = engine_on(&provider);
    engine.set_heap_write_back_threshold(1);
    engine.create_relation("TEST", test_rel_type()).unwrap();
    engine.store_relation("TEST", &people(0..300)).unwrap();
    let _live = engine.begin_transaction().unwrap();
    engine.store_relation("TEST", &people(200..700)).unwrap();
    drop(engine);

    let mut engine = engine_on(&provider);
    assert_eq!(engine.load_relation("TEST").unwrap(), people(0..300));
    // The dead transaction's id is not handed out again.
    assert!(engine.begin_transaction().unwrap().txn_id.value() > 2);
}

/// An engine over `provider` with `count` committed tuples only in the log,
/// reopened.
fn reopened_with(provider: &CountingProvider, count: i64) -> PersistentEngine<CountingProvider> {
    let mut engine = PersistentEngine::open_on(provider.clone()).unwrap();
    engine.create_relation("R", test_rel_type()).unwrap();
    let txn = engine.begin_transaction().unwrap();
    for id in 0..count {
        engine
            .insert_tuple("R", tuple! { id: id, name: "x" })
            .unwrap();
    }
    engine.commit_transaction(txn).unwrap();
    drop(engine);
    PersistentEngine::open_on(provider.clone()).unwrap()
}

#[test]
fn a_long_recovery_ends_with_a_checkpoint() {
    let provider = CountingProvider::default();
    let threshold = REDO_CHECKPOINT_CHANGES as i64;
    let mut engine = reopened_with(&provider, threshold);
    assert!(engine.take_auto_checkpoint_error().is_none());
    let left = engine.wal_bytes();
    assert!(left < 1024, "{left} bytes of log left");
    drop(engine);
    // Nothing is left to redo, and nothing is lost.
    let engine = PersistentEngine::open_on(provider).unwrap();
    let value = engine.load_relation("R").unwrap();
    assert_eq!(value.cardinality(), REDO_CHECKPOINT_CHANGES);
}

#[test]
fn a_short_recovery_writes_nothing() {
    let provider = CountingProvider::default();
    drop(reopened_with(&provider, 10));
    let before = provider.flushes.load(Ordering::Relaxed);
    let engine = PersistentEngine::open_on(provider.clone()).unwrap();
    assert_eq!(engine.load_relation("R").unwrap().cardinality(), 10);
    assert_eq!(provider.flushes.load(Ordering::Relaxed), before);
}
