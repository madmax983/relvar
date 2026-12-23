//! `apply_changes` writes a change instead of a value (ADR 0012). It must
//! have the effect, the conflicts and the durability of `store_relation`
//! with the changed value, whichever way it finds the tuples to delete.

use super::common::*;
use crate::persistent_engine::*;
use proptest::prelude::*;
use relvar_core::storage_engine::{StorageEngine, StorageError};
use relvar_core::tuple;
use relvar_core::types::{ScalarType, TupleType};
use relvar_core::values::Relation;
use std::collections::BTreeSet;
use tempfile::{TempDir, tempdir};

const REL: &str = "TEST";

fn people(ids: impl IntoIterator<Item = i64>) -> Relation {
    let tuples = ids
        .into_iter()
        .map(|id| tuple! { id: id, name: format!("person {id}") });
    Relation::from_tuples(test_rel_type(), tuples).unwrap()
}

fn engine_with(ids: impl IntoIterator<Item = i64>) -> (TempDir, PersistentEngine) {
    let dir = tempdir().unwrap();
    let mut engine = PersistentEngine::open(dir.path()).unwrap();
    engine.create_relation(REL, test_rel_type()).unwrap();
    engine.store_relation(REL, &people(ids)).unwrap();
    (dir, engine)
}

/// Makes the implicit-key index overflow, so every lookup scans the heap.
fn overflow_index(engine: &mut PersistentEngine) {
    let mut manager = engine.storage_manager.write().unwrap();
    let heap = manager.heap_file_for_test(REL).unwrap();
    heap.set_key_index_capacity(1);
}

#[test]
fn a_change_removes_and_adds() {
    let (dir, mut engine) = engine_with(0..100);
    engine
        .apply_changes(REL, &people([3]), &people([200]))
        .unwrap();
    let expected = people((0..100).filter(|&id| id != 3).chain([200]));
    assert_eq!(engine.load_relation(REL).unwrap(), expected);

    drop(engine);
    let engine = PersistentEngine::open(dir.path()).unwrap();
    assert_eq!(engine.load_relation(REL).unwrap(), expected);
}

#[test]
fn removing_the_absent_and_adding_the_present_log_nothing() {
    let (_dir, mut engine) = engine_with(0..10);
    let before = engine.wal.current_lsn();
    engine
        .apply_changes(REL, &people([77]), &people([5]))
        .unwrap();
    assert_eq!(engine.wal.current_lsn(), before);
    assert_eq!(engine.load_relation(REL).unwrap(), people(0..10));
}

#[test]
fn a_tuple_both_removed_and_added_stays() {
    let (_dir, mut engine) = engine_with(0..10);
    engine
        .apply_changes(REL, &people([5]), &people([5]))
        .unwrap();
    assert_eq!(engine.load_relation(REL).unwrap(), people(0..10));
}

#[test]
fn a_missing_relation_or_another_heading_is_refused() {
    let (_dir, mut engine) = engine_with(0..10);
    let none = people([]);
    assert!(matches!(
        engine.apply_changes("NOPE", &none, &none),
        Err(StorageError::RelationNotFound(_))
    ));
    let heading = TupleType::new().with_attribute("id", ScalarType::Int);
    let other = Relation::from_tuples(RelationType::new(heading), [tuple! { id: 1i64 }]).unwrap();
    assert!(engine.apply_changes(REL, &other, &none).is_err());
    assert!(engine.apply_changes(REL, &none, &other).is_err());
    assert_eq!(engine.load_relation(REL).unwrap(), people(0..10));
}

#[test]
fn rollback_takes_a_change_back() {
    let (_dir, mut engine) = engine_with(0..10);
    let txn = engine.begin_transaction().unwrap();
    engine
        .apply_changes(REL, &people([1]), &people([11]))
        .unwrap();
    // The transaction can change its own writes again.
    engine
        .apply_changes(REL, &people([11]), &people([1]))
        .unwrap();
    assert_eq!(engine.load_relation(REL).unwrap(), people(0..10));
    engine
        .apply_changes(REL, &people([2]), &people([]))
        .unwrap();
    engine.rollback_transaction(txn).unwrap();
    assert_eq!(engine.load_relation(REL).unwrap(), people(0..10));
}

#[test]
fn concurrent_changes_of_one_tuple_conflict() {
    for overflow in [false, true] {
        let (_dir, mut engine) = engine_with(0..10);
        if overflow {
            overflow_index(&mut engine);
        }
        let first = engine.begin_transaction().unwrap();
        engine
            .apply_changes(REL, &people([4]), &people([40]))
            .unwrap();
        engine.suspend_transaction().unwrap();

        let second = engine.begin_transaction().unwrap();
        for (removed, added) in [([4], vec![]), ([5], vec![40])] {
            let refused = engine.apply_changes(REL, &people(removed), &people(added));
            assert!(matches!(
                refused,
                Err(StorageError::SerializationFailure(_))
            ));
        }
        engine
            .apply_changes(REL, &people([6]), &people([60]))
            .unwrap();
        engine.commit_transaction(second).unwrap();
        engine.commit_transaction(first).unwrap();
        let kept = (0..10).filter(|id| ![4, 6].contains(id));
        assert_eq!(
            engine.load_relation(REL).unwrap(),
            people(kept.chain([40, 60]))
        );
    }
}

#[derive(Debug, Clone)]
enum Step {
    Change(BTreeSet<i64>, BTreeSet<i64>),
    Checkpoint,
    Reopen,
}

fn steps() -> impl Strategy<Value = Vec<Step>> {
    let ids = || prop::collection::btree_set(0i64..40, 0..12);
    let step = prop_oneof![
        8 => (ids(), ids()).prop_map(|(removed, added)| Step::Change(removed, added)),
        1 => Just(Step::Checkpoint),
        1 => Just(Step::Reopen),
    ];
    prop::collection::vec(step, 1..12)
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(48))]

    /// Any run of changes gives (removed taken out, then added put in), with
    /// the index, a scan, or an overflowed index finding the tuples.
    #[test]
    fn changes_follow_the_set_model(steps in steps(), overflow: bool) {
        let mut model: BTreeSet<i64> = (0..20).collect();
        let (dir, mut engine) = engine_with(model.iter().copied());
        for step in steps {
            match step {
                Step::Change(removed, added) => {
                    if overflow {
                        overflow_index(&mut engine);
                    }
                    let (gone, new) = (people(removed.clone()), people(added.clone()));
                    engine.apply_changes(REL, &gone, &new).unwrap();
                    model.retain(|id| !removed.contains(id));
                    model.extend(added);
                }
                Step::Checkpoint => engine.checkpoint().unwrap(),
                Step::Reopen => {
                    drop(engine);
                    engine = PersistentEngine::open(dir.path()).unwrap();
                }
            }
            let value = engine.load_relation(REL).unwrap();
            prop_assert_eq!(value, people(model.iter().copied()));
        }
    }
}
