//! Foreign-key checks on delete, update and assignment of the referenced
//! relvar read the referencing relvar's reference entry (ADR 0010).
//!
//! The key index also keeps, for each foreign key, the exact set of
//! referencing values in the referenced key's attribute order. When a
//! statement changes the referenced relvar but not the referencing one,
//! the foreign key holds exactly when that set is a subset of the new
//! value's keys (proved in `verify/verus/fk_reference.rs`), so the
//! referencing relvar is not loaded. These tests pin the decisions (the
//! same as a scan), the cost (no referencing load once warm) and every
//! path that must keep the entry exact.

use super::fk_key_index::CountingEngine;
use super::golden_rule::{fk, pk};
use crate::constraints::{ConstraintManagerError, DatabaseAssertion};
use crate::database::{Assignment, Database};
use crate::error::DatabaseError;
use crate::storage_engine::{InMemoryEngine, StorageEngine};
use crate::tuple;
use crate::types::{RelationType, ScalarType, TupleType};
use crate::values::{Relation, ScalarValue, Tuple};
use core::sync::atomic::Ordering;
use proptest::prelude::*;

fn dept_type() -> RelationType {
    RelationType::new(TupleType::new().with_attribute("dept_id", ScalarType::Int))
}

fn emp_type() -> RelationType {
    RelationType::new(
        TupleType::new()
            .with_attribute("emp_id", ScalarType::Int)
            .with_attribute("dept_id", ScalarType::Int),
    )
}

/// DEPT{dept_id} key {dept_id}; EMP{emp_id, dept_id} key {emp_id}, FK
/// EMP.dept_id -> DEPT.dept_id; DEPT holds 0..depts.
fn dept_emp<E: StorageEngine>(engine: E, depts: i64) -> Database<E> {
    let mut db = Database::new(engine);
    db.create_relvar("DEPT", dept_type()).unwrap();
    db.create_relvar("EMP", emp_type()).unwrap();
    db.set_key_constraints("DEPT", pk(&["dept_id"])).unwrap();
    db.set_key_constraints("EMP", pk(&["emp_id"])).unwrap();
    db.set_foreign_key_constraints("EMP", fk(&["dept_id"], "DEPT", &["dept_id"]))
        .unwrap();
    for dept in 0..depts {
        db.insert("DEPT", tuple! { dept_id: dept }).unwrap();
    }
    db
}

/// [`dept_emp`] over an engine that counts loads of EMP.
fn counting(depts: i64) -> Database<CountingEngine> {
    dept_emp(CountingEngine::new("EMP"), depts)
}

fn emp_loads(db: &Database<CountingEngine>) -> usize {
    db.engine.loads.load(Ordering::Relaxed)
}

fn dept_is(id: i64) -> impl Fn(&Tuple) -> bool {
    move |t| t.get("dept_id") == Some(&ScalarValue::Int(id))
}

fn is_fk_violation<T>(result: &Result<T, DatabaseError>) -> bool {
    matches!(
        result,
        Err(DatabaseError::Constraint(
            ConstraintManagerError::ForeignKeyViolation(_)
        ))
    )
}

fn depts(ids: &[i64]) -> Relation {
    Relation::from_tuples(
        dept_type(),
        ids.iter()
            .map(|&d| tuple! { dept_id: d })
            .collect::<Vec<_>>(),
    )
    .unwrap()
}

fn dept_count<E: StorageEngine>(db: &mut Database<E>) -> usize {
    db.query("DEPT").unwrap().cardinality()
}

// --- Cost: no referencing load once the entry is warm -------------------

#[test]
fn delete_of_an_unreferenced_key_does_not_load_the_referencing_relvar() {
    let mut db = counting(10);
    for emp in 0..30i64 {
        db.insert("EMP", tuple! { emp_id: emp, dept_id: emp % 5 })
            .unwrap();
    }
    let before = emp_loads(&db);
    for dept in 5..10i64 {
        assert_eq!(db.delete("DEPT", dept_is(dept)).unwrap(), 1);
    }
    assert_eq!(emp_loads(&db), before);
    assert_eq!(dept_count(&mut db), 5);
}

