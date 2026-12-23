//! Checking a change must decide exactly what checking the new value does.
//!
//! `delete` and `update` validate only the tuples they change (ADR 0012);
//! `multiple_assign` validates whole relvar values. These tests run the same
//! random statements through both and compare every outcome, every value and
//! the key index, inside and outside transactions.

use super::golden_rule::pk;
use crate::constraints::{
    CandidateKey, CheckConstraint, CheckConstraints, CmpOp, ConstraintExpression, ForeignKey,
    ForeignKeyConstraints, ValueOrRef,
};
use crate::database::key_index::key_values_of;
use crate::database::{Assignment, Database};
use crate::error::DatabaseError;
use crate::storage_engine::InMemoryEngine;
use crate::tuple;
use crate::types::{RelationType, ScalarType, TupleType};
use crate::values::{Relation, ScalarValue, Tuple};
use alloc::string::{String, ToString};
use alloc::vec::Vec;
use proptest::prelude::*;

type Db = Database<InMemoryEngine>;

fn heading(names: &[&str]) -> RelationType {
    RelationType::new(names.iter().fold(TupleType::new(), |heading, name| {
        heading.with_attribute(*name, ScalarType::Int)
    }))
}

fn foreign_key(from: &str, to_relvar: &str, to: &str) -> ForeignKey {
    ForeignKey::new(
        vec![from.to_string()],
        to_relvar.to_string(),
        vec![to.to_string()],
    )
    .unwrap()
}

/// DEPT{a, b}: primary key a, candidate key b.
/// EMP{a, b, c}: primary key a; b references DEPT.a, c references EMP.a;
/// CHECK c < 4.
/// NOTE{a, b}: no key; a references DEPT.a, so several tuples share a
/// referencing value.
fn database() -> Db {
    let mut db = Database::new(InMemoryEngine::new());
    db.create_relvar("DEPT", heading(&["a", "b"])).unwrap();
    db.create_relvar("EMP", heading(&["a", "b", "c"])).unwrap();
    db.create_relvar("NOTE", heading(&["a", "b"])).unwrap();
    let dept_keys =
        pk(&["a"]).with_candidate_key(CandidateKey::new(vec!["b".to_string()]).unwrap());
    db.set_key_constraints("DEPT", dept_keys).unwrap();
    db.set_key_constraints("EMP", pk(&["a"])).unwrap();
    db.set_foreign_key_constraints(
        "EMP",
        ForeignKeyConstraints::new()
            .with_foreign_key(foreign_key("b", "DEPT", "a"))
            .with_foreign_key(foreign_key("c", "EMP", "a")),
    )
    .unwrap();
    db.set_foreign_key_constraints(
        "NOTE",
        ForeignKeyConstraints::new().with_foreign_key(foreign_key("a", "DEPT", "a")),
    )
    .unwrap();
    db.set_check_constraints(
        "EMP",
        CheckConstraints::new().with_constraint(CheckConstraint::new(
            "small_c",
            "c must be below four",
            ConstraintExpression::Cmp {
                left: "c".to_string(),
                op: CmpOp::Lt,
                right: ValueOrRef::Value(ScalarValue::Int(4)),
            },
        )),
    )
    .unwrap();
    db
}

const RELVARS: [&str; 3] = ["DEPT", "EMP", "NOTE"];

#[derive(Debug, Clone)]
enum Step {
    Insert(usize, [i64; 3]),
    /// Delete the tuples whose attribute (by position) has the value.
    Delete(usize, usize, i64),
    /// Set one attribute of the tuples whose other attribute has the value.
    Update(usize, (usize, i64), (usize, i64)),
    /// Add to an attribute of every tuple: values move onto each other.
    Shift(usize, usize, i64),
    /// Forget the index of a relvar, as a failed write does.
    DropIndex(usize),
    Begin,
    Commit,
    Rollback,
}

fn steps() -> impl Strategy<Value = Vec<Step>> {
    let value = 0i64..5;
    let relvar = 0usize..3;
    let attribute = 0usize..3;
    let picked = || (0usize..3, 0i64..5);
    let step = prop_oneof![
        10 => (relvar.clone(), prop::array::uniform3(value.clone()))
            .prop_map(|(r, values)| Step::Insert(r, values)),
        3 => (relvar.clone(), attribute.clone(), value.clone())
            .prop_map(|(r, a, v)| Step::Delete(r, a, v)),
        6 => (relvar.clone(), picked(), picked()).prop_map(|(r, w, s)| Step::Update(r, w, s)),
        2 => (relvar.clone(), attribute, -1i64..2).prop_map(|(r, a, d)| Step::Shift(r, a, d)),
        1 => relvar.prop_map(Step::DropIndex),
        2 => Just(Step::Begin),
        1 => Just(Step::Commit),
        2 => Just(Step::Rollback),
    ];
    prop::collection::vec(step, 1..60)
}

fn attribute_of(relvar: usize, position: usize) -> &'static str {
    let degree = if relvar == 1 { 3 } else { 2 };
    ["a", "b", "c"][position % degree]
}

fn int(tuple: &Tuple, attribute: &str) -> i64 {
    tuple.get_typed::<i64>(attribute).unwrap()
}

