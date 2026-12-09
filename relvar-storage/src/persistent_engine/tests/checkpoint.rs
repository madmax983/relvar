//! WAL truncation at checkpoint (ADR 0003): a quiescent checkpoint cuts the
//! log back to one record, and everything the log used to tell recovery
//! (which transactions committed, which ids were handed out) still holds
//! after a reopen.

use super::common::*;
use crate::persistent_engine::*;
use relvar_core::tuple;
use tempfile::TempDir;

fn names(engine: &PersistentEngine) -> Vec<String> {
    let relation = engine.load_relation("TEST").unwrap();
    let mut names: Vec<String> = relation
        .tuples()
        .map(|t| match t.get("name") {
            Some(relvar_core::values::ScalarValue::String(s)) => s.clone(),
            other => panic!("unexpected name {other:?}"),
        })
        .collect();
    names.sort();
    names
}

/// An engine with `count` tuples, each inserted by its own transaction.
fn engine_with(dir: &TempDir, count: i64) -> PersistentEngine {
    let mut engine = PersistentEngine::open(dir.path()).unwrap();
    engine.create_relation("TEST", test_rel_type()).unwrap();
    for id in 0..count {
        engine
            .insert_tuple("TEST", tuple! { id: id, name: format!("n{id:03}") })
            .unwrap();
    }
    engine
}

fn expected(count: i64) -> Vec<String> {
    (0..count).map(|id| format!("n{id:03}")).collect()
}

#[test]
fn quiescent_checkpoint_truncates_the_wal() {
    let dir = TempDir::new().unwrap();
    let mut engine = engine_with(&dir, 200);
    let before = engine.wal_bytes();
    let file_before = std::fs::metadata(dir.path().join("wal.log")).unwrap().len();

    engine.checkpoint().unwrap();

    assert!(
        engine.wal_bytes() < before / 20,
        "{before} -> {}",
        engine.wal_bytes()
    );
    let file_after = std::fs::metadata(dir.path().join("wal.log")).unwrap().len();
    assert!(file_after < file_before, "{file_before} -> {file_after}");
}

#[test]
fn committed_data_survives_truncation_and_reopen() {
    let dir = TempDir::new().unwrap();
    let mut engine = engine_with(&dir, 50);
    engine.checkpoint().unwrap();
    drop(engine);

    let engine = PersistentEngine::open(dir.path()).unwrap();

    assert_eq!(names(&engine), expected(50));
}

#[test]
fn work_after_truncation_survives_reopen() {
    let dir = TempDir::new().unwrap();
    let mut engine = engine_with(&dir, 10);
    engine.checkpoint().unwrap();
    engine
        .insert_tuple("TEST", tuple! { id: 10i64, name: "n010" })
        .unwrap();
    drop(engine);

    let mut engine = PersistentEngine::open(dir.path()).unwrap();
    assert_eq!(names(&engine), expected(11));

    // And again, across a second truncation.
    engine.checkpoint().unwrap();
    engine
        .insert_tuple("TEST", tuple! { id: 11i64, name: "n011" })
        .unwrap();
    drop(engine);
    let engine = PersistentEngine::open(dir.path()).unwrap();
    assert_eq!(names(&engine), expected(12));
}

#[test]
fn deletes_before_truncation_stay_deleted() {
    let dir = TempDir::new().unwrap();
    let mut engine = engine_with(&dir, 3);
    let current = engine.load_relation("TEST").unwrap();
    let kept = current.restrict(|t| t.get("id") != Some(&relvar_core::values::ScalarValue::Int(1)));
    engine.store_relation("TEST", &kept).unwrap();
    engine.checkpoint().unwrap();
    drop(engine);

    let engine = PersistentEngine::open(dir.path()).unwrap();

    assert_eq!(names(&engine), vec!["n000", "n002"]);
}

