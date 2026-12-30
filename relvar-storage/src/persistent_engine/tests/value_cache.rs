//! The engine's use of the value cache (ADR 0013). In unit tests every
//! cached read is also checked against a heap scan
//! (`set_value_cache_check`), so each `load_relation` in this crate's tests
//! compares the two.

use crate::persistent_engine::*;
use crate::provider::MemProvider;
use proptest::prelude::*;
use relvar_core::tuple;
use relvar_core::types::{ScalarType, TupleType};
use std::collections::BTreeSet;

type Engine = PersistentEngine<MemProvider>;

fn numbers(ids: &[i64]) -> Relation {
    let heading = TupleType::new().with_attribute("id", ScalarType::Int);
    let tuples = ids.iter().map(|&id| tuple! { id: id });
    Relation::from_tuples(RelationType::new(heading), tuples).unwrap()
}

fn engine(ids: &[i64]) -> Engine {
    let mut engine = PersistentEngine::open_on(MemProvider::new()).unwrap();
    let value = numbers(ids);
    engine
        .create_relation("R", value.relation_type().clone())
        .unwrap();
    engine.store_relation("R", &value).unwrap();
    engine
}

/// What the cache would answer for relvar `R` right now.
fn cached(engine: &Engine) -> Option<Relation> {
    let snapshot = engine.get_snapshot_for_current_context().unwrap();
    engine
        .with_cache(|cache| cache.read("R", &snapshot))
        .unwrap()
}

#[test]
fn a_read_fills_the_cache_and_writes_keep_it() {
    let mut engine = engine(&[1, 2]);
    assert_eq!(cached(&engine), None);
    engine.load_relation("R").unwrap();
    assert_eq!(cached(&engine), Some(numbers(&[1, 2])));

    engine.insert_tuple("R", tuple! { id: 3i64 }).unwrap();
    engine
        .apply_changes("R", &numbers(&[1]), &numbers(&[4]))
        .unwrap();
    assert_eq!(cached(&engine), Some(numbers(&[2, 3, 4])));
    engine.store_relation("R", &numbers(&[4, 5])).unwrap();
    assert_eq!(cached(&engine), Some(numbers(&[4, 5])));
    assert_eq!(engine.load_relation("R").unwrap(), numbers(&[4, 5]));
}

#[test]
fn a_transaction_keeps_the_cache_through_commit() {
    let mut engine = engine(&[1]);
    engine.load_relation("R").unwrap();
    let txn = engine.begin_transaction().unwrap();
    engine.insert_tuple("R", tuple! { id: 2i64 }).unwrap();
    assert_eq!(cached(&engine), Some(numbers(&[1, 2])));
    engine.commit_transaction(txn).unwrap();
    assert_eq!(cached(&engine), Some(numbers(&[1, 2])));
}

#[test]
fn a_rollback_restores_the_value() {
    let mut engine = engine(&[1]);
    engine.load_relation("R").unwrap();
    let txn = engine.begin_transaction().unwrap();
    engine.insert_tuple("R", tuple! { id: 2i64 }).unwrap();
    engine.rollback_transaction(txn).unwrap();
    assert_eq!(engine.load_relation("R").unwrap(), numbers(&[1]));
}

#[test]
fn a_statement_that_changes_nothing_keeps_the_entry() {
    let mut engine = engine(&[1]);
    engine.load_relation("R").unwrap();
    let live = engine.begin_transaction().unwrap();
    let _ = engine.suspend_transaction();
    let other = engine.begin_transaction().unwrap();
    engine
        .apply_changes("R", &numbers(&[7]), &numbers(&[1]))
        .unwrap();
    engine.insert_tuple("R", tuple! { id: 1i64 }).unwrap();
    assert_eq!(cached(&engine), Some(numbers(&[1])));
    engine.commit_transaction(other).unwrap();
    engine.commit_transaction(live).unwrap();
    assert_eq!(cached(&engine), Some(numbers(&[1])));
}

#[test]
fn a_dropped_relvar_leaves_no_value_behind() {
    let mut engine = engine(&[1]);
    engine.load_relation("R").unwrap();
    engine.drop_relation("R").unwrap();
    assert!(engine.load_relation("R").is_err());
    engine
        .create_relation("R", numbers(&[]).relation_type().clone())
        .unwrap();
    assert!(engine.load_relation("R").unwrap().is_empty());
}

#[test]
fn capacity_zero_turns_the_cache_off() {
    let mut engine = engine(&[1]);
    assert_eq!(engine.value_cache_capacity(), DEFAULT_VALUE_CACHE_TUPLES);
    engine.load_relation("R").unwrap();
    engine.set_value_cache_capacity(0);
    assert_eq!(engine.value_cache_capacity(), 0);
    assert_eq!(cached(&engine), None);
    assert_eq!(engine.load_relation("R").unwrap(), numbers(&[1]));
    assert_eq!(cached(&engine), None);
}