#[test]
fn rejected_delete_does_not_load_the_referencing_relvar() {
    let mut db = counting(3);
    db.insert("EMP", tuple! { emp_id: 1i64, dept_id: 2i64 })
        .unwrap();
    let before = emp_loads(&db);
    let result = db.delete("DEPT", dept_is(2));
    assert!(is_fk_violation(&result));
    assert_eq!(emp_loads(&db), before);
    assert_eq!(dept_count(&mut db), 3);
}

#[test]
fn update_of_the_referenced_relvar_does_not_load_the_referencing_relvar() {
    let mut db = counting(3);
    db.insert("EMP", tuple! { emp_id: 1i64, dept_id: 0i64 })
        .unwrap();
    let before = emp_loads(&db);
    db.update("DEPT", dept_is(2), |_| tuple! { dept_id: 20i64 })
        .unwrap();
    let result = db.update("DEPT", dept_is(0), |_| tuple! { dept_id: 30i64 });
    assert!(is_fk_violation(&result));
    assert_eq!(emp_loads(&db), before);
}

#[test]
fn assignment_to_the_referenced_relvar_alone_does_not_load_the_referencing_relvar() {
    let mut db = counting(3);
    db.insert("EMP", tuple! { emp_id: 1i64, dept_id: 1i64 })
        .unwrap();
    let before = emp_loads(&db);
    db.multiple_assign([("DEPT", Assignment::Delete(depts(&[2])))])
        .unwrap();
    let result = db.multiple_assign([("DEPT", Assignment::Replace(depts(&[0])))]);
    assert!(is_fk_violation(&result));
    assert_eq!(emp_loads(&db), before);
    assert_eq!(dept_count(&mut db), 2);
}

#[test]
fn cold_reference_entry_is_warmed_once_then_read() {
    // A reopened database starts with an empty index.
    let mut db = counting(10);
    db.insert("EMP", tuple! { emp_id: 1i64, dept_id: 0i64 })
        .unwrap();
    db.key_index.clear();
    let before = emp_loads(&db);
    for dept in 1..6i64 {
        db.delete("DEPT", dept_is(dept)).unwrap();
    }
    assert_eq!(emp_loads(&db), before + 1);
}

#[test]
fn referencing_relvar_without_a_key_still_gets_a_reference_entry() {
    let mut db = Database::new(CountingEngine::new("EMP"));
    db.create_relvar("DEPT", dept_type()).unwrap();
    db.create_relvar("EMP", emp_type()).unwrap();
    db.set_key_constraints("DEPT", pk(&["dept_id"])).unwrap();
    db.set_foreign_key_constraints("EMP", fk(&["dept_id"], "DEPT", &["dept_id"]))
        .unwrap();
    for dept in 0..4i64 {
        db.insert("DEPT", tuple! { dept_id: dept }).unwrap();
    }
    db.insert("EMP", tuple! { emp_id: 1i64, dept_id: 0i64 })
        .unwrap();
    let before = emp_loads(&db);
    db.delete("DEPT", dept_is(3)).unwrap();
    assert!(is_fk_violation(&db.delete("DEPT", dept_is(0))));
    assert_eq!(emp_loads(&db), before);
}

// --- Decisions: the same as a scan --------------------------------------

#[test]
fn assignment_that_also_removes_the_references_is_accepted() {
    let mut db = dept_emp(InMemoryEngine::new(), 2);
    db.insert("EMP", tuple! { emp_id: 1i64, dept_id: 1i64 })
        .unwrap();
    let emp =
        Relation::from_tuples(emp_type(), vec![tuple! { emp_id: 1i64, dept_id: 1i64 }]).unwrap();
    db.multiple_assign([
        ("DEPT", Assignment::Delete(depts(&[1]))),
        ("EMP", Assignment::Delete(emp)),
    ])
    .unwrap();
    assert_eq!(dept_count(&mut db), 1);
}

