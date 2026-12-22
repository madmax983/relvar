//! Foreign-key checks on insert probe the referenced relvar's key index.
//!
//! A foreign key references exactly one declared key of the referenced
//! relvar, and the [`KeyIndex`](crate::database::key_index::KeyIndex) holds
//! exactly that key's values while its entry is present. So the insert path
//! decides each foreign key with one probe of that entry instead of loading
//! and scanning the referenced relvar (proved in
//! `verify/verus/fk_probe.rs`). These tests pin the behaviour (same
//! accept/reject decisions as a scan) and the cost (no referenced load once
//! the index is warm), including the paths that must keep the entry exact:
//! deletes, rollbacks, assertion undo and failed writes.

use super::golden_rule::{dept_emp_db, fk, pk};
use crate::constraints::{ConstraintManagerError, DatabaseAssertion};
use crate::database::Database;
use crate::error::DatabaseError;
use crate::storage_engine::StorageError;
use crate::storage_engine::{InMemoryEngine, IsolationLevel, RelationMetadata, StorageEngine};
use crate::tuple;
use crate::types::{RelationType, ScalarType, TupleType};
use crate::values::{Relation, ScalarValue, Tuple};
use core::sync::atomic::{AtomicUsize, Ordering};

/// In-memory engine that counts loads of one relvar and can fail inserts.
pub(super) struct CountingEngine {
    pub(super) inner: InMemoryEngine,
    pub(super) watched: &'static str,
    pub(super) loads: AtomicUsize,
    /// Fail every `insert_tuple` once this many inserts have succeeded.
    pub(super) fail_inserts_after: Option<usize>,
    pub(super) inserts: usize,
    /// Fail this many of the next loads of the watched relvar.
    pub(super) fail_loads: AtomicUsize,
    /// Fail every `store_relation`.
    pub(super) fail_stores: bool,
    /// Fail commits; the engine rolls the transaction back.
    pub(super) fail_commits: bool,
    /// Fail rollbacks; the engine keeps (commits) the transaction's writes.
    pub(super) fail_rollbacks: bool,
}

impl CountingEngine {
    pub(super) fn new(watched: &'static str) -> Self {
        Self {
            inner: InMemoryEngine::new(),
            watched,
            loads: AtomicUsize::new(0),
            fail_inserts_after: None,
            inserts: 0,
            fail_loads: AtomicUsize::new(0),
            fail_stores: false,
            fail_commits: false,
            fail_rollbacks: false,
        }
    }
}

impl StorageEngine for CountingEngine {
    type Snapshot = <InMemoryEngine as StorageEngine>::Snapshot;

    fn create_relation(
        &mut self,
        name: &str,
        relation_type: RelationType,
    ) -> Result<(), StorageError> {
        self.inner.create_relation(name, relation_type)
    }

    fn drop_relation(&mut self, name: &str) -> Result<(), StorageError> {
        self.inner.drop_relation(name)
    }

    fn relation_exists(&self, name: &str) -> bool {
        self.inner.relation_exists(name)
    }

    fn get_relation_metadata(&self, name: &str) -> Result<RelationMetadata, StorageError> {
        self.inner.get_relation_metadata(name)
    }

    fn list_relations(&self) -> Vec<String> {
        self.inner.list_relations()
    }

    fn load_relation(&self, name: &str) -> Result<Relation, StorageError> {
        if name == self.watched {
            self.loads.fetch_add(1, Ordering::Relaxed);
            // Tests are single-threaded: a plain load/store is enough.
            let remaining = self.fail_loads.load(Ordering::Relaxed);
            if remaining > 0 {
                self.fail_loads.store(remaining - 1, Ordering::Relaxed);
                return Err(StorageError::Relation("injected load failure".to_string()));
            }
        }
        self.inner.load_relation(name)
    }

    fn store_relation(&mut self, name: &str, relation: &Relation) -> Result<(), StorageError> {
        if self.fail_stores {
            return Err(StorageError::Relation("injected store failure".to_string()));
        }
        self.inner.store_relation(name, relation)
    }

    fn apply_changes(
        &mut self,
        name: &str,
        removed: &Relation,
        added: &Relation,
    ) -> Result<(), StorageError> {
        if removed.is_empty() {
            // Tuple by tuple, so an injected failure leaves a partial batch.
            for tuple in added.tuples() {
                self.insert_tuple(name, tuple.clone())?;
            }
            return Ok(());
        }
        if self.fail_stores {
            return Err(StorageError::Relation("injected store failure".to_string()));
        }
        self.inner.apply_changes(name, removed, added)
    }