/// A rolled-back transaction's versions stay on disk until GC. Truncation
/// counts every id below the watermark as committed, so GC must have
/// removed them first, in every relation: here the aborted version sits in
/// a heap that this session never opened.
#[test]
fn aborted_versions_in_unopened_heaps_stay_invisible() {
    let dir = TempDir::new().unwrap();
    let mut engine = engine_with(&dir, 1);
    engine.create_relation("OTHER", test_rel_type()).unwrap();
    let txn = engine.begin_transaction().unwrap();
    engine
        .insert_tuple("OTHER", tuple! { id: 1i64, name: "ghost" })
        .unwrap();
    engine.rollback_transaction(txn).unwrap();
    drop(engine);

    // A new session that never touches OTHER, then truncates.
    let mut engine = PersistentEngine::open(dir.path()).unwrap();
    engine
        .insert_tuple("TEST", tuple! { id: 1i64, name: "n001" })
        .unwrap();
    engine.checkpoint().unwrap();
    drop(engine);

    let engine = PersistentEngine::open(dir.path()).unwrap();
    assert_eq!(engine.load_relation("OTHER").unwrap().cardinality(), 0);
    assert!(heap_version_slots(dir.path(), "OTHER").is_empty());
    assert_eq!(names(&engine), expected(2));
}

/// Transaction ids are never reused after truncation. If the next id went
/// back below the watermark, a rolled-back transaction would get an id the
/// watermark counts as committed, and its versions would become visible.
#[test]
fn transaction_ids_are_not_reused_after_truncation() {
    let dir = TempDir::new().unwrap();
    let mut engine = engine_with(&dir, 5);
    engine.checkpoint().unwrap();
    drop(engine);

    let mut engine = PersistentEngine::open(dir.path()).unwrap();
    let txn = engine.begin_transaction().unwrap();
    engine
        .insert_tuple("TEST", tuple! { id: 99i64, name: "ghost" })
        .unwrap();
    engine.rollback_transaction(txn).unwrap();
    drop(engine);

    let engine = PersistentEngine::open(dir.path()).unwrap();
    assert_eq!(names(&engine), expected(5));
}

/// A crash with a transaction in flight after a truncation: recovery
/// still finds it (its Begin is in the new log) and undoes it.
#[test]
fn crash_after_truncation_undoes_the_live_transaction() {
    let dir = TempDir::new().unwrap();
    let mut engine = engine_with(&dir, 3);
    engine.checkpoint().unwrap();
    let _txn = engine.begin_transaction().unwrap();
    engine
        .insert_tuple("TEST", tuple! { id: 7i64, name: "lost" })
        .unwrap();
    drop(engine); // crash: never committed

    let engine = PersistentEngine::open(dir.path()).unwrap();

    assert_eq!(names(&engine), expected(3));
}

#[test]
fn checkpoint_with_a_live_transaction_keeps_the_log() {
    let dir = TempDir::new().unwrap();
    let mut engine = engine_with(&dir, 20);
    let txn = engine.begin_transaction().unwrap();
    let before = engine.wal_bytes();

    engine.checkpoint().unwrap();

    assert!(engine.wal_bytes() >= before, "the log was truncated");
    engine
        .insert_tuple("TEST", tuple! { id: 20i64, name: "n020" })
        .unwrap();
    engine.commit_transaction(txn).unwrap();
    drop(engine);
    let mut engine = PersistentEngine::open(dir.path()).unwrap();
    assert_eq!(names(&engine), expected(21));

    // Once quiescent, the next checkpoint truncates.
    let grown = engine.wal_bytes();
    engine.checkpoint().unwrap();
    assert!(engine.wal_bytes() < grown);
}

#[test]
fn truncation_bounds_the_in_memory_committed_set() {
    let dir = TempDir::new().unwrap();
    let mut engine = engine_with(&dir, 30);
    assert!(engine.committed_txns.listed() >= 30);

    engine.checkpoint().unwrap();

    assert_eq!(engine.committed_txns.listed(), 0);
    drop(engine);
    let engine = PersistentEngine::open(dir.path()).unwrap();
    assert_eq!(engine.committed_txns.listed(), 0);
    assert_eq!(names(&engine), expected(30));
}

#[test]
fn truncation_on_a_memory_provider() {
    let provider = crate::provider::MemProvider::new();
    let mut engine = PersistentEngine::open_on(provider.clone()).unwrap();
    engine.create_relation("TEST", test_rel_type()).unwrap();
    for id in 0..20i64 {
        engine
            .insert_tuple("TEST", tuple! { id: id, name: format!("n{id:03}") })
            .unwrap();
    }
    engine.checkpoint().unwrap();
    drop(engine);

    let engine = PersistentEngine::open_on(provider).unwrap();
    let relation = engine.load_relation("TEST").unwrap();
    assert_eq!(relation.cardinality(), 20);
}