/// R{a, b} key {a, b}; S{s, y, x} with FK (x, y) -> R.(b, a): the
/// referencing attributes are listed in another order from the key, under
/// other names.
fn composite_db() -> Database<InMemoryEngine> {
    let mut db = Database::new(InMemoryEngine::new());
    db.create_relvar(
        "R",
        RelationType::new(
            TupleType::new()
                .with_attribute("a", ScalarType::Int)
                .with_attribute("b", ScalarType::String),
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
    db.insert("R", tuple! { a: 1i64, b: "one" }).unwrap();
    db.insert("R", tuple! { a: 2i64, b: "two" }).unwrap();
    db.insert("R", tuple! { a: 1i64, b: "two" }).unwrap();
    db.insert("S", tuple! { s: 1i64, y: 1i64, x: "one" })
        .unwrap();
    db
}

fn r_is(a: i64, b: &'static str) -> impl Fn(&Tuple) -> bool {
    move |t| {
        t.get("a") == Some(&ScalarValue::Int(a))
            && t.get("b") == Some(&ScalarValue::String(b.into()))
    }
}

#[test]
fn composite_key_in_another_order_rejects_deleting_a_referenced_tuple() {
    let mut db = composite_db();
    assert!(is_fk_violation(&db.delete("R", r_is(1, "one"))));
}

#[test]
fn composite_key_in_another_order_accepts_deleting_unreferenced_tuples() {
    let mut db = composite_db();
    // (1, "two") and (2, "two") share a value with S's reference, never both.
    db.delete("R", r_is(1, "two")).unwrap();
    db.delete("R", r_is(2, "two")).unwrap();
    assert_eq!(db.query("R").unwrap().cardinality(), 1);
}

// --- The reference entry stays exact on every write path ----------------

#[test]
fn inserted_reference_blocks_the_delete() {
    let mut db = dept_emp(InMemoryEngine::new(), 3);
    db.delete("DEPT", dept_is(9)).unwrap(); // warm the entry
    db.insert("EMP", tuple! { emp_id: 1i64, dept_id: 2i64 })
        .unwrap();
    assert!(is_fk_violation(&db.delete("DEPT", dept_is(2))));
}

#[test]
fn bulk_inserted_reference_blocks_the_delete() {
    let mut db = dept_emp(InMemoryEngine::new(), 3);
    db.delete("DEPT", dept_is(9)).unwrap();
    db.bulk_insert(
        "EMP",
        vec![
            tuple! { emp_id: 1i64, dept_id: 0i64 },
            tuple! { emp_id: 2i64, dept_id: 2i64 },
        ],
    )
    .unwrap();
    assert!(is_fk_violation(&db.delete("DEPT", dept_is(2))));
}

#[test]
fn removed_reference_frees_the_delete() {
    let mut db = dept_emp(InMemoryEngine::new(), 3);
    db.insert("EMP", tuple! { emp_id: 1i64, dept_id: 2i64 })
        .unwrap();
    db.insert("EMP", tuple! { emp_id: 2i64, dept_id: 2i64 })
        .unwrap();
    db.delete("DEPT", dept_is(9)).unwrap();
    db.delete("EMP", |t| t.get("emp_id") == Some(&ScalarValue::Int(1)))
        .unwrap();
    // Another employee still references department 2.
    assert!(is_fk_violation(&db.delete("DEPT", dept_is(2))));
    db.update(
        "EMP",
        |t| t.get("emp_id") == Some(&ScalarValue::Int(2)),
        |_| tuple! { emp_id: 2i64, dept_id: 0i64 },
    )
    .unwrap();
    db.delete("DEPT", dept_is(2)).unwrap();
}

#[test]
fn rolled_back_reference_does_not_block_the_delete() {
    let mut db = dept_emp(InMemoryEngine::new(), 3);
    db.delete("DEPT", dept_is(9)).unwrap();
    db.begin().unwrap();
    db.insert("EMP", tuple! { emp_id: 1i64, dept_id: 2i64 })
        .unwrap();
    assert!(is_fk_violation(&db.delete("DEPT", dept_is(2))));
    db.rollback().unwrap();
    db.delete("DEPT", dept_is(2)).unwrap();
}

#[test]
fn reference_removed_in_a_rolled_back_transaction_blocks_the_delete_again() {
    let mut db = dept_emp(InMemoryEngine::new(), 3);
    db.insert("EMP", tuple! { emp_id: 1i64, dept_id: 2i64 })
        .unwrap();
    db.begin().unwrap();
    db.delete("EMP", |_| true).unwrap();
    db.delete("DEPT", dept_is(2)).unwrap();
    db.rollback().unwrap();
    assert!(is_fk_violation(&db.delete("DEPT", dept_is(2))));
}

#[test]
fn assertion_undone_reference_does_not_block_the_delete() {
    let mut db = dept_emp(InMemoryEngine::new(), 3);
    db.delete("DEPT", dept_is(9)).unwrap();
    db.add_assertion(DatabaseAssertion::new(
        "no_emp_7",
        "employee 7 may not exist",
        |db: &mut Database<InMemoryEngine>| {
            db.query("EMP")
                .map(|emp| {
                    !emp.tuples()
                        .any(|t| t.get("emp_id") == Some(&ScalarValue::Int(7)))
                })
                .unwrap_or(false)
        },
    ))
    .unwrap();
    let result = db.insert("EMP", tuple! { emp_id: 7i64, dept_id: 2i64 });
    assert!(matches!(result, Err(DatabaseError::AssertionViolation(_))));
    db.delete("DEPT", dept_is(2)).unwrap();
}

#[test]
fn failed_bulk_write_inside_a_transaction_keeps_references_exact() {
    let mut db = counting(3);
    db.delete("DEPT", dept_is(9)).unwrap();
    db.begin().unwrap();
    let already = db.engine.inserts;
    // The first tuple is written, the second fails, and inside a user
    // transaction without assertions the first one stays.
    db.engine.fail_inserts_after = Some(already + 1);
    let result = db.bulk_insert(
        "EMP",
        vec![
            tuple! { emp_id: 1i64, dept_id: 1i64 },
            tuple! { emp_id: 2i64, dept_id: 2i64 },
        ],
    );
    db.engine.fail_inserts_after = None;
    assert!(result.is_err());
    let written: Vec<i64> = db
        .query("EMP")
        .unwrap()
        .tuples()
        .filter_map(|t| t.get_typed::<i64>("dept_id"))
        .collect();
    for dept in 0..3i64 {
        let result = db.delete("DEPT", dept_is(dept));
        assert_eq!(
            is_fk_violation(&result),
            written.contains(&dept),
            "dept {dept}"
        );
    }
}

#[test]
fn replacing_the_foreign_keys_rebuilds_the_references() {
    let mut db = Database::new(InMemoryEngine::new());
    db.create_relvar("DEPT", dept_type()).unwrap();
    db.create_relvar(
        "EMP",
        RelationType::new(
            TupleType::new()
                .with_attribute("emp_id", ScalarType::Int)
                .with_attribute("dept_id", ScalarType::Int)
                .with_attribute("other_dept", ScalarType::Int),
        ),
    )
    .unwrap();
    db.set_key_constraints("DEPT", pk(&["dept_id"])).unwrap();
    db.set_foreign_key_constraints("EMP", fk(&["dept_id"], "DEPT", &["dept_id"]))
        .unwrap();
    for dept in 0..3i64 {
        db.insert("DEPT", tuple! { dept_id: dept }).unwrap();
    }
    db.insert(
        "EMP",
        tuple! { emp_id: 1i64, dept_id: 0i64, other_dept: 2i64 },
    )
    .unwrap();
    db.delete("DEPT", dept_is(9)).unwrap();
    // The foreign key now goes through `other_dept`.
    db.set_foreign_key_constraints("EMP", fk(&["other_dept"], "DEPT", &["dept_id"]))
        .unwrap();
    db.delete("DEPT", dept_is(0)).unwrap();
    assert!(is_fk_violation(&db.delete("DEPT", dept_is(2))));
}

#[test]
fn replacing_the_referenced_key_keeps_the_references_exact() {
    // R's key {a, b} is redeclared as {b, a}: the reference entry's order
    // follows the key, so it must be rebuilt.
    let mut db = composite_db();
    db.delete("R", r_is(9, "nine")).unwrap(); // warm
    db.set_key_constraints("R", pk(&["b", "a"])).unwrap();
    db.insert("S", tuple! { s: 2i64, y: 2i64, x: "two" })
        .unwrap();
    assert!(is_fk_violation(&db.delete("R", r_is(2, "two"))));
    assert!(is_fk_violation(&db.delete("R", r_is(1, "one"))));
    db.delete("R", r_is(1, "two")).unwrap();
}

// --- Property: the index decides exactly as a cold scan does ------------

#[derive(Debug, Clone)]
enum Op {
    InsertDept(i64),
    InsertEmp(i64, i64),
    DeleteDept(i64),
    DeleteEmp(i64),
    MoveEmp(i64, i64),
    RenameDept(i64, i64),
    Begin,
    Commit,
    Rollback,
}

fn op() -> impl Strategy<Value = Op> {
    let id = 0..5i64;
    prop_oneof![
        1 => id.clone().prop_map(Op::InsertDept),
        1 => (id.clone(), id.clone()).prop_map(|(e, d)| Op::InsertEmp(e, d)),
        3 => id.clone().prop_map(Op::DeleteDept),
        1 => id.clone().prop_map(Op::DeleteEmp),
        1 => (id.clone(), id.clone()).prop_map(|(e, d)| Op::MoveEmp(e, d)),
        2 => (id.clone(), id.clone()).prop_map(|(d, n)| Op::RenameDept(d, n)),
        1 => Just(Op::Begin),
        1 => Just(Op::Commit),
        1 => Just(Op::Rollback),
    ]
}

fn apply(db: &mut Database<InMemoryEngine>, op: &Op) -> bool {
    let emp_is = |e: i64| move |t: &Tuple| t.get("emp_id") == Some(&ScalarValue::Int(e));
    match *op {
        Op::InsertDept(d) => db.insert("DEPT", tuple! { dept_id: d }).is_ok(),
        Op::InsertEmp(e, d) => db.insert("EMP", tuple! { emp_id: e, dept_id: d }).is_ok(),
        Op::DeleteDept(d) => db.delete("DEPT", dept_is(d)).is_ok(),
        Op::DeleteEmp(e) => db.delete("EMP", emp_is(e)).is_ok(),
        Op::MoveEmp(e, d) => db
            .update("EMP", emp_is(e), move |_| tuple! { emp_id: e, dept_id: d })
            .is_ok(),
        Op::RenameDept(d, n) => db
            .update("DEPT", dept_is(d), move |_| tuple! { dept_id: n })
            .is_ok(),
        Op::Begin => db.begin().is_ok(),
        Op::Commit => db.commit().is_ok(),
        Op::Rollback => db.rollback().is_ok(),
    }
}

proptest! {
    /// Each statement is accepted or rejected the same way whether the
    /// reference entries are warm (kept across statements) or absent
    /// (cleared before every statement, so every check scans), and both
    /// databases end in the same state.
    #[test]
    fn prop_reference_entries_decide_like_a_scan(ops in prop::collection::vec(op(), 1..40)) {
        let mut warm = dept_emp(InMemoryEngine::new(), 0);
        let mut cold = dept_emp(InMemoryEngine::new(), 0);
        for op in &ops {
            cold.key_index.clear();
            let warm_ok = apply(&mut warm, op);
            let cold_ok = apply(&mut cold, op);
            prop_assert_eq!(warm_ok, cold_ok, "{:?}", op);
        }
        prop_assert_eq!(warm.query("DEPT").unwrap(), cold.query("DEPT").unwrap());
        prop_assert_eq!(warm.query("EMP").unwrap(), cold.query("EMP").unwrap());
        prop_assert!(warm.verify_integrity().is_ok());
    }
}