    fn insert_tuple(&mut self, name: &str, tuple: Tuple) -> Result<(), StorageError> {
        if self.fail_inserts_after.is_some_and(|n| self.inserts >= n) {
            return Err(StorageError::Relation(
                "injected insert failure".to_string(),
            ));
        }
        self.inserts += 1;
        self.inner.insert_tuple(name, tuple)
    }

    fn begin_transaction(&mut self) -> Result<Self::Snapshot, StorageError> {
        self.inner.begin_transaction()
    }

    fn begin_transaction_with_isolation(
        &mut self,
        level: IsolationLevel,
    ) -> Result<Self::Snapshot, StorageError> {
        self.inner.begin_transaction_with_isolation(level)
    }

    fn commit_transaction(&mut self, snapshot: Self::Snapshot) -> Result<(), StorageError> {
        if self.fail_commits {
            self.inner.rollback_transaction(snapshot)?;
            return Err(StorageError::Relation(
                "injected commit failure".to_string(),
            ));
        }
        self.inner.commit_transaction(snapshot)
    }

    fn rollback_transaction(&mut self, snapshot: Self::Snapshot) -> Result<(), StorageError> {
        if self.fail_rollbacks {
            self.inner.commit_transaction(snapshot)?;
            return Err(StorageError::Relation(
                "injected rollback failure".to_string(),
            ));
        }
        self.inner.rollback_transaction(snapshot)
    }
}

/// DEPT{dept_id} key {dept_id}; EMP{emp_id, dept_id} key {emp_id}, FK
/// EMP.dept_id -> DEPT.dept_id, over a [`CountingEngine`] watching DEPT.
fn counting_dept_emp() -> Database<CountingEngine> {
    let mut db = Database::new(CountingEngine::new("DEPT"));
    db.create_relvar(
        "DEPT",
        RelationType::new(TupleType::new().with_attribute("dept_id", ScalarType::Int)),
    )
    .unwrap();
    db.create_relvar(
        "EMP",
        RelationType::new(
            TupleType::new()
                .with_attribute("emp_id", ScalarType::Int)
                .with_attribute("dept_id", ScalarType::Int),
        ),
    )
    .unwrap();
    db.set_key_constraints("DEPT", pk(&["dept_id"])).unwrap();
    db.set_key_constraints("EMP", pk(&["emp_id"])).unwrap();
    db.set_foreign_key_constraints("EMP", fk(&["dept_id"], "DEPT", &["dept_id"]))
        .unwrap();
    db
}

fn dept_loads(db: &Database<CountingEngine>) -> usize {
    db.engine.loads.load(Ordering::Relaxed)
}

fn is_fk_violation<T>(result: &Result<T, DatabaseError>) -> bool {
    matches!(
        result,
        Err(DatabaseError::Constraint(
            ConstraintManagerError::ForeignKeyViolation(_)
        ))
    )
}

// --- Cost: no referenced load once the index is warm --------------------

#[test]
fn autocommit_inserts_do_not_load_the_referenced_relvar() {
    let mut db = counting_dept_emp();
    for dept in 0..10i64 {
        db.insert("DEPT", tuple! { dept_id: dept }).unwrap();
    }
    let before = dept_loads(&db);
    for emp in 0..50i64 {
        db.insert("EMP", tuple! { emp_id: emp, dept_id: emp % 10 })
            .unwrap();
    }
    assert_eq!(dept_loads(&db), before);
    assert_eq!(db.query("EMP").unwrap().cardinality(), 50);
}

#[test]
fn bulk_insert_does_not_load_the_referenced_relvar() {
    let mut db = counting_dept_emp();
    db.bulk_insert("DEPT", (0..5i64).map(|d| tuple! { dept_id: d }).collect())
        .unwrap();
    let before = dept_loads(&db);
    db.bulk_insert(
        "EMP",
        (0..20i64)
            .map(|e| tuple! { emp_id: e, dept_id: e % 5 })
            .collect(),
    )
    .unwrap();
    assert_eq!(dept_loads(&db), before);
}

#[test]
fn cold_index_is_warmed_once_then_probed() {
    // A reopened database starts with an empty key index.
    let mut db = counting_dept_emp();
    db.insert("DEPT", tuple! { dept_id: 1i64 }).unwrap();
    db.key_index.clear();
    let before = dept_loads(&db);
    for emp in 0..5i64 {
        db.insert("EMP", tuple! { emp_id: emp, dept_id: 1i64 })
            .unwrap();
    }
    assert_eq!(dept_loads(&db), before + 1);
}

// --- Decisions: same as a scan ------------------------------------------