#[test]
fn a_cached_value_that_is_wrong_is_reported() {
    let engine = engine(&[1]);
    engine.load_relation("R").unwrap();
    let txn = TransactionId::new(0);
    engine
        .with_cache(|cache| {
            let snapshot = crate::mvcc::TransactionSnapshot::new(txn, engine.wal.current_lsn());
            cache.forget("R");
            cache.fill("R", &snapshot, &numbers(&[2]));
        })
        .unwrap();
    assert!(engine.load_relation("R").is_err());
}

/// One step of a random history over three transactions.
#[derive(Debug, Clone)]
enum Step {
    Begin(usize, u8),
    Insert(usize, i64),
    Change(usize, i64, i64),
    Store(usize, BTreeSet<i64>),
    Read(usize),
    End(usize, bool),
    Autocommit(i64),
    ReadCommitted,
    Checkpoint,
    Capacity(usize),
}

fn step() -> impl Strategy<Value = Step> {
    let txn = || 0..3usize;
    let id = || 0..6i64;
    prop_oneof![
        3 => (txn(), 0..3u8).prop_map(|(t, level)| Step::Begin(t, level)),
        4 => (txn(), id()).prop_map(|(t, i)| Step::Insert(t, i)),
        4 => (txn(), id(), id()).prop_map(|(t, i, j)| Step::Change(t, i, j)),
        1 => (txn(), prop::collection::btree_set(id(), 0..4)).prop_map(|(t, v)| Step::Store(t, v)),
        6 => txn().prop_map(Step::Read),
        3 => (txn(), any::<bool>()).prop_map(|(t, commit)| Step::End(t, commit)),
        3 => id().prop_map(Step::Autocommit),
        5 => Just(Step::ReadCommitted),
        1 => Just(Step::Checkpoint),
        1 => (0..8usize).prop_map(Step::Capacity),
    ]
}

/// Runs `step`. A write conflict or a serialization failure is a legal
/// outcome; a wrong cached value is not.
fn run(engine: &mut Engine, live: &mut [Option<PersistentSnapshot>; 3], step: &Step) {
    let mut inside = |t: usize, f: &dyn Fn(&mut Engine) -> Result<(), StorageError>| {
        let _ = engine.suspend_transaction();
        if let Some(handle) = &live[t] {
            engine.resume_transaction(handle).unwrap();
            if let Err(error) = f(engine) {
                assert!(
                    matches!(error, StorageError::SerializationFailure(_)),
                    "{step:?}: {error}"
                );
            }
            let _ = engine.suspend_transaction();
        }
    };
    match step {
        Step::Insert(t, id) => inside(*t, &|e| e.insert_tuple("R", tuple! { id: *id })),
        Step::Change(t, from, to) => inside(*t, &|e| {
            e.apply_changes("R", &numbers(&[*from]), &numbers(&[*to]))
        }),
        Step::Store(t, ids) => inside(*t, &|e| {
            e.store_relation("R", &numbers(&ids.iter().copied().collect::<Vec<_>>()))
        }),
        Step::Read(t) => inside(*t, &|e| e.load_relation("R").map(|_| ())),
        Step::Begin(t, level) => {
            if live[*t].is_none() {
                let level = [
                    IsolationLevel::ReadCommitted,
                    IsolationLevel::RepeatableRead,
                    IsolationLevel::Serializable,
                ][usize::from(*level)];
                live[*t] = Some(engine.begin_transaction_with_isolation(level).unwrap());
                let _ = engine.suspend_transaction();
            }
        }
        Step::End(t, commit) => {
            if let Some(handle) = live[*t].take() {
                if *commit {
                    let _ = engine.commit_transaction(handle);
                } else {
                    engine.rollback_transaction(handle).unwrap();
                }
            }
        }
        Step::Autocommit(id) => {
            let _ = engine.suspend_transaction();
            let _ = engine.insert_tuple("R", tuple! { id: *id });
        }
        Step::ReadCommitted => {
            let _ = engine.suspend_transaction();
            engine.load_relation("R").unwrap();
        }
        Step::Checkpoint => engine.checkpoint().unwrap(),
        Step::Capacity(tuples) => engine.set_value_cache_capacity(*tuples),
    }
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(400))]

    /// Every read of a random interleaving, at every isolation level, gives
    /// what a heap scan with the same snapshot gives (the engine checks it
    /// on each cached read).
    #[test]
    fn prop_cached_reads_equal_heap_scans(steps in prop::collection::vec(step(), 1..60)) {
        let mut engine = engine(&[0, 1]);
        let mut live = [None, None, None];
        for step in &steps {
            run(&mut engine, &mut live, step);
            for t in 0..3 {
                run(&mut engine, &mut live, &Step::Read(t));
            }
        }
    }
}
