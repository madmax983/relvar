//! `PersistentEngine` over in-memory block devices (issue #1250).
//!
//! Uses only `MemProvider`, so it also runs with `--no-default-features`,
//! where relvar-storage is `#![no_std]`: CI runs it that way to prove the
//! whole engine (WAL, catalog, heaps, recovery) works without `std`.

use relvar_core::constraints::{ConstraintCatalog, KeyConstraints, PrimaryKey};
use relvar_core::storage_engine::StorageEngine;
use relvar_core::tuple;
use relvar_core::types::{RelationType, ScalarType, TupleType};
use relvar_core::values::ScalarValue;
use relvar_storage::PersistentEngine;
use relvar_storage::provider::{DeviceProvider, MemProvider};

fn rel_type() -> RelationType {
    RelationType::new(
        TupleType::new()
            .with_attribute("id", ScalarType::Int)
            .with_attribute("name", ScalarType::String),
    )
}

fn names(engine: &PersistentEngine<MemProvider>) -> Vec<String> {
    let mut names: Vec<String> = engine
        .load_relation("EMP")
        .unwrap()
        .tuples()
        .filter_map(|t| match t.get("name") {
            Some(ScalarValue::String(name)) => Some(name.clone()),
            _ => None,
        })
        .collect();
    names.sort();
    names
}

/// A database with relvar EMP holding Alice and Bob.
fn alice_and_bob() -> MemProvider {
    let provider = MemProvider::new();
    let mut engine = PersistentEngine::open_on(provider.clone()).unwrap();
    engine.create_relation("EMP", rel_type()).unwrap();
    engine
        .insert_tuple("EMP", tuple! { id: 1i64, name: "Alice" })
        .unwrap();
    engine
        .insert_tuple("EMP", tuple! { id: 2i64, name: "Bob" })
        .unwrap();
    provider
}

#[test]
fn committed_data_survives_reopen() {
    let provider = alice_and_bob();
    let engine = PersistentEngine::open_on(provider.clone()).unwrap();
    assert_eq!(names(&engine), vec!["Alice", "Bob"]);
    assert!(provider.device_exists("wal.log"));
    assert!(provider.device_exists("catalog.db"));
    assert!(provider.device_exists("EMP.heap"));
}

#[test]
fn uncommitted_transaction_is_undone_on_reopen() {
    let provider = alice_and_bob();
    {
        let mut engine = PersistentEngine::open_on(provider.clone()).unwrap();
        let _txn = engine.begin_transaction().unwrap();
        engine
            .insert_tuple("EMP", tuple! { id: 3i64, name: "Carol" })
            .unwrap();
        // Dropped without commit: a crash mid-transaction.
    }
    let mut engine = PersistentEngine::open_on(provider.clone()).unwrap();
    assert_eq!(names(&engine), vec!["Alice", "Bob"]);
    engine
        .insert_tuple("EMP", tuple! { id: 4i64, name: "Dan" })
        .unwrap();
    let engine = PersistentEngine::open_on(provider).unwrap();
    assert_eq!(names(&engine), vec!["Alice", "Bob", "Dan"]);
}

#[test]
fn rollback_discards_changes() {
    let provider = alice_and_bob();
    let mut engine = PersistentEngine::open_on(provider).unwrap();
    let txn = engine.begin_transaction().unwrap();
    engine
        .insert_tuple("EMP", tuple! { id: 3i64, name: "Carol" })
        .unwrap();
    engine.rollback_transaction(txn).unwrap();
    assert_eq!(names(&engine), vec!["Alice", "Bob"]);
}

#[test]
fn constraints_survive_reopen() {
    let provider = alice_and_bob();
    {
        let mut engine = PersistentEngine::open_on(provider.clone()).unwrap();
        let mut constraints = ConstraintCatalog::new();
        constraints.relvar_mut("EMP").keys = Some(
            KeyConstraints::new().with_primary_key(PrimaryKey::new(vec!["id".into()]).unwrap()),
        );
        engine.store_constraints(&constraints).unwrap();
    }
    let engine = PersistentEngine::open_on(provider).unwrap();
    let constraints = engine.load_constraints().unwrap();
    assert!(constraints.relvar("EMP").unwrap().keys.is_some());
}

#[test]
fn dropping_a_relvar_removes_its_heap_device() {
    let provider = alice_and_bob();
    let mut engine = PersistentEngine::open_on(provider.clone()).unwrap();
    engine.drop_relation("EMP").unwrap();
    assert!(!provider.device_exists("EMP.heap"));
    drop(engine);
    let engine = PersistentEngine::open_on(provider).unwrap();
    assert!(!engine.relation_exists("EMP"));
}

/// A quiescent checkpoint truncates the WAL (ADR 0003) on memory devices
/// too, and the database reopens with every commit.
#[test]
fn checkpoint_truncates_the_wal_without_std() {
    let provider = alice_and_bob();
    let mut engine = PersistentEngine::open_on(provider.clone()).unwrap();
    for id in 3..40i64 {
        engine
            .insert_tuple("EMP", tuple! { id: id, name: "Extra" })
            .unwrap();
    }
    let before = engine.wal_bytes();
    engine.checkpoint().unwrap();
    assert!(engine.wal_bytes() < before);
    engine
        .insert_tuple("EMP", tuple! { id: 40i64, name: "Carol" })
        .unwrap();
    drop(engine);

    let engine = PersistentEngine::open_on(provider).unwrap();
    assert_eq!(engine.load_relation("EMP").unwrap().cardinality(), 40);
    let names = names(&engine);
    assert!(names.contains(&"Alice".to_string()));
    assert!(names.contains(&"Carol".to_string()));
}