#[test]
fn probe_rejects_a_dangling_reference() {
    let mut db = counting_dept_emp();
    db.insert("DEPT", tuple! { dept_id: 1i64 }).unwrap();
    let result = db.insert("EMP", tuple! { emp_id: 1i64, dept_id: 2i64 });
    assert!(is_fk_violation(&result));
    assert_eq!(db.query("EMP").unwrap().cardinality(), 0);
}

#[test]
fn probe_rejects_a_dangling_reference_in_a_bulk_insert() {
    let mut db = counting_dept_emp();
    db.insert("DEPT", tuple! { dept_id: 1i64 }).unwrap();
    let result = db.bulk_insert(
        "EMP",
        vec![
            tuple! { emp_id: 1i64, dept_id: 1i64 },
            tuple! { emp_id: 2i64, dept_id: 9i64 },
        ],
    );
    assert!(is_fk_violation(&result));
    assert_eq!(db.query("EMP").unwrap().cardinality(), 0);
}

/// R{a, b, payload} with key {a, b}; S{s, y, x} with FK (x, y) -> R.(b, a):
/// the referencing attributes are listed in a different order from the
/// key, and their names differ.
fn composite_db() -> Database<InMemoryEngine> {
    let mut db = Database::new(InMemoryEngine::new());
    db.create_relvar(
        "R",
        RelationType::new(
            TupleType::new()
                .with_attribute("a", ScalarType::Int)
                .with_attribute("b", ScalarType::String)
                .with_attribute("payload", ScalarType::Int),
        ),
    )
    .unwrap();
    db.create_relvar(
        "S",
        RelationType::new(
            TupleType::new()
                .with_attribute("s", ScalarType::Int)
                .with_attribute("y", ScalarType::Int)
                .with_attribute("x", ScalarType::String),
        ),
    )
    .unwrap();
    db.set_key_constraints("R", pk(&["a", "b"])).unwrap();
    db.set_foreign_key_constraints("S", fk(&["x", "y"], "R", &["b", "a"]))
        .unwrap();
    db.insert("R", tuple! { a: 1i64, b: "one", payload: 0i64 })
        .unwrap();
    db.insert("R", tuple! { a: 2i64, b: "two", payload: 0i64 })
        .unwrap();
    db
}

#[test]
fn composite_key_in_another_order_accepts_matches() {
    let mut db = composite_db();
    db.insert("S", tuple! { s: 1i64, y: 1i64, x: "one" })
        .unwrap();
    db.insert("S", tuple! { s: 2i64, y: 2i64, x: "two" })
        .unwrap();
    assert_eq!(db.query("S").unwrap().cardinality(), 2);
}

#[test]
fn composite_key_in_another_order_rejects_crossed_values() {
    let mut db = composite_db();
    // Both values exist in R, but never in the same tuple.
    let result = db.insert("S", tuple! { s: 1i64, y: 1i64, x: "two" });
    assert!(is_fk_violation(&result));
}

// --- The index entry stays exact on every write path --------------------

#[test]
fn deleted_referenced_tuple_is_no_longer_a_target() {
    let mut db = dept_emp_db();
    db.insert("DEPT", tuple! { dept_id: 1i64 }).unwrap();
    db.insert("DEPT", tuple! { dept_id: 2i64 }).unwrap();
    db.delete("DEPT", |t| t.get("dept_id") == Some(&ScalarValue::Int(2)))
        .unwrap();
    let result = db.insert("EMP", tuple! { emp_id: 1i64, dept_id: 2i64 });
    assert!(is_fk_violation(&result));
}

#[test]
fn updated_referenced_key_moves_the_target() {
    let mut db = dept_emp_db();
    db.insert("DEPT", tuple! { dept_id: 1i64 }).unwrap();
    db.update(
        "DEPT",
        |t| t.get("dept_id") == Some(&ScalarValue::Int(1)),
        |_| tuple! { dept_id: 5i64 },
    )
    .unwrap();
    assert!(is_fk_violation(
        &db.insert("EMP", tuple! { emp_id: 1i64, dept_id: 1i64 })
    ));
    db.insert("EMP", tuple! { emp_id: 2i64, dept_id: 5i64 })
        .unwrap();
}

#[test]
fn rolled_back_referenced_insert_is_not_a_target() {
    let mut db = dept_emp_db();
    db.begin().unwrap();
    db.insert("DEPT", tuple! { dept_id: 7i64 }).unwrap();
    // Visible inside the transaction...
    db.insert("EMP", tuple! { emp_id: 1i64, dept_id: 7i64 })
        .unwrap();
    db.rollback().unwrap();
    // ...and gone after the rollback.
    let result = db.insert("EMP", tuple! { emp_id: 1i64, dept_id: 7i64 });
    assert!(is_fk_violation(&result));
}