fn with(tuple: &Tuple, attribute: &str, value: i64) -> Tuple {
    let mut changed = tuple.clone();
    changed
        .set(attribute.to_string(), ScalarValue::Int(value))
        .unwrap();
    changed
}

fn outcome<T>(result: Result<T, DatabaseError>) -> Result<(), String> {
    result.map(|_| ()).map_err(|error| error.to_string())
}

/// Updates `relvar` in `by_change` with `update` and in `by_value` by
/// assigning the updated value.
fn update_both(
    by_change: &mut Db,
    by_value: &mut Db,
    relvar: &str,
    matches: impl Fn(&Tuple) -> bool,
    replace: impl Fn(&Tuple) -> Tuple,
) -> (Result<(), String>, Result<(), String>) {
    let current = by_value.query(relvar).unwrap();
    let updated = current.tuples().map(|tuple| {
        if matches(tuple) {
            replace(tuple)
        } else {
            tuple.clone()
        }
    });
    let value = Relation::from_tuples(current.relation_type().clone(), updated).unwrap();
    (
        outcome(by_change.update(relvar, &matches, &replace)),
        outcome(by_value.multiple_assign([(relvar, Assignment::Replace(value))])),
    )
}

/// Every present index entry holds exactly the values in the relvar.
fn assert_index_exact(db: &Db) {
    for (name, index) in &db.key_index {
        let value = db.query(name).unwrap();
        for list in &index.lists {
            let expected = key_values_of(&list.attributes, &value).unwrap();
            assert_eq!(list.values, expected, "{name} {:?}", list.attributes);
        }
    }
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(256))]

    #[test]
    fn a_checked_change_decides_like_a_checked_value(steps in steps()) {
        let (mut by_change, mut by_value) = (database(), database());
        for step in steps {
            let (left, right) = match &step {
                Step::Insert(r, [a, b, c]) => {
                    let tuple = if *r == 1 {
                        tuple! { a: *a, b: *b, c: *c }
                    } else {
                        tuple! { a: *a, b: *b }
                    };
                    (
                        outcome(by_change.insert(RELVARS[*r], tuple.clone())),
                        outcome(by_value.insert(RELVARS[*r], tuple)),
                    )
                }
                Step::Delete(r, position, v) => {
                    let attribute = attribute_of(*r, *position);
                    let kept = by_value
                        .query(RELVARS[*r])
                        .unwrap()
                        .restrict(|t| int(t, attribute) != *v);
                    (
                        outcome(by_change.delete(RELVARS[*r], |t| int(t, attribute) == *v)),
                        outcome(by_value.multiple_assign([(RELVARS[*r], Assignment::Replace(kept))])),
                    )
                }
                Step::Update(r, (at, is), (set, to)) => {
                    let (at, set) = (attribute_of(*r, *at), attribute_of(*r, *set));
                    update_both(
                        &mut by_change,
                        &mut by_value,
                        RELVARS[*r],
                        |t| int(t, at) == *is,
                        |t| with(t, set, *to),
                    )
                }
                Step::Shift(r, position, by) => {
                    let attribute = attribute_of(*r, *position);
                    update_both(
                        &mut by_change,
                        &mut by_value,
                        RELVARS[*r],
                        |_| true,
                        |t| with(t, attribute, int(t, attribute) + by),
                    )
                }
                Step::DropIndex(r) => {
                    by_change.remove_key_index(RELVARS[*r]);
                    (Ok(()), Ok(()))
                }
                Step::Begin => (outcome(by_change.begin()), outcome(by_value.begin())),
                Step::Commit => (outcome(by_change.commit()), outcome(by_value.commit())),
                Step::Rollback => (outcome(by_change.rollback()), outcome(by_value.rollback())),
            };
            prop_assert_eq!(left, right, "{:?}", step);
            for name in RELVARS {
                prop_assert_eq!(by_change.query(name).unwrap(), by_value.query(name).unwrap());
            }
            assert_index_exact(&by_change);
            assert_index_exact(&by_value);
        }
        prop_assert!(by_change.verify_integrity().is_ok());
    }
}

/// A referencing value shared by two tuples stays indexed until the last of
/// them is gone.
#[test]
fn a_shared_reference_survives_deleting_one_of_its_tuples() {
    let mut db = database();
    db.insert("DEPT", tuple! { a: 1i64, b: 1i64 }).unwrap();
    db.insert("NOTE", tuple! { a: 1i64, b: 1i64 }).unwrap();
    db.insert("NOTE", tuple! { a: 1i64, b: 2i64 }).unwrap();
    db.delete("NOTE", |t| int(t, "b") == 1).unwrap();
    assert!(db.delete("DEPT", |_| true).is_err());
    db.delete("NOTE", |_| true).unwrap();
    assert_eq!(db.delete("DEPT", |_| true).unwrap(), 1);
}

/// Swapping two key values is one statement: no tuple keeps a value another
/// one takes.
#[test]
fn an_update_may_permute_key_values() {
    let mut db = database();
    for id in 0..3i64 {
        db.insert("DEPT", tuple! { a: id, b: id }).unwrap();
    }
    let count = db
        .update("DEPT", |_| true, |t| with(t, "a", (int(t, "a") + 1) % 3))
        .unwrap();
    assert_eq!(count, 3);
    assert_index_exact(&db);
}