#[test]
fn assertion_undone_referenced_insert_is_not_a_target() {
    let mut db = dept_emp_db();
    db.insert("DEPT", tuple! { dept_id: 1i64 }).unwrap();
    db.add_assertion(DatabaseAssertion::new(
        "one_dept",
        "DEPT holds at most one tuple",
        |db: &mut Database<InMemoryEngine>| db.query("DEPT").unwrap().cardinality() <= 1,
    ))
    .unwrap();
    let undone = db.insert("DEPT", tuple! { dept_id: 2i64 });
    assert!(matches!(undone, Err(DatabaseError::AssertionViolation(_))));
    let result = db.insert("EMP", tuple! { emp_id: 1i64, dept_id: 2i64 });
    assert!(is_fk_violation(&result));
}

#[test]
fn failed_bulk_write_inside_a_transaction_keeps_targets_exact() {
    // Inside a user transaction with no assertions a bulk insert is not
    // wrapped in its own statement transaction, so a write failure part
    // way leaves the tuples written so far in place. The index must not
    // miss them, or a valid reference would be rejected.
    let mut db = counting_dept_emp();
    let already = db.engine.inserts;
    db.engine.fail_inserts_after = Some(already + 1);
    db.begin().unwrap();
    let result = db.bulk_insert(
        "DEPT",
        vec![tuple! { dept_id: 1i64 }, tuple! { dept_id: 2i64 }],
    );
    assert!(matches!(result, Err(DatabaseError::Storage(_))));
    db.engine.fail_inserts_after = None;
    let stored = db.query("DEPT").unwrap();
    for dept in [1i64, 2] {
        let present = stored
            .tuples()
            .any(|t| t.get("dept_id") == Some(&ScalarValue::Int(dept)));
        let result = db.insert("EMP", tuple! { emp_id: dept, dept_id: dept });
        assert_eq!(result.is_ok(), present, "dept {dept}");
    }
    db.commit().unwrap();
}

#[test]
fn self_referencing_foreign_key_still_sees_the_batch() {
    // Self-references keep the post-insert probe set (existing + batch).
    let mut db = Database::new(InMemoryEngine::new());
    db.create_relvar(
        "NODE",
        RelationType::new(
            TupleType::new()
                .with_attribute("id", ScalarType::Int)
                .with_attribute("parent", ScalarType::Int),
        ),
    )
    .unwrap();
    db.set_key_constraints("NODE", pk(&["id"])).unwrap();
    db.set_foreign_key_constraints("NODE", fk(&["parent"], "NODE", &["id"]))
        .unwrap();
    db.bulk_insert(
        "NODE",
        vec![
            tuple! { id: 1i64, parent: 1i64 },
            tuple! { id: 2i64, parent: 1i64 },
        ],
    )
    .unwrap();
    db.insert("NODE", tuple! { id: 3i64, parent: 2i64 })
        .unwrap();
    assert!(is_fk_violation(
        &db.insert("NODE", tuple! { id: 4i64, parent: 9i64 })
    ));
}

// --- Fallback and failure paths -----------------------------------------

fn has_dept_entry<E: StorageEngine>(db: &Database<E>) -> bool {
    db.key_index.contains_key("DEPT")
}

#[test]
fn failed_warm_falls_back_to_loading_the_referenced_relvar() {
    let mut db = counting_dept_emp();
    db.insert("DEPT", tuple! { dept_id: 1i64 }).unwrap();

    // Warming fails once; the plan then loads DEPT itself and decides
    // against the loaded set.
    db.key_index.clear();
    db.engine.fail_loads.store(1, Ordering::Relaxed);
    db.insert("EMP", tuple! { emp_id: 1i64, dept_id: 1i64 })
        .unwrap();

    db.key_index.clear();
    db.engine.fail_loads.store(1, Ordering::Relaxed);
    let result = db.insert("EMP", tuple! { emp_id: 2i64, dept_id: 9i64 });
    assert!(is_fk_violation(&result));
}

#[test]
fn failed_warm_and_failed_load_surface_the_storage_error() {
    let mut db = counting_dept_emp();
    db.insert("DEPT", tuple! { dept_id: 1i64 }).unwrap();
    db.key_index.clear();
    db.engine.fail_loads.store(2, Ordering::Relaxed);
    let result = db.insert("EMP", tuple! { emp_id: 1i64, dept_id: 1i64 });
    assert!(matches!(result, Err(DatabaseError::Storage(_))));
}

#[test]
fn failed_commit_drops_the_entry_and_keeps_targets_exact() {
    let mut db = counting_dept_emp();
    db.insert("DEPT", tuple! { dept_id: 1i64 }).unwrap();
    db.engine.fail_commits = true;
    // An autocommit bulk insert runs in its own engine transaction.
    let result = db.bulk_insert("DEPT", vec![tuple! { dept_id: 2i64 }]);
    assert!(matches!(result, Err(DatabaseError::Storage(_))));
    assert!(!has_dept_entry(&db));
    db.engine.fail_commits = false;

    assert!(is_fk_violation(
        &db.insert("EMP", tuple! { emp_id: 1i64, dept_id: 2i64 })
    ));
    db.insert("EMP", tuple! { emp_id: 2i64, dept_id: 1i64 })
        .unwrap();
}

#[test]
fn failed_undo_drops_the_entry_and_keeps_targets_exact() {
    let mut db = counting_dept_emp();
    db.insert("DEPT", tuple! { dept_id: 1i64 }).unwrap();
    db.add_assertion(DatabaseAssertion::new(
        "no_dept_2",
        "DEPT never holds 2",
        |db: &mut Database<CountingEngine>| {
            !db.query("DEPT")
                .unwrap()
                .tuples()
                .any(|t| t.get("dept_id") == Some(&ScalarValue::Int(2)))
        },
    ))
    .unwrap();
    db.engine.fail_rollbacks = true;
    // The assertion rejects the insert, but the undo fails and the write
    // stays: the index must not keep claiming DEPT lacks 2.
    let result = db.insert("DEPT", tuple! { dept_id: 2i64 });
    assert!(matches!(result, Err(DatabaseError::Storage(_))));
    assert!(!has_dept_entry(&db));
    db.engine.fail_rollbacks = false;
    assert!(db.remove_assertion("no_dept_2").unwrap());

    db.insert("EMP", tuple! { emp_id: 1i64, dept_id: 2i64 })
        .unwrap();
}

#[test]
fn failed_single_insert_drops_the_entry() {
    let mut db = counting_dept_emp();
    db.insert("DEPT", tuple! { dept_id: 1i64 }).unwrap();
    db.engine.fail_inserts_after = Some(db.engine.inserts);
    assert!(db.insert("DEPT", tuple! { dept_id: 2i64 }).is_err());
    assert!(!has_dept_entry(&db));
    db.engine.fail_inserts_after = None;
    assert!(is_fk_violation(
        &db.insert("EMP", tuple! { emp_id: 1i64, dept_id: 2i64 })
    ));
}

#[test]
fn failed_delete_and_update_writes_drop_the_entry() {
    let mut db = counting_dept_emp();
    db.insert("DEPT", tuple! { dept_id: 1i64 }).unwrap();
    db.engine.fail_stores = true;

    let deleted = db.delete("DEPT", |_| true);
    assert!(matches!(deleted, Err(DatabaseError::Storage(_))));
    assert!(!has_dept_entry(&db));

    // Inserting into DEPT rebuilds its entry (inserts do not store whole
    // relations, so they still succeed).
    db.insert("DEPT", tuple! { dept_id: 3i64 }).unwrap();
    assert!(has_dept_entry(&db));
    let updated = db.update(
        "DEPT",
        |t| t.get("dept_id") == Some(&ScalarValue::Int(3)),
        |_| tuple! { dept_id: 5i64 },
    );
    assert!(matches!(updated, Err(DatabaseError::Storage(_))));
    assert!(!has_dept_entry(&db));

    db.engine.fail_stores = false;
    db.insert("EMP", tuple! { emp_id: 1i64, dept_id: 3i64 })
        .unwrap();
    assert!(is_fk_violation(
        &db.insert("EMP", tuple! { emp_id: 2i64, dept_id: 5i64 })
    ));
}

#[test]
fn failed_multiple_assignment_write_drops_the_entries() {
    use crate::database::Assignment;
    let mut db = counting_dept_emp();
    db.insert("DEPT", tuple! { dept_id: 1i64 }).unwrap();
    let mut extra = db.query("DEPT").unwrap();
    extra.insert(tuple! { dept_id: 2i64 }).unwrap();
    db.engine.fail_stores = true;
    let result = db.multiple_assign([("DEPT", Assignment::Replace(extra))]);
    assert!(matches!(result, Err(DatabaseError::Storage(_))));
    assert!(!has_dept_entry(&db));
    db.engine.fail_stores = false;
    assert!(is_fk_violation(
        &db.insert("EMP", tuple! { emp_id: 1i64, dept_id: 2i64 })
    ));
}
